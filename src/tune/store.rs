//! On-disk cache of the smart-probe result, one file per device.
//!
//! The probe writes a few hundred megabytes to the key to measure it, which is
//! a poor trade for every single backup. The result depends on the key and the
//! port, not on the run, so it is cached and reused until it is stale.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

use super::Tuning;

/// How long a probe result stays usable.
pub const MAX_AGE_DAYS: i64 = 30;

/// One cached probe result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CachedTuning {
    /// Device the result belongs to (UUID, or the name as a fallback).
    pub device_key: String,
    /// When the probe ran.
    pub probed_at: DateTime<Utc>,
    /// What it measured.
    pub tuning: Tuning,
}

fn cache_path(dir: &Path, key: &str) -> PathBuf {
    dir.join("tuning").join(format!("{}.toml", safe_key(key)))
}

/// A key is a UUID in practice, but it comes from a config file, so it is
/// reduced to characters that cannot escape the cache directory.
fn safe_key(key: &str) -> String {
    let cleaned: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if cleaned.is_empty() || cleaned.chars().all(|c| c == '.') {
        "_".to_string()
    } else {
        cleaned
    }
}

/// Write via a temporary file and a rename, so a crash never leaves a half
/// written cache. Kept local rather than reusing `storage::write_atomic`:
/// `tune` is compiled on its own by the bench harness, which does not have the
/// binary's other modules.
fn write_private(path: &Path, content: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)
}

/// Read the cached result for `key`, if any and if it parses.
pub fn load(dir: &Path, key: &str) -> Option<CachedTuning> {
    let text = std::fs::read_to_string(cache_path(dir, key)).ok()?;
    toml::from_str(&text).ok()
}

/// Store a fresh probe result for `key`.
pub fn save(dir: &Path, key: &str, tuning: &Tuning) -> io::Result<()> {
    let path = cache_path(dir, key);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let entry = CachedTuning {
        device_key: key.to_string(),
        probed_at: Utc::now(),
        tuning: tuning.clone(),
    };
    let text = toml::to_string(&entry).map_err(io::Error::other)?;
    write_private(&path, text.as_bytes())
}

/// Whether `c` is recent enough to be reused at `now`.
pub fn should_reuse(c: &CachedTuning, now: DateTime<Utc>) -> bool {
    now.signed_duration_since(c.probed_at) < chrono::Duration::days(MAX_AGE_DAYS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Tuning {
        Tuning {
            metadata_concurrency: 6,
            bulk_concurrency: 2,
            buffer_size: 1 << 20,
            bulk_threshold: 4 << 20,
            hard_links: true,
            symlinks: true,
            free_bytes: 1234,
            note: Some("probe".into()),
        }
    }

    #[test]
    fn round_trip_survives_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), "ABCD-1234", &sample()).unwrap();

        let cached = load(dir.path(), "ABCD-1234").expect("cache written");

        assert_eq!(cached.tuning, sample());
        assert_eq!(cached.device_key, "ABCD-1234");
    }

    #[test]
    fn stale_cache_is_not_reused() {
        let cached = CachedTuning {
            device_key: "k".into(),
            probed_at: Utc::now() - chrono::Duration::days(MAX_AGE_DAYS + 1),
            tuning: sample(),
        };
        assert!(!should_reuse(&cached, Utc::now()));
    }

    #[test]
    fn fresh_cache_is_reused() {
        let cached = CachedTuning {
            device_key: "k".into(),
            probed_at: Utc::now() - chrono::Duration::days(1),
            tuning: sample(),
        };
        assert!(should_reuse(&cached, Utc::now()));
    }

    #[test]
    fn a_missing_or_broken_cache_is_just_absent() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path(), "nope").is_none());
        let path = cache_path(dir.path(), "broken");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"not toml").unwrap();
        assert!(load(dir.path(), "broken").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn cache_file_is_not_world_readable() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), "ABCD-1234", &sample()).unwrap();

        let mode = std::fs::metadata(cache_path(dir.path(), "ABCD-1234"))
            .unwrap()
            .permissions()
            .mode();

        assert_eq!(mode & 0o077, 0, "mode was {:o}", mode);
    }

    #[test]
    fn a_hostile_key_cannot_escape_the_cache_directory() {
        let dir = tempfile::tempdir().unwrap();
        save(dir.path(), "../../evil", &sample()).unwrap();

        let path = cache_path(dir.path(), "../../evil");
        assert_eq!(path.parent().unwrap(), dir.path().join("tuning"));
    }
}
