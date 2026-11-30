//! `usbackup restore`: copy a snapshot back out of the key.
//!
//! The restore reuses the sync engine: the snapshot directory is the source,
//! the requested target is the destination, and every file is planned as a
//! copy. A restore therefore has the same per-file error isolation as a backup
//! — one unreadable file is counted, not fatal.
//!
//! Files are compared against the snapshot's index after the copy, so a restore
//! that produced a corrupted file says so instead of reporting success.

use std::path::{Path, PathBuf};

use crate::sync::compare::{bytes_to_copy, Action, PlanItem};
use crate::sync::engine::SyncEngine;
use crate::sync::tree::scan;
use crate::sync::{digest, SnapshotStore};

/// What a restore did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    /// Snapshot that was restored.
    pub snapshot: String,
    /// Where it was restored to.
    pub target: PathBuf,
    /// Files written.
    pub files_restored: u64,
    /// Bytes written.
    pub bytes: u64,
    /// Files left untouched because they already existed.
    pub files_kept: u64,
    /// Per-file errors the engine could not recover from.
    pub errors: u64,
    /// Files whose content does not match the index after the copy.
    pub mismatched: Vec<String>,
}

impl RestoreReport {
    /// Whether every file was written and matches the index.
    pub fn ok(&self) -> bool {
        self.errors == 0 && self.mismatched.is_empty()
    }
}

/// Restore `snapshot` (newest when `None`) of the store at `store_root` into
/// `target`.
///
/// `keep_existing` leaves files that already exist in `target` untouched, which
/// turns a restore into a "bring back what is missing" pass.
pub fn restore_snapshot(
    store_root: &Path,
    target: &Path,
    snapshot: Option<&str>,
    keep_existing: bool,
) -> Result<RestoreReport, String> {
    let store = SnapshotStore::new(store_root);
    let manifest = store.load().map_err(|e| e.to_string())?;
    let entry = crate::handler::verify::select_snapshot(&manifest, snapshot)?;
    let snapshot_dir = store.backups_dir.join(&entry.dir_name);
    if !snapshot_dir.is_dir() {
        return Err(format!(
            "snapshot '{}' is recorded but its directory is gone from the key",
            entry.dir_name
        ));
    }
    // Restoring onto the key would copy the snapshot into itself.
    if target.starts_with(store_root) {
        return Err(format!(
            "refusing to restore into the backup destination {}",
            store_root.display()
        ));
    }

    let src_index = scan(&snapshot_dir).map_err(|e| e.to_string())?;
    let dst_index = scan(target).unwrap_or_default();
    let index = store.load_index(entry).map_err(|e| e.to_string())?;
    let mut plan: Vec<PlanItem> = src_index
        .iter()
        .filter(|e| !crate::sync::snapshot::is_store_metadata(&e.rel_path))
        .map(|e| PlanItem {
            rel_path: e.rel_path.clone(),
            meta: e.clone(),
            action: if e.is_dir {
                Action::CreateDir
            } else if e.is_symlink {
                Action::Symlink
            } else if keep_existing && dst_index.get(&e.rel_path).is_some() {
                Action::Skip
            } else {
                Action::Copy
            },
        })
        .collect();

    // A snapshot made on a filesystem without hard links holds only pointers
    // for its unchanged files: their bytes live in the snapshot that wrote
    // them, which the index names.
    let mut owners: std::collections::HashMap<PathBuf, PathBuf> = std::collections::HashMap::new();
    if let Some(lines) = &index {
        let present: std::collections::HashSet<&Path> =
            src_index.iter().map(|e| e.rel_path.as_ref()).collect();
        for line in lines {
            let rel = PathBuf::from(&line.path);
            if present.contains(rel.as_path()) || crate::sync::snapshot::is_store_metadata(&rel) {
                continue;
            }
            let kept = keep_existing && dst_index.get(rel.as_path()).is_some();
            owners.insert(rel.clone(), store.owner_dir(entry, line));
            plan.push(PlanItem {
                meta: crate::sync::tree::EntryMeta::file(rel.as_path(), line.len),
                rel_path: std::sync::Arc::from(rel.as_path()),
                action: if kept { Action::Skip } else { Action::Copy },
            });
        }
    }

    let mut report = RestoreReport {
        snapshot: entry.dir_name.clone(),
        target: target.to_path_buf(),
        bytes: bytes_to_copy(&plan),
        files_kept: plan.iter().filter(|p| p.action == Action::Skip).count() as u64,
        ..RestoreReport::default()
    };

    let fallback = snapshot_dir.clone();
    let engine = SyncEngine {
        src_resolver: Some(Box::new(move |rel: &Path| {
            owners
                .get(rel)
                .map(|owner| owner.join(rel))
                .unwrap_or_else(|| fallback.join(rel))
        })),
        ..SyncEngine::default()
    };
    let stats = engine
        .execute(&snapshot_dir, target, &plan)
        .map_err(|e| e.to_string())?;
    report.files_restored = stats.files_copied;
    report.errors = stats.errors;

    if let Some(index) = index.as_ref() {
        // Index paths are `/`-separated; rel_paths use the platform separator.
        let kept: std::collections::HashSet<String> = plan
            .iter()
            .filter(|p| p.action == Action::Skip)
            .map(|p| p.rel_path.to_string_lossy().replace('\\', "/"))
            .collect();
        for line in index {
            if kept.contains(&line.path) {
                continue; // deliberately left alone
            }
            match digest::hash_file(&target.join(&line.path)) {
                Ok((hash, len)) => {
                    if len != line.len || format!("{:016x}", hash) != line.xxh3 {
                        report.mismatched.push(line.path.clone());
                    }
                }
                Err(_) => report.mismatched.push(line.path.clone()),
            }
        }
    }
    Ok(report)
}

/// Restore the snapshot of the key's incremental destination.
///
/// `dest` selects a destination when the key has several; `to` overrides the
/// target directory, which otherwise defaults to the rule's source path.
pub async fn restore_device(
    uuid: &str,
    dest: Option<&str>,
    snapshot: Option<&str>,
    to: Option<&Path>,
    keep_existing: bool,
) -> Result<RestoreReport, String> {
    let mount = crate::handler::resolve_mount(uuid)
        .await
        .ok_or_else(|| format!("device {} is not connected", uuid))?;
    let conf = crate::storage::load_device_config(&mount)
        .ok_or_else(|| format!("no .usbackup.toml found on {}", mount.display()))?;

    let incremental: Vec<_> = conf.backup_rules.iter().filter(|r| r.incremental).collect();
    let rule = match dest {
        Some(want) => incremental
            .iter()
            .find(|r| r.destination_path == want)
            .ok_or_else(|| format!("no incremental rule writes to '{}' on this key", want))?,
        None if incremental.len() == 1 => incremental[0],
        None if incremental.is_empty() => {
            return Err(format!(
                "device {} has no incremental destination to restore",
                uuid
            ))
        }
        None => {
            let names: Vec<&str> = incremental
                .iter()
                .map(|r| r.destination_path.as_str())
                .collect();
            return Err(format!(
                "this key has several incremental destinations ({}); pick one with --dest",
                names.join(", ")
            ));
        }
    };

    let sub = crate::handler::backup::sanitize_dest(&rule.destination_path)
        .ok_or_else(|| format!("'{}' is not a usable destination", rule.destination_path))?;
    let target = to
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from(&rule.source_path));
    restore_snapshot(&mount.join(sub), &target, snapshot, keep_existing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{RetentionPolicy, SnapshotStore};
    use tempfile::tempdir;

    fn seeded(dir: &Path) -> (SnapshotStore, String) {
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("docs")).unwrap();
        std::fs::write(src.join("docs/a.txt"), b"alpha").unwrap();
        std::fs::write(src.join("b.txt"), b"beta").unwrap();
        let store = SnapshotStore::new(&dir.join("key"));
        let report = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();
        (store, report.dir_name)
    }

    #[test]
    fn restore_rebuilds_the_tree() {
        let dir = tempdir().unwrap();
        let (_, name) = seeded(dir.path());
        let target = dir.path().join("out");

        let report =
            restore_snapshot(&dir.path().join("key"), &target, Some(&name), false).unwrap();

        assert!(report.ok(), "{:?}", report);
        assert_eq!(report.files_restored, 2);
        assert_eq!(std::fs::read(target.join("docs/a.txt")).unwrap(), b"alpha");
        assert_eq!(std::fs::read(target.join("b.txt")).unwrap(), b"beta");
    }

    #[test]
    fn restore_leaves_existing_files_alone_when_asked() {
        let dir = tempdir().unwrap();
        let (_, name) = seeded(dir.path());
        let target = dir.path().join("out");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("b.txt"), b"local edit").unwrap();

        let report = restore_snapshot(&dir.path().join("key"), &target, Some(&name), true).unwrap();

        assert_eq!(report.files_kept, 1);
        assert_eq!(std::fs::read(target.join("b.txt")).unwrap(), b"local edit");
        assert_eq!(std::fs::read(target.join("docs/a.txt")).unwrap(), b"alpha");
    }

    #[test]
    fn restore_overwrites_by_default() {
        let dir = tempdir().unwrap();
        let (_, name) = seeded(dir.path());
        let target = dir.path().join("out");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(target.join("b.txt"), b"local edit").unwrap();

        restore_snapshot(&dir.path().join("key"), &target, Some(&name), false).unwrap();

        assert_eq!(std::fs::read(target.join("b.txt")).unwrap(), b"beta");
    }

    #[test]
    fn restore_refuses_to_write_into_the_key() {
        let dir = tempdir().unwrap();
        let (store, name) = seeded(dir.path());

        let err = restore_snapshot(
            &dir.path().join("key"),
            &store.backups_dir,
            Some(&name),
            false,
        )
        .unwrap_err();

        assert!(err.contains("refusing"), "got {err}");
    }

    #[test]
    fn restore_reports_a_snapshot_whose_directory_is_gone() {
        let dir = tempdir().unwrap();
        let (store, name) = seeded(dir.path());
        std::fs::remove_dir_all(store.backups_dir.join(&name)).unwrap();

        let err = restore_snapshot(
            &dir.path().join("key"),
            &dir.path().join("out"),
            Some(&name),
            false,
        )
        .unwrap_err();

        assert!(err.contains("gone"), "got {err}");
    }
}
