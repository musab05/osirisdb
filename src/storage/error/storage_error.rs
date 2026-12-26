use std::{path::PathBuf, write};

/// Errors that can occur during storage operations.
///
/// All variants carry enough context for the caller to produce
/// a useful error message without the storage layer needing to
/// know about the interner or symbol resolution.
#[derive(Debug, Clone, PartialEq)]
pub enum StorageError {
    /// A directory that was expected to already exist was not found.
    DirectoryNotFound(PathBuf),

    /// A directory already exists where we tried to create one.
    ///
    /// This should not happen in normal operation since the binder
    /// checks existence first — indicates a race condition or
    /// manual filesystem interference.
    DirectoryAlreadyExists(PathBuf),

    /// A filesystem operation failed.
    ///
    /// Carries the path that was being operated on and the
    /// OS-level error description.
    Io { path: PathBuf, reason: String },

    /// A page read/write was attempted with a page_id that does not exist.
    PageOutOfBounds { page_id: u32, num_pages: u32 },

    /// All buffer pool frames are pinned — no victim can be evicted.
    ///
    /// Caller must unpin at least one frame before requesting another page.
    BufferPoolFull,

    /// A value's type did not match the column's declared type,
    /// or the column count did not match the schema.
    TupleError(String),

    /// Duplicate key check
    DuplicateKey,

    /// index check
    IndexNotInitialized,

    /// Data or page layout corruption encountered.
    CorruptedData(String),

    /// A WAL logging or recovery error occurred.
    WalError(String),

    /// A thread panicked while holding a mutex lock.
    LockPoisoned(String),

    /// log records error
    LogRecordTooSmall,

    /// Checksum verification failed
    ChecksumMismatch,

    /// Invalid log record type
    InvalidRecordType,

    /// Unknown File
    UnknownFile(u32),

    /// Lock could not be aquired immediately (NOWAIT policy)
    LockConflict { resource: String },

    /// No more file IDs are available in the registry.
    FileIdExhausted,

    /// A file ID is already registered to a different physical file.
    FileIdConflict {
        file_id: u32,
        existing_path: PathBuf,
        new_path: PathBuf,
    },

    /// A file cannot be unregistered because some of its pages are pinned.
    FileStillPinned { file_id: u32, pinned_pages: usize },

    /// A WAL record field length exceeds the maximum representable size.
    WalFieldLengthExceeded { field: &'static str, length: usize },

    /// A WAL log record contains invalid or inconsistent data.
    CorruptRecord,

    /// Unexpected end of data while reading a WAL record.
    UnexpectedEof,

    /// A buffer pool frame index was out of bounds.
    InvalidFrameId { frame_id: usize, capacity: usize },

    /// A buffer pool frame was accessed while empty (not pinned).
    EmptyFrame(usize),

    /// An unpin was attempted on a frame whose pin count is already zero.
    FrameNotPinned(usize),

    /// Two distinct frame IDs were required, but the same frame ID was passed twice.
    AliasedFrames(usize),
}

impl StorageError {
    /// Wraps a `std::io::Error` with the path that caused it.
    pub(crate) fn io(path: impl Into<PathBuf>, e: std::io::Error) -> Self {
        StorageError::Io {
            path: path.into(),
            reason: e.to_string(),
        }
    }
}

impl std::fmt::Display for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StorageError::DirectoryNotFound(p) => {
                write!(f, "directory not found: {}", p.display())
            }
            StorageError::DirectoryAlreadyExists(p) => {
                write!(f, "directory already exists: {}", p.display())
            }
            StorageError::Io { path, reason } => {
                write!(f, "I/O error at {}: {}", path.display(), reason)
            }
            StorageError::PageOutOfBounds { page_id, num_pages } => {
                write!(
                    f,
                    "page {} out of bounds (file has {} pages)",
                    page_id, num_pages
                )
            }
            StorageError::BufferPoolFull => {
                write!(f, "buffer pool is full: all frames are pinned")
            }
            StorageError::TupleError(msg) => {
                write!(f, "tuple error: {}", msg)
            }
            StorageError::DuplicateKey => {
                write!(f, "duplicate key violates unique constraint")
            }
            StorageError::IndexNotInitialized => {
                write!(f, "index has no pages yet")
            }
            StorageError::CorruptedData(msg) => {
                write!(f, "corrupted data: {}", msg)
            }
            StorageError::WalError(msg) => {
                write!(f, "WAL error: {}", msg)
            }
            StorageError::LockPoisoned(msg) => {
                write!(f, "lock poisoned: {}", msg)
            }
            StorageError::LogRecordTooSmall => {
                write!(f, "Record size is small")
            }
            StorageError::ChecksumMismatch => {
                write!(f, "checksum mismatch in log record")
            }
            StorageError::InvalidRecordType => {
                write!(f, "invalid record type encountered")
            }
            StorageError::UnknownFile(file_id) => {
                write!(f, "Unknown file provided {file_id}")
            }
            StorageError::LockConflict { resource } => {
                write!(
                    f,
                    "could not obtain lock on row ({}); lock not available",
                    resource
                )
            }
            StorageError::FileIdExhausted => {
                write!(f, "file registry exhausted: no more file IDs available")
            }
            StorageError::FileIdConflict {
                file_id,
                existing_path,
                new_path,
            } => {
                write!(
                    f,
                    "file ID {} is already registered to '{}', cannot register '{}'",
                    file_id,
                    existing_path.display(),
                    new_path.display()
                )
            }

            StorageError::FileStillPinned {
                file_id,
                pinned_pages,
            } => {
                write!(
                    f,
                    "cannot unregister file {}: {} page(s) are still pinned",
                    file_id, pinned_pages
                )
            }
            StorageError::WalFieldLengthExceeded { field, length } => {
                write!(
                    f,
                    "WAL serialization error: field '{}' length ({}) exceeds the maximum supported size ({})",
                    field,
                    length,
                    u32::MAX
                )
            }
            StorageError::CorruptRecord => {
                write!(f, "corrupted WAL record")
            }
            StorageError::UnexpectedEof => {
                write!(f, "unexpected end of file while reading WAL record")
            }
            StorageError::InvalidFrameId { frame_id, capacity } => {
                write!(
                    f,
                    "invalid buffer pool frame ID {} (capacity is {})",
                    frame_id, capacity
                )
            }
            StorageError::EmptyFrame(frame_id) => {
                write!(
                    f,
                    "buffer pool frame {} is empty (page not pinned)",
                    frame_id
                )
            }
            StorageError::FrameNotPinned(frame_id) => {
                write!(
                    f,
                    "buffer pool frame {} is not pinned (pin_count is already 0)",
                    frame_id
                )
            }
            StorageError::AliasedFrames(frame_id) => {
                write!(
                    f,
                    "cannot mutably borrow the same buffer pool frame {} twice",
                    frame_id
                )
            }
        }
    }
}

impl std::error::Error for StorageError {}
