#![cfg(all(feature = "test-hooks", unix))]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use plaindb_core::{
    CheckStatus, Doc, DoctorOptions, Durability, ErrorCode, Format, GitStatus, Op, PushLimits,
    PushMode, PushOutcome, Store, StoreConfig, Tx, set_git_program, set_push_limits,
};
use serde_json::{Value, json};

const WRITER: &str = env!("CARGO_BIN_EXE_plaindb-test-writer");
const STEP: u64 = 5;
const HANG: &str = "sleep 30; exit 1";

fn doc(value: Value) -> Doc {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

fn try_git(dir: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "user.name=Sample Writer",
            "-c",
            "user.email=writer@example.com",
        ])
        .args(args)
        .output()
        .unwrap();
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).unwrap().trim().to_owned())
}

fn git(dir: &Path, args: &[&str]) -> String {
    try_git(dir, args).unwrap_or_else(|| panic!("git {args:?} failed"))
}

fn limits() -> PushLimits {
    PushLimits {
        step_commits: STEP,
        step_timeout: Duration::from_secs(20),
        smallest_step_timeout: Duration::from_secs(20),
        write_timeout: Duration::from_secs(20),
        ask_timeout: Duration::from_secs(20),
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    root: PathBuf,
    remote: PathBuf,
    store: Store,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        fs::create_dir_all(&remote).unwrap();
        git(&remote, &["init", "-q", "--bare", "-b", "main"]);
        let root = dir.path().join("store");
        let store = Store::init_with(
            &root,
            StoreConfig {
                git: true,
                gc_every: 0,
                durability: Durability::Off,
                ..StoreConfig::default()
            },
        )
        .unwrap();
        store.create_db("main").unwrap();
        store
            .create_collection("main", "items", Format::Json)
            .unwrap();
        store.set_remote(remote.to_str().unwrap()).unwrap();
        set_push_limits(&root, limits());
        let fixture = Self {
            dir,
            root,
            remote,
            store,
        };
        fixture.behave("");
        fixture
    }

    fn with_backlog(waiting: u64) -> Self {
        let fixture = Self::new();
        fixture.store.push().unwrap();
        fixture.write_many(waiting);
        assert_eq!(fixture.status().unpushed, waiting);
        fixture.forget_calls();
        fixture
    }

    fn write(&self, n: u64) -> Option<PushOutcome> {
        self.store
            .apply(Tx::new(vec![Op::Put {
                db: "main".to_owned(),
                coll: "items".to_owned(),
                id: "a".to_owned(),
                doc: doc(json!({ "n": n })),
                if_version: None,
            }]))
            .unwrap()
            .push
    }

    fn write_many(&self, count: u64) {
        let first = 1_000 + self.head_count();
        for n in 0..count {
            self.write(first + n);
        }
    }

    fn head_count(&self) -> u64 {
        git(&self.root, &["rev-list", "--count", "HEAD"])
            .parse()
            .unwrap()
    }

    fn behave(&self, on_push: &str) {
        let real = String::from_utf8(
            Command::new("sh")
                .args(["-c", "command -v git"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap()
        .trim()
        .to_owned();
        let path = self.dir.path().join("fake-git");
        let body = format!(
            r#"#!/bin/sh
real={real}
root='{root}'
remote='{remote}'
calls='{calls}'
case " $* " in
*" push "*)
  for refspec; do :; done
  tip=$($real -C "$remote" rev-parse -q --verify refs/heads/main)
  count=$($real -C "$root" rev-list --count "${{refspec%%:*}}" ${{tip:+"^$tip"}} 2>/dev/null)
  echo "$count" >> "$calls.sizes"
  number=$(($(wc -l < "$calls.sizes")))
  {on_push}
  ;;
*" ls-remote "*) echo ask >> "$calls.asks" ;;
esac
echo "$*" >> "$calls"
exec $real "$@"
"#,
            root = self.root.display(),
            remote = self.remote.display(),
            calls = self.calls().display(),
        );
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        set_git_program(&self.root, Some(path.to_str().unwrap().to_owned()));
    }

    fn calls(&self) -> PathBuf {
        self.dir.path().join("calls")
    }

    fn forget_calls(&self) {
        for name in ["calls", "calls.sizes", "calls.asks"] {
            let _ = fs::remove_file(self.dir.path().join(name));
        }
    }

    fn sizes(&self) -> Vec<u64> {
        fs::read_to_string(self.dir.path().join("calls.sizes"))
            .unwrap_or_default()
            .lines()
            .map(|line| line.trim().parse().unwrap_or(0))
            .collect()
    }

    fn asks(&self) -> usize {
        fs::read_to_string(self.dir.path().join("calls.asks"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    fn status(&self) -> GitStatus {
        self.store.status().unwrap().git
    }

    fn state(&self) -> Value {
        serde_json::from_slice(&fs::read(self.root.join(".plaindb/push.json")).unwrap()).unwrap()
    }

    fn set_state(&self, change: impl FnOnce(&mut Value)) {
        let mut state = self.state();
        change(&mut state);
        fs::write(
            self.root.join(".plaindb/push.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
    }

    fn set_push_without_pushing(&self, mode: &str) {
        let path = self.root.join("_store.json");
        let mut config: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        config["push"] = json!(mode);
        fs::write(&path, serde_json::to_vec_pretty(&config).unwrap()).unwrap();
    }

    fn background(&self) {
        plaindb_core::push_in_background(&self.root).unwrap();
    }

    fn remote_tip(&self) -> String {
        git(&self.remote, &["rev-parse", "main"])
    }

    fn assert_caught_up(&self) {
        assert_eq!(self.remote_tip(), git(&self.root, &["rev-parse", "HEAD"]));
        let status = self.status();
        assert_eq!(status.unpushed, 0);
        assert_eq!(status.last_push_error, None);
        assert!(!status.remote_ahead);
        assert_eq!(self.last_push_check(), CheckStatus::Ok);
    }

    fn last_push_check(&self) -> CheckStatus {
        plaindb_core::inspect(&self.root, DoctorOptions { offline: true })
            .checks
            .into_iter()
            .find(|check| check.id == "git_last_push")
            .unwrap()
            .status
    }

    fn add_foreign_commit(&self) -> String {
        let tree = git(&self.remote, &["rev-parse", "main^{tree}"]);
        git(
            &self.remote,
            &["commit-tree", &tree, "-p", "main", "-m", "foreign"],
        )
    }
}

fn hang_above(commits: u64) -> String {
    format!("if [ \"$count\" -gt {commits} ]; then {HANG}; fi")
}

#[test]
fn a_backlog_is_pushed_in_bounded_fast_forwards() {
    let fixture = Fixture::with_backlog(12);
    assert_eq!(fixture.store.push().unwrap(), PushOutcome::Ok);
    assert_eq!(fixture.sizes(), [5, 5, 2]);
    fixture.assert_caught_up();
    let calls = fs::read_to_string(fixture.calls()).unwrap();
    for line in calls.lines().filter(|line| line.contains(" push ")) {
        assert!(line.contains(" push --porcelain -- origin "), "{line}");
        assert!(line.ends_with(":refs/heads/main"), "{line}");
        assert!(!line.contains('+') && !line.contains("force"), "{line}");
    }
}

#[test]
fn a_few_waiting_commits_are_one_push_and_ask_the_remote_nothing() {
    let fixture = Fixture::with_backlog(STEP);
    assert_eq!(fixture.store.push().unwrap(), PushOutcome::Ok);
    assert_eq!(fixture.sizes(), [STEP]);
    assert_eq!(fixture.asks(), 0);
    assert_eq!(
        fs::read_to_string(fixture.calls()).unwrap().lines().count(),
        1
    );
    fixture.assert_caught_up();
}

#[test]
fn a_first_push_to_an_empty_remote_goes_in_steps() {
    let fixture = Fixture::new();
    fixture.write_many(12);
    let all = fixture.head_count();
    assert_eq!(fixture.store.push().unwrap(), PushOutcome::Ok);
    let sizes = fixture.sizes();
    assert!(sizes.len() > 2 && sizes.iter().all(|size| *size <= STEP));
    assert_eq!(sizes.iter().sum::<u64>(), all);
    fixture.assert_caught_up();
}

#[test]
fn steps_that_landed_are_kept_when_a_later_one_fails() {
    let fixture = Fixture::with_backlog(12);
    fixture.set_state(|state| {
        state["failures"] = json!(175);
        state["last_push_at"] = json!("2000-01-01T00:00:00.000Z");
        state["next_attempt_at"] = json!("2000-01-01T00:00:00.000Z");
    });
    fixture.behave("if [ $number -ge 3 ]; then echo 'the disk is full' >&2; exit 1; fi");
    fixture.background();
    let status = fixture.status();
    assert_eq!(status.unpushed, 2);
    assert_eq!(status.last_push_error.as_deref(), Some("the disk is full"));
    assert!(!status.last_push_at.unwrap().starts_with("2000"));
    assert_eq!(fixture.state()["failures"], 1);
    assert_eq!(fixture.last_push_check(), CheckStatus::Warn);

    fixture.behave("");
    assert_eq!(fixture.store.push().unwrap(), PushOutcome::Ok);
    fixture.assert_caught_up();
}

#[test]
fn steps_that_landed_are_kept_when_the_process_dies() {
    let fixture = Fixture::with_backlog(12);
    fixture.set_state(|state| state["step_commits"] = json!(5));
    fixture.behave("if [ $number -eq 2 ]; then kill -9 $PPID; exit 1; fi");
    let output = Command::new(WRITER)
        .arg(&fixture.root)
        .arg("push")
        .env("PLAINDB_GIT", fixture.dir.path().join("fake-git"))
        .output()
        .unwrap();
    assert!(!output.status.success());
    let status = fixture.status();
    assert_eq!(status.unpushed, 7);
    assert!(!status.push_running);
    assert!(status.last_push_at.is_some());
    fixture.behave("");
    assert_eq!(fixture.store.push().unwrap(), PushOutcome::Ok);
    fixture.assert_caught_up();
}

#[test]
fn a_step_that_times_out_is_tried_smaller_down_to_one_commit() {
    for explicit in [true, false] {
        let fixture = Fixture::with_backlog(7);
        set_push_limits(
            &fixture.root,
            PushLimits {
                step_timeout: Duration::from_secs(2),
                ..limits()
            },
        );
        fixture.behave(&hang_above(1));
        if explicit {
            assert_eq!(fixture.store.push().unwrap(), PushOutcome::Ok);
        } else {
            fixture.background();
        }
        let sizes = fixture.sizes();
        assert_eq!(sizes[..2], [5, 1], "{sizes:?}");
        assert_eq!(sizes.iter().filter(|size| **size == 1).count(), 7);
        fixture.assert_caught_up();
    }
}

#[test]
fn a_push_counts_as_failed_once_a_single_commit_timed_out() {
    let fixture = Fixture::with_backlog(7);
    set_push_limits(
        &fixture.root,
        PushLimits {
            step_timeout: Duration::from_millis(700),
            smallest_step_timeout: Duration::from_millis(900),
            ..limits()
        },
    );
    fixture.behave(HANG);
    fixture.background();
    assert_eq!(fixture.sizes(), [5, 1, 1]);
    let status = fixture.status();
    assert_eq!(status.unpushed, 7);
    assert_eq!(
        status.last_push_error.as_deref(),
        Some("the git command timed out")
    );
    assert!(status.next_push_at.is_some());
    assert_eq!(fixture.state()["failures"], 1);
    assert_eq!(fixture.last_push_check(), CheckStatus::Warn);
}

#[test]
fn a_background_push_is_not_held_to_the_limit_of_a_write() {
    let fixture = Fixture::with_backlog(12);
    set_push_limits(
        &fixture.root,
        PushLimits {
            write_timeout: Duration::from_millis(300),
            ..limits()
        },
    );
    fixture.behave("sleep 1");
    fixture.background();
    assert_eq!(fixture.sizes(), [5, 5, 2]);
    fixture.assert_caught_up();
}

#[test]
fn a_write_on_commit_pushes_one_step_of_a_backlog() {
    let fixture = Fixture::with_backlog(8);
    fixture.set_push_without_pushing("on-commit");
    assert_eq!(fixture.write(1), Some(PushOutcome::Deferred));
    assert_eq!(fixture.sizes().len(), 1);
    assert!(fixture.status().unpushed > 0);
    assert_eq!(fixture.status().last_push_error, None);
    while fixture.write(2 + fixture.head_count()) != Some(PushOutcome::Ok) {
        assert!(fixture.sizes().len() < 10);
    }
    fixture.assert_caught_up();
}

#[test]
fn writes_on_commit_shrink_the_step_between_them_without_a_wait() {
    let fixture = Fixture::with_backlog(9);
    set_push_limits(
        &fixture.root,
        PushLimits {
            write_timeout: Duration::from_secs(3),
            ..limits()
        },
    );
    fixture.behave(&hang_above(1));
    fixture.set_push_without_pushing("on-commit");

    let begun = Instant::now();
    assert_eq!(fixture.write(1), Some(PushOutcome::Failed));
    assert!(begun.elapsed() < Duration::from_secs(8));
    assert_eq!(fixture.status().next_push_at, None);
    assert!(fixture.status().last_push_error.is_some());
    assert_eq!(fixture.write(2), Some(PushOutcome::Deferred));
    assert_eq!(fixture.sizes(), [5, 1]);
    assert_eq!(fixture.status().last_push_error, None);
}

#[test]
fn a_remote_that_gets_ahead_during_a_backlog_stops_the_push() {
    let fixture = Fixture::with_backlog(12);
    let foreign = fixture.add_foreign_commit();
    let next_on_store = git(&fixture.root, &["rev-parse", "HEAD~7"]);
    fixture.behave(&format!(
        "if [ $number -eq 2 ]; then
           foreign=$(GIT_AUTHOR_NAME=x GIT_AUTHOR_EMAIL=x@example.com GIT_COMMITTER_NAME=x \
             GIT_COMMITTER_EMAIL=x@example.com $real -C \"$remote\" commit-tree -p main -m foreign \
             '{foreign}^{{tree}}')
           $real -C \"$remote\" update-ref refs/heads/main $foreign
         fi"
    ));
    assert_eq!(
        fixture.store.push().unwrap_err().code,
        ErrorCode::RemoteAhead
    );
    assert_eq!(fixture.sizes().len(), 2);
    assert_eq!(
        git(&fixture.remote, &["rev-parse", "main~1"]),
        next_on_store
    );
    let status = fixture.status();
    assert!(status.remote_ahead);
    assert_eq!(status.unpushed, 7);
    assert!(status.last_push_error.is_some());
    assert_eq!(
        fixture.store.push().unwrap_err().code,
        ErrorCode::RemoteAhead
    );
    assert_eq!(fixture.sizes().len(), 2);
}

#[test]
fn a_head_that_leaves_the_branch_during_a_backlog_stops_the_push() {
    let fixture = Fixture::with_backlog(12);
    fixture.behave("$real -C \"$root\" checkout -q -b other 2>/dev/null");
    let error = fixture.store.push().unwrap_err();
    assert_eq!(error.code, ErrorCode::HeadOffBranch);
    assert_eq!(fixture.sizes(), [5]);
    let status = fixture.status();
    assert_eq!(status.unpushed, 7);
    assert_eq!(
        status.last_push_error.as_deref(),
        Some("HEAD is on other, the store pushes main")
    );
}

#[test]
fn commits_made_during_a_backlog_are_pushed_too() {
    let fixture = Fixture::with_backlog(12);
    fixture.behave(
        "if [ $number -le 3 ]; then $real -C \"$root\" -c user.name=x -c user.email=x@example.com \
         commit -q --allow-empty -m more; fi",
    );
    assert_eq!(fixture.store.push().unwrap(), PushOutcome::Ok);
    assert!(fixture.sizes().iter().all(|size| *size <= STEP + 1));
    fixture.assert_caught_up();
}

fn merge_side(fixture: &Fixture, side: &str, fork: &str, commits: usize) {
    let root = &fixture.root;
    git(root, &["checkout", "-q", "-b", side, fork]);
    for _ in 0..commits {
        git(root, &["commit", "-q", "--allow-empty", "-m", side]);
    }
    git(root, &["checkout", "-q", "main"]);
    git(root, &["merge", "-q", "--no-ff", "-m", "merge", side]);
}

#[test]
fn merges_in_a_backlog_do_not_break_the_steps() {
    let fixture = Fixture::with_backlog(6);
    merge_side(&fixture, "early", "HEAD~8", 3);
    fixture.write_many(7);
    merge_side(&fixture, "late", "HEAD~2", 9);
    fixture.write_many(6);
    let waiting = fixture.status().unpushed;
    assert_eq!(fixture.store.push().unwrap(), PushOutcome::Ok);
    let sizes = fixture.sizes();
    assert_eq!(sizes.iter().sum::<u64>(), waiting);
    assert_eq!(
        sizes
            .iter()
            .filter(|size| **size > STEP)
            .collect::<Vec<_>>(),
        [&10]
    );
    fixture.assert_caught_up();
}

#[test]
fn a_backlog_on_the_other_side_of_a_merged_remote_is_one_step() {
    let fixture = Fixture::with_backlog(8);
    let foreign = fixture.add_foreign_commit();
    git(
        &fixture.remote,
        &["update-ref", "refs/heads/main", &foreign],
    );
    git(
        &fixture.root,
        &["pull", "-q", "--no-rebase", "--no-edit", "origin", "main"],
    );
    set_push_limits(
        &fixture.root,
        PushLimits {
            step_timeout: Duration::from_millis(700),
            ..limits()
        },
    );
    fixture.behave("sleep 2");
    fixture.write_many(3);
    assert_eq!(fixture.store.push().unwrap(), PushOutcome::Ok);
    assert_eq!(fixture.sizes()[0], 9);
    fixture.assert_caught_up();
}

#[test]
fn a_missing_tracking_ref_is_recovered() {
    let fixture = Fixture::with_backlog(12);
    git(
        &fixture.root,
        &["update-ref", "-d", "refs/remotes/origin/main"],
    );
    assert!(fixture.status().unpushed > 12);
    assert_eq!(fixture.store.push().unwrap(), PushOutcome::Ok);
    assert_eq!(fixture.sizes(), [5, 5, 2]);
    fixture.assert_caught_up();
}

#[test]
fn a_stale_tracking_ref_never_looks_like_a_remote_that_is_ahead() {
    for on_commit in [false, true] {
        let fixture = Fixture::with_backlog(12);
        let landed = git(&fixture.root, &["rev-parse", "HEAD~4"]);
        git(
            &fixture.remote,
            &[
                "fetch",
                "-q",
                fixture.root.to_str().unwrap(),
                &format!("{landed}:refs/heads/main"),
            ],
        );
        assert_eq!(fixture.status().unpushed, 12);
        if on_commit {
            fixture.store.set_push(PushMode::OnCommit).unwrap();
            fixture.write(1);
        } else {
            fixture.background();
        }
        fixture.assert_caught_up();
    }
}

#[test]
fn a_push_cut_here_that_landed_there_counts_as_progress() {
    let fixture = Fixture::with_backlog(12);
    set_push_limits(
        &fixture.root,
        PushLimits {
            step_timeout: Duration::from_secs(3),
            ..limits()
        },
    );
    fixture.behave(&format!(
        "if [ $number -eq 1 ]; then
           $real -C \"$remote\" fetch -q \"$root\" \"$refspec\"; {HANG}
         fi"
    ));
    fixture.background();
    let sizes = fixture.sizes();
    assert_eq!(sizes[0], STEP);
    assert_eq!(sizes.iter().sum::<u64>(), 12, "{sizes:?}");
    fixture.assert_caught_up();
}

#[test]
fn a_tracking_ref_ahead_of_an_emptied_remote_is_recovered() {
    let fixture = Fixture::with_backlog(8);
    fixture.store.push().unwrap();
    fixture.forget_calls();
    git(&fixture.remote, &["update-ref", "-d", "refs/heads/main"]);
    fixture.write_many(2);
    set_push_limits(
        &fixture.root,
        PushLimits {
            step_timeout: Duration::from_secs(2),
            ..limits()
        },
    );
    let all = fixture.head_count();
    assert!(all > STEP);
    fixture.behave(&hang_above(STEP));
    fixture.background();
    assert_eq!(fixture.sizes()[1..].iter().sum::<u64>(), all);
    fixture.assert_caught_up();
}

#[test]
fn a_remote_without_a_fetch_refspec_still_shows_what_is_pushed() {
    let fixture = Fixture::with_backlog(12);
    git(
        &fixture.root,
        &["config", "--unset-all", "remote.origin.fetch"],
    );
    assert_eq!(fixture.store.push().unwrap(), PushOutcome::Ok);
    assert_eq!(fixture.sizes(), [5, 5, 2]);
    fixture.assert_caught_up();
}

#[test]
fn a_long_catch_up_is_not_a_stuck_push() {
    let fixture = Fixture::with_backlog(12);
    let stamps = fixture.dir.path().join("stamps");
    fixture.behave(&format!(
        "cat \"$root/.plaindb/push.lock\" >> '{}'; sleep 0.1",
        stamps.display()
    ));
    fixture.store.push().unwrap();
    let mut lines: Vec<String> = fs::read_to_string(stamps)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    lines.dedup();
    assert_eq!(lines.len(), 3, "{lines:?}");
}
