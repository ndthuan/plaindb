use std::fs;
use std::path::Path;
use std::process::Command;

use plaindb_core::{
    Dir, Doc, Durability, Format, IndexSpec, Op, Query, Result, Store, StoreConfig, Tx,
    discard_index_cache,
};
use serde_json::{Value, json};
use tempfile::TempDir;

struct Read {
    args: &'static [&'static str],
    whole: fn(&Store) -> Result<Value>,
}

fn notes_query() -> Query {
    Query {
        db: "app".to_owned(),
        coll: "notes".to_owned(),
        ..Query::default()
    }
}

fn found(store: &Store, query: Query) -> Result<Value> {
    let page = store.find(query)?;
    let docs: Vec<Value> = page
        .docs
        .into_iter()
        .map(|(doc, version)| json!({ "doc": doc, "version": version }))
        .collect();
    Ok(json!({ "docs": docs, "next_cursor": page.next_cursor }))
}

const READS: [Read; 7] = [
    Read {
        args: &["find", "app", "notes"],
        whole: |store| found(store, notes_query()),
    },
    Read {
        args: &[
            "find",
            "app",
            "notes",
            "--filter",
            r#"{"n":{"$gte":1}}"#,
            "--sort",
            "tag:desc",
            "--limit",
            "2",
        ],
        whole: |store| {
            found(
                store,
                Query {
                    filter: json!({ "n": { "$gte": 1 } }),
                    sort: vec![("tag".to_owned(), Dir::Desc)],
                    limit: Some(2),
                    ..notes_query()
                },
            )
        },
    },
    Read {
        args: &["count", "app", "notes"],
        whole: |store| Ok(json!({ "count": store.count("app", "notes", &Value::Null)? })),
    },
    Read {
        args: &["count", "app", "notes", "--group-by", "tag"],
        whole: |store| {
            let count = store.count("app", "notes", &Value::Null)?;
            let groups: Vec<Value> = store
                .count_by("app", "notes", "tag", &Value::Null)?
                .into_iter()
                .map(|(value, count)| json!({ "value": value, "count": count }))
                .collect();
            Ok(json!({ "count": count, "groups": groups }))
        },
    },
    Read {
        args: &["distinct", "app", "notes", "n"],
        whole: |store| Ok(json!({ "values": store.distinct("app", "notes", "n", &Value::Null)? })),
    },
    Read {
        args: &["collection", "schema", "get", "app", "notes"],
        whole: |store| Ok(json!({ "schema": store.collection_meta("app", "notes")?.schema })),
    },
    Read {
        args: &["index", "list", "app", "notes"],
        whole: |store| Ok(json!({ "indexes": store.collection_meta("app", "notes")?.indexes })),
    },
];

fn doc(value: Value) -> Doc {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

fn put(db: &str, coll: &str, id: &str, value: Value) -> Op {
    Op::Put {
        db: db.to_owned(),
        coll: coll.to_owned(),
        id: id.to_owned(),
        doc: doc(value),
        if_version: None,
    }
}

fn build(root: &Path) {
    let store = Store::init_with(
        root,
        StoreConfig {
            durability: Durability::Off,
            checkpoint_interval: 1_000,
            ..StoreConfig::default()
        },
    )
    .expect("the store initialises");
    for (db, coll) in [("app", "notes"), ("app", "logs"), ("side", "notes")] {
        if !store.list_dbs().expect("the dbs").contains(&db.to_owned()) {
            store.create_db(db).expect("a db");
        }
        store
            .create_collection(db, coll, Format::Json)
            .expect("a collection");
        store
            .apply(Tx::new(
                (0..6)
                    .map(|n| {
                        let tag = if n % 2 == 0 { "even" } else { "odd" };
                        put(
                            db,
                            coll,
                            &format!("n{n}"),
                            json!({ "n": n, "tag": tag, "of": coll }),
                        )
                    })
                    .collect(),
            ))
            .expect("documents are written");
    }
    store
        .set_indexes(
            "app",
            "notes",
            vec![IndexSpec::Field {
                field: "n".to_owned(),
                unique: false,
                multi: false,
            }],
        )
        .expect("an index");
    store
        .set_schema(
            "app",
            "notes",
            Some(json!({ "type": "object", "properties": { "n": { "type": "integer" } } })),
        )
        .expect("a schema");
}

fn run(root: &Path, args: &[&str]) -> (i32, Value, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_plaindb"))
        .arg("--store")
        .arg(root)
        .arg("--json")
        .args(args)
        .output()
        .expect("the binary runs");
    let stdout = String::from_utf8(output.stdout).expect("stdout is text");
    (
        output.status.code().expect("the binary exits"),
        serde_json::from_str(&stdout).expect("stdout is JSON"),
        String::from_utf8(output.stderr).expect("stderr is text"),
    )
}

fn succeed(root: &Path, args: &[&str]) -> Value {
    let (code, answer, stderr) = run(root, args);
    assert_eq!(code, 0, "{args:?}: {answer} {stderr}");
    answer["result"].clone()
}

fn whole_answer(root: &Path, read: &Read) -> Result<Value> {
    discard_index_cache(root);
    (read.whole)(&Store::open_reader(root)?)
}

fn assert_same_as_whole(root: &Path, read: &Read, state: &str) {
    let (code, answer, stderr) = run(root, read.args);
    let what = format!("{state}: {:?}: {stderr}", read.args);
    match whole_answer(root, read) {
        Ok(expected) => {
            assert_eq!(code, 0, "{what}");
            assert_eq!(answer["result"], expected, "{what}");
        }
        Err(error) => {
            assert_eq!(code, 1, "{what}");
            assert_eq!(
                answer["error"],
                json!({
                    "code": error.code.as_str(),
                    "message": error.message,
                    "details": error.details,
                }),
                "{what}"
            );
        }
    }
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).expect("a directory");
    for entry in fs::read_dir(from).expect("a directory reads") {
        let entry = entry.expect("an entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("a file type").is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).expect("a file is copied");
        }
    }
}

fn edit_by_hand(root: &Path) {
    let notes = root.join("app/notes");
    fs::write(notes.join("n1.json"), r#"{"n":41,"tag":"edited"}"#).expect("an edit");
    fs::write(notes.join("new.json"), r#"{"n":42,"tag":"new"}"#).expect("a new file");
    fs::write(notes.join("refused.json"), r#"{"n":"text"}"#).expect("a refused file");
    fs::write(notes.join("broken.json"), "{").expect("a broken file");
    fs::remove_file(notes.join("n2.json")).expect("a removed file");
}

fn leave_an_unfinished_journal(root: &Path) {
    let ahead = tempfile::tempdir().expect("a temp dir");
    copy_tree(root, ahead.path());
    let store = Store::open(ahead.path()).expect("the copy opens");
    store
        .apply(Tx::new(vec![
            put("app", "notes", "n1", json!({ "n": 77, "tag": "finished" })),
            put("app", "logs", "n1", json!({ "n": 77, "tag": "finished" })),
        ]))
        .expect("the documents are written");
    std::mem::forget(store);
    fs::copy(
        ahead.path().join(".plaindb/journal.jsonl"),
        root.join(".plaindb/journal.jsonl"),
    )
    .expect("the journal is copied");
}

#[test]
fn a_read_of_one_collection_answers_as_the_whole_store_does() {
    type Change = fn(&Path);
    let states: [(&str, Change); 7] = [
        ("no cache", discard_index_cache),
        ("a cache", |_| {}),
        ("a hand edit", edit_by_hand),
        ("a write by another process", |root| {
            succeed(
                root,
                &["put", "app", "notes", "n3", "--data", r#"{"n":99}"#],
            );
            succeed(root, &["delete", "app", "notes", "n4"]);
        }),
        ("an index added by another process", |root| {
            edit_by_hand(root);
            succeed(root, &["count", "app", "notes"]);
            succeed(root, &["index", "add", "app", "notes", "--field", "tag"]);
        }),
        ("an unfinished journal", leave_an_unfinished_journal),
        ("a damaged cache", |root| {
            fs::write(root.join(".plaindb/index-cache/app/notes.bin"), "damaged")
                .expect("the cache is damaged");
        }),
    ];
    for (state, change) in states {
        for read in &READS {
            let dir = TempDir::new().expect("a temp dir");
            build(dir.path());
            drop(Store::open(dir.path()).expect("the store opens"));
            change(dir.path());
            assert_same_as_whole(dir.path(), read, state);
        }
    }
}

#[test]
fn an_unfinished_journal_is_finished_by_a_read_of_one_collection() {
    let dir = TempDir::new().expect("a temp dir");
    build(dir.path());
    leave_an_unfinished_journal(dir.path());
    let filter = r#"{"tag":"finished"}"#;
    let count = succeed(dir.path(), &["count", "app", "notes", "--filter", filter]);
    assert_eq!(count["count"], 1);
    let other = fs::read_to_string(dir.path().join("app/logs/n1.json")).expect("the other file");
    assert!(other.contains("finished"), "{other}");
}

#[test]
fn a_read_of_one_collection_fails_as_the_whole_store_does() {
    type Change = fn(&Path);
    let states: [(&str, Change); 9] = [
        ("a missing db", |root| {
            fs::remove_dir_all(root.join("app")).expect("removed");
        }),
        ("a missing collection", |root| {
            fs::remove_dir_all(root.join("app/notes")).expect("removed");
        }),
        ("a collection with no meta file", |root| {
            fs::remove_file(root.join("app/notes/_meta.json")).expect("removed");
        }),
        ("an unreadable db file", |root| {
            fs::write(root.join("app/_db.json"), "nope").expect("written");
        }),
        ("a db format newer than this build", |root| {
            fs::write(root.join("app/_db.json"), r#"{"format":99}"#).expect("written");
        }),
        ("an unreadable meta file", |root| {
            fs::write(root.join("app/notes/_meta.json"), "nope").expect("written");
        }),
        ("an invalid schema", |root| {
            fs::write(
                root.join("app/notes/_meta.json"),
                r#"{"format":"json","schema":{"type":"nope"}}"#,
            )
            .expect("written");
        }),
        ("a store format newer than this build", |root| {
            fs::write(root.join("_store.json"), r#"{"format":99}"#).expect("written");
        }),
        ("no store", |root| {
            fs::remove_file(root.join("_store.json")).expect("removed");
        }),
    ];
    for (state, change) in states {
        for read in &READS {
            let dir = TempDir::new().expect("a temp dir");
            build(dir.path());
            change(dir.path());
            assert_same_as_whole(dir.path(), read, state);
        }
    }
}

#[test]
fn the_first_mistake_of_a_command_is_the_one_it_reports() {
    let dir = TempDir::new().expect("a temp dir");
    build(dir.path());
    let cases: [(&[&str], &str); 7] = [
        (
            &["count", "nowhere", "notes", "--filter", "{"],
            "invalid_query",
        ),
        (
            &["find", "app", "nowhere", "--sort", ":desc"],
            "invalid_query",
        ),
        (
            &["find", "../app", "notes", "--filter", "{"],
            "invalid_query",
        ),
        (&["find", "../app", "notes"], "invalid_name"),
        (&["find", "app", "No/tes"], "invalid_name"),
        (&["index", "list", "app", "../notes"], "invalid_name"),
        (&["distinct", "nowhere", "notes", "n"], "not_found"),
    ];
    for (args, expected) in cases {
        let (code, answer, _) = run(dir.path(), args);
        assert_eq!(code, 1, "{args:?}");
        assert_eq!(answer["error"]["code"], expected, "{args:?}: {answer}");
    }
}

#[test]
fn a_broken_other_db_or_collection_does_not_fail_a_read() {
    for read in &READS {
        let dir = TempDir::new().expect("a temp dir");
        build(dir.path());
        let expected = whole_answer(dir.path(), read).expect("the store is sound");
        fs::write(dir.path().join("side/_db.json"), r#"{"format":99}"#).expect("written");
        fs::write(dir.path().join("app/logs/_meta.json"), "nope").expect("written");
        assert_eq!(succeed(dir.path(), read.args), expected, "{:?}", read.args);
        let (code, answer, _) = run(dir.path(), &["status"]);
        assert_eq!(code, 1);
        assert_eq!(answer["error"]["code"], "unsupported_format");
    }
}

#[test]
fn a_read_leaves_the_cache_of_the_other_collections_as_it_is() {
    let dir = TempDir::new().expect("a temp dir");
    build(dir.path());
    drop(Store::open(dir.path()).expect("the store opens"));
    let cache = dir.path().join(".plaindb/index-cache");
    let others = [cache.join("app/logs.bin"), cache.join("side/notes.bin")];
    fs::write(&others[0], "damaged").expect("written");
    let before = others
        .each_ref()
        .map(|path| fs::read(path).expect("a cache"));
    fs::write(dir.path().join("app/logs/more.json"), "{}").expect("written");
    for read in &READS {
        let notes = cache.join("app/notes.bin");
        fs::remove_file(&notes).expect("the cache is removed");
        succeed(dir.path(), read.args);
        assert!(notes.exists(), "{:?}", read.args);
        let after = others
            .each_ref()
            .map(|path| fs::read(path).expect("a cache"));
        assert_eq!(after, before, "{:?}", read.args);
    }
}
