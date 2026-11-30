//! Atomic file copy.
//!
//! The single most important property here is that a destination path is
//! **never left partially written**. We write into a sibling temp file and
//! `rename()` it into place, which is atomic on every filesystem we care about
//! (ext4, APFS, NTFS, and the FAT family as long as temp and destination are
//! on the same volume — which they always are, since we create the temp next
//! to the destination).
//!
//! Consequences:
//!
//! * A crash or a yanked USB key mid-copy leaves a `*.usbackup.tmp-*` orphan,
//!   never a truncated destination. The next scan ignores/cleans these.
//! * Readers of the destination always see either the old file or the complete
//!   new one.
//!
//! The caller supplies the scratch buffer so a `Bulk` worker allocates it once
//! and reuses it across every file it copies — no per-file allocation.

use crate::sync::error::{Result, SyncError};
use crate::sync::meta;
use std::fs::File;
use std::io::{Read, Write};
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Accessibility hints for the copy loop.
///
/// A backup reads each source file once and never again, so telling the kernel
/// that lets it drop the pages behind the read instead of evicting something
/// useful; marking the write stream sequential lets writeback start earlier
/// and keeps a multi-gigabyte copy from ending in one long flush. Both are
/// advisory: they change performance, never correctness, and are ignored by
/// filesystems that do not care.
#[cfg(target_os = "linux")]
mod advice {
    use super::{AsRawFd, RawFd};

    const POSIX_FADV_SEQUENTIAL: i32 = 2;
    const POSIX_FADV_DONTNEED: i32 = 4;

    unsafe extern "C" {
        fn posix_fadvise(fd: i32, offset: i64, len: i64, advice: i32) -> i32;
    }

    fn advise(fd: RawFd, hint: i32) {
        // SAFETY: the descriptor is open for the duration of the call and the
        // hint is one of the POSIX constants above.
        unsafe {
            posix_fadvise(fd, 0, 0, hint);
        }
    }

    pub fn sequential(file: &std::fs::File) {
        advise(file.as_raw_fd(), POSIX_FADV_SEQUENTIAL);
    }

    pub fn drop_cache(file: &std::fs::File) {
        advise(file.as_raw_fd(), POSIX_FADV_DONTNEED);
    }
}

/// Default scratch buffer for `Bulk` copies (design §7.3).
pub const BULK_BUFFER: usize = 1024 * 1024; // 1 MiB

/// Reduced scratch buffer for many-small-files (`Metadata`) copies.
pub const META_BUFFER: usize = 64 * 1024; // 64 KiB

/// Distinguishes temp files created by this process from unrelated litter.
pub const TEMP_PREFIX: &str = ".usbackup.tmp-";

/// Monotonic counter so two concurrent copies in one process never collide.
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Build the temp path for `dst`: a sibling in the same directory so the final
/// `rename` stays on one filesystem (a requirement for atomicity).
pub(crate) fn temp_path(dst: &Path) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = dst
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());

    let temp_name = format!("{file_name}{TEMP_PREFIX}{}-{n}", std::process::id());
    match dst.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(temp_name),
        _ => PathBuf::from(temp_name),
    }
}

/// True when `path` looks like one of our temp files (used by the scanner to
/// skip or clean orphans).
pub fn is_temp_file(path: &Path) -> bool {
    path.file_name()
        .map(|n| n.to_string_lossy().contains(TEMP_PREFIX))
        .unwrap_or(false)
}

/// Copy `src` to `dst` atomically, using the caller-supplied `buf` as scratch.
///
/// Returns the number of bytes written. Metadata (mtime + permissions) is
/// preserved via [`crate::sync::meta`]. On any error the temp file is removed,
/// so a failed copy leaves no litter.
pub fn copy_file_atomic(src: &Path, dst: &Path, buf: &mut [u8]) -> Result<u64> {
    let mut reader = File::open(src).map_err(|e| SyncError::io(src, e))?;
    #[cfg(target_os = "linux")]
    advice::sequential(&reader);
    let temp = temp_path(dst);

    let written = (|| -> Result<u64> {
        let mut writer = File::create(&temp).map_err(|e| SyncError::io(&temp, e))?;
        #[cfg(target_os = "linux")]
        advice::sequential(&writer);
        let mut total: u64 = 0;

        loop {
            let n = reader.read(buf).map_err(|e| SyncError::io(src, e))?;
            if n == 0 {
                break;
            }
            writer
                .write_all(&buf[..n])
                .map_err(|e| SyncError::io(&temp, e))?;
            total += n as u64;
        }

        // A big source has just filled the page cache with data nothing will
        // read again before the key is unplugged; small files are cheap enough
        // that the extra syscall is not worth it.
        #[cfg(target_os = "linux")]
        if total >= BULK_BUFFER as u64 {
            advice::drop_cache(&reader);
        }

        // No per-file fsync: the engine flushes once at the end of the run
        // (see `SyncEngine::durability`), so a slow key does not serialize the
        // copy pool. Atomically move the temp into place.
        rename_into_place(&temp, dst).map_err(|e| SyncError::io(dst, e))?;

        // Preserve mtime/permissions. A failure here does not undo the copy.
        if let Err(e) = meta::copy_metadata(src, dst) {
            log::debug!(
                "copied {} but could not preserve metadata: {}",
                dst.display(),
                e
            );
        }

        Ok(total)
    })();

    if written.is_err() {
        // Best-effort cleanup of the orphan temp file.
        let _ = std::fs::remove_file(&temp);
    }

    written
}

/// Move `temp` onto `dst`, replacing it.
///
/// On Windows the rename fails with a sharing violation while an antivirus,
/// the search indexer or a previously opened handle still holds either file;
/// the window is milliseconds, so a short retry turns a failed backup into a
/// slow one. Elsewhere a rename either works or fails for a real reason, and
/// the loop runs once.
fn rename_into_place(temp: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    const ATTEMPTS: usize = 3;
    #[cfg(not(windows))]
    const ATTEMPTS: usize = 1;

    let mut delay = std::time::Duration::from_millis(50);
    for attempt in 1..=ATTEMPTS {
        match std::fs::rename(temp, dst) {
            Ok(()) => return Ok(()),
            Err(e) if attempt < ATTEMPTS && is_transient(&e) => {
                log::debug!("rename {} failed ({e}), retrying", dst.display());
                std::thread::sleep(delay);
                delay *= 3;
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("the loop returns on its last attempt")
}

/// Whether a rename error is a temporary sharing/access conflict. Windows
/// codes: 5 = ACCESS_DENIED, 32 = SHARING_VIOLATION, 33 = LOCK_VIOLATION.
fn is_transient(_e: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        matches!(_e.raw_os_error(), Some(5) | Some(32) | Some(33))
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn bulk_buf() -> Vec<u8> {
        vec![0u8; BULK_BUFFER]
    }

    #[test]
    fn copies_content_and_returns_size() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("a.bin");
        let dst = dir.path().join("b.bin");
        let payload = vec![7u8; 3 * 1024 * 1024]; // > 1 MiB, forces loop
        fs::write(&src, &payload).unwrap();

        let mut buf = bulk_buf();
        let n = copy_file_atomic(&src, &dst, &mut buf).unwrap();

        assert_eq!(n, payload.len() as u64);
        assert_eq!(fs::read(&dst).unwrap(), payload);
    }

    #[test]
    fn rename_over_an_existing_file_replaces_it() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");
        let mut buf = bulk_buf();

        fs::write(&src, b"first").unwrap();
        copy_file_atomic(&src, &dst, &mut buf).unwrap();
        fs::write(&src, b"second").unwrap();
        copy_file_atomic(&src, &dst, &mut buf).unwrap();

        assert_eq!(fs::read(&dst).unwrap(), b"second");
    }

    #[test]
    fn rename_reports_a_missing_parent() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src.bin");
        fs::write(&src, b"x").unwrap();
        let dst = dir.path().join("nope").join("dst.bin");

        assert!(copy_file_atomic(&src, &dst, &mut bulk_buf()).is_err());
        // The temp file was created in the same (missing) directory, so there
        // is nothing to leak; the important part is the error is reported.
        assert!(!dst.exists());
    }

    #[test]
    fn sharing_violations_are_transient_only_on_windows() {
        let sharing = std::io::Error::from_raw_os_error(32);
        let missing = std::io::Error::from_raw_os_error(2);

        assert_eq!(is_transient(&sharing), cfg!(windows));
        assert!(!is_transient(&missing));
    }

    #[test]
    fn copies_empty_file() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("empty");
        let dst = dir.path().join("out");
        fs::write(&src, b"").unwrap();

        let mut buf = bulk_buf();
        let n = copy_file_atomic(&src, &dst, &mut buf).unwrap();

        assert_eq!(n, 0);
        assert_eq!(fs::read(&dst).unwrap(), b"");
    }

    #[test]
    fn preserves_source_mtime() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("a");
        let dst = dir.path().join("b");
        fs::write(&src, b"data").unwrap();

        let want = std::time::SystemTime::now() - std::time::Duration::from_secs(900);
        meta::set_mtime(&src, want).unwrap();

        let mut buf = bulk_buf();
        copy_file_atomic(&src, &dst, &mut buf).unwrap();

        let got = fs::metadata(&dst).unwrap().modified().unwrap();
        let delta = got
            .duration_since(want)
            .or_else(|_| want.duration_since(got))
            .unwrap();
        assert!(delta < std::time::Duration::from_secs(2));
    }

    #[test]
    fn no_temp_file_remains_after_success() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("a");
        let dst = dir.path().join("b");
        fs::write(&src, b"x").unwrap();

        let mut buf = bulk_buf();
        copy_file_atomic(&src, &dst, &mut buf).unwrap();

        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| is_temp_file(&e.path()))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp file left behind: {:?}",
            leftovers
        );
    }

    #[test]
    fn failed_copy_leaves_no_temp_and_no_destination() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        let dst = dir.path().join("b");

        let mut buf = bulk_buf();
        let res = copy_file_atomic(&missing, &dst, &mut buf);
        assert!(res.is_err());

        assert!(!dst.exists());
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| is_temp_file(&e.path()))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp litter on failure: {:?}",
            leftovers
        );
    }

    #[test]
    fn temp_files_are_distinguishable() {
        let p = Path::new("/x/y/file.usbackup.tmp-1234-0");
        assert!(is_temp_file(p));
        assert!(!is_temp_file(Path::new("/x/y/regular.txt")));
        assert!(!is_temp_file(Path::new("/x/y/.usbackup.toml")));
    }

    #[test]
    fn temp_path_is_sibling_of_destination() {
        let dst = Path::new("/mnt/usb/backups/file.txt");
        let t = temp_path(dst);
        assert_eq!(t.parent().unwrap(), Path::new("/mnt/usb/backups"));
        assert!(is_temp_file(&t));
    }

    #[test]
    fn temp_paths_are_unique_per_call() {
        let dst = Path::new("/x/f");
        let a = temp_path(dst);
        let b = temp_path(dst);
        assert_ne!(a, b);
    }
}
