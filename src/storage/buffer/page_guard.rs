use crate::storage::{BufferPool, StorageError, page::HeapPage};

/// RAII guard that keeps a buffer pool frame pinned until dropped or
/// explicitly released.
pub struct PageGuard<'a> {
    buffer_pool: &'a mut BufferPool,
    frame_id: usize,
    is_dirty: bool,
    release: bool,
}

impl<'a> PageGuard<'a> {
    /// Creates a new `PageGuard` for an already-pinned `frame_id`.
    pub fn new(buffer_pool: &'a mut BufferPool, frame_id: usize) -> Self {
        Self {
            buffer_pool,
            frame_id,
            is_dirty: false,
            release: false,
        }
    }

    /// Returns the underlying frame index.
    pub fn frame_id(&self) -> usize {
        self.frame_id
    }

    /// Access page without modifying it
    pub fn page(&self) -> Result<&HeapPage, StorageError> {
        self.buffer_pool.get_page(self.frame_id)
    }

    // Access page for modification
    pub fn page_mut(&mut self) -> Result<&mut HeapPage, StorageError> {
        let page = self.buffer_pool.get_page_mut(self.frame_id)?;
        self.is_dirty = true;
        Ok(page)
    }

    /// Marks the page as modified explicitly.
    pub fn mark_dirty(&mut self) {
        self.is_dirty = true;
    }

    /// Explicitly unpins the page and propagates any [`StorageError`].
    pub fn release(mut self) -> Result<(), StorageError> {
        self.release = true;
        self.buffer_pool.unpin_page(self.frame_id, self.is_dirty)
    }
}

impl Drop for PageGuard<'_> {
    fn drop(&mut self) {
        if !self.release {
            let _ = self.buffer_pool.unpin_page(self.frame_id, self.is_dirty);
        }
    }
}
