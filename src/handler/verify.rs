//! `usbackup verify`: re-hash a snapshot and report what no longer matches.
//!
//! Everything here works on a store root, so it runs against a mounted key as
//! well as a copy of one in a test directory. The command is strictly
//! read-only: it opens files, it never writes.

use std::collections::HashSet;
use std::io;
use std::path::Path;

use crate::sync::{digest, tree, SnapshotEntry, SnapshotManifest, SnapshotStore};

/// Result of verifying one snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VerifyReport {
    /// Snapshot directory that was checked.
    pub snapshot: String,
    /// Files whose hash was compared.
    pub checked: u64,
    /// Files listed in the index but absent from the key.
    pub missing: Vec<String>,
    /// Files present but whose length or hash differs.
    pub mismatched: Vec<String>,
    /// Files on the key that the index does not mention.
    pub extra: Vec<String>,
}

impl VerifyReport {
    /// Whether the snapshot can be trusted as a faithful copy.
    pub fn ok(&self) -> bool {
        self.missing.is_empty() && self.mismatched.is_empty()
    }
}

/// Pick a snapshot by name, or the newest one when `want` is `None`/`latest`.
pub(crate) fn select_snapshot<'a>(
    manifest: &'a SnapshotManifest,
    want: Option<&str>,
) -> Result<&'a SnapshotEntry, String> {
    let want = want.unwrap_or("latest");
    if want == "latest" {
        return manifest
            .snapshots
            .first()
            .ok_or_else(|| "this destination holds no snapshot".to_string());
    }
    manifest
        .snapshots
        .iter()
        .find(|e| e.dir_name == want)
        .ok_or_else(|| {
            let available: Vec<&str> = manifest
                .snapshots
                .iter()
                .map(|e| e.dir_name.as_str())
                .collect();
            if available.is_empty() {
                format!(
                    "unknown snapshot '{}': this destination holds no snapshot",
                    want
                )
            } else {
                format!(
                    "unknown snapshot '{}': available are {}",
                    want,
                    available.join(", ")
                )
            }
        })
}

/// Re-hash every file of one snapshot of the store at `store_root`.
pub fn verify_snapshot(store_root: &Path, snapshot: Option<&str>) -> Result<VerifyReport, String> {
    let store = SnapshotStore::new(store_root);
    let manifest = store.load().map_err(|e| e.to_string())?;
    let entry = select_snapshot(&manifest, snapshot)?;
    let index = store
        .load_index(entry)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| {
            format!(
                "snapshot '{}' has no index (created before verify support); run a new backup",
                entry.dir_name
            )
        })?;

    let dir = store.backups_dir.join(&entry.dir_name);
    let mut report = VerifyReport {
        snapshot: entry.dir_name.clone(),
        ..VerifyReport::default()
    };

    for line in &index {
        report.checked += 1;
        // On a filesystem without hard links a line may point at the snapshot
        // that owns the bytes; check the bytes where they actually are.
        match digest::hash_file(&store.owner_dir(entry, line).join(&line.path)) {
            Ok((hash, len)) => {
                if len != line.len || format!("{:016x}", hash) != line.xxh3 {
                    report.mismatched.push(line.path.clone());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => report.missing.push(line.path.clone()),
            // Present but unreadable is as bad as corrupted: report it the same
            // way rather than pretending the file is fine.
            Err(_) => report.mismatched.push(line.path.clone()),
        }
    }

    let known: HashSet<&str> = index.iter().map(|l| l.path.as_str()).collect();
    if let Ok(tree) = tree::scan(&dir) {
        for entry in tree.iter() {
            if entry.is_dir
                || entry.is_symlink
                || crate::sync::snapshot::is_store_metadata(&entry.rel_path)
            {
                continue;
            }
            let path = entry.rel_path.to_string_lossy().replace('\\', "/");
            if !known.contains(path.as_str()) {
                report.extra.push(path);
            }
        }
    }
    report.extra.sort();
    Ok(report)
}

/// Verify every snapshot destination declared by the key's config.
pub async fn verify_device(
    uuid: &str,
    snapshot: Option<&str>,
) -> Result<Vec<VerifyReport>, String> {
    let mount = crate::handler::resolve_mount(uuid)
        .await
        .ok_or_else(|| format!("device {} is not connected", uuid))?;
    let conf = crate::storage::load_device_config(&mount)
        .ok_or_else(|| format!("no .usbackup.toml found on {}", mount.display()))?;

    let mut reports = Vec::new();
    for rule in &conf.backup_rules {
        if !rule.incremental {
            continue;
        }
        let Some(dest) = crate::handler::backup::sanitize_dest(&rule.destination_path) else {
            continue;
        };
        let root = mount.join(dest);
        if !SnapshotStore::new(&root).manifest_path.exists() {
            continue;
        }
        reports.push(verify_snapshot(&root, snapshot)?);
    }
    if reports.is_empty() {
        return Err(format!(
            "device {} has no incremental destination to verify",
            uuid
        ));
    }
    Ok(reports)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{RetentionPolicy, SnapshotStore};
    use tempfile::tempdir;

    fn snapshot_of(dir: &Path) -> (SnapshotStore, String) {
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("docs")).unwrap();
        std::fs::write(src.join("docs/a.txt"), b"alpha").unwrap();
        std::fs::write(src.join("b.txt"), b"beta").unwrap();
        let store = SnapshotStore::new(dir);
        let report = store
            .create_snapshot(&src, &RetentionPolicy::default())
            .unwrap();
        (store, report.dir_name)
    }

    #[test]
    fn verify_passes_on_a_fresh_snapshot() {
        let dir = tempdir().unwrap();
        let (store, name) = snapshot_of(dir.path());

        let report = verify_snapshot(dir.path(), Some(&name)).unwrap();

        assert_eq!(report.checked, 2);
        assert!(report.missing.is_empty(), "{:?}", report.missing);
        assert!(report.mismatched.is_empty(), "{:?}", report.mismatched);
        assert!(report.extra.is_empty(), "{:?}", report.extra);
        assert!(report.ok());
        assert_eq!(store.load().unwrap().snapshots.len(), 1);
    }

    #[test]
    fn verify_detects_a_flipped_byte() {
        let dir = tempdir().unwrap();
        let (store, name) = snapshot_of(dir.path());
        let target = store.backups_dir.join(&name).join("b.txt");
        std::fs::write(&target, b"betA").unwrap();

        let report = verify_snapshot(dir.path(), Some(&name)).unwrap();

        assert_eq!(report.mismatched, vec!["b.txt".to_string()]);
        assert!(!report.ok());
    }

    #[test]
    fn verify_detects_a_missing_file() {
        let dir = tempdir().unwrap();
        let (store, name) = snapshot_of(dir.path());
        std::fs::remove_file(store.backups_dir.join(&name).join("b.txt")).unwrap();

        let report = verify_snapshot(dir.path(), Some(&name)).unwrap();

        assert_eq!(report.missing, vec!["b.txt".to_string()]);
        assert!(!report.ok());
    }

    #[test]
    fn verify_reports_files_the_index_does_not_know() {
        let dir = tempdir().unwrap();
        let (store, name) = snapshot_of(dir.path());
        std::fs::write(store.backups_dir.join(&name).join("intruder.txt"), b"x").unwrap();

        let report = verify_snapshot(dir.path(), Some(&name)).unwrap();

        assert_eq!(report.extra, vec!["intruder.txt".to_string()]);
        assert!(report.ok(), "extra files do not fail the verification");
    }

    #[test]
    fn verify_reports_a_snapshot_without_index() {
        let dir = tempdir().unwrap();
        let store = SnapshotStore::new(dir.path());
        std::fs::create_dir_all(store.manifest_path.parent().unwrap()).unwrap();
        std::fs::write(
            &store.manifest_path,
            r#"{"snapshots":[{"dir_name":"old","created_at":"2026-01-01T00:00:00Z","files":1,"bytes":1}]}"#,
        )
        .unwrap();

        let err = verify_snapshot(dir.path(), None).unwrap_err();

        assert!(err.contains("no index"), "got {err}");
    }

    #[test]
    fn verify_explains_an_unknown_snapshot_name() {
        let dir = tempdir().unwrap();
        let (_, name) = snapshot_of(dir.path());

        let err = verify_snapshot(dir.path(), Some("nope")).unwrap_err();

        assert!(err.contains(&name), "got {err}");
    }
}
