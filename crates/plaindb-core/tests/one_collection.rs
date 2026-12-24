#![cfg(feature = "test-hooks")]

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use plaindb_core::cache::WHOLE_STORE_FILES;
use plaindb_core::cache::testing::{cache_path, changes_path, load, stored_generation};
use plaindb_core::{
    Doc, Durability, ErrorCode, Format, Op, Store, StoreConfig, Tx, examined_entry_count,
};
use serde_json::{Value, json};

const WRITER: &str = env!("CARGO_BIN_EXE_plaindb-test-writer");

fn doc(value: Value) -> Doc {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

fn fill(store: &Store, coll: &str, count: u64) {
    let ops = (0..count)
        .map(|n| Op::Put {
            db: "main".to_owned(),
            coll: coll.to_owned(),
            id: format!("d{n}"),
            doc: doc(json!({ "v": 0 })),
            if_version: None,
        })
        .collect();
    store.apply(Tx::new(ops)).unwrap();
}

fn store_of(root: &Path, git: bool, items: u64, others: u64) -> Store {
    let store = Store::init_with(
        root,
        StoreConfig {
            git,
            durability: Durability::Off,
            ..StoreConfig::default()
        },
    )
    .unwrap();
    store.create_db("main").unwrap();
    for (coll, count) in [("items", items), ("others", others)] {
        store.create_collection("main", coll, Format::Json).unwrap();
        fill(&store, coll, count);
    }
    store
}

fn items_reader(root: &Path) -> Store {
    Store::open_collection_reader(root, "main", "items").unwrap()
}

fn count(store: &Store) -> u64 {
    store.count("main", "items", &Value::Null).unwrap()
}

fn old_cache_files(root: &Path) -> [std::path::PathBuf; 2] {
    WHOLE_STORE_FILES.map(|name| root.join(".plaindb").join(name))
}

#[test]
fn only_the_files_of_the_collection_are_examined() {
    let dir = tempfile::tempdir().unwrap();
    drop(store_of(dir.path(), false, 7, 300));
    for _ in 0..2 {
        let before = examined_entry_count();
        let reader = items_reader(dir.path());
        assert_eq!(count(&reader), 7);
        drop(reader);
        assert_eq!(examined_entry_count() - before, 7);
        plaindb_core::discard_index_cache(dir.path());
    }
    let before = examined_entry_count();
    drop(Store::open_reader(dir.path()).unwrap());
    assert_eq!(examined_entry_count() - before, 307);
}

#[test]
fn a_reader_of_one_collection_refuses_the_rest_of_the_store() {
    let dir = tempfile::tempdir().unwrap();
    drop(store_of(dir.path(), false, 1, 1));
    let reader = items_reader(dir.path());
    let errors = [
        reader.count("main", "others", &Value::Null).unwrap_err(),
        reader.get("elsewhere", "items", "d0").unwrap_err(),
        reader.status().unwrap_err(),
    ];
    for error in errors {
        assert_eq!(error.code, ErrorCode::InvalidQuery);
        assert_eq!(error.details["reason"], json!("one_collection"));
    }
    let error = reader.apply(Tx::new(Vec::new())).unwrap_err();
    assert_eq!(error.code, ErrorCode::ReadOnly);
}

#[test]
fn a_kept_reader_follows_other_processes_within_its_collection() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    drop(store_of(root, true, 3, 200));
    let reader = items_reader(root);
    assert_eq!(count(&reader), 3);
    let others = fs::read(cache_path(root, "main", "others")).unwrap();

    let before = examined_entry_count();
    let written = Command::new(WRITER)
        .arg(root)
        .args(["insert", "2"])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(written.success());
    assert_eq!(count(&reader), 5);
    assert_eq!(examined_entry_count() - before, 5);

    let before = examined_entry_count();
    let reset = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["reset", "-q", "--hard", "HEAD~1"])
        .status()
        .unwrap();
    assert!(reset.success());
    assert_eq!(count(&reader), 4);
    assert_eq!(examined_entry_count() - before, 4);
    drop(reader);
    assert_eq!(
        fs::read(cache_path(root, "main", "others")).unwrap(),
        others
    );
    assert_eq!(count(&Store::open_reader(root).unwrap()), 4);
}

#[test]
fn a_read_of_one_collection_during_a_transaction_sees_all_of_it_or_none() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = store_of(root, false, 50, 5);
    store.checkpoint().unwrap();
    drop(store);
    let mut child = Command::new(WRITER)
        .arg(root)
        .args(["put-all", "1"])
        .env("PLAINDB_TEST_PAUSE_AFTER", "10:200")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    let journal = root.join(".plaindb/journal.jsonl");
    let waiting = Instant::now();
    while fs::metadata(&journal).map_or(0, |meta| meta.len()) == 0 {
        assert!(child.try_wait().unwrap().is_none());
        assert!(waiting.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(1));
    }
    for _ in 0..5 {
        let values = items_reader(root)
            .distinct("main", "items", "v", &Value::Null)
            .unwrap();
        assert_eq!(values.len(), 1, "{values:?}");
    }
    assert!(child.wait().unwrap().success());
    let values = items_reader(root)
        .distinct("main", "items", "v", &Value::Null)
        .unwrap();
    assert_eq!(values, [json!(1)]);
}

#[test]
fn the_cache_of_the_whole_store_is_replaced_by_one_per_collection() {
    type Open = fn(&Path) -> Store;
    let opens: [(Open, &[&str]); 3] = [
        (|root| Store::open(root).unwrap(), &["items", "others"]),
        (
            |root| Store::open_reader(root).unwrap(),
            &["items", "others"],
        ),
        (items_reader, &["items"]),
    ];
    for (open, expected) in opens {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        drop(store_of(root, false, 4, 2));
        plaindb_core::discard_index_cache(root);
        for path in old_cache_files(root) {
            fs::write(path, "an earlier cache").unwrap();
        }
        let store = open(root);
        assert_eq!(count(&store), 4);
        drop(store);
        assert!(old_cache_files(root).iter().all(|path| !path.exists()));
        let cached: Vec<String> = load(root).unwrap().dbs["main"]
            .collections
            .keys()
            .cloned()
            .collect();
        assert_eq!(cached, expected);
    }
}

#[test]
fn a_dropped_collection_loses_its_cache() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = store_of(root, false, 1, 1);
    drop(store);
    assert!(cache_path(root, "main", "others").exists());
    let store = Store::open(root).unwrap();
    store.drop_collection("main", "others").unwrap();
    drop(store);
    assert!(!cache_path(root, "main", "others").exists());
    assert!(cache_path(root, "main", "items").exists());
    let store = Store::open(root).unwrap();
    store.drop_db("main").unwrap();
    drop(store);
    assert!(!root.join(".plaindb/index-cache/main").exists());
}

#[test]
fn a_write_leaves_the_cache_of_an_unchanged_collection_alone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let store = store_of(root, false, 2, 2);
    for name in ["items", "others"] {
        for n in 0..2 {
            let path = root.join(format!("main/{name}/d{n}.json"));
            let settled = std::time::SystemTime::now() - Duration::from_secs(60);
            fs::File::open(path).unwrap().set_modified(settled).unwrap();
        }
    }
    drop(store);
    drop(Store::open(root).unwrap());
    let others =
        || [cache_path, changes_path].map(|path| fs::read(path(root, "main", "others")).unwrap());
    let before = others();
    let generation = stored_generation(root, "main", "others");
    let store = Store::open(root).unwrap();
    fill(&store, "items", 3);
    let written = store.generation();
    drop(store);
    assert_eq!(stored_generation(root, "main", "items"), Some(written));
    assert_eq!(stored_generation(root, "main", "others"), generation);
    assert_eq!(others(), before);
}
