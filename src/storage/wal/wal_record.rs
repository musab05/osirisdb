use crate::storage::{StorageError, integrity::checksum::crc32c, page::raw_page::PAGE_SIZE};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum WalRecordType {
    Insert = 0,
    Delete = 1,
    Update = 2,
    Begin = 3,
    Commit = 4,
    Abort = 5,
    CheckpointBegin = 6,
    CheckpointEnd = 7,
    Compensation = 8, // CLR for undo
}

impl TryFrom<u8> for WalRecordType {
    type Error = ();
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(WalRecordType::Insert),
            1 => Ok(WalRecordType::Delete),
            2 => Ok(WalRecordType::Update),
            3 => Ok(WalRecordType::Begin),
            4 => Ok(WalRecordType::Commit),
            5 => Ok(WalRecordType::Abort),
            6 => Ok(WalRecordType::CheckpointBegin),
            7 => Ok(WalRecordType::CheckpointEnd),
            8 => Ok(WalRecordType::Compensation),
            _ => Err(()),
        }
    }
}

/// Represents a single physiological WAL record.
#[derive(Debug, Clone)]
pub struct WalRecord {
    pub lsn: u64,
    pub prev_lsn: u64,
    pub txn_id: u64,
    pub record_type: WalRecordType,

    // These are only strictly necessary for physiological operations (Insert, Update, Delete)
    pub file_id: u32,
    pub page_id: u32,
    pub offset: u16,
    pub length: u16,

    pub before_image: Vec<u8>,
    pub after_image: Vec<u8>,
    // Note: crc32c will be computed right before writing to disk,
    // it doesn't strictly need to be a field in the memory representation.
}

impl WalRecord {
    /// Computes the total byte size of this record when serialized to disk.
    pub fn size(&self) -> usize {
        8 + 8 + 8 + 1 + // lsn, prev_lsn, txn_id, record_type
        4 + 4 + 2 + 2 + // file_id, page_id, offset, length
        4 + self.before_image.len() + // before_image length + data
        4 + self.after_image.len() + // after_image length + data
        4 // crc32c
    }

    pub fn serialize(&self) -> Result<Vec<u8>, StorageError> {
        // Create a buffer with enough capacity based on the size method
        let mut buffer = Vec::with_capacity(self.size());

        // 1. Write the fixed sized 64 bit integers (8 bytes each)
        buffer.extend_from_slice(&self.lsn.to_le_bytes());
        buffer.extend_from_slice(&self.prev_lsn.to_le_bytes());
        buffer.extend_from_slice(&self.txn_id.to_le_bytes());

        // 2. Write the Recordtype enum as a single type
        buffer.push(self.record_type as u8);

        // 3. Write the rest of the fixed sized integers
        buffer.extend_from_slice(&self.file_id.to_le_bytes());
        buffer.extend_from_slice(&self.page_id.to_le_bytes());
        buffer.extend_from_slice(&self.offset.to_le_bytes());
        buffer.extend_from_slice(&self.length.to_le_bytes());

        // 4. write the rest of the length data
        let before_len = u32::try_from(self.before_image.len()).map_err(|_| {
            StorageError::WalFieldLengthExceeded {
                field: "before_len",
                length: self.before_image.len(),
            }
        })?;
        buffer.extend_from_slice(&before_len.to_le_bytes());
        buffer.extend_from_slice(&self.before_image);

        let after_len = u32::try_from(self.after_image.len()).map_err(|_| {
            StorageError::WalFieldLengthExceeded {
                field: "after_len",
                length: self.after_image.len(),
            }
        })?;
        buffer.extend_from_slice(&after_len.to_le_bytes());
        buffer.extend_from_slice(&self.after_image);

        // 5. Calculate crc32c over everything serialized
        let checksum = crc32c(&buffer);

        buffer.extend_from_slice(&checksum.to_le_bytes());

        Ok(buffer)
    }
    pub fn deserialize(bytes: &[u8]) -> Result<Self, StorageError> {
        // We need at least the fixed fields + 4 byte CRC to even try parsing
        // (8*3) + 1 + (4*2) + (2*2) + (4*2 for vec lengths) + 4 (crc) = 45 bytes minimum
        if bytes.len() < 45 {
            return Err(StorageError::LogRecordTooSmall);
        }

        // 1. Check the CRC32C Checksum
        // The last 4 bytes are the checksum. Everything before is the data.
        let data_len = bytes.len() - 4;
        let data_bytes = &bytes[0..data_len];
        let crc_bytes = &bytes[data_len..];

        let expected_checksum = u32::from_le_bytes(
            crc_bytes
                .try_into()
                .map_err(|_| StorageError::CorruptRecord)?,
        );

        let checksum = crc32c(data_bytes);

        if checksum != expected_checksum {
            return Err(StorageError::ChecksumMismatch);
        }

        // 2. Start reading fields using a cursor/offset tracking where we are
        fn take<'a>(
            data: &'a [u8],
            cursor: &mut usize,
            n: usize,
        ) -> Result<&'a [u8], StorageError> {
            let end = cursor.checked_add(n).ok_or(StorageError::CorruptRecord)?;
            if end > data.len() {
                return Err(StorageError::UnexpectedEof);
            }
            let slice = &data[*cursor..end];
            *cursor = end;
            Ok(slice)
        }

        fn read_u64(data: &[u8], cursor: &mut usize) -> Result<u64, StorageError> {
            let b: [u8; 8] = take(data, cursor, 8)?
                .try_into()
                .map_err(|_| StorageError::CorruptRecord)?;
            Ok(u64::from_le_bytes(b))
        }

        fn read_u32(data: &[u8], cursor: &mut usize) -> Result<u32, StorageError> {
            let b: [u8; 4] = take(data, cursor, 4)?
                .try_into()
                .map_err(|_| StorageError::CorruptRecord)?;
            Ok(u32::from_le_bytes(b))
        }

        fn read_u16(data: &[u8], cursor: &mut usize) -> Result<u16, StorageError> {
            let b: [u8; 2] = take(data, cursor, 2)?
                .try_into()
                .map_err(|_| StorageError::CorruptRecord)?;
            Ok(u16::from_le_bytes(b))
        }

        let mut cursor: usize = 0;

        let lsn = read_u64(data_bytes, &mut cursor)?;
        let prev_lsn = read_u64(data_bytes, &mut cursor)?;
        let txn_id = read_u64(data_bytes, &mut cursor)?;

        // Read WalRecordType
        let record_type = WalRecordType::try_from(take(data_bytes, &mut cursor, 1)?[0])
            .map_err(|_| StorageError::InvalidRecordType)?;

        let file_id = read_u32(data_bytes, &mut cursor)?;
        let page_id = read_u32(data_bytes, &mut cursor)?;
        let offset = read_u16(data_bytes, &mut cursor)?;
        let length = read_u16(data_bytes, &mut cursor)?;

        // 3. Read variable length vectors
        // Physiological tuple images (and even full-page images) cannot exceed PAGE_SIZE.
        const MAX_IMAGE_LEN: usize = PAGE_SIZE;

        let before_len = read_u32(data_bytes, &mut cursor)? as usize;
        if before_len > MAX_IMAGE_LEN {
            return Err(StorageError::WalFieldLengthExceeded {
                field: "before_len",
                length: before_len,
            });
        }
        let before_image = take(data_bytes, &mut cursor, before_len)?.to_vec();

        let after_len = read_u32(data_bytes, &mut cursor)? as usize;
        if after_len > MAX_IMAGE_LEN {
            return Err(StorageError::WalFieldLengthExceeded {
                field: "after_len",
                length: after_len,
            });
        }
        let after_image = take(data_bytes, &mut cursor, after_len)?.to_vec();
        // cursor += after_len; // cursor is at the end now (except for CRC which we already stripped)

        if cursor != data_bytes.len() {
            return Err(StorageError::CorruptRecord);
        }

        Ok(WalRecord {
            lsn,
            prev_lsn,
            txn_id,
            record_type,
            file_id,
            page_id,
            offset,
            length,
            before_image,
            after_image,
        })
    }

    /// Returns the total byte length of the serialized `WalRecord` at the start
    /// of `slice` or `None` if `slice` does not contain a complete framed record
    pub fn framed_len(slice: &[u8]) -> Option<usize> {
        // Minimum record size: 45 bytes of fixed fields/length + 4 bytes CRC32C = 49,
        // and we need at least 45 bytes just to read both `before_len` and `after_len`
        if slice.len() < 45 {
            return None;
        }

        let before_len = u32::from_le_bytes(slice[37..41].try_into().ok()?) as usize;
        let after_len_off = 41usize.checked_add(before_len)?;
        let after_len_end = after_len_off.checked_add(4)?;
        if after_len_end > slice.len() {
            return None;
        }

        let after_len =
            u32::from_le_bytes(slice[after_len_off..after_len_end].try_into().ok()?) as usize;
        let total = 49usize.checked_add(before_len)?.checked_add(after_len)?;
        if total > slice.len() {
            return None;
        }

        Some(total)
    }

    /// Scans `wal_bytes` from the start, deserializing complete valid records.
    /// Stops at an incomplete trailing frame. If `stop_on_corrupt` is `true`,
    /// stops on the first corrupt record (useful at startup recovery); otherwise
    /// returns the deserialization error.
    pub fn scan_records(
        wal_bytes: &[u8],
        stop_on_corrupt: bool,
    ) -> Result<Vec<WalRecord>, StorageError> {
        let mut records = Vec::new();
        let mut cursor = 0;

        while let Some(len) = Self::framed_len(&wal_bytes[cursor..]) {
            match Self::deserialize(&wal_bytes[cursor..cursor + len]) {
                Ok(rec) => {
                    records.push(rec);
                    cursor += len;
                }
                Err(_) if stop_on_corrupt => break,
                Err(e) => return Err(e),
            }
        }

        Ok(records)
    }
}
