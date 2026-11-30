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
//! never disturbed (§8.5).

use crate::sync::compare::{bytes_to_copy, classify, Action, PlanItem, Verdict};
use crate::sync::engine::SyncEngine;
use crate::sync::error::{Result, SyncError};
use crate::sync::filter::Filter;
use crate::sync::progress::Stats;
use crate::sync::tree::{scan, TreeIndex};
use chrono::{DateTime, Utc};
use log::warn;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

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
}

/// Intermediate state of [`SnapshotStore::prepare`].
struct Prepared {
    manifest: SnapshotManifest,
    src_index: TreeIndex,
    base_dir: Option<PathBuf>,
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
        }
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
        base_hashes: &HashMap<PathBuf, u64>,
    ) -> Result<String> {
        let mut lines: Vec<IndexLine> = plan
            .par_iter()
            .filter(|item| matches!(item.action, Action::Copy | Action::LinkOrCopy))
            .map(|item| {
                let hash = match base_hashes.get(item.rel_path.as_ref()) {
                    Some(hash) => *hash,
                    None => {
                        let path = snapshot_dir.join(item.rel_path.as_ref());
                        crate::sync::digest::hash_file(&path)
                            .map_err(|e| SyncError::io(&path, e))?
                            .0
                    }
                };
                Ok(IndexLine {
                    path: item.rel_path.to_string_lossy().replace('\\', "/"),
                    len: item.meta.len,
                    xxh3: format!("{:016x}", hash),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        // Stable order: the index is a text file a user may diff between
        // snapshots, and a HashMap's order is not.
        lines.sort_by(|a, b| a.path.cmp(&b.path));
        let json: String = lines
            .iter()
            .map(|l| serde_json::to_string(l).map(|s| s + "\n"))
            .collect::<std::result::Result<_, _>>()
            .map_err(|e| SyncError::io(&self.manifest_path, io::Error::other(e)))?;
        let path = self.index_path(dir_name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| SyncError::io(parent, e))?;
        }
        let tmp = path.with_extension("jsonl.tmp");
        fs::write(&tmp, json).map_err(|e| SyncError::io(&tmp, e))?;
        fs::rename(&tmp, &path).map_err(|e| SyncError::io(&path, e))?;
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
    pub fn load_index(&self, entry: &SnapshotEntry) -> Result<Option<Vec<IndexLine>>> {
        if entry.index.is_none() {
            return Ok(None);
        }
        let path = self.index_path(&entry.dir_name);
        let text = fs::read_to_string(&path).map_err(|e| SyncError::io(&path, e))?;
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
        fs::write(&tmp, json).map_err(|e| SyncError::io(&tmp, e))?;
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
        // them at the same time halves the wait on a cold cache.
        let (src_index, base_index) = std::thread::scope(|scope| {
            let base = scope.spawn(|| match &base_dir {
                Some(d) => scan(d),
                None => Ok(TreeIndex::default()),
            });
            let src = scan(src_root);
            let base = base.join().unwrap_or_else(|_| {
                Err(SyncError::io(
                    base_dir.as_deref().unwrap_or(src_root),
                    io::Error::other("base scan panicked"),
                ))
            });
            (src, base)
        });
        let mut src_index = src_index?;
        let base_index = base_index?;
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

        let now = Utc::now();
        let dir_name = self.unique_dir_name(&manifest, now);
        let plan = build_snapshot_plan(&src_index, &base_index);
        Ok(Prepared {
            manifest,
            src_index,
            base_dir,
            dir_name,
            plan,
            now,
        })
    }

    /// What [`SnapshotStore::create_snapshot`] would do, without doing it.
    ///
    /// Used by `--dry-run`: no directory, no manifest entry, no retention.
    pub fn preview(&self, src_root: &Path) -> Result<SnapshotPreview> {
        let prepared = self.prepare(src_root)?;
        Ok(SnapshotPreview {
            dir_name: prepared.dir_name,
            files: prepared.src_index.iter().filter(|e| !e.is_dir).count() as u64,
            bytes: prepared
                .src_index
                .iter()
                .filter(|e| !e.is_dir && !e.is_symlink)
                .map(|e| e.len)
                .sum(),
            to_copy: bytes_to_copy(&prepared.plan),
            to_copy_files: prepared
                .plan
                .iter()
                .filter(|p| p.action == Action::Copy)
                .count() as u64,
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

        let engine = SyncEngine {
            base_root: base_dir,
            durability: self.durability,
            ..SyncEngine::default()
        }
        .with_params(self.engine_params);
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
        let base_hashes = self.base_hashes(&manifest);
        let index = match self.write_index(&dir_name, &new_dir, &plan, &base_hashes) {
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
            let dir = self.backups_dir.join(&manifest.snapshots[i].dir_name);
            match fs::remove_dir_all(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {} // already gone
                Err(e) => return Err(SyncError::io(&dir, e)),       // entry stays: dir still exists
            }
            let gone = manifest.snapshots.remove(i);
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
}

/// Build the snapshot plan from the source and base indices: directories are
/// created, symlinks recreated, files hard-linked when unchanged against the
/// base and copied otherwise.
pub fn build_snapshot_plan(src_index: &TreeIndex, base_index: &TreeIndex) -> Vec<PlanItem> {
    src_index
        .iter()
        .map(|entry| {
            let action = if entry.is_dir {
                Action::CreateDir
            } else if entry.is_symlink {
                Action::Symlink
            } else if classify(entry, base_index.get(&entry.rel_path)) == Verdict::Unchanged {
                // Same size + mtime vs the base snapshot: link it, don't copy.
                Action::LinkOrCopy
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
    fn preview_reports_counts_and_creates_nothing() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        seed(&src).unwrap();
        let store = SnapshotStore::new(dir.path());

        let preview = store.preview(&src).unwrap();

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
        let plan = build_snapshot_plan(&src_index, &TreeIndex::default());
        let copies = plan.iter().filter(|p| p.action == Action::Copy).count();
        assert_eq!(copies, 3, "no base -> all files copied");

        // Base == src (same index): files are unchanged -> LinkOrCopy.
        let plan2 = build_snapshot_plan(&src_index, &src_index);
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
