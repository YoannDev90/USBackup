# Verify & Restore Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let a user prove a backup is readable (`usbackup verify`) and get it back (`usbackup restore`), using a per-file hash index written next to each snapshot.

**Architecture:** Snapshots are directories under `<key>/backups/<dir>/`, described by `<key>/.usbackup/snapshots.json` (counts only, today). Task 1 adds a sibling JSONL index with one `{path, len, xxh3}` line per file. Tasks 2 and 3 are pure filesystem functions over that store (`verify_snapshot`, `restore_snapshot`) that need no hardware, plus thin CLI wrappers that resolve the key's mount point. Restore reuses the existing engine in the opposite direction (key → local disk), so symlinks, type changes and metadata behave exactly as they do during a backup.

**Tech Stack:** Rust 2021, `serde_json` (existing), `xxhash-rust` (existing, used by `src/sync/digest.rs`), `sha2`/`hmac` untouched, `SyncEngine` (existing).

**Spec:** gap #1 of the 2026-11-30 review (`docs/superpowers/plans/` sibling plans); source of truth is `src/sync/snapshot.rs` (`SnapshotStore`, `SnapshotEntry`, `RetentionPolicy`) and `src/sync/engine.rs` (`SyncEngine::run`).

## Global Constraints

- Restore and verify are **read-only on the key**. No code path may write, rename or delete anything under the snapshot store during these commands.
- The index is optional data: a snapshot created by an older binary must still load, list and prune correctly (`#[serde(default)]`).
- `xxh3` detects corruption (bit rot, truncated copy), not tampering. Say so in the help text and README; the config signature remains the authenticity mechanism.
- One commit per task, `type(scope): summary` style, ending with `Co-authored-by: openhands <openhands@all-hands.dev>`.
- `cargo fmt -- --check` and `cargo clippy --all-targets` clean after every task; `cargo test` green on Ubuntu, macOS and Windows.
- No new dependencies.

## Review Focus

- **A snapshot written by the previous release** (manifest without an index): verify must say "no index, run a new backup", never panic or silently report success.
- **A single flipped byte in the middle of a 4 GB file**: verify must report it as mismatched and exit non-zero.
- **A file deleted from the key by hand**: verify must report it missing, and restore must still restore everything else and then exit non-zero.
- **Restoring into a non-empty directory**: must refuse unless `--force`, so a mistyped `--to ~/Documents` cannot merge a stale tree into a live one.
- **A snapshot containing a symlink**: restore must recreate the link verbatim and never follow it (a link to `/etc` must not turn into a copy of `/etc`).

---

### Task 1: Per-file hash index for every snapshot

**Files:**
- Modify: `src/sync/snapshot.rs` (`SnapshotEntry`, `create_snapshot`, retention prune, tests)
- Modify: `src/sync/mod.rs` if a re-export is needed (`SnapshotEntry` is already exported)

**Interfaces:**
- Consumes: `crate::sync::digest::hash_file(&Path) -> io::Result<(u64 /*xxh3*/, u64 /*len*/)>`, `crate::sync::tree::scan`.
- Produces:
  - `pub const INDEX_DIR: &str = "indexes";` (under `MANIFEST_DIR`, i.e. `<key>/.usbackup/indexes/`) and `pub const INDEX_FILE: &str = "index.jsonl";`
  - `SnapshotEntry.index: Option<String>` (file name inside `INDEX_DIR`, `None` for legacy entries)
  - `pub struct IndexLine { pub path: String, pub len: u64, pub xxh3: String }` (serde `Serialize`/`Deserialize`)
  - `pub fn index_path(&self, dir_name: &str) -> PathBuf` on `SnapshotStore` — `<root>/.usbackup/indexes/<dir_name>.jsonl`
  - `pub fn load_index(&self, entry: &SnapshotEntry) -> Result<Option<Vec<IndexLine>>>`

- [ ] **Step 1: Write the failing tests**

In `src/sync/snapshot.rs` tests:

```rust
#[test]
fn snapshot_writes_an_index_with_one_line_per_file() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("src");
    seed(&src).unwrap();
    let store = SnapshotStore::new(dir.path());

    let report = store.create_snapshot(&src, &RetentionPolicy::default()).unwrap();

    let manifest = store.load().unwrap();
    let entry = &manifest.snapshots[0];
    assert_eq!(entry.index.as_deref(), Some("index.jsonl"));
    let lines = store.load_index(entry).unwrap().unwrap();
    assert_eq!(lines.len() as u64, report.stats.files_copied + report.stats.files_linked);

    let a = lines.iter().find(|l| l.path == "docs/a.txt").expect("indexed");
    let (hash, len) = crate::sync::digest::hash_file(&src.join("docs/a.txt")).unwrap();
    assert_eq!(a.len, len);
    assert_eq!(a.xxh3, format!("{:016x}", hash));
}

#[test]
fn pruned_snapshot_takes_its_index_with_it() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("src");
    seed(&src).unwrap();
    let store = SnapshotStore::new(dir.path());
    let first = store.create_snapshot(&src, &RetentionPolicy::default()).unwrap();
    let policy = RetentionPolicy::keep_last(1);
    store.create_snapshot(&src, &policy).unwrap();

    assert!(!store.index_path(&first.dir_name).exists());
}

#[test]
fn legacy_manifest_without_index_still_loads() {
    let dir = tempdir().unwrap();
    let store = SnapshotStore::new(dir.path());
    std::fs::create_dir_all(store.manifest_path.parent().unwrap()).unwrap();
    std::fs::write(
        &store.manifest_path,
        r#"{"snapshots":[{"dir_name":"2026-01-01_00-00-00","created_at":"2026-01-01T00:00:00Z","files":3,"bytes":42}]}"#,
    )
    .unwrap();

    let manifest = store.load().unwrap();
    assert_eq!(manifest.snapshots[0].index, None);
    assert!(store.load_index(&manifest.snapshots[0]).unwrap().is_none());
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test snapshot_writes_an_index pruned_snapshot_takes legacy_manifest 2>&1 | tail -20`
Expected: compile errors (`index`, `load_index`, `index_path` missing).

- [ ] **Step 3: Implement the index**

- `SnapshotEntry` gains `#[serde(default)] pub index: Option<String>`; `SnapshotManifest` has no `version` field, so nothing else changes in the format.
- After `engine.execute(...)` succeeds and `stats.errors == 0`, walk the *new snapshot directory* with `scan(&new_dir)`, hash every regular file with `digest::hash_file`, and write `{"path","len","xxh3"}` lines (JSONL, one per line, `path` relative with `/` separators) to `self.index_path(&dir_name)` created with `create_dir_all(INDEX_DIR)`.
- Write the index through a temp file + rename (same pattern as `save`), and set `entry.index = Some(INDEX_FILE.to_string())` before saving the manifest. If hashing fails, treat it as a run error: remove `new_dir`, return `SyncError::io`.
- In the retention prune, delete `self.index_path(&e.dir_name)` next to the snapshot directory.
- `load_index` returns `Ok(None)` when `entry.index` is `None`, `Ok(Some(lines))` otherwise (skipping blank lines), and an error when the file is missing for an entry that claims one.

- [ ] **Step 4: Run the tests**

Run: `cargo test 2>&1 | tail -3`
Expected: green, plus 3 tests.

- [ ] **Step 5: Commit**

```bash
git add src/sync/snapshot.rs
git commit -m "feat(snapshot): index every file with its length and xxh3"
```

---

### Task 2: `usbackup verify`

**Files:**
- Create: `src/handler/verify.rs`
- Modify: `src/handler/mod.rs` (`pub mod verify;`)
- Modify: `src/handler/backup.rs` (extract the mount resolution into `pub async fn resolve_mount(uuid: &str) -> Option<PathBuf>` in `src/handler/mod.rs`, reuse it in `trigger_backup_by_uuid`)
- Modify: `src/main.rs` (subcommand + `USAGE`)
- Modify: `README.md`

**Interfaces:**
- Consumes: Task 1's `load_index`/`index_path`, `SnapshotStore::{new, load}`, `crate::device::{find_partition_by_uuid, mount_partition}`.
- Produces:
  - `pub struct VerifyReport { pub snapshot: String, pub checked: u64, pub missing: Vec<String>, pub mismatched: Vec<String>, pub extra: Vec<String> }`
  - `pub fn verify_snapshot(store_root: &Path, snapshot: Option<&str>) -> Result<VerifyReport, String>` (`None` or `"latest"` = newest)
  - `pub async fn verify_device(uuid: &str, snapshot: Option<&str>) -> Result<VerifyReport, String>` (resolves the mount, then calls `verify_snapshot`)

- [ ] **Step 1: Write the failing tests**

In `src/handler/verify.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{RetentionPolicy, SnapshotStore};

    fn snapshot_of(dir: &Path) -> (SnapshotStore, String) {
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("docs")).unwrap();
        std::fs::write(src.join("docs/a.txt"), b"alpha").unwrap();
        std::fs::write(src.join("b.txt"), b"beta").unwrap();
        let store = SnapshotStore::new(dir);
        let report = store.create_snapshot(&src, &RetentionPolicy::default()).unwrap();
        (store, report.dir_name)
    }

    #[test]
    fn verify_passes_on_a_fresh_snapshot() {
        let dir = tempdir().unwrap();
        let (store, name) = snapshot_of(dir.path());
        let report = verify_snapshot(dir.path(), Some(&name)).unwrap();
        assert_eq!(report.checked, 2);
        assert!(report.missing.is_empty() && report.mismatched.is_empty());
        assert_eq!(store.load().unwrap().snapshots.len(), 1);
    }

    #[test]
    fn verify_detects_a_flipped_byte() {
        let dir = tempdir().unwrap();
        let (_, name) = snapshot_of(dir.path());
        let target = SnapshotStore::new(dir.path()).backups_dir.join(&name).join("b.txt");
        std::fs::write(&target, b"betA").unwrap();
        let report = verify_snapshot(dir.path(), Some(&name)).unwrap();
        assert_eq!(report.mismatched, vec!["b.txt".to_string()]);
    }

    #[test]
    fn verify_detects_a_missing_file() {
        let dir = tempdir().unwrap();
        let (_, name) = snapshot_of(dir.path());
        std::fs::remove_file(SnapshotStore::new(dir.path()).backups_dir.join(&name).join("b.txt")).unwrap();
        let report = verify_snapshot(dir.path(), Some(&name)).unwrap();
        assert_eq!(report.missing, vec!["b.txt".to_string()]);
    }

    #[test]
    fn verify_reports_a_snapshot_without_index() {
        let dir = tempdir().unwrap();
        let store = SnapshotStore::new(dir.path());
        std::fs::create_dir_all(store.manifest_path.parent().unwrap()).unwrap();
        std::fs::write(&store.manifest_path,
            r#"{"snapshots":[{"dir_name":"old","created_at":"2026-01-01T00:00:00Z","files":1,"bytes":1}]}"#).unwrap();
        let err = verify_snapshot(dir.path(), None).unwrap_err();
        assert!(err.contains("no index"), "got {err}");
    }
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test verify_ 2>&1 | tail -20`
Expected: compile error, module missing.

- [ ] **Step 3: Implement `verify_snapshot`**

Load the manifest (map errors to `String`), pick the entry (`snapshot` = `None`/`"latest"` → `manifest.snapshots.first()`, otherwise the entry whose `dir_name` matches; unknown name → error listing the available ones). `load_index`; `None` → `Err("snapshot '…' has no index (created before verify support); run a new backup")`. For each line, `digest::hash_file(store.backups_dir.join(<dir>).join(<path>))`: `NotFound` → `missing`, different len or hash → `mismatched`. Then `scan` the snapshot dir and collect paths absent from the index into `extra` (skip directories; report symlinks as `extra` only if not in the index — the index covers regular files only, so exclude symlinks from `extra`).

- [ ] **Step 4: Implement the CLI**

`main.rs`: `Some("verify") => { … }` reading `rest[1]` as the UUID and an optional `--snapshot <name>`. Print:

```
snapshot 2026-11-30_10-00-00: 1204 file(s) checked
  mismatched: 1
    docs/report.pdf
  missing: 0
  extra (not in the index): 0
```

Exit code 1 when `missing` or `mismatched` is non-empty; 0 otherwise (extra files only warn). `verify_device` resolves the mount via the new `resolve_mount` helper and fails with `device <uuid> is not connected` otherwise. Add to `USAGE` under `Commands`:

```
  verify <uuid> [--snapshot <name|latest>]
                            Re-hash every file of a snapshot and report
                            missing / corrupted entries
```

- [ ] **Step 5: Run the tests and the command**

Run: `cargo test 2>&1 | tail -3` then `cargo run --quiet -- verify 0000-0000 2>&1 | tail -2`
Expected: tests green; the command prints `device 0000-0000 is not connected` and exits non-zero.

- [ ] **Step 6: Commit**

```bash
git add src/handler/verify.rs src/handler/mod.rs src/handler/backup.rs src/main.rs README.md
git commit -m "feat(cli): add verify to re-hash a snapshot"
```

---

### Task 3: `usbackup restore`

**Files:**
- Create: `src/handler/restore.rs`
- Modify: `src/handler/mod.rs`
- Modify: `src/main.rs` (subcommand + `USAGE`)
- Modify: `README.md`

**Interfaces:**
- Consumes: `SnapshotStore::{load, index_path, load_index}`, `SyncEngine::run`, Task 2's `resolve_mount`.
- Produces:
  - `pub struct RestoreReport { pub snapshot: String, pub to: PathBuf, pub files: u64, pub bytes: u64 }`
  - `pub fn restore_snapshot(store_root: &Path, snapshot: &str, to: &Path, force: bool) -> Result<RestoreReport, String>`
  - `pub async fn restore_device(uuid: &str, snapshot: &str, to: &Path, force: bool) -> Result<RestoreReport, String>`

- [ ] **Step 1: Write the failing tests**

In `src/handler/restore.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::{RetentionPolicy, SnapshotStore};

    fn snapshot_of(dir: &Path) -> String {
        let src = dir.join("src");
        std::fs::create_dir_all(src.join("docs")).unwrap();
        std::fs::write(src.join("docs/a.txt"), b"alpha").unwrap();
        std::fs::write(src.join("b.txt"), b"beta").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("docs/a.txt", src.join("link")).unwrap();
        SnapshotStore::new(dir).create_snapshot(&src, &RetentionPolicy::default()).unwrap().dir_name
    }

    #[test]
    fn restore_recreates_the_tree() {
        let dir = tempdir().unwrap();
        let name = snapshot_of(dir.path());
        let out = dir.path().join("out");
        let report = restore_snapshot(dir.path(), &name, &out, false).unwrap();
        assert_eq!(std::fs::read(out.join("docs/a.txt")).unwrap(), b"alpha");
        assert_eq!(std::fs::read(out.join("b.txt")).unwrap(), b"beta");
        assert_eq!(report.files, 2);
        #[cfg(unix)]
        assert!(std::fs::symlink_metadata(out.join("link")).unwrap().is_symlink());
    }

    #[test]
    fn restore_refuses_a_non_empty_target_without_force() {
        let dir = tempdir().unwrap();
        let name = snapshot_of(dir.path());
        let out = dir.path().join("out");
        std::fs::create_dir_all(&out).unwrap();
        std::fs::write(out.join("keep.txt"), b"precious").unwrap();
        let err = restore_snapshot(dir.path(), &name, &out, false).unwrap_err();
        assert!(err.contains("not empty"), "got {err}");
        assert_eq!(std::fs::read(out.join("keep.txt")).unwrap(), b"precious");
    }

    #[test]
    fn restore_does_not_touch_the_snapshot() {
        let dir = tempdir().unwrap();
        let name = snapshot_of(dir.path());
        let snap = SnapshotStore::new(dir.path()).backups_dir.join(&name);
        let before = crate::sync::digest::hash_file(&snap.join("b.txt")).unwrap();
        restore_snapshot(dir.path(), &name, &dir.path().join("out"), false).unwrap();
        let after = crate::sync::digest::hash_file(&snap.join("b.txt")).unwrap();
        assert_eq!(before, after);
        assert!(snap.join("b.txt").exists());
    }

    #[test]
    fn restore_unknown_snapshot_lists_the_available_ones() {
        let dir = tempdir().unwrap();
        let name = snapshot_of(dir.path());
        let err = restore_snapshot(dir.path(), "nope", &dir.path().join("out"), false).unwrap_err();
        assert!(err.contains(&name), "got {err}");
    }
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test restore_ 2>&1 | tail -20`
Expected: compile error, module missing.

- [ ] **Step 3: Implement `restore_snapshot`**

Resolve the entry like Task 2 (shared helper: move the "pick an entry or explain" logic into `pub(crate) fn select_snapshot(manifest: &SnapshotManifest, want: Option<&str>) -> Result<&SnapshotEntry, String>` in `verify.rs` and use it in both). Refuse when `to` exists and its `read_dir` is non-empty and `!force` (`Err(format!("destination {} is not empty; pass --force to merge into it", …))`). Then `SyncEngine::default().run(&store.backups_dir.join(&entry.dir_name), to, false)` — prune off, so a restore never deletes anything in `to`. Map `SyncError` to `String`; `stats.errors > 0` → `Err("N file(s) could not be restored")`. Return `RestoreReport { snapshot, to, files: stats.files_copied + stats.files_linked, bytes: stats.bytes_copied }`.

- [ ] **Step 4: Implement the CLI**

`usbackup restore <uuid> --to <path> [--snapshot <name|latest>] [--force]`. Default snapshot `latest`. Print the report, then `restored N file(s) (X bytes) to <path>`. Exit non-zero on error. `USAGE`:

```
  restore <uuid> --to <dir> [--snapshot <name|latest>] [--force]
                            Copy a snapshot back to a local directory
```

- [ ] **Step 5: Run the tests**

Run: `cargo test 2>&1 | tail -3`
Expected: green, plus 4 tests.

- [ ] **Step 6: Commit**

```bash
git add src/handler/restore.rs src/handler/mod.rs src/main.rs README.md
git commit -m "feat(cli): add restore to copy a snapshot back to disk"
```

---

### Task 4: Document verify and restore

**Files:**
- Modify: `README.md` (commands block, examples, features list, roadmap checkboxes)
- Modify: `docs/linux.md`, `docs/windows.md`, `docs/macos.md` (one line each under Behaviour: verify/restore work offline, read-only on the key)
- Modify: `CHANGELOG.md` (`### Added` under `[Unreleased]`)

**Interfaces:** none.

- [ ] **Step 1: Update the docs**

README: add both commands to the `Commands` block and to `### Examples`:

```bash
usbackup verify ABCD-1234              # re-hash the newest snapshot
usbackup restore ABCD-1234 --to ~/restored   # copy it back
```

State plainly that `verify` checks corruption (`xxh3`), not authenticity, and that `restore` never writes to the key. Tick the roadmap item "Restore / verify" (add it if absent).

- [ ] **Step 2: Check for stale claims**

Run: `grep -rn "restore" README.md docs/ | head`
Expected: every hit describes the new command; no sentence still says a restore "is not implemented".

- [ ] **Step 3: Commit**

```bash
git add README.md docs/ CHANGELOG.md
git commit -m "docs: document verify and restore"
```

---

## Self-review

- Task 1 is the only place that changes the on-disk format, and it is backwards compatible (`#[serde(default)]`), with a test pinning that.
- Task 2 covers the "silently reports success" failure mode with the legacy-manifest test and the exit-code rule.
- Task 3 reuses the engine instead of a bespoke copier, so symlink handling, type convergence and metadata come for free; the read-only property is pinned by `restore_does_not_touch_the_snapshot`.
- Both CLI wrappers are thin: all logic lives in functions taking a store root, which is what makes the four tests per task possible without a USB key.
- Out of scope by decision: `verify --repair`, partial restore (`--include`), and encrypted snapshots (separate decision, not planned).
