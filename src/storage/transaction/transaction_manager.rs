use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::storage::{
    BufferPool, FileRegistry, RecoveryManager, RelationFile, StorageError,
    transaction::{
        lock::lock_manager::LockManager,
        snapshot::Snapshot,
        transaction::{Transaction, TransactionState},
        transaction_status_store::{TransactionCommitStatus, TransactionStatusStore},
    },
    wal::{
        wal_manager::WalManager,
        wal_record::{WalRecord, WalRecordType},
    },
};

pub struct TransactionManager {
    /// Atomic generator for unique transaction IDs.
    next_txn_id: AtomicU64,

    /// Active transaction table (ATT) tracking in-flight transactions.
    active_txns: Mutex<HashMap<u64, Transaction>>,

    /// Shared global WAL log manager.
    log_manager: Arc<WalManager>,

    /// Commit log (CLOG) tracking the final committed/aborted status of every transaction.
    clog: Arc<TransactionStatusStore>,

    /// Registry mapping file_id → on-disk path, used during undo to re-open heap files.
    file_registry: Arc<FileRegistry>,

    /// Shared buffer pool, pinned during undo to apply before-images to dirty pages.
    buffer_pool: Arc<Mutex<BufferPool>>,

    /// 2PL lock manager; locks are held for the full lifetime of the transaction
    /// and released only at commit or abort.
    lock_manager: Arc<LockManager>,
}

impl TransactionManager {
    /// Opens or creates a durable [`TransactionManager`], recovering `next_txn_id`
    /// and catching up the CLOG from the WAL and on-disk `.clog` file.
    pub fn open_or_create(
        log_manager: Arc<WalManager>,
        file_registry: Arc<FileRegistry>,
        buffer_pool: Arc<Mutex<BufferPool>>,
    ) -> Result<Self, StorageError> {
        let clog_path = log_manager.log_path().with_extension("clog");
        let clog = TransactionStatusStore::open_or_create(&clog_path)?;
        let records = RecoveryManager::read_log_records(log_manager.log_path())?;

        // Replay committed/aborted WAL records into CLOG so it is caught up with the WAL.
        for record in &records {
            match record.record_type {
                WalRecordType::Commit => {
                    clog.set_status(record.txn_id, TransactionCommitStatus::Committed)?;
                }
                WalRecordType::Abort => {
                    clog.set_status(record.txn_id, TransactionCommitStatus::Aborted)?;
                }
                _ => {}
            }
        }

        let max_wal_txn_id = records.iter().map(|r| r.txn_id).max().unwrap_or(0);
        let max_clog_txn_id = clog.max_txn_id();
        let next_id = max_wal_txn_id.max(max_clog_txn_id) + 1;

        Ok(Self {
            next_txn_id: AtomicU64::new(next_id),
            active_txns: Mutex::new(HashMap::new()),
            log_manager,
            clog: Arc::new(clog),
            file_registry,
            buffer_pool,
            lock_manager: Arc::new(LockManager::new()),
        })
    }

    /// Convenience wrapper around [`Self::open_or_create`] for tests and benchmarks.
    pub fn new(
        log_manager: Arc<WalManager>,
        file_registry: Arc<FileRegistry>,
        buffer_pool: Arc<Mutex<BufferPool>>,
    ) -> Self {
        Self::open_or_create(log_manager, file_registry, buffer_pool)
            .expect("failed to initialize TransactionManager")
    }

    pub fn begin(&self) -> Result<Transaction, StorageError> {
        // Atomically generate a unique transaction ID
        let txn_id = self.next_txn_id.fetch_add(1, Ordering::SeqCst);

        // Create a BEGIN log record (no page data, just lifecycle)
        let mut record = WalRecord {
            lsn: 0,      // WalManager is going to assign the real lsn
            prev_lsn: 0, // First record in this transaction chain -> no predecessor
            txn_id: txn_id,
            record_type: WalRecordType::Begin,
            file_id: 0, // N/A for lifecycle records
            page_id: 0,
            offset: 0,
            length: 0,
            before_image: Vec::new(),
            after_image: Vec::new(),
        };

        // Append to WAL, get the assigned LSN
        let lsn = self.log_manager.append_record(&mut record)?;

        // Create the Transaction object with last_lsn pointing to BEGIN
        let mut txn = Transaction::new(txn_id);
        txn.last_lsn = lsn.0;

        // mark as InProgress in CLOG
        self.clog
            .set_status(txn_id, TransactionCommitStatus::InProgress)?;

        // Insert into Active Transaction Table
        self.active_txns.lock().unwrap().insert(txn_id, txn.clone());

        Ok(txn)
    }

    fn ensure_active(&self, txn: &Transaction, action: &str) -> Result<(), StorageError> {
        if txn.status != TransactionState::Active {
            return Err(StorageError::WalError(format!(
                "cannot {} transaction {} in state {:?}",
                action, txn.txn_id, txn.status
            )));
        }
        let is_active = self.active_txns.lock().unwrap().contains_key(&txn.txn_id);
        if !is_active || self.clog.get_status(txn.txn_id) != TransactionCommitStatus::InProgress {
            return Err(StorageError::WalError(format!(
                "cannot {} transaction {} because it is no longer active",
                action, txn.txn_id
            )));
        }
        Ok(())
    }

    pub fn commit(&self, txn: &mut Transaction) -> Result<(), StorageError> {
        self.ensure_active(txn, "commit")?;
        // Creating COMMIT log record, chaining prev_lsn to txn's last record
        let mut record = WalRecord {
            lsn: 0,
            prev_lsn: txn.last_lsn, // Backward chain link
            txn_id: txn.txn_id,
            record_type: WalRecordType::Commit,
            file_id: 0,
            page_id: 0,
            offset: 0,
            length: 0,
            before_image: Vec::new(),
            after_image: Vec::new(),
        };

        // Append to WAL
        let lsn = self.log_manager.append_record(&mut record)?;

        // DURABILITY: wait until the commit record is fsynced to disk
        //      This is where Group Commit kicks in - multiple committing txns
        //      will all block here and be woken by one fync from the flusher thread
        self.log_manager.wait_for_flush(lsn.0)?;
        txn.last_lsn = lsn.0;

        // Record committed status in CLOG
        self.clog
            .set_status(txn.txn_id, TransactionCommitStatus::Committed)?;

        // Update transaction status
        txn.status = TransactionState::Committed;

        // Remove from Active Transaction Table
        self.active_txns.lock().unwrap().remove(&txn.txn_id);

        self.lock_manager.release_all(txn)?;

        Ok(())
    }

    pub fn abort(&self, txn: &mut Transaction) -> Result<(), StorageError> {
        self.ensure_active(txn, "abort")?;
        // Flush buffered WAL records so backward chain traversal sees all of this txn's records
        self.log_manager.flush()?;

        // Read WAL records from disk to build the backward chain
        let log_path = self.log_manager.log_path();
        let records = RecoveryManager::read_log_records(&log_path)?;
        let lsn_map: HashMap<u64, &WalRecord> = records.iter().map(|r| (r.lsn, r)).collect();

        // Start from txn.last_lsn and walk backward
        let mut next_lsn = txn.last_lsn;
        while next_lsn != 0 {
            let Some(&record) = lsn_map.get(&next_lsn) else {
                break; // reached beginning of chain or missing record
            };

            // Advance backward pointer immediately so any `continue` in branches advances safely
            next_lsn = record.prev_lsn;

            match record.record_type {
                WalRecordType::Insert => {
                    // Undo Insert: delete the inserted tuple from the buffer pool page
                    let mut bp = self.buffer_pool.lock().unwrap();

                    let frame_id = match bp.pin_page(record.file_id, record.page_id) {
                        Ok(frame) => frame,
                        Err(StorageError::UnknownFile(_)) => {
                            if let Some(file_path) = self.file_registry.get_path(record.file_id) {
                                if file_path.exists() {
                                    let hf = RelationFile::open(&file_path)?;
                                    bp.register_file(record.file_id, hf)?;
                                    bp.pin_page(record.file_id, record.page_id)?
                                } else {
                                    continue;
                                }
                            } else {
                                continue;
                            }
                        }
                        Err(e) => return Err(e),
                    };

                    bp.get_page_mut(frame_id)?.delete_tuple(record.offset);

                    let mut clr = WalRecord {
                        lsn: 0,
                        prev_lsn: record.prev_lsn,
                        txn_id: txn.txn_id,
                        record_type: WalRecordType::Compensation,
                        file_id: record.file_id,
                        page_id: record.page_id,
                        offset: record.offset,
                        length: 0,
                        before_image: Vec::new(),
                        after_image: Vec::new(),
                    };
                    let clr_lsn = self.log_manager.append_record(&mut clr)?;
                    txn.last_lsn = clr_lsn.0;

                    bp.get_page_mut(frame_id)?.set_page_lsn(clr_lsn.0);
                    bp.unpin_page(frame_id, true)?;
                }
                WalRecordType::Delete => {
                    // Undo Delete: re-insert before_image into the buffer pool page
                    let mut bp = self.buffer_pool.lock().unwrap();

                    let frame_id = match bp.pin_page(record.file_id, record.page_id) {
                        Ok(frame) => frame,
                        Err(StorageError::UnknownFile(_)) => {
                            if let Some(file_path) = self.file_registry.get_path(record.file_id) {
                                if file_path.exists() {
                                    let hf = RelationFile::open(&file_path)?;
                                    bp.register_file(record.file_id, hf)?;
                                    bp.pin_page(record.file_id, record.page_id)?
                                } else {
                                    continue;
                                }
                            } else {
                                continue;
                            }
                        }
                        Err(e) => return Err(e),
                    };

                    let page = bp.get_page_mut(frame_id)?;
                    if page
                        .insert_tuple_at_slot(record.offset, &record.before_image)
                        .is_none()
                    {
                        page.insert_tuple(&record.before_image);
                    }

                    let mut clr = WalRecord {
                        lsn: 0,
                        prev_lsn: record.prev_lsn,
                        txn_id: txn.txn_id,
                        record_type: WalRecordType::Compensation,
                        file_id: record.file_id,
                        page_id: record.page_id,
                        offset: record.offset,
                        length: record.before_image.len() as u16,
                        before_image: Vec::new(),
                        after_image: record.before_image.clone(),
                    };
                    let clr_lsn = self.log_manager.append_record(&mut clr)?;
                    txn.last_lsn = clr_lsn.0;

                    bp.get_page_mut(frame_id)?.set_page_lsn(clr_lsn.0);
                    bp.unpin_page(frame_id, true)?;
                }
                WalRecordType::Update => {
                    // Undo Update: delete updated tuple, re-insert before_image
                    let mut bp = self.buffer_pool.lock().unwrap();

                    let frame_id = match bp.pin_page(record.file_id, record.page_id) {
                        Ok(frame) => frame,
                        Err(StorageError::UnknownFile(_)) => {
                            if let Some(file_path) = self.file_registry.get_path(record.file_id) {
                                if file_path.exists() {
                                    let hf = RelationFile::open(&file_path)?;
                                    bp.register_file(record.file_id, hf)?;
                                    bp.pin_page(record.file_id, record.page_id)?
                                } else {
                                    continue;
                                }
                            } else {
                                continue;
                            }
                        }
                        Err(e) => return Err(e),
                    };

                    let page = bp.get_page_mut(frame_id)?;
                    page.delete_tuple(record.offset);
                    if page
                        .insert_tuple_at_slot(record.offset, &record.before_image)
                        .is_none()
                    {
                        page.insert_tuple(&record.before_image);
                    }

                    let mut clr = WalRecord {
                        lsn: 0,
                        prev_lsn: record.prev_lsn,
                        txn_id: txn.txn_id,
                        record_type: WalRecordType::Compensation,
                        file_id: record.file_id,
                        page_id: record.page_id,
                        offset: record.offset,
                        length: record.before_image.len() as u16,
                        before_image: Vec::new(),
                        after_image: record.before_image.clone(),
                    };
                    let clr_lsn = self.log_manager.append_record(&mut clr)?;
                    txn.last_lsn = clr_lsn.0;

                    bp.get_page_mut(frame_id)?.set_page_lsn(clr_lsn.0);
                    bp.unpin_page(frame_id, true)?;
                }
                WalRecordType::Compensation => {
                    // CLRs are never undone — follow prev_lsn to bypass already undone operations
                }
                _ => {} // Begin, Commit, Abort — skip
            }
        }

        // Create ABORT log record (prev_lsn points to last CLR or operation)
        let mut record = WalRecord {
            lsn: 0,
            prev_lsn: txn.last_lsn,
            txn_id: txn.txn_id,
            record_type: WalRecordType::Abort,
            file_id: 0,
            page_id: 0,
            offset: 0,
            length: 0,
            before_image: Vec::new(),
            after_image: Vec::new(),
        };

        // Append to WAL and wait until the ABORT record is durably flushed
        let lsn = self.log_manager.append_record(&mut record)?;
        self.log_manager.wait_for_flush(lsn.0)?;
        txn.last_lsn = lsn.0;

        // Record aborted status in CLOG
        self.clog
            .set_status(txn.txn_id, TransactionCommitStatus::Aborted)?;

        // Update transaction status
        txn.status = TransactionState::Aborted;

        // Remove from Active Transaction Table
        self.active_txns.lock().unwrap().remove(&txn.txn_id);

        // 2PL: release all locks only after the ABORT record and CLOG are durable,
        // ensuring no other transaction sees a partially-aborted state.
        self.lock_manager.release_all(txn)?;

        Ok(())
    }

    /// Returns a copy of the active transaction state for `txn_id`, if it is currently in flight.
    pub fn get_active_txn(&self, txn_id: u64) -> Option<Transaction> {
        self.active_txns.lock().unwrap().get(&txn_id).cloned()
    }

    /// Returns the number of currently active in-flight transactions.
    pub fn active_txn_count(&self) -> usize {
        self.active_txns.lock().unwrap().len()
    }

    /// Returns a reference to the shared [`WalManager`].
    pub fn log_manager(&self) -> &Arc<WalManager> {
        &self.log_manager
    }

    /// Returns a snapshot of all active transactions as (txn_id, last_lsn) pairs.
    pub fn get_active_transactions(&self) -> Vec<(u64, u64)> {
        self.active_txns
            .lock()
            .unwrap()
            .values()
            .map(|txn| (txn.txn_id, txn.last_lsn))
            .collect()
    }

    /// Capturing snapshot inside TransactionManager
    pub fn take_snapshot(&self) -> Snapshot {
        let active = self.active_txns.lock().unwrap();
        let next_id = self.next_txn_id.load(Ordering::SeqCst);

        let mut xip_list: Vec<u64> = active.keys().cloned().collect();
        xip_list.sort_unstable();

        let xmin = xip_list.first().cloned().unwrap_or(next_id);
        let xmax = next_id;

        Snapshot {
            xmin,
            xmax,
            xip_list,
        }
    }

    /// Returns a reference to the shared [`TransactionStatusStore`].
    pub fn clog(&self) -> &Arc<TransactionStatusStore> {
        &self.clog
    }

    /// Returns a reference to the shared [`LockManager`].
    ///
    /// Callers (e.g., the executor) use this to acquire row/table locks
    /// before performing any read or write operation on behalf of a transaction.
    pub fn lock_manager(&self) -> &Arc<LockManager> {
        &self.lock_manager
    }
}
