#![cfg(feature = "test-hooks")]

use std::fs;
use std::path::Path;

use plaindb_core::cache;
use plaindb_core::cache::testing::{
    cache_path, changes_path, load, stored_generation, usable_at_revision,
};
use plaindb_core::scan::full_scan;
use plaindb_core::{Dir, Doc, Format, IndexSpec, Op, Query, Store, Tx};
use plaindb_core::{Durability, StoreConfig};
use serde_json::{Value, json};
use tempfile::TempDir;

fn doc(value: Value) -> Doc {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

fn indexes() -> Vec<IndexSpec> {
    vec![
        IndexSpec::Field {
            field: "email".to_owned(),
            unique: true,
            multi: false,
        },
        IndexSpec::Field {
            field: "tags".to_owned(),
            unique: false,
            multi: true,
        },
        IndexSpec::Text {
            text: vec!["title".to_owned()],
            fold: false,
        },
    ]
}

fn populate(root: &Path) {
    let store = Store::init_with(
        root,
        StoreConfig {
            durability: Durability::Off,
            ..StoreConfig::default()
        },
    )
    .unwrap();
    store.create_db("main").unwrap();
    for (name, format) in [
        ("people", Format::Json),
        ("notes", Format::Md),
        ("plans", Format::Yaml),
    ] {
        store.create_collection("main", name, format).unwrap();
        store.set_indexes("main", name, indexes()).unwrap();
        let ops = (0..60)
            .map(|n| Op::Insert {
                db: "main".to_owned(),
                coll: name.to_owned(),
                id: Some(format!("d{n:03}")),
                doc: doc(json!({
                    "email": format!("user{n}@example.com"),
                    "title": format!("report number {n} about harbour {}", n % 7),
                    "tags": [format!("t{}", n % 4), "all"],
                    "n": n,
                    "body": format!("text of {n}"),
                })),
            })
            .collect();
        store.apply(Tx::new(ops)).unwrap();
    }
}

fn find(store: &Store, coll: &str, filter: Value) -> Vec<(Doc, String)> {
    store
        .find(Query {
            db: "main".to_owned(),
            coll: coll.to_owned(),
            filter,
            sort: vec![("n".to_owned(), Dir::Asc)],
            limit: Some(1000),
            ..Query::default()
        })
        .unwrap()
        .docs
}

fn answers(store: &Store) -> Vec<Vec<(Doc, String)>> {
    let mut all = Vec::new();
    for coll in ["people", "notes", "plans"] {
        for filter in [
            json!({"email": "user7@example.com"}),
            json!({"tags": "t2"}),
            json!({"n": {"$gte": 10, "$lt": 20}}),
            json!({"$text": "harbour 3"}),
            Value::Null,
        ] {
            all.push(find(store, coll, filter));
        }
    }
    all
}

#[test]
fn cached_open_matches_a_full_scan() {
    let dir = TempDir::new().unwrap();
    populate(dir.path());
    let reference = full_scan(dir.path()).unwrap();
    let cached = load(dir.path()).expect("the cache was written");
    assert_eq!(cached.generation, reference.generation);
    let from_cache = Store::open(dir.path()).unwrap();
    let from_cache_answers = answers(&from_cache);
    drop(from_cache);
    cache::discard(dir.path());
    let from_scan = Store::open(dir.path()).unwrap();
    assert_eq!(from_cache_answers, answers(&from_scan));
    let snapshot = from_scan.snapshot();
    for (db, db_snapshot) in reference.dbs.iter() {
        for (name, collection) in db_snapshot.collections.iter() {
            let found = &snapshot.dbs.get(db).unwrap().collections.get(name).unwrap();
            assert_eq!(found.files, collection.files);
        }
    }
}

#[test]
fn a_hand_edit_after_the_cache_was_written_is_seen() {
    let dir = TempDir::new().unwrap();
    populate(dir.path());
    assert!(load(dir.path()).is_some());
    let path = dir.path().join("main/people/d005.json");
    let mut edited: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    edited["email"] = json!("edited-address@example.com");
    fs::write(&path, serde_json::to_vec_pretty(&edited).unwrap()).unwrap();
    fs::remove_file(dir.path().join("main/people/d006.json")).unwrap();
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(
        find(
            &store,
            "people",
            json!({"email": "edited-address@example.com"})
        )
        .len(),
        1
    );
    assert!(find(&store, "people", json!({"email": "user5@example.com"})).is_empty());
    assert!(store.get("main", "people", "d006").unwrap().is_none());
    assert_eq!(store.list_ids("main", "people").unwrap().len(), 59);
}

#[test]
fn a_truncated_cache_is_ignored_and_replaced() {
    let dir = TempDir::new().unwrap();
    populate(dir.path());
    let path = cache_file(dir.path());
    let bytes = fs::read(&path).unwrap();
    fs::write(&path, &bytes[..bytes.len() / 2]).unwrap();
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(store.list_ids("main", "notes").unwrap().len(), 60);
    assert_eq!(find(&store, "people", json!({"tags": "t1"})).len(), 15);
    assert!(load(dir.path()).is_some());
}

#[test]
fn garbage_in_the_cache_is_ignored() {
    let dir = TempDir::new().unwrap();
    populate(dir.path());
    let path = cache_path(dir.path(), "main", "plans");
    fs::write(&path, b"not a cache at all").unwrap();
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(store.list_ids("main", "plans").unwrap().len(), 60);
    assert!(load(dir.path()).is_some());
}

#[test]
fn changing_a_meta_file_invalidates_the_cache() {
    let dir = TempDir::new().unwrap();
    populate(dir.path());
    assert!(load(dir.path()).is_some());
    let path = dir.path().join("main/people/_meta.json");
    let mut meta: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    meta["indexes"] = json!([{"field": "n"}]);
    fs::write(&path, serde_json::to_vec_pretty(&meta).unwrap()).unwrap();
    assert!(load(dir.path()).is_none());
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(find(&store, "people", json!({"n": 12})).len(), 1);
    assert!(load(dir.path()).is_some());
}

#[test]
fn a_dropped_store_whose_generation_moved_refreshes_the_cache() {
    let dir = TempDir::new().unwrap();
    populate(dir.path());
    let store = Store::open(dir.path()).unwrap();
    store
        .apply(Tx::new(vec![Op::Delete {
            db: "main".to_owned(),
            coll: "people".to_owned(),
            id: "d001".to_owned(),
            if_version: None,
        }]))
        .unwrap();
    let generation = store.generation();
    drop(store);
    assert_eq!(load(dir.path()).unwrap().generation, generation);
}

fn cache_file(root: &Path) -> std::path::PathBuf {
    cache_path(root, "main", "people")
}

fn str8_end(bytes: &[u8], at: usize) -> usize {
    assert_eq!(bytes[at], 0xd9, "a str8 at {at}");
    at + 2 + usize::from(bytes[at + 1])
}

fn uint_end(bytes: &[u8], at: usize) -> usize {
    match bytes[at] {
        0x00..=0x7f => at + 1,
        0xcc => at + 2,
        0xcd => at + 3,
        0xce => at + 5,
        0xcf => at + 9,
        other => panic!("not an unsigned integer: {other:#x}"),
    }
}

fn as_format_one(bytes: &[u8]) -> Vec<u8> {
    let fields = usize::from(bytes[0] & 0x0f);
    let generation_at = uint_end(bytes, 1);
    let hash_at = uint_end(bytes, generation_at);
    let mut end = str8_end(bytes, hash_at);
    if fields == 5 {
        end = str8_end(bytes, uint_end(bytes, end));
    }
    let mut old = vec![0x93, 0x01];
    old.extend_from_slice(&bytes[generation_at..str8_end(bytes, hash_at)]);
    old.extend_from_slice(&bytes[end..]);
    old
}

#[test]
fn a_cache_with_a_changed_body_byte_is_ignored() {
    let dir = TempDir::new().unwrap();
    populate(dir.path());
    let path = cache_file(dir.path());
    let mut bytes = fs::read(&path).unwrap();
    let needle = b"user7@example.com";
    let at = bytes
        .windows(needle.len())
        .position(|window| window == needle)
        .expect("the address is in the cache");
    bytes[at] = b'v';
    fs::write(&path, &bytes).unwrap();
    assert!(load(dir.path()).is_none());
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(
        find(&store, "people", json!({"email": "user7@example.com"})).len(),
        1
    );
    assert!(find(&store, "people", json!({"email": "vser7@example.com"})).is_empty());
    drop(store);
    assert!(load(dir.path()).is_some());
}

#[test]
fn a_cache_from_another_decoder_revision_is_ignored() {
    let dir = TempDir::new().unwrap();
    populate(dir.path());
    assert!(usable_at_revision(dir.path(), cache::DECODER_REVISION));
    assert!(!usable_at_revision(dir.path(), cache::DECODER_REVISION + 1));
}

#[test]
fn a_format_one_cache_is_ignored() {
    let dir = TempDir::new().unwrap();
    populate(dir.path());
    let path = cache_file(dir.path());
    let old = as_format_one(&fs::read(&path).unwrap());
    fs::write(&path, &old).unwrap();
    assert!(stored_generation(dir.path(), "main", "people").is_none());
    assert!(load(dir.path()).is_none());
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(store.list_ids("main", "people").unwrap().len(), 60);
    assert_eq!(find(&store, "notes", json!({"tags": "t1"})).len(), 15);
    drop(store);
    assert!(load(dir.path()).is_some());
}

fn changes_file(root: &Path) -> std::path::PathBuf {
    changes_path(root, "main", "people")
}

fn write_three(root: &Path, body: &str) -> u64 {
    let store = Store::open(root).unwrap();
    store
        .apply(Tx::new(vec![
            Op::Insert {
                db: "main".to_owned(),
                coll: "people".to_owned(),
                id: Some("fresh".to_owned()),
                doc: doc(json!({
                    "email": "fresh@example.com",
                    "title": "a fresh harbour report",
                    "tags": ["t9"],
                    "n": 900,
                    "body": body,
                })),
            },
            Op::Delete {
                db: "main".to_owned(),
                coll: "people".to_owned(),
                id: "d001".to_owned(),
                if_version: None,
            },
            Op::Patch {
                db: "main".to_owned(),
                coll: "notes".to_owned(),
                id: "d002".to_owned(),
                patch: json!({"tags": ["patched"]}),
                if_version: None,
            },
        ]))
        .unwrap();
    store.generation()
}

fn scanned_answers(root: &Path) -> Vec<Vec<(Doc, String)>> {
    let copy = TempDir::new().unwrap();
    let status = std::process::Command::new("cp")
        .arg("-R")
        .arg(format!("{}/.", root.display()))
        .arg(copy.path())
        .status()
        .unwrap();
    assert!(status.success());
    cache::discard(copy.path());
    answers(&Store::open(copy.path()).unwrap())
}

#[test]
fn a_write_appends_its_changes_and_leaves_the_cache_file_alone() {
    let dir = TempDir::new().unwrap();
    populate(dir.path());
    let whole = fs::read(cache_file(dir.path())).unwrap();
    assert!(!changes_file(dir.path()).exists());
    let plans = stored_generation(dir.path(), "main", "plans");
    let generation = write_three(dir.path(), "short");
    assert_eq!(fs::read(cache_file(dir.path())).unwrap(), whole);
    assert!(changes_file(dir.path()).exists());
    for (name, expected) in [
        ("people", Some(generation)),
        ("notes", Some(generation)),
        ("plans", plans),
    ] {
        assert_eq!(stored_generation(dir.path(), "main", name), expected);
    }
    let cached = load(dir.path()).unwrap();
    assert_eq!(cached.generation, generation);
    let people = &cached.dbs["main"].collections["people"];
    assert!(people.readable("fresh").is_some());
    assert!(people.readable("d001").is_none());
    assert_eq!(
        cached.dbs["main"].collections["notes"]
            .readable("d002")
            .unwrap()
            .doc["tags"],
        json!(["patched"])
    );
    let expected = scanned_answers(dir.path());
    assert_eq!(answers(&Store::open(dir.path()).unwrap()), expected);
    assert_eq!(fs::read(cache_file(dir.path())).unwrap(), whole);
}

#[test]
fn a_damaged_tail_of_the_changes_is_left_out() {
    let dir = TempDir::new().unwrap();
    populate(dir.path());
    let base = stored_generation(dir.path(), "main", "people");
    write_three(dir.path(), "short");
    let path = changes_file(dir.path());
    let mut bytes = fs::read(&path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xff;
    fs::write(&path, &bytes).unwrap();
    assert_eq!(stored_generation(dir.path(), "main", "people"), base);
    let expected = scanned_answers(dir.path());
    let opened = Store::open(dir.path()).unwrap();
    assert_eq!(answers(&opened), expected);
    let generation = opened.generation();
    drop(opened);
    assert!(!changes_file(dir.path()).exists());
    assert_eq!(load(dir.path()).unwrap().generation, generation);
}

#[test]
fn changes_past_their_room_rewrite_the_cache() {
    let dir = TempDir::new().unwrap();
    populate(dir.path());
    let whole = fs::read(cache_file(dir.path())).unwrap();
    let generation = write_three(dir.path(), &"long ".repeat(80_000));
    assert_ne!(fs::read(cache_file(dir.path())).unwrap(), whole);
    assert!(!changes_file(dir.path()).exists());
    assert_eq!(load(dir.path()).unwrap().generation, generation);
}

#[test]
fn discarding_the_cache_removes_its_changes() {
    let dir = TempDir::new().unwrap();
    populate(dir.path());
    write_three(dir.path(), "short");
    cache::discard(dir.path());
    assert!(!cache_file(dir.path()).exists());
    assert!(!changes_file(dir.path()).exists());
}

#[test]
fn a_store_kept_open_appends_its_changes_as_it_writes() {
    let dir = TempDir::new().unwrap();
    populate(dir.path());
    let store = Store::open(dir.path()).unwrap();
    let start = store.generation();
    for n in 0..300 {
        store
            .apply(Tx::new(vec![Op::Insert {
                db: "main".to_owned(),
                coll: "plans".to_owned(),
                id: Some(format!("kept{n:03}")),
                doc: doc(json!({"email": format!("kept{n}@example.com"), "n": n})),
            }]))
            .unwrap();
    }
    let stored = stored_generation(dir.path(), "main", "plans").unwrap();
    assert!(stored > start, "{stored} is past {start}");
    let cached = load(dir.path()).unwrap();
    assert!(
        cached.dbs["main"].collections["plans"]
            .readable("kept200")
            .is_some()
    );
}
