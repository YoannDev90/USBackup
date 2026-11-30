//! Free-space preflight.
//!
//! A run is planned before it writes anything, so the number of bytes it needs
//! is known exactly. Comparing that with the destination volume's free space
//! turns a mid-run `ENOSPC` — a half-filled key, an incomplete snapshot — into
//! a clean refusal that happens before the first byte is written.

use std::path::Path;

use crate::sync::compare::{bytes_to_copy, PlanItem};

/// Outcome of comparing a plan with the destination's free space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpaceVerdict {
    /// The volume can take the whole plan.
    Enough { free: u64 },
    /// The plan does not fit.
    Short { needed: u64, free: u64 },
}

/// Compare `needed` with `free`.
///
/// A `free` of 0 means the volume could not be resolved: refusing on that
/// basis would block backups on any filesystem the platform reports as 0
/// available (a network mount, a stale entry), so it counts as enough.
pub fn verdict(needed: u64, free: u64) -> SpaceVerdict {
    if free > 0 && needed > free {
        SpaceVerdict::Short { needed, free }
    } else {
        SpaceVerdict::Enough { free }
    }
}

/// Space verdict for `plan` against the volume holding `dst`.
pub fn check_plan(plan: &[PlanItem], dst: &Path) -> SpaceVerdict {
    verdict(bytes_to_copy(plan), crate::tune::free_bytes(dst))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enough_space_reports_the_free_bytes() {
        assert_eq!(verdict(50, 100), SpaceVerdict::Enough { free: 100 });
    }

    #[test]
    fn shortfall_reports_needed_and_free() {
        assert_eq!(
            verdict(100, 40),
            SpaceVerdict::Short {
                needed: 100,
                free: 40
            }
        );
    }

    #[test]
    fn exact_fit_is_enough() {
        assert_eq!(verdict(100, 100), SpaceVerdict::Enough { free: 100 });
    }

    #[test]
    fn unknown_free_space_does_not_block_a_backup() {
        assert_eq!(verdict(100, 0), SpaceVerdict::Enough { free: 0 });
    }

    #[test]
    fn empty_plan_fits_anywhere() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            check_plan(&[], dir.path()),
            SpaceVerdict::Enough { .. }
        ));
    }
}
