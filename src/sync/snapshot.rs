//! Incremental hard-link snapshots — the main speed win (design §8).
//!
//! ## The idea
//!
//! A file unchanged between two snapshots is **not copied again**: a
//! `hard_link` (microseconds) points the new name at the previous snapshot's
//! copy, on the same key filesystem. That turns "snapshot #2" from a full
//! re-copy into a metadata-only operation — the ×1000 that makes frequent
//! backups viable.
//!
//! ```text
//! <key>/
//!   .usbackup/snapshots.json     manifest (replaces the `latest` symlink)
//!   backups/
//!     photos/
//!       2026-10-27_10-00-00/     snapshot 1: full copy
//!         img1.jpg
//!       2026-10-27_11-00-00/     snapshot 2: hard-links for unchanged
//!         img1.jpg  -> link to ../2026-10-27_10-00-00/img1.jpg
//!         img2.jpg  -> copy (changed)
//! ```
//!
//! ## When the volume cannot link (FAT32, exFAT)
//!
//! `hard_link` is the cheap primitive, and FAT32/exFAT do not have it. Rather
//! than rewrite the whole tree for every snapshot, an unchanged file is not
//! written at all: this snapshot's index records
//! `from: Some(<snapshot that owns the bytes>)` and nothing else. Reads
//! (`restore`, `verify`) follow that field; pruning moves the bytes into a
//! survivor before dropping a snapshot that still owned some. The cost is
//! that such a snapshot directory is not a complete mirror on its own — the
//! key needs `usbackup` to read the files it only points at.
//!
//! ## Manifest, not symlink
//!
//! The manifest (`snapshots.json`) records every snapshot (newest first). It
//! deliberately replaces the internal `latest` symlink the app used to create
//! (`backup.rs`) — that was an *internal* pointer, not user data, and removing
//! it fixes the Windows bug. The symlinks *in your source data* are a totally
//! different concern (§7a) and are preserved verbatim by [`crate::sync::symlink`].
//!
//! ## Reuses the engine
//!
//! Snapshot creation is a sync whose "destination" is a fresh directory and
//! whose unchanged files link from a **base** (the previous snapshot). So this
//! module builds the plan (via [`classify`], the same tolerant mtime+size
//! change detection) and hands it to the bounded two-class
//! [`SyncEngine`] with `base_root` pointed at the base snapshot. The engine
//! does the parallel work; this module owns the manifest, layout, and
//! retention.
//!
//! ## Retention
//!
//! Deleting a snapshot is `remove_dir_all` on its directory — the hard-links
//! from *other* snapshots to the same inodes stay intact, so survivors are
//! never disturbed (§8.5). On a link-less volume the doomed snapshot may be the
//! owner of bytes a survivor points at, so those bytes are copied into a
//! survivor (one `hard_link`, else a copy) and its pointer is cleared first.

use crate::sync::compare::{bytes_to_copy, classify, Action, PlanItem, Verdict};
use crate::sync::engine::{SyncEngine, PROGRESS_INTERVAL_MS};
use crate::sync::error::{Result, SyncError};
use crate::sync::filter::Filter;
use crate::sync::progress::{Phase, Progress, Stats};
use crate::sync::tree::{scan, scan_with, EntryMeta, TreeIndex};
use chrono::{DateTime, Utc};
use log::warn;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Directory (under the backup root) that holds the manifest.
pub const MANIFEST_DIR: &str = crate::sync::engine::SNAPSHOT_MANIFEST_DIR;
/// Manifest file name.
pub const MANIFEST_FILE: &str = "snapshots.json";
/// Directory (under the backup root) that holds snapshot subdirectories.
pub const BACKUPS_DIR: &str = crate::sync::engine::SNAPSHOT_BACKUPS_DIR;
/// Directory (under the manifest directory) that holds per-snapshot indexes.
pub const INDEX_DIR: &str = "indexes";
/// File name of one snapshot's index, inside [`INDEX_DIR`].
pub const INDEX_FILE: &str = "index.jsonl";
/// Copy of the index written *inside* the snapshot directory, so a snapshot
/// stays self-describing (and restorable) if the central index is lost.
pub const IN_SNAPSHOT_INDEX: &str = ".usbackup-index.jsonl";

/// Whether a path inside a snapshot is store metadata rather than user data
/// (the in-snapshot index copy). Such paths must never be restored, reported as
/// extras, or treated as a file of the base snapshot.
pub fn is_store_metadata(rel_path: &Path) -> bool {
    rel_path
        .components()
        .next()
        .map(|c| c.as_os_str().to_string_lossy().starts_with(".usbackup"))
        .unwrap_or(false)
}

/// The manifest: every snapshot, **newest first**.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotManifest {
    /// Snapshots ordered newest-first (`snapshots[0]` is the base for the next
    /// run). `default` (empty) is what a fresh key has.
    #[serde(default)]
    pub snapshots: Vec<SnapshotEntry>,
}

/// One recorded snapshot.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct SnapshotEntry {
    /// Directory name, e.g. `2026-10-27_10-00-00`.
    pub dir_name: String,
    /// Creation instant (UTC).
    pub created_at: DateTime<Utc>,
    /// Number of files (regular files + symlinks) in the snapshot.
    pub files: u64,
    /// Total bytes of regular-file data the snapshot represents.
    pub bytes: u64,
    /// Name of this snapshot's index file inside [`INDEX_DIR`]. `None` for
    /// snapshots created before indexes existed: they still load and prune.
    #[serde(default)]
    pub index: Option<String>,
}

/// One line of a snapshot index: a file, its length and its xxh3 hash.
///
/// xxh3 detects corruption (bit rot, a truncated copy). It is not a signature:
/// authenticity of the rules is the signed config's job.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct IndexLine {
    /// Path relative to the snapshot root, `/`-separated.
    pub path: String,
    /// Length in bytes.
    pub len: u64,
    /// xxh3 of the content, lowercase hex.
    pub xxh3: String,
    /// Modification time (ms since the Unix epoch), when known.
    ///
    /// A pointer snapshot has no local file to `stat`, so change detection
    /// compares the source against this instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_ms: Option<i64>,
    /// Snapshot directory that physically holds these bytes, when it is not
    /// this snapshot's own. Set on filesystems without hard links (FAT32,
    /// exFAT): the file is not copied again, the index just says where the
    /// previous snapshot's copy lives. `None` means "this snapshot owns it".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
}

/// Retention rules. A snapshot is **kept** if it satisfies *any* configured
/// rule (the union — you keep the last N *and* everything from the last D
/// days). With no rules, everything is kept.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetentionPolicy {
    /// Keep at least the N newest snapshots.
    pub keep_last: Option<usize>,
    /// Keep snapshots created within the last D days.
    pub keep_days: Option<u32>,
}

impl RetentionPolicy {
    /// Keep exactly the `n` newest snapshots.
    pub fn keep_last(n: usize) -> Self {
        RetentionPolicy {
            keep_last: Some(n),
            keep_days: None,
        }
    }

    /// Whether any rule is configured (no rules = keep everything).
    fn has_rules(&self) -> bool {
        self.keep_last.is_some() || self.keep_days.is_some()
    }
}

/// Summary of one [`SnapshotStore::create_snapshot`] run.
#[derive(Debug, Clone)]
pub struct SnapshotReport {
    /// Directory name of the snapshot that was created.
    pub dir_name: String,
    /// Engine stats (copied vs linked bytes, symlinks, errors).
    pub stats: Stats,
    /// Snapshot directories removed by retention.
    pub removed: Vec<String>,
}

/// A snapshot plan computed without writing anything (`--dry-run`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotPreview {
    /// Directory name the snapshot would get.
    pub dir_name: String,
    /// Files (regular files + symlinks) the snapshot would hold.
    pub files: u64,
    /// Bytes of regular-file data the snapshot would hold.
    pub bytes: u64,
    /// Bytes that would be copied rather than hard-linked from the base.
    pub to_copy: u64,
    /// Number of files that would be copied rather than linked.
    pub to_copy_files: u64,
    /// Number of files that would be left in the base snapshot and only
    /// referenced from this one's index (volume without hard links).
    pub to_point: u64,
    /// Snapshots the retention policy would delete once this one exists, oldest
    /// last. Empty when the policy keeps everything.
    pub would_remove: Vec<String>,
}

/// What the index writer needs to know about the snapshot this one builds on.
struct BaseSnapshot<'a> {
    /// Hashes the base recorded, by relative path.
    hashes: &'a HashMap<PathBuf, u64>,
    /// Directory name of the base, used when nothing better is known.
    name: Option<&'a str>,
    /// Snapshot that owns each of the base's files (itself, or the one it
    /// points at).
    owners: &'a HashMap<PathBuf, String>,
}

/// Intermediate state of [`SnapshotStore::prepare`].
struct Prepared {
    manifest: SnapshotManifest,
    src_index: TreeIndex,
    base_dir: Option<PathBuf>,
    /// Directory name of the base snapshot, recorded as the owner of files
    /// this snapshot only points at.
    base_name: Option<String>,
    /// For each of the base's files, the snapshot that actually owns the bytes.
    /// A pointer sheet's own pointer must be followed once, so a new pointer
    /// always names the owner and chains stay one hop deep.
    base_owners: HashMap<PathBuf, String>,
    dir_name: String,
    plan: Vec<PlanItem>,
    now: DateTime<Utc>,
}

/// The on-key snapshot layout: where snapshot directories live and where the
/// manifest is read/written (design §8.1).
#[derive(Debug, Clone)]
pub struct SnapshotStore {
    /// Root that contains one directory per snapshot.
    pub backups_dir: PathBuf,
    /// Path of `snapshots.json`.
    pub manifest_path: PathBuf,
    /// Exclusions applied to every snapshot this store creates (the rule's
    /// `--exclude` patterns plus a local `.gitignore`). [`Filter::none`] means
    /// "copy everything", the behaviour before this field existed.
    filter: Filter,
    /// Tunable engine knobs applied to the snapshot copy.
    engine_params: crate::sync::engine::EngineParams,
    /// Durability applied to the snapshot copy (default
    /// [`crate::sync::Durability::BatchedFinal`]).
    durability: crate::sync::Durability,
    /// Free-space query for the snapshot volume. A field (rather than a direct
    /// call) so tests can force a full volume without a real one.
    free_bytes_fn: fn(&Path) -> u64,
    /// Whether the volume can hard-link. `None` probes once on first use;
    /// tests pin it to exercise both layouts.
    hard_links: Option<bool>,
    /// Progress sink for the copy phase, shared with the inner engine.
    progress: Option<Sink>,
}

/// A progress callback that can be cloned into the inner engine. `Arc` keeps
/// [`SnapshotStore`] cloneable; the manual `Debug` keeps its derive working,
/// since a closure is not `Debug`.
#[derive(Clone)]
struct Sink(Arc<dyn Fn(&crate::sync::Progress) + Send + Sync>);

impl std::fmt::Debug for Sink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Sink(..)")
    }
}

/// Actions the index records with a hash; a directory or a symlink has none.
fn indexed(action: &Action) -> bool {
    matches!(action, Action::Copy | Action::LinkOrCopy | Action::Pointer)
}

/// What one snapshot run costs, so the bar can cover both passes: the copy the
/// engine does, then the hashing pass that reads the new files back off the
/// key. Both totals are fixed before the copy starts, which is what keeps the
/// bar from jumping backwards when the index pass begins.
#[derive(Debug, Clone, Copy, Default)]
struct RunTotals {
    copy_files: u64,
    copy_bytes: u64,
    index_files: u64,
    index_bytes: u64,
}

impl RunTotals {
    /// `base_hashes` decides what the index pass will actually read: a linked
    /// or pointed file inherits the base hash and costs nothing.
    fn of(plan: &[PlanItem], base_hashes: &HashMap<PathBuf, u64>) -> Self {
        let mut totals = RunTotals {
            // Mirrors the engine's own counters, so the copy phase ends
            // exactly where the index phase starts.
            copy_files: plan
                .iter()
                .filter(|i| !matches!(i.action, Action::Skip | Action::CreateDir))
                .count() as u64,
            copy_bytes: bytes_to_copy(plan),
            ..RunTotals::default()
        };
        for item in plan.iter().filter(|i| indexed(&i.action)) {
            if item.action == Action::Copy || !base_hashes.contains_key(item.rel_path.as_ref()) {
                totals.index_files += 1;
                totals.index_bytes += item.meta.len;
            }
        }
        totals
    }

    fn files_total(&self) -> u64 {
        self.copy_files + self.index_files
    }

    fn bytes_total(&self) -> u64 {
        self.copy_bytes + self.index_bytes
    }
}

/// At most one callback per [`PROGRESS_INTERVAL_MS`], plus the first one, so a
/// 100k-file pass does not format 100k messages.
struct Throttle {
    started: Instant,
    last_ms: AtomicU64,
}

impl Throttle {
    fn new() -> Self {
        Throttle {
            started: Instant::now(),
            last_ms: AtomicU64::new(u64::MAX),
        }
    }

    fn due(&self) -> bool {
        let now = self.started.elapsed().as_millis() as u64;
        let last = self.last_ms.load(Ordering::Relaxed);
        if last != u64::MAX && now.saturating_sub(last) < PROGRESS_INTERVAL_MS {
            return false;
        }
        self.last_ms
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }
}

/// Reports the initial walk, so the bar shows something before the copy has
/// anything to report. The total is the previous snapshot's file count: the
/// same folder, so a good estimate, and the one number available without
/// walking the tree twice.
struct ScanSink<'a> {
    sink: Option<&'a Sink>,
    estimate: u64,
    seen: AtomicU64,
    throttle: Throttle,
}

impl<'a> ScanSink<'a> {
    fn new(sink: Option<&'a Sink>, estimate: u64) -> Self {
        ScanSink {
            sink,
            estimate,
            seen: AtomicU64::new(0),
            throttle: Throttle::new(),
        }
    }

    fn advance(&self, seen: u64) {
        self.seen.store(seen, Ordering::Relaxed);
        if self.sink.is_some() && self.throttle.due() {
            self.emit(seen);
        }
    }

    /// Push the count the walk ended on, which the throttle may have skipped.
    fn finish(&self) {
        self.emit(self.seen.load(Ordering::Relaxed));
    }

    fn emit(&self, seen: u64) {
        let Some(sink) = self.sink else { return };
        (sink.0)(&Progress {
            // No run totals yet: what the copy will cost is still unknown, so
            // the caller must not read a percentage out of this.
            files_done: 0,
            files_total: 0,
            bytes_done: 0,
            bytes_total: 0,
            phase_done: seen,
            // Zero means "no estimate": a first snapshot has nothing to
            // compare against, and the caller then prints the count alone.
            phase_total: if self.estimate == 0 {
                0
            } else {
                self.estimate.max(seen)
            },
            phase: Phase::Scan,
            current_file: None,
        });
    }
}

/// Reports the hashing pass on the same bar as the copy, throttled like the
/// engine so a 100k-file index does not format 100k messages.
struct IndexSink<'a> {
    sink: Option<&'a Sink>,
    totals: RunTotals,
    files: AtomicU64,
    bytes: AtomicU64,
    throttle: Throttle,
}

impl<'a> IndexSink<'a> {
    fn new(sink: Option<&'a Sink>, totals: RunTotals) -> Self {
        IndexSink {
            sink,
            totals,
            files: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            throttle: Throttle::new(),
        }
    }

    /// Record one file read for its hash.
    fn advance(&self, len: u64) {
        if self.sink.is_none() {
            return;
        }
        let files = self.files.fetch_add(1, Ordering::Relaxed) + 1;
        let bytes = self.bytes.fetch_add(len, Ordering::Relaxed) + len;
        if self.throttle.due() {
            self.emit(files, bytes);
        }
    }

    /// Push the last state, so the bar lands on 100 % even when the pass ends
    /// inside a throttle window.
    fn finish(&self) {
        self.emit(
            self.files.load(Ordering::Relaxed),
            self.bytes.load(Ordering::Relaxed),
        );
    }

    fn emit(&self, files: u64, bytes: u64) {
        let Some(sink) = self.sink else { return };
        (sink.0)(&Progress {
            files_done: self.totals.copy_files + files,
            files_total: self.totals.files_total(),
            bytes_done: self.totals.copy_bytes + bytes,
            bytes_total: self.totals.bytes_total(),
            phase_done: files,
            phase_total: self.totals.index_files,
            phase: Phase::Index,
            current_file: None,
        });
    }
}

impl SnapshotStore {
    /// Layout under `root` (the backup destination root):
    /// `root/backups/` for snapshots, `root/.usbackup/snapshots.json` for the
    /// manifest.
    pub fn new(root: &Path) -> Self {
        SnapshotStore {
            backups_dir: root.join(BACKUPS_DIR),
            manifest_path: root.join(MANIFEST_DIR).join(MANIFEST_FILE),
            filter: Filter::none(),
            engine_params: crate::sync::engine::EngineParams::default(),
            durability: crate::sync::Durability::default(),
            free_bytes_fn: crate::tune::free_bytes,
            hard_links: None,
            progress: None,
        }
    }

    /// Report progress to `sink` (the CLI's progress bar): the copy, then the
    /// hashing pass, on one monotonic scale. The initial scan is not reported.
    pub fn with_progress(
        mut self,
        sink: Arc<dyn Fn(&crate::sync::Progress) + Send + Sync>,
    ) -> Self {
        self.progress = Some(Sink(sink));
        self
    }

    /// Force the link capability instead of probing the volume (tests, and a
    /// user who knows their filesystem better than the probe).
    pub fn with_hard_links(mut self, capable: bool) -> Self {
        self.hard_links = Some(capable);
        self
    }

    /// Whether unchanged files can be hard-linked from the base snapshot.
    ///
    /// When they cannot (FAT32, exFAT), the snapshot records a pointer in its
    /// index instead of rewriting the file — the whole point of manifest mode.
    ///
    /// The probe creates two temporary files, so it runs in the closest
    /// existing ancestor when the store does not exist yet: `--dry-run` must
    /// not create the store, and a first snapshot copies everything anyway.
    pub fn link_capable(&self) -> bool {
        if let Some(v) = self.hard_links {
            return v;
        }
        let mut probe = self.backups_dir.as_path();
        let dir = loop {
            if probe.is_dir() {
                break probe;
            }
            match probe.parent() {
                // Nothing exists on the way up: assume the common case, the
                // first snapshot copies everything regardless.
                None => return true,
                Some(parent) if parent.as_os_str().is_empty() => return true,
                Some(parent) => probe = parent,
            }
        };
        crate::sync::link::supports_hardlinks(dir)
    }

    /// Set the exclusions applied to snapshots this store creates. Without
    /// this, an incremental backup would ignore `--exclude`/`.gitignore` and
    /// snapshot files a filtered rsync would have skipped.
    pub fn with_filter(mut self, filter: Filter) -> Self {
        self.filter = filter;
        self
    }

    /// Apply a bundle of tunable engine knobs.
    pub fn with_params(mut self, params: crate::sync::engine::EngineParams) -> Self {
        self.engine_params = params;
        self
    }
    /// Override the free-space query (tests only).
    pub fn with_free_bytes(mut self, f: fn(&Path) -> u64) -> Self {
        self.free_bytes_fn = f;
        self
    }

    /// Alias for [`SnapshotStore::with_params`].
    pub fn with_engine_params(self, params: crate::sync::engine::EngineParams) -> Self {
        self.with_params(params)
    }

    /// Choose when the snapshot copy forces data to the device.
    pub fn with_durability(mut self, durability: crate::sync::Durability) -> Self {
        self.durability = durability;
        self
    }

    /// Where the index of snapshot `dir_name` lives.
    pub fn index_path(&self, dir_name: &str) -> PathBuf {
        self.manifest_path
            .parent()
            .unwrap_or(Path::new("."))
            .join(INDEX_DIR)
            .join(format!("{}.jsonl", dir_name))
    }

    /// Directory that physically holds the bytes of `line` in `entry`.
    ///
    /// A file this snapshot owns lives in its own directory; a pointer line
    /// names the snapshot that does.
    pub fn owner_dir(&self, entry: &SnapshotEntry, line: &IndexLine) -> PathBuf {
        match &line.from {
            Some(owner) => self.backups_dir.join(owner),
            None => self.backups_dir.join(&entry.dir_name),
        }
    }

    /// Hash the files of a finished snapshot and write its index.
    ///
    /// The plan says what happened to each file, so this needs no rescan. A
    /// file linked from the base snapshot shares its inode and therefore its
    /// content: its hash is taken from the base index instead of reading the
    /// key again, which makes an incremental snapshot of an unchanged tree do
    /// no reads at all. Only copied files are hashed, in parallel.
    fn write_index(
        &self,
        dir_name: &str,
        snapshot_dir: &Path,
        plan: &[PlanItem],
        base: BaseSnapshot<'_>,
        src_root: &Path,
        totals: &RunTotals,
    ) -> Result<String> {
        let progress = IndexSink::new(self.progress.as_ref(), *totals);
        let lines: Vec<IndexLine> = plan
            .par_iter()
            .filter(|item| indexed(&item.action))
            .map(|item| {
                let pointer = item.action == Action::Pointer;
                // Only a file we did not write inherits the base hash; a copied
                // file has new content and must be read, even when the path is
                // in the base index (that is the "unchanged name, changed
                // content" case).
                let reused = pointer || item.action == Action::LinkOrCopy;
                let hash = match base.hashes.get(item.rel_path.as_ref()).filter(|_| reused) {
                    Some(hash) => *hash,
                    None => {
                        // A pointer has no bytes of its own; the source holds
                        // the same content, and reading it beats reading the
                        // key. This only happens when the base predates
                        // indexes.
                        let root = if pointer { src_root } else { snapshot_dir };
                        let path = root.join(item.rel_path.as_ref());
                        let hash = crate::sync::digest::hash_file(&path)
                            .map_err(|e| SyncError::io(&path, e))?
                            .0;
                        progress.advance(item.meta.len);
                        hash
                    }
                };
                Ok(IndexLine {
                    path: item.rel_path.to_string_lossy().replace('\\', "/"),
                    len: item.meta.len,
                    mtime_ms: item
                        .meta
                        .mtime
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()
                        .map(|d| d.as_millis() as i64),
                    xxh3: format!("{:016x}", hash),
                    from: if pointer {
                        base.owners
                            .get(item.rel_path.as_ref())
                            .cloned()
                            .or_else(|| base.name.map(str::to_string))
                    } else {
                        None
                    },
                })
            })
            .collect::<Result<Vec<_>>>()?;
        progress.finish();
        // The index is a text file a user may diff between snapshots, and a
        // HashMap's order is not: `write_index_lines` sorts.
        self.write_index_lines(dir_name, &lines)?;
        Ok(INDEX_FILE.to_string())
    }

    /// Hashes recorded for the newest snapshot, keyed by relative path.
    ///
    /// Empty when there is no base snapshot or it predates indexes: the caller
    /// then hashes every file, which is what used to happen every time.
    fn base_hashes(&self, manifest: &SnapshotManifest) -> HashMap<PathBuf, u64> {
        let Some(entry) = manifest.snapshots.first() else {
            return HashMap::new();
        };
        match self.load_index(entry) {
            Ok(Some(lines)) => lines
                .into_iter()
                .filter_map(|line| {
                    let hash = u64::from_str_radix(&line.xxh3, 16).ok()?;
                    Some((PathBuf::from(line.path), hash))
                })
                .collect(),
            _ => HashMap::new(),
        }
    }

    /// Load the index of `entry`, or `None` when it predates indexes.
    ///
    /// Falls back to the copy stored inside the snapshot directory when the
    /// central index is gone, so a damaged `.usbackup/` never makes a snapshot
    /// unreadable.
    pub fn load_index(&self, entry: &SnapshotEntry) -> Result<Option<Vec<IndexLine>>> {
        if entry.index.is_none() {
            return Ok(None);
        }
        let central = self.index_path(&entry.dir_name);
        let inside = self
            .backups_dir
            .join(&entry.dir_name)
            .join(IN_SNAPSHOT_INDEX);
        let (path, text) = match fs::read_to_string(&central) {
            Ok(text) => (central, text),
            Err(e) if e.kind() == io::ErrorKind::NotFound && inside.is_file() => {
                let text = fs::read_to_string(&inside).map_err(|e| SyncError::io(&inside, e))?;
                (inside, text)
            }
            Err(e) => return Err(SyncError::io(&central, e)),
        };
        let mut lines = Vec::new();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            lines.push(serde_json::from_str(line).map_err(|e| {
                SyncError::io(&path, io::Error::new(io::ErrorKind::InvalidData, e))
            })?);
        }
        Ok(Some(lines))
    }

    /// Read the manifest; a missing file is a fresh, empty manifest.
    pub fn load(&self) -> Result<SnapshotManifest> {
        match fs::read_to_string(&self.manifest_path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| {
                SyncError::io(
                    &self.manifest_path,
                    io::Error::new(io::ErrorKind::InvalidData, e),
                )
            }),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(SnapshotManifest::default()),
            Err(e) => Err(SyncError::io(&self.manifest_path, e)),
        }
    }

    /// Write the manifest atomically (temp file + rename), so a crash never
    /// leaves a half-written manifest.
    pub fn save(&self, manifest: &SnapshotManifest) -> Result<()> {
        if let Some(parent) = self.manifest_path.parent() {
            fs::create_dir_all(parent).map_err(|e| SyncError::io(parent, e))?;
        }
        let json = serde_json::to_string_pretty(manifest)
            .map_err(|e| SyncError::io(&self.manifest_path, io::Error::other(e)))?;
        let mut tmp = self.manifest_path.as_os_str().to_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        fs::write(&tmp, &json).map_err(|e| SyncError::io(&tmp, e))?;
        fs::rename(&tmp, &self.manifest_path).map_err(|e| SyncError::io(&self.manifest_path, e))?;
        Ok(())
    }

    /// The newest snapshot as `(entry, full directory path)`, if any.
    pub fn latest(&self) -> Result<Option<(SnapshotEntry, PathBuf)>> {
        let manifest = self.load()?;
        Ok(manifest
            .snapshots
            .first()
            .map(|e| (e.clone(), self.backups_dir.join(&e.dir_name))))
    }

    /// A directory name for `now` that is not already used (in the manifest or
    /// on disk). Collisions happen when two snapshots land in the same second,
    /// so a `_2`, `_3`, … suffix is appended until it is free.
    fn unique_dir_name(&self, manifest: &SnapshotManifest, now: DateTime<Utc>) -> String {
        let base = now.format("%Y-%m-%d_%H-%M-%S").to_string();
        let mut name = base.clone();
        let mut n = 1;
        let taken = |nm: &str| {
            manifest.snapshots.iter().any(|s| s.dir_name == nm)
                || self.backups_dir.join(nm).exists()
        };
        while taken(&name) {
            n += 1;
            name = format!("{base}_{n}");
        }
        name
    }

    /// Everything a snapshot needs, computed without touching the disk.
    fn prepare(&self, src_root: &Path) -> Result<Prepared> {
        let manifest = self.load()?;

        // The base is the newest snapshot that still exists on disk.
        let base_dir = manifest
            .snapshots
            .first()
            .map(|e| self.backups_dir.join(&e.dir_name))
            .filter(|p| p.is_dir());

        // Source and base are independent trees that both only stat: walking
        // them at the same time halves the wait on a cold cache. Only the
        // source is reported: it is what the user asked to back up, and the
        // two walks overlap in time anyway.
        let scan_sink = ScanSink::new(
            self.progress.as_ref(),
            manifest.snapshots.first().map(|e| e.files).unwrap_or(0),
        );
        let (src_index, base_index) = std::thread::scope(|scope| {
            let base = scope.spawn(|| match &base_dir {
                Some(d) => scan(d),
                None => Ok(TreeIndex::default()),
            });
            let src = scan_with(src_root, |seen| scan_sink.advance(seen));
            scan_sink.finish();
            let base = base.join().unwrap_or_else(|_| {
                Err(SyncError::io(
                    base_dir.as_deref().unwrap_or(src_root),
                    io::Error::other("base scan panicked"),
                ))
            });
            (src, base)
        });
        let mut src_index = src_index?;
        let mut base_index = base_index?;
        // The in-snapshot index copy is store metadata, not a file of the tree.
        src_index.retain(|meta| !is_store_metadata(&meta.rel_path));
        base_index.retain(|meta| !is_store_metadata(&meta.rel_path));
        // Drop excluded entries (the rule's --exclude patterns and .gitignore)
        // so a snapshot mirrors what a filtered rsync incremental would copy.
        // Filtering the index -- not the plan -- keeps the manifest's
        // files/bytes counts below describing the snapshot's real content.
        let mut excluded_cache = crate::sync::filter::ExclusionCache::default();
        src_index.retain(|meta| {
            !self
                .filter
                .is_excluded_deep_cached(&meta.rel_path, meta.is_dir, &mut excluded_cache)
        });

        let pointers = !self.link_capable();
        // A pointer snapshot leaves the files where they are, so the base scan
        // no longer sees them. The base *index* knows their length and mtime,
        // which is what change detection needs: without this every pointer
        // snapshot would look like a tree full of new files.
        let mut base_owners: HashMap<PathBuf, String> = HashMap::new();
        if pointers {
            if let Some(entry) = manifest.snapshots.first() {
                for line in self.load_index(entry)?.unwrap_or_default() {
                    let rel = PathBuf::from(&line.path);
                    base_owners.insert(
                        rel.clone(),
                        line.from.clone().unwrap_or_else(|| entry.dir_name.clone()),
                    );
                    if base_index.get(rel.as_path()).is_some() {
                        continue;
                    }
                    let Some(ms) = line.mtime_ms else { continue };
                    let mtime =
                        std::time::UNIX_EPOCH + std::time::Duration::from_millis(ms.max(0) as u64);
                    base_index.insert(EntryMeta::file_at(rel.as_path(), line.len, mtime));
                }
            }
        }

        let now = Utc::now();
        let dir_name = self.unique_dir_name(&manifest, now);
        let base_name = manifest.snapshots.first().map(|e| e.dir_name.clone());
        // No hard links (FAT32, exFAT): an unchanged file is not rewritten,
        // this snapshot's index just points at the base's copy.
        let plan = build_snapshot_plan(&src_index, &base_index, pointers);
        Ok(Prepared {
            manifest,
            src_index,
            base_dir,
            base_name,
            base_owners,
            dir_name,
            plan,
            now,
        })
    }

    /// What [`SnapshotStore::create_snapshot`] would do, without doing it.
    ///
    /// Used by `--dry-run`: no directory, no manifest entry, no retention. The
    /// snapshots `policy` would delete are reported, not deleted.
    pub fn preview(&self, src_root: &Path, policy: &RetentionPolicy) -> Result<SnapshotPreview> {
        let prepared = self.prepare(src_root)?;
        let files = prepared.src_index.iter().filter(|e| !e.is_dir).count() as u64;
        let bytes = prepared
            .src_index
            .iter()
            .filter(|e| !e.is_dir && !e.is_symlink)
            .map(|e| e.len)
            .sum();

        // Retention counts the snapshot this run would add, so ask it about the
        // manifest as it will be, not as it is: `keep_last(1)` deletes the
        // current newest even though nothing is over the limit today.
        let mut simulated = prepared.manifest.clone();
        simulated.snapshots.insert(
            0,
            SnapshotEntry {
                dir_name: prepared.dir_name.clone(),
                created_at: Utc::now(),
                files,
                bytes,
                index: None,
            },
        );
        let would_remove = self
            .retention_indices(&simulated, policy)
            .into_iter()
            .map(|i| simulated.snapshots[i].dir_name.clone())
            .collect();

        Ok(SnapshotPreview {
            dir_name: prepared.dir_name,
            files,
            bytes,
            to_copy: bytes_to_copy(&prepared.plan),
            to_copy_files: prepared
                .plan
                .iter()
                .filter(|p| p.action == Action::Copy)
                .count() as u64,
            to_point: prepared
                .plan
                .iter()
                .filter(|p| p.action == Action::Pointer)
                .count() as u64,
            would_remove,
        })
    }

    /// Create a new snapshot of `src_root` and apply `policy`.
    ///
    /// The newest existing snapshot is the **base**: files unchanged against it
    /// (same size, mtime within tolerance — via [`classify`]) are hard-linked;
    /// everything else is copied from the source. Directories and symlinks are
    /// created/recreated by the engine as in a normal sync.
    pub fn create_snapshot(
        &self,
        src_root: &Path,
        policy: &RetentionPolicy,
    ) -> Result<SnapshotReport> {
        let Prepared {
            mut manifest,
            src_index,
            base_dir,
            base_name,
            base_owners,
            dir_name,
            plan,
            now,
        } = self.prepare(src_root)?;
        let new_dir = self.backups_dir.join(&dir_name);
        fs::create_dir_all(&new_dir).map_err(|e| SyncError::io(&new_dir, e))?;

        if let crate::sync::SpaceVerdict::Short { needed, free } = crate::sync::preflight::verdict(
            bytes_to_copy(&plan),
            (self.free_bytes_fn)(&self.backups_dir),
        ) {
            // Nothing was copied yet, but the empty directory was created: do
            // not leave it behind, or it would look like a snapshot.
            if let Err(e) = fs::remove_dir_all(&new_dir) {
                warn!("Failed to remove empty snapshot {:?}: {}", new_dir, e);
            }
            return Err(SyncError::NoSpace {
                path: self.backups_dir.clone(),
                needed,
                free,
            });
        }

        // Read before the copy: it decides how much of the index pass will
        // have to read files, so the bar's totals can be fixed up front.
        let base_hashes = self.base_hashes(&manifest);
        let totals = RunTotals::of(&plan, &base_hashes);

        let mut engine = SyncEngine {
            base_root: base_dir,
            durability: self.durability,
            ..SyncEngine::default()
        }
        .with_params(self.engine_params);
        if let Some(sink) = &self.progress {
            let sink = Arc::clone(&sink.0);
            // The engine only knows the copy; report it against the combined
            // total so the index pass can carry on from where it stopped.
            engine.progress = Some(Box::new(move |p| {
                sink(&Progress {
                    files_done: p.files_done,
                    files_total: totals.files_total(),
                    bytes_done: p.bytes_done,
                    bytes_total: totals.bytes_total(),
                    phase_done: p.phase_done,
                    phase_total: p.phase_total,
                    phase: p.phase,
                    current_file: p.current_file.clone(),
                });
            }));
        }
        let stats = engine.execute(src_root, &new_dir, &plan)?;
        if stats.errors > 0 {
            // The snapshot is incomplete: never record it as the base for a
            // later run, and do not leave an untracked directory behind.
            if let Err(e) = fs::remove_dir_all(&new_dir) {
                warn!("Failed to remove partial snapshot {:?}: {}", new_dir, e);
            }
            return Err(SyncError::PartialFailure {
                count: stats.errors as usize,
            });
        }

        // Hash what landed on the key: the index is what `usbackup verify`
        // re-reads later, and what makes bit rot visible. Linked files inherit
        // the base index's hash, so this is mostly free for an unchanged tree.
        let index = match self.write_index(
            &dir_name,
            &new_dir,
            &plan,
            BaseSnapshot {
                hashes: &base_hashes,
                name: base_name.as_deref(),
                owners: &base_owners,
            },
            src_root,
            &totals,
        ) {
            Ok(name) => Some(name),
            Err(e) => {
                if let Err(rm) = fs::remove_dir_all(&new_dir) {
                    warn!("Failed to remove unindexed snapshot {:?}: {}", new_dir, rm);
                }
                return Err(e);
            }
        };

        // Record the new snapshot: total files/bytes describe the snapshot's
        // content (independent of how much was linked vs copied this run).
        let entry = SnapshotEntry {
            dir_name: dir_name.clone(),
            created_at: now,
            files: src_index.iter().filter(|e| !e.is_dir).count() as u64,
            bytes: src_index
                .iter()
                .filter(|e| !e.is_dir && !e.is_symlink)
                .map(|e| e.len)
                .sum(),
            index,
        };
        manifest.snapshots.insert(0, entry);
        // Durably record the new snapshot before retention touches anything, so
        // a retention failure can never orphan it.
        self.save(&manifest)?;

        let removed = self.apply_retention(&mut manifest, policy)?;
        self.save(&manifest)?;

        Ok(SnapshotReport {
            dir_name,
            stats,
            removed,
        })
    }

    /// Indices (descending) of snapshots to remove under `policy`.
    fn retention_indices(
        &self,
        manifest: &SnapshotManifest,
        policy: &RetentionPolicy,
    ) -> Vec<usize> {
        if !policy.has_rules() {
            return Vec::new(); // no rules -> keep everything
        }
        let now = Utc::now();
        let mut remove = Vec::new();
        for (i, snap) in manifest.snapshots.iter().enumerate() {
            let mut keep = false;
            if let Some(last) = policy.keep_last {
                if i < last {
                    keep = true; // snapshots are newest-first
                }
            }
            if let Some(days) = policy.keep_days {
                let age_days = now.signed_duration_since(snap.created_at).num_days();
                if age_days <= i64::from(days) {
                    keep = true;
                }
            }
            if !keep {
                remove.push(i);
            }
        }
        remove.reverse(); // remove from the tail so earlier indices stay valid
        remove
    }

    /// Remove over-retention snapshots (directories + manifest entries) and
    /// return the removed directory names. Descending order keeps indices valid;
    /// a directory is only dropped from the manifest after its removal
    /// succeeds, so a failure never leaves an untracked orphan.
    pub fn apply_retention(
        &self,
        manifest: &mut SnapshotManifest,
        policy: &RetentionPolicy,
    ) -> Result<Vec<String>> {
        let mut removed = Vec::new();
        for i in self.retention_indices(manifest, policy) {
            let gone = manifest.snapshots[i].clone();
            // Newer snapshots may only *point* at this one's files: move the
            // references before the bytes disappear.
            self.detach_pointers(manifest, &gone)?;
            let dir = self.backups_dir.join(&gone.dir_name);
            match fs::remove_dir_all(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {} // already gone
                Err(e) => return Err(SyncError::io(&dir, e)),       // entry stays: dir still exists
            }
            manifest.snapshots.remove(i);
            // The index is metadata for a directory that no longer exists.
            let index = self.index_path(&gone.dir_name);
            match fs::remove_file(&index) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => warn!("Failed to remove index {:?}: {}", index, e),
            }
            removed.push(gone.dir_name);
        }
        Ok(removed)
    }

    /// Make every survivor stop pointing at `gone`, before its directory is
    /// deleted.
    ///
    /// Two cases, and only the second writes data:
    ///
    /// * `gone` itself only pointed at an older snapshot: the survivor's
    ///   pointer is redirected there — a text edit.
    /// * `gone` owned the bytes: they are moved into the survivor (hard link
    ///   where possible, a copy otherwise) and the survivor owns them from then
    ///   on. With `keep_last(N)` this happens once every N snapshots, for the
    ///   data the oldest snapshot still held.
    ///
    /// On failure nothing is removed and `gone` stays recorded, so a full disk
    /// cannot turn a prune into data loss.
    fn detach_pointers(&self, manifest: &SnapshotManifest, gone: &SnapshotEntry) -> Result<()> {
        let gone_dir = self.backups_dir.join(&gone.dir_name);
        let gone_owner: HashMap<String, Option<String>> = match self.load_index(gone)? {
            Some(lines) => lines
                .into_iter()
                .map(|line| (line.path, line.from))
                .collect(),
            None => HashMap::new(),
        };

        let mut buf = vec![0u8; 1024 * 1024];
        for entry in &manifest.snapshots {
            if entry.dir_name == gone.dir_name {
                continue;
            }
            let Some(lines) = self.load_index(entry)? else {
                continue;
            };
            if !lines
                .iter()
                .any(|line| line.from.as_deref() == Some(gone.dir_name.as_str()))
            {
                continue;
            }

            let mut updated = lines.clone();
            let mut dirty = false;
            for line in &mut updated {
                if line.from.as_deref() != Some(gone.dir_name.as_str()) {
                    continue;
                }
                dirty = true;
                match gone_owner.get(&line.path) {
                    // The doomed snapshot did not own the bytes: follow its
                    // pointer, one text edit, no I/O on the key.
                    Some(Some(older)) => line.from = Some(older.clone()),
                    // It owned them: the survivor takes them over.
                    _ => {
                        let src = gone_dir.join(&line.path);
                        let dst = self.backups_dir.join(&entry.dir_name).join(&line.path);
                        if let Some(parent) = dst.parent() {
                            fs::create_dir_all(parent).map_err(|e| SyncError::io(parent, e))?;
                        }
                        if fs::hard_link(&src, &dst).is_err() {
                            crate::sync::copy::copy_file_atomic(&src, &dst, &mut buf)?;
                        }
                        line.from = None;
                    }
                }
            }
            if dirty {
                self.write_index_lines(&entry.dir_name, &updated)?;
            }
        }
        Ok(())
    }

    /// Serialise `lines` as snapshot `dir_name`'s index (central copy plus the
    /// in-snapshot copy).
    fn write_index_lines(&self, dir_name: &str, lines: &[IndexLine]) -> Result<()> {
        let mut sorted = lines.to_vec();
        sorted.sort_by(|a, b| a.path.cmp(&b.path));
        let json: String = sorted
            .iter()
            .map(|l| serde_json::to_string(l).map(|s| s + "\n"))
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| SyncError::io(&self.manifest_path, io::Error::other(e)))?;
        let path = self.index_path(dir_name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| SyncError::io(parent, e))?;
        }
        let tmp = path.with_extension("jsonl.tmp");
        fs::write(&tmp, &json).map_err(|e| SyncError::io(&tmp, e))?;
        fs::rename(&tmp, &path).map_err(|e| SyncError::io(&path, e))?;
        let inside = self.backups_dir.join(dir_name).join(IN_SNAPSHOT_INDEX);
        if let Err(e) = fs::write(&inside, &json) {
            warn!("Failed to write in-snapshot index {:?}: {}", inside, e);
        }
        Ok(())
    }
}

/// Build the snapshot plan from the source and base indices: directories are
/// created, symlinks recreated, files hard-linked when unchanged against the
/// base and copied otherwise.
///
/// With `pointers`, an unchanged file becomes [`Action::Pointer`] instead of a
/// link: nothing is written, the index records the base snapshot as the owner
/// of the bytes. That is how a filesystem without hard links still gets an
/// incremental snapshot.
pub fn build_snapshot_plan(
    src_index: &TreeIndex,
    base_index: &TreeIndex,
    pointers: bool,
) -> Vec<PlanItem> {
    src_index
        .iter()
        .map(|entry| {
            let action = if entry.is_dir {
                Action::CreateDir
            } else if entry.is_symlink {
                Action::Symlink
            } else if classify(entry, base_index.get(&entry.rel_path)) == Verdict::Unchanged {
                // Same size + mtime vs the base snapshot: link it, don't copy.
                if pointers {
                    Action::Pointer
                } else {
                    Action::LinkOrCopy
                }
            } else {
                Action::Copy
            };
            PlanItem {
                rel_path: entry.rel_path.clone(),
                meta: entry.clone(),
                action,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// Runs one snapshot and returns every event its sink saw.
    fn snapshot_events(root: &Path, src: &Path) -> Vec<crate::sync::Progress> {
        let seen: Arc<std::sync::Mutex<Vec<crate::sync::Progress>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        SnapshotStore::new(root)
            .with_progress(Arc::new(move |p: &crate::sync::Progress| {
                sink.lock().unwrap().push(p.clone());
            }))
            .create_snapshot(src, &RetentionPolicy::default())
            .unwrap();
        let events = seen.lock().unwrap().clone();
        events
    }

    /// The scan has no percentage to give, but it can say how far along it is
    /// against what the same folder held last time.
    #[test]
    fn the_scan_reports_a_count_and_an_estimate_from_the_last_snapshot() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();

        let first = snapshot_events(dir.path(), &src);
        let scan: Vec<&crate::sync::Progress> =
            first.iter().filter(|p| p.phase == Phase::Scan).collect();
        assert!(!scan.is_empty(), "the walk must report");
        assert!(
            scan.iter().all(|p| p.phase_total == 0),
            "no previous snapshot, so no estimate"
        );
        let counted = scan.last().unwrap().phase_done;
        assert!(counted >= 3, "{:?}", scan.last());

        let second = snapshot_events(dir.path(), &src);
        let scan: Vec<&crate::sync::Progress> =
            second.iter().filter(|p| p.phase == Phase::Scan).collect();
        assert!(!scan.is_empty());
        assert!(
            scan.iter().all(|p| p.phase_total >= counted),
            "the manifest's file count is the estimate: {:?}",
            scan.last()
        );
        assert_eq!(scan.last().unwrap().phase_done, counted, "same folder");
    }

    #[test]
    fn a_snapshot_reports_copy_progress() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();

        let seen: Arc<std::sync::Mutex<Vec<crate::sync::Progress>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let store = SnapshotStore::new(dir.path()).with_progress(Arc::new(
            move |p: &crate::sync::Progress| {
                sink.lock().unwrap().push(p.clone());
            },
        ));
        store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();

        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty(), "the copy phase must report progress");
        let last = seen.last().unwrap();
        // Three files plus the symlink on unix, three files on Windows, and
        // every copied file is hashed again by the index pass.
        assert!(last.files_total >= 6, "{:?}", last);
        assert_eq!(last.files_done, last.files_total, "the run completes");
        assert_eq!(last.percent(), 100);
    }

    /// The copy and the hashing pass share one bar: the index pass used to run
    /// in silence, leaving the bar at 100 % for minutes on a key.
    #[test]
    fn the_index_pass_continues_the_bar_instead_of_restarting_it() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();

        let seen: Arc<std::sync::Mutex<Vec<crate::sync::Progress>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let store = SnapshotStore::new(dir.path()).with_progress(Arc::new(
            move |p: &crate::sync::Progress| {
                sink.lock().unwrap().push(p.clone());
            },
        ));
        store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();

        let seen = seen.lock().unwrap();
        let phases: Vec<Phase> = seen.iter().map(|p| p.phase).collect();
        assert_eq!(phases.first(), Some(&Phase::Scan), "{phases:?}");
        assert_eq!(phases.last(), Some(&Phase::Index), "{phases:?}");
        // Scan, then copy, then index: never back to an earlier pass.
        let rank = |p: Phase| match p {
            Phase::Scan => 0,
            Phase::Copy => 1,
            Phase::Index => 2,
        };
        assert!(
            phases.windows(2).all(|w| rank(w[0]) <= rank(w[1])),
            "{phases:?}"
        );

        let mut previous = 0;
        for p in seen.iter() {
            assert!(
                p.percent() >= previous,
                "the bar went backwards: {previous} then {:?}",
                p
            );
            previous = p.percent();
        }

        // The index pass reports its own files, so the label can say
        // "indexing 2 / 3" while the bar is already at 80 %.
        let index: Vec<&crate::sync::Progress> =
            seen.iter().filter(|p| p.phase == Phase::Index).collect();
        let last = index.last().expect("the index pass reports");
        assert_eq!(last.phase_done, last.phase_total, "{:?}", last);
        assert_eq!(last.phase_total, 3, "the three copied files are hashed");
        assert_eq!(last.files_done, last.files_total);
    }

    #[test]
    fn snapshot_writes_an_index_with_one_line_per_file() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path());

        store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();

        let manifest = store.load().unwrap();
        let entry = &manifest.snapshots[0];
        assert_eq!(entry.index.as_deref(), Some(INDEX_FILE));
        let lines = store.load_index(entry).unwrap().expect("index written");
        assert_eq!(lines.len(), 3, "three regular files were seeded");

        let a = lines
            .iter()
            .find(|l| l.path == "docs/a.txt")
            .expect("docs/a.txt indexed");
        let (hash, len) = crate::sync::digest::hash_file(&src.join("docs/a.txt")).unwrap();
        assert_eq!(a.len, len);
        assert_eq!(a.xxh3, format!("{:016x}", hash));
    }

    #[test]
    fn pruned_snapshot_takes_its_index_with_it() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path());

        let first = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();
        assert!(store.index_path(&first.dir_name).exists());
        store
            .create_snapshot(&src, &RetentionPolicy::keep_last(1))
            .unwrap();

        assert!(!store.index_path(&first.dir_name).exists());
        assert_eq!(store.load().unwrap().snapshots.len(), 1);
    }

    #[test]
    fn legacy_manifest_without_index_still_loads() {
        let dir = tempdir().unwrap();
        let store = SnapshotStore::new(dir.path());
        fs::create_dir_all(store.manifest_path.parent().unwrap()).unwrap();
        fs::write(
            &store.manifest_path,
            r#"{"snapshots":[{"dir_name":"2026-01-01_00-00-00","created_at":"2026-01-01T00:00:00Z","files":3,"bytes":42}]}"#,
        )
        .unwrap();

        let manifest = store.load().unwrap();
        assert_eq!(manifest.snapshots[0].index, None);
        assert!(store.load_index(&manifest.snapshots[0]).unwrap().is_none());
    }

    #[test]
    fn preview_says_what_retention_would_delete() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path());
        let first = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();

        // Nothing over the limit today, yet the new snapshot pushes the
        // existing one out: the preview must say so.
        let preview = store.preview(&src, &RetentionPolicy::keep_last(1)).unwrap();
        assert_eq!(preview.would_remove, vec![first.dir_name.clone()]);
        assert!(
            store.backups_dir.join(&first.dir_name).is_dir(),
            "a preview deletes nothing"
        );

        let keep_all = store.preview(&src, &RetentionPolicy::default()).unwrap();
        assert!(keep_all.would_remove.is_empty());
    }

    #[test]
    fn preview_reports_counts_and_creates_nothing() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path());

        let preview = store.preview(&src, &RetentionPolicy::default()).unwrap();

        assert!(preview.files >= 3, "got {:?}", preview);
        assert!(preview.bytes >= 12);
        assert!(preview.to_copy_files >= 3);
        assert!(!store.backups_dir.join(&preview.dir_name).exists());
        assert!(!store.manifest_path.exists());
    }

    #[test]
    fn snapshot_refuses_to_start_without_space_and_leaves_nothing_behind() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path()).with_free_bytes(|_| 1);

        let err = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap_err();

        assert!(matches!(err, SyncError::NoSpace { .. }), "got {:?}", err);
        let leftovers = fs::read_dir(&store.backups_dir)
            .map(|d| d.count())
            .unwrap_or(0);
        assert_eq!(leftovers, 0, "an empty snapshot directory was left behind");
        assert!(store.load().unwrap().snapshots.is_empty());
    }

    fn seed(root: &Path) -> io::Result<()> {
        fs::create_dir_all(root.join("docs"))?;
        fs::write(root.join("docs/a.txt"), b"alpha")?;
        fs::write(root.join("docs/b.txt"), b"beta")?;
        fs::write(root.join("root.txt"), b"top")?;
        // Seeded on unix only: creating a symlink needs a privilege CI may
        // lack on Windows, so the symlink-specific assertions below are
        // unix-gated too. Windows still exercises plain files, directories
        // and exclusions.
        #[cfg(unix)]
        std::os::unix::fs::symlink("docs/a.txt", root.join("docs/link"))?;
        Ok(())
    }

    #[test]
    fn linked_files_inherit_the_base_hash_instead_of_being_reread() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path());
        store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();

        // Replace the base index's hashes with a sentinel. A second snapshot
        // that re-read the key would write the real hashes back; one that
        // reuses the base index leaves the sentinel in place.
        let manifest = store.load().unwrap();
        let base = &manifest.snapshots[0];
        let path = store.index_path(&base.dir_name);
        let sentinel = "0000000000000abc";
        let patched: String = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| {
                let mut line: IndexLine = serde_json::from_str(line).unwrap();
                line.xxh3 = sentinel.to_string();
                serde_json::to_string(&line).unwrap() + "\n"
            })
            .collect();
        fs::write(&path, patched).unwrap();

        store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();

        let manifest = store.load().unwrap();
        let second = store.load_index(&manifest.snapshots[0]).unwrap().unwrap();
        assert!(!second.is_empty());
        assert!(second.iter().all(|line| line.xxh3 == sentinel));
    }

    #[test]
    fn first_snapshot_copies_everything() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path());

        let report = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();

        assert_eq!(report.stats.files_copied, 3, "no base -> everything copied");
        assert_eq!(report.stats.files_linked, 0);
        assert_eq!(report.stats.errors, 0);
        assert!(store
            .backups_dir
            .join(&report.dir_name)
            .join("docs/a.txt")
            .exists());
    }

    #[test]
    fn snapshot_honors_exclusions() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        // A tree the filter will drop.
        fs::create_dir_all(src.join("dist")).unwrap();
        fs::write(src.join("dist/out.js"), b"bundle").unwrap();

        let filter = Filter::builder().add_pattern("dist/").build();
        let store = SnapshotStore::new(dir.path()).with_filter(filter);

        let report = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();

        let snap = store.backups_dir.join(&report.dir_name);
        // Kept files land in the snapshot...
        assert!(snap.join("docs/a.txt").exists());
        assert!(snap.join("root.txt").exists());
        // ...the excluded tree never does.
        assert!(!snap.join("dist").exists());
        assert!(!snap.join("dist/out.js").exists());

        let manifest = store.load().unwrap();
        // The manifest describes the snapshot's real content: every kept
        // entry — docs/a.txt, docs/b.txt, root.txt plus the docs/link
        // symlink when seed created one (unix) — and never the filtered-out
        // dist/out.js.
        #[cfg(unix)]
        assert_eq!(manifest.snapshots[0].files, 4);
        #[cfg(windows)]
        assert_eq!(manifest.snapshots[0].files, 3);
    }

    #[test]
    fn second_snapshot_links_unchanged_files() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path());
        let policy = RetentionPolicy::default();

        // `first` is only read by the unix inode assertion below; the
        // snapshot itself must exist on every platform either way.
        let _first = store.create_snapshot(&src, &policy).unwrap();
        let second = store.create_snapshot(&src, &policy).unwrap();

        // Nothing changed: every regular file is linked, none recopied.
        assert_eq!(second.stats.files_linked, 3);
        assert_eq!(second.stats.files_copied, 0);
        assert_eq!(second.stats.errors, 0);

        // The linked file shares an inode with snapshot #1 (hard link, not copy).
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let a1 = store.backups_dir.join(&_first.dir_name).join("docs/a.txt");
            let a2 = store.backups_dir.join(&second.dir_name).join("docs/a.txt");
            assert_eq!(
                fs::metadata(&a1).unwrap().ino(),
                fs::metadata(&a2).unwrap().ino(),
                "unchanged file must be a hard link to the base, not a copy"
            );
            assert_eq!(fs::metadata(&a2).unwrap().nlink(), 2);
        }

        // Content is correct either way.
        assert_eq!(
            fs::read(store.backups_dir.join(&second.dir_name).join("docs/a.txt")).unwrap(),
            b"alpha"
        );
    }

    #[test]
    fn changed_file_is_recopied_while_others_link() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path());
        let policy = RetentionPolicy::default();

        store.create_snapshot(&src, &policy).unwrap();

        // Change b.txt (different length so len+mtime detection is definitive).
        fs::write(src.join("docs/b.txt"), b"beta changed and longer").unwrap();

        let report = store.create_snapshot(&src, &policy).unwrap();
        assert_eq!(report.stats.files_copied, 1, "only the changed file");
        assert_eq!(report.stats.files_linked, 2, "the rest are linked");
        assert_eq!(report.stats.errors, 0);
        assert_eq!(
            fs::read(store.backups_dir.join(&report.dir_name).join("docs/b.txt")).unwrap(),
            b"beta changed and longer"
        );
    }

    // Needs a real symlink in the seeded tree (seed creates one on unix only).
    #[cfg(unix)]
    #[test]
    fn symlink_is_preserved_as_a_link_in_snapshot() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path());

        let report = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();
        assert_eq!(report.stats.symlinks_preserved, 1);

        #[cfg(unix)]
        {
            let link = store.backups_dir.join(&report.dir_name).join("docs/link");
            assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
            assert_eq!(fs::read_link(&link).unwrap(), Path::new("docs/a.txt"));
        }
    }

    #[test]
    fn manifest_records_snapshots_newest_first() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path());
        let policy = RetentionPolicy::default();

        let a = store.create_snapshot(&src, &policy).unwrap();
        let b = store.create_snapshot(&src, &policy).unwrap();

        let manifest = store.load().unwrap();
        assert_eq!(manifest.snapshots.len(), 2);
        assert_eq!(manifest.snapshots[0].dir_name, b.dir_name, "newest first");
        assert_eq!(manifest.snapshots[1].dir_name, a.dir_name);
        // Names must be unique even within the same second.
        assert_ne!(a.dir_name, b.dir_name);
        // The manifest file exists and is parseable.
        assert!(store.manifest_path.exists());
    }

    #[test]
    fn latest_returns_the_newest_snapshot() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path());

        assert!(store.latest().unwrap().is_none(), "no snapshots yet");
        let a = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();
        let (entry, path) = store.latest().unwrap().unwrap();
        assert_eq!(entry.dir_name, a.dir_name);
        assert_eq!(path, store.backups_dir.join(&a.dir_name));
    }

    #[test]
    fn retention_keep_last_prunes_oldest() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path());

        let a = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();
        let b = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();

        assert!(store.backups_dir.join(&a.dir_name).exists());
        assert!(store.backups_dir.join(&b.dir_name).exists());

        // keep_last(1) on the third run keeps only the newest and prunes the
        // older two (a and b). Their hard-linked data survives in the newest
        // snapshot because the inodes stay linked there.
        let report = store
            .create_snapshot(&src, &RetentionPolicy::keep_last(1))
            .unwrap();

        assert_eq!(report.removed.len(), 2, "both older snapshots are pruned");
        assert!(
            !store.backups_dir.join(&a.dir_name).exists(),
            "oldest snapshot dir must be pruned"
        );
        assert!(!store.backups_dir.join(&b.dir_name).exists());
        assert!(store.backups_dir.join(&report.dir_name).exists());
        let manifest = store.load().unwrap();
        assert_eq!(manifest.snapshots.len(), 1, "only the newest remains");
        assert_eq!(manifest.snapshots[0].dir_name, report.dir_name);
    }

    #[test]
    fn a_changed_file_records_its_new_hash() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path());
        store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();

        fs::write(src.join("root.txt"), b"top, revised").unwrap();
        let b = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();
        assert_eq!(b.stats.files_copied, 1, "only the changed file is written");

        // The new content must be hashed, not inherited from the base index:
        // same path, new bytes.
        let report =
            crate::handler::verify::verify_snapshot(dir.path(), Some(&b.dir_name)).unwrap();
        assert!(report.ok(), "{report:?}");
    }

    #[test]
    fn pointer_mode_writes_nothing_for_unchanged_files() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        // A key whose filesystem cannot hard-link (FAT32, exFAT).
        let store = SnapshotStore::new(dir.path()).with_hard_links(false);
        let policy = RetentionPolicy::default();

        let a = store.create_snapshot(&src, &policy).unwrap();
        let b = store.create_snapshot(&src, &policy).unwrap();
        // A third, unchanged snapshot must point at the snapshot that owns the
        // bytes, not at the second one: otherwise a restore would have to
        // follow a chain.
        let c = store.create_snapshot(&src, &policy).unwrap();

        assert_eq!(b.stats.files_copied, 0, "nothing is copied");
        assert_eq!(b.stats.bytes_copied, 0, "nothing is written");
        assert_eq!(b.stats.files_linked, 0, "the volume cannot link");
        assert!(b.stats.files_pointed >= 3, "the three files are reused");

        // The second snapshot holds no file data, only the directories and its
        // own index copy.
        let b_dir = store.backups_dir.join(&b.dir_name);
        assert!(!b_dir.join("root.txt").exists());
        assert!(!b_dir.join("docs/a.txt").exists());
        assert!(b_dir
            .join(crate::sync::snapshot::IN_SNAPSHOT_INDEX)
            .is_file());

        // Every file line names the snapshot that owns the bytes.
        let manifest = store.load().unwrap();
        for entry in manifest
            .snapshots
            .iter()
            .filter(|e| e.dir_name != a.dir_name && e.dir_name != c.dir_name)
        {
            let lines = store.load_index(entry).unwrap().unwrap();
            assert!(!lines.is_empty());
            for line in &lines {
                assert_eq!(
                    line.from.as_deref(),
                    Some(a.dir_name.as_str()),
                    "{} should point at the first snapshot",
                    line.path
                );
                assert!(line.mtime_ms.is_some(), "{} needs an mtime", line.path);
                assert_eq!(
                    store.owner_dir(entry, line),
                    store.backups_dir.join(&a.dir_name)
                );
            }
        }
    }

    #[test]
    fn pointer_mode_restores_the_content_of_each_snapshot() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path()).with_hard_links(false);
        let policy = RetentionPolicy::default();

        let a = store.create_snapshot(&src, &policy).unwrap();
        // Change one file, add another: still only those two are written.
        fs::write(src.join("docs/a.txt"), b"alpha v2").unwrap();
        fs::write(src.join("new.txt"), b"new").unwrap();
        let b = store.create_snapshot(&src, &policy).unwrap();
        assert_eq!(b.stats.files_copied, 2);
        assert!(b.stats.files_pointed >= 2);

        let outs = tempdir().unwrap();
        for (snapshot, want) in [(&a.dir_name, "alpha"), (&b.dir_name, "alpha v2")] {
            let out = outs.path().join(format!("out-{snapshot}"));
            let report =
                crate::handler::restore::restore_snapshot(dir.path(), &out, Some(snapshot), false)
                    .unwrap();
            assert!(report.ok(), "restore of {snapshot} must verify: {report:?}");
            assert_eq!(fs::read_to_string(out.join("docs/a.txt")).unwrap(), want);
            assert_eq!(fs::read_to_string(out.join("root.txt")).unwrap(), "top");
            assert!(
                !out.join(crate::sync::snapshot::IN_SNAPSHOT_INDEX).exists(),
                "the in-snapshot index is not user data"
            );
            // The file the second snapshot added only exists there.
            assert_eq!(
                out.join("new.txt").is_file(),
                snapshot == &b.dir_name,
                "new.txt belongs to the second snapshot only"
            );
        }
    }

    #[test]
    fn pointer_mode_verify_follows_the_owner() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path()).with_hard_links(false);
        store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();
        let b = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();

        let report =
            crate::handler::verify::verify_snapshot(dir.path(), Some(&b.dir_name)).unwrap();
        assert!(report.ok(), "{report:?}");
        assert!(
            report.extra.is_empty(),
            "no store metadata counted as extra"
        );
        assert!(report.checked >= 3);
    }

    #[test]
    fn pointer_mode_prune_keeps_survivors_restorable() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path()).with_hard_links(false);

        let a = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();
        let b = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();
        // keep_last(1): the first snapshot owns every byte the second one points
        // at, so pruning it forces the survivor to take the data over.
        let c = store
            .create_snapshot(&src, &RetentionPolicy::keep_last(1))
            .unwrap();
        assert_eq!(c.removed.len(), 2);
        assert!(!store.backups_dir.join(&a.dir_name).exists());
        assert!(!store.backups_dir.join(&b.dir_name).exists());

        let survivor = store.backups_dir.join(&c.dir_name);
        assert!(
            survivor.join("root.txt").is_file(),
            "the survivor must own the bytes it needs"
        );
        let report = crate::handler::verify::verify_snapshot(dir.path(), None).unwrap();
        assert!(report.ok(), "{report:?}");

        let out = tempdir().unwrap();
        let restored =
            crate::handler::restore::restore_snapshot(dir.path(), out.path(), None, false).unwrap();
        assert!(restored.ok(), "{restored:?}");
        assert_eq!(
            fs::read_to_string(out.path().join("docs/b.txt")).unwrap(),
            "beta"
        );
    }

    #[test]
    fn pointer_mode_prune_of_the_owner_keeps_newer_chains_readable() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path()).with_hard_links(false);

        let a = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();
        // Snapshot 2 owns the new a.txt and points at snapshot 1 for the rest.
        fs::write(src.join("docs/a.txt"), b"alpha v2").unwrap();
        let b = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();
        // Snapshot 3 is a pure pointer sheet, chaining through snapshot 2.
        let _c = store
            .create_snapshot(&src, &RetentionPolicy::keep_last(2))
            .unwrap();

        assert!(
            !store.backups_dir.join(&a.dir_name).exists(),
            "owner pruned"
        );
        assert!(store.backups_dir.join(&b.dir_name).exists());

        // The survivor took over the bytes it only referenced, and both it and
        // the newer chain still restore the right content per snapshot.
        let report =
            crate::handler::verify::verify_snapshot(dir.path(), Some(&b.dir_name)).unwrap();
        assert!(report.ok(), "{report:?}");
        let out = tempdir().unwrap();
        let restored = crate::handler::restore::restore_snapshot(
            dir.path(),
            out.path(),
            Some(&b.dir_name),
            false,
        )
        .unwrap();
        assert!(restored.ok(), "{restored:?}");
        assert_eq!(
            fs::read_to_string(out.path().join("docs/a.txt")).unwrap(),
            "alpha v2"
        );
        let newest = crate::handler::verify::verify_snapshot(dir.path(), None).unwrap();
        assert!(newest.ok(), "{newest:?}");
    }

    #[test]
    fn retention_without_rules_keeps_all() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path());
        let policy = RetentionPolicy::default();

        let a = store.create_snapshot(&src, &policy).unwrap();
        let _b = store.create_snapshot(&src, &policy).unwrap();
        let _c = store.create_snapshot(&src, &policy).unwrap();

        let manifest = store.load().unwrap();
        assert_eq!(manifest.snapshots.len(), 3, "no rules -> keep all");
        assert!(store.backups_dir.join(a.dir_name).exists());
    }

    #[test]
    fn retention_survives_deleting_a_snapshot_base() {
        // Deleting an old snapshot must not disturb survivors whose files are
        // hard-linked to it.
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path());
        let policy = RetentionPolicy::default();

        let a = store.create_snapshot(&src, &policy).unwrap();
        let _b = store.create_snapshot(&src, &policy).unwrap();

        // Remove snapshot A while B links into it.
        let mut manifest = store.load().unwrap();
        let removed = store
            .apply_retention(&mut manifest, &RetentionPolicy::keep_last(1))
            .unwrap();
        assert_eq!(removed, vec![a.dir_name.clone()]);

        // B's linked file still resolves to correct content (inode survives).
        let b_name = manifest.snapshots[0].dir_name.clone();
        assert_eq!(
            fs::read(store.backups_dir.join(b_name).join("docs/a.txt")).unwrap(),
            b"alpha"
        );
    }

    #[test]
    fn manifest_roundtrips_through_json() {
        let dir = tempdir().unwrap();
        let store = SnapshotStore::new(dir.path());
        let manifest = SnapshotManifest {
            snapshots: vec![SnapshotEntry {
                dir_name: "2026-10-27_10-00-00".to_string(),
                created_at: Utc::now(),
                files: 3,
                bytes: 10,
                index: None,
            }],
        };
        store.save(&manifest).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded, manifest);
    }

    #[test]
    fn missing_manifest_loads_as_empty() {
        let dir = tempdir().unwrap();
        let store = SnapshotStore::new(dir.path());
        assert_eq!(store.load().unwrap(), SnapshotManifest::default());
    }

    #[test]
    fn plan_links_unchanged_copies_changed_and_new() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();

        let src_index = scan(&src).unwrap();

        // Empty base: everything that is a file must be Copy.
        let plan = build_snapshot_plan(&src_index, &TreeIndex::default(), false);
        let copies = plan.iter().filter(|p| p.action == Action::Copy).count();
        assert_eq!(copies, 3, "no base -> all files copied");

        // Base == src (same index): files are unchanged -> LinkOrCopy.
        let plan2 = build_snapshot_plan(&src_index, &src_index, false);
        let links = plan2
            .iter()
            .filter(|p| p.action == Action::LinkOrCopy)
            .count();
        assert_eq!(links, 3, "identical base -> all files linked");
        // Dirs still CreateDir, symlink still Symlink regardless of base
        // (the symlink entry only exists when seed created one — unix).
        assert!(plan2.iter().any(|p| p.action == Action::CreateDir));
        #[cfg(unix)]
        assert!(plan2.iter().any(|p| p.action == Action::Symlink));
    }

    #[cfg(unix)]
    #[test]
    fn partial_failure_leaves_no_orphan_snapshot_dir() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let root = dir.path().join("root");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("ok.txt"), b"ok").unwrap();
        // A socket cannot be opened for reading, so the copy fails once.
        let _sock = std::os::unix::net::UnixListener::bind(src.join("bad.sock")).unwrap();

        let store = SnapshotStore::new(&root);
        let err = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap_err();

        assert!(
            matches!(err, SyncError::PartialFailure { count: 1 }),
            "unexpected error: {:?}",
            err
        );
        assert_eq!(store.load().unwrap().snapshots.len(), 0);
        let leftovers = fs::read_dir(&store.backups_dir)
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(leftovers, 0, "partial snapshot directory must be removed");
    }
}
