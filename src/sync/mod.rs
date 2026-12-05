//! Portable file-sync engine.
//!
//! A local disk→USB sync engine that replaces the external `rsync` dependency.
//! It is pure Rust (no C, no unsafe) so it cross-compiles to Linux, macOS,
//! Windows and Android/Termux. See `design_sync_engine.md` for the full design.
//!
//! Layering (lower layers never depend on upper ones):
//!
//! * `error`, `progress` — transverse types
//! * `tree` — recursive scan + indexing
//! * `compare` — change detection
//! * `copy`, `link`, `symlink`, `meta`, `durability` — single-entry operations
//! * `engine` — planning + bounded parallel execution
//! * `snapshot`, `preflight` — hard-link incremental snapshots, space checks
//! * `digest`, `filter` — hashing and exclusion rules

// The engine is being built milestone-by-milestone; most of this public API is
// not yet called from `backup.rs` (integration lands in M9). Silence the
// dead_code / unused_imports noise at the module root instead of sprinkling
// allows everywhere.
#![allow(dead_code, unused_imports)]

pub mod compare;
pub mod copy;
pub mod digest;
pub mod durability;
pub mod engine;
pub mod error;
pub mod filter;
pub mod hash;
pub mod link;
pub mod meta;
pub mod preflight;
pub mod progress;
pub mod snapshot;
pub mod symlink;
pub mod tree;

// Re-exports for the public surface of the engine.
pub use compare::{compare, Action, PlanItem};
pub use copy::{copy_file_atomic, is_temp_file};
pub use digest::{file_digest, hash_file, FileDigest};
pub use durability::{sync_dir, sync_file_at, sync_volume, Durability};
pub use engine::{EngineParams, SyncEngine, WorkClass};
pub use error::{Result, SyncError};
pub use link::{link_or_copy, LinkOutcome};
pub use meta::{copy_metadata, set_mtime, PreservedMeta};
pub use preflight::{check_plan, SpaceVerdict};
pub use progress::{Phase, Progress, Stats};
pub use snapshot::{
    IndexLine, RetentionPolicy, SnapshotEntry, SnapshotManifest, SnapshotPreview, SnapshotReport,
    SnapshotStore,
};
pub use symlink::{recreate_symlink, LinkTarget, SymlinkManifest};
pub use tree::{scan, EntryMeta, TreeIndex};
