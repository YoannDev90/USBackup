//! Cross-process serialization of backup runs.
//!
//! [`crate::backup_lock`] only serializes tasks inside one process. A daemon
//! and a cron `usbackup --once` are two processes, and both would write and
//! prune the same destination. This module adds an advisory file lock in the
//! local config directory: it dies with the process, so a killed run never
//! leaves the key locked, and it never touches the key itself.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use fs2::FileExt;

/// Held for the duration of a run; the OS releases the lock on drop.
#[derive(Debug)]
pub struct RunLock {
    _file: File,
}

/// Take the lock for `key`, or `Ok(None)` when another process holds it.
///
/// An I/O error is returned to the caller, which decides whether to continue:
/// a backup is more important than cross-process protection.
pub fn try_acquire(key: &str) -> io::Result<Option<RunLock>> {
    try_acquire_in(&crate::storage::get_config_dir(), key)
}

/// [`try_acquire`] against an explicit directory (tests).
pub(crate) fn try_acquire_in(dir: &Path, key: &str) -> io::Result<Option<RunLock>> {
    let locks = dir.join("locks");
    std::fs::create_dir_all(&locks)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&locks, std::fs::Permissions::from_mode(0o700));
    }
    let path: PathBuf = locks.join(format!(
        "{}.lock",
        crate::handler::backup::sanitize_log_name(key)
    ));
    // Never truncate: the file is only a lock handle, and truncating a
    // file another process holds open is pointless churn.
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(RunLock { _file: file })),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn second_acquire_for_the_same_key_is_refused() {
        let dir = tempdir().unwrap();
        let first = try_acquire_in(dir.path(), "ABCD-1234").unwrap();
        assert!(first.is_some());
        assert!(try_acquire_in(dir.path(), "ABCD-1234").unwrap().is_none());
    }

    #[test]
    fn different_keys_do_not_block_each_other() {
        let dir = tempdir().unwrap();
        let _a = try_acquire_in(dir.path(), "AAAA-1111").unwrap().unwrap();
        assert!(try_acquire_in(dir.path(), "BBBB-2222").unwrap().is_some());
    }

    #[test]
    fn dropping_the_guard_releases_the_lock() {
        let dir = tempdir().unwrap();
        drop(try_acquire_in(dir.path(), "ABCD-1234").unwrap().unwrap());
        assert!(try_acquire_in(dir.path(), "ABCD-1234").unwrap().is_some());
    }

    #[test]
    fn a_hostile_key_cannot_escape_the_lock_directory() {
        let dir = tempdir().unwrap();
        let _g = try_acquire_in(dir.path(), "../../etc/passwd")
            .unwrap()
            .unwrap();
        let entries: Vec<_> = std::fs::read_dir(dir.path().join("locks"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].parent().unwrap(), dir.path().join("locks"));
    }
}
