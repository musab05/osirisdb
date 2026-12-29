use crate::storage::StorageError;

/// Serializable snapshot of active transactions and dirty pages captured
/// during a fuzzy checkpoint.
///
/// Stored as the `after_image` payload of a `CheckpointEnd` WAL record so
/// recovery analysis can reconstruct the Active Transaction Table (ATT) and
/// Dirty Page Table (DPT) without scanning from LSN 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointData {
    /// Active transactions at checkpoint time as `(txn_id, last_lsn)` pairs.
    pub active_txns: Vec<(u64, u64)>,

    /// Dirty pages at checkpoint time as `((file_id, page_id), rec_lsn)` pairs.
    pub dirty_pages: Vec<((u32, u32), u64)>,
}

impl CheckpointData {
    /// Serializes this checkpoint snapshot into a little-endian byte vector.
    ///
    /// Layout:
    /// - `active_txns.len()` (`u32`), followed by `(txn_id: u64, last_lsn: u64)` entries
    /// - `dirty_pages.len()` (`u32`), followed by `(file_id: u32, page_id: u32, rec_lsn: u64)` entries
    pub fn serialize(&self) -> Vec<u8> {
        let mut bytes = Vec::new();

        // Serialize active_txns
        bytes.extend_from_slice(&(self.active_txns.len() as u32).to_le_bytes());
        for (txn_id, last_lsn) in &self.active_txns {
            bytes.extend_from_slice(&txn_id.to_le_bytes());
            bytes.extend_from_slice(&last_lsn.to_le_bytes());
        }

        // Serialize dirty pages
        bytes.extend_from_slice(&(self.dirty_pages.len() as u32).to_le_bytes());
        for ((file_id, page_id), rec_lsn) in &self.dirty_pages {
            bytes.extend_from_slice(&file_id.to_le_bytes());
            bytes.extend_from_slice(&page_id.to_le_bytes());
            bytes.extend_from_slice(&rec_lsn.to_le_bytes());
        }

        bytes
    }

    /// Deserializes a [`CheckpointData`] snapshot from a little-endian byte slice.
    ///
    /// Returns [`StorageError::WalError`] if `bytes` is shorter than 8 bytes,
    /// truncated, overflows, or has trailing bytes.
    pub fn deserialize(bytes: &[u8]) -> Result<Self, StorageError> {
        if bytes.len() < 8 {
            return Err(StorageError::WalError(
                "CheckpointData shorter than 8 bytes".into(),
            ));
        }

        let mut cursor = 0;

        // Read active txns count
        let txns_count = u32::from_le_bytes(bytes[cursor..cursor + 4].try_into().unwrap()) as usize;
        cursor += 4;

        let txns_bytes = txns_count.checked_mul(16).ok_or_else(|| {
            StorageError::WalError("CheckpointData active_txns count overflow".into())
        })?;
        if cursor + txns_bytes + 4 > bytes.len() {
            return Err(StorageError::WalError(
                "CheckpointData truncated in active_txns".into(),
            ));
        }

        let mut active_txns = Vec::with_capacity(txns_count);
        for _ in 0..txns_count {
            let txn_id = u64::from_le_bytes(bytes[cursor..cursor + 8].try_into().unwrap());
            let last_lsn = u64::from_le_bytes(bytes[cursor + 8..cursor + 16].try_into().unwrap());
            cursor += 16;
            active_txns.push((txn_id, last_lsn));
        }

        // Read dirty pages count
        let pages_count =
            u32::from_le_bytes(bytes[cursor..cursor + 4].try_into().unwrap()) as usize;
        cursor += 4;

        let page_bytes = pages_count.checked_mul(16).ok_or_else(|| {
            StorageError::WalError("CheckpointData dirty_pages count overflow".into())
        })?;
        if cursor + page_bytes != bytes.len() {
            return Err(StorageError::WalError(
                "CheckpointData length mismatch in dirty_pages".into(),
            ));
        }

        let mut dirty_pages = Vec::with_capacity(pages_count);
        for _ in 0..pages_count {
            let file_id = u32::from_le_bytes(bytes[cursor..cursor + 4].try_into().unwrap());
            let page_id = u32::from_le_bytes(bytes[cursor + 4..cursor + 8].try_into().unwrap());
            let rec_lsn = u64::from_le_bytes(bytes[cursor + 8..cursor + 16].try_into().unwrap());
            cursor += 16;
            dirty_pages.push(((file_id, page_id), rec_lsn));
        }
        Ok(Self {
            active_txns,
            dirty_pages,
        })
    }
}
