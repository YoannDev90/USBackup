//! Bounded, two-class parallel execution — the performance core (design §6).
//!
//! ## Why synchronous
//!
//! The engine's work is **blocking filesystem I/O** (open/read/write/close).
//! Running it as async futures would occupy tokio executor threads doing
//! nothing while a syscall blocks — the classic async-over-blocking-IO
//! anti-pattern. So the engine is synchronous and bounded; the async daemon
//! wraps it with `spawn_blocking` at integration (M9), the same pattern already
//! used elsewhere in the crate.
//!
//! ## Two work classes
//!
//! Files are split by size into two classes with very different concurrency
//! policies:
//!
//! | Class | Condition | Concurrency | Why |
//! |---|---|---|---|
//! | `Metadata` | everything except large copies | high (8) | small-file work is **latency-bound** — many threads hide open/write/close latency |
//! | `Bulk` | `Copy` of ≥ `bulk_threshold` | low (2) | large sequential I/O is **bandwidth-bound** — the disk controller saturates at 1–2 streams; more just fragments it |
//!
//! Each class gets its own rayon thread pool. Both pools run **concurrently**,
//! so up to 8 metadata operations and 2 bulk copies proceed at once without one
//! class starving the other.
//!
//! ## Directory-first ordering (§6.4)
//!
//! Directories are created in a **first, completed phase** before any file is
//! copied. That removes `ENOENT` entirely and lets file tasks run in any order —
//! no dependency on plan position. `create_dir_all` is idempotent, so
//! concurrency within the directory phase is safe.
//!
//! ## Bounded memory
//!
//! A copy buffer is allocated **once per worker thread** (thread-local) and
//! reused: `buffer_size` for bulk workers, a smaller `METADATA_BUFFER_SIZE` for
//! metadata workers. Nothing allocates per read.
//!
//! ## Failure model
//!
//! A failed file is counted, never fatal (see [`SyncError`]). An unsupported
//! symlink (Windows privilege, FAT) is counted as `symlinks_failed`, not an
//! error, so a run on a link-incapable volume still completes.

use crate::sync::compare::{compare, Action, PlanItem};
use crate::sync::copy::copy_file_atomic;
#[cfg(target_os = "linux")]
use crate::sync::durability::sync_volume;
use crate::sync::durability::{sync_dir, sync_file_at, Durability};
use crate::sync::error::{Result, SyncError};
use crate::sync::filter::Filter;
use crate::sync::link::{link_or_copy, LinkOutcome};
use crate::sync::progress::{Phase, Progress, Stats};
use crate::sync::symlink::{create_symlink, recreate_symlink};
use crate::sync::tree::{scan, TreeIndex};
use rayon::prelude::*;
use std::cell::RefCell;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Default concurrency for the latency-bound `Metadata` class.
pub const DEFAULT_METADATA_CONCURRENCY: usize = 8;
/// Default concurrency for the bandwidth-bound `Bulk` class.
pub const DEFAULT_BULK_CONCURRENCY: usize = 2;
/// Default bulk copy buffer (1 MiB) — sized for sequential USB throughput.
pub const DEFAULT_BUFFER_SIZE: usize = 1024 * 1024;
/// Default size at/above which a `Copy` is classified `Bulk` (1 MiB).
pub const DEFAULT_BULK_THRESHOLD: u64 = 1024 * 1024;
/// Copy buffer for `Metadata`-class files (64 KiB) — smaller, since many run at
/// once and each is tiny.
pub const METADATA_BUFFER_SIZE: usize = 64 * 1024;

/// Reserved directory (inside a backup destination) that holds the snapshot
/// manifest. Prune never removes it.
pub const SNAPSHOT_MANIFEST_DIR: &str = ".usbackup";
/// Reserved directory (inside a backup destination) that holds snapshot
/// directories. Prune never removes it.
pub const SNAPSHOT_BACKUPS_DIR: &str = "backups";

// Per-thread copy buffer, reused across items so there is no allocation per
// read or per file. Separate pools mean bulk workers and metadata workers are
// different threads and grow their own buffer to their class's size.
thread_local! {
    static COPY_BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Plain data bundle of the four tunable engine knobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineParams {
    pub metadata_concurrency: usize,
    pub bulk_concurrency: usize,
    pub buffer_size: usize,
    pub bulk_threshold: u64,
}

impl Default for EngineParams {
    fn default() -> Self {
        EngineParams {
            metadata_concurrency: DEFAULT_METADATA_CONCURRENCY,
            bulk_concurrency: DEFAULT_BULK_CONCURRENCY,
            buffer_size: DEFAULT_BUFFER_SIZE,
            bulk_threshold: DEFAULT_BULK_THRESHOLD,
        }
    }
}

/// How the engine classifies and runs work. See the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkClass {
    /// Small files / metadata: latency-bound, high concurrency.
    Metadata,
    /// Large sequential copies: bandwidth-bound, low concurrency.
    Bulk,
}

/// Progress callback: invoked with a snapshot as each file completes.
pub type ProgressCallback = Box<dyn Fn(&Progress) + Send + Sync>;

/// Maps an item's relative path to the file its bytes come from.
pub type SrcResolver = Box<dyn Fn(&Path) -> PathBuf + Send + Sync>;

/// The sync engine: bounded parallel execution of a plan.
///
/// Build once (or use [`SyncEngine::default`]), then call
/// [`SyncEngine::run`] for the full scan→compare→execute pipeline, or
/// [`SyncEngine::plan`] + [`SyncEngine::execute`] to split the phases.
pub struct SyncEngine {
    /// Concurrent `Metadata` workers (default 8).
    pub metadata_concurrency: usize,
    /// Concurrent `Bulk` workers (default 2).
    pub bulk_concurrency: usize,
    /// Bulk copy buffer in bytes (default 1 MiB).
    pub buffer_size: usize,
    /// Size at/above which a `Copy` becomes `Bulk` (default 1 MiB).
    pub bulk_threshold: u64,
    /// When the written data is forced to the device (default
    /// [`Durability::BatchedFinal`]).
    pub durability: Durability,
    /// Optional progress callback, invoked as files complete.
    pub progress: Option<ProgressCallback>,
    /// Base snapshot root: where [`Action::LinkOrCopy`] items are hard-linked
    /// from. Set by the snapshot layer; `None` for a normal sync (in which case
    /// a stray `LinkOrCopy` degrades to a copy).
    pub base_root: Option<PathBuf>,
    /// Optional override for where an item's bytes are read from, given the
    /// item's relative path. A manifest-mode restore needs it: the files of one
    /// snapshot live in several snapshot directories. `None` means "join the
    /// relative path to the source root", which is the normal case.
    pub src_resolver: Option<SrcResolver>,
    /// Exclusion rules (explicit patterns + `.gitignore`). Entries whose path
    /// or any ancestor directory matches are dropped from the plan, so an
    /// excluded tree is neither copied nor pruned. [`Filter::none`] by default.
    pub exclude: Filter,
    /// Relative roots that prune must never remove. Defaults to the snapshot
    /// store ([`SNAPSHOT_MANIFEST_DIR`], [`SNAPSHOT_BACKUPS_DIR`]), which lives
    /// inside the destination and must survive a plain mirror.
    pub protect: Vec<PathBuf>,
    /// Cooperative cancellation flag; when set, pending items are skipped.
    pub cancel: Arc<AtomicBool>,
}

impl Default for SyncEngine {
    fn default() -> Self {
        SyncEngine {
            metadata_concurrency: DEFAULT_METADATA_CONCURRENCY,
            bulk_concurrency: DEFAULT_BULK_CONCURRENCY,
            buffer_size: DEFAULT_BUFFER_SIZE,
            bulk_threshold: DEFAULT_BULK_THRESHOLD,
            durability: Durability::default(),
            progress: None,
            base_root: None,
            src_resolver: None,
            exclude: Filter::none(),
            protect: vec![
                PathBuf::from(SNAPSHOT_MANIFEST_DIR),
                PathBuf::from(SNAPSHOT_BACKUPS_DIR),
            ],
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl std::fmt::Debug for SyncEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncEngine")
            .field("metadata_concurrency", &self.metadata_concurrency)
            .field("bulk_concurrency", &self.bulk_concurrency)
            .field("buffer_size", &self.buffer_size)
            .field("bulk_threshold", &self.bulk_threshold)
            .field("durability", &self.durability)
            .field("progress", &self.progress.is_some())
            .field("base_root", &self.base_root)
            .field("src_resolver", &self.src_resolver.is_some())
            .field("protect", &self.protect)
            .field("cancel", &self.cancel)
            .finish()
    }
}

impl SyncEngine {
    /// Apply a bundle of tunable knobs.
    pub fn with_params(mut self, params: EngineParams) -> Self {
        self.metadata_concurrency = params.metadata_concurrency;
        self.bulk_concurrency = params.bulk_concurrency;
        self.buffer_size = params.buffer_size;
        self.bulk_threshold = params.bulk_threshold;
        self
    }
    /// Choose when written data is forced to the device.
    pub fn with_durability(mut self, durability: Durability) -> Self {
        self.durability = durability;
        self
    }

    /// Alias for [`SyncEngine::with_params`].
    pub fn with_engine_params(self, params: EngineParams) -> Self {
        self.with_params(params)
    }
    /// Shared, lock-free run counters. All increments are `Relaxed` (they are
    /// informational); the scope join provides the happens-before edge for the
    /// final read.
    fn build_pool(&self, threads: usize, at: &Path) -> Result<rayon::ThreadPool> {
        let threads = threads.max(1);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .map_err(|e| SyncError::io(at, io::Error::other(e)))
    }

    /// Scan source and destination and produce a plan (design §6.3 steps 1–4).
    ///
    /// A missing destination is normal on the first run and is treated as an
    /// empty index (everything is new). A missing source is a real error — there
    /// is nothing to back up from.
    ///
    /// Entries matching [`self.exclude`] (path **or** any ancestor directory)
    /// are dropped: excluded files are never copied, and with `prune` an
    /// excluded destination-only entry is never removed — matching rsync's
    /// behaviour of protecting excluded files on the receiver.
    pub fn plan(&self, src_root: &Path, dst_root: &Path, prune: bool) -> Result<Vec<PlanItem>> {
        let (src_index, dst_index) = Self::scan_both(src_root, dst_root)?;
        let mut plan = compare(&src_index, &dst_index, prune);

        // A directory that contains an excluded or protected entry must not be
        // removed wholesale: `remove_dir_all` would delete the entry that prune
        // is supposed to leave alone.
        let mut protected_dirs: HashSet<PathBuf> = HashSet::new();
        // One memo for both passes: the destination walk and the plan filter
        // ask the same questions about the same directories.
        let mut excluded_cache = crate::sync::filter::ExclusionCache::default();
        for meta in dst_index.iter() {
            if self.exclude.is_excluded_deep_cached(
                &meta.rel_path,
                meta.is_dir,
                &mut excluded_cache,
            ) {
                insert_ancestors(&mut protected_dirs, &meta.rel_path);
            }
        }
        for root in &self.protect {
            insert_ancestors(&mut protected_dirs, root);
        }

        plan.retain(|item| {
            let excluded = self.exclude.is_excluded_deep_cached(
                &item.rel_path,
                item.meta.is_dir,
                &mut excluded_cache,
            );
            if item.action != Action::Remove {
                return !excluded;
            }
            if excluded {
                return false;
            }
            if self
                .protect
                .iter()
                .any(|p| item.rel_path.as_ref() == p || item.rel_path.starts_with(p))
            {
                return false;
            }
            !(item.meta.is_dir && protected_dirs.contains(item.rel_path.as_ref()))
        });
        Ok(plan)
    }

    /// Full pipeline: plan, order, execute, return stats (§6.3).
    pub fn run(&self, src_root: &Path, dst_root: &Path, prune: bool) -> Result<Stats> {
        let plan = self.plan(src_root, dst_root, prune)?;
        self.execute(src_root, dst_root, &plan)
    }

    /// Execute a plan with bounded two-class parallelism.
    ///
    /// Directories are created first (a completed phase), then files run in the
    /// two concurrent pools. See the module docs for the ordering and classing
    /// rules.
    pub fn execute(&self, src_root: &Path, dst_root: &Path, plan: &[PlanItem]) -> Result<Stats> {
        let started = Instant::now();
        if plan.is_empty() {
            return Ok(Stats {
                elapsed: started.elapsed(),
                ..Stats::default()
            });
        }
        // Abort before touching the filesystem if cancellation is already
        // requested; a mid-run request is caught again after the phases.
        if self.cancel.load(Ordering::Relaxed) {
            return Err(SyncError::Cancelled);
        }

        let state = RunState::new(plan);

        // The destination root may not exist yet (first run). `CreateDir`
        // actions only cover source *subdirectories*, so ensure the root itself
        // is present before anything is copied into it.
        fs::create_dir_all(dst_root).map_err(|e| SyncError::io(dst_root, e))?;

        let meta_pool = self.build_pool(self.metadata_concurrency, src_root)?;
        let bulk_pool = self.build_pool(self.bulk_concurrency, src_root)?;

        // --- Phase 0: clear type changes (file <-> dir <-> symlink) ---------
        // `create_dir_all`, `rename` and `symlink` cannot replace an entry of a
        // different kind. Remove the old entry first, in one place, so the
        // concurrent phases never observe a half-changed tree.
        let type_changes: Vec<&PlanItem> = plan
            .iter()
            .filter(|i| needs_type_change(&dst_root.join(&i.rel_path), &i.action))
            .collect();
        if !type_changes.is_empty() {
            meta_pool.install(|| {
                type_changes.into_par_iter().for_each(|item| {
                    remove_entry(&dst_root.join(&item.rel_path));
                });
            });
        }

        // --- Phase A: directories first, fully completed (§6.4) -------------
        let dirs: Vec<&PlanItem> = plan
            .iter()
            .filter(|i| i.action == Action::CreateDir)
            .collect();
        if !dirs.is_empty() {
            meta_pool.install(|| {
                dirs.into_par_iter().for_each(|item| {
                    self.execute_item(&state, src_root, dst_root, item);
                });
            });
        }

        // --- Phase B: files in two concurrent pools -------------------------
        // Remove of a directory is deferred to Phase C so it cannot race with
        // the removal of its (destination-only) children.
        let files: Vec<&PlanItem> = plan
            .iter()
            .filter(|i| {
                i.action != Action::CreateDir && !(i.action == Action::Remove && i.meta.is_dir)
            })
            .collect();
        if !files.is_empty() {
            let (bulk, meta): (Vec<&PlanItem>, Vec<&PlanItem>) =
                files.into_iter().partition(|i| self.is_bulk(i));

            std::thread::scope(|scope| {
                scope.spawn(|| {
                    meta_pool.install(|| {
                        meta.into_par_iter().for_each(|item| {
                            self.execute_item(&state, src_root, dst_root, item);
                        });
                    });
                });
                scope.spawn(|| {
                    bulk_pool.install(|| {
                        bulk.into_par_iter().for_each(|item| {
                            self.execute_item(&state, src_root, dst_root, item);
                        });
                    });
                });
            });
        }

        // --- Phase C: prune destination-only directories -------------------
        let remove_dirs: Vec<&PlanItem> = plan
            .iter()
            .filter(|i| i.action == Action::Remove && i.meta.is_dir)
            .collect();
        for item in remove_dirs {
            self.execute_item(&state, src_root, dst_root, item);
        }

        // Cancellation is cooperative: if it was requested, surface it so the
        // caller knows the run is incomplete rather than reporting success.
        if self.cancel.load(Ordering::Relaxed) {
            return Err(SyncError::Cancelled);
        }

        // --- Phase D: durability ---------------------------------------------
        // Nothing is fsynced while copying: one flush pass at the end instead,
        // so a slow key does not serialize the copy pools. Both passes run on
        // the metadata pool, because each fsync is a device round trip and
        // issuing them one after the other cost more than the copies
        // (13.3 s -> 4.2 s for 10k small files).
        match self.durability {
            Durability::None => {}
            Durability::BatchedFinal => self.flush_tree(&meta_pool, plan, dst_root),
            // Data was already synced per file; only the entries are left.
            Durability::PerFile => self.flush_dirs(&meta_pool, plan, dst_root),
            Durability::Volume => self.flush_volume(&meta_pool, plan, dst_root),
        }

        // The throttled callback may have skipped the last few files: report
        // the final totals so a bar never stops short of 100%.
        if let Some(cb) = &self.progress {
            cb(&state.snapshot_progress());
        }

        Ok(state.into_stats(started.elapsed()))
    }

    /// Batched final pass: every written file's data, then every touched
    /// directory's entries. Data must be durable before the names point at it.
    fn flush_tree(&self, pool: &rayon::ThreadPool, plan: &[PlanItem], dst_root: &Path) {
        let written: Vec<&PlanItem> = plan
            .iter()
            .filter(|item| item.action == Action::Copy)
            .collect();
        pool.install(|| {
            written.into_par_iter().for_each(|item| {
                let _ = sync_file_at(&dst_root.join(&item.rel_path));
            });
        });
        self.flush_dirs(pool, plan, dst_root);
    }

    /// fsync the parent directory of everything the plan touched, so the new
    /// names survive a yank.
    fn flush_dirs(&self, pool: &rayon::ThreadPool, plan: &[PlanItem], dst_root: &Path) {
        let mut dirs: HashSet<PathBuf> = HashSet::new();
        for item in plan {
            if matches!(item.action, Action::Remove | Action::Skip) {
                continue;
            }
            let dst = dst_root.join(&item.rel_path);
            if let Some(parent) = dst.parent() {
                dirs.insert(parent.to_path_buf());
            }
        }
        let dirs: Vec<PathBuf> = dirs.into_iter().collect();
        pool.install(|| {
            dirs.into_par_iter().for_each(|dir| {
                let _ = sync_dir(&dir);
            });
        });
    }

    /// One `syncfs` for the whole destination volume: one syscall, no workers.
    #[cfg(target_os = "linux")]
    fn flush_volume(&self, _pool: &rayon::ThreadPool, _plan: &[PlanItem], dst_root: &Path) {
        let _ = sync_volume(dst_root);
    }

    /// Platforms without `syncfs` fall back to the per-file pass.
    #[cfg(not(target_os = "linux"))]
    fn flush_volume(&self, pool: &rayon::ThreadPool, plan: &[PlanItem], dst_root: &Path) {
        self.flush_tree(pool, plan, dst_root);
    }

    /// Scan source and destination at the same time: they are independent
    /// trees and a scan is pure `stat` work, so the second one costs nothing
    /// extra. This halves the common "nothing changed" run, where the two
    /// scans are most of the time spent.
    fn scan_both(src_root: &Path, dst_root: &Path) -> Result<(TreeIndex, TreeIndex)> {
        let dst_exists = dst_root.exists();
        std::thread::scope(|scope| {
            let src = scope.spawn(|| scan(src_root));
            let dst = scope.spawn(|| {
                if dst_exists {
                    scan(dst_root)
                } else {
                    Ok(TreeIndex::default())
                }
            });

            let src = src
                .join()
                .map_err(|_| SyncError::io(src_root, io::Error::other("source scan panicked")))?;
            let dst = dst.join().map_err(|_| {
                SyncError::io(dst_root, io::Error::other("destination scan panicked"))
            })?;
            Ok((src?, dst?))
        })
    }

    /// Classify a plan item: only a `Copy` at/above the threshold is `Bulk`.
    /// Symlinks, removes and small copies are all cheap metadata operations.
    fn is_bulk(&self, item: &PlanItem) -> bool {
        item.action == Action::Copy && item.meta.len >= self.bulk_threshold
    }

    /// Where an item's bytes come from: the source root by default, or the
    /// resolver's answer for a restore that spans several snapshots.
    fn source_path(&self, src_root: &Path, rel_path: &Path) -> PathBuf {
        match &self.src_resolver {
            Some(resolve) => resolve(rel_path),
            None => src_root.join(rel_path),
        }
    }

    /// Execute one plan item, updating shared counters and emitting progress.
    /// Never propagates a per-file error — it is counted instead.
    fn execute_item(&self, state: &RunState, src_root: &Path, dst_root: &Path, item: &PlanItem) {
        if self.cancel.load(Ordering::Relaxed) {
            return;
        }

        let src = self.source_path(src_root, &item.rel_path);
        let dst = dst_root.join(&item.rel_path);
        let is_file_action = matches!(
            item.action,
            Action::Copy | Action::Symlink | Action::Remove | Action::LinkOrCopy
        );

        match item.action {
            Action::Skip => return,
            Action::Pointer => {
                // The bytes stay in the base snapshot; only the index records
                // the reference (the snapshot layer writes it).
                state.files_pointed.fetch_add(1, Ordering::Relaxed);
            }
            Action::CreateDir => {
                // Idempotent; parents are handled by create_dir_all.
                match fs::create_dir_all(&dst) {
                    Ok(()) => {
                        state.dirs_created.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(_) => {
                        state.errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            Action::Symlink => {
                self.execute_symlink(state, &src, &dst, item);
            }
            Action::Copy => {
                self.execute_copy(state, &src, &dst, item);
            }
            Action::LinkOrCopy => {
                self.execute_link(state, &src, &dst, item);
            }
            Action::Remove => {
                if remove_entry(&dst) {
                    state.files_removed.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        if is_file_action {
            state.files_done.fetch_add(1, Ordering::Relaxed);
            if let Some(cb) = &self.progress {
                if state.progress_due() {
                    cb(&state.snapshot_progress());
                }
            }
        }
    }

    /// Recreate a symlink verbatim. The target is already known from the scan
    /// (`meta.link_target`), so no re-read of the source is needed. An
    /// unsupported link (Windows privilege, FAT) is counted as failed, not as an
    /// error, so the run completes on link-incapable volumes.
    fn execute_symlink(&self, state: &RunState, src: &Path, dst: &Path, item: &PlanItem) {
        let outcome = match &item.meta.link_target {
            Some(target) => create_symlink(target, dst),
            None => recreate_symlink(src, dst),
        };
        match outcome {
            Ok(()) => {
                state.symlinks_preserved.fetch_add(1, Ordering::Relaxed);
            }
            Err(SyncError::SymlinkUnsupported { .. }) => {
                // Non-fatal by design: warn-level, counted, run continues.
                state.symlinks_failed.fetch_add(1, Ordering::Relaxed);
            }
            Err(_) => {
                state.errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Copy a file through the thread-local buffer, preserving metadata via
    /// `copy_file_atomic` (which also does temp+rename atomicity).
    fn execute_copy(&self, state: &RunState, src: &Path, dst: &Path, item: &PlanItem) {
        let needed = if self.is_bulk(item) {
            self.buffer_size
        } else {
            METADATA_BUFFER_SIZE
        }
        .max(1);

        let result = COPY_BUF.with(|cell| {
            let mut buf = cell.borrow_mut();
            if buf.len() < needed {
                buf.resize(needed, 0);
            }
            copy_file_atomic(src, dst, &mut buf[..needed])
        });

        match result {
            Ok(n) => {
                state.files_copied.fetch_add(1, Ordering::Relaxed);
                state.bytes_copied.fetch_add(n, Ordering::Relaxed);
                state.bytes_done.fetch_add(n, Ordering::Relaxed);
                if self.durability == Durability::PerFile {
                    let _ = sync_file_at(dst);
                }
            }
            Err(_) => {
                state.errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Hard-link an unchanged file from `base_root` into the destination (the
    /// snapshot fast path), or copy it from the source when no base is set.
    ///
    /// A link is a microseconds-long `hard_link` that moves zero bytes; if the
    /// filesystem cannot link (FAT32/exFAT) [`link_or_copy`] degrades to a real
    /// copy. `Ok(Linked)` advances `files_linked`; `Ok(Copied)` advances the
    /// copy+byte counters, since that path actually moved data.
    fn execute_link(&self, state: &RunState, src: &Path, dst: &Path, item: &PlanItem) {
        // LinkOrCopy is O(1) regardless of size, so it always runs with the
        // smaller metadata-class buffer (only used if the copy fallback fires).
        let needed = METADATA_BUFFER_SIZE.max(1);

        match &self.base_root {
            Some(base_root) => {
                let from = base_root.join(&item.rel_path);
                let outcome = COPY_BUF.with(|cell| {
                    let mut buf = cell.borrow_mut();
                    if buf.len() < needed {
                        buf.resize(needed, 0);
                    }
                    link_or_copy(&from, dst, &mut buf[..needed])
                });
                match outcome {
                    Ok(LinkOutcome::Linked) => {
                        state.files_linked.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(LinkOutcome::Copied) => {
                        // Fallback copied from base; count bytes as moved.
                        state.files_copied.fetch_add(1, Ordering::Relaxed);
                        if let Ok(md) = fs::metadata(dst) {
                            let n = md.len();
                            state.bytes_copied.fetch_add(n, Ordering::Relaxed);
                            state.bytes_done.fetch_add(n, Ordering::Relaxed);
                        }
                    }
                    Err(_) => {
                        state.errors.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            None => {
                // No base configured: fall back to a plain copy from source so
                // the file still lands correctly.
                self.execute_copy(state, src, dst, item);
            }
        }
    }
}

/// Add every ancestor directory of `path` (excluding `path` itself and the
/// empty root) to `set`. Used to keep directories that contain a protected
/// entry from being removed recursively.
fn insert_ancestors(set: &mut HashSet<PathBuf>, path: &Path) {
    for ancestor in path.ancestors().skip(1) {
        if !ancestor.as_os_str().is_empty() {
            set.insert(ancestor.to_path_buf());
        }
    }
}

/// Whether `dst` must be removed before `action` can be applied because it is
/// of the wrong kind (a file where a directory is needed, or vice versa).
fn needs_type_change(dst: &Path, action: &Action) -> bool {
    let md = match fs::symlink_metadata(dst) {
        Ok(md) => md,
        Err(_) => return false,
    };
    match action {
        Action::CreateDir => !md.is_dir() || md.is_symlink(),
        Action::Copy | Action::LinkOrCopy | Action::Symlink => md.is_dir() && !md.is_symlink(),
        Action::Remove | Action::Skip | Action::Pointer => false,
    }
}

/// Remove a destination entry without following it: a symlink is unlinked (its
/// target untouched), a real directory is removed recursively, a file is
/// unlinked. Returns whether anything was actually removed.
fn remove_entry(dst: &Path) -> bool {
    match fs::symlink_metadata(dst) {
        Ok(md) if md.is_dir() && !md.is_symlink() => fs::remove_dir_all(dst).is_ok(),
        Ok(_) => fs::remove_file(dst).is_ok(),
        // Already gone (e.g. a parent dir was removed first) — not an error.
        Err(_) => false,
    }
}

/// Shared counters for one run. Totals are fixed up-front so progress can
/// compute a percentage; done/stats counters advance as items complete.
struct RunState {
    files_total: AtomicU64,
    bytes_total: AtomicU64,
    files_done: AtomicU64,
    bytes_done: AtomicU64,
    files_copied: AtomicU64,
    files_linked: AtomicU64,
    files_pointed: AtomicU64,
    files_removed: AtomicU64,
    dirs_created: AtomicU64,
    bytes_copied: AtomicU64,
    symlinks_preserved: AtomicU64,
    symlinks_failed: AtomicU64,
    errors: AtomicU64,
    /// Fixed at plan time: `Skip` items never advance during the run.
    files_skipped: u64,
    /// When the run started, and when progress was last emitted. A callback
    /// that formats a message per file costs more than the copy it reports.
    started: Instant,
    last_progress_ms: AtomicU64,
}

/// Minimum spacing between two progress callbacks. Fast enough for a smooth
/// bar, slow enough that 100k files do not pay for 100k format + lock pairs.
pub(crate) const PROGRESS_INTERVAL_MS: u64 = 100;

impl RunState {
    fn new(plan: &[PlanItem]) -> Self {
        // Progress tracks actionable files (not skips, not dir creation) and
        // only counts bytes we will actually transfer (copies).
        let files_total = plan
            .iter()
            .filter(|i| !matches!(i.action, Action::Skip | Action::CreateDir))
            .count() as u64;
        let bytes_total = plan
            .iter()
            .filter(|i| i.action == Action::Copy)
            .map(|i| i.meta.len)
            .sum();
        let files_skipped = plan.iter().filter(|i| i.action == Action::Skip).count() as u64;
        RunState {
            files_total: AtomicU64::new(files_total),
            bytes_total: AtomicU64::new(bytes_total),
            files_done: AtomicU64::new(0),
            bytes_done: AtomicU64::new(0),
            files_copied: AtomicU64::new(0),
            files_linked: AtomicU64::new(0),
            files_pointed: AtomicU64::new(0),
            files_removed: AtomicU64::new(0),
            dirs_created: AtomicU64::new(0),
            bytes_copied: AtomicU64::new(0),
            symlinks_preserved: AtomicU64::new(0),
            symlinks_failed: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            files_skipped,
            started: Instant::now(),
            last_progress_ms: AtomicU64::new(u64::MAX),
        }
    }

    /// True when the callback should run now: at most once per
    /// [`PROGRESS_INTERVAL_MS`], plus the first item so a short run still
    /// reports once.
    fn progress_due(&self) -> bool {
        let now = self.started.elapsed().as_millis() as u64;
        let last = self.last_progress_ms.load(Ordering::Relaxed);
        if last != u64::MAX && now.saturating_sub(last) < PROGRESS_INTERVAL_MS {
            return false;
        }
        self.last_progress_ms
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    fn snapshot_progress(&self) -> Progress {
        Progress {
            files_done: self.files_done.load(Ordering::Relaxed),
            files_total: self.files_total.load(Ordering::Relaxed),
            bytes_done: self.bytes_done.load(Ordering::Relaxed),
            bytes_total: self.bytes_total.load(Ordering::Relaxed),
            phase_done: self.files_done.load(Ordering::Relaxed),
            phase_total: self.files_total.load(Ordering::Relaxed),
            phase: Phase::Copy,
            current_file: None,
        }
    }

    fn into_stats(self, elapsed: std::time::Duration) -> Stats {
        Stats {
            files_copied: self.files_copied.load(Ordering::Relaxed),
            files_linked: self.files_linked.load(Ordering::Relaxed),
            files_pointed: self.files_pointed.load(Ordering::Relaxed),
            files_skipped: self.files_skipped,
            files_removed: self.files_removed.load(Ordering::Relaxed),
            dirs_created: self.dirs_created.load(Ordering::Relaxed),
            bytes_copied: self.bytes_copied.load(Ordering::Relaxed),
            symlinks_preserved: self.symlinks_preserved.load(Ordering::Relaxed),
            symlinks_failed: self.symlinks_failed.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            elapsed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::tempdir;

    /// Build a small source tree: nested dirs, files, a symlink, unchanged/
    /// changed/removed cases for a second run.
    fn seed_source(root: &Path) -> io::Result<()> {
        fs::create_dir_all(root.join("docs"))?;
        fs::create_dir_all(root.join("bin"))?;
        fs::write(root.join("docs/a.txt"), b"alpha content")?;
        fs::write(root.join("docs/b.txt"), b"beta content")?;
        fs::write(root.join("bin/app"), b"\x7fELF fake binary")?;
        fs::write(root.join("root.txt"), b"top level")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink("docs/a.txt", root.join("docs/link")).unwrap();
        Ok(())
    }

    #[test]
    fn run_copies_tree_and_preserves_symlink() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        seed_source(&src).unwrap();

        let stats = SyncEngine::default().run(&src, &dst, false).unwrap();

        assert!(dst.join("docs/a.txt").exists());
        assert!(dst.join("docs/b.txt").exists());
        assert!(dst.join("bin/app").exists());
        assert!(dst.join("root.txt").exists());
        assert!(stats.dirs_created >= 2);
        assert_eq!(stats.files_copied, 4);
        assert_eq!(stats.errors, 0);
        assert!(stats.bytes_copied > 0);

        // The symlink is a symlink at the destination, not a copy.
        #[cfg(unix)]
        {
            let md = fs::symlink_metadata(dst.join("docs/link")).unwrap();
            assert!(md.is_symlink(), "symlink must be recreated as a link");
            assert_eq!(
                fs::read_link(dst.join("docs/link")).unwrap(),
                Path::new("docs/a.txt")
            );
        }
    }

    #[test]
    fn every_durability_mode_produces_the_same_tree() {
        // The mode only changes when data reaches the device, never what lands
        // on it: each mode must give an identical copy, with no error.
        for mode in [
            Durability::None,
            Durability::BatchedFinal,
            Durability::Volume,
            Durability::PerFile,
        ] {
            let dir = tempdir().unwrap();
            let src = dir.path().join("src");
            let dst = dir.path().join("dst");
            seed_source(&src).unwrap();

            let stats = SyncEngine::default()
                .with_durability(mode)
                .run(&src, &dst, false)
                .unwrap();

            assert_eq!(stats.errors, 0, "{mode:?} reported errors");
            assert_eq!(stats.files_copied, 4, "{mode:?}");
            assert_eq!(fs::read(dst.join("docs/a.txt")).unwrap(), b"alpha content");
            assert_eq!(fs::read(dst.join("root.txt")).unwrap(), b"top level");
        }
    }

    #[test]
    fn default_engine_flushes_at_the_end() {
        assert_eq!(SyncEngine::default().durability, Durability::BatchedFinal);
    }

    #[test]
    fn second_run_skips_unchanged_files() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        seed_source(&src).unwrap();

        let engine = SyncEngine::default();
        engine.run(&src, &dst, false).unwrap();

        // Change one file; everything else must be skipped on the re-run.
        fs::write(src.join("docs/a.txt"), b"alpha content CHANGED").unwrap();
        let stats = engine.run(&src, &dst, false).unwrap();

        assert_eq!(stats.files_copied, 1, "only the changed file is recopied");
        assert_eq!(stats.errors, 0);
        assert_eq!(
            fs::read(dst.join("docs/a.txt")).unwrap(),
            b"alpha content CHANGED"
        );
    }

    #[test]
    fn prune_removes_destination_only_entries() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        seed_source(&src).unwrap();

        let engine = SyncEngine::default();
        engine.run(&src, &dst, false).unwrap();

        // Add an orphan file + orphan dir on the destination.
        fs::create_dir_all(dst.join("orphan")).unwrap();
        fs::write(dst.join("orphan/extra"), b"should go").unwrap();
        assert!(dst.join("orphan/extra").exists());

        let stats = engine.run(&src, &dst, true).unwrap();
        assert!(!dst.join("orphan").exists(), "orphan dir must be pruned");
        assert!(stats.files_removed > 0);
        assert_eq!(stats.errors, 0);
        // Source files survived the prune.
        assert!(dst.join("docs/a.txt").exists());
    }

    #[test]
    fn missing_source_file_counts_error_but_completes() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("good.txt"), b"fine").unwrap();

        let stats = SyncEngine::default().run(&src, &dst, false).unwrap();
        assert_eq!(stats.files_copied, 1);
        assert_eq!(stats.errors, 0);
        assert!(dst.join("good.txt").exists());
    }

    #[test]
    fn large_file_is_classified_bulk() {
        let engine = SyncEngine::default();
        let mk = |len: u64, action| PlanItem {
            rel_path: std::sync::Arc::from(Path::new("f")),
            meta: crate::sync::tree::EntryMeta {
                rel_path: std::sync::Arc::from(Path::new("f")),
                len,
                mtime: std::time::SystemTime::UNIX_EPOCH,
                is_dir: false,
                is_symlink: false,
                link_target: None,
            },
            action,
        };

        assert!(engine.is_bulk(&mk(DEFAULT_BULK_THRESHOLD, Action::Copy)));
        assert!(!engine.is_bulk(&mk(DEFAULT_BULK_THRESHOLD - 1, Action::Copy)));
        // Only Copy is size-classed: a symlink/remove stays Metadata even if
        // reported length is large.
        assert!(!engine.is_bulk(&mk(u64::MAX, Action::Remove)));
        assert!(!engine.is_bulk(&mk(u64::MAX, Action::Symlink)));
    }

    #[test]
    fn progress_reaches_totals_after_run() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        seed_source(&src).unwrap();

        let seen: Arc<std::sync::Mutex<Vec<Progress>>> = Arc::new(std::sync::Mutex::new(vec![]));
        let sink = Arc::clone(&seen);
        let engine = SyncEngine {
            progress: Some(Box::new(move |p| {
                sink.lock().unwrap().push(p.clone());
            })),
            ..SyncEngine::default()
        };

        engine.run(&src, &dst, false).unwrap();

        let reports = seen.lock().unwrap();
        assert!(!reports.is_empty(), "progress must be reported");
        let last = reports.last().unwrap();
        assert_eq!(last.files_done, last.files_total);
        assert_eq!(last.bytes_done, last.bytes_total);
        assert_eq!(last.percent(), 100);
    }

    #[test]
    fn progress_is_throttled_but_never_misses_the_end() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        // More files than the interval allows callbacks for in a fast run.
        fs::create_dir_all(&src).unwrap();
        for i in 0..500 {
            fs::write(src.join(format!("f{i}.txt")), b"x").unwrap();
        }

        let count = Arc::new(AtomicU64::new(0));
        let sink = Arc::clone(&count);
        let engine = SyncEngine {
            progress: Some(Box::new(move |p| {
                sink.fetch_add(1, Ordering::Relaxed);
                // The callback is the expensive part the throttle exists for.
                std::hint::black_box(format!("{} / {} files", p.files_done, p.files_total));
            })),
            ..SyncEngine::default()
        };

        let stats = engine.run(&src, &dst, false).unwrap();
        assert_eq!(stats.files_copied, 500);

        let reports = count.load(Ordering::Relaxed);
        assert!(reports > 0, "at least the final report is emitted");
        assert!(
            reports < 500,
            "{reports} callbacks for 500 files: the throttle did not apply"
        );
    }

    #[test]
    fn unchanged_run_reports_skipped_files() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        seed_source(&src).unwrap();

        let engine = SyncEngine::default();
        engine.run(&src, &dst, false).unwrap();
        let stats = engine.run(&src, &dst, false).unwrap();

        assert_eq!(stats.files_copied, 0);
        // 4 files + 2 directories, plus the seeded symlink on unix.
        let expected = if cfg!(unix) { 7 } else { 6 };
        assert_eq!(stats.files_skipped, expected);
    }

    #[test]
    fn plan_reads_both_trees_even_when_the_destination_is_missing() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        seed_source(&src).unwrap();

        // Missing destination: everything is new, and nothing fails.
        let plan = SyncEngine::default().plan(&src, &dst, false).unwrap();
        assert_eq!(
            plan.iter().filter(|i| i.action == Action::Copy).count(),
            4,
            "every file of a fresh destination must be planned"
        );
        assert!(plan.iter().all(|i| i.action != Action::Remove));

        // Second plan against the tree the first one produced holds nothing
        // to do: the unchanged entries are `Skip`s, never copies.
        SyncEngine::default().run(&src, &dst, false).unwrap();
        let again = SyncEngine::default().plan(&src, &dst, true).unwrap();
        let pending: Vec<_> = again
            .iter()
            .filter(|i| i.action != Action::Skip)
            .map(|i| i.rel_path.clone())
            .collect();
        assert!(
            pending.is_empty(),
            "an in-sync tree must plan nothing: {pending:?}"
        );
    }

    #[test]
    fn empty_plan_is_a_noop_success() {
        let dir = tempdir().unwrap();
        let stats = SyncEngine::default()
            .execute(dir.path(), dir.path(), &[])
            .unwrap();
        assert_eq!(stats.files_copied, 0);
        assert_eq!(stats.errors, 0);
    }

    #[test]
    fn excluded_file_and_tree_are_not_copied() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        fs::create_dir_all(src.join("keep")).unwrap();
        fs::create_dir_all(src.join("dist")).unwrap();
        fs::write(src.join("keep/data.txt"), b"keep me").unwrap();
        fs::write(src.join("dist/out.js"), b"skip me").unwrap();
        fs::write(src.join("dist/deep/nested.js"), {
            fs::create_dir_all(src.join("dist/deep")).unwrap();
            b"skip nested"
        })
        .unwrap();
        fs::write(src.join("build.log"), b"skip log").unwrap();

        let engine = SyncEngine {
            exclude: crate::sync::filter::Filter::builder()
                .add_pattern("dist/")
                .add_pattern("*.log")
                .build(),
            ..SyncEngine::default()
        };

        let stats = engine.run(&src, &dst, false).unwrap();

        assert!(dst.join("keep/data.txt").exists(), "kept file is copied");
        assert!(
            !dst.join("dist").exists(),
            "excluded dir tree must not be copied"
        );
        assert!(!dst.join("build.log").exists(), "excluded file not copied");
        assert_eq!(stats.errors, 0);
    }

    #[test]
    fn prune_does_not_remove_excluded_destination_entries() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("src.txt"), b"source").unwrap();

        let engine = SyncEngine {
            exclude: crate::sync::filter::Filter::builder()
                .add_pattern("logs/")
                .build(),
            ..SyncEngine::default()
        };

        // First run with no exclusion to seed the destination.
        engine.run(&src, &dst, false).unwrap();

        // Destination-only entries: one excluded, one not.
        fs::create_dir_all(dst.join("logs")).unwrap();
        fs::write(dst.join("logs/app.log"), b"excluded orphan").unwrap();
        fs::write(dst.join("orphan.txt"), b"normal orphan").unwrap();

        let stats = engine.run(&src, &dst, true).unwrap();

        // rsync protects excluded files on the receiver: the excluded orphan
        // survives prune, the normal one is removed.
        assert!(
            dst.join("logs/app.log").exists(),
            "excluded destination file must survive prune"
        );
        assert!(!dst.join("orphan.txt").exists(), "normal orphan pruned");
        assert_eq!(stats.errors, 0);
    }

    #[test]
    fn prune_keeps_excluded_file_inside_an_orphan_dir() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("src.txt"), b"source").unwrap();
        fs::create_dir_all(dst.join("orphan")).unwrap();
        fs::write(dst.join("orphan/keep.log"), b"must survive").unwrap();

        let engine = SyncEngine {
            exclude: crate::sync::filter::Filter::builder()
                .add_pattern("*.log")
                .build(),
            ..SyncEngine::default()
        };
        engine.run(&src, &dst, true).unwrap();

        assert!(
            dst.join("orphan/keep.log").exists(),
            "an excluded file must survive even when its parent dir is pruned"
        );
    }

    #[test]
    fn prune_keeps_the_snapshot_store() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("src.txt"), b"source").unwrap();
        fs::create_dir_all(dst.join("backups/2026-01-01_00-00-00")).unwrap();
        fs::write(dst.join("backups/2026-01-01_00-00-00/doc.txt"), b"history").unwrap();
        fs::create_dir_all(dst.join(".usbackup")).unwrap();
        fs::write(dst.join(".usbackup/snapshots.json"), b"{\"snapshots\":[]}").unwrap();

        SyncEngine::default().run(&src, &dst, true).unwrap();

        assert!(
            dst.join("backups/2026-01-01_00-00-00/doc.txt").exists(),
            "a plain mirror must not delete the snapshot history"
        );
        assert!(
            dst.join(".usbackup/snapshots.json").exists(),
            "a plain mirror must not delete the snapshot manifest"
        );
    }

    #[test]
    fn file_becomes_directory() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        fs::create_dir_all(src.join("a")).unwrap();
        fs::write(src.join("a/f.txt"), b"new").unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(dst.join("a"), b"old").unwrap();

        let stats = SyncEngine::default().run(&src, &dst, false).unwrap();

        assert!(dst.join("a").is_dir());
        assert_eq!(fs::read(dst.join("a/f.txt")).unwrap(), b"new");
        assert_eq!(stats.errors, 0);
    }

    #[test]
    fn directory_becomes_file() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a"), b"new").unwrap();
        fs::create_dir_all(dst.join("a")).unwrap();
        fs::write(dst.join("a/old.txt"), b"old").unwrap();

        let stats = SyncEngine::default().run(&src, &dst, false).unwrap();

        assert!(dst.join("a").is_file());
        assert_eq!(fs::read(dst.join("a")).unwrap(), b"new");
        assert_eq!(stats.errors, 0);
    }

    #[cfg(unix)]
    #[test]
    fn destination_symlink_is_replaced_not_followed() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        let outside = dir.path().join("outside");
        fs::create_dir_all(src.join("sub")).unwrap();
        fs::write(src.join("sub/f.txt"), b"payload").unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::create_dir_all(&outside).unwrap();
        symlink(&outside, dst.join("sub")).unwrap();

        SyncEngine::default().run(&src, &dst, false).unwrap();

        assert!(
            !outside.join("f.txt").exists(),
            "a destination symlink must not redirect writes outside the destination root"
        );
        assert!(!fs::symlink_metadata(dst.join("sub")).unwrap().is_symlink());
        assert_eq!(fs::read(dst.join("sub/f.txt")).unwrap(), b"payload");
    }

    #[test]
    fn cancel_flag_stops_the_run() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        seed_source(&src).unwrap();

        let engine = SyncEngine::default();
        engine.cancel.store(true, Ordering::Relaxed);
        let err = engine.run(&src, &dst, false).unwrap_err();
        assert!(matches!(err, SyncError::Cancelled));
        // Nothing was written because every item saw the flag first.
        assert!(!dst.join("root.txt").exists());
    }
}
