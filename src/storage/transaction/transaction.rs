use crate::storage::transaction::lock::lock_resource::LockResource;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionState {
    Active,
    Committed,
    Aborted,
}

/// Sentinel transaction ID for WAL records and tuples written without an
/// active [`Transaction`] object (e.g. checkpoints, bootstrap/frozen tuples,
/// or non-transactional `TableHeap` writes with `txn = None`).
///
/// - Treated as `Committed` in [`TransactionStatusStore`].
/// - Replayed during ARIES `redo` for physical durability.
/// - Never added to the Active Transaction Table (`att`) or rolled back in `undo`.
pub const NO_TXN_ID: u64 = 0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transaction {
    /// Unique monotonically increasing transaction ID.
    pub txn_id: u64,

    /// Current transaction state (Active, Committed, Aborted).
    pub status: TransactionState,

    /// The LSN of the most recent log record written by this transaction.
    /// This forms the backward link (prev_lsn) for undo.
    pub last_lsn: u64,

    /// List of resources currently locked by this transaction.
    ///
    /// Populated on successful lock acquisition by `LockManager::acquire` and drained
    /// on transaction completion by `LockManager::release_all` for $O(|\text{held}|)$ lock cleanup.
    pub held_locks: Vec<LockResource>,
}

impl Transaction {
    pub fn new(txn_id: u64) -> Self {
        Self {
            txn_id,
            status: TransactionState::Active,
            last_lsn: 0,
            held_locks: Vec::new(),
        }
    }
}
