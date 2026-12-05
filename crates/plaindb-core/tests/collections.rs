use std::fs;
use std::path::Path;

use plaindb_core::{
    Doc, Durability, ErrorCode, Format, IndexSpec, Op, Query, Store, StoreConfig, Tx,
};
use serde_json::{Value, json};

fn doc(value: Value) -> Doc {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

fn store(root: &Path, git: bool, format: Format) -> Store {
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
    store.create_collection("main", "notes", format).unwrap();
    store
        .set_indexes(
            "main",
            "notes",
            vec![IndexSpec::Field {
                field: "n".to_owned(),
                unique: true,
                multi: false,
            }],
        )
        .unwrap();
    let ops = (0..3)
        .map(|n| Op::Insert {
            db: "main".to_owned(),
            coll: "notes".to_owned(),
            id: Some(format!("d{n}")),
            doc: doc(
                json!({ "n": n, "title": format!("note {n}"), "body": format!("text {n}\n") }),
            ),
        })
        .collect();
    store.apply(Tx::new(ops)).unwrap();
    store
        .apply(Tx::new(vec![Op::AttachFile {
            db: "main".to_owned(),
            coll: "notes".to_owned(),
            id: "d1".to_owned(),
            name: "photo.png".to_owned(),
            bytes: b"not really a png".to_vec(),
            mime: None,
            if_version: None,
        }]))
        .unwrap();
    store
}

fn all(store: &Store, collection: &str) -> Vec<Doc> {
    store
        .find(Query {
            db: "main".to_owned(),
            coll: collection.to_owned(),
            ..Query::default()
        })
        .unwrap()
        .docs
        .into_iter()
        .map(|(doc, _)| doc)
        .collect()
}

#[test]
fn a_renamed_collection_keeps_its_documents_files_and_indexes() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path(), false, Format::Json);
    let before = all(&store, "notes");
    store.rename_collection("main", "notes", "posts").unwrap();
    assert!(!temp.path().join("main/notes").exists());
    assert_eq!(all(&store, "posts"), before);
    assert_eq!(
        store.list_collections("main").unwrap(),
        ["posts".to_owned()]
    );
    assert_eq!(
        fs::read(temp.path().join("main/posts/_files/d1/photo.png")).unwrap(),
        b"not really a png"
    );
    let error = store
        .apply(Tx::new(vec![Op::Insert {
            db: "main".to_owned(),
            coll: "posts".to_owned(),
            id: Some("again".to_owned()),
            doc: doc(json!({ "n": 1 })),
        }]))
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::UniqueViolation);
    assert_eq!(
        store.get("main", "notes", "d0").unwrap_err().code,
        ErrorCode::NotFound
    );
    drop(store);
    let reopened = Store::open(temp.path()).unwrap();
    assert_eq!(all(&reopened, "posts"), before);
}

#[test]
fn a_rename_onto_an_existing_name_or_from_a_missing_one_fails() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path(), false, Format::Json);
    store
        .create_collection("main", "other", Format::Yaml)
        .unwrap();
    let taken = store
        .rename_collection("main", "notes", "other")
        .unwrap_err();
    assert_eq!(taken.code, ErrorCode::AlreadyExists);
    let missing = store
        .rename_collection("main", "nowhere", "fresh")
        .unwrap_err();
    assert_eq!(missing.code, ErrorCode::NotFound);
    let bad = store.rename_collection("main", "notes", "-x").unwrap_err();
    assert_eq!(bad.code, ErrorCode::InvalidName);
    assert_eq!(all(&store, "notes").len(), 3);
}

#[cfg(unix)]
#[test]
fn a_rename_refuses_a_collection_holding_a_symlink() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path(), false, Format::Json);
    std::os::unix::fs::symlink("/path/to/data", temp.path().join("main/notes/link.json")).unwrap();
    let error = store
        .rename_collection("main", "notes", "posts")
        .unwrap_err();
    assert_eq!(error.details["reason"], json!("unmovable_file"));
    assert!(temp.path().join("main/notes/link.json").is_symlink());
}

#[test]
fn a_rename_with_git_is_one_commit_that_git_sees_as_renames() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path(), true, Format::Json);
    store.rename_collection("main", "notes", "posts").unwrap();
    let log = std::process::Command::new("git")
        .args(["log", "-1", "--format=%s", "--name-status", "-M"])
        .current_dir(temp.path())
        .output()
        .unwrap();
    let text = String::from_utf8(log.stdout).unwrap();
    assert!(
        text.starts_with("rename collection main/notes to main/posts"),
        "{text}"
    );
    assert!(
        text.contains("R100\tmain/notes/d0.json\tmain/posts/d0.json"),
        "{text}"
    );
    let status = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(temp.path())
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(status.stdout).unwrap(), "");
}

#[test]
fn converting_rewrites_every_document_in_the_new_format() {
    for (from, to) in [
        (Format::Json, Format::Yaml),
        (Format::Yaml, Format::Md),
        (Format::Md, Format::Json),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let store = store(temp.path(), false, from);
        let before = all(&store, "notes");
        assert_eq!(store.convert_collection("main", "notes", to).unwrap(), 3);
        let after = all(&store, "notes");
        assert_eq!(after, before, "{from:?} to {to:?}");
        let dir = temp.path().join("main/notes");
        for n in 0..3 {
            assert!(dir.join(format!("d{n}.{}", to.extension())).is_file());
            assert!(!dir.join(format!("d{n}.{}", from.extension())).exists());
        }
        assert!(dir.join("_files/d1/photo.png").is_file());
        drop(store);
        let reopened = Store::open(temp.path()).unwrap();
        assert_eq!(
            reopened.collection_meta("main", "notes").unwrap().format,
            to
        );
        assert_eq!(all(&reopened, "notes"), before);
    }
}

#[test]
fn converting_to_the_same_format_changes_nothing() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path(), false, Format::Json);
    assert_eq!(
        store
            .convert_collection("main", "notes", Format::Json)
            .unwrap(),
        0
    );
}

#[test]
fn converting_refuses_what_it_cannot_carry_over() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path(), false, Format::Json);
    fs::write(temp.path().join("main/notes/broken.json"), "{").unwrap();
    store.rescan().unwrap();
    let broken = store
        .convert_collection("main", "notes", Format::Yaml)
        .unwrap_err();
    assert_eq!(broken.details["reason"], json!("unreadable_documents"));
    assert_eq!(broken.details["ids"], json!(["broken"]));
    fs::remove_file(temp.path().join("main/notes/broken.json")).unwrap();
    store
        .apply(Tx::new(vec![Op::Insert {
            db: "main".to_owned(),
            coll: "notes".to_owned(),
            id: Some("listy".to_owned()),
            doc: doc(json!({ "n": 9, "body": ["not", "text"] })),
        }]))
        .unwrap();
    let unfit = store
        .convert_collection("main", "notes", Format::Md)
        .unwrap_err();
    assert_eq!(unfit.code, ErrorCode::InvalidDocument);
    assert_eq!(unfit.details["ids"], json!(["listy"]));
    fs::write(temp.path().join("main/notes/d0.yaml"), "n: 100\n").unwrap();
    let taken = store
        .convert_collection("main", "notes", Format::Yaml)
        .unwrap_err();
    assert_eq!(taken.code, ErrorCode::AlreadyExists);
    assert!(temp.path().join("main/notes/d0.json").is_file());
    assert_eq!(
        store.collection_meta("main", "notes").unwrap().format,
        Format::Json
    );
}

#[test]
fn a_document_without_a_body_gets_an_empty_one_in_markdown() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path(), false, Format::Json);
    store
        .apply(Tx::new(vec![Op::Insert {
            db: "main".to_owned(),
            coll: "notes".to_owned(),
            id: Some("bare".to_owned()),
            doc: doc(json!({ "n": 7 })),
        }]))
        .unwrap();
    store
        .convert_collection("main", "notes", Format::Md)
        .unwrap();
    let (bare, _) = store.get("main", "notes", "bare").unwrap().unwrap();
    assert_eq!(bare["body"], json!(""));
    assert_eq!(bare["n"], json!(7));
}

#[test]
fn converting_refuses_documents_the_schema_would_then_refuse() {
    let temp = tempfile::tempdir().unwrap();
    let store = store(temp.path(), false, Format::Json);
    store
        .apply(Tx::new(vec![Op::Insert {
            db: "main".to_owned(),
            coll: "notes".to_owned(),
            id: Some("bare".to_owned()),
            doc: doc(json!({ "n": 7, "title": "t" })),
        }]))
        .unwrap();
    store
        .set_schema(
            "main",
            "notes",
            Some(json!({
                "type": "object",
                "properties": {
                    "n": {},
                    "title": {},
                    "body": { "type": "string", "minLength": 1 }
                },
                "additionalProperties": false
            })),
        )
        .unwrap();
    let error = store
        .convert_collection("main", "notes", Format::Md)
        .unwrap_err();
    assert_eq!(error.details["reason"], json!("not_representable"));
    assert_eq!(error.details["ids"], json!(["bare"]));
    assert_eq!(
        store.collection_meta("main", "notes").unwrap().format,
        Format::Json
    );
}
