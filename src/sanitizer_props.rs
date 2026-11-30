//! Property tests for the three sanitisers.
//!
//! Each one guards a security boundary, so an example-based test is not enough:
//! the inputs come from config files on an untrusted key (paths and names) and
//! from the canonical payload that gets signed.
//!
//! * `sanitize_dest` decides where inside the key a rule writes. Any input that
//!   produced an absolute path or a `..` component would let a crafted config
//!   write outside the backup root.
//! * `sanitize_log_name` becomes a file name in the log directory. It must stay
//!   a single, usable path component on every platform.
//! * `canonical_form` is what the HMAC covers. Two different configs must never
//!   produce the same payload, or a signature would authenticate both.

use proptest::prelude::*;

use crate::handler::backup::{sanitize_dest, sanitize_log_name};
use crate::models::device::{BackupRule, DeviceAction, DeviceConfig};
use crate::storage::canonical_form;

fn config_with(name: &str, source: &str, excludes: Vec<String>) -> DeviceConfig {
    DeviceConfig {
        name: name.to_string(),
        vendor_id: 0x1234,
        product_id: 0x5678,
        uuid: Some("ABCD-1234".into()),
        signature: None,
        action: DeviceAction::Whitelist,
        backup_rules: vec![BackupRule {
            source_path: source.to_string(),
            destination_path: "docs".into(),
            exclude: excludes,
            delete_missing: true,
            incremental: true,
            snapshot_retention: None,
            post_backup_script: Some("echo done".into()),
            unmount_after: false,
            durability: crate::sync::Durability::default(),
        }],
    }
}

proptest! {
    #[test]
    fn destination_never_escapes(raw in any::<String>()) {
        if let Some(dest) = sanitize_dest(&raw) {
            prop_assert!(!dest.is_empty());
            // Every component must be a plain name: no root, no prefix, no
            // parent, no current directory.
            for part in std::path::Path::new(&dest).components() {
                prop_assert!(
                    matches!(part, std::path::Component::Normal(_)),
                    "non-normal component {:?} in {:?}",
                    part,
                    dest
                );
            }
            for part in dest.split('/') {
                prop_assert!(!part.is_empty(), "empty component in {:?}", dest);
                prop_assert!(part != "." && part != "..", "escaping component in {:?}", dest);
            }
            // What the rest of the code does with it: join it under a root and
            // check the result stayed inside that root.
            let root = std::path::Path::new("/key/backups");
            let joined = root.join(&dest);
            prop_assert!(joined.starts_with(root));
        }
    }

    #[test]
    fn log_name_is_a_single_safe_component(raw in any::<String>()) {
        let name = sanitize_log_name(&raw);
        prop_assert!(!name.is_empty());
        prop_assert!(name.len() <= 64, "too long: {:?}", name);
        prop_assert!(!name.contains('/') && !name.contains('\\'));
        prop_assert!(!name.contains('\0'));
        prop_assert!(!name.ends_with('.'));
        prop_assert!(name != "." && name != "..");
        prop_assert!(
            name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')),
            "unexpected character in {:?}",
            name
        );
        let file = std::path::Path::new("/logs").join(format!("{name}.log"));
        prop_assert_eq!(file.parent(), Some(std::path::Path::new("/logs")));
        // Windows refuses these names with or without an extension.
        let upper = name.to_ascii_uppercase();
        let reserved = ["CON", "PRN", "AUX", "NUL"]
            .iter()
            .any(|r| upper == *r)
            || (upper.len() == 4
                && (upper.starts_with("COM") || upper.starts_with("LPT"))
                && upper.as_bytes()[3].is_ascii_digit());
        prop_assert!(!reserved, "reserved device name {:?}", name);
    }

    #[test]
    fn canonical_form_distinguishes_names(a in any::<String>(), b in any::<String>()) {
        prop_assume!(a != b);
        let ca = config_with(&a, "/home/me/docs", vec![]);
        let cb = config_with(&b, "/home/me/docs", vec![]);
        prop_assert_ne!(canonical_form(&ca), canonical_form(&cb));
    }

    #[test]
    fn canonical_form_distinguishes_sources(a in any::<String>(), b in any::<String>()) {
        prop_assume!(a != b);
        let ca = config_with("k", &a, vec![]);
        let cb = config_with("k", &b, vec![]);
        prop_assert_ne!(canonical_form(&ca), canonical_form(&cb));
    }

    #[test]
    fn canonical_form_distinguishes_excludes(
        a in prop::collection::vec(any::<String>(), 0..4),
        b in prop::collection::vec(any::<String>(), 0..4),
    ) {
        // An empty pattern is a no-op for gitignore, so `[]` and `[""]` share
        // a payload without sharing a behaviour; skip that case.
        prop_assume!(a != b);
        prop_assume!(a.iter().all(|s| !s.is_empty()) && b.iter().all(|s| !s.is_empty()));
        let ca = config_with("k", "/home/me/docs", a);
        let cb = config_with("k", "/home/me/docs", b);
        prop_assert_ne!(canonical_form(&ca), canonical_form(&cb));
    }
}

#[cfg(test)]
mod examples {
    use super::*;

    #[test]
    fn traversal_attempts_collapse_to_nothing() {
        for raw in ["../..", "..", ".", "/", ""] {
            assert_eq!(sanitize_dest(raw), None, "{raw:?} must vanish");
        }
        // An absolute path loses its root and stays inside the backup root.
        assert_eq!(sanitize_dest("/etc").as_deref(), Some("etc"));
        assert_eq!(sanitize_dest("a/../../b").as_deref(), Some("a/b"));
    }

    #[test]
    fn a_key_named_like_a_windows_device_still_gets_a_log() {
        for reserved in ["CON", "con", "NUL", "COM1", "lpt9"] {
            let name = sanitize_log_name(reserved);
            assert!(
                name.starts_with('_'),
                "{reserved:?} must not stay a reserved name, got {name:?}"
            );
        }
        assert_eq!(sanitize_log_name("CONSOLE"), "CONSOLE");
    }

    #[test]
    fn a_control_character_name_still_gives_a_usable_file() {
        let name = sanitize_log_name("SanDisk\u{0}Ultra\n");
        assert_eq!(name, "SanDisk_Ultra_");
    }
}
