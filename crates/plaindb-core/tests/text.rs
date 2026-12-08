use plaindb_core::{Doc, ErrorCode, Format, IndexSpec, Op, Query, Store, Tx};
use plaindb_core::{Durability, StoreConfig};
use serde_json::{Value, json};

fn doc(value: Value) -> Doc {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

fn insert(coll: &str, id: &str, value: Value) -> Op {
    Op::Insert {
        db: "main".to_owned(),
        coll: coll.to_owned(),
        id: Some(id.to_owned()),
        doc: doc(value),
    }
}

fn store_with(root: &std::path::Path, coll: &str, format: Format) -> Store {
    let store = Store::init_with(
        root,
        StoreConfig {
            durability: Durability::Off,
            ..StoreConfig::default()
        },
    )
    .unwrap();
    store.create_db("main").unwrap();
    store.create_collection("main", coll, format).unwrap();
    store
}

fn found(store: &Store, coll: &str, filter: Value) -> Vec<String> {
    store
        .find(Query {
            db: "main".to_owned(),
            coll: coll.to_owned(),
            filter,
            ..Query::default()
        })
        .unwrap()
        .docs
        .iter()
        .map(|(doc, _)| doc["_id"].as_str().unwrap().to_owned())
        .collect()
}

fn text_index(fields: &[&str]) -> IndexSpec {
    IndexSpec::Text {
        text: fields.iter().map(|field| (*field).to_owned()).collect(),
        fold: false,
    }
}

#[test]
fn diacritics_are_never_folded() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_with(dir.path(), "notes", Format::Json);
    store
        .set_indexes("main", "notes", vec![text_index(&["title"])])
        .unwrap();
    store
        .apply(Tx::new(vec![
            insert("notes", "accented", json!({ "title": "Du lịch hà nội" })),
            insert("notes", "plain", json!({ "title": "Du lich Ha Noi" })),
        ]))
        .unwrap();
    assert_eq!(
        found(&store, "notes", json!({ "$text": "Hà Nội" })),
        ["accented"]
    );
    assert_eq!(
        found(&store, "notes", json!({ "$text": "ha noi" })),
        ["plain"]
    );
}

#[test]
fn every_query_token_must_be_present() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_with(dir.path(), "notes", Format::Yaml);
    store
        .set_indexes("main", "notes", vec![text_index(&["title", "tags"])])
        .unwrap();
    store
        .apply(Tx::new(vec![
            insert(
                "notes",
                "a",
                json!({ "title": "The quick brown fox", "n": 1 }),
            ),
            insert(
                "notes",
                "b",
                json!({ "title": "A quick dog", "tags": ["fox", "red"], "n": 2 }),
            ),
            insert(
                "notes",
                "c",
                json!({ "title": "Lazy dog", "other": "quick fox" }),
            ),
        ]))
        .unwrap();
    assert_eq!(
        found(&store, "notes", json!({ "$text": "quick fox" })),
        ["a", "b"]
    );
    assert_eq!(
        found(&store, "notes", json!({ "$text": "QUICK" })),
        ["a", "b"]
    );
    assert_eq!(
        found(&store, "notes", json!({ "$text": "quick,fox." })),
        ["a", "b"]
    );
    assert_eq!(
        found(&store, "notes", json!({ "$text": "red fox quick" })),
        ["b"]
    );
    assert_eq!(
        found(
            &store,
            "notes",
            json!({ "$text": "quick", "n": { "$gt": 1 } })
        ),
        ["b"]
    );
    assert_eq!(
        found(
            &store,
            "notes",
            json!({ "$or": [{ "$text": "lazy" }, { "n": 1 }] })
        ),
        ["a", "c"]
    );
}

#[test]
fn the_text_index_follows_writes() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_with(dir.path(), "notes", Format::Json);
    store
        .set_indexes("main", "notes", vec![text_index(&["title"])])
        .unwrap();
    store
        .apply(Tx::new(vec![insert(
            "notes",
            "a",
            json!({ "title": "alpha beta" }),
        )]))
        .unwrap();
    store
        .apply(Tx::new(vec![Op::Patch {
            db: "main".to_owned(),
            coll: "notes".to_owned(),
            id: "a".to_owned(),
            patch: json!({ "title": "gamma" }),
            if_version: None,
        }]))
        .unwrap();
    assert!(found(&store, "notes", json!({ "$text": "alpha" })).is_empty());
    assert_eq!(found(&store, "notes", json!({ "$text": "gamma" })), ["a"]);
    store
        .apply(Tx::new(vec![Op::Delete {
            db: "main".to_owned(),
            coll: "notes".to_owned(),
            id: "a".to_owned(),
            if_version: None,
        }]))
        .unwrap();
    assert!(found(&store, "notes", json!({ "$text": "gamma" })).is_empty());
}

#[test]
fn markdown_searches_body_and_string_fields_without_an_index() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_with(dir.path(), "pages", Format::Md);
    store
        .apply(Tx::new(vec![
            insert(
                "pages",
                "intro",
                json!({ "title": "Welcome", "author": "Lan", "views": 3, "body": "Plain text about foxes.\n" }),
            ),
            insert("pages", "other", json!({ "title": "Elsewhere", "body": "Nothing here.\n" })),
        ]))
        .unwrap();
    assert_eq!(
        found(&store, "pages", json!({ "$text": "foxes" })),
        ["intro"]
    );
    assert_eq!(
        found(&store, "pages", json!({ "$text": "welcome lan" })),
        ["intro"]
    );
    assert!(found(&store, "pages", json!({ "$text": "3" })).is_empty());
    assert!(found(&store, "pages", json!({ "$text": "intro" })).is_empty());
}

#[test]
fn json_and_yaml_collections_need_a_declared_text_index() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_with(dir.path(), "notes", Format::Json);
    store
        .apply(Tx::new(vec![insert(
            "notes",
            "a",
            json!({ "title": "alpha" }),
        )]))
        .unwrap();
    let error = store
        .find(Query {
            db: "main".to_owned(),
            coll: "notes".to_owned(),
            filter: json!({ "$text": "alpha" }),
            ..Query::default()
        })
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidQuery);
    assert!(error.message.contains("declare a text index"));
    for filter in [
        json!({ "$text": "" }),
        json!({ "$text": "!!" }),
        json!({ "$text": 4 }),
    ] {
        let error = store
            .find(Query {
                db: "main".to_owned(),
                coll: "notes".to_owned(),
                filter,
                ..Query::default()
            })
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidQuery);
    }
}

#[test]
fn composed_and_decomposed_text_find_each_other() {
    let composed = "Ti\u{1ebf}ng Vi\u{1ec7}t";
    let decomposed = "Tie\u{302}\u{301}ng Vie\u{323}\u{302}t";
    assert_ne!(composed, decomposed);
    let dir = tempfile::tempdir().unwrap();
    let store = store_with(dir.path(), "notes", Format::Json);
    store
        .set_indexes("main", "notes", vec![text_index(&["title"])])
        .unwrap();
    store
        .apply(Tx::new(vec![
            insert("notes", "nfd", json!({"title": decomposed})),
            insert("notes", "nfc", json!({"title": format!("{composed} two")})),
        ]))
        .unwrap();
    assert_eq!(
        found(&store, "notes", json!({"$text": composed})),
        ["nfc", "nfd"]
    );
    assert_eq!(
        found(&store, "notes", json!({"$text": decomposed})),
        ["nfc", "nfd"]
    );
}

#[test]
fn all_fields_search_reaches_into_nested_objects() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_with(dir.path(), "pages", Format::Md);
    store
        .apply(Tx::new(vec![
            insert(
                "pages",
                "deep",
                json!({"meta": {"note": "needle"}, "body": "plain"}),
            ),
            insert("pages", "flat", json!({"body": "plain"})),
        ]))
        .unwrap();
    assert_eq!(found(&store, "pages", json!({"$text": "needle"})), ["deep"]);
}

#[test]
fn a_folding_text_index_matches_whatever_the_accents() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_with(dir.path(), "notes", Format::Json);
    store
        .set_indexes(
            "main",
            "notes",
            vec![IndexSpec::Text {
                text: vec!["title".to_owned()],
                fold: true,
            }],
        )
        .unwrap();
    store
        .apply(Tx::new(vec![
            insert(
                "notes",
                "accented",
                json!({ "title": "Du lịch Hà Nội", "n": 1 }),
            ),
            insert(
                "notes",
                "plain",
                json!({ "title": "Du lich Ha Noi", "n": 2 }),
            ),
            insert("notes", "danang", json!({ "title": "Đà Nẵng", "n": 3 })),
        ]))
        .unwrap();
    for query in ["ha noi", "Hà Nội", "HÀ NỘI", "hà noi"] {
        assert_eq!(
            found(&store, "notes", json!({ "$text": query })),
            ["accented", "plain"],
            "{query}"
        );
    }
    assert_eq!(
        found(&store, "notes", json!({ "$text": "da nang" })),
        ["danang"]
    );
    assert_eq!(
        found(
            &store,
            "notes",
            json!({ "$or": [{ "$text": "da nang" }, { "n": 1 }] })
        ),
        ["accented", "danang"]
    );
    drop(store);
    let reopened = Store::open(dir.path()).unwrap();
    assert_eq!(
        found(&reopened, "notes", json!({ "$text": "noi" })),
        ["accented", "plain"]
    );
    let meta = std::fs::read_to_string(dir.path().join("main/notes/_meta.json")).unwrap();
    assert!(meta.contains("\"fold\": true"), "{meta}");
}

#[test]
fn an_index_that_does_not_fold_writes_no_fold_setting() {
    let dir = tempfile::tempdir().unwrap();
    let store = store_with(dir.path(), "notes", Format::Json);
    store
        .set_indexes("main", "notes", vec![text_index(&["title"])])
        .unwrap();
    let meta = std::fs::read_to_string(dir.path().join("main/notes/_meta.json")).unwrap();
    assert!(!meta.contains("fold"), "{meta}");
}
