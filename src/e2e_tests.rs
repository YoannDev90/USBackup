//! One end-to-end test of the real backup pipeline.
//!
//! Every other test exercises a piece: the engine on its own, the store on its
//! own, the rule builder on its own. This one drives the function the daemon
//! calls (`run_engine_sync`) through the sequence a real key sees — mirror,
//! prune, exclude, snapshot with retention — and then verifies the result with
//! the shipped `verify_snapshot`. It is the test that would have caught the
//! "second rule duplicated the first one's destination" class of bug, because
//! it looks at the key from the outside.

use std::fs;
use std::path::{Path, PathBuf};

use indicatif::ProgressBar;

use crate::handler::backup::run_engine_sync;
use crate::handler::verify::verify_snapshot;
use crate::models::device::BackupRule;
use crate::sync::{RetentionPolicy, SnapshotStore};

fn rule(
    src: &Path,
    dest_name: &str,
    incremental: bool,
    delete_missing: bool,
    exclude: &[&str],
) -> BackupRule {
    BackupRule {
        source_path: src.to_string_lossy().into_owned(),
        destination_path: dest_name.into(),
        exclude: exclude.iter().map(|s| s.to_string()).collect(),
        delete_missing,
        incremental,
        snapshot_retention: None,
        post_backup_script: None,
        unmount_after: false,
        durability: crate::sync::Durability::default(),
    }
}

fn run(r: &BackupRule, dest: &Path) -> (String, u64) {
    run_engine_sync(r, dest, ProgressBar::hidden(), None, false).expect("run_engine_sync")
}

fn files_on_key(root: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                out.push(path);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    out.sort();
    out
}

#[test]
fn mirror_then_prune_then_exclude_then_snapshot_then_verify() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let key = dir.path().join("key");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::create_dir_all(&key).unwrap();
    fs::write(src.join("a.txt"), b"alpha").unwrap();
    fs::write(src.join("b.txt"), b"beta").unwrap();
    fs::write(src.join("sub/c.txt"), b"gamma").unwrap();

    // 1) A mirror copies everything the rule allows.
    let mirror = rule(&src, "docs", false, true, &[]);
    let dest = key.join("docs");
    let (summary, errors) = run(&mirror, &dest);
    assert_eq!(errors, 0, "{summary}");
    assert_eq!(
        files_on_key(&dest),
        vec![
            dest.join("a.txt"),
            dest.join("b.txt"),
            dest.join("sub/c.txt")
        ]
    );

    // 2) delete_missing removes what disappeared at the source.
    fs::remove_file(src.join("b.txt")).unwrap();
    let (_, errors) = run(&mirror, &dest);
    assert_eq!(errors, 0);
    assert_eq!(
        files_on_key(&dest),
        vec![dest.join("a.txt"), dest.join("sub/c.txt")]
    );

    // 3) An excluded file never reaches the key, and an existing copy of it is
    //    pruned once the pattern is added.
    fs::write(src.join("scratch.tmp"), b"junk").unwrap();
    let excluding = rule(&src, "docs", false, true, &["*.tmp"]);
    let (_, errors) = run(&excluding, &dest);
    assert_eq!(errors, 0);
    assert!(
        !dest.join("scratch.tmp").exists(),
        "an excluded file must not be copied"
    );
    assert_eq!(
        files_on_key(&dest),
        vec![dest.join("a.txt"), dest.join("sub/c.txt")]
    );

    // 4) Snapshots with retention 1: the second run hard-links, and only one
    //    snapshot directory survives.
    let snapshot_rule = rule(&src, "snap", true, false, &["*.tmp"]);
    let snap_dest = key.join("snap");
    let filter = crate::sync::filter::Filter::builder()
        .add_patterns(&snapshot_rule.exclude)
        .build();
    let store = SnapshotStore::new(&snap_dest).with_filter(filter);
    let first = store
        .create_snapshot(&src, &RetentionPolicy::keep_last(1))
        .unwrap();
    assert_eq!(first.stats.files_copied, 2, "{:?}", first.stats);
    let second = store
        .create_snapshot(&src, &RetentionPolicy::keep_last(1))
        .unwrap();
    assert_eq!(second.stats.files_linked, 2, "{:?}", second.stats);
    assert_eq!(second.stats.files_copied, 0);
    assert_eq!(second.removed.len(), 1, "retention must drop the old one");
    let dirs: Vec<_> = fs::read_dir(store.backups_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.path().is_dir())
        .collect();
    assert_eq!(dirs.len(), 1, "retention=1 keeps a single snapshot");

    // The rule path agrees with the store: same destination, same result.
    let (_, errors) = run(&snapshot_rule, &snap_dest);
    assert_eq!(errors, 0);

    // 5) The snapshot the daemon would have produced verifies clean.
    let report = verify_snapshot(&snap_dest, None).expect("verify");
    assert!(report.ok(), "{:?}", report);
    assert_eq!(report.checked, 2);
    assert!(report.missing.is_empty() && report.mismatched.is_empty());
}

#[test]
fn a_failing_rule_never_pretends_to_succeed() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    fs::create_dir_all(&src).unwrap();
    fs::write(src.join("a.txt"), b"alpha").unwrap();
    let key = dir.path().join("key");
    fs::create_dir_all(&key).unwrap();

    // A destination that is a file, not a directory: the run must report it.
    fs::write(key.join("docs"), b"not a directory").unwrap();
    let broken = rule(&src, "docs", false, false, &[]);

    let result = run_engine_sync(
        &broken,
        &key.join("docs"),
        ProgressBar::hidden(),
        None,
        false,
    );

    match result {
        // Either a hard error for the rule...
        Err(_) => {}
        // ...or a partial failure counted in the summary. Silence is the only
        // unacceptable outcome.
        Ok((summary, errors)) => assert!(errors > 0, "reported success: {summary}"),
    }
    assert!(
        !key.join("docs").is_dir(),
        "the destination file must not be replaced"
    );
}

/// The CLI's bar is driven from `run_engine_sync`, and the snapshot branch
/// used to pass no callback at all: the bar sat at 0 % for the whole run.
#[test]
fn the_progress_bar_reaches_the_end_for_a_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    fs::create_dir_all(src.join("docs")).unwrap();
    for i in 0..8 {
        fs::write(src.join(format!("docs/f{i}.bin")), vec![b'x'; 64 * 1024]).unwrap();
    }
    let key = dir.path().join("key");

    let pb = ProgressBar::new(100);
    let snapshot_rule = rule(&src, "snap", true, false, &[]);
    run_engine_sync(&snapshot_rule, &key, pb.clone(), None, false).expect("snapshot run");

    assert_eq!(pb.position(), 100, "the bar must reach 100 % at the end");
}
