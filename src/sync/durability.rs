//! Durability policy: when, and how, written data is forced to the device.
//!
//! ## Why the flush is deferred
//!
//! An fsync on a USB key costs ~1–20 ms, and 100 ms+ on cheap media (the FTL
//! has to flush its own cache). Doing one per file turns a 100k-file backup
//! into `100k × 5 ms = 500 s` spent purely on fsync. So the copies run with
//! buffered I/O and the data lives in the kernel page cache until the very
//! end, when one flush pass makes it durable. Do not report "backup complete,
//! safe to unplug" before that pass finishes.
//!
//! What a yanked key can still cost is the transfer window, not the backup:
//! every file that finished copying is whole, because each one is renamed into
//! place ([`crate::sync::copy`]).
//!
//! ## What gets flushed
//!
//! Two things must be durable for a file to survive a yank:
//!
//! * the file's **data** — `fsync` on the file's fd.
//! * the file's **directory entry** — `fsync` on the parent directory's fd.
//!   (fsync on a dir fd flushes name→inode links, *not* file data, so both
//!   are needed.)
//!
//! [`Durability::Volume`] replaces those two passes with one `syncfs` on the
//! destination volume, which covers both; see [`sync_volume`].
//!
//! ## Portability
//!
//! `File::sync_all` maps to `fsync` on Unix and `FlushFileBuffers` on Windows,
//! so the per-file pass is portable with no platform code. macOS's stricter
//! `fcntl(F_FULLFSYNC)` is a later refinement behind `cfg`; `sync_all` (plain
//! fsync) is correct there, just less forceful about the drive cache.
//!
//! The engine, not this module, owns the ordering and the parallelism: it
//! syncs every file before any directory, on its metadata pool.

use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io;
use std::path::Path;

/// When (and whether) to fsync.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Durability {
    /// No fsync at all. Fastest. Risk: yanking the key mid-run loses the tail
    /// of the transfer.
    None,
    /// fsync each written file at the end of the run, in parallel, then each
    /// touched directory. The recommended default: near `None`'s speed with a
    /// whole-tree guarantee.
    #[default]
    BatchedFinal,
    /// One `syncfs` on the destination volume instead of one fsync per file
    /// (Linux only; other platforms fall back to `BatchedFinal`). Flushes the
    /// whole filesystem the key is mounted as, which is what a destination
    /// holding nothing but backups wants.
    Volume,
    /// fsync each file as it is written. Slow. Only for fragile media.
    PerFile,
}

impl Durability {
    /// True for the value a rule gets when its config says nothing, so
    /// serialisation can leave the field out.
    pub fn is_default(&self) -> bool {
        *self == Durability::BatchedFinal
    }
}

/// Open `path` and fsync its data. Portable (`fsync` / `FlushFileBuffers`).
///
/// `FlushFileBuffers` needs a handle with write access on Windows (fsync
/// works on any fd on Unix), so open write-first and fall back to a
/// read-only open: plain files stay flushable on both platforms, and
/// read-only destinations keep working on Unix.
pub fn sync_file_at(path: &Path) -> io::Result<()> {
    let file = File::options()
        .write(true)
        .open(path)
        .or_else(|_| File::open(path))?;
    file.sync_all()
}

/// Open the directory at `dir` and fsync its entries (name→inode links).
///
/// On Unix this opens the directory itself. On Windows opening a directory as a
/// file is not supported the same way, so this degrades to a no-op success —
/// directory-entry durability there relies on `FlushFileBuffers` of the volume,
/// which the OS does more eagerly anyway.
#[cfg(unix)]
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    let file = File::open(dir)?;
    file.sync_all()
}

#[cfg(not(unix))]
pub fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// Flush the whole filesystem `dir` lives on, data and directory entries
/// alike, with a single syscall.
///
/// On Linux this is `syncfs(2)` on a descriptor for `dir`: one round trip with
/// the device instead of one per file, at the price of flushing whatever else
/// shares that filesystem. For a key that holds nothing but backups — the
/// normal case — that price is zero.
///
/// Other platforms have no equivalent that is not process-global, so this is a
/// no-op there and the engine maps [`Durability::Volume`] to
/// [`Durability::BatchedFinal`].
#[cfg(target_os = "linux")]
pub fn sync_volume(dir: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;

    unsafe extern "C" {
        fn syncfs(fd: i32) -> i32;
    }

    let file = File::open(dir)?;
    // SAFETY: the descriptor stays open for the call, and `syncfs` only reads it.
    let rc = unsafe { syncfs(file.as_raw_fd()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(target_os = "linux"))]
pub fn sync_volume(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// Convenience: fsync a single file's data in place (used by `PerFile`).
pub fn sync_file(file: &File) -> io::Result<()> {
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use std::fs;
    use tempfile::tempdir;

    #[derive(Deserialize)]
    struct Holder {
        durability: Durability,
    }

    #[test]
    fn default_mode_is_batched_final() {
        assert_eq!(Durability::default(), Durability::BatchedFinal);
        assert!(Durability::BatchedFinal.is_default());
        assert!(!Durability::None.is_default());
        assert!(!Durability::Volume.is_default());
    }

    #[test]
    fn modes_are_spelled_out_in_the_config() {
        for (text, want) in [
            ("none", Durability::None),
            ("batched_final", Durability::BatchedFinal),
            ("volume", Durability::Volume),
            ("per_file", Durability::PerFile),
        ] {
            let got: Holder = toml::from_str(&format!("durability = \"{text}\"")).unwrap();
            assert_eq!(got.durability, want, "{text}");
        }
    }

    #[test]
    fn an_unknown_mode_is_a_config_error() {
        assert!(toml::from_str::<Holder>("durability = \"sometimes\"").is_err());
    }

    #[test]
    fn sync_file_at_works_on_a_written_file() {
        let dir = tempdir().unwrap();
        let f = dir.path().join("a.txt");
        fs::write(&f, b"data").unwrap();
        sync_file_at(&f).unwrap();
    }

    #[test]
    fn sync_file_at_reports_a_missing_file() {
        let dir = tempdir().unwrap();
        assert!(sync_file_at(&dir.path().join("ghost")).is_err());
    }

    #[test]
    fn sync_dir_works() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), b"data").unwrap();
        sync_dir(dir.path()).unwrap();
    }

    #[test]
    fn sync_volume_works_on_a_directory() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), b"data").unwrap();
        sync_volume(dir.path()).unwrap();
    }
}
