use std::{
    collections::{HashMap, HashSet},
    format,
    fs::canonicalize,
    sync::Arc,
    vec,
};

use crate::storage::{
    buffer::page_guard::PageGuard, disk::RelationFile, error::StorageError, page::HeapPage,
    wal::wal_manager::WalManager,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameDurability {
    /// In-memory page matches durable on-disk state.
    Clean,
    /// Modified in memory; `write_page` has not succeeded yet.
    Dirty,
    /// `write_page` succeeded, awaiting `RelationFile::sync()`.
    WritePending,
}

/// A fixed-capacity in-memory cache of [`HeapPage`]s backed by one or more
/// [`RelationFile`]s.
///
/// # Why a buffer pool exists
///
/// Disk I/O is orders of magnitude slower than memory access. Without a
/// buffer pool every tuple read/write would hit disk. The buffer pool keeps
/// frequently accessed pages in memory ("frames") and only goes to disk on
/// a cache miss or when a dirty (modified) page must be evicted to free a
/// frame for a new page.
///
/// # Frames
///
/// The pool owns a fixed array of `capacity` slots called *frames*
/// (`frames: Vec<Option<HeapPage>>`). Each frame either holds a cached
/// [`HeapPage`] or is empty (`None`). Every cached page is tracked in
/// `page_table` which maps `(file_id, page_id) → frame_index` for O(1)
/// cache lookups.
///
/// # Pin / Unpin protocol
///
/// Before reading or writing a page the caller **pins** it
/// ([`pin_page`](Self::pin_page) / [`new_page`](Self::new_page)), which
/// loads it into a frame if necessary and increments the frame's
/// `pin_count`. While `pin_count > 0` the frame is *in use* and cannot
/// be evicted.
///
/// After finishing with the page the caller **unpins** it
/// ([`unpin_page`](Self::unpin_page)), decrementing the count and
/// optionally marking the frame *dirty*. Only frames with
/// `pin_count == 0` are candidates for eviction.
///
/// # Eviction — Clock-Sweep (second-chance)
///
/// When all frames are occupied and a new page must be loaded, the pool
/// runs a **Clock-Sweep** algorithm: a `clock_hand` pointer sweeps
/// circularly through the frame array. Each unpinned frame with its
/// `referenced` bit set gets a "second chance" (the bit is cleared and
/// the hand moves on). The first unpinned frame whose `referenced` bit
/// is already clear becomes the *victim*. If the victim is dirty it is
/// written back to disk before the frame is reused.
///
/// The algorithm sweeps up to `2 × capacity` iterations so every
/// unpinned frame is guaranteed to have its second chance cleared before
/// a [`StorageError::BufferPoolFull`] is returned.
///
/// # Multi-file support
///
/// Multiple [`RelationFile`]s are registered via
/// [`register_file`](Self::register_file) and share the same frame pool.
/// Pages are addressed by the composite key `(file_id, page_id)`.
/// `BufferPool` is the **only** component that should call
/// `RelationFile::read_page` / `write_page` directly — all higher layers
/// (tuple scanner, `INSERT` executor, etc.) go through the buffer pool.
pub struct BufferPool {
    /// Open [`RelationFile`]s keyed by `file_id`.
    ///
    /// All disk reads and writes go through these files. Files are
    /// registered with [`register_file`](Self::register_file) and
    /// removed with [`unregister_file`](Self::unregister_file).
    relation_files: HashMap<u32, RelationFile>,

    /// The frame array — each slot holds one cached page or is empty.
    frames: Vec<Option<HeapPage>>,

    /// Maps `(file_id, page_id) → frame_index` for O(1) cache-hit detection.
    page_table: HashMap<(u32, u32), usize>,

    /// Reverse map: `frame_index → (file_id, page_id)`.
    ///
    /// `None` when the frame is empty. Used during eviction and flush
    /// to find which page a frame is caching without scanning `page_table`.
    frame_to_page: Vec<Option<(u32, u32)>>,

    /// Number of active pinners per frame.
    ///
    /// A frame with `pin_count > 0` is in use and cannot be evicted.
    /// Incremented by `pin_page`, decremented by `unpin_page`.
    pin_count: Vec<u32>,

    /// Durability state of each frame (`Clean`, `Dirty`, or `WritePending`).
    frame_state: Vec<FrameDurability>,

    /// Reference bit per frame — set to `true` on every access
    /// ([`pin_page`](Self::pin_page) hit, [`new_page`](Self::new_page)).
    ///
    /// The Clock-Sweep eviction algorithm clears this bit as a "second
    /// chance" before selecting a frame as a victim.
    referenced: Vec<bool>,

    /// Current position of the clock hand in the circular frame array.
    ///
    /// Advances by one on every probe during [`find_or_evict`](Self::find_or_evict).
    clock_hand: usize,

    /// Maximum number of frames this pool can hold simultaneously.
    capacity: usize,

    /// Optional WAL manager used to enforce `page_lsn <= flushed_lsn`
    /// before any dirty page is written to disk.
    log_manager: Option<Arc<WalManager>>,
}

impl BufferPool {
    /// Creates an empty `BufferPool` with `capacity` frames and no registered files.
    ///
    /// All frames start empty. Register backing files with
    /// [`Self::register_file`] before calling [`Self::pin_page`] or
    /// [`Self::new_page`].
    pub fn new(capacity: usize) -> Self {
        Self {
            relation_files: HashMap::new(),
            frames: (0..capacity).map(|_| None).collect(),
            page_table: HashMap::new(),
            frame_to_page: vec![None; capacity],
            pin_count: vec![0; capacity],
            frame_state: vec![FrameDurability::Clean; capacity],
            referenced: vec![false; capacity],
            clock_hand: 0,
            capacity,
            log_manager: None,
        }
    }

    /// Creates an empty `BufferPool` with an attached [`WalManager`] for
    /// enforcing the write-ahead logging rule on eviction and flushes.
    pub fn with_wal(capacity: usize, log_manager: Arc<WalManager>) -> Self {
        let mut pool = Self::new(capacity);
        pool.log_manager = Some(log_manager);
        pool
    }

    /// Attaches a [`WalManager`] to this buffer pool so dirty-page evictions
    /// and flushes enforce `page_lsn <= flushed_lsn`.
    pub fn set_log_manager(&mut self, log_manager: Arc<WalManager>) {
        self.log_manager = Some(log_manager);
    }

    /// Pins `(file_id, page_id)` into a frame and returns the frame index.
    ///
    /// If the page is already cached (cache hit) the existing frame is
    /// reused and its `referenced` bit is set — no disk I/O occurs.
    ///
    /// If the page is not cached (cache miss) a victim frame is selected
    /// via Clock-Sweep, evicted (written to disk if dirty), and the
    /// requested page is loaded from disk and checksum-verified.
    ///
    /// The caller **must** call [`Self::unpin_page`] when done to allow
    /// the frame to be evicted in the future.
    ///
    /// # Errors
    ///
    /// - [`StorageError::UnknownFile`] if `file_id` is not registered.
    /// - [`StorageError::PageOutOfBounds`] if `page_id >= num_pages`.
    /// - [`StorageError::BufferPoolFull`] if all frames are pinned and no
    ///   victim can be found.
    /// - [`StorageError::CorruptedData`] if the page fails CRC32C checksum
    ///   verification.
    /// - [`StorageError::Io`] if the disk read or dirty-page write-back fails.
    pub fn pin_page(&mut self, file_id: u32, page_id: u32) -> Result<usize, StorageError> {
        // Cache hit: reuse the existing frame and update reference/pin state.
        if let Some(&frame_id) = self.page_table.get(&(file_id, page_id)) {
            self.referenced[frame_id] = true;
            self.pin_count[frame_id] += 1;
            return Ok(frame_id);
        }

        // Cache miss: find or evict a frame, then load and verify the page.
        let frame_id = self.find_or_evict()?;
        let heap_file = self
            .relation_files
            .get_mut(&file_id)
            .ok_or(StorageError::UnknownFile(file_id))?;

        // Load the page from disk into the chosen frame.
        let mut page = heap_file.read_page(page_id)?;

        // Verify page integrity — a failed checksum means on-disk corruption.
        // Skip verification for fresh pages (checksum == 0 means never written with checksums).
        if page.checksum() != 0 && !page.verify_checksum() {
            return Err(StorageError::CorruptedData(format!(
                "page {} failed CRC32C checksum verification",
                page_id
            )));
        }
        self.frames[frame_id] = Some(page);

        // Register in the page table and mark as pinned.
        self.page_table.insert((file_id, page_id), frame_id);
        self.frame_to_page[frame_id] = Some((file_id, page_id));
        self.referenced[frame_id] = true;
        self.pin_count[frame_id] = 1;
        self.frame_state[frame_id] = FrameDurability::Clean;

        Ok(frame_id)
    }

    /// Allocates a new page on disk, pins it into a frame, and returns
    /// `(page_id, frame_id)`.
    ///
    /// Use this when inserting into a table and the current last page is
    /// full — it extends the heap file with a fresh empty page.
    ///
    /// The caller **must** call [`Self::unpin_page`] when done.
    ///
    /// # Errors
    ///
    /// - [`StorageError::BufferPoolFull`] if all frames are pinned.
    /// - [`StorageError::Io`] if the page cannot be written to disk.
    pub fn new_page(&mut self, file_id: u32) -> Result<(u32, usize), StorageError> {
        // Find frame first
        let frame_id = self.find_or_evict()?;

        // Allocate the page on disk first so `num_pages` is up to date
        // before `pin_page` checks bounds.
        let heap_file = self
            .relation_files
            .get_mut(&file_id)
            .ok_or(StorageError::UnknownFile(file_id))?;

        let page_id = heap_file.allocate_page()?;
        let page = heap_file.read_page(page_id)?;

        self.frames[frame_id] = Some(page);
        self.page_table.insert((file_id, page_id), frame_id);
        self.frame_to_page[frame_id] = Some((file_id, page_id));
        self.referenced[frame_id] = true;
        self.pin_count[frame_id] = 1;
        self.frame_state[frame_id] = FrameDurability::Clean;

        Ok((page_id, frame_id))
    }

    /// Returns a shared reference to the page stored in `frame_id`.
    ///
    /// # Errors
    ///
    /// - [`StorageError::InvalidFrameId`] if `frame_id >= capacity`.
    /// - [`StorageError::EmptyFrame`] if the frame is empty (page not pinned).
    pub fn get_page(&self, frame_id: usize) -> Result<&HeapPage, StorageError> {
        self.frames
            .get(frame_id)
            .ok_or(StorageError::InvalidFrameId {
                frame_id,
                capacity: self.capacity,
            })?
            .as_ref()
            .ok_or(StorageError::EmptyFrame(frame_id))
    }

    /// Returns a mutable reference to the page stored in `frame_id` and
    /// marks the frame as dirty.
    ///
    /// The dirty flag ensures the modified page is written back to disk
    /// before the frame is evicted, even if the caller forgets to pass
    /// `dirty: true` to [`Self::unpin_page`].
    ///
    /// # Errors
    ///
    /// - [`StorageError::InvalidFrameId`] if `frame_id >= capacity`.
    /// - [`StorageError::EmptyFrame`] if the frame is empty (page not pinned).
    pub fn get_page_mut(&mut self, frame_id: usize) -> Result<&mut HeapPage, StorageError> {
        let page = self
            .frames
            .get_mut(frame_id)
            .ok_or(StorageError::InvalidFrameId {
                frame_id,
                capacity: self.capacity,
            })?
            .as_mut()
            .ok_or(StorageError::EmptyFrame(frame_id))?;

        // Mark dirty only after confirming the frame is valid and non-empty.
        self.frame_state[frame_id] = FrameDurability::Dirty;
        Ok(page)
    }

    /// Decrements the pin count of `frame_id`.
    ///
    /// If `dirty` is `true`, also marks the frame dirty so the page will
    /// be written back to disk before eviction. (Note: `get_page_mut`
    /// already sets the dirty flag automatically — passing `dirty: true`
    /// here is only strictly necessary if the caller obtained a mutable
    /// reference by other means.)
    ///
    /// # Errors
    ///
    /// - [`StorageError::InvalidFrameId`] if `frame_id >= capacity`.
    /// - [`StorageError::FrameNotPinned`] if `pin_count` is already 0.
    pub fn unpin_page(&mut self, frame_id: usize, dirty: bool) -> Result<(), StorageError> {
        let pin = self
            .pin_count
            .get_mut(frame_id)
            .ok_or(StorageError::InvalidFrameId {
                frame_id,
                capacity: self.capacity,
            })?;

        if *pin == 0 {
            return Err(StorageError::FrameNotPinned(frame_id));
        }

        *pin -= 1;
        if dirty {
            self.frame_state[frame_id] = FrameDurability::Dirty;
        }

        Ok(())
    }

    /// Writes all non-clean frames back to disk and syncs their backing files.
    ///
    /// Call this before shutting down, or at a checkpoint, to ensure no
    /// modified pages are lost. Does not evict or unpin any frames.
    ///
    /// # Errors
    ///
    /// Returns the last [`StorageError`] encountered if any WAL flush, page
    /// write, or file sync fails. Frames whose write or sync failed remain
    /// `Dirty` or `WritePending` so a subsequent flush can retry them.
    pub fn flush_all(&mut self, log_manager: Option<&WalManager>) -> Result<(), StorageError> {
        self.flush_matching(None, log_manager)
    }

    /// Returns the number of frames currently holding a cached page.
    pub fn cached_page_count(&self) -> usize {
        self.frames.iter().filter(|f| f.is_some()).count()
    }

    /// Finds a free frame or evicts an existing one to make room.
    ///
    /// Strategy:
    /// 1. An empty frame (`frames[i].is_none()`) — no eviction needed.
    /// 2. **Clock-Sweep**: the `clock_hand` sweeps circularly across
    ///    frames (up to `2 × capacity` probes). Unpinned frames with
    ///    their `referenced` bit set get a second chance (bit cleared);
    ///    the first unpinned frame with a clear bit becomes the victim.
    ///
    /// Returns [`StorageError::BufferPoolFull`] if every frame is pinned.
    fn find_or_evict(&mut self) -> Result<usize, StorageError> {
        // 1. Prefer an empty frame
        if let Some(frame_id) = self.frames.iter().position(|f| f.is_none()) {
            return Ok(frame_id);
        }

        // 2. Perform Clock-Sweep algorithm across frames
        // We sweep up to 2 * capacity iterations to ensure every unpinned
        // frame has its second chance cleared before selection.
        for _ in 0..(2 * self.capacity) {
            let frame_id = self.clock_hand;
            self.clock_hand = (self.clock_hand + 1) % self.capacity;

            if self.pin_count[frame_id] == 0 {
                if self.referenced[frame_id] {
                    // Give second chance and clear bit
                    self.referenced[frame_id] = false;
                } else {
                    // Victim found!
                    self.evict(frame_id)?;
                    return Ok(frame_id); // Return the evicted frame index to caller
                }
            }
        }

        // All frames are pinned
        Err(StorageError::BufferPoolFull)
    }

    /// Enforces the WAL rule (`page_lsn <= flushed_lsn`) before writing a dirty page.
    fn enforce_wal(page: &HeapPage, log_manager: Option<&WalManager>) -> Result<(), StorageError> {
        if let Some(lm) = log_manager {
            if page.page_lsn() > lm.get_flushed_lsn() {
                lm.flush()?;
            }
        }
        Ok(())
    }

    /// Evicts the page currently in `frame_id`.
    ///
    /// If the frame is dirty the page is written back to disk first.
    /// After eviction the frame is empty and removed from `page_table`.
    ///
    /// # Precondition
    ///
    /// `pin_count[frame_id]` must be 0. This is enforced by
    /// [`Self::find_or_evict`] before calling here.
    fn evict(&mut self, frame_id: usize) -> Result<(), StorageError> {
        if frame_id >= self.capacity {
            return Err(StorageError::InvalidFrameId {
                frame_id,
                capacity: self.capacity,
            });
        }

        let (file_id, page_id) = self
            .frame_to_page
            .get(frame_id)
            .copied()
            .flatten()
            .ok_or(StorageError::EmptyFrame(frame_id))?;

        if self.frame_state[frame_id] != FrameDurability::Clean {
            if let Some(page) = &mut self.frames[frame_id] {
                Self::enforce_wal(page, self.log_manager.as_deref())?;
                let heap_file = self
                    .relation_files
                    .get_mut(&file_id)
                    .ok_or(StorageError::UnknownFile(file_id))?;

                if self.frame_state[frame_id] == FrameDurability::Dirty {
                    page.compute_checksum();
                    heap_file.write_page(page_id, page)?;
                    self.frame_state[frame_id] = FrameDurability::WritePending;
                }

                heap_file.sync()?;
            }
        }

        // Remove this frame's page_id from the page table.
        self.page_table.remove(&(file_id, page_id));

        // Clear the frame.
        self.frames[frame_id] = None;
        self.frame_state[frame_id] = FrameDurability::Clean;
        self.pin_count[frame_id] = 0;
        self.referenced[frame_id] = false;
        self.frame_to_page[frame_id] = None;

        Ok(())
    }

    /// Returns the number of pages currently stored in the heap file
    /// identified by `file_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::UnknownFile`] if `file_id` has not been
    /// registered with [`register_file`](Self::register_file).
    pub fn num_pages(&self, file_id: u32) -> Result<u32, StorageError> {
        self.relation_files
            .get(&file_id)
            .map(|hf| hf.num_pages)
            .ok_or(StorageError::UnknownFile(file_id))
    }

    /// Returns mutable references to two distinct frames simultaneously.
    ///
    /// Both frames are marked dirty. This is used by page-split
    /// operations (e.g. B-tree node splits) where two pages must be
    /// modified atomically within a single critical section.
    ///
    /// # Errors
    ///
    /// - [`StorageError::AliasedFrames`] if `frame_a == frame_b`.
    /// - [`StorageError::InvalidFrameId`] if either frame index is `>= capacity`.
    /// - [`StorageError::EmptyFrame`] if either frame is empty (not pinned).
    pub fn get_two_pages_mut(
        &mut self,
        frame_a: usize,
        frame_b: usize,
    ) -> Result<(&mut HeapPage, &mut HeapPage), StorageError> {
        if frame_a == frame_b {
            return Err(StorageError::AliasedFrames(frame_a));
        }
        if frame_a >= self.capacity {
            return Err(StorageError::InvalidFrameId {
                frame_id: frame_a,
                capacity: self.capacity,
            });
        }
        if frame_b >= self.capacity {
            return Err(StorageError::InvalidFrameId {
                frame_id: frame_b,
                capacity: self.capacity,
            });
        }

        let (slot_a, slot_b) = if frame_a < frame_b {
            let (left, right) = self.frames.split_at_mut(frame_b);
            (&mut left[frame_a], &mut right[0])
        } else {
            let (left, right) = self.frames.split_at_mut(frame_a);
            (&mut right[0], &mut left[frame_b])
        };

        let ref_a = slot_a.as_mut().ok_or(StorageError::EmptyFrame(frame_a))?;
        let ref_b = slot_b.as_mut().ok_or(StorageError::EmptyFrame(frame_b))?;

        // Mark dirty only after confirming both frames are valid and non-empty.
        self.frame_state[frame_a] = FrameDurability::Dirty;
        self.frame_state[frame_b] = FrameDurability::Dirty;

        Ok((ref_a, ref_b))
    }

    /// Registers an already-opened RelationFile under `file_id`.
    ///
    /// Registration rules:
    /// - If the ID does not exist, register the file.
    /// - If the ID refers to the same physical file, keep the existing
    ///   registration and discard the newly supplied handle.
    /// - If the ID refers to a different physical file, return an error.
    ///
    /// A registered RelationFile is never silently replaced.
    pub fn register_file(
        &mut self,
        file_id: u32,
        heap_file: RelationFile,
    ) -> Result<(), StorageError> {
        let new_path =
            canonicalize(heap_file.path()).map_err(|e| StorageError::io(heap_file.path(), e))?;

        if let Some(existing_file) = self.relation_files.get(&file_id) {
            let existing_path = canonicalize(existing_file.path())
                .map_err(|e| StorageError::io(existing_file.path(), e))?;

            if existing_path == new_path {
                // Already registered to the same physical file.
                // Keep the original RelationFile handle.
                return Ok(());
            }

            return Err(StorageError::FileIdConflict {
                file_id,
                existing_path,
                new_path,
            });
        }

        // ID is not registered. Safe to insert.
        self.relation_files.insert(file_id, heap_file);

        Ok(())
    }

    /// Re-maps all internal state that referenced `old_id` to `new_id`.
    /// Use this when a `TableHeap` (which registers its file as `0`) is
    /// later assigned its "real" registry ID via `set_file_id`.
    pub fn rename_file_id(&mut self, old_id: u32, new_id: u32) {
        if old_id == new_id {
            return;
        }
        // Move the RelationFile entry
        if let Some(hf) = self.relation_files.remove(&old_id) {
            self.relation_files.insert(new_id, hf);
        }
        // Re-key every page_table entry for old_id
        let old_keys: Vec<(u32, u32)> = self
            .page_table
            .keys()
            .filter(|(fid, _)| *fid == old_id)
            .copied()
            .collect();
        for (_, page_id) in old_keys {
            if let Some(frame) = self.page_table.remove(&(old_id, page_id)) {
                self.page_table.insert((new_id, page_id), frame);
                if let Some(slot) = self.frame_to_page[frame].as_mut() {
                    slot.0 = new_id;
                }
            }
        }
    }

    /// Removes a file from the pool — flushes its dirty pages first.
    /// Call when a table/index is dropped or closed.
    pub fn unregister_file(
        &mut self,
        file_id: u32,
        log_manager: Option<&WalManager>,
    ) -> Result<(), StorageError> {
        if !self.relation_files.contains_key(&file_id) {
            return Err(StorageError::UnknownFile(file_id));
        }

        // Reject if any page for file_id is pinned
        let pinned_pages = (0..self.capacity)
            .filter(|&frame_id| {
                matches!(self.frame_to_page[frame_id], Some((fid, _)) if fid == file_id)
                    && self.pin_count[frame_id] > 0
            })
            .count();

        if pinned_pages > 0 {
            return Err(StorageError::FileStillPinned {
                file_id,
                pinned_pages,
            });
        }

        // Flush dirty pages with WAL enforcement and sync
        self.flush_file(file_id, log_manager)?;

        // Remove from page_table and clear every frame belonging to file_id.
        for frame_id in 0..self.capacity {
            if let Some((fid, page_id)) = self.frame_to_page[frame_id] {
                if fid == file_id {
                    self.page_table.remove(&(fid, page_id));
                    self.frames[frame_id] = None;
                    self.frame_to_page[frame_id] = None;
                    self.frame_state[frame_id] = FrameDurability::Clean;
                    self.pin_count[frame_id] = 0;
                    self.referenced[frame_id] = false;
                }
            }
        }

        // Remove the RelationFile registration.
        self.relation_files.remove(&file_id);
        Ok(())
    }

    /// Writes all non-clean frames belonging to `file_id` back to disk and
    /// syncs the file. Frames belonging to other files are left untouched.
    ///
    /// Enforces the WAL write-ahead rule (`page_lsn <= flushed_lsn`) using
    /// `log_manager` or the pool's attached WAL manager.
    pub fn flush_file(
        &mut self,
        file_id: u32,
        log_manager: Option<&WalManager>,
    ) -> Result<(), StorageError> {
        self.flush_matching(Some(file_id), log_manager)
    }

    /// Shared two-phase flush implementation for [`Self::flush_all`] and
    /// [`Self::flush_file`]. Transitions `Dirty` frames to `WritePending`
    /// after `write_page`, and promotes them to `Clean` only after `sync`.
    fn flush_matching(
        &mut self,
        target_file_id: Option<u32>,
        log_manager: Option<&WalManager>,
    ) -> Result<(), StorageError> {
        let mut last_err: Option<StorageError> = None;
        let mut files_to_sync: HashSet<u32> = HashSet::new();
        let effective_lm = log_manager.or(self.log_manager.as_deref());

        for frame_id in 0..self.capacity {
            let state = self.frame_state[frame_id];
            if state == FrameDurability::Clean {
                continue;
            }
            let Some((file_id, page_id)) = self.frame_to_page[frame_id] else {
                continue;
            };
            if let Some(target) = target_file_id {
                if file_id != target {
                    continue;
                }
            }

            if state == FrameDurability::WritePending {
                files_to_sync.insert(file_id);
                continue;
            }

            if let Some(page) = &self.frames[frame_id] {
                if let Err(e) = Self::enforce_wal(page, effective_lm) {
                    last_err = Some(e);
                    continue;
                }
            }

            let write_result = {
                let page = self.frames[frame_id].as_mut().expect("frame not found");
                page.compute_checksum();
                match self.relation_files.get_mut(&file_id) {
                    Some(heap_file) => heap_file.write_page(page_id, page),
                    None => Err(StorageError::UnknownFile(file_id)),
                }
            };

            match write_result {
                Ok(_) => {
                    self.frame_state[frame_id] = FrameDurability::WritePending;
                    files_to_sync.insert(file_id);
                }
                Err(e) => last_err = Some(e),
            }
        }

        for file_id in files_to_sync {
            match self.relation_files.get_mut(&file_id) {
                Some(heap_file) => match heap_file.sync() {
                    Ok(_) => {
                        for frame_id in 0..self.capacity {
                            if self.frame_state[frame_id] == FrameDurability::WritePending
                                && matches!(self.frame_to_page[frame_id], Some((fid, _)) if fid == file_id)
                            {
                                self.frame_state[frame_id] = FrameDurability::Clean;
                            }
                        }
                    }
                    Err(e) => last_err = Some(e),
                },
                None => last_err = Some(StorageError::UnknownFile(file_id)),
            }
        }

        match last_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Returns a list of (file_id, page_id) for every frame currently marked dirty.
    /// Used by CheckpointManager to capture the Dirty Page Table.
    pub fn get_dirty_pages(&self) -> Vec<(u32, u32)> {
        let mut result: Vec<(u32, u32)> = Vec::new();
        for frame_id in 0..self.capacity {
            if self.frame_state[frame_id] != FrameDurability::Clean {
                if let Some((file_id, page_id)) = self.frame_to_page[frame_id] {
                    result.push((file_id, page_id));
                }
            }
        }

        result
    }

    pub fn shutdown(&mut self, log_manager: &WalManager) -> Result<(), StorageError> {
        log_manager.flush()?;
        self.flush_all(Some(log_manager))
    }

    pub fn pin_page_guard(
        &mut self,
        file_id: u32,
        page_id: u32,
    ) -> Result<PageGuard<'_>, StorageError> {
        let frame_id = self.pin_page(file_id, page_id)?;
        Ok(PageGuard::new(self, frame_id))
    }

    pub fn new_page_guard(&mut self, file_id: u32) -> Result<(u32, PageGuard<'_>), StorageError> {
        let (page_id, frame_id) = self.new_page(file_id)?;
        Ok((page_id, PageGuard::new(self, frame_id)))
    }
}

impl Drop for BufferPool {
    fn drop(&mut self) {
        let dirty_count = self
            .frame_state
            .iter()
            .filter(|&&d| d != FrameDurability::Clean)
            .count();
        if dirty_count > 0 {
            eprintln!(
                "WARNING: BufferPool dropped with {} dirty frame(s) still unflushed; \
                 call flush_all() or shutdown() before dropping.",
                dirty_count
            );
        }
    }
}
