//! Progress reporting and final run statistics.
//!
//! The engine emits [`Progress`] through a callback while running and returns
//! a [`Stats`] summary when the run finishes. Both are cheap `Copy` structs so
//! they can be read from an `indicatif` bar without allocation.

use std::path::PathBuf;
use std::time::Duration;

/// Which pass of a snapshot run a [`Progress`] describes. The copy writes the
/// new files; the index pass then reads them back to hash them, which is slow
/// enough on a key to deserve its own label.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    /// Walking the source and the base snapshot: metadata only, and the only
    /// phase whose size is not known when it starts.
    Scan,
    #[default]
    Copy,
    Index,
}

/// A snapshot of run progress, emitted periodically and per completed file.
#[derive(Clone, Debug, Default)]
pub struct Progress {
    /// Progress across the whole run: a snapshot counts its copy and the
    /// hashing pass that follows, so the bar never goes backwards between the
    /// two. A plain mirror run is one phase, and these are its numbers.
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
    /// Progress within the current [`Phase`], for the message: "copying 12 of
    /// 300" while the overall bar is at 40 %.
    pub phase_done: u64,
    pub phase_total: u64,
    pub phase: Phase,
    /// The file currently being copied, if any.
    pub current_file: Option<PathBuf>,
}

impl Progress {
    /// Completion in the range `0..=100`. Falls back to the file ratio when
    /// no bytes are planned (symlink- or removal-only runs), and reports 100
    /// when there is nothing to do at all.
    ///
    /// A [`Phase::Scan`] event is always 0: the walk has no share of the run
    /// yet, because what the copy will cost is not known until it ends.
    pub fn percent(&self) -> u64 {
        if self.phase == Phase::Scan {
            return 0;
        }
        let percent = self
            .bytes_done
            .saturating_mul(100)
            .checked_div(self.bytes_total)
            .or_else(|| {
                self.files_done
                    .saturating_mul(100)
                    .checked_div(self.files_total)
            })
            .unwrap_or(100);
        percent.min(100)
    }
}

/// Outcome counters for a completed run.
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub files_copied: u64,
    /// Files represented by a hard link to a previous snapshot (cheap).
    pub files_linked: u64,
    /// Files left in a previous snapshot and referenced from this snapshot's
    /// index (used where the filesystem cannot hard-link).
    pub files_pointed: u64,
    /// Files already up to date and skipped.
    pub files_skipped: u64,
    pub files_removed: u64,
    pub dirs_created: u64,
    pub bytes_copied: u64,
    /// Symlinks recreated verbatim (never dereferenced).
    pub symlinks_preserved: u64,
    /// Symlinks that could not be recreated (privilege / FAT).
    pub symlinks_failed: u64,
    /// Files that failed to copy for any reason. Drives `PartialFailure`.
    pub errors: u64,
    pub elapsed: Duration,
}

impl Stats {
    /// True when at least one file failed.
    pub fn is_partial_failure(&self) -> bool {
        self.errors > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percent_is_zero_safe() {
        let p = Progress::default();
        assert_eq!(p.percent(), 100);
    }

    #[test]
    fn percent_reports_progress() {
        let p = Progress {
            bytes_done: 50,
            bytes_total: 200,
            ..Default::default()
        };
        assert_eq!(p.percent(), 25);
    }

    #[test]
    fn a_scan_event_has_no_percentage() {
        let p = Progress {
            phase: Phase::Scan,
            phase_done: 500,
            phase_total: 900,
            ..Default::default()
        };
        assert_eq!(p.percent(), 0);
    }

    #[test]
    fn phase_defaults_to_copy() {
        assert_eq!(Progress::default().phase, Phase::Copy);
    }

    #[test]
    fn percent_falls_back_to_files_without_bytes() {
        let p = Progress {
            files_done: 2,
            files_total: 4,
            ..Default::default()
        };
        assert_eq!(p.percent(), 50);
    }

    #[test]
    fn percent_is_capped_at_100() {
        let p = Progress {
            bytes_done: 300,
            bytes_total: 200,
            ..Default::default()
        };
        assert_eq!(p.percent(), 100);
    }

    #[test]
    fn partial_failure_flag() {
        let mut s = Stats::default();
        assert!(!s.is_partial_failure());
        s.errors = 1;
        assert!(s.is_partial_failure());
    }
}
