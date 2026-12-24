use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rpds::RedBlackTreeMapSync;
use serde_json::Value;

use crate::codec::{Doc, codec_for};
use crate::config::{CollectionMeta, STORE_FORMAT, from_file_bytes};
use crate::error::AtPath;
use crate::error::{Error, ErrorCode, Result};
use crate::index::Indexes;
use crate::journal::{self, JOURNAL_FILE};
use crate::lock::ReadLock;
use crate::names::{validate_collection_name, validate_db_name, validate_id};
use crate::snapshot::{
    CaseFolding, CollectionSnapshot, DbSnapshot, DocEntry, FileEntry, Invalid, Outcome, Snapshot,
    Unreadable,
};
use crate::store::{DB_FILE, META_FILE, STATE_DIR, child_directories_where};
use crate::txlog::{FileStamp, file_stamp};
use crate::version::version_of;

pub(crate) const SYSTEM_FIELDS: [&str; 4] = ["_id", "_created_at", "_updated_at", "_files"];
pub const GENERATION_FILE: &str = "generation";

const CHECKED_ATTEMPTS: usize = 5;
const RACY_WINDOW: Duration = Duration::from_secs(2);
pub(crate) const SCAN_MAX_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const UNREADABLE_REASON: &str = "unreadable";
pub(crate) const TOO_LARGE_REASON: &str = "too_large";
pub(crate) const LISTED_SKIPPED: usize = 10;
const DOCUMENT_EXTENSIONS: [&str; 5] = ["json", "yaml", "yml", "md", "markdown"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Scope {
    Whole,
    Collection { db: String, collection: String },
}

impl Scope {
    pub(crate) fn collection(db: &str, collection: &str) -> Self {
        Self::Collection {
            db: db.to_owned(),
            collection: collection.to_owned(),
        }
    }

    fn takes_db(&self, name: &str) -> bool {
        match self {
            Self::Whole => true,
            Self::Collection { db, .. } => db == name,
        }
    }

    pub(crate) fn takes(&self, db_name: &str, name: &str) -> bool {
        match self {
            Self::Whole => true,
            Self::Collection { db, collection } => db == db_name && collection == name,
        }
    }

    pub(crate) fn has_valid_names(&self) -> bool {
        match self {
            Self::Whole => true,
            Self::Collection { db, collection } => {
                validate_db_name(db).is_ok() && validate_collection_name(collection).is_ok()
            }
        }
    }
}

fn size_limit(root: &Path) -> u64 {
    crate::store::read_config(root)
        .ok()
        .and_then(|config| config.limits.max_document_bytes)
        .unwrap_or(SCAN_MAX_BYTES)
}

#[derive(Debug, PartialEq, Eq)]
struct Mark {
    generation: u64,
    journal: Option<FileStamp>,
    unfinished: bool,
}

fn mark(root: &Path) -> Result<Mark> {
    Ok(Mark {
        generation: read_generation(root)?,
        journal: file_stamp(&root.join(STATE_DIR).join(JOURNAL_FILE))?,
        unfinished: journal::unfinished_count(root)? > 0,
    })
}

pub(crate) fn checked<T>(root: &Path, scan: impl Fn() -> Result<T>) -> Result<T> {
    let mut previous = None;
    for _ in 0..CHECKED_ATTEMPTS {
        let before = mark(root)?;
        let result = scan()?;
        let after = mark(root)?;
        if before == after && (!after.unfinished || previous.as_ref() == Some(&after)) {
            return Ok(result);
        }
        previous = Some(after);
    }
    Err(Error::new(
        ErrorCode::StoreLockedTimeout,
        "the store kept changing while it was read",
    )
    .with_detail("reason", "store_moving"))
}

pub(crate) fn whole<T>(root: &Path, timeout: Duration, scan: impl Fn() -> Result<T>) -> Result<T> {
    match ReadLock::acquire(root, timeout)? {
        Some(_lock) => scan(),
        None => checked(root, scan),
    }
}

pub(crate) enum Lone {
    Absent,
    Found(Box<FileEntry>),
}

fn lone_file(root: &Path, db: &str, collection: &str, id: &str) -> Result<Option<Lone>> {
    if journal::unfinished_count(root)? > 0 {
        return Ok(None);
    }
    let dir = root.join(db).join(collection);
    if check_db_file(&root.join(db).join(DB_FILE)).is_err() {
        return Ok(None);
    }
    let Ok(meta) = read_meta(&dir) else {
        return Ok(None);
    };
    let Ok(validator) = compile_validator(&meta, &dir) else {
        return Ok(None);
    };
    let name = format!("{id}.{}", meta.format.extension());
    let folded = name.to_ascii_lowercase();
    let mut present = false;
    for entry in fs::read_dir(&dir).at(&dir)? {
        let Ok(found) = entry?.file_name().into_string() else {
            continue;
        };
        if found == name {
            present = true;
        } else if found.to_ascii_lowercase() == folded {
            return Ok(None);
        }
    }
    if !present {
        return Ok(Some(Lone::Absent));
    }
    let path = dir.join(&name);
    let Ok(metadata) = fs::symlink_metadata(&path) else {
        return Ok(None);
    };
    if !metadata.is_file() {
        return Ok(None);
    }
    Ok(Some(
        match read_entry(
            &path,
            id,
            &meta,
            validator.as_ref(),
            &metadata,
            size_limit(root),
        ) {
            Some(entry) => Lone::Found(Box::new(entry)),
            None => Lone::Absent,
        },
    ))
}

pub(crate) fn lone(
    root: &Path,
    timeout: Duration,
    db: &str,
    collection: &str,
    id: &str,
) -> Result<Option<Lone>> {
    whole(root, timeout, || lone_file(root, db, collection, id))
}

pub fn full_scan(root: &Path) -> Result<Snapshot> {
    rescan(root, &Snapshot::default())
}

pub fn read_generation(root: &Path) -> Result<u64> {
    match fs::read_to_string(root.join(STATE_DIR).join(GENERATION_FILE)) {
        Ok(text) => Ok(text.trim().parse().unwrap_or_else(|_| {
            tracing::warn!(
                "the generation file is damaged; every journal record will be applied again"
            );
            0
        })),
        Err(source) if source.kind() == ErrorKind::NotFound => Ok(0),
        Err(source) => Err(source.into()),
    }
}

fn unreadable(db: &str, collection: &str, path: &Path, error: &Error) -> Option<Unreadable> {
    if error.code != ErrorCode::InvalidDocument {
        return None;
    }
    let reason = error
        .details
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("invalid_meta");
    Some(Unreadable {
        db: db.to_owned(),
        collection: collection.to_owned(),
        path: path.to_path_buf(),
        reason: reason.to_owned(),
        message: error.message.clone(),
    })
}

pub fn rescan(root: &Path, prev: &Snapshot) -> Result<Snapshot> {
    rescan_within(root, prev, &Scope::Whole)
}

pub(crate) fn rescan_within(root: &Path, prev: &Snapshot, scope: &Scope) -> Result<Snapshot> {
    let generation = read_generation(root)?;
    let limit = size_limit(root);
    let mut dbs = RedBlackTreeMapSync::new_sync();
    let mut refused = Vec::new();
    for db in child_directories_where(root, DB_FILE, |name| {
        validate_db_name(name).is_ok() && scope.takes_db(name)
    })? {
        let db_file = root.join(&db).join(DB_FILE);
        if let Err(error) = check_db_file(&db_file) {
            refused.push(unreadable(&db, "", &db_file, &error).ok_or(error)?);
            continue;
        }
        let prev_db = prev.dbs.get(&db);
        let mut collections = RedBlackTreeMapSync::new_sync();
        for collection in child_directories_where(&root.join(&db), META_FILE, |name| {
            validate_collection_name(name).is_ok() && scope.takes(&db, name)
        })? {
            let prev_collection = prev_db.and_then(|entry| entry.collections.get(&collection));
            let dir = root.join(&db).join(&collection);
            match scan_collection(&dir, prev_collection, limit) {
                Ok(scanned) => {
                    collections.insert_mut(collection, scanned);
                }
                Err(error) => {
                    let path = dir.join(META_FILE);
                    refused.push(unreadable(&db, &collection, &path, &error).ok_or(error)?);
                }
            }
        }
        dbs.insert_mut(db, DbSnapshot { collections });
    }
    Ok(Snapshot {
        generation,
        dbs,
        unreadable: refused,
    })
}

fn check_db_file(path: &Path) -> Result<()> {
    let value: Value = serde_json::from_slice(&fs::read(path).at(path)?).map_err(|source| {
        Error::invalid_document("invalid_db_file", format!("{}: {source}", path.display()))
            .with_detail("path", path.display().to_string())
    })?;
    let format = value.get("format").and_then(Value::as_u64).unwrap_or(1);
    if format > u64::from(STORE_FORMAT) {
        return Err(Error::new(
            ErrorCode::UnsupportedFormat,
            "the db format is newer than this build",
        )
        .with_detail("found", format)
        .with_detail("supported", STORE_FORMAT));
    }
    Ok(())
}

fn read_meta(dir: &Path) -> Result<CollectionMeta> {
    let path = dir.join(META_FILE);
    from_file_bytes(&fs::read(&path).at(&path)?).map_err(|source| {
        Error::invalid_document(
            "invalid_meta",
            format!("{}: {}", path.display(), source.message),
        )
        .with_detail("path", path.display().to_string())
    })
}

pub(crate) fn compile_validator(
    meta: &CollectionMeta,
    dir: &Path,
) -> Result<Option<jsonschema::Validator>> {
    match &meta.schema {
        Some(schema) => Ok(Some(jsonschema::validator_for(schema).map_err(
            |source| {
                Error::invalid_document(
                    "invalid_schema",
                    format!("{}: {source}", dir.join(META_FILE).display()),
                )
                .with_detail("path", dir.join(META_FILE).display().to_string())
            },
        )?)),
        None => Ok(None),
    }
}

#[cfg(unix)]
fn inode_of(metadata: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.ino()
}

#[cfg(not(unix))]
fn inode_of(_metadata: &fs::Metadata) -> u64 {
    0
}

pub(crate) fn file_entry(
    path: &Path,
    stem: &str,
    meta: &CollectionMeta,
    validator: Option<&jsonschema::Validator>,
    bytes: &[u8],
    metadata: &fs::Metadata,
) -> FileEntry {
    let mut entry = FileEntry {
        id: stem.to_owned(),
        size: 0,
        mtime_ns: 0,
        inode: 0,
        racy: false,
        outcome: load(path, stem, meta, validator, bytes),
    };
    stamp(&mut entry, metadata);
    entry
}

pub(crate) fn stamp(entry: &mut FileEntry, metadata: &fs::Metadata) {
    entry.size = metadata.len();
    entry.mtime_ns = modified_ns(metadata);
    entry.inode = inode_of(metadata);
    entry.racy = metadata.modified().is_ok_and(|modified| {
        SystemTime::now()
            .duration_since(modified)
            .map_or(true, |elapsed| elapsed < RACY_WINDOW)
    });
}

fn unchanged_bytes(known: &FileEntry, bytes: &[u8]) -> bool {
    matches!(&known.outcome, Outcome::Doc(found) if found.version == version_of(bytes))
}

fn modified_ns(metadata: &fs::Metadata) -> i128 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|elapsed| i128::try_from(elapsed.as_nanos()).ok())
        .unwrap_or(0)
}

fn is_document_name(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, extension)| DOCUMENT_EXTENSIONS.contains(&extension))
}

fn examined_every_scan(entry: &FileEntry) -> bool {
    matches!(&entry.outcome, Outcome::Invalid(found)
        if found.reason == UNREADABLE_REASON || found.reason == TOO_LARGE_REASON)
}

fn unread_entry(
    path: &Path,
    stem: &str,
    reason: &str,
    metadata: Option<&fs::Metadata>,
) -> FileEntry {
    let outcome = if validate_id(stem).is_err() {
        Outcome::BadName {
            path: path.to_path_buf(),
        }
    } else {
        invalid(path, reason)
    };
    let mut entry = FileEntry {
        id: stem.to_owned(),
        size: 0,
        mtime_ns: 0,
        inode: 0,
        racy: false,
        outcome,
    };
    if let Some(metadata) = metadata {
        stamp(&mut entry, metadata);
    }
    entry
}

pub(crate) fn read_entry(
    path: &Path,
    stem: &str,
    meta: &CollectionMeta,
    validator: Option<&jsonschema::Validator>,
    metadata: &fs::Metadata,
    limit: u64,
) -> Option<FileEntry> {
    if metadata.len() > limit {
        return Some(unread_entry(path, stem, TOO_LARGE_REASON, Some(metadata)));
    }
    match fs::read(path) {
        Ok(bytes) => Some(file_entry(path, stem, meta, validator, &bytes, metadata)),
        Err(source) if source.kind() == ErrorKind::NotFound => None,
        Err(_) => Some(unread_entry(path, stem, UNREADABLE_REASON, Some(metadata))),
    }
}

fn place(
    files: &mut RedBlackTreeMapSync<String, FileEntry>,
    folding: &mut CaseFolding,
    name: String,
    entry: FileEntry,
) {
    if let Some(old) = files.get(&name) {
        folding.remove(&name, old);
    }
    folding.add(&name, &entry);
    files.insert_mut(name, entry);
}

struct Pending {
    name: String,
    path: PathBuf,
    stem_len: usize,
    metadata: fs::Metadata,
}

fn read_pending(
    pending: &[Pending],
    meta: &CollectionMeta,
    validator: Option<&jsonschema::Validator>,
    limit: u64,
) -> Vec<Option<FileEntry>> {
    crate::parallel::map(pending, |item| {
        let stem = &item.name[..item.stem_len];
        read_entry(&item.path, stem, meta, validator, &item.metadata, limit)
    })
}

fn scan_collection(
    dir: &Path,
    prev: Option<&CollectionSnapshot>,
    limit: u64,
) -> Result<CollectionSnapshot> {
    let meta = read_meta(dir)?;
    let reusable = prev.filter(|snapshot| snapshot.meta == meta);
    let validator = compile_validator(&meta, dir)?;
    let suffix = format!(".{}", meta.format.extension());
    let mut files =
        reusable.map_or_else(RedBlackTreeMapSync::new_sync, |known| known.files.clone());
    let mut folding = reusable.map_or_else(CaseFolding::default, |known| CaseFolding {
        folded_names: known.folded_names.clone(),
        case_duplicates: known.case_duplicates.clone(),
    });
    let mut seen = Vec::new();
    let mut changed = Vec::new();
    let mut skipped = Vec::new();
    let mut pending = Vec::new();
    for entry in fs::read_dir(dir).at(dir)? {
        let entry = entry?;
        let name = match entry.file_name().into_string() {
            Ok(name) => name,
            Err(raw) => {
                skipped.push(raw.to_string_lossy().into_owned());
                continue;
            }
        };
        if name.starts_with('.') || name == META_FILE {
            continue;
        }
        crate::hooks::entry_examined();
        let path = entry.path();
        let stem = name.strip_suffix(&suffix);
        let file_type = match entry.file_type() {
            Ok(file_type) => file_type,
            Err(source) if source.kind() == ErrorKind::NotFound => continue,
            Err(_) => {
                if let Some(stem) = stem {
                    changed.push(name.clone());
                    seen.push(name.clone());
                    place(
                        &mut files,
                        &mut folding,
                        name.clone(),
                        unread_entry(&path, stem, UNREADABLE_REASON, None),
                    );
                }
                continue;
            }
        };
        if file_type.is_symlink() {
            skipped.push(name);
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let Some(stem) = stem else {
            if is_document_name(&name) {
                skipped.push(name);
            }
            continue;
        };
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(source) if source.kind() == ErrorKind::NotFound => continue,
            Err(_) => {
                changed.push(name.clone());
                seen.push(name.clone());
                place(
                    &mut files,
                    &mut folding,
                    name.clone(),
                    unread_entry(&path, stem, UNREADABLE_REASON, None),
                );
                continue;
            }
        };
        let previous = reusable
            .and_then(|snapshot| snapshot.files.get(&name))
            .filter(|known| {
                !examined_every_scan(known)
                    && known.size == metadata.len()
                    && known.mtime_ns == modified_ns(&metadata)
                    && known.inode == inode_of(&metadata)
            });
        let file_entry = match previous {
            Some(known) if !known.racy => {
                seen.push(name);
                continue;
            }
            Some(known) => match fs::read(&path) {
                Ok(bytes) if unchanged_bytes(known, &bytes) => {
                    let mut kept = known.clone();
                    stamp(&mut kept, &metadata);
                    kept
                }
                Ok(bytes) => {
                    changed.push(name.clone());
                    file_entry(&path, stem, &meta, validator.as_ref(), &bytes, &metadata)
                }
                Err(source) if source.kind() == ErrorKind::NotFound => continue,
                Err(_) => {
                    changed.push(name.clone());
                    unread_entry(&path, stem, UNREADABLE_REASON, Some(&metadata))
                }
            },
            None => {
                let stem_len = stem.len();
                pending.push(Pending {
                    name,
                    path,
                    stem_len,
                    metadata,
                });
                continue;
            }
        };
        seen.push(name.clone());
        place(&mut files, &mut folding, name, file_entry);
    }
    let read = read_pending(&pending, &meta, validator.as_ref(), limit);
    for (item, entry) in pending.into_iter().zip(read) {
        let Some(entry) = entry else {
            continue;
        };
        changed.push(item.name.clone());
        seen.push(item.name.clone());
        place(&mut files, &mut folding, item.name, entry);
    }
    let mut gone = Vec::new();
    if let Some(known) = reusable
        && seen.len() != files.size()
    {
        let seen: HashSet<&str> = seen.iter().map(String::as_str).collect();
        for (name, old) in known.files.iter() {
            if !seen.contains(name.as_str()) {
                gone.push((name, old));
            }
        }
        for (name, old) in &gone {
            folding.remove(name, old);
            files.remove_mut(*name);
        }
    }
    let skipped_count = u64::try_from(skipped.len()).unwrap_or(u64::MAX);
    skipped.sort();
    skipped.truncate(LISTED_SKIPPED);
    let CaseFolding {
        folded_names,
        case_duplicates,
    } = folding;
    let indexes = match reusable {
        Some(known) => {
            let mut indexes = known.indexes.clone();
            for (_, old) in &gone {
                indexes.apply(Some(old), None);
            }
            for name in &changed {
                if let Some(new) = files.get(name) {
                    indexes.apply(known.files.get(name), Some(new));
                }
            }
            indexes
        }
        None => Indexes::build(&meta, files.values())?,
    };
    Ok(CollectionSnapshot {
        meta,
        files,
        case_duplicates,
        folded_names,
        indexes,
        skipped,
        skipped_count,
    })
}

fn invalid(path: &Path, reason: impl Into<String>) -> Outcome {
    Outcome::Invalid(Invalid {
        path: path.to_path_buf(),
        reason: reason.into(),
    })
}

fn load(
    path: &Path,
    stem: &str,
    meta: &CollectionMeta,
    validator: Option<&jsonschema::Validator>,
    bytes: &[u8],
) -> Outcome {
    if validate_id(stem).is_err() {
        return Outcome::BadName {
            path: path.to_path_buf(),
        };
    }
    let mut doc: Doc = match codec_for(meta.format).decode(bytes) {
        Ok(doc) => doc,
        Err(error) => return invalid(path, error.message),
    };
    if let Some(validator) = validator {
        let mut checked = doc.clone();
        for field in SYSTEM_FIELDS {
            checked.remove(field);
        }
        if !validator.is_valid(&Value::Object(checked)) {
            return invalid(path, "schema");
        }
    }
    let stored_id = doc.get("_id").cloned();
    let id_mismatch = matches!(&stored_id, Some(value) if value.as_str() != Some(stem));
    if stored_id.is_none() || id_mismatch {
        doc.insert("_id".to_owned(), Value::String(stem.to_owned()));
    }
    Outcome::Doc(DocEntry {
        version: version_of(bytes),
        doc: Arc::new(doc),
        id_mismatch,
    })
}

pub(crate) struct FileRef<'a> {
    pub db: &'a str,
    pub collection: &'a str,
    pub file_name: &'a str,
}

pub(crate) fn refresh_files(
    root: &Path,
    prev: &Snapshot,
    files: &[FileRef<'_>],
) -> Result<Snapshot> {
    let mut next = prev.clone();
    let limit = size_limit(root);
    for file in files {
        let refreshed =
            next.update_collection(file.db, file.collection, |collection| -> Result<()> {
                let dir = root.join(file.db).join(file.collection);
                let path = dir.join(file.file_name);
                let suffix = format!(".{}", collection.meta.format.extension());
                let Some(stem) = file.file_name.strip_suffix(&suffix) else {
                    return Ok(());
                };
                let entry = match fs::metadata(&path) {
                    Ok(metadata) => {
                        let validator = compile_validator(&collection.meta, &dir)?;
                        read_entry(
                            &path,
                            stem,
                            &collection.meta,
                            validator.as_ref(),
                            &metadata,
                            limit,
                        )
                    }
                    Err(source) if source.kind() == ErrorKind::NotFound => None,
                    Err(_) => Some(unread_entry(&path, stem, UNREADABLE_REASON, None)),
                };
                collection.put_file(file.file_name, entry);
                Ok(())
            });
        refreshed.transpose()?;
    }
    Ok(next)
}
