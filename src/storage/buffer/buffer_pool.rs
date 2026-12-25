use std::{
    collections::{HashMap, HashSet},
    format,
    fs::canonicalize,
    vec,
};

use crate::storage::{
    disk::RelationFile, error::StorageError, page::TablePage, wal::wal_manager::LogManager,
};

/// A fixed-capacity in-memory cache of [`TablePage`]s backed by one or more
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
/// (`frames: Vec<Option<TablePage>>`). Each frame either holds a cached
/// [`TablePage`] or is empty (`None`). Every cached page is tracked in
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
    frames: Vec<Option<TablePage>>,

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

    /// Whether the page in each frame has been modified since it was
    /// loaded from disk.
    ///
    /// Set to `true` by `get_page_mut` and by `unpin_page(dirty: true)`.
    /// Cleared to `false` after the page is written back to disk.
    dirty_flag: Vec<bool>,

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
            dirty_flag: vec![false; capacity],
            referenced: vec![false; capacity],
            clock_hand: 0,
            capacity,
        }
    }

    // ─────────────────────────────────────────────────────────────────
    // Public API
    // ─────────────────────────────────────────────────────────────────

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
        // ── Cache hit ────────────────────────────────────────────────
        // The page is already in a frame — just bump its pin count and
        // update the LRU timestamp; no disk access needed.
        if let Some(&frame_id) = self.page_table.get(&(file_id, page_id)) {
            self.referenced[frame_id] = true;
            self.pin_count[frame_id] += 1;
            return Ok(frame_id);
        }

        // ── Cache miss ───────────────────────────────────────────────
        // Find a frame to load the page into.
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
        self.dirty_flag[frame_id] = false;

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
        self.dirty_flag[frame_id] = false;

        Ok((page_id, frame_id))
    }

    /// Returns a shared reference to the page stored in `frame_id`.
    ///
    /// # Panics
    ///
    /// Panics if `frame_id` is out of range or the frame is empty (i.e.
    /// the caller forgot to pin the page first).
    pub fn get_page(&self, frame_id: usize) -> &TablePage {
        self.frames[frame_id]
            .as_ref()
            .expect("frame is empty — did you forget to pin the page?")
    }

    /// Returns a mutable reference to the page stored in `frame_id` and
    /// marks the frame as dirty.
    ///
    /// The dirty flag ensures the modified page is written back to disk
    /// before the frame is evicted, even if the caller forgets to pass
    /// `dirty: true` to [`Self::unpin_page`].
    ///
    /// # Panics
    ///
    /// Panics if `frame_id` is out of range or the frame is empty.
    pub fn get_page_mut(&mut self, frame_id: usize) -> &mut TablePage {
        // Mark dirty immediately — the caller is about to modify the page.
        self.dirty_flag[frame_id] = true;
        self.frames[frame_id]
            .as_mut()
            .expect("frame is empty — did you forget to pin the page?")
    }

    /// Decrements the pin count of `frame_id`.
    ///
    /// If `dirty` is `true`, also marks the frame dirty so the page will
    /// be written back to disk before eviction. (Note: `get_page_mut`
    /// already sets the dirty flag automatically — passing `dirty: true`
    /// here is only strictly necessary if the caller obtained a mutable
    /// reference by other means.)
    ///
    /// # Panics
    ///
    /// Panics if `frame_id` is out of range or the pin count is already 0
    /// (double-unpin indicates a caller bug).
    pub fn unpin_page(&mut self, frame_id: usize, dirty: bool) {
        assert!(
            self.pin_count[frame_id] > 0,
            "unpin_page called on frame {} with pin_count == 0 (double unpin?)",
            frame_id
        );
        self.pin_count[frame_id] -= 1;
        if dirty {
            self.dirty_flag[frame_id] = true;
        }
    }

    /// Writes all dirty frames back to disk.
    ///
    /// Call this before shutting down, or at a checkpoint, to ensure no
    /// modified pages are lost. Does not evict or unpin any frames.
    ///
    /// # Errors
    ///
    /// Returns [`StorageError::Io`] if any write fails. Remaining dirty
    /// frames are still flushed even after an error (best-effort).
    pub fn flush_all(&mut self, log_manager: Option<&LogManager>) -> Result<(), StorageError> {
        let mut last_err: Option<StorageError> = None;
        let mut files_written: HashSet<u32> = HashSet::new();

        for frame_id in 0..self.capacity {
            if !self.dirty_flag[frame_id] {
                continue;
            }
            let Some((file_id, page_id)) = self.frame_to_page[frame_id] else {
                continue;
            };

            if let Some(page) = &self.frames[frame_id] {
                if let Some(lm) = log_manager {
                    if page.page_lsn() > lm.get_flushed_lsn() {
                        if let Err(e) = lm.flush() {
                            last_err = Some(e);
                            continue;
                        }
                    }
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
                    self.dirty_flag[frame_id] = false;
                    files_written.insert(file_id);
                }
                Err(e) => last_err = Some(e),
            }
        }

        if last_err.is_none() {
            for file_id in files_written {
                if let Some(heap_file) = self.relation_files.get_mut(&file_id) {
                    heap_file.sync()?;
                }
            }
        }

        match last_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Returns the number of frames currently holding a cached page.
    pub fn cached_page_count(&self) -> usize {
        self.frames.iter().filter(|f| f.is_some()).count()
    }

    // ─────────────────────────────────────────────────────────────────
    // Internal helpers
    // ─────────────────────────────────────────────────────────────────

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
        let (file_id, page_id) = self.frame_to_page[frame_id].expect("frame not found");

        if self.dirty_flag[frame_id] {
            // Write the dirty page back to disk before discarding it.
            if let Some(page) = &mut self.frames[frame_id] {
                let heap_file = self
                    .relation_files
                    .get_mut(&file_id)
                    .expect("file not registered");

                page.compute_checksum();
                heap_file.write_page(page_id, page)?;
            }
        }

        // Remove this frame's page_id from the page table.
        self.page_table.remove(&(file_id, page_id));

        // Clear the frame.
        self.frames[frame_id] = None;
        self.dirty_flag[frame_id] = false;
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
    /// # Safety note
    ///
    /// Uses `unsafe` pointer arithmetic to work around Rust's
    /// borrow-checker limitation on disjoint `Vec` element borrows.
    /// Safety is guaranteed by the `assert!(frame_a != frame_b)` check.
    ///
    /// # Panics
    ///
    /// - Panics if `frame_a == frame_b` (aliasing violation).
    /// - Panics if either frame is empty (not pinned).
    pub fn get_two_pages_mut(
        &mut self,
        frame_a: usize,
        frame_b: usize,
    ) -> (&mut TablePage, &mut TablePage) {
        // Enforce distinct frames to protect aliasing invariants
        assert!(
            frame_a != frame_b,
            "Cannot mutably borrow the same frame twice"
        );

        // Safely obtain disjoint mutable references using pointer slicing
        let frame_ptr = self.frames.as_mut_ptr();

        // Mark dirty immediately — the caller is about to modify the pages.
        self.dirty_flag[frame_a] = true;
        self.dirty_flag[frame_b] = true;

        unsafe {
            let ref_a = (&mut *frame_ptr.add(frame_a))
                .as_mut()
                .expect("frame_a is empty — did you forget to pin the page?");
            let ref_b = (&mut *frame_ptr.add(frame_b))
                .as_mut()
                .expect("frame_b is empty — did you forget to pin the page?");
            (ref_a, ref_b)
        }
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
        log_manager: Option<&LogManager>,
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
                    self.dirty_flag[frame_id] = false;
                    self.pin_count[frame_id] = 0;
                    self.referenced[frame_id] = false;
                }
            }
        }

        // Remove the RelationFile registration.
        self.relation_files.remove(&file_id);
        Ok(())
    }

    /// Writes all dirty frames belonging to `file_id` back to disk and
    /// syncs the file. Frames belonging to other files are left untouched.
    ///
    /// If `log_manager` is provided, enforces the WAL write-ahead rule
    /// before writing each dirty page (`page_lsn <= flushed_lsn`).
    ///
    /// Call this when closing a table/index, or as a periodic per-file
    /// flush instead of flushing the entire shared pool.
    pub fn flush_file(
        &mut self,
        file_id: u32,
        log_manager: Option<&LogManager>,
    ) -> Result<(), StorageError> {
        let mut last_err: Option<StorageError> = None;
        let mut any_written = false;

        for frame_id in 0..self.capacity {
            // Only touch frames that (a) hold a page and (b) belong to this file.
            let matches = match self.frame_to_page[frame_id] {
                Some((fid, _)) if fid == file_id => true,
                _ => false,
            };

            if !matches || !self.dirty_flag[frame_id] {
                continue;
            }

            let (_, page_id) = self.frame_to_page[frame_id].expect("checked above");

            // Enforce the WAL rule before the real write, same as evict()/flush_all().
            if let Some(page) = &self.frames[frame_id] {
                if let Some(lm) = log_manager {
                    if page.page_lsn() > lm.get_flushed_lsn() {
                        if let Err(e) = lm.flush() {
                            last_err = Some(e);
                            continue; // don't write this page if its WAL cover isn't durable
                        }
                    }
                }
            }

            // Compute checksum, then write via the CORRECT file ( not a single shared heap_file)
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
                    self.dirty_flag[frame_id] = false;
                    any_written = true;
                }
                Err(e) => last_err = Some(e),
            }
        }

        // Only checkpoint (truncate WAL) if nothing failed — a failed write
        // means the WAL is still the only durable record of that page.
        if last_err.is_none() && any_written {
            if let Some(heap_file) = self.relation_files.get_mut(&file_id) {
                heap_file.sync()?;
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
            if self.dirty_flag[frame_id] {
                if let Some((file_id, page_id)) = self.frame_to_page[frame_id] {
                    result.push((file_id, page_id));
                }
            }
        }

        result
    }
}

impl Drop for BufferPool {
    fn drop(&mut self) {
        // Flush all dirty pages to the heap file on disk before dropping
        let _ = self.flush_all(None);
    }
}
