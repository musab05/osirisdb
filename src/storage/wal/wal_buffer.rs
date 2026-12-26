//! Internal shared state for [`WalManager`].
//!
//! Houses all synchronization primitives (`Mutex`, `Condvar`, `Atomic*`)
//! shared between concurrent foreground database worker threads and the
//! background WAL flusher thread.

use std::{
    fs::File,
    path::PathBuf,
    sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64},
    },
};

use crate::storage::StorageError;

/// Ping-pong double buffer for non-blocking concurrent WAL appending.
pub struct WalDoubleBuffer {
    /// Active buffer that worker threads append into.
    pub active: Vec<u8>,
    /// Flush buffer currently being drained to disk by the flusher thread.
    pub flush: Vec<u8>,
    /// Highest LSN currently present in `active` (`0` when empty).
    pub active_max_lsn: u64,
    /// Highest LSN currently present in `flush` (`0` when empty).
    pub flushed_max_lsn: u64,
}

/// Internal state shared between [`WalManager`] and the background flusher thread.
///
/// Wrapped in an [`std::sync::Arc`] to permit concurrent lock-free LSN generation,
/// buffered log appending, and background group-commit flushing.
pub struct WalManagerInner {
    /// The physical log file handle where WAL records are persisted.
    pub file: Mutex<File>,

    /// In-memory ping-pong double buffers.
    pub buffers: Mutex<WalDoubleBuffer>,

    /// Maximum capacity of `log_buffer` in bytes before forcing a flush.
    pub buffer_capacity: usize,

    /// Atomic Log Sequence Number generator for strictly monotonic, lock-free LSN allocation.
    pub next_lsn: AtomicU64,

    /// The highest LSN safely persisted to disk, paired with a [`Condvar`]
    /// to notify committing transactions during group commit.
    pub flushed_state: (Mutex<u64>, Condvar),

    /// Atomic flag indicating whether the background flusher thread should continue running.
    pub is_running: AtomicBool,

    /// Path for wal file
    pub log_path: PathBuf,

    /// Last error encountered by `flush_internal`, if any.
    pub last_flush_error: Mutex<Option<StorageError>>,
}

impl WalDoubleBuffer {
    /// Swaps the `active` and `flush` buffers along with their tracked max LSNs.
    pub fn swap(&mut self) {
        std::mem::swap(&mut self.active, &mut self.flush);
        std::mem::swap(&mut self.active_max_lsn, &mut self.flushed_max_lsn);
    }
}
