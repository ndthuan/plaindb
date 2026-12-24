use std::io::ErrorKind;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use gix::ObjectId;

use super::command::{rejected_as_behind, run_git};
use super::push::{PushLock, PushState, check_head_branch, read_state, truncated, write_state};
use super::route::{Route, Step};
use super::{git_error, head_id, open};
use crate::config::StoreConfig;
use crate::error::{ErrorCode, Result};
use crate::hooks;

const EXPLICIT_ATTEMPTS: u32 = 3;
const FIRST_BACKOFF: Duration = Duration::from_secs(2);
const LOCAL_TIMEOUT: Duration = Duration::from_secs(10);
const STEP_FACTOR: u64 = 4;
const QUICK_FRACTION: u32 = 4;

#[derive(Debug, Clone, Copy)]
pub struct PushLimits {
    pub step_commits: u64,
    pub step_timeout: Duration,
    pub smallest_step_timeout: Duration,
    pub write_timeout: Duration,
    pub ask_timeout: Duration,
}

impl Default for PushLimits {
    fn default() -> Self {
        Self {
            step_commits: 200,
            step_timeout: Duration::from_secs(60),
            smallest_step_timeout: Duration::from_secs(300),
            write_timeout: Duration::from_secs(10),
            ask_timeout: Duration::from_secs(10),
        }
    }
}

pub(super) fn limits(root: &Path) -> PushLimits {
    hooks::push_limits(root).unwrap_or_default()
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Mode {
    AfterWrite { deadline: Instant },
    Background,
    Explicit,
}

impl Mode {
    pub(super) fn after_write(root: &Path) -> Self {
        Self::AfterWrite {
            deadline: Instant::now() + limits(root).write_timeout,
        }
    }

    pub(super) fn has_time_for_newer_commits(self, root: &Path) -> bool {
        match self {
            Self::AfterWrite { deadline } => {
                deadline.saturating_duration_since(Instant::now()) * 2 > limits(root).write_timeout
            }
            Self::Background | Self::Explicit => true,
        }
    }

    fn is_waited_for(self) -> bool {
        matches!(self, Self::AfterWrite { .. })
    }
}

pub(super) enum Delivered {
    Head(Option<ObjectId>),
    Part,
    RemoteAhead,
    GitNotFound,
    Failed(String),
}

enum Attempt {
    Pushed,
    Rejected(String),
    TimedOut(String),
    Missing,
    Failed(String),
}

enum Answer {
    Silent,
    Same,
    FurtherOn,
    Foreign,
}

pub(super) fn head_commit(root: &Path) -> Result<Option<ObjectId>> {
    head_id(&open(root)?)
}

fn tracking_name(config: &StoreConfig) -> String {
    format!("refs/remotes/{}/{}", config.remote, config.branch)
}

pub(super) fn tracked_tip(
    repo: &gix::Repository,
    config: &StoreConfig,
) -> Result<Option<ObjectId>> {
    Ok(repo
        .try_find_reference(tracking_name(config).as_str())
        .map_err(git_error)?
        .and_then(|mut reference| reference.peel_to_id().ok())
        .map(gix::Id::detach))
}

struct Delivery<'a> {
    root: &'a Path,
    config: &'a StoreConfig,
    lock: &'a PushLock,
    mode: Mode,
    limits: PushLimits,
    head: Option<ObjectId>,
    remote_tip: Option<ObjectId>,
    route: Option<Route>,
}

impl Delivery<'_> {
    fn update_state(&self, change: impl FnOnce(&mut PushState)) -> Result<()> {
        let mut state = read_state(self.root)?;
        let before = state.clone();
        change(&mut state);
        if state == before {
            return Ok(());
        }
        write_state(self.root, &state)
    }

    fn step_commits(&self) -> Result<u64> {
        Ok(read_state(self.root)?
            .step_commits
            .map_or(self.limits.step_commits, |size| {
                size.clamp(1, self.limits.step_commits)
            }))
    }

    fn time_for(&self, limit: Duration) -> Duration {
        match self.mode {
            Mode::AfterWrite { deadline } => {
                limit.min(deadline.saturating_duration_since(Instant::now()))
            }
            Mode::Background | Mode::Explicit => limit,
        }
    }

    fn push_limit(&self) -> Duration {
        match self.mode {
            Mode::AfterWrite { .. } => self.limits.write_timeout,
            Mode::Background | Mode::Explicit => self.limits.step_timeout,
        }
    }

    fn push_time(&self, patient: bool) -> Duration {
        self.time_for(if patient {
            self.limits.smallest_step_timeout
        } else {
            self.push_limit()
        })
    }

    fn ask_time(&self) -> Duration {
        match self.mode {
            Mode::AfterWrite { .. } => self.time_for(self.limits.ask_timeout) / 2,
            Mode::Background | Mode::Explicit => self.limits.ask_timeout,
        }
    }

    fn see_head(&mut self) -> Result<()> {
        let head = head_commit(self.root)?;
        if head != self.head || self.route.is_none() {
            self.head = head;
            self.plan()?;
        }
        Ok(())
    }

    fn plan(&mut self) -> Result<()> {
        self.route = match self.head {
            Some(head) => Route::find(&open(self.root)?, head, self.remote_tip)?,
            None => None,
        };
        Ok(())
    }

    fn commits_left(&self) -> u64 {
        self.route.as_ref().map_or(0, Route::commits_left)
    }

    fn next_step(&self) -> Result<Option<Step>> {
        let size = self.step_commits()?;
        Ok(self.route.as_ref().and_then(|route| route.next(size)))
    }

    fn attempt(&self, step: Option<Step>, timeout: Duration) -> Attempt {
        let branch = format!("refs/heads/{}", self.config.branch);
        let refspec = match step {
            Some(step) if !step.last => format!("{}:{branch}", step.target),
            _ => format!("{branch}:{branch}"),
        };
        match run_git(
            self.root,
            &["push", "--porcelain", "--", &self.config.remote, &refspec],
            timeout,
        ) {
            Ok(run) if run.success => Attempt::Pushed,
            Ok(run) if run.timed_out => Attempt::TimedOut(run.stderr),
            Ok(run) if rejected_as_behind(&run.stdout) => Attempt::Rejected(truncated(&run.stderr)),
            Ok(run) => Attempt::Failed(truncated(&run.stderr)),
            Err(source) if source.kind() == ErrorKind::NotFound => Attempt::Missing,
            Err(source) => Attempt::Failed(truncated(&source.to_string())),
        }
    }

    fn track(&self, tip: Option<ObjectId>) {
        let name = tracking_name(self.config);
        let id = tip.map(|id| id.to_string());
        let args = match &id {
            Some(id) => vec!["update-ref", &name, id],
            None => vec!["update-ref", "-d", &name],
        };
        let _ = run_git(self.root, &args, LOCAL_TIMEOUT);
    }

    fn tip_on_remote(&self) -> Option<Option<ObjectId>> {
        let push_url = open(self.root).ok().and_then(|repo| {
            repo.config_snapshot()
                .string(format!("remote.{}.pushurl", self.config.remote).as_str())
                .map(|url| url.to_string())
        });
        let remote = push_url.as_ref().unwrap_or(&self.config.remote);
        let branch = format!("refs/heads/{}", self.config.branch);
        let run = run_git(
            self.root,
            &["ls-remote", "--", remote, &branch],
            self.ask_time(),
        )
        .ok()
        .filter(|run| run.success)?;
        let listed = run
            .stdout
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .find(|(_, name)| *name == branch);
        match listed {
            Some((id, _)) => ObjectId::from_hex(id.as_bytes()).ok().map(Some),
            None => Some(None),
        }
    }

    fn ask_remote(&mut self) -> Result<Answer> {
        let Some(tip) = self.tip_on_remote() else {
            return Ok(Answer::Silent);
        };
        self.update_state(|state| state.check_remote = false)?;
        if tip == self.remote_tip {
            return Ok(Answer::Same);
        }
        let left_before = self.route.as_ref().map(Route::commits_left);
        self.remote_tip = tip;
        self.plan()?;
        if self.route.is_none() {
            return Ok(Answer::Foreign);
        }
        self.track(tip);
        if left_before.is_some_and(|before| self.commits_left() < before) {
            self.update_state(PushState::mark_progress)?;
            return Ok(Answer::FurtherOn);
        }
        Ok(Answer::Same)
    }

    fn land(&mut self, step: Option<Step>, took: Duration) -> Result<()> {
        let quick = took * QUICK_FRACTION < self.push_limit();
        let full = self.limits.step_commits;
        self.update_state(|state| {
            state.mark_pushed();
            state.check_remote = false;
            if quick {
                state.step_commits = state
                    .step_commits
                    .map(|size| size.saturating_mul(STEP_FACTOR))
                    .filter(|size| *size < full);
            }
        })?;
        let partial = step.filter(|step| !step.last);
        let target = partial.map_or(self.head, |step| Some(step.target));
        let tracked = tracked_tip(&open(self.root)?, self.config)?;
        if tracked == target || partial.is_none() && self.is_past(tracked)? {
            self.remote_tip = tracked;
        } else {
            self.track(target);
            self.remote_tip = target;
        }
        if let (Some(route), Some(target)) = (&mut self.route, target) {
            route.advance_to(target);
        }
        Ok(())
    }

    fn is_past(&self, tracked: Option<ObjectId>) -> Result<bool> {
        let (Some(tracked), Some(head)) = (tracked, self.head) else {
            return Ok(false);
        };
        let route = Route::find(&open(self.root)?, tracked, Some(head));
        Ok(route.is_ok_and(|route| route.is_some()))
    }

    fn shrink(&self, step: Step) -> Result<()> {
        self.update_state(|state| {
            state.step_commits = Some((step.commits / STEP_FACTOR).max(1));
        })
    }

    fn give_up(&self, text: String) -> Result<Delivered> {
        self.update_state(|state| match self.mode {
            Mode::Explicit => state.last_push_error = Some(text.clone()),
            Mode::AfterWrite { .. } | Mode::Background => state.mark_failed(text.clone()),
        })?;
        Ok(Delivered::Failed(text))
    }

    fn remote_ahead(&self, text: String) -> Result<Delivered> {
        self.update_state(|state| {
            state.remote_ahead = true;
            state.last_push_error = Some(text);
        })?;
        Ok(Delivered::RemoteAhead)
    }

    fn run(&mut self) -> Result<Delivered> {
        self.see_head()?;
        let is_backlog = self.commits_left() > self.step_commits()?;
        if read_state(self.root)?.check_remote || is_backlog && !self.mode.is_waited_for() {
            self.ask_remote()?;
        }
        let mut failures = 0;
        let mut backoff = FIRST_BACKOFF;
        let mut patient = false;
        loop {
            check_head_branch(self.root, self.config)?;
            self.see_head()?;
            self.lock.stamp()?;
            let step = self.next_step()?;
            let is_last = step.is_none_or(|step| step.last);
            let divisible = step.filter(|step| !step.smallest);
            let begun = Instant::now();
            let failure = match self.attempt(step, self.push_time(patient)) {
                Attempt::Pushed => {
                    self.land(step, begun.elapsed())?;
                    failures = 0;
                    backoff = FIRST_BACKOFF;
                    patient = false;
                    if is_last {
                        if head_commit(self.root)? == self.head
                            || !self.mode.has_time_for_newer_commits(self.root)
                        {
                            return Ok(Delivered::Head(self.head));
                        }
                    } else if self.mode.is_waited_for() {
                        return Ok(Delivered::Part);
                    }
                    continue;
                }
                Attempt::Missing => {
                    self.update_state(|state| {
                        state.last_push_error = Some(ErrorCode::GitNotFound.as_str().to_owned());
                    })?;
                    return Ok(Delivered::GitNotFound);
                }
                Attempt::Rejected(text) if is_last => return self.remote_ahead(text),
                Attempt::Rejected(text) => match self.ask_remote()? {
                    Answer::FurtherOn => continue,
                    Answer::Foreign => return self.remote_ahead(text),
                    Answer::Same | Answer::Silent => text,
                },
                Attempt::TimedOut(text) => {
                    self.update_state(|state| {
                        state.check_remote = true;
                        state.last_push_error = Some(text.clone());
                    })?;
                    if let Some(step) = divisible {
                        self.shrink(step)?;
                        if self.mode.is_waited_for() {
                            return Ok(Delivered::Failed(text));
                        }
                        self.ask_remote()?;
                        continue;
                    }
                    if self.mode.is_waited_for() {
                        return self.give_up(text);
                    }
                    match self.ask_remote()? {
                        Answer::FurtherOn => continue,
                        Answer::Same | Answer::Foreign if !patient => {
                            patient = true;
                            continue;
                        }
                        _ => return self.give_up(text),
                    }
                }
                Attempt::Failed(text) => {
                    if !self.mode.is_waited_for()
                        && !matches!(self.ask_remote()?, Answer::Silent)
                        && let Some(step) = divisible
                    {
                        self.shrink(step)?;
                    }
                    text
                }
            };
            failures += 1;
            if !matches!(self.mode, Mode::Explicit) || failures >= EXPLICIT_ATTEMPTS {
                return self.give_up(failure);
            }
            self.update_state(|state| state.last_push_error = Some(failure))?;
            thread::sleep(backoff);
            backoff *= 2;
        }
    }
}

pub(super) fn deliver(
    root: &Path,
    config: &StoreConfig,
    lock: &PushLock,
    mode: Mode,
) -> Result<Delivered> {
    Delivery {
        root,
        config,
        lock,
        mode,
        limits: limits(root),
        head: None,
        remote_tip: tracked_tip(&open(root)?, config)?,
        route: None,
    }
    .run()
}
