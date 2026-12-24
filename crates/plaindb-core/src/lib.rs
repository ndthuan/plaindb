mod admin;
mod atomic;
mod attachments;
mod boot;
mod codec;
mod config;
mod doctor;
mod error;
mod git;
mod hooks;
mod journal;
mod jsontext;
mod lock;
mod names;
mod ops;
mod parallel;
mod query;
mod store;
mod transfer;
mod txlog;
mod version;
mod write;

#[cfg(feature = "test-hooks")]
pub mod cache;
#[cfg(not(feature = "test-hooks"))]
mod cache;
#[cfg(feature = "test-hooks")]
pub mod index;
#[cfg(not(feature = "test-hooks"))]
mod index;
#[cfg(feature = "test-hooks")]
pub mod scan;
#[cfg(not(feature = "test-hooks"))]
mod scan;
#[cfg(feature = "test-hooks")]
pub mod snapshot;
#[cfg(not(feature = "test-hooks"))]
mod snapshot;
#[cfg(feature = "testgen")]
pub mod testgen;
#[cfg(feature = "test-hooks")]
pub mod text;
#[cfg(not(feature = "test-hooks"))]
mod text;

pub use atomic::{remove_durable, write_atomic};
pub use attachments::FileMeta;
pub use cache::discard as discard_index_cache;
pub use codec::{Codec, Doc, codec_for};
pub use config::{
    CollectionMeta, CommitMode, DEFAULT_CHECKPOINT_INTERVAL, DEFAULT_GC_EVERY,
    DEFAULT_LOCK_TIMEOUT_MS, DEFAULT_MAX_FILE_BYTES, Durability, Format, IndexSpec, Limits,
    PushMode, SETTING_KEYS, STORE_FORMAT, StoreConfig,
};
pub use doctor::{Check, CheckStatus, DoctorOptions, Group, Report, inspect};
pub use error::{AtPath, Error, ErrorCode, Result};
#[cfg(feature = "test-hooks")]
pub use git::PushLimits;
pub use git::{
    AFTER_WRITE_FLAG, At, CommitId, DEFAULT_HISTORY_LIMIT, GIT_BINARY_ENV, GcOutcome, GcReport,
    GitStatus, HistoryEntry, PushOutcome, push_in_background, set_push_program,
};
#[cfg(feature = "test-hooks")]
pub use hooks::{
    dir_fsync_count, examined_entry_count, full_flush_count, parallel_item_count, set_git_program,
    set_push_limits,
};
pub use jiff::Timestamp;
pub use jsontext::parse_unique;
pub use lock::{ReadLock, WriteLock};
pub use names::{
    new_id, validate_collection_name, validate_db_name, validate_file_name, validate_id,
};
pub use ops::OPERATIONS;
pub use query::{Cond, Dir, Filter, FindResult, Query};
#[cfg(feature = "test-hooks")]
pub use snapshot::Snapshot;
pub use snapshot::{InvalidFile, Status, Warning};
pub use store::{Store, Version};
pub use transfer::{ImportOptions, ImportReport, Origin, decode_file_bytes};
pub use version::version_of;
pub use write::{Deferred, Op, OpResult, Tx, TxResult};
