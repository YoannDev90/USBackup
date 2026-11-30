# Backup Safety Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Stop a backup run from filling the key, from racing another process on the same key, and let an operator see what a run would do without doing it.

**Architecture:** Three independent guards around the existing rule loop in `src/handler/backup.rs`. (1) The plan is already built before any byte is written, so a space check between `plan()` and `execute()` is free. (2) A `flock`-style advisory lock in the local config dir serializes runs across processes, next to the existing in-process tokio mutex. (3) A `dry_run` flag threads down to `run_engine_sync`, which plans and reports instead of executing.

**Tech Stack:** Rust 2021, `fs2` (new, file locking), `sysinfo` (already a dependency, free-space query), `tokio` (existing).

**Spec:** this plan follows the gap analysis in the review of 2026-11-30; the relevant source of truth is the current `src/handler/backup.rs` rule loop and `src/sync/engine.rs` plan/execute split.

## Global Constraints

- No behaviour change when the guards pass: a healthy run must produce byte-identical destinations and the same log lines as today.
- One commit per task, message in the repo's `type(scope): summary` style, ending with `Co-authored-by: openhands <openhands@all-hands.dev>`.
- `cargo fmt -- --check` and `cargo clippy --all-targets` must stay clean (0 warnings) after every task.
- `cargo test` must stay green on Ubuntu, macOS and Windows (CI `.github/workflows/rust.yml`); no test may assume a specific filesystem or a root user.
- New dependencies allowed in this plan: `fs2 = "0.4"` only.
- Log and notification strings are English, like the rest of the codebase.

## Review Focus

- **A destination on a full key**: the run must refuse before writing and say how many bytes are missing, not fail file by file with `ENOSPC`.
- **Daemon and `usbackup --once` from cron on the same key**: one must skip with a clear message, never interleave writes or prune.
- **A lock file left by a killed process**: the next run must proceed (advisory locks die with the process), not stay blocked forever.
- **A dry run on a rule whose destination does not exist yet**: must report the plan and create nothing, not even the destination directory.
- **A dry run on an incremental rule**: must not create a snapshot directory nor touch the manifest.

---

### Task 1: Free-space preflight

**Files:**
- Create: `src/sync/preflight.rs`
- Modify: `src/sync/mod.rs` (add `pub mod preflight;` and re-exports)
- Modify: `src/sync/error.rs` (new `NoSpace` variant)
- Modify: `src/tune/mod.rs` (`free_bytes_for` becomes `pub fn free_bytes`)
- Modify: `src/handler/backup.rs` (`run_engine_sync`: plan, check, execute)
- Modify: `src/sync/snapshot.rs` (`create_snapshot`: check between plan and execute)

**Interfaces:**
- Consumes: `crate::sync::compare::{PlanItem, bytes_to_copy}`, `crate::sync::SyncEngine::plan`, `crate::tune::free_bytes`.
- Produces:
  - `pub enum SpaceVerdict { Enough { free: u64 }, Short { needed: u64, free: u64 } }`
  - `pub fn verdict(needed: u64, free: u64) -> SpaceVerdict` (pure, testable; `free == 0` means "volume unknown" and never blocks)
  - `pub fn check_plan(plan: &[PlanItem], dst: &Path) -> SpaceVerdict`
  - `SyncError::NoSpace { path: PathBuf, needed: u64, free: u64 }`
  - `SnapshotStore::with_free_bytes(f: fn(&Path) -> u64) -> Self` (test seam; production uses `crate::tune::free_bytes`)

- [ ] **Step 1: Write the failing tests**

In `src/sync/preflight.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enough_space_reports_the_free_bytes() {
        assert!(matches!(verdict(50, 100), SpaceVerdict::Enough { free: 100 }));
    }

    #[test]
    fn shortfall_reports_needed_and_free() {
        match verdict(100, 40) {
            SpaceVerdict::Short { needed, free } => {
                assert_eq!(needed, 100);
                assert_eq!(free, 40);
            }
            other => panic!("expected Short, got {:?}", other),
        }
    }

    #[test]
    fn exact_fit_is_enough() {
        assert!(matches!(verdict(100, 100), SpaceVerdict::Enough { .. }));
    }

    #[test]
    fn unknown_free_space_does_not_block_a_backup() {
        // sysinfo reports 0 for a volume it cannot resolve; refusing to back
        // up there would be worse than trying.
        assert!(matches!(verdict(100, 0), SpaceVerdict::Enough { free: 0 }));
    }
}
```

In `src/sync/snapshot.rs` tests:

```rust
#[test]
fn snapshot_refuses_to_start_without_space_and_leaves_nothing_behind() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("src");
    seed(&src).unwrap();
    let store = SnapshotStore::new(dir.path()).with_free_bytes(|_| 1);
    let err = store.create_snapshot(&src, &RetentionPolicy::default()).unwrap_err();
    assert!(matches!(err, SyncError::NoSpace { .. }), "got {:?}", err);
    assert!(!dir.path().join(BACKUPS_DIR).read_dir().map(|d| d.count() > 0).unwrap_or(false));
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test --lib preflight 2>&1 | tail -20` and `cargo test snapshot_refuses_to_start 2>&1 | tail -20`
Expected: compile errors (`preflight` module missing, `with_free_bytes` missing, `NoSpace` missing).

- [ ] **Step 3: Implement the verdict and the error variant**

`src/sync/preflight.rs` holds `SpaceVerdict`, `verdict(needed, free)` (Short only when `free > 0 && needed > free`), `check_plan` (sums `bytes_to_copy` and calls `crate::tune::free_bytes(dst)`), and `#[derive(Debug)]` on the enum.

`src/sync/error.rs`: add `NoSpace { path: PathBuf, needed: u64, free: u64 }` with `#[error("not enough space on {path}: {needed} bytes needed, {free} available")]`, and extend `path()`.

`src/tune/mod.rs`: rename `free_bytes_for` to `pub fn free_bytes(path: &Path) -> u64` (same body: longest matching mount point).

- [ ] **Step 4: Wire the check into the mirror path**

In `run_engine_sync` (`src/handler/backup.rs`), replace the single `engine.run(...)` with:

```rust
let plan = engine.plan(src, dest, rule.delete_missing)?;
if let SpaceVerdict::Short { needed, free } = preflight::check_plan(&plan, dest) {
    return Err(SyncError::NoSpace { path: dest.to_path_buf(), needed, free });
}
let stats = engine.execute(src, dest, &plan)?;
```

Keep the existing summary/`errors` return shape so the caller and its tests are untouched.

- [ ] **Step 5: Wire the check into the snapshot path**

In `create_snapshot`, after `let plan = build_snapshot_plan(...)` and before `engine.execute(...)`:

```rust
if let SpaceVerdict::Short { needed, free } = preflight::check_plan(&plan, &self.backups_dir) {
    let _ = fs::remove_dir_all(&new_dir);
    return Err(SyncError::NoSpace { path: self.backups_dir.clone(), needed, free });
}
```

Add `free_bytes_fn: fn(&Path) -> u64` to `SnapshotStore` (default `crate::tune::free_bytes`) and the `with_free_bytes` builder; `new()` sets the default.

- [ ] **Step 6: Surface the failure in the handler**

In the rule loop's `Ok(Err(e))` arm, `SyncError::NoSpace` must produce a distinct message: log `error!("Not enough space on {:?}: {} bytes needed, {} available", ...)` and call `notifications::notify_backup_error(&device_config.name, "Not enough free space on the key. Backup aborted.")`. Other errors keep the current message.

- [ ] **Step 7: Run the tests**

Run: `cargo test 2>&1 | tail -3`
Expected: `test result: ok.` with the previous count plus 4.

- [ ] **Step 8: Commit**

```bash
git add src/sync/preflight.rs src/sync/mod.rs src/sync/error.rs src/tune/mod.rs src/handler/backup.rs src/sync/snapshot.rs
git commit -m "fix(backup): refuse to start a run that cannot fit on the key"
```

---

### Task 2: Cross-process run lock

**Files:**
- Modify: `Cargo.toml` (`fs2 = "0.4"`)
- Create: `src/run_lock.rs`
- Modify: `src/main.rs` (`mod run_lock;`)
- Modify: `src/handler/backup.rs` (make the existing `sanitize_log_name` reusable: `pub(crate) fn sanitize_log_name`)
- Modify: `src/handler/backup.rs` (acquire in `inner_trigger_backup`, after the tokio lock)

**Interfaces:**
- Consumes: `crate::storage::get_config_dir()`, `crate::handler::backup::sanitize_log_name`.
- Produces:
  - `pub struct RunLock { _file: std::fs::File }` (releases on drop)
  - `pub fn try_acquire(key: &str) -> std::io::Result<Option<RunLock>>`
  - `pub(crate) fn try_acquire_in(dir: &Path, key: &str) -> std::io::Result<Option<RunLock>>` (test seam)

- [ ] **Step 1: Write the failing tests**

In `src/run_lock.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;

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
        let _g = try_acquire_in(dir.path(), "../../etc/passwd").unwrap().unwrap();
        assert!(dir.path().join("locks").read_dir().unwrap().count() == 1);
    }
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test run_lock 2>&1 | tail -20`
Expected: compile error, module does not exist.

- [ ] **Step 3: Implement the lock**

`src/run_lock.rs`: `try_acquire_in` creates `<dir>/locks` (mode 0700 on unix), opens `<dir>/locks/<sanitize_log_name(key)>.lock` with `create(true).write(true)`, calls `fs2::FileExt::try_lock_exclusive()`. `WouldBlock` → `Ok(None)`. Success → `Ok(Some(RunLock { _file }))`. Any other error is propagated. `try_acquire` calls `try_acquire_in(&crate::storage::get_config_dir(), key)`.

`src/handler/backup.rs`: `sanitize_log_name` already does exactly this (ASCII alphanumerics plus `.`, `-`, `_`, trailing dots trimmed, length capped, `"device"` fallback); change its visibility to `pub(crate)` and leave its behaviour untouched.

- [ ] **Step 4: Acquire it in the backup run**

In `inner_trigger_backup`, right after `let _backup_guard = crate::backup_lock::lock(&lock_key).await;`:

```rust
let _run_guard = match crate::run_lock::try_acquire(&lock_key) {
    Ok(Some(guard)) => Some(guard),
    Ok(None) => {
        warn!("Another USBackup process is already backing up {}; skipping this run.", lock_key);
        notifications::send_notification(
            "USBackup",
            "A backup for this key is already running; this trigger was skipped.",
        );
        return;
    }
    Err(e) => {
        warn!("Could not create the run lock ({}); continuing without cross-process protection.", e);
        None
    }
};
```

The lock is deliberately best-effort on I/O errors: a read-only config dir must not stop backups.

- [ ] **Step 5: Run the tests**

Run: `cargo test 2>&1 | tail -3`
Expected: `test result: ok.` plus 4 new tests. Verify the lock really blocks a second *process*:

```bash
cargo build --quiet
( ./target/debug/USBackup --once --dry-run & ./target/debug/USBackup --once --dry-run & wait ) 2>&1 | grep -c "already backing up"
```

Expected: at least one line matches when a key is attached; on a machine with no key the command prints nothing and exits 0 — record which case you observed in the commit message.

- [ ] **Step 6: Commit**

```bash
git add Cargo.toml Cargo.lock src/run_lock.rs src/main.rs src/storage.rs src/handler/backup.rs
git commit -m "fix(backup): lock a device across processes, not just tasks"
```

---

### Task 3: `--dry-run`

**Files:**
- Modify: `src/main.rs` (flag parsing, `USAGE`, thread the flag)
- Modify: `src/handler/backup.rs` (`inner_trigger_backup`, `run_engine_sync`)
- Modify: `src/sync/snapshot.rs` (`SnapshotStore::preview`)
- Modify: `README.md` (examples)

**Interfaces:**
- Consumes: `SyncEngine::plan`, `compare::bytes_to_copy`, Task 1's `check_plan`.
- Produces:
  - `pub struct SnapshotPreview { pub dir_name: String, pub files: u64, pub bytes: u64, pub to_copy: u64 }`
  - `pub fn preview(&self, src_root: &Path) -> Result<SnapshotPreview>` on `SnapshotStore`
  - `fn run_engine_sync(rule: &BackupRule, dest: &Path, progress: ProgressBar, tuning: Option<&Tuning>, dry_run: bool) -> Result<(String, u64), SyncError>`

- [ ] **Step 1: Write the failing tests**

In `src/sync/snapshot.rs`:

```rust
#[test]
fn preview_reports_counts_and_creates_nothing() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("src");
    seed(&src).unwrap();
    let store = SnapshotStore::new(dir.path());
    let preview = store.preview(&src).unwrap();
    assert!(preview.files > 0);
    assert!(preview.bytes > 0);
    assert_eq!(preview.to_copy, preview.files);
    assert!(!dir.path().join(BACKUPS_DIR).join(&preview.dir_name).exists());
    assert!(!store.manifest_path.exists());
}
```

In `src/handler/backup.rs` tests (add a `#[cfg(test)] mod tests` if absent):

```rust
#[test]
fn dry_run_mirror_writes_nothing() {
    let dir = tempdir().unwrap();
    let src = dir.path().join("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(src.join("a.txt"), b"hello").unwrap();
    let dest = dir.path().join("dest");
    let rule = BackupRule { source_path: src.display().to_string(), destination_path: "docs".into(), ..BackupRule::default() };

    let (summary, errors) = run_engine_sync(&rule, &dest, ProgressBar::hidden(), None, true).unwrap();

    assert_eq!(errors, 0);
    assert!(summary.starts_with("DRY RUN"));
    assert!(!dest.exists(), "dry run must not create the destination");
}
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test preview_reports_counts dry_run_mirror 2>&1 | tail -20`
Expected: compile errors (`preview`, the extra `run_engine_sync` argument).

- [ ] **Step 3: Implement `preview`**

Extract the manifest/base/scan/filter/dir-name/plan part of `create_snapshot` into `fn prepare(&self, src_root: &Path) -> Result<Prepared>` where `Prepared` holds `manifest`, `src_index`, `base_dir`, `dir_name`, `plan`. `create_snapshot` becomes `prepare` + space check + `create_dir_all` + `execute` + manifest save. `preview` returns `SnapshotPreview { dir_name, files: plan.len(), bytes: plan bytes, to_copy: bytes_to_copy(&plan) }` without writing anything.

- [ ] **Step 4: Thread the flag**

`main.rs`: accept `--dry-run` into a `dry_run` bool next to `quiet`/`verbosity`, document it under `Smart probe flags` as `--dry-run  Plan the run and report what would change; write nothing`, and pass it to `run_daemon(dry_run)` / `run_once(dry_run)` → `handle_connected(..., dry_run)` → `trigger_backup_by_uuid`/`inner_trigger_backup`.

`run_engine_sync` with `dry_run = true`:
- mirror: `let plan = engine.plan(src, dest, rule.delete_missing)?;` then the summary (returned *before* the space check of Task 1, since the destination may not exist yet and a dry run must not fail on a volume it will not write to) `format!("DRY RUN: would copy {} file(s) ({} bytes), remove {} entr(ies)", copies, bytes, removes)` and `return Ok((summary, 0))` before `execute`;
- incremental: `let p = store.preview(src)?;` summary `format!("DRY RUN: would create snapshot {} with {} file(s) ({} bytes), {} to copy", p.dir_name, p.files, p.bytes, p.to_copy)`.

In `inner_trigger_backup`, when `dry_run`: skip the destination `create_dir_all`, skip post-backup scripts, skip the unmount, and log `dry-run: no notification sent` instead of calling `notifications::notify_backup_success`.

- [ ] **Step 5: Run the tests**

Run: `cargo test 2>&1 | tail -3` then `cargo build --quiet && ./target/debug/USBackup --help | grep -A1 dry-run`
Expected: tests green; help lists the flag.

- [ ] **Step 6: Commit**

```bash
git add src/main.rs src/handler/backup.rs src/sync/snapshot.rs README.md
git commit -m "feat(cli): add --dry-run to plan a run without writing"
```

---

## Self-review

- Task 1 covers gap #2 of the analysis (no free-space preflight) for both the mirror and snapshot paths, with a test that proves nothing is left behind.
- Task 2 covers gap #3 (in-process-only lock) and keeps the in-process mutex: the file lock alone would not prevent two tasks in one process from racing on a slow `try_lock` (advisory locks are per file description, so the same process *can* take it twice on some platforms).
- Task 3 covers gap #4 (`--dry-run`), including the "creates nothing" property that a naive implementation breaks by calling `create_dir_all` first.
- Remaining gaps (#1 verify/restore, #5 dead modules, #6 encryption, #7–#12) are separate plans: `2026-11-30-verify-restore.md` and `2026-11-30-engine-cleanup.md`. Encryption needs a decision first and is not planned yet.
