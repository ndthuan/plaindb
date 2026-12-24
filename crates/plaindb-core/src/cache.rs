use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rpds::RedBlackTreeMapSync;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use crate::atomic::{remove_temp_files, replace_unsynced_by};
use crate::codec::Doc;
use crate::config::{CollectionMeta, from_file_bytes};
use crate::error::{Error, ErrorCode, Result};
use crate::index::{IndexDump, Indexes};
use crate::names::{validate_collection_name, validate_db_name};
use crate::scan::Scope;
use crate::snapshot::{
    CaseFolding, CollectionSnapshot, DocEntry, FileEntry, Invalid, Outcome, Snapshot,
};
use crate::store::{META_FILE, STATE_DIR};

pub const CACHE_DIR: &str = "index-cache";
pub const WHOLE_STORE_FILES: [&str; 2] = ["index-cache.bin", "index-cache.changes"];
const CACHE_SUFFIX: &str = ".bin";
const CHANGES_SUFFIX: &str = ".changes";
const MIN_CHANGES_ROOM: u64 = 256 * 1024;
const CHANGES_SHARE: usize = 8;
const MIN_CHANGED_FILES: usize = 4096;
const FRAME_HEAD: usize = 24;
const CACHE_FORMAT: u32 = 3;
pub const DECODER_REVISION: u32 = 8;

#[derive(Serialize, Deserialize)]
struct Header {
    format: u32,
    generation: u64,
    meta_hash: String,
    decoder_revision: u32,
    body_hash: String,
}

impl Header {
    fn current_at(&self, revision: u32) -> bool {
        self.format == CACHE_FORMAT && self.decoder_revision == revision
    }
}

#[derive(Serialize)]
struct BodyRef<'a> {
    files: Vec<FileRef<'a>>,
    indexes: IndexDump,
    skipped: &'a [String],
    skipped_count: u64,
}

#[derive(Serialize)]
struct FileRef<'a> {
    name: &'a str,
    id: &'a str,
    size: u64,
    mtime_ns: i64,
    inode: u64,
    racy: bool,
    outcome: OutcomeRef<'a>,
}

#[derive(Serialize)]
enum OutcomeRef<'a> {
    Doc {
        version: &'a str,
        doc: &'a Doc,
        id_mismatch: bool,
    },
    Invalid {
        reason: &'a str,
    },
    BadName,
}

#[derive(Deserialize)]
struct Body {
    files: Vec<FileOwned>,
    indexes: IndexDump,
    skipped: Vec<String>,
    skipped_count: u64,
}

#[derive(Deserialize)]
struct FileOwned {
    name: String,
    id: String,
    size: u64,
    mtime_ns: i64,
    inode: u64,
    racy: bool,
    outcome: OutcomeOwned,
}

#[derive(Deserialize)]
enum OutcomeOwned {
    Doc {
        version: String,
        doc: Doc,
        id_mismatch: bool,
    },
    Invalid {
        reason: String,
    },
    BadName,
}

#[derive(Serialize)]
struct ChangesRef<'a> {
    base: &'a str,
    generation: u64,
    changes: Vec<ChangeRef<'a>>,
}

#[derive(Serialize)]
struct ChangeRef<'a> {
    name: &'a str,
    file: Option<FileRef<'a>>,
}

#[derive(Deserialize)]
struct ChangesOwned {
    base: String,
    generation: u64,
    changes: Vec<ChangeOwned>,
}

#[derive(Deserialize)]
struct ChangeOwned {
    name: String,
    file: Option<FileOwned>,
}

type Place = (String, String);

#[derive(Debug)]
pub(crate) struct Mark {
    snapshot: Arc<Snapshot>,
    bases: BTreeMap<Place, String>,
}

struct Pair<'a> {
    root: &'a Path,
    db: &'a str,
    collection: &'a str,
}

impl Pair<'_> {
    fn file(&self, suffix: &str) -> PathBuf {
        cache_dir(self.root)
            .join(self.db)
            .join(format!("{}{suffix}", self.collection))
    }

    fn cache_path(&self) -> PathBuf {
        self.file(CACHE_SUFFIX)
    }

    fn changes_path(&self) -> PathBuf {
        self.file(CHANGES_SUFFIX)
    }

    fn collection_dir(&self) -> PathBuf {
        self.root.join(self.db).join(self.collection)
    }

    fn read_meta(&self) -> Option<(String, CollectionMeta)> {
        let bytes = fs::read(self.collection_dir().join(META_FILE)).ok()?;
        let meta = from_file_bytes(&bytes).ok()?;
        let mut hasher = Sha1::new();
        hasher.update(format!("{}/{}\0", self.db, self.collection).as_bytes());
        hasher.update(&bytes);
        Some((hex(hasher), meta))
    }

    fn discard(&self) {
        let _ = fs::remove_file(self.cache_path());
        let _ = fs::remove_file(self.changes_path());
    }
}

fn cache_dir(root: &Path) -> PathBuf {
    root.join(STATE_DIR).join(CACHE_DIR)
}

fn names_in(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

fn stored_dbs(root: &Path) -> BTreeSet<String> {
    names_in(&cache_dir(root))
        .into_iter()
        .filter(|name| validate_db_name(name).is_ok())
        .collect()
}

fn stored_places(root: &Path) -> BTreeSet<Place> {
    let mut places = BTreeSet::new();
    for db in stored_dbs(root) {
        for name in names_in(&cache_dir(root).join(&db)) {
            let collection = name
                .strip_suffix(CACHE_SUFFIX)
                .or_else(|| name.strip_suffix(CHANGES_SUFFIX));
            if let Some(collection) = collection
                && validate_collection_name(collection).is_ok()
            {
                places.insert((db.clone(), collection.to_owned()));
            }
        }
    }
    places
}

fn hex(hasher: Sha1) -> String {
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct Hashing<T> {
    inner: T,
    hasher: Sha1,
}

impl<T> Hashing<T> {
    fn new(inner: T, meta_hash: &str) -> Self {
        let mut hasher = Sha1::new();
        hasher.update(meta_hash.as_bytes());
        Self { inner, hasher }
    }
}

impl<T: Read> Read for Hashing<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.inner.read(buf)?;
        self.hasher.update(&buf[..count]);
        Ok(count)
    }
}

impl<T: Write> Write for Hashing<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let count = self.inner.write(buf)?;
        self.hasher.update(&buf[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn open_cache(pair: &Pair) -> Option<BufReader<File>> {
    File::open(pair.cache_path()).ok().map(BufReader::new)
}

fn current_header(pair: &Pair) -> Option<Header> {
    let header: Header = rmp_serde::decode::from_read(open_cache(pair)?).ok()?;
    header.current_at(DECODER_REVISION).then_some(header)
}

fn sha1_of(bytes: &[u8]) -> [u8; 20] {
    let mut hasher = Sha1::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

struct Appended {
    records: Vec<ChangesOwned>,
    sound: bool,
}

fn read_appended(path: &Path) -> Appended {
    let mut appended = Appended {
        records: Vec::new(),
        sound: true,
    };
    let Ok(bytes) = fs::read(path) else {
        return appended;
    };
    let mut rest = bytes.as_slice();
    while !rest.is_empty() {
        let record = rest.split_at_checked(FRAME_HEAD).and_then(|(head, tail)| {
            let (length, hash) = head.split_at(4);
            let length = u32::from_le_bytes([length[0], length[1], length[2], length[3]]);
            let (payload, tail) = tail.split_at_checked(length as usize)?;
            if sha1_of(payload) != hash {
                return None;
            }
            let record = rmp_serde::from_slice::<ChangesOwned>(payload).ok()?;
            Some((record, tail))
        });
        let Some((record, tail)) = record else {
            appended.sound = false;
            break;
        };
        appended.records.push(record);
        rest = tail;
    }
    appended
}

fn read_changes(pair: &Pair, base: &str) -> Vec<ChangesOwned> {
    let mut records = read_appended(&pair.changes_path()).records;
    records.retain(|record| record.base == base);
    records
}

fn pair_generation(pair: &Pair) -> Option<u64> {
    let header = current_header(pair)?;
    let appended = read_changes(pair, &header.body_hash)
        .iter()
        .map(|record| record.generation)
        .max();
    Some(appended.map_or(header.generation, |last| last.max(header.generation)))
}

pub fn discard(root: &Path) {
    let _ = fs::remove_dir_all(cache_dir(root));
    discard_whole_store_files(root);
}

fn discard_whole_store_files(root: &Path) {
    for name in WHOLE_STORE_FILES {
        let _ = fs::remove_file(root.join(STATE_DIR).join(name));
    }
}

fn discard_dropped(root: &Path) {
    for (db, collection) in stored_places(root) {
        let pair = Pair {
            root,
            db: &db,
            collection: &collection,
        };
        if !pair.collection_dir().join(META_FILE).is_file() {
            pair.discard();
        }
    }
    for db in stored_dbs(root) {
        let dir = cache_dir(root).join(db);
        let _ = remove_temp_files(&dir);
        let _ = fs::remove_dir(dir);
    }
}

pub(crate) enum CacheRead {
    Missing,
    Unusable,
    Usable(Snapshot),
}

struct Loaded {
    collection: CollectionSnapshot,
    generation: u64,
    base: String,
}

enum PairRead {
    Missing,
    Unusable { discard: bool },
    Usable(Box<Loaded>),
}

pub(crate) fn read(root: &Path) -> CacheRead {
    read_at(root, DECODER_REVISION)
}

fn read_at(root: &Path, revision: u32) -> CacheRead {
    let mut snapshot = Snapshot::default();
    let mut found = false;
    for (db, collection) in stored_places(root) {
        let pair = Pair {
            root,
            db: &db,
            collection: &collection,
        };
        match read_pair(&pair, revision) {
            PairRead::Missing => {}
            PairRead::Unusable { .. } => return CacheRead::Unusable,
            PairRead::Usable(loaded) => {
                found = true;
                snapshot.generation = snapshot.generation.max(loaded.generation);
                snapshot.insert_collection(&db, &collection, loaded.collection);
            }
        }
    }
    if found {
        CacheRead::Usable(snapshot)
    } else {
        CacheRead::Missing
    }
}

fn read_pair(pair: &Pair, revision: u32) -> PairRead {
    let Some(mut reader) = open_cache(pair) else {
        return PairRead::Missing;
    };
    let Ok(header) = rmp_serde::decode::from_read::<_, Header>(&mut reader) else {
        return PairRead::Unusable { discard: true };
    };
    if !header.current_at(revision) {
        return PairRead::Unusable { discard: true };
    }
    let Some((meta_hash, meta)) = pair.read_meta() else {
        return PairRead::Unusable { discard: false };
    };
    if meta_hash != header.meta_hash {
        return PairRead::Unusable { discard: false };
    }
    let mut hashing = Hashing::new(reader, &meta_hash);
    let Ok(body) = rmp_serde::decode::from_read::<_, Body>(&mut hashing) else {
        return PairRead::Unusable { discard: true };
    };
    if !hashing.read(&mut [0]).is_ok_and(|count| count == 0)
        || hex(hashing.hasher) != header.body_hash
    {
        return PairRead::Unusable { discard: true };
    }
    let dir = pair.collection_dir();
    let Some(mut collection) = assemble(&dir, body, meta) else {
        return PairRead::Unusable { discard: true };
    };
    let mut generation = header.generation;
    for record in read_changes(pair, &header.body_hash) {
        generation = generation.max(record.generation);
        for change in record.changes {
            let entry = change.file.map(|file| file_entry(file, &dir));
            collection.put_file(&change.name, entry);
        }
    }
    PairRead::Usable(Box::new(Loaded {
        collection,
        generation,
        base: header.body_hash,
    }))
}

#[doc(hidden)]
#[cfg(feature = "test-hooks")]
pub mod testing {
    use std::path::{Path, PathBuf};

    use super::{CacheRead, DECODER_REVISION, Pair, Snapshot, pair_generation, read_at};

    fn pair<'a>(root: &'a Path, db: &'a str, collection: &'a str) -> Pair<'a> {
        Pair {
            root,
            db,
            collection,
        }
    }

    pub fn cache_path(root: &Path, db: &str, collection: &str) -> PathBuf {
        pair(root, db, collection).cache_path()
    }

    pub fn changes_path(root: &Path, db: &str, collection: &str) -> PathBuf {
        pair(root, db, collection).changes_path()
    }

    pub fn stored_generation(root: &Path, db: &str, collection: &str) -> Option<u64> {
        pair_generation(&pair(root, db, collection))
    }

    pub fn usable_at_revision(root: &Path, revision: u32) -> bool {
        matches!(read_at(root, revision), CacheRead::Usable(_))
    }

    pub fn load(root: &Path) -> Option<Snapshot> {
        match read_at(root, DECODER_REVISION) {
            CacheRead::Usable(snapshot) => Some(snapshot),
            CacheRead::Missing | CacheRead::Unusable => None,
        }
    }
}

pub(crate) fn load_mark(root: &Path, scope: &Scope) -> Mark {
    let places = match scope {
        Scope::Whole => stored_places(root),
        Scope::Collection { db, collection } if scope.has_valid_names() => {
            BTreeSet::from([(db.clone(), collection.clone())])
        }
        Scope::Collection { .. } => BTreeSet::new(),
    };
    let mut snapshot = Snapshot::default();
    let mut bases = BTreeMap::new();
    for (db, collection) in places {
        let pair = Pair {
            root,
            db: &db,
            collection: &collection,
        };
        match read_pair(&pair, DECODER_REVISION) {
            PairRead::Usable(loaded) => {
                snapshot.generation = snapshot.generation.max(loaded.generation);
                snapshot.insert_collection(&db, &collection, loaded.collection);
                bases.insert((db, collection), loaded.base);
            }
            PairRead::Unusable { discard: true } => {
                tracing::warn!(
                    "the index cache of {db}/{collection} is unreadable and was discarded"
                );
                pair.discard();
            }
            PairRead::Unusable { discard: false } | PairRead::Missing => {}
        }
    }
    Mark {
        snapshot: Arc::new(snapshot),
        bases,
    }
}

impl Mark {
    pub(crate) fn snapshot(&self) -> &Arc<Snapshot> {
        &self.snapshot
    }

    fn known(&self, db: &str, collection: &str) -> Option<(&str, &CollectionSnapshot)> {
        let base = self.bases.get(&(db.to_owned(), collection.to_owned()))?;
        let known = self.snapshot.dbs.get(db)?.collections.get(collection)?;
        Some((base, known))
    }
}

fn assemble(dir: &Path, body: Body, meta: CollectionMeta) -> Option<CollectionSnapshot> {
    let ids: Vec<String> = body.files.iter().map(|file| file.id.clone()).collect();
    let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let mut files = RedBlackTreeMapSync::new_sync();
    for file in body.files {
        files.insert_mut(file.name.clone(), file_entry(file, dir));
    }
    let indexes = Indexes::restore(&meta, body.indexes, &id_refs)?;
    let CaseFolding {
        folded_names,
        case_duplicates,
    } = CaseFolding::of(&files);
    Some(CollectionSnapshot {
        meta,
        files,
        case_duplicates,
        folded_names,
        indexes,
        skipped: body.skipped,
        skipped_count: body.skipped_count,
    })
}

fn file_entry(file: FileOwned, dir: &Path) -> FileEntry {
    let outcome = match file.outcome {
        OutcomeOwned::Doc {
            version,
            doc,
            id_mismatch,
        } => Outcome::Doc(DocEntry {
            version,
            doc: Arc::new(doc),
            id_mismatch,
        }),
        OutcomeOwned::Invalid { reason } => Outcome::Invalid(Invalid {
            path: dir.join(&file.name),
            reason,
        }),
        OutcomeOwned::BadName => Outcome::BadName {
            path: dir.join(&file.name),
        },
    };
    FileEntry {
        id: file.id,
        size: file.size,
        mtime_ns: i128::from(file.mtime_ns),
        inode: file.inode,
        racy: file.racy,
        outcome,
    }
}

fn file_ref<'a>(name: &'a str, entry: &'a FileEntry) -> FileRef<'a> {
    let outcome = match &entry.outcome {
        Outcome::Doc(found) => OutcomeRef::Doc {
            version: &found.version,
            doc: &found.doc,
            id_mismatch: found.id_mismatch,
        },
        Outcome::Invalid(invalid) => OutcomeRef::Invalid {
            reason: &invalid.reason,
        },
        Outcome::BadName { .. } => OutcomeRef::BadName,
    };
    FileRef {
        name,
        id: &entry.id,
        size: entry.size,
        mtime_ns: i64::try_from(entry.mtime_ns).unwrap_or(0),
        inode: entry.inode,
        racy: entry.racy,
        outcome,
    }
}

fn encode<T: Serialize>(out: &mut impl Write, value: &T) -> Result<()> {
    rmp_serde::encode::write(out, value)
        .map_err(|source| Error::new(ErrorCode::Io, source.to_string()))
}

fn write_whole(
    pair: &Pair,
    collection: &CollectionSnapshot,
    generation: u64,
) -> Result<Option<String>> {
    let Some((meta_hash, meta)) = pair.read_meta() else {
        return Ok(None);
    };
    if collection.meta != meta {
        return Ok(None);
    }
    let lookup: HashMap<&str, u32> = collection
        .files
        .values()
        .zip(0..)
        .map(|(entry, ordinal)| (entry.id.as_str(), ordinal))
        .collect();
    let body = BodyRef {
        files: collection
            .files
            .iter()
            .map(|(name, entry)| file_ref(name, entry))
            .collect(),
        indexes: collection.indexes.dump(&lookup),
        skipped: &collection.skipped,
        skipped_count: collection.skipped_count,
    };
    let mut sink = Hashing::new(io::sink(), &meta_hash);
    encode(&mut sink, &body)?;
    let header = Header {
        format: CACHE_FORMAT,
        generation,
        meta_hash,
        decoder_revision: DECODER_REVISION,
        body_hash: hex(sink.hasher),
    };
    replace_unsynced_by(&pair.cache_path(), |file| {
        let mut out = BufWriter::new(file);
        encode(&mut out, &header)?;
        encode(&mut out, &body)?;
        Ok(out.flush()?)
    })?;
    let _ = fs::remove_file(pair.changes_path());
    Ok(Some(header.body_hash))
}

fn changes_between<'a>(
    old: &'a CollectionSnapshot,
    new: &'a CollectionSnapshot,
) -> Option<Vec<ChangeRef<'a>>> {
    if old.meta != new.meta || old.skipped != new.skipped || old.skipped_count != new.skipped_count
    {
        return None;
    }
    let mut changes = Vec::new();
    let mut before = old.files.iter().peekable();
    let mut after = new.files.iter().peekable();
    loop {
        let order = match (before.peek(), after.peek()) {
            (None, None) => return Some(changes),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some((left, _)), Some((right, _))) => left.cmp(right),
        };
        let gone = if order.is_le() { before.next() } else { None };
        let here = if order.is_ge() { after.next() } else { None };
        let (name, file) = match (gone, here) {
            (Some((_, left)), Some((_, right))) if same_entry(left, right) => continue,
            (_, Some((name, entry))) => (name, Some(file_ref(name, entry))),
            (Some((name, _)), None) => (name, None),
            (None, None) => return Some(changes),
        };
        changes.push(ChangeRef { name, file });
    }
}

fn framed(record: &ChangesRef) -> Result<Option<Vec<u8>>> {
    let mut frame = vec![0; FRAME_HEAD];
    encode(&mut frame, record)?;
    let Ok(length) = u32::try_from(frame.len() - FRAME_HEAD) else {
        return Ok(None);
    };
    let hash = sha1_of(&frame[FRAME_HEAD..]);
    frame[..4].copy_from_slice(&length.to_le_bytes());
    frame[4..FRAME_HEAD].copy_from_slice(&hash);
    Ok(Some(frame))
}

fn append_changes(
    pair: &Pair,
    base: &str,
    known: &CollectionSnapshot,
    collection: &CollectionSnapshot,
    generation: u64,
) -> Result<bool> {
    let Some(changes) = changes_between(known, collection) else {
        return Ok(false);
    };
    if current_header(pair).is_none_or(|header| header.body_hash != base) {
        return Ok(false);
    }
    let files = collection.files.size();
    if changes.len().saturating_mul(CHANGES_SHARE) > files.max(MIN_CHANGED_FILES) {
        return Ok(false);
    }
    let path = pair.changes_path();
    if !read_appended(&path).sound {
        return Ok(false);
    }
    let Some(frame) = framed(&ChangesRef {
        base,
        generation,
        changes,
    })?
    else {
        return Ok(false);
    };
    let length = (frame.len() - FRAME_HEAD) as u64;
    let whole = fs::metadata(pair.cache_path())?.len();
    let room = (whole / CHANGES_SHARE as u64).max(MIN_CHANGES_ROOM);
    let used = fs::metadata(&path).map_or(0, |metadata| metadata.len());
    if used + length > room {
        return Ok(false);
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?
        .write_all(&frame)?;
    Ok(true)
}

fn save_pair(
    pair: &Pair,
    known: Option<(&str, &CollectionSnapshot)>,
    collection: &CollectionSnapshot,
    generation: u64,
) -> Result<Option<String>> {
    if let Some((base, known)) = known
        && append_changes(pair, base, known, collection, generation)?
    {
        return Ok(Some(base.to_owned()));
    }
    write_whole(pair, collection, generation)
}

pub(crate) fn save(
    root: &Path,
    mark: Option<&Mark>,
    snapshot: &Arc<Snapshot>,
    scope: &Scope,
) -> Mark {
    save_where(root, mark, snapshot, scope, |_| true)
}

pub(crate) fn save_newer(
    root: &Path,
    mark: Option<&Mark>,
    snapshot: &Arc<Snapshot>,
    scope: &Scope,
) -> Mark {
    save_where(root, mark, snapshot, scope, |pair| {
        pair_generation(pair).is_none_or(|stored| snapshot.generation > stored)
    })
}

fn save_where(
    root: &Path,
    mark: Option<&Mark>,
    snapshot: &Arc<Snapshot>,
    scope: &Scope,
    wanted: impl Fn(&Pair) -> bool,
) -> Mark {
    let mut bases = BTreeMap::new();
    for (db, db_snapshot) in snapshot.dbs.iter() {
        for (name, collection) in db_snapshot.collections.iter() {
            let pair = Pair {
                root,
                db,
                collection: name,
            };
            let known = mark.and_then(|mark| mark.known(db, name));
            let base = match known {
                Some((base, known)) if same_collection(known, collection) => Some(base.to_owned()),
                _ if !wanted(&pair) => None,
                _ => save_pair(&pair, known, collection, snapshot.generation).unwrap_or_else(
                    |error| {
                        tracing::debug!(
                            "the index cache of {db}/{name} could not be written: {}",
                            error.message
                        );
                        None
                    },
                ),
            };
            if let Some(base) = base {
                bases.insert((db.clone(), name.clone()), base);
            }
        }
    }
    discard_whole_store_files(root);
    if matches!(scope, Scope::Whole) {
        discard_dropped(root);
    }
    Mark {
        snapshot: Arc::clone(snapshot),
        bases,
    }
}

fn same_collection(left: &CollectionSnapshot, right: &CollectionSnapshot) -> bool {
    left.meta == right.meta
        && left.skipped == right.skipped
        && left.skipped_count == right.skipped_count
        && left.files.size() == right.files.size()
        && left.files.iter().zip(right.files.iter()).all(
            |((left_name, left_entry), (right_name, right_entry))| {
                left_name == right_name && same_entry(left_entry, right_entry)
            },
        )
}

fn same_entry(left: &FileEntry, right: &FileEntry) -> bool {
    left.size == right.size
        && left.mtime_ns == right.mtime_ns
        && left.inode == right.inode
        && left.racy == right.racy
        && match (&left.outcome, &right.outcome) {
            (Outcome::Doc(a), Outcome::Doc(b)) => Arc::ptr_eq(&a.doc, &b.doc),
            (Outcome::Invalid(a), Outcome::Invalid(b)) => a == b,
            (Outcome::BadName { path: a }, Outcome::BadName { path: b }) => a == b,
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use proptest::prelude::*;

    use super::{ChangesRef, framed, load_mark, read_appended, save};
    use crate::config::Format;
    use crate::scan::{Scope, full_scan};
    use crate::store::Store;

    const CHANGES: &str = "notes.changes";

    fn written(records: &[(String, u64)]) -> (tempfile::TempDir, Vec<u8>, Vec<usize>) {
        let dir = tempfile::tempdir().unwrap();
        let mut bytes = Vec::new();
        let mut ends = Vec::new();
        for (base, generation) in records {
            let record = ChangesRef {
                base,
                generation: *generation,
                changes: Vec::new(),
            };
            bytes.extend(framed(&record).unwrap().unwrap());
            ends.push(bytes.len());
        }
        (dir, bytes, ends)
    }

    fn read_back(dir: &tempfile::TempDir) -> (Vec<(String, u64)>, bool) {
        let appended = read_appended(&dir.path().join(CHANGES));
        let records = appended
            .records
            .into_iter()
            .map(|record| (record.base, record.generation))
            .collect();
        (records, appended.sound)
    }

    fn records() -> impl Strategy<Value = Vec<(String, u64)>> {
        prop::collection::vec(("[0-9a-f]{40}", any::<u64>()), 1..6)
    }

    #[test]
    fn entries_read_under_an_earlier_schema_are_not_added_to_a_later_cache() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let store = Store::init(root).unwrap();
        store.create_db("main").unwrap();
        store
            .create_collection("main", "items", Format::Json)
            .unwrap();
        drop(store);
        let earlier = load_mark(root, &Scope::Whole);
        assert_eq!(earlier.bases.len(), 1);
        let file = root.join("main/items/a.json");
        fs::write(&file, r#"{"n":"text"}"#).unwrap();
        let behind = Arc::new(full_scan(root).unwrap());
        fs::remove_file(&file).unwrap();
        fs::write(
            root.join("main/items/_meta.json"),
            r#"{"format":"json","schema":{"properties":{"n":{"type":"integer"}}}}"#,
        )
        .unwrap();
        let current = Arc::new(full_scan(root).unwrap());
        assert_eq!(save(root, None, &current, &Scope::Whole).bases.len(), 1);
        save(root, Some(&earlier), &behind, &Scope::Whole);
        let cached = load_mark(root, &Scope::Whole);
        let items = &cached.snapshot().dbs["main"].collections["items"];
        assert!(items.files.is_empty());
    }

    proptest! {
        #[test]
        fn a_cut_changes_file_reads_back_as_the_records_before_the_cut(
            records in records(),
            cut in any::<prop::sample::Index>(),
        ) {
            let (dir, bytes, ends) = written(&records);
            let at = cut.index(bytes.len() + 1);
            fs::write(dir.path().join(CHANGES), &bytes[..at]).unwrap();
            let (read, sound) = read_back(&dir);
            let whole = ends.iter().filter(|end| **end <= at).count();
            prop_assert_eq!(&read[..], &records[..whole]);
            prop_assert_eq!(sound, at == 0 || ends.contains(&at));
        }

        #[test]
        fn a_damaged_byte_in_the_changes_file_drops_its_record_and_the_rest(
            records in records(),
            spot in any::<prop::sample::Index>(),
            flip in 1..=255_u8,
        ) {
            let (dir, mut bytes, ends) = written(&records);
            let at = spot.index(bytes.len());
            bytes[at] ^= flip;
            fs::write(dir.path().join(CHANGES), &bytes).unwrap();
            let (read, sound) = read_back(&dir);
            let before = ends.iter().filter(|end| **end <= at).count();
            prop_assert_eq!(&read[..], &records[..before]);
            prop_assert!(!sound);
        }
    }
}
