use std::{
    fs::{File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Mutex, RwLock},
};

use crate::storage::{StorageError, transaction::transaction::NO_TXN_ID};

/// Two-bit commit status stored per transaction in [`TransactionStatusStore`].
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionCommitStatus {
    /// Transaction is currently active or its final outcome is unknown.
    InProgress = 0b00,
    /// Transaction has durably committed.
    Committed = 0b01,
    /// Transaction was aborted or rolled back during recovery.
    Aborted = 0b10,
}

impl From<u8> for TransactionCommitStatus {
    fn from(val: u8) -> Self {
        match val & 0b11 {
            0b01 => TransactionCommitStatus::Committed,
            0b10 => TransactionCommitStatus::Aborted,
            _ => TransactionCommitStatus::InProgress,
        }
    }
}

/// Commit log (CLOG) mapping `txn_id` to its 2-bit [`TransactionCommitStatus`].
///
/// Packs 4 transaction statuses per byte in an in-memory buffer and, when
/// opened via [`Self::open_or_create`], persists updates directly to disk.
pub struct TransactionStatusStore {
    /// In-memory byte array packing 4 transaction statuses per byte.
    status_bytes: RwLock<Vec<u8>>,

    /// Backing `.clog` file path, or `None` for ephemeral in-memory stores.
    file_path: Option<PathBuf>,

    /// Cached writable handle to `file_path` so `set_status` avoids re-opening the file on every call.
    file: Mutex<Option<File>>,
}

impl TransactionStatusStore {
    /// Creates an ephemeral, in-memory-only [`TransactionStatusStore`] (used in unit tests).
    pub fn new() -> Self {
        Self {
            status_bytes: RwLock::new(Vec::new()),
            file_path: None,
            file: Mutex::new(None),
        }
    }

    /// Sets the status of transaction `txn_id` and persists the updated byte if file-backed.
    ///
    /// Calls with `txn_id == NO_TXN_ID` (`0`) are ignored. Syncs the `.clog` file
    /// on `Committed` and `Aborted` transitions.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if seeking, writing, or syncing the `.clog` file fails.
    pub fn set_status(
        &self,
        txn_id: u64,
        status: TransactionCommitStatus,
    ) -> Result<(), StorageError> {
        if txn_id == NO_TXN_ID {
            return Ok(());
        }

        let byte_idx = (txn_id / 4) as usize;
        let bit_offset = ((txn_id % 4) * 2) as u8;

        let mut lock = self.status_bytes.write().unwrap();
        if byte_idx >= lock.len() {
            lock.resize(byte_idx + 1024, 0); // grow with headroom
        }

        // Clear 2 bits and set new status
        lock[byte_idx] &= !(0b11 << bit_offset);
        lock[byte_idx] |= (status as u8) << bit_offset;

        let mut file_guard = self.file.lock().unwrap();
        if let Some(ref mut file) = *file_guard {
            let path = self.file_path.as_deref().unwrap_or_else(|| Path::new(""));
            file.seek(SeekFrom::Start(byte_idx as u64))
                .map_err(|e| StorageError::io(path, e))?;

            file.write_all(&[lock[byte_idx]])
                .map_err(|e| StorageError::io(path, e))?;

            if matches!(
                status,
                TransactionCommitStatus::Committed | TransactionCommitStatus::Aborted
            ) {
                file.sync_data().map_err(|e| StorageError::io(path, e))?;
            }
        }
        Ok(())
    }

    /// Reads the commit status of transaction `txn_id`.
    ///
    /// Returns [`TransactionCommitStatus::Committed`] for [`NO_TXN_ID`] (`0`, bootstrap/frozen)
    /// and [`TransactionCommitStatus::InProgress`] for any `txn_id` beyond the current buffer.
    pub fn get_status(&self, txn_id: u64) -> TransactionCommitStatus {
        if txn_id == NO_TXN_ID {
            return TransactionCommitStatus::Committed; // txn 0 = bootstrap/frozen
        }

        let byte_idx = (txn_id / 4) as usize;
        let bit_offset = ((txn_id % 4) * 2) as u8;

        let lock = self.status_bytes.read().unwrap();
        if byte_idx >= lock.len() {
            return TransactionCommitStatus::InProgress;
        }

        let raw = (lock[byte_idx] >> bit_offset) & 0b11;
        TransactionCommitStatus::from(raw)
    }

    /// Opens an existing `.clog` file at `path` or creates a new one, loading
    /// all persisted transaction statuses into memory.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if reading or opening `path` fails.
    pub fn open_or_create(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let path = path.as_ref();
        let status_bytes = if path.exists() {
            std::fs::read(path).map_err(|e| StorageError::io(path, e))?
        } else {
            Vec::new()
        };
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .open(path)
            .map_err(|e| StorageError::io(path, e))?;
        Ok(Self {
            status_bytes: RwLock::new(status_bytes),
            file_path: Some(path.to_path_buf()),
            file: Mutex::new(Some(file)),
        })
    }

    /// Returns the highest `txn_id` with a non-zero (`Committed` or `Aborted`)
    /// status recorded in the CLOG, or `0` if none exist.
    pub fn max_txn_id(&self) -> u64 {
        let status_bytes = self.status_bytes.read().unwrap();

        let Some(byte_idx) = status_bytes.iter().rposition(|&byte| byte != 0) else {
            return 0;
        };

        let byte = status_bytes[byte_idx];

        for slot in (0..4).rev() {
            let status = (byte >> (slot * 2)) & 0b11;

            if status != 0 {
                return (byte_idx as u64) * 4 + slot as u64;
            }
        }

        0
    }
}
