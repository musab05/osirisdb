use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    vec,
};

use crate::storage::{
    BufferPool, StorageError, TransactionManager, WalManager,
    recovery::checkpoint_data::CheckpointData,
    transaction::transaction::NO_TXN_ID,
    wal::wal_record::{WalRecord, WalRecordType},
};

/// Coordinates fuzzy checkpoints and WAL space reclamation.
///
/// A checkpoint records a `CheckpointBegin` / `CheckpointEnd` pair in the WAL
/// containing a snapshot of active transactions and dirty pages, flushes the
/// WAL to disk, updates the master checkpoint metadata file, and truncates
/// WAL records prior to the checkpoint.
pub struct CheckpointManager {
    /// Shared write-ahead log manager used to append, flush, and truncate records.
    log_manager: Arc<WalManager>,

    /// Transaction manager queried for the active transaction table snapshot.
    txn_manager: Arc<TransactionManager>,

    /// Path to the master checkpoint metadata file storing the latest `begin_lsn`.
    meta_path: PathBuf,

    /// Shared buffer pool queried for the dirty page table snapshot.
    buffer_pool: Arc<Mutex<BufferPool>>,
}

impl CheckpointManager {
    /// Creates a new [`CheckpointManager`] writing master checkpoint metadata to
    /// `meta_path`.
    pub fn new(
        log_manager: Arc<WalManager>,
        txn_manager: Arc<TransactionManager>,
        meta_path: impl AsRef<Path>,
        buffer_pool: Arc<Mutex<BufferPool>>,
    ) -> Self {
        Self {
            log_manager,
            txn_manager,
            meta_path: meta_path.as_ref().to_path_buf(),
            buffer_pool,
        }
    }

    /// Executes a fuzzy checkpoint and returns the `CheckpointBegin` LSN.
    ///
    /// Steps performed:
    /// 1. Appends a `CheckpointBegin` WAL record (`begin_lsn`).
    /// 2. Snapshots active transactions and dirty pages (assigning `begin_lsn`
    ///    as their conservative `rec_lsn`).
    /// 3. Appends a `CheckpointEnd` WAL record with the serialized [`CheckpointData`].
    /// 4. Flushes the WAL to stable storage.
    /// 5. Writes `begin_lsn` to `meta_path` as the master record.
    /// 6. Truncates WAL records older than `begin_lsn`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if WAL appending, flushing, truncation, or
    /// writing the metadata file fails.
    pub fn checkpoint(&self) -> Result<u64, StorageError> {
        // Write CheckpointBegin
        let mut begin_record = WalRecord {
            lsn: 0,
            prev_lsn: 0,
            txn_id: NO_TXN_ID,
            record_type: WalRecordType::CheckpointBegin,
            file_id: 0,
            page_id: 0,
            offset: 0,
            length: 0,
            before_image: vec![],
            after_image: vec![],
        };

        let begin_lsn = self.log_manager.append_record(&mut begin_record)?;

        // Snapshot active transactions from txn_manager
        let active_txns = self.txn_manager.get_active_transactions();

        // Snapshot dirt pages from the buffer pool
        let bp = self.buffer_pool.lock().unwrap();
        let dirty_page_keys = bp.get_dirty_pages();
        drop(bp); // release lock quickly

        let dirty_pages: Vec<((u32, u32), u64)> = dirty_page_keys
            .into_iter()
            .map(|(fid, pid)| ((fid, pid), begin_lsn.0))
            .collect();

        let data = CheckpointData {
            active_txns,
            dirty_pages,
        };

        // Write checkpoint with serialized data after_iamge
        let mut end_record = WalRecord {
            lsn: 0,
            prev_lsn: 0,
            txn_id: NO_TXN_ID,
            record_type: WalRecordType::CheckpointEnd,
            file_id: 0,
            page_id: 0,
            offset: 0,
            length: 0,
            before_image: vec![],
            after_image: data.serialize(),
        };
        self.log_manager.append_record(&mut end_record)?;

        // Flush wal to disk for durability
        self.log_manager.flush()?;

        // Write master record atomically (temp file + sync + rename)
        let tmp_path = self.meta_path.with_extension("meta.tmp");
        {
            let mut f = fs::File::create(&tmp_path).map_err(|e| StorageError::io(&tmp_path, e))?;
            use std::io::Write;
            f.write_all(&begin_lsn.0.to_le_bytes())
                .map_err(|e| StorageError::io(&tmp_path, e))?;
            f.sync_all().map_err(|e| StorageError::io(&tmp_path, e))?;
        }
        fs::rename(&tmp_path, &self.meta_path).map_err(|e| StorageError::io(&self.meta_path, e))?;

        // truncate WAL: discard records before this checkpoint
        self.log_manager.truncate_before(begin_lsn.0)?;

        Ok(begin_lsn.0)
    }
}
