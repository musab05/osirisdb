//! Crash recovery and checkpointing subsystem.
//!
//! Implements ARIES-style three-phase recovery ([`RecoveryManager`]) along
//! with fuzzy checkpointing ([`CheckpointManager`], [`CheckpointData`]).

pub mod checkpoint_data;
pub mod checkpoint_manager;
pub mod recovery_manager;

pub use checkpoint_data::CheckpointData;
pub use checkpoint_manager::CheckpointManager;
pub use recovery_manager::RecoveryManager;
