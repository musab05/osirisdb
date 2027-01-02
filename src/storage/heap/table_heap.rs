use std::{
    sync::{Arc, Mutex},
    vec,
};

use crate::{
    ast::Value,
    catalog::objects::ColumnEntry,
    common::interner::Interner,
    storage::{
        BufferPool, RelationFile, StorageEngine, StorageError, TUPLE_HEADER_SIZE, TupleHeader,
        TupleInfoMask,
        page::heap::PageFlags,
        transaction::{
            lock::{
                lock_manager::LockManager, lock_mode::RowLockMode, lock_resource::LockResource,
            },
            transaction::{NO_TXN_ID, Transaction},
        },
        tuple::{
            record_id::RecordId,
            tuple_codec::{deserialize_tuple, serialize_tuple_with_toast},
        },
        wal::{
            wal_manager::WalManager,
            wal_record::{WalRecord, WalRecordType},
        },
    },
};

pub struct TableHeap {
    buffer_pool: Arc<Mutex<BufferPool>>,
    toast_file: Option<RelationFile>, // Lazily opened on demand
    file_id: u32,
}

impl TableHeap {
    pub fn open(
        storage: &StorageEngine,
        db_name: &str,
        schema_name: &str,
        table_name: &str,
    ) -> Result<Self, StorageError> {
        let path = storage.table_path(db_name, schema_name, table_name)?;
        let heap_file = RelationFile::open(&path)?;

        let file_id = storage.file_registry().register(&path)?;

        let buffer_pool = storage.buffer_pool();
        buffer_pool
            .lock()
            .unwrap()
            .register_file(file_id, heap_file)?;
        Ok(Self {
            buffer_pool,
            toast_file: None,
            file_id,
        })
    }

    pub fn from_buffer_pool(bp: Arc<Mutex<BufferPool>>) -> Self {
        Self {
            buffer_pool: bp,
            toast_file: None,
            file_id: 0,
        }
    }

    /// Opens or lazily initializes the toast file for this table heap.
    pub fn get_or_open_toast_file(
        &mut self,
        storage: &StorageEngine,
        db_name: &str,
        schema_name: &str,
        table_name: &str,
    ) -> Result<&mut RelationFile, StorageError> {
        if self.toast_file.is_none() {
            let toast_path = storage.toast_path(db_name, schema_name, table_name)?;
            let toast_file = RelationFile::open(toast_path)?;
            self.toast_file = Some(toast_file);
        }

        Ok(self.toast_file.as_mut().unwrap())
    }

    /// Returns a clone of this table's shared buffer pool handle, so its
    /// indexes can be opened against the same pool.
    pub fn buffer_pool_handle(&self) -> Arc<Mutex<BufferPool>> {
        Arc::clone(&self.buffer_pool)
    }

    pub fn insert_tuple(
        &mut self,
        schema: &[ColumnEntry],
        values: &[Value],
        interner: &Interner,
        mut txn: Option<&mut Transaction>,
        log_manager: Option<&WalManager>,
    ) -> Result<(u32, u16), StorageError> {
        let (payload_bytes, has_toast) =
            serialize_tuple_with_toast(schema, values, interner, self.toast_file.as_mut())?;

        let txn_id = txn.as_ref().map(|t| t.txn_id).unwrap_or(NO_TXN_ID);
        let header = TupleHeader::new(
            txn_id,
            0,
            RecordId {
                page_id: 0,
                slot_id: 0,
            },
        );

        let mut bytes = Vec::with_capacity(TUPLE_HEADER_SIZE + payload_bytes.len());
        bytes.extend_from_slice(&header.to_bytes());
        bytes.extend_from_slice(&payload_bytes);

        let mut bp = self
            .buffer_pool
            .lock()
            .unwrap_or_else(|err| err.into_inner());

        let (page_id, mut guard) = if bp.num_pages(self.file_id)? == 0 {
            bp.new_page_guard(self.file_id)?
        } else {
            let last_page_id = bp.num_pages(self.file_id)? - 1;
            let guard = bp.pin_page_guard(self.file_id, last_page_id)?;
            (last_page_id, guard)
        };

        // Trying to insert into current page
        let inserted = {
            let page = guard.page_mut()?;
            if has_toast {
                let flags = page.flags() | PageFlags::HAS_TOAST;
                page.set_flags(flags);
            }
            page.insert_tuple(&bytes)
        };

        if let Some(slot_id) = inserted {
            // WAL Logging: if log_manager is enabled log the insert and update page_lsn
            if let Some(lm) = log_manager {
                // Pulling txn_id and prev_lsn from the transaction or suing defaults
                let (txn_id, prev_lsn) = match txn.as_ref().map(|t| (t.txn_id, t.last_lsn)) {
                    Some(pair) => pair,
                    None => (NO_TXN_ID, 0),
                };
                let mut record = WalRecord {
                    lsn: 0,
                    prev_lsn,
                    txn_id,
                    record_type: WalRecordType::Insert,
                    file_id: self.file_id,
                    page_id,
                    offset: slot_id,
                    length: bytes.len() as u16,
                    before_image: vec![],
                    after_image: bytes.clone(),
                };
                let lsn = lm.append_record(&mut record)?;
                guard.page_mut()?.set_page_lsn(lsn.0);

                // Updating the transaction's backward chain pointer
                if let Some(t) = txn.as_mut() {
                    t.last_lsn = lsn.0
                }
            }

            guard.release()?;
            return Ok((page_id, slot_id));
        }

        // Current page was full; release before allocating a new page.
        guard.release()?;

        let (new_page_id, mut new_guard) = bp.new_page_guard(self.file_id)?;

        let inserted = {
            let page = new_guard.page_mut()?;
            if has_toast {
                let flags = page.flags() | PageFlags::HAS_TOAST;
                page.set_flags(flags);
            }
            page.insert_tuple(&bytes)
        };

        if let Some(slot_id) = inserted {
            // WAL logging for new page
            if let Some(lm) = log_manager {
                let (txn_id, prev_lsn) = match txn.as_ref().map(|t| (t.txn_id, t.last_lsn)) {
                    Some(pair) => pair,
                    None => (NO_TXN_ID, 0),
                };
                let mut record = WalRecord {
                    lsn: 0,
                    prev_lsn,
                    txn_id,
                    record_type: WalRecordType::Insert,
                    file_id: self.file_id,
                    page_id: new_page_id,
                    offset: slot_id,
                    length: bytes.len() as u16,
                    before_image: vec![],
                    after_image: bytes,
                };
                let lsn = lm.append_record(&mut record)?;
                new_guard.page_mut()?.set_page_lsn(lsn.0);

                // Update the transaction's backward chain pointer
                if let Some(t) = txn.as_mut() {
                    t.last_lsn = lsn.0;
                }
            }

            new_guard.release()?;
            Ok((new_page_id, slot_id))
        } else {
            new_guard.release()?;
            Err(StorageError::TupleError(
                "tuple too large to fit in an empty page".to_string(),
            ))
        }
    }

    pub fn scan_records(
        &mut self,
        schema: &[ColumnEntry],
        interner: &Interner,
    ) -> Result<Vec<(RecordId, Vec<Value>)>, StorageError> {
        let mut all_rows = Vec::new();
        let mut bp = self
            .buffer_pool
            .lock()
            .unwrap_or_else(|err| err.into_inner());

        for page_id in 0..bp.num_pages(self.file_id)? {
            let guard = bp.pin_page_guard(self.file_id, page_id)?;

            let page = guard.page()?;

            for slot_id in 0..page.slot_count() {
                if let Some(bytes) = page.get_tuple(slot_id) {
                    let rid = RecordId { page_id, slot_id };
                    // If tuple contains TupleHeader (>= 28 bytes) read header & check
                    if bytes.len() >= TUPLE_HEADER_SIZE {
                        let header = TupleHeader::from_bytes(&bytes[..TUPLE_HEADER_SIZE])?;
                        if header.is_active() {
                            let values =
                                deserialize_tuple(schema, &bytes[TUPLE_HEADER_SIZE..], interner)?;
                            all_rows.push((rid, values));
                        }
                    } else {
                        // Fallback for legacy raw tuples
                        let values = deserialize_tuple(schema, bytes, interner)?;
                        all_rows.push((rid, values));
                    }
                }
            }

            guard.release()? // Explicitly unpins and propagates any error
        }

        Ok(all_rows)
    }

    pub fn scan(
        &mut self,
        schema: &[ColumnEntry],
        interner: &Interner,
    ) -> Result<Vec<Vec<Value>>, StorageError> {
        let records = self.scan_records(schema, interner)?;
        Ok(records.into_iter().map(|(_, values)| values).collect())
    }

    pub fn get_tuple(
        &mut self,
        rid: RecordId,
        schema: &[ColumnEntry],
        interner: &Interner,
    ) -> Result<Option<Vec<Value>>, StorageError> {
        let mut bp = self
            .buffer_pool
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let frame_id = bp.pin_page(self.file_id, rid.page_id)?;
        let page = bp.get_page(frame_id)?;
        let result = match page.get_tuple(rid.slot_id) {
            Some(bytes) => {
                if bytes.len() >= TUPLE_HEADER_SIZE {
                    let header = TupleHeader::from_bytes(&bytes[..TUPLE_HEADER_SIZE])?;
                    if header.is_active() {
                        Some(deserialize_tuple(
                            schema,
                            &bytes[TUPLE_HEADER_SIZE..],
                            interner,
                        )?)
                    } else {
                        None
                    }
                } else {
                    Some(deserialize_tuple(schema, bytes, interner)?)
                }
            }
            None => None,
        };
        bp.unpin_page(frame_id, false)?;
        Ok(result)
    }

    pub fn delete_tuple(
        &mut self,
        rid: RecordId,
        mut txn: Option<&mut Transaction>,
        lock_manager: Option<&LockManager>,
        log_manager: Option<&WalManager>,
    ) -> Result<bool, StorageError> {
        if let (Some(t), Some(lm)) = (txn.as_mut(), lock_manager) {
            let resource = LockResource::Row {
                file_id: self.file_id,
                rid,
            };
            lm.acquire(t, resource, RowLockMode::Update)?;
        }

        let mut bp = self
            .buffer_pool
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        let mut guard = bp.pin_page_guard(self.file_id, rid.page_id)?;

        let before_image = match guard.page()?.get_tuple(rid.slot_id) {
            Some(bytes) => bytes.to_vec(),
            None => {
                return Ok(false);
            }
        };

        guard.page_mut()?.delete_tuple(rid.slot_id); // Sets is_dirty = true

        // WAL logging for delete page
        if let Some(lm) = log_manager {
            let (txn_id, prev_lsn) = match txn.as_ref().map(|t| (t.txn_id, t.last_lsn)) {
                Some(pair) => pair,
                None => (NO_TXN_ID, 0),
            };

            let mut record = WalRecord {
                lsn: 0,
                prev_lsn,
                txn_id,
                record_type: WalRecordType::Delete,
                file_id: self.file_id,
                page_id: rid.page_id,
                offset: rid.slot_id,
                length: before_image.len() as u16,
                before_image,
                after_image: vec![],
            };

            let lsn = lm.append_record(&mut record)?;
            guard.page_mut()?.set_page_lsn(lsn.0);

            if let Some(t) = txn.as_mut() {
                t.last_lsn = lsn.0;
            }
        }

        guard.release()?; // Unpins with is_dirty = true
        Ok(true)
    }

    pub fn update_tuple(
        &mut self,

        schema: &[ColumnEntry],
        new_values: &[Value],
        interner: &Interner,
        rid: RecordId,
        mut txn: Option<&mut Transaction>,
        lock_manager: Option<&LockManager>,
        log_manager: Option<&WalManager>,
    ) -> Result<bool, StorageError> {
        if let (Some(t), Some(lm)) = (txn.as_mut(), lock_manager) {
            let resource = LockResource::Row {
                file_id: self.file_id,
                rid,
            };
            lm.acquire(t, resource, RowLockMode::Update)?;
        };

        let (bytes, has_toast) =
            serialize_tuple_with_toast(schema, new_values, interner, self.toast_file.as_mut())?;

        let mut bp = self
            .buffer_pool
            .lock()
            .unwrap_or_else(|err| err.into_inner());

        let frame_id = bp.pin_page(self.file_id, rid.page_id)?;

        let before_image = match bp.get_page(frame_id)?.get_tuple(rid.slot_id) {
            Some(old_bytes) => old_bytes.to_vec(),
            None => {
                bp.unpin_page(frame_id, false)?;
                return Ok(false);
            }
        };

        bp.get_page_mut(frame_id)?.delete_tuple(rid.slot_id);
        let page = bp.get_page_mut(frame_id)?;
        if has_toast {
            let flags = page.flags() | PageFlags::HAS_TOAST;
            page.set_flags(flags);
        }
        page.insert_tuple_at_slot(rid.slot_id, &bytes);

        if let Some(lm) = log_manager {
            let (txn_id, prev_lsn) = match txn.as_ref().map(|t| (t.txn_id, t.last_lsn)) {
                Some(pair) => pair,
                None => (NO_TXN_ID, 0),
            };

            let mut record = WalRecord {
                lsn: 0,
                prev_lsn,
                txn_id,
                record_type: WalRecordType::Update,
                file_id: self.file_id,
                page_id: rid.page_id,
                offset: rid.slot_id,
                length: bytes.len() as u16,
                before_image: before_image,
                after_image: bytes,
            };

            let lsn = lm.append_record(&mut record)?;
            bp.get_page_mut(frame_id)?.set_page_lsn(lsn.0);

            if let Some(t) = txn.as_mut() {
                t.last_lsn = lsn.0;
            }
        }

        bp.unpin_page(frame_id, true)?;
        Ok(true)
    }

    /// Scans all pages in the table heap and compacts any pages
    /// that have fragmented space from deleted tuples.
    ///
    /// Returns the total number of bytes reclaimed across all pages.
    pub fn vacuum(&mut self) -> Result<usize, StorageError> {
        let mut bp = self
            .buffer_pool
            .lock()
            .unwrap_or_else(|err| err.into_inner());

        let num_pages = bp.num_pages(self.file_id)?;
        let mut total_reclaimed = 0;

        for page_id in 0..num_pages {
            let frame_id = bp.pin_page(self.file_id, page_id)?;

            let (fragmented, dirty) = {
                let page = bp.get_page(frame_id)?;
                let frag = page.fragmented_space();
                (frag, frag > 0)
            };

            if dirty {
                let page = bp.get_page_mut(frame_id)?;
                page.compact();
                total_reclaimed += fragmented;
            }

            bp.unpin_page(frame_id, dirty)?;
        }

        Ok(total_reclaimed)
    }

    pub fn set_file_id(&mut self, file_id: u32) {
        let old = self.file_id;
        self.file_id = file_id;
        self.buffer_pool
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rename_file_id(old, file_id);
    }

    pub fn file_id(&self) -> u32 {
        self.file_id
    }

    /// Stamp a row lock onto the tuple header of `rid`.
    ///
    /// Sets `header.xmax = txn_id` and flags `infomask |= TupleInfoMask::XMAX_IS_LOCK_ONLY`.
    /// Marks the page frame as dirty.
    pub fn stamp_row_lock(&mut self, rid: RecordId, txn_id: u64) -> Result<(), StorageError> {
        let mut bp = self
            .buffer_pool
            .lock()
            .unwrap_or_else(|err| err.into_inner());

        let frame_id = bp.pin_page(self.file_id, rid.page_id)?;
        let page = bp.get_page_mut(frame_id)?;

        if let Some(bytes) = page.get_tuple_mut(rid.slot_id) {
            if bytes.len() >= TUPLE_HEADER_SIZE {
                let mut header = TupleHeader::from_bytes(&bytes[..TUPLE_HEADER_SIZE])?;
                header.xmax = txn_id;
                header.infomask |= TupleInfoMask::XMAX_IS_LOCK_ONLY;
                bytes[..TUPLE_HEADER_SIZE].copy_from_slice(&header.to_bytes());
            }
        }

        // Unpin and mark dirty so lock state persists through buffer eviction
        bp.unpin_page(frame_id, true)?;
        Ok(())
    }
}
