use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rpds::RedBlackTreeMapSync;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};

use crate::atomic::replace_unsynced_by;
use crate::codec::Doc;
use crate::config::{CollectionMeta, from_file_bytes};
use crate::error::AtPath;
use crate::error::{Error, ErrorCode, Result};
use crate::index::{IndexDump, Indexes};
use crate::names::{validate_collection_name, validate_db_name};
use crate::snapshot::{
    CaseFolding, CollectionSnapshot, DbSnapshot, DocEntry, FileEntry, Invalid, Outcome, Snapshot,
};
use crate::store::{DB_FILE, META_FILE, STATE_DIR, child_directories};

pub const CACHE_FILE: &str = "index-cache.bin";
pub const CHANGES_FILE: &str = "index-cache.changes";
const MIN_CHANGES_ROOM: u64 = 256 * 1024;
const CHANGES_SHARE: usize = 8;
const MIN_CHANGED_FILES: usize = 4096;
const FRAME_HEAD: usize = 24;
const CACHE_FORMAT: u32 = 2;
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
    collections: Vec<CollectionRef<'a>>,
}

#[derive(Serialize)]
struct CollectionRef<'a> {
    db: &'a str,
    collection: &'a str,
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
    collections: Vec<CollectionOwned>,
}

#[derive(Deserialize)]
struct CollectionOwned {
    db: String,
    collection: String,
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
    db: &'a str,
    collection: &'a str,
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
    db: String,
    collection: String,
    name: String,
    file: Option<FileOwned>,
}

#[derive(Debug)]
pub(crate) struct Mark {
    base: String,
    snapshot: Arc<Snapshot>,
}

struct DiskMeta {
    db: String,
    collection: String,
    meta: CollectionMeta,
}

fn read_metas(root: &Path) -> Result<(String, Vec<DiskMeta>)> {
    let mut hasher = Sha1::new();
    let mut metas = Vec::new();
    for db in child_directories(root, DB_FILE, validate_db_name)? {
        for collection in child_directories(&root.join(&db), META_FILE, validate_collection_name)? {
            let path = root.join(&db).join(&collection).join(META_FILE);
            let bytes = fs::read(&path).at(&path)?;
            hasher.update(format!("{db}/{collection}\0{}\0", bytes.len()).as_bytes());
            hasher.update(&bytes);
            if let Ok(meta) = from_file_bytes(&bytes) {
                metas.push(DiskMeta {
                    db: db.clone(),
                    collection,
                    meta,
                });
            }
        }
    }
    Ok((hex(hasher), metas))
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
    fn new(inner: T) -> Self {
        Self {
            inner,
            hasher: Sha1::new(),
        }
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

fn cache_path(root: &Path) -> PathBuf {
    root.join(STATE_DIR).join(CACHE_FILE)
}

fn open_cache(root: &Path) -> Option<BufReader<File>> {
    File::open(cache_path(root)).ok().map(BufReader::new)
}

fn changes_path(root: &Path) -> PathBuf {
    root.join(STATE_DIR).join(CHANGES_FILE)
}

fn current_header(root: &Path) -> Option<Header> {
    let header: Header = rmp_serde::decode::from_read(open_cache(root)?).ok()?;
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

fn read_appended(root: &Path) -> Appended {
    let mut appended = Appended {
        records: Vec::new(),
        sound: true,
    };
    let Ok(bytes) = fs::read(changes_path(root)) else {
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

fn read_changes(root: &Path, base: &str) -> Vec<ChangesOwned> {
    let mut records = read_appended(root).records;
    records.retain(|record| record.base == base);
    records
}

pub fn stored_generation(root: &Path) -> Option<u64> {
    let header = current_header(root)?;
    let appended = read_changes(root, &header.body_hash)
        .iter()
        .map(|record| record.generation)
        .max();
    Some(appended.map_or(header.generation, |last| last.max(header.generation)))
}

pub fn discard(root: &Path) {
    let _ = fs::remove_file(cache_path(root));
    let _ = fs::remove_file(changes_path(root));
}

pub(crate) enum CacheRead {
    Missing,
    Unusable,
    Usable(Snapshot),
}

enum MarkedRead {
    Missing,
    Unusable { discard: bool },
    Usable(Snapshot, String),
}

pub(crate) fn read(root: &Path) -> CacheRead {
    match read_at(root, DECODER_REVISION) {
        MarkedRead::Missing => CacheRead::Missing,
        MarkedRead::Unusable { .. } => CacheRead::Unusable,
        MarkedRead::Usable(snapshot, _) => CacheRead::Usable(snapshot),
    }
}

#[doc(hidden)]
#[cfg(feature = "test-hooks")]
pub fn usable_at_revision(root: &Path, revision: u32) -> bool {
    matches!(read_at(root, revision), MarkedRead::Usable(..))
}

fn read_at(root: &Path, revision: u32) -> MarkedRead {
    let Some(mut reader) = open_cache(root) else {
        return MarkedRead::Missing;
    };
    let Ok(header) = rmp_serde::decode::from_read::<_, Header>(&mut reader) else {
        return MarkedRead::Unusable { discard: true };
    };
    if !header.current_at(revision) {
        return MarkedRead::Unusable { discard: true };
    }
    let Ok((hash, metas)) = read_metas(root) else {
        return MarkedRead::Unusable { discard: false };
    };
    if hash != header.meta_hash {
        return MarkedRead::Unusable { discard: false };
    }
    let mut hashing = Hashing::new(reader);
    let Ok(body) = rmp_serde::decode::from_read::<_, Body>(&mut hashing) else {
        return MarkedRead::Unusable { discard: true };
    };
    if !hashing.read(&mut [0]).is_ok_and(|count| count == 0)
        || hex(hashing.hasher) != header.body_hash
    {
        return MarkedRead::Unusable { discard: true };
    }
    let Some(mut snapshot) = assemble(root, header.generation, body, metas) else {
        return MarkedRead::Unusable { discard: true };
    };
    for record in read_changes(root, &header.body_hash) {
        if !apply_changes(root, &mut snapshot, record) {
            return MarkedRead::Unusable { discard: true };
        }
    }
    MarkedRead::Usable(snapshot, header.body_hash)
}

fn apply_changes(root: &Path, snapshot: &mut Snapshot, record: ChangesOwned) -> bool {
    for change in record.changes {
        let dir = root.join(&change.db).join(&change.collection);
        let entry = change.file.map(|file| file_entry(file, &dir));
        let applied = snapshot.update_collection(&change.db, &change.collection, |collection| {
            collection.put_file(&change.name, entry);
        });
        if applied.is_none() {
            return false;
        }
    }
    snapshot.generation = snapshot.generation.max(record.generation);
    true
}

fn load_marked(root: &Path) -> Option<(Snapshot, String)> {
    match read_at(root, DECODER_REVISION) {
        MarkedRead::Usable(snapshot, base) => Some((snapshot, base)),
        MarkedRead::Unusable { discard: true } => {
            reject(root);
            None
        }
        MarkedRead::Unusable { discard: false } | MarkedRead::Missing => None,
    }
}

#[cfg(feature = "test-hooks")]
pub fn load(root: &Path) -> Option<Snapshot> {
    load_marked(root).map(|(snapshot, _)| snapshot)
}

pub(crate) fn load_mark(root: &Path) -> Option<Mark> {
    load_marked(root).map(|(snapshot, base)| Mark {
        base,
        snapshot: Arc::new(snapshot),
    })
}

impl Mark {
    pub(crate) fn snapshot(&self) -> &Arc<Snapshot> {
        &self.snapshot
    }
}

fn reject(root: &Path) {
    tracing::warn!("the index cache is unreadable and was discarded");
    discard(root);
}

fn assemble(root: &Path, generation: u64, body: Body, metas: Vec<DiskMeta>) -> Option<Snapshot> {
    let mut cached: HashMap<(String, String), CollectionOwned> = body
        .collections
        .into_iter()
        .map(|entry| ((entry.db.clone(), entry.collection.clone()), entry))
        .collect();
    let mut dbs: RedBlackTreeMapSync<String, DbSnapshot> = RedBlackTreeMapSync::new_sync();
    for disk in metas {
        let dir = root.join(&disk.db).join(&disk.collection);
        let mut files = RedBlackTreeMapSync::new_sync();
        let key = (disk.db.clone(), disk.collection.clone());
        let mut ids = Vec::new();
        let mut dump = None;
        let mut skipped = Vec::new();
        let mut skipped_count = 0;
        if let Some(entry) = cached.remove(&key) {
            ids = entry.files.iter().map(|file| file.id.clone()).collect();
            for file in entry.files {
                files.insert_mut(file.name.clone(), file_entry(file, &dir));
            }
            dump = Some(entry.indexes);
            skipped = entry.skipped;
            skipped_count = entry.skipped_count;
        }
        let id_refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let indexes = match dump {
            Some(dump) => Indexes::restore(&disk.meta, dump, &id_refs)?,
            None => Indexes::build(&disk.meta, files.values()).ok()?,
        };
        let CaseFolding {
            folded_names,
            case_duplicates,
        } = CaseFolding::of(&files);
        let mut db_snapshot = dbs.get(&disk.db).cloned().unwrap_or_default();
        db_snapshot.collections.insert_mut(
            disk.collection,
            CollectionSnapshot {
                meta: disk.meta,
                files,
                case_duplicates,
                folded_names,
                indexes,
                skipped,
                skipped_count,
            },
        );
        dbs.insert_mut(disk.db, db_snapshot);
    }
    Some(Snapshot {
        generation,
        dbs,
        unreadable: Vec::new(),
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

fn write_whole(root: &Path, snapshot: &Snapshot) -> Result<Option<String>> {
    let (meta_hash, metas) = read_metas(root)?;
    let mut collections = Vec::new();
    for disk in &metas {
        let Some(collection) = snapshot
            .dbs
            .get(&disk.db)
            .and_then(|db| db.collections.get(&disk.collection))
        else {
            return Ok(None);
        };
        if collection.meta != disk.meta {
            return Ok(None);
        }
        let lookup: HashMap<&str, u32> = collection
            .files
            .values()
            .zip(0..)
            .map(|(entry, ordinal)| (entry.id.as_str(), ordinal))
            .collect();
        collections.push(CollectionRef {
            db: &disk.db,
            collection: &disk.collection,
            files: collection
                .files
                .iter()
                .map(|(name, entry)| file_ref(name, entry))
                .collect(),
            indexes: collection.indexes.dump(&lookup),
            skipped: &collection.skipped,
            skipped_count: collection.skipped_count,
        });
    }
    let body = BodyRef { collections };
    let mut sink = Hashing::new(io::sink());
    encode(&mut sink, &body)?;
    let header = Header {
        format: CACHE_FORMAT,
        generation: snapshot.generation,
        meta_hash,
        decoder_revision: DECODER_REVISION,
        body_hash: hex(sink.hasher),
    };
    replace_unsynced_by(&cache_path(root), |file| {
        let mut out = BufWriter::new(file);
        encode(&mut out, &header)?;
        encode(&mut out, &body)?;
        Ok(out.flush()?)
    })?;
    let _ = fs::remove_file(changes_path(root));
    Ok(Some(header.body_hash))
}

#[cfg(feature = "test-hooks")]
pub fn write(root: &Path, snapshot: &Snapshot) -> Result<()> {
    write_whole(root, snapshot).map(|_| ())
}

fn changed_files<'a>(
    db: &'a str,
    name: &'a str,
    old: &'a CollectionSnapshot,
    new: &'a CollectionSnapshot,
    changes: &mut Vec<ChangeRef<'a>>,
) {
    let mut before = old.files.iter().peekable();
    let mut after = new.files.iter().peekable();
    loop {
        let order = match (before.peek(), after.peek()) {
            (None, None) => return,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some((left, _)), Some((right, _))) => left.cmp(right),
        };
        let gone = if order.is_le() { before.next() } else { None };
        let here = if order.is_ge() { after.next() } else { None };
        let file = match (gone, here) {
            (Some((_, left)), Some((_, right))) if same_entry(left, right) => continue,
            (_, Some((file, entry))) => (file, Some(file_ref(file, entry))),
            (Some((file, _)), None) => (file, None),
            (None, None) => return,
        };
        changes.push(ChangeRef {
            db,
            collection: name,
            name: file.0,
            file: file.1,
        });
    }
}

fn changes_between<'a>(old: &'a Snapshot, new: &'a Snapshot) -> Option<Vec<ChangeRef<'a>>> {
    if old.dbs.size() != new.dbs.size() {
        return None;
    }
    let mut changes = Vec::new();
    for (db, new_db) in new.dbs.iter() {
        let old_db = old.dbs.get(db)?;
        if old_db.collections.size() != new_db.collections.size() {
            return None;
        }
        for (name, new_collection) in new_db.collections.iter() {
            let old_collection = old_db.collections.get(name)?;
            if old_collection.meta != new_collection.meta
                || old_collection.skipped != new_collection.skipped
                || old_collection.skipped_count != new_collection.skipped_count
            {
                return None;
            }
            changed_files(db, name, old_collection, new_collection, &mut changes);
        }
    }
    Some(changes)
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

fn append_changes(root: &Path, mark: &Mark, snapshot: &Snapshot) -> Result<bool> {
    let Some(changes) = changes_between(&mark.snapshot, snapshot) else {
        return Ok(false);
    };
    if changes.is_empty() && snapshot.generation == mark.snapshot.generation {
        return Ok(true);
    }
    if current_header(root).is_none_or(|header| header.body_hash != mark.base) {
        return Ok(false);
    }
    let files: usize = snapshot
        .dbs
        .values()
        .flat_map(|db| db.collections.values())
        .map(|collection| collection.files.size())
        .sum();
    if changes.len().saturating_mul(CHANGES_SHARE) > files.max(MIN_CHANGED_FILES) {
        return Ok(false);
    }
    if !read_appended(root).sound {
        return Ok(false);
    }
    let Some(frame) = framed(&ChangesRef {
        base: &mark.base,
        generation: snapshot.generation,
        changes,
    })?
    else {
        return Ok(false);
    };
    let length = (frame.len() - FRAME_HEAD) as u64;
    let whole = fs::metadata(cache_path(root))?.len();
    let room = (whole / CHANGES_SHARE as u64).max(MIN_CHANGES_ROOM);
    let path = changes_path(root);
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

pub(crate) fn save(
    root: &Path,
    mark: Option<&Mark>,
    snapshot: &Arc<Snapshot>,
) -> Result<Option<Mark>> {
    if let Some(mark) = mark
        && append_changes(root, mark, snapshot)?
    {
        return Ok(Some(Mark {
            base: mark.base.clone(),
            snapshot: Arc::clone(snapshot),
        }));
    }
    Ok(write_whole(root, snapshot)?.map(|base| Mark {
        base,
        snapshot: Arc::clone(snapshot),
    }))
}

pub fn same_files(left: &Snapshot, right: &Snapshot) -> bool {
    left.dbs.size() == right.dbs.size()
        && left.dbs.iter().all(|(db, left_db)| {
            right.dbs.get(db).is_some_and(|right_db| {
                left_db.collections.size() == right_db.collections.size()
                    && left_db.collections.iter().all(|(name, left_collection)| {
                        right_db
                            .collections
                            .get(name)
                            .is_some_and(|right_collection| {
                                same_collection(left_collection, right_collection)
                            })
                    })
            })
        })
}

fn same_collection(left: &CollectionSnapshot, right: &CollectionSnapshot) -> bool {
    left.meta == right.meta
        && left.skipped == right.skipped
        && left.skipped_count == right.skipped_count
        && left.files.size() == right.files.size()
        && left.files.iter().all(|(name, left_entry)| {
            right
                .files
                .get(name)
                .is_some_and(|right_entry| same_entry(left_entry, right_entry))
        })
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

    use proptest::prelude::*;

    use super::{ChangesRef, changes_path, framed, read_appended};
    use crate::store::STATE_DIR;

    fn written(records: &[(String, u64)]) -> (tempfile::TempDir, Vec<u8>, Vec<usize>) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(STATE_DIR)).unwrap();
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
        let appended = read_appended(dir.path());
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

    proptest! {
        #[test]
        fn a_cut_changes_file_reads_back_as_the_records_before_the_cut(
            records in records(),
            cut in any::<prop::sample::Index>(),
        ) {
            let (dir, bytes, ends) = written(&records);
            let at = cut.index(bytes.len() + 1);
            fs::write(changes_path(dir.path()), &bytes[..at]).unwrap();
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
            fs::write(changes_path(dir.path()), &bytes).unwrap();
            let (read, sound) = read_back(&dir);
            let before = ends.iter().filter(|end| **end <= at).count();
            prop_assert_eq!(&read[..], &records[..before]);
            prop_assert!(!sound);
        }
    }
}
