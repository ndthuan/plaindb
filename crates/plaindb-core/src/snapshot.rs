use std::path::PathBuf;
use std::sync::Arc;

use rpds::{RedBlackTreeMapSync, RedBlackTreeSetSync};
use serde_json::Value;

use crate::codec::Doc;
use crate::config::{CollectionMeta, Format};
use crate::error::{Error, Result};
use crate::git::GitStatus;
use crate::index::Indexes;

#[derive(Debug, Clone, PartialEq)]
pub struct DocEntry {
    pub version: String,
    pub doc: Arc<Doc>,
    pub id_mismatch: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invalid {
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Doc(DocEntry),
    Invalid(Invalid),
    BadName { path: PathBuf },
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileEntry {
    pub id: String,
    pub size: u64,
    pub mtime_ns: i128,
    pub inode: u64,
    pub racy: bool,
    pub outcome: Outcome,
}

pub type FoldedNames = RedBlackTreeMapSync<String, Vec<String>>;

#[derive(Debug, Clone, Default)]
pub struct CaseFolding {
    pub folded_names: FoldedNames,
    pub case_duplicates: RedBlackTreeSetSync<String>,
}

impl CaseFolding {
    pub fn of(files: &RedBlackTreeMapSync<String, FileEntry>) -> Self {
        let mut folding = Self::default();
        for (name, entry) in files.iter() {
            folding.add(name, entry);
        }
        folding
    }

    pub(crate) fn add(&mut self, name: &str, entry: &FileEntry) {
        if matches!(entry.outcome, Outcome::BadName { .. }) {
            return;
        }
        let key = entry.id.to_ascii_lowercase();
        let mut names = self.folded_names.get(&key).cloned().unwrap_or_default();
        let Err(place) = names.binary_search_by(|known| known.as_str().cmp(name)) else {
            return;
        };
        names.insert(place, name.to_owned());
        if names.len() > 1 {
            for clashing in &names {
                self.case_duplicates.insert_mut(clashing.clone());
            }
        }
        self.folded_names.insert_mut(key, names);
    }

    pub(crate) fn remove(&mut self, name: &str, entry: &FileEntry) {
        if matches!(entry.outcome, Outcome::BadName { .. }) {
            return;
        }
        let key = entry.id.to_ascii_lowercase();
        let Some(names) = self.folded_names.get(&key) else {
            return;
        };
        let rest: Vec<String> = names
            .iter()
            .filter(|known| known.as_str() != name)
            .cloned()
            .collect();
        self.case_duplicates.remove_mut(name);
        if let [alone] = rest.as_slice() {
            self.case_duplicates.remove_mut(alone);
        }
        if rest.is_empty() {
            self.folded_names.remove_mut(&key);
        } else {
            self.folded_names.insert_mut(key, rest);
        }
    }
}

#[derive(Debug, Clone)]
pub struct CollectionSnapshot {
    pub meta: CollectionMeta,
    pub files: RedBlackTreeMapSync<String, FileEntry>,
    pub case_duplicates: RedBlackTreeSetSync<String>,
    pub folded_names: FoldedNames,
    pub indexes: Indexes,
    pub skipped: Vec<String>,
    pub skipped_count: u64,
}

impl CollectionSnapshot {
    pub fn file_name(&self, id: &str) -> String {
        format!("{id}.{}", self.meta.format.extension())
    }

    pub fn format(&self) -> Format {
        self.meta.format
    }

    pub fn is_duplicate(&self, file_name: &str) -> bool {
        self.case_duplicates.contains(file_name)
    }

    pub fn ids_folding_like(&self, id: &str) -> impl Iterator<Item = &str> {
        self.folded_names
            .get(&id.to_ascii_lowercase())
            .into_iter()
            .flatten()
            .filter_map(|name| self.files.get(name))
            .map(|entry| entry.id.as_str())
    }

    pub fn readable(&self, id: &str) -> Option<&DocEntry> {
        let name = self.file_name(id);
        match &self.files.get(&name)?.outcome {
            Outcome::Doc(doc) if !self.is_duplicate(&name) => Some(doc),
            _ => None,
        }
    }

    pub fn readable_docs(&self) -> impl Iterator<Item = (&String, &DocEntry)> {
        self.files
            .iter()
            .filter_map(|(name, entry)| match &entry.outcome {
                Outcome::Doc(doc) if !self.is_duplicate(name) => Some((name, doc)),
                _ => None,
            })
    }
}

#[derive(Debug, Clone, Default)]
pub struct DbSnapshot {
    pub collections: RedBlackTreeMapSync<String, CollectionSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreadable {
    pub db: String,
    pub collection: String,
    pub path: PathBuf,
    pub reason: String,
    pub message: String,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub generation: u64,
    pub dbs: RedBlackTreeMapSync<String, DbSnapshot>,
    pub unreadable: Vec<Unreadable>,
}

impl Snapshot {
    pub(crate) fn collection(&self, db: &str, collection: &str) -> Result<&CollectionSnapshot> {
        if let Some(found) = self
            .dbs
            .get(db)
            .and_then(|entry| entry.collections.get(collection))
        {
            return Ok(found);
        }
        let refused = self.unreadable.iter().find(|entry| {
            entry.db == db && (entry.collection.is_empty() || entry.collection == collection)
        });
        if let Some(entry) = refused {
            return Err(
                Error::invalid_document(&entry.reason, entry.message.clone())
                    .with_detail("path", entry.path.display().to_string()),
            );
        }
        if self.dbs.contains_key(db) {
            Err(Error::not_found("collection", collection))
        } else {
            Err(Error::not_found("db", db))
        }
    }

    pub(crate) fn insert_collection(
        &mut self,
        db: &str,
        name: &str,
        collection: CollectionSnapshot,
    ) {
        let mut db_snapshot = self.dbs.get(db).cloned().unwrap_or_default();
        db_snapshot
            .collections
            .insert_mut(name.to_owned(), collection);
        self.dbs.insert_mut(db.to_owned(), db_snapshot);
    }

    pub(crate) fn update_collection<T>(
        &mut self,
        db: &str,
        collection: &str,
        update: impl FnOnce(&mut CollectionSnapshot) -> T,
    ) -> Option<T> {
        let mut db_snapshot = self.dbs.get(db)?.clone();
        let mut collection_snapshot = db_snapshot.collections.get(collection)?.clone();
        let outcome = update(&mut collection_snapshot);
        db_snapshot
            .collections
            .insert_mut(collection.to_owned(), collection_snapshot);
        self.dbs.insert_mut(db.to_owned(), db_snapshot);
        Some(outcome)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidFile {
    pub db: String,
    pub collection: String,
    pub id: String,
    pub path: PathBuf,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Warning {
    pub code: String,
    pub db: String,
    pub collection: String,
    pub path: PathBuf,
    pub details: Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub invalid: Vec<InvalidFile>,
    pub warnings: Vec<Warning>,
    pub documents: u64,
    pub store_bytes: u64,
    pub git: GitStatus,
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use rpds::RedBlackTreeMapSync;

    use super::{CaseFolding, FileEntry, Invalid, Outcome};

    fn entry(id: &str) -> FileEntry {
        FileEntry {
            id: id.to_owned(),
            size: 0,
            mtime_ns: 0,
            inode: 0,
            racy: false,
            outcome: Outcome::Invalid(Invalid {
                path: PathBuf::new(),
                reason: String::new(),
            }),
        }
    }

    #[test]
    fn folding_is_the_same_in_whatever_order_names_arrive() {
        let names = [
            ("bob.json", "bob"),
            ("Bob.json", "Bob"),
            ("BOB.json", "BOB"),
        ];
        let mut files = RedBlackTreeMapSync::new_sync();
        let mut arriving = CaseFolding::default();
        for (name, id) in names {
            files.insert_mut(name.to_owned(), entry(id));
            arriving.add(name, &entry(id));
        }
        let sorted = CaseFolding::of(&files);
        assert_eq!(arriving.folded_names, sorted.folded_names);
        assert_eq!(arriving.case_duplicates, sorted.case_duplicates);
        arriving.remove("Bob.json", &entry("Bob"));
        arriving.remove("BOB.json", &entry("BOB"));
        assert_eq!(arriving.folded_names["bob"], ["bob.json"]);
        assert!(arriving.case_duplicates.is_empty());
    }
}
