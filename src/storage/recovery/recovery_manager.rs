use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::Arc,
    unreachable, vec,
};

use crate::storage::{
    CheckpointData, FileRegistry, RelationFile, StorageError, TransactionCommitStatus,
    TransactionStatusStore, WalManager,
    transaction::transaction::NO_TXN_ID,
    wal::wal_record::{WalRecord, WalRecordType},
};

/// Implements three-phase ARIES crash recovery (Analysis, Redo, Undo) over
/// the write-ahead log and relation files.
pub struct RecoveryManager {
    /// Path to the WAL file scanned during recovery.
    log_path: PathBuf,

    /// Path to the checkpoint metadata file containing the master LSN.
    meta_path: PathBuf,

    /// Registry mapping `file_id`s in WAL records to relation file paths.
    file_registry: Arc<FileRegistry>,

    /// WAL manager used to append Compensation Log Records (CLRs) and `Abort`
    /// records during the Undo phase.
    log_manager: Arc<WalManager>,

    /// Optional CLOG store to update during recovery.
    /// If `None`, `recover()` opens `<log_path>.clog` on disk.
    clog: Option<Arc<TransactionStatusStore>>,
}

impl RecoveryManager {
    /// Creates a new [`RecoveryManager`] for the given WAL file, checkpoint
    /// metadata file, file registry, and WAL manager.
    pub fn new(
        log_path: impl AsRef<Path>,
        meta_path: impl AsRef<Path>,
        file_registry: Arc<FileRegistry>,
        log_manager: Arc<WalManager>,
    ) -> Self {
        Self {
            log_path: log_path.as_ref().to_path_buf(),
            meta_path: meta_path.as_ref().to_path_buf(),
            file_registry,
            log_manager,
            clog: None,
        }
    }

    /// Attaches an existing [`TransactionStatusStore`] (CLOG) to update
    /// during [`Self::recover`].
    ///
    /// When not set, [`Self::reconstruct_clog`] opens `<log_path>.clog` on disk.
    pub fn with_clog(mut self, clog: Arc<TransactionStatusStore>) -> Self {
        self.clog = Some(clog);
        self
    }

    /// Reconstructs durable transaction commit/abort statuses in the CLOG
    /// from the WAL records and the loser transactions rolled back in `undo`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if opening or updating the CLOG file fails.
    pub fn reconstruct_clog(
        &self,
        records: &[WalRecord],
        losers: &HashMap<u64, u64>,
    ) -> Result<(), StorageError> {
        let owned_clog;
        let clog = match &self.clog {
            Some(clog) => clog.as_ref(),
            None => {
                let clog_path = self.log_path.with_extension("clog");
                owned_clog = TransactionStatusStore::open_or_create(&clog_path)?;
                &owned_clog
            }
        };

        // 1. Replay explicit Commit / Abort outcomes from the WAL
        for record in records {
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

        // 2. Mark all loser transactions (rolled back by undo) as Aborted
        for &txn_id in losers.keys() {
            clog.set_status(txn_id, TransactionCommitStatus::Aborted)?;
        }

        Ok(())
    }

    /// Sequentially reads and deserializes all [`WalRecord`]s from `log_path`.
    ///
    /// Returns an empty vector if `log_path` does not exist, and stops cleanly
    /// if a trailing partial record is encountered.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if opening/reading `log_path` fails or a
    /// record fails deserialization or checksum verification.
    pub fn read_log_records(log_path: &Path) -> Result<Vec<WalRecord>, StorageError> {
        if !log_path.exists() {
            return Ok(Vec::new());
        }

        let mut file = File::open(log_path).map_err(|e| StorageError::io(log_path, e))?;

        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|e| StorageError::io(log_path, e))?;

        let mut records = Vec::new();
        let mut cursor = 0;

        while cursor + 45 <= bytes.len() {
            let before_len =
                u32::from_le_bytes(bytes[cursor + 37..cursor + 41].try_into().unwrap()) as usize;
            if cursor + 45 + before_len > bytes.len() {
                break;
            }

            let after_len = u32::from_le_bytes(
                bytes[cursor + 41 + before_len..cursor + 45 + before_len]
                    .try_into()
                    .unwrap(),
            ) as usize;
            let record_size = 49 + before_len + after_len;

            if cursor + record_size > bytes.len() {
                break;
            }

            let rec_slice = &bytes[cursor..cursor + record_size];
            let record = WalRecord::deserialize(rec_slice)?;
            records.push(record);
            cursor += record_size;
        }

        Ok(records)
    }

    /// Phase 1 (Analysis): scans WAL records from `start_lsn` onward to
    /// reconstruct the Active Transaction Table (ATT) and Dirty Page Table (DPT).
    ///
    /// Returns `(att, dpt, redo_lsn)` where:
    /// - `att` maps each uncommitted `txn_id` to its latest `lsn`.
    /// - `dpt` maps each dirty `(file_id, page_id)` to its `rec_lsn`.
    /// - `redo_lsn` is the minimum `rec_lsn` in `dpt` (or `start_lsn` if empty).
    pub fn analyze(
        &self,
        records: &[WalRecord],
        start_lsn: u64,
    ) -> (HashMap<u64, u64>, HashMap<(u32, u32), u64>, u64) {
        let mut att: HashMap<u64, u64> = HashMap::new();
        let mut dpt: HashMap<(u32, u32), u64> = HashMap::new();

        for record in records {
            // only inscpecting records from start_lsn onwards
            if record.lsn < start_lsn {
                continue;
            }

            match record.record_type {
                WalRecordType::Begin => {
                    if record.txn_id != NO_TXN_ID {
                        // Transaction statrted Add to ATT: txn_id -> record.lsn
                        att.insert(record.txn_id, record.lsn);
                    }
                }
                WalRecordType::Commit | WalRecordType::Abort => {
                    // Transaction finished Remove from ATT
                    att.remove(&record.txn_id);
                }
                WalRecordType::Insert | WalRecordType::Update | WalRecordType::Delete => {
                    if record.txn_id != NO_TXN_ID {
                        // Update ATT: transaction's latest LSN is this record
                        att.insert(record.txn_id, record.lsn);
                    }

                    // Update DPT: If this page isn't in DPT yet, set rec_lsn to this record's LSN
                    let page_key = (record.file_id, record.page_id);
                    dpt.entry(page_key).or_insert(record.lsn);
                }
                WalRecordType::Compensation => {
                    if record.txn_id != NO_TXN_ID {
                        // CLR record: update txn's last_lsn
                        att.insert(record.txn_id, record.lsn);
                    }
                }
                WalRecordType::CheckpointEnd => {
                    // Load snapshot of active transactions and dirty pages from after_image!
                    if let Ok(ckpt_data) = CheckpointData::deserialize(&record.after_image) {
                        for (txn_id, last_lsn) in ckpt_data.active_txns {
                            if txn_id != NO_TXN_ID {
                                att.entry(txn_id).or_insert(last_lsn);
                            }
                        }
                        for ((file_id, page_id), rec_lsn) in ckpt_data.dirty_pages {
                            dpt.entry((file_id, page_id)).or_insert(rec_lsn);
                        }
                    }
                }
                WalRecordType::CheckpointBegin => {}
            }
        }

        // redo_lsn is the smallest rec_lsn in the DPT (or start_lsn if DPT is empty)
        let redo_lsn = dpt.values().copied().min().unwrap_or(start_lsn);

        (att, dpt, redo_lsn)
    }

    /// Phase 2 (Redo): replays page-modifying WAL records from `redo_lsn`
    /// forward to restore the database to its pre-crash state.
    ///
    /// Skips records whose `(file_id, page_id)` is absent from `dpt`, whose
    /// `lsn` precedes the page's `rec_lsn`, or whose changes are already
    /// reflected on disk (`page.page_lsn() >= record.lsn`).
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if opening, allocating, reading, or writing a
    /// relation file fails.
    pub fn redo(
        &self,
        records: &[WalRecord],
        redo_lsn: u64,
        dpt: &HashMap<(u32, u32), u64>,
    ) -> Result<(), StorageError> {
        let mut touched_files: HashSet<u32> = HashSet::new();
        for record in records {
            // only process records at or after redo_lsn
            if record.lsn < redo_lsn {
                continue;
            }

            // Check if this record type modifies physical pages
            match record.record_type {
                WalRecordType::Insert
                | WalRecordType::Update
                | WalRecordType::Delete
                | WalRecordType::Compensation => {}
                _ => continue, // Skip Begin, Commit, Abort, Checkpoints
            }

            // DPT Check: If page is not in DPT or record is before rec_lsn, skip
            let page_key = (record.file_id, record.page_id);
            if let Some(&rec_lsn) = dpt.get(&page_key) {
                if record.lsn < rec_lsn {
                    continue;
                }
            } else {
                continue;
            }

            //Look up physical file path using FileRegistry
            let Some(file_path) = self.file_registry.get_path(record.file_id) else {
                continue;
            };
            if !file_path.exists() {
                continue;
            }

            let mut heap_file = RelationFile::open(&file_path)?;

            // If the page doesn't exist yet on disk (e.g. newly allocated before crash), allocate pages
            while heap_file.num_pages <= record.page_id {
                heap_file.allocate_page()?;
            }

            let mut page = heap_file.read_page(record.page_id)?;

            // THE GOLDEN CHECK: If page on disk already has this change, skip!
            if page.page_lsn() >= record.lsn {
                continue;
            }

            // Re-apply the operation to the page
            match record.record_type {
                WalRecordType::Insert => {
                    page.insert_tuple_at_slot(record.offset, &record.after_image);
                }
                WalRecordType::Compensation => {
                    if record.after_image.is_empty() {
                        // CLR from undoing an Insert: mark `record.offset` as deleted
                        page.delete_tuple(record.offset);
                    } else if page
                        .insert_tuple_at_slot(record.offset, &record.after_image)
                        .is_none()
                    {
                        // Fallback (e.g. Update CLR where `record.offset` is occupied or doesn't fit at that slot).
                        page.insert_tuple(&record.after_image);
                    }
                }
                WalRecordType::Update => {
                    page.delete_tuple(record.offset);
                    page.insert_tuple_at_slot(record.offset, &record.after_image);
                }
                WalRecordType::Delete => {
                    page.delete_tuple(record.offset);
                }

                _ => unreachable!(),
            }

            //  Update page_lsn to this record's LSN, recompute checksum, and write to disk
            page.set_page_lsn(record.lsn);
            page.compute_checksum();
            heap_file.write_page(record.page_id, &page)?;
            touched_files.insert(record.file_id);
        }

        self.sync_files(&touched_files)?;
        Ok(())
    }

    /// Phase 3 (Undo): rolls back all uncommitted transactions in `att` in
    /// reverse LSN order.
    ///
    /// Processes the highest remaining LSN across all loser transactions at
    /// each step, applies the inverse page operation, logs a Compensation Log
    /// Record (CLR), and writes an `Abort` record once `prev_lsn == 0`, then
    /// flushes the WAL.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if relation file I/O or WAL append/flush fails.
    pub fn undo(
        &self,
        records: &[WalRecord],
        att: HashMap<u64, u64>, // loser transactions: txn_id -> last_lsn
    ) -> Result<(), StorageError> {
        let mut touched_files: HashSet<u32> = HashSet::new();
        if att.is_empty() {
            return Ok(());
        }

        // Build an index for O(1) lookup: lsn -> &WalRecord
        let lsn_map: HashMap<u64, &WalRecord> = records.iter().map(|r| (r.lsn, r)).collect();

        // Active undo list containing the next LSN to undo for each loser transaction
        let mut to_undo: HashMap<u64, u64> = att;

        // Process until all loser transactions are completely rolled back
        while !to_undo.is_empty() {
            // Pick the transaction with the largest LSN to process next
            let (&max_txn_id, &max_lsn) = to_undo.iter().max_by_key(|&(_, &lsn)| lsn).unwrap();

            let Some(&record) = lsn_map.get(&max_lsn) else {
                to_undo.remove(&max_txn_id);
                continue;
            };

            // If this record modified a page, apply the reverse (undo) operation
            let next_undo_lsn = match record.record_type {
                WalRecordType::Insert => {
                    // Write a Compensation Log Record (CLR)
                    let mut clr = WalRecord {
                        lsn: 0,
                        prev_lsn: record.prev_lsn,
                        txn_id: record.txn_id,
                        record_type: WalRecordType::Compensation,
                        file_id: record.file_id,
                        page_id: record.page_id,
                        offset: record.offset,
                        length: 0,
                        before_image: vec![],
                        after_image: vec![],
                    };
                    let clr_lsn = self.log_manager.append_record(&mut clr)?;
                    self.log_manager.flush()?;

                    // Undo Insert: Delete the inserted tuple from the page
                    if let Some(file_path) = self.file_registry.get_path(record.file_id) {
                        if file_path.exists() {
                            let mut heap_file = RelationFile::open(&file_path)?;
                            if record.page_id < heap_file.num_pages {
                                let mut page = heap_file.read_page(record.page_id)?;
                                page.delete_tuple(record.offset);
                                page.set_page_lsn(clr_lsn.0);
                                page.compute_checksum();
                                heap_file.write_page(record.page_id, &page)?;
                                touched_files.insert(record.file_id);
                            }
                        }
                    }
                    record.prev_lsn
                }
                WalRecordType::Delete => {
                    // Write CLR with the restored bytes
                    let mut clr = WalRecord {
                        lsn: 0,
                        prev_lsn: record.prev_lsn,
                        txn_id: record.txn_id,
                        record_type: WalRecordType::Compensation,
                        file_id: record.file_id,
                        page_id: record.page_id,
                        offset: record.offset,
                        length: record.before_image.len() as u16,
                        before_image: vec![],
                        after_image: record.before_image.clone(),
                    };
                    let clr_lsn = self.log_manager.append_record(&mut clr)?;
                    self.log_manager.flush()?;

                    // Undo Delete: Re-insert the old tuple (before_image)
                    if let Some(file_path) = self.file_registry.get_path(record.file_id) {
                        if file_path.exists() {
                            let mut heap_file = RelationFile::open(&file_path)?;
                            if record.page_id < heap_file.num_pages {
                                let mut page = heap_file.read_page(record.page_id)?;
                                if page
                                    .insert_tuple_at_slot(record.offset, &record.before_image)
                                    .is_none()
                                {
                                    if page
                                        .insert_tuple_at_slot(record.offset, &record.before_image)
                                        .is_none()
                                    {
                                        page.insert_tuple(&record.before_image);
                                    }
                                }
                                page.set_page_lsn(clr_lsn.0);
                                page.compute_checksum();
                                heap_file.write_page(record.page_id, &page)?;
                                touched_files.insert(record.file_id);
                            }
                        }
                    }
                    record.prev_lsn
                }
                WalRecordType::Update => {
                    // Write CLR
                    let mut clr = WalRecord {
                        lsn: 0,
                        prev_lsn: record.prev_lsn,
                        txn_id: record.txn_id,
                        record_type: WalRecordType::Compensation,
                        file_id: record.file_id,
                        page_id: record.page_id,
                        offset: record.offset,
                        length: record.before_image.len() as u16,
                        before_image: vec![],
                        after_image: record.before_image.clone(),
                    };
                    let clr_lsn = self.log_manager.append_record(&mut clr)?;
                    self.log_manager.flush()?;

                    // Undo Update: Delete the updated tuple (after_image) and restore before_image
                    if let Some(file_path) = self.file_registry.get_path(record.file_id) {
                        if file_path.exists() {
                            let mut heap_file = RelationFile::open(&file_path)?;
                            if record.page_id < heap_file.num_pages {
                                let mut page = heap_file.read_page(record.page_id)?;
                                // `update_tuple` / `redo` deletes `record.offset` and inserts
                                // `after_image` into a new slot, so locate and delete that slot.
                                let after_slot = (0..page.slot_count()).find(|&sid| {
                                    page.get_tuple(sid) == Some(record.after_image.as_slice())
                                });
                                if let Some(sid) = after_slot {
                                    page.delete_tuple(sid);
                                } else {
                                    page.delete_tuple(record.offset);
                                }
                                if page
                                    .insert_tuple_at_slot(record.offset, &record.before_image)
                                    .is_none()
                                {
                                    page.insert_tuple(&record.before_image);
                                }
                                page.set_page_lsn(clr_lsn.0);
                                page.compute_checksum();
                                heap_file.write_page(record.page_id, &page)?;
                                touched_files.insert(record.file_id);
                            }
                        }
                    }
                    record.prev_lsn
                }
                WalRecordType::Compensation => {
                    // CLR records are NEVER undone — just follow prev_lsn!
                    record.prev_lsn
                }
                _ => record.prev_lsn,
            };

            // Follow the backward prev_lsn chain:
            if next_undo_lsn == 0 {
                // We reached the transaction's BEGIN record - write ABORT record!
                let mut abort_record = WalRecord {
                    lsn: 0,
                    prev_lsn: 0,
                    txn_id: max_txn_id,
                    record_type: WalRecordType::Abort,
                    file_id: 0,
                    page_id: 0,
                    offset: 0,
                    length: 0,
                    before_image: vec![],
                    after_image: vec![],
                };

                self.log_manager.append_record(&mut abort_record)?;

                // Transaction is completely rolled back Remove from loser list
                to_undo.remove(&max_txn_id);
            } else {
                // Move backward to predecessor record
                to_undo.insert(max_txn_id, next_undo_lsn);
            }
        }

        // Flush all CLR and Abort records to disk
        self.log_manager.flush()?;
        self.sync_files(&touched_files)?;
        Ok(())
    }

    /// Executes the full ARIES crash recovery sequence and CLOG reconstruction.
    ///
    /// Reads the master checkpoint LSN from `meta_path` (defaulting to `1` if
    /// absent), loads WAL records from `log_path`, and runs [`Self::analyze`],
    /// [`Self::redo`], [`Self::undo`], and [`Self::reconstruct_clog`] in order.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if reading metadata/WAL records or any recovery
    /// phase fails.
    pub fn recover(&self) -> Result<(), StorageError> {
        // 1. Read master record (checkpoint.meta) to find checkpoint start LSN
        let ckpt_begin_lsn = if self.meta_path.exists() {
            let meta_bytes =
                std::fs::read(&self.meta_path).map_err(|e| StorageError::io(&self.meta_path, e))?;
            if meta_bytes.len() == 8 {
                let lsn = u64::from_le_bytes(meta_bytes.try_into().unwrap());
                if lsn == 0 { 1 } else { lsn }
            } else {
                1
            }
        } else {
            1 // No checkpoint exists, start analysis from LSN 1
        };

        // 2. Read all sequential WAL records from disk
        let records = Self::read_log_records(&self.log_path)?;
        if records.is_empty() {
            return Ok(());
        }

        // Ensure checkpoint LSN actually exists as a CheckpointBegin in the WAL;
        // otherwise fall back to scanning from LSN 1 so no recovery work is skipped.
        let has_valid_ckpt = ckpt_begin_lsn <= 1
            || records.iter().any(|r| {
                r.lsn == ckpt_begin_lsn && r.record_type == WalRecordType::CheckpointBegin
            });
        let start_lsn = if has_valid_ckpt { ckpt_begin_lsn } else { 1 };

        // 3. Phase 1: Analysis
        let (att, dpt, redo_lsn) = self.analyze(&records, start_lsn);
        let losers = att.clone();

        // 4. Phase 2: Redo (Repeating History)
        self.redo(&records, redo_lsn, &dpt)?;

        // 5. Phase 3: Undo (Rolling Back Loser Transactions)
        self.undo(&records, att)?;

        // 6. Phase 4: Reconstruct CLOG statuses
        self.reconstruct_clog(&records, &losers)?;

        Ok(())
    }

    /// Flushes OS buffers to disk (`fsync`) for every relation file in `file_ids`
    /// that exists in `file_registry`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError`] if opening or syncing any relation file fails.
    pub fn sync_files(&self, file_ids: &HashSet<u32>) -> Result<(), StorageError> {
        for &file_id in file_ids {
            if let Some(file_path) = self.file_registry.get_path(file_id) {
                if file_path.exists() {
                    let mut heap_file = RelationFile::open(&file_path)?;
                    heap_file.sync()?;
                }
            }
        }
        Ok(())
    }
}
