use std::fs::{OpenOptions, TryLockError};
use std::path::Path;

use serde_json::json;

use super::{Check, Group};
use crate::cache::{self, CacheRead};
use crate::config::{SETTING_KEYS, STORE_FORMAT, StoreConfig};
use crate::journal;
use crate::lock::LOCK_FILE;
use crate::scan;
use crate::snapshot::{CollectionSnapshot, Outcome, Snapshot};
use crate::store::STATE_DIR;

const LISTED: usize = 10;
const LISTED_GROUPS: usize = 20;
const SCHEMA_REASON: &str = "schema";

pub(super) fn checks(root: &Path, config: &StoreConfig) -> Vec<Check> {
    let mut checks = vec![
        Check::ok(
            Group::Store,
            "store_format",
            format!("the store format is {}", config.format),
        )
        .with_details(json!({ "format": config.format, "supported": STORE_FORMAT })),
        unknown_settings_check(config),
        journal_check(root),
        lock_check(root),
    ];
    let timeout = std::time::Duration::from_millis(config.lock_timeout_ms);
    match scan::whole(root, timeout, || scan::full_scan(root)) {
        Ok(snapshot) => {
            checks.extend(document_checks(&snapshot));
            checks.push(skipped_files_check(&snapshot));
            checks.push(unique_duplicates_check(&snapshot));
            checks.extend(super::attachments::checks(root, &snapshot));
            checks.push(cache_check(root, &snapshot));
        }
        Err(error) => checks.push(
            Check::error(Group::Store, "documents", error.message)
                .with_details(error.details)
                .with_fix("repair the file the message names, then run plaindb rescan"),
        ),
    }
    checks
}

fn unknown_settings_check(config: &StoreConfig) -> Check {
    if config.unknown.is_empty() {
        return Check::ok(
            Group::Store,
            "store_unknown_settings",
            "_store.json holds only settings plaindb knows",
        )
        .with_details(json!({ "keys": [] }));
    }
    let keys: Vec<&String> = config.unknown.keys().collect();
    let names: Vec<&str> = keys.iter().map(|key| key.as_str()).collect();
    Check::warn(
        Group::Store,
        "store_unknown_settings",
        format!(
            "_store.json holds settings plaindb ignores: {}",
            names.join(", ")
        ),
    )
    .with_details(json!({ "keys": keys }))
    .with_fix(format!(
        "check the spelling in _store.json; known settings: {}",
        SETTING_KEYS.join(", ")
    ))
}

fn journal_check(root: &Path) -> Check {
    let records = journal::record_count(root);
    if records == 0 {
        return Check::ok(Group::Store, "journal", "every transaction is checkpointed")
            .with_details(json!({ "records": 0 }));
    }
    Check::warn(
        Group::Store,
        "journal",
        format!("{records} journal records are not checkpointed yet"),
    )
    .with_details(json!({ "records": records }))
    .with_fix("plaindb rescan")
}

fn lock_check(root: &Path) -> Check {
    let held = OpenOptions::new()
        .read(true)
        .open(root.join(STATE_DIR).join(LOCK_FILE))
        .map(|file| match file.try_lock_shared() {
            Ok(()) => {
                let _ = file.unlock();
                false
            }
            Err(TryLockError::WouldBlock) => true,
            Err(TryLockError::Error(_)) => false,
        })
        .unwrap_or(false);
    if held {
        return Check::warn(
            Group::Store,
            "write_lock",
            "another process holds the write lock; the holder and its age are not recorded",
        )
        .with_details(json!({ "held": true, "holder": null }))
        .with_fix("wait for the write to finish, or stop the plaindb process that keeps the lock");
    }
    Check::ok(
        Group::Store,
        "write_lock",
        "no process holds the write lock",
    )
    .with_details(json!({ "held": false }))
}

fn listed(items: &[String]) -> Vec<&String> {
    items.iter().take(LISTED).collect()
}

fn document_checks(snapshot: &Snapshot) -> Vec<Check> {
    let mut invalid = Vec::new();
    let mut schema = Vec::new();
    let mut duplicates = Vec::new();
    for entry in &snapshot.unreadable {
        let file = entry.path.file_name().unwrap_or_default().to_string_lossy();
        let label = if entry.collection.is_empty() {
            format!("{}/{file}", entry.db)
        } else {
            format!("{}/{}/{file}", entry.db, entry.collection)
        };
        invalid.push(label);
    }
    for (db, db_snapshot) in snapshot.dbs.iter() {
        for (collection, collection_snapshot) in db_snapshot.collections.iter() {
            for (name, entry) in collection_snapshot.files.iter() {
                let label = format!("{db}/{collection}/{}", entry.id);
                if collection_snapshot.is_duplicate(name) {
                    duplicates.push(format!("{db}/{collection}/{name}"));
                } else if let Outcome::Invalid(found) = &entry.outcome {
                    if found.reason == SCHEMA_REASON {
                        schema.push(label);
                    } else {
                        invalid.push(label);
                    }
                }
            }
        }
    }
    vec![
        problem_check(
            "documents_invalid",
            &invalid,
            "documents cannot be read",
            "repair or remove the files, then run plaindb validate",
        ),
        problem_check(
            "documents_schema",
            &schema,
            "documents do not match their collection's schema",
            "change the documents or the schema, then run plaindb validate",
        ),
        problem_check(
            "names_case",
            &duplicates,
            "file names differ only by letter case",
            "rename or remove all but one file of each pair, then run plaindb rescan",
        ),
    ]
}

fn skipped_files_check(snapshot: &Snapshot) -> Check {
    let mut collections = Vec::new();
    let mut total = 0;
    for (db, db_snapshot) in snapshot.dbs.iter() {
        for (collection, collection_snapshot) in db_snapshot.collections.iter() {
            if collection_snapshot.skipped_count > 0 {
                total += collection_snapshot.skipped_count;
                collections.push(json!({
                    "db": db,
                    "collection": collection,
                    "count": collection_snapshot.skipped_count,
                    "names": collection_snapshot.skipped,
                }));
            }
        }
    }
    if collections.is_empty() {
        return Check::ok(
            Group::Store,
            "store_skipped_files",
            "every file in a collection is read",
        )
        .with_details(json!({ "collections": [] }));
    }
    Check::warn(
        Group::Store,
        "store_skipped_files",
        format!(
            "{total} files in {} collections are not read",
            collections.len()
        ),
    )
    .with_details(json!({ "collections": collections }))
    .with_fix("rename or remove the files; a document file is <id>.<json|yaml|md>")
}

fn unique_duplicates_check(snapshot: &Snapshot) -> Check {
    let mut groups = Vec::new();
    for (db, db_snapshot) in snapshot.dbs.iter() {
        for (collection, collection_snapshot) in db_snapshot.collections.iter() {
            for (field, value, ids) in collection_snapshot.indexes.all_duplicates() {
                groups.push(json!({
                    "db": db,
                    "collection": collection,
                    "field": field,
                    "value": value,
                    "ids": ids,
                }));
            }
        }
    }
    if groups.is_empty() {
        return Check::ok(
            Group::Store,
            "store_unique_duplicates",
            "every value under a unique index is held by one document",
        )
        .with_details(json!({ "groups": [] }));
    }
    let total = groups.len();
    let more = total.saturating_sub(LISTED_GROUPS);
    groups.truncate(LISTED_GROUPS);
    let mut details = json!({ "groups": groups });
    if more > 0 {
        details["more"] = json!(more);
    }
    Check::error(
        Group::Store,
        "store_unique_duplicates",
        format!("{total} values under unique indexes are held by more than one document"),
    )
    .with_details(details)
    .with_fix("change or remove all but one document of each group listed in details")
}

fn problem_check(id: &'static str, found: &[String], what: &str, fix: &str) -> Check {
    if found.is_empty() {
        return Check::ok(Group::Store, id, format!("no {what}"))
            .with_details(json!({ "count": 0, "first": [] }));
    }
    Check::error(Group::Store, id, format!("{} {what}", found.len()))
        .with_details(json!({ "count": found.len(), "first": listed(found) }))
        .with_fix(fix)
}

fn same_stamps(cached: &CollectionSnapshot, fresh: &CollectionSnapshot) -> bool {
    cached.files.size() == fresh.files.size()
        && cached.files.iter().zip(fresh.files.iter()).all(
            |((cached_name, known), (fresh_name, found))| {
                cached_name == fresh_name
                    && known.size == found.size
                    && known.mtime_ns == found.mtime_ns
                    && known.inode == found.inode
            },
        )
}

fn in_step(cached: &Snapshot, fresh: &Snapshot) -> bool {
    cached.dbs.iter().all(|(db, cached_db)| {
        cached_db.collections.iter().all(|(name, collection)| {
            fresh
                .dbs
                .get(db)
                .and_then(|fresh_db| fresh_db.collections.get(name))
                .is_some_and(|found| same_stamps(collection, found))
        })
    })
}

fn cache_check(root: &Path, fresh: &Snapshot) -> Check {
    match cache::read(root) {
        CacheRead::Missing => Check::ok(
            Group::Store,
            "index_cache",
            "no index cache has been written yet",
        )
        .with_details(json!({ "present": false })),
        CacheRead::Unusable => Check::warn(
            Group::Store,
            "index_cache",
            "the index cache cannot be used and is rebuilt on the next open",
        )
        .with_details(json!({ "present": true, "usable": false }))
        .with_fix("plaindb reindex"),
        CacheRead::Usable(cached) if in_step(&cached, fresh) => Check::ok(
            Group::Store,
            "index_cache",
            "the index cache matches the files",
        )
        .with_details(json!({ "present": true, "usable": true, "in_step": true })),
        CacheRead::Usable(_) => Check::warn(
            Group::Store,
            "index_cache",
            "the index cache is out of step with the files",
        )
        .with_details(json!({ "present": true, "usable": true, "in_step": false }))
        .with_fix("plaindb reindex"),
    }
}
