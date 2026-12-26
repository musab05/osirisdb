//! Write-Ahead Log (WAL) Manager with Group Commit support.
//!
//! The [`WalManager`] coordinates all WAL record appending, atomic LSN allocation,
//! asynchronous group commits, and disk synchronization for the OsirisDB storage engine.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time,
};

use crate::storage::{
    StorageError,
    wal::{
        wal_buffer::{WalDoubleBuffer, WalManagerInner},
        wal_record::WalRecord,
    },
};

/// Strongly typed wrapper around a 64-bit Log Sequence Number (LSN).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Lsn(pub u64);

/// Coordinates the Write-Ahead Log (WAL) for transactions and buffer pool synchronization.
///
/// `WalManager` is thread-safe and supports high-throughput concurrent logging via:
/// 1. **Lock-free LSN generation:** Atomic CPU instructions allocate unique monotonic LSNs.
/// 2. **Group Commit:** Committing transactions sleep on a condition variable until a background
///    thread batches pending writes into a single `fsync`.
pub struct WalManager {
    /// Shared state across caller threads and background flusher thread.
    inner: Arc<WalManagerInner>,

    /// Handle to the background flusher thread (joined cleanly on drop).
    flusher_handle: Option<JoinHandle<()>>,
}

impl WalManager {
    /// Opens or creates a WAL file at `log_path` and spawns the background flusher thread.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] if the log file cannot be opened or created.
    pub fn new(log_path: impl AsRef<Path>) -> Result<Self, StorageError> {
        Self::with_capacity(log_path, 4096)
    }

    /// Opens or creates a WAL file at `log_path` with a custom buffer capacity (wal_buffers)
    /// and spawns the background flusher thread.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] if the log file cannot be opened or created.
    pub fn with_capacity(
        log_path: impl AsRef<Path>,
        wal_buffers: usize,
    ) -> Result<Self, StorageError> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path.as_ref())
            .map_err(|e| StorageError::io(log_path.as_ref(), e))?;

        let capacity = wal_buffers.max(1024);

        let existing_bytes =
            fs::read(log_path.as_ref()).map_err(|e| StorageError::io(log_path.as_ref(), e))?;

        let max_lsn = if existing_bytes.is_empty() {
            0
        } else {
            WalRecord::scan_records(&existing_bytes, true)?
                .into_iter()
                .map(|r| r.lsn)
                .max()
                .unwrap_or(0)
        };

        let inner = Arc::new(WalManagerInner {
            file: Mutex::new(file),
            buffers: Mutex::new(WalDoubleBuffer {
                active: Vec::with_capacity(capacity),
                flush: Vec::with_capacity(capacity),
                active_max_lsn: 0,
                flushed_max_lsn: 0,
            }),
            buffer_capacity: capacity,
            next_lsn: AtomicU64::new(max_lsn + 1),
            flushed_state: (Mutex::new(max_lsn), Condvar::new()),
            is_running: AtomicBool::new(true),
            log_path: log_path.as_ref().to_path_buf(),
            last_flush_error: Mutex::new(None),
        });

        let inner_clone = Arc::clone(&inner);
        let flusher_handle = thread::spawn(move || {
            Self::flusher_loop(inner_clone);
        });

        Ok(WalManager {
            inner,
            flusher_handle: Some(flusher_handle),
        })
    }

    /// Appends a new log record to the in-memory log buffer and assigns it a unique LSN.
    ///
    /// This method is thread-safe. If appending causes the buffer to exceed its capacity,
    /// a synchronous flush is triggered to free space.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if an automatic buffer flush fails.
    pub fn append_record(&self, record: &mut WalRecord) -> Result<Lsn, StorageError> {
        let should_flush: bool;

        let assigned_lsn = {
            let mut bufs = self.inner.buffers.lock().unwrap();
            let lsn = self.inner.next_lsn.fetch_add(1, Ordering::SeqCst);
            record.lsn = lsn;
            let bytes = record.serialize()?;
            bufs.active.extend_from_slice(&bytes);
            bufs.active_max_lsn = bufs.active_max_lsn.max(lsn);
            should_flush = bufs.active.len() >= self.inner.buffer_capacity;
            lsn
        };

        // If active buffer capacity is exceeded, trigger flush
        if should_flush {
            self.flush()?
        }

        Ok(Lsn(assigned_lsn))
    }

    /// Flushes all pending log records in the memory buffer to the physical disk file.
    ///
    /// Blocks until the operating system confirms data is written and synced via `fsync`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] if disk write or `fsync` fails.
    pub fn flush(&self) -> Result<(), StorageError> {
        Self::flush_internal(&self.inner)
    }

    /// Internal helper that drains the in-memory buffer, syncs to disk, and notifies waiting threads.
    fn flush_internal(inner: &WalManagerInner) -> Result<(), StorageError> {
        // 1. Swap active <-> flush under lock
        let batch_max_lsn = {
            let mut bufs = inner.buffers.lock().unwrap();
            if bufs.active.is_empty() && bufs.flush.is_empty() {
                return Ok(());
            }
            if bufs.flush.is_empty() {
                bufs.swap();
            }
            bufs.flushed_max_lsn
        };

        // Buffer lock is RELEASED here — writers can append to `active` immediately!
        // 2. Write `flush` buffer to disk and fsync
        let write_and_sync = || -> Result<(), StorageError> {
            let mut file_gaurd = inner.file.lock().unwrap();
            {
                let mut bufs = inner.buffers.lock().unwrap();
                if !bufs.flush.is_empty() {
                    file_gaurd
                        .write_all(&bufs.flush)
                        .map_err(|e| StorageError::io("log_file", e))?;
                    bufs.flush.clear();
                    bufs.flushed_max_lsn = 0;
                }
            }
            file_gaurd
                .sync_data()
                .map_err(|e| StorageError::io("log_file", e))?;
            Ok(())
        };

        if let Err(e) = write_and_sync() {
            *inner.last_flush_error.lock().unwrap() = Some(e.clone());
            // Acquire flushed_state briefly before notify_all() to avoid missed wakeups.
            let (lock, cvar) = &inner.flushed_state;
            let _gaurd = lock.lock().unwrap();
            cvar.notify_all();
            return Err(e);
        }

        // Clear any previous transient error on a successful flush (optional).
        *inner.last_flush_error.lock().unwrap() = None;
        let (lock, cvar) = &inner.flushed_state;
        let mut flushed_lsn = lock.lock().unwrap();
        *flushed_lsn = (*flushed_lsn).max(batch_max_lsn);
        cvar.notify_all();

        // drop(file_gaurd);

        // // 4. Update flushed_lsn and wake up all waiting transactions (Group Commit)
        // let (lock, cvar) = &inner.flushed_state;
        // let mut flushed_lsn = lock.lock().unwrap();
        // *flushed_lsn = (*flushed_lsn).max(batch_max_lsn);
        // cvar.notify_all();

        Ok(())
    }

    /// Returns the highest Log Sequence Number (LSN) that is safely written and synced to disk.
    ///
    /// The Buffer Pool Manager uses this to enforce the Write-Ahead Logging (WAL) rule
    /// ensuring a dirty page's `page_lsn <= flushed_lsn` before evicting the page.
    pub fn get_flushed_lsn(&self) -> u64 {
        let (lock, _) = &self.inner.flushed_state;
        *lock.lock().unwrap()
    }

    /// Blocks the calling thread until the given `target_lsn` has been fsynced to disk.
    ///
    /// Used by committing transactions to participate in Group Commit without performing
    /// redundant `fsync` calls.
    pub fn wait_for_flush(&self, target_lsn: u64) -> Result<(), StorageError> {
        let (lock, cvar) = &self.inner.flushed_state;
        let mut flushed_lsn = lock.lock().unwrap();

        // Loop until the background flusher advances flushed_lsn >= target_lsn
        while *flushed_lsn < target_lsn {
            if let Some(err) = self.inner.last_flush_error.lock().unwrap().clone() {
                return Err(err);
            }
            flushed_lsn = cvar.wait(flushed_lsn).unwrap();
        }

        Ok(())
    }

    /// Continuous background loop that flushes pending records every 5 milliseconds.
    fn flusher_loop(inner: Arc<WalManagerInner>) {
        while inner.is_running.load(Ordering::Relaxed) {
            thread::sleep(time::Duration::from_millis(5)); // Batch flush interval
            let _ = Self::flush_internal(&inner);
        }
        // Final flush on database shutdown
        let _ = Self::flush_internal(&inner);
    }

    /// Reclaims WAL disk space by discarding all records with `lsn < min_lsn`.
    ///
    /// Flushes any pending buffered records first, then scans the on-disk WAL
    /// file, keeps only records with `lsn >= min_lsn`, rewrites and syncs the
    /// file under the file lock, and swaps in a fresh append-mode handle for
    /// subsequent writes.
    ///
    /// Typically called after a checkpoint once older records are no longer
    /// needed for crash recovery.
    ///
    /// # Errors
    ///
    /// - [`StorageError::Io`] if flushing, reading, rewriting, syncing, or
    ///   reopening the WAL file fails.
    /// - Propagates any [`WalRecord::deserialize`] or [`WalRecord::serialize`]
    ///   error (e.g., [`StorageError::ChecksumMismatch`],
    ///   [`StorageError::CorruptRecord`], or [`StorageError::WalFieldLengthExceeded`]).
    pub fn truncate_before(&self, min_lsn: u64) -> Result<(), StorageError> {
        self.flush()?;

        let wal_bytes = fs::read(&self.inner.log_path)
            .map_err(|e| StorageError::io(&self.inner.log_path, e))?;

        let kept: Vec<WalRecord> = WalRecord::scan_records(&wal_bytes, false)?
            .into_iter()
            .filter(|r| r.lsn >= min_lsn)
            .collect();

        let mut new_bytes = Vec::new();
        for record in &kept {
            new_bytes.extend_from_slice(&record.serialize()?);
        }

        {
            let mut file_gaurd = self.inner.file.lock().unwrap();

            // Truncate and write
            let mut trunc_file = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(&self.inner.log_path)
                .map_err(|e| StorageError::io(&self.inner.log_path, e))?;

            trunc_file
                .write_all(&new_bytes)
                .map_err(|e| StorageError::io(&self.inner.log_path, e))?;

            trunc_file
                .sync_data()
                .map_err(|e| StorageError::io(&self.inner.log_path, e))?;

            // Reopen in append mode for future writes
            let append_file = OpenOptions::new()
                .append(true)
                .open(&self.inner.log_path)
                .map_err(|e| StorageError::io(&self.inner.log_path, e))?;

            // Swap the file handle
            *file_gaurd = append_file;
        }

        Ok(())
    }

    /// Returns the path to the backing WAL file.
    pub fn log_path(&self) -> &Path {
        &self.inner.log_path
    }

    /// Gracefully stops the background flusher thread and flushes any remaining
    /// buffered WAL records to disk.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::WalError`] if the flusher thread panicked, or
    /// propagates any I/O error from the final flush.
    pub fn shutdown(&mut self) -> Result<(), StorageError> {
        self.inner.is_running.store(false, Ordering::Release);
        if let Some(handle) = self.flusher_handle.take() {
            handle.join().map_err(|_| {
                StorageError::WalError("WAL flusher thread panicked during shutdown".to_string())
            })?;
        }
        Self::flush_internal(&self.inner)?;
        if let Some(err) = self.inner.last_flush_error.lock().unwrap().clone() {
            return Err(err);
        }
        Ok(())
    }
}

impl Drop for WalManager {
    /// Signals the background flusher thread to exit and joins it before destruction.
    fn drop(&mut self) {
        self.inner.is_running.store(false, Ordering::Relaxed);
        if let Some(handle) = self.flusher_handle.take() {
            let _ = handle.join();
        }
    }
}
