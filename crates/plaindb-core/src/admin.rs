use std::fs;
use std::io;
use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::atomic::TEMP_MARKER;
use crate::codec::codec_for;
use crate::config::{
    CollectionMeta, CommitMode, Durability, Format, IndexSpec, STORE_FORMAT, StoreConfig,
    to_file_bytes,
};
use crate::error::{AtPath, Error, ErrorCode, Result};
use crate::git;
use crate::index::Indexes;
use crate::journal::{self, JournalEntry};
use crate::names::{new_id, validate_db_name, validate_new_collection_name, validate_new_db_name};
use crate::scan::{self, SYSTEM_FIELDS, compile_validator};
use crate::snapshot::Outcome;
use crate::store::{DB_FILE, META_FILE, STORE_FILE, Store, read_config};

fn tree_files(root: &Path, dir: &Path, found: &mut Vec<String>) -> Result<()> {
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(dir)
        .at(dir)?
        .collect::<io::Result<_>>()
        .at(dir)?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let path = entry.path();
        let kind = entry.file_type().at(&path)?;
        let name = entry.file_name();
        if name.to_str().is_some_and(|name| name.contains(TEMP_MARKER)) {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .ok()
            .and_then(Path::to_str)
            .filter(|_| !kind.is_symlink() && (kind.is_dir() || kind.is_file()));
        let Some(relative) = relative else {
            return Err(Error::new(
                ErrorCode::InvalidDocument,
                format!(
                    "{} is not a plain file or folder, or its name is not UTF-8; move it out first",
                    path.display()
                ),
            )
            .with_detail("reason", "unmovable_file")
            .with_detail("path", path.display().to_string()));
        };
        if kind.is_dir() {
            tree_files(root, &path, found)?;
        } else {
            found.push(relative.replace(std::path::MAIN_SEPARATOR, "/"));
        }
    }
    Ok(())
}

const BODY_FIELD: &str = "body";

fn already_exists(kind: &str, name: &str) -> Error {
    Error::new(
        ErrorCode::AlreadyExists,
        format!("{kind} {name} already exists"),
    )
    .with_detail("kind", kind)
    .with_detail("name", name)
    .with_detail("reason", "exists")
}

impl Store {
    pub(crate) fn commit_admin(&self, subject: &str, mut entries: Vec<JournalEntry>) -> Result<()> {
        for entry in &mut entries {
            entry.fill_old_version(&self.root)?;
        }
        let generation = self.snapshot.load().generation + 1;
        let tx_id = new_id();
        let plan = git::plan_admin(&self.root, &read_config(&self.root)?, &tx_id, subject)?;
        let journal = plan.into_journal(tx_id, generation, entries);
        if let Some(deferred) = journal::commit(&self.root, &mut self.writer(), &journal)? {
            tracing::warn!(
                "the write is committed; {} will finish on the next write ({})",
                deferred.step,
                deferred.message
            );
        }
        let head = self.read_head_mark();
        let current = self.snapshot.load_full();
        self.snapshot
            .store(Arc::new(scan::rescan(&self.root, &current)?));
        self.saw_head(head);
        Ok(())
    }

    fn write_meta(
        &self,
        subject: &str,
        db: &str,
        collection: &str,
        meta: &CollectionMeta,
    ) -> Result<()> {
        self.commit_admin(
            subject,
            vec![JournalEntry::write(
                format!("{db}/{collection}/{META_FILE}"),
                &to_file_bytes(meta),
                None,
            )],
        )
    }

    pub fn create_db(&self, db: &str) -> Result<()> {
        validate_new_db_name(db)?;
        let _push = self.push_guard();
        let _lock = self.begin_write()?;
        if self.root.join(db).join(DB_FILE).is_file() {
            return Err(already_exists("db", db));
        }
        self.commit_admin(
            &format!("init db {db}"),
            vec![JournalEntry::write(
                format!("{db}/{DB_FILE}"),
                &to_file_bytes(&json!({ "format": STORE_FORMAT })),
                None,
            )],
        )
    }

    pub fn drop_db(&self, db: &str) -> Result<()> {
        let _push = self.push_guard();
        let _lock = self.begin_write()?;
        self.db_dir(db)?;
        self.commit_admin(
            &format!("drop db {db}"),
            vec![JournalEntry::remove_tree(db.to_owned())],
        )
    }

    pub fn create_collection(&self, db: &str, collection: &str, format: Format) -> Result<()> {
        validate_db_name(db)?;
        validate_new_collection_name(collection)?;
        let _push = self.push_guard();
        let _lock = self.begin_write()?;
        let dir = self.db_dir(db)?.join(collection);
        if dir.join(META_FILE).is_file() {
            return Err(already_exists("collection", collection));
        }
        self.write_meta(
            &format!("init collection {db}/{collection} ({})", format.extension()),
            db,
            collection,
            &CollectionMeta::new(format),
        )
    }

    pub fn drop_collection(&self, db: &str, collection: &str) -> Result<()> {
        let _push = self.push_guard();
        let _lock = self.begin_write()?;
        self.collection_dir(db, collection)?;
        self.commit_admin(
            &format!("drop collection {db}/{collection}"),
            vec![JournalEntry::remove_tree(format!("{db}/{collection}"))],
        )
    }

    pub fn rename_collection(&self, db: &str, from: &str, to: &str) -> Result<()> {
        validate_db_name(db)?;
        validate_new_collection_name(to)?;
        let _push = self.push_guard();
        let _lock = self.begin_write()?;
        let source = self.collection_dir(db, from)?;
        self.snapshot.load().collection(db, from)?;
        let target = self.db_dir(db)?.join(to);
        if target.exists() {
            return Err(already_exists("collection", to));
        }
        let mut files = Vec::new();
        tree_files(&source, &source, &mut files)?;
        let mut entries = Vec::with_capacity(files.len() + 1);
        for relative in files {
            let bytes = fs::read(source.join(&relative)).at(source.join(&relative))?;
            entries.push(JournalEntry::write(
                format!("{db}/{to}/{relative}"),
                &bytes,
                None,
            ));
        }
        entries.push(JournalEntry::remove_tree(format!("{db}/{from}")));
        self.commit_admin(
            &format!("rename collection {db}/{from} to {db}/{to}"),
            entries,
        )
    }

    pub fn convert_collection(&self, db: &str, collection: &str, format: Format) -> Result<u64> {
        let _push = self.push_guard();
        let _lock = self.begin_write()?;
        let dir = self.collection_dir(db, collection)?;
        let mut meta = self.collection_meta(db, collection)?;
        if meta.format == format {
            return Ok(0);
        }
        let current = self.snapshot.load_full();
        let snapshot = Arc::new(scan::rescan(&self.root, &current)?);
        self.snapshot.store(Arc::clone(&snapshot));
        let found = snapshot.collection(db, collection)?;
        let refused: Vec<String> = found
            .files
            .iter()
            .filter(|(name, entry)| {
                found.is_duplicate(name) || !matches!(entry.outcome, Outcome::Doc(_))
            })
            .map(|(_, entry)| entry.id.clone())
            .collect();
        if !refused.is_empty() {
            return Err(Error::invalid_document(
                "unreadable_documents",
                format!(
                    "{} documents cannot be read; fix or remove them before converting",
                    refused.len()
                ),
            )
            .with_detail("ids", refused));
        }
        let codec = codec_for(format);
        let validator = compile_validator(&meta, &dir)?;
        let mut entries = Vec::new();
        let mut unfit = Vec::new();
        let mut taken = Vec::new();
        for (name, entry) in found.readable_docs() {
            let mut expected = (*entry.doc).clone();
            if format == Format::Md && !expected.contains_key(BODY_FIELD) {
                expected.insert(BODY_FIELD.to_owned(), Value::String(String::new()));
            }
            let encoded = codec.encode(&entry.doc).ok();
            let Some(bytes) = encoded.filter(|bytes| {
                codec.decode(bytes).ok().as_ref() == Some(&expected)
                    && validator.as_ref().is_none_or(|validator| {
                        let mut checked = expected.clone();
                        for field in SYSTEM_FIELDS {
                            checked.remove(field);
                        }
                        validator.is_valid(&Value::Object(checked))
                    })
            }) else {
                unfit.push(entry.doc["_id"].as_str().unwrap_or_default().to_owned());
                continue;
            };
            let id = name
                .strip_suffix(&format!(".{}", meta.format.extension()))
                .unwrap_or(name);
            let next = format!("{id}.{}", format.extension());
            if dir.join(&next).exists() {
                taken.push(next.clone());
            }
            entries.push(JournalEntry::remove(
                format!("{db}/{collection}/{name}"),
                Some(entry.version.clone()),
            ));
            entries.push(JournalEntry::write(
                format!("{db}/{collection}/{next}"),
                &bytes,
                None,
            ));
        }
        if !unfit.is_empty() {
            return Err(Error::invalid_document(
                "not_representable",
                format!(
                    "{} documents would change in {} or fail the schema",
                    unfit.len(),
                    format.extension()
                ),
            )
            .with_detail("ids", unfit));
        }
        if !taken.is_empty() {
            return Err(already_exists("file", &taken[0]).with_detail("files", taken));
        }
        let converted = u64::try_from(entries.len() / 2).unwrap_or(u64::MAX);
        let from = meta.format;
        meta.format = format;
        entries.push(JournalEntry::write(
            format!("{db}/{collection}/{META_FILE}"),
            &to_file_bytes(&meta),
            None,
        ));
        self.commit_admin(
            &format!(
                "convert collection {db}/{collection} from {} to {}",
                from.extension(),
                format.extension()
            ),
            entries,
        )?;
        Ok(converted)
    }

    pub fn set_schema(&self, db: &str, collection: &str, schema: Option<Value>) -> Result<()> {
        let _push = self.push_guard();
        let _lock = self.begin_write()?;
        let mut meta = self.collection_meta(db, collection)?;
        meta.schema = schema;
        let dir = self.collection_dir(db, collection)?;
        if let Some(validator) = compile_validator(&meta, &dir)? {
            let snapshot = self.snapshot.load();
            let mut failing = Vec::new();
            if let Some(found) = snapshot
                .dbs
                .get(db)
                .and_then(|entry| entry.collections.get(collection))
            {
                for (_, entry) in found.readable_docs() {
                    let mut checked = (*entry.doc).clone();
                    for field in SYSTEM_FIELDS {
                        checked.remove(field);
                    }
                    if !validator.is_valid(&Value::Object(checked)) {
                        failing.push(entry.doc["_id"].as_str().unwrap_or_default().to_owned());
                    }
                }
            }
            if !failing.is_empty() {
                return Err(Error::new(
                    ErrorCode::SchemaViolation,
                    format!("{} documents do not match the new schema", failing.len()),
                )
                .with_detail("ids", failing));
            }
        }
        let action = if meta.schema.is_some() {
            "set schema"
        } else {
            "clear schema"
        };
        self.write_meta(
            &format!("meta {db}/{collection}: {action}"),
            db,
            collection,
            &meta,
        )
    }

    pub fn set_indexes(&self, db: &str, collection: &str, indexes: Vec<IndexSpec>) -> Result<()> {
        let _push = self.push_guard();
        let _lock = self.begin_write()?;
        let mut meta = self.collection_meta(db, collection)?;
        meta.indexes = indexes;
        {
            let snapshot = self.snapshot.load();
            if let Some(found) = snapshot
                .dbs
                .get(db)
                .and_then(|entry| entry.collections.get(collection))
            {
                Indexes::validate_new(db, collection, &meta, found.files.values())?;
            }
        }
        self.write_meta(
            &format!("meta {db}/{collection}: set indexes"),
            db,
            collection,
            &meta,
        )
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let _push = self.push_guard();
        let _lock = self.begin_write()?;
        let before = read_config(&self.root)?;
        let mut config = before.clone();
        config.set(key, value)?;
        if key == "branch" {
            self.check_branch_is_checked_out(&config)?;
        }
        if config == before {
            return Ok(());
        }
        let subject = format!("meta store: set {key}");
        self.commit_admin(
            &subject,
            vec![JournalEntry::write(
                STORE_FILE.to_owned(),
                &to_file_bytes(&config),
                None,
            )],
        )?;
        self.config.store(Arc::new(config.clone()));
        if key == "commit" && config.git && before.commit == CommitMode::Manual {
            self.commit_pending(Some(&subject), None)?;
        }
        Ok(())
    }

    fn check_branch_is_checked_out(&self, config: &StoreConfig) -> Result<()> {
        if !config.git || !git::has_repository(&self.root) {
            return Ok(());
        }
        let head = git::head_branch(&self.root)?;
        if head.as_deref() == Some(config.branch.as_str()) {
            return Ok(());
        }
        Err(Error::new(
            ErrorCode::InvalidConfig,
            format!(
                "branch must name the checked-out branch ({}); switch with git first",
                git::head_shown(head.as_deref())
            ),
        )
        .with_detail("key", "branch")
        .with_detail("value", config.branch.as_str()))
    }

    pub fn set_durability(&self, durability: Durability) -> Result<()> {
        self.set_setting("durability", durability.as_str())
    }
}
