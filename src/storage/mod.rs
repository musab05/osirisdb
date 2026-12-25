//! The storage engine — manages the on-disk layout for all database objects.
//!
//! Sits at the bottom of the pipeline:
//!
//! ```text
//! Executor → Storage → Disk
//! ```
//!
//! # On-disk layout
//!
//! ```text
//! data_dir/
//!   {database}/
//!     {schema}/
//!       {table}.dat     ← heap file (rows)
//!       {index}.idx     ← index file
//! ```
//!
//! # Structure
//!
//! - [`storage`] — the [`Storage`] struct and path helpers
//! - [`error`]   — [`StorageError`] variants
//! - [`ddl`]     — DDL storage operations, one file per object type

pub mod buffer;
pub mod config;
pub mod ddl;
pub mod disk;
pub mod engine;
pub mod error;
pub mod heap;
pub mod index;
pub mod integrity;
pub mod overflow;
pub mod page;
pub mod recovery;
pub mod transaction;
pub mod tuple;
pub mod util;
pub mod wal;

pub use buffer::BufferPool;
pub use config::{AutoVacuumConfig, BgWriterConfig, CheckpointConfig, StorageConfig};
pub use disk::{FileRegistry, RelationFile};
pub use error::StorageError;
pub use heap::TableHeap;
pub use index::BPlusTreeIndex;
pub use recovery::{
    checkpoint_data::CheckpointData, checkpoint_manager::CheckpointManager,
    recovery_manager::RecoveryManager,
};
pub use transaction::{
    mvcc::is_tuple_visible,
    snapshot::Snapshot,
    transaction::{Transaction, TransactionState},
    transaction_manager::TransactionManager,
    transaction_status_store::{TransactionCommitStatus, TransactionStatusStore},
};
pub use tuple::{RecordId, TUPLE_HEADER_SIZE, TupleHeader, TupleInfoMask};
pub use wal::wal_manager::WalManager;

pub use engine::StorageEngine;
