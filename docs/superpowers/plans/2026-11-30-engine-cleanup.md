# Engine Cleanup Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Stop shipping 2 600 lines of unreachable "advanced engine" code, make `--smart` cheap on every run, and close the small robustness holes (log rotation, systemd hardening, Windows rename, property tests, one end-to-end test).

**Architecture:** Seven independent tasks, ordered so that each one leaves a green tree. Task 1 deletes code and is the risky one (it removes `#![allow(dead_code)]`); Tasks 2–7 are additive. Nothing here changes the destination format, except that Task 1 removes modules no code path ever called.

**Tech Stack:** Rust 2021, `proptest` (new dev-dependency), `toml`/`chrono` (existing), `sysinfo` (existing).

**Spec:** gap #5, #7, #8, #9, #10, #11, #12 of the 2026-11-30 review; source of truth is `src/sync/mod.rs` (module list), `src/tune/mod.rs` (`Tuning`), `src/handler/backup.rs` (`append_to_log`, `get_log_path`) and `usbackup.service`.

## Global Constraints

- `cargo test` count must not decrease except by the tests that live *inside* deleted modules; record the before/after numbers in the Task 1 commit message.
- `cargo fmt -- --check` and `cargo clippy --all-targets` clean after every task; deleting `#![allow(dead_code, unused_imports)]` means every remaining warning is either fixed by deleting the item or is a real bug to report.
- One commit per task, `type(scope): summary`, ending with `Co-authored-by: openhands <openhands@all-hands.dev>`.
- No behavior change for a user who does not pass `--smart`/`--reprobe`.
- Tests must pass on Ubuntu, macOS and Windows (CI `rust.yml`); Windows-only assertions are `#[cfg(windows)]`.

## Review Focus

- **A user upgrading with existing snapshots**: deleting modules must not change the snapshot format or the manifest version; an existing key keeps working.
- **`--smart` on a second run**: must reuse the cached tuning (no 20 s probe) and log that it did, so a user can tell the difference.
- **A log file that grows past the cap**: rotation must keep N generations and never lose the current file if a rename fails.
- **A rename that fails because an antivirus holds the temp file (Windows)**: must retry a few times, then fall back to the normal error, never hang.
- **A hostile device name fed to the log sanitizer**: must never produce a path separator or a name that resolves outside the log directory.

---

### Task 1: Delete the unreachable sync modules

**Files:**
- Delete: `src/sync/chunk.rs`, `src/sync/delta.rs`, `src/sync/compress.rs`, `src/sync/pipeline.rs`, `src/sync/sparse.rs`
- Modify: `src/sync/mod.rs` (module list, re-exports, remove the crate-root `#![allow(...)]`)
- Modify: `Cargo.toml` (drop `lz4_flex`; `xxhash-rust` stays, `digest` uses it)
- Modify: `CHANGELOG.md` (`### Removed`)

**Interfaces:**
- Consumes: nothing.
- Produces: a `src/sync` that contains only `compare, copy, digest, durability, engine, error, filter, link, meta, progress, snapshot, symlink, tree`.

- [ ] **Step 1: Record the baseline**

Run: `cargo test 2>&1 | grep "test result" | tail -1`
Write the number down; it goes in the commit message.

- [ ] **Step 2: Delete the files and their exports**

`git rm` the five files, remove their `pub mod`/`pub use` lines, and delete `#![allow(dead_code, unused_imports)]` plus the comment above it. Keep `digest` and add `hash_file` to its re-export list (`pub use digest::{file_digest, hash_file, FileDigest};`) — the verify plan consumes `digest::hash_file`.

- [ ] **Step 3: Fix every warning the deletion exposes**

Run: `cargo clippy --all-targets 2>&1 | grep -E "^(warning|error)" | sort | uniq -c`
For each warning: delete the item if no test uses it (most of them), or keep it with a comment explaining which test/plan consumes it. Do **not** re-add a blanket allow. If a warning looks like a real bug (a field computed and never read, an error variant never produced), note it in the commit message instead of silencing it.

- [ ] **Step 4: Verify nothing referenced the deleted code**

Run: `grep -rn "chunk\|delta\|compress\|pipeline\|sparse" --include="*.rs" src/ benches/`
Expected: only hits inside `digest.rs` comments (if any) and none in `engine.rs`, `snapshot.rs`, `handler/`.

- [ ] **Step 5: Run the full suite and the bench build**

Run: `cargo test 2>&1 | grep "test result" | tail -1` then `cargo bench --no-run 2>&1 | tail -3`
Expected: green; the test count drops only by the tests that were inside the deleted files.

- [ ] **Step 6: Commit**

```bash
git add -A src/sync Cargo.toml Cargo.lock CHANGELOG.md
git commit -m "chore(sync): delete the unreachable chunk/delta/compress/pipeline/sparse modules"
```

---

### Task 2: Persist the smart-probe tuning

**Files:**
- Create: `src/tune/store.rs`
- Modify: `src/tune/mod.rs` (`pub mod store;`)
- Modify: `src/handler/backup.rs` (`resolve_tuning` uses the cache)
- Modify: `src/main.rs` (re-introduce `--reprobe`, document both flags)

**Interfaces:**
- Consumes: `crate::tune::Tuning`, `crate::storage::get_config_dir`, `crate::handler::backup::sanitize_log_name`.
- Produces:
  - `pub struct CachedTuning { pub device_key: String, pub probed_at: DateTime<Utc>, pub tuning: Tuning }`
  - `pub fn load(dir: &Path, key: &str) -> Option<CachedTuning>`
  - `pub fn save(dir: &Path, key: &str, t: &Tuning) -> io::Result<()>` (atomic: tmp + rename, mode 0600)
  - `pub fn should_reuse(c: &CachedTuning, now: DateTime<Utc>) -> bool` (true when `now - probed_at < 30 days`)

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn round_trip_survives_a_reload() { … save then load, assert_eq on all fields … }
#[test] fn stale_cache_is_not_reused() { … probed_at = now - 31 days → should_reuse == false … }
#[test] fn fresh_cache_is_reused() { … probed_at = now - 1 day → true … }
#[test] fn cache_file_is_not_world_readable() { #[cfg(unix)] assert mode & 0o077 == 0 … }
```

- [ ] **Step 2: Run them, expect the compile error** (`cargo test tune::store`).

- [ ] **Step 3: Implement `store.rs`** — `toml::to_string`/`from_str`, `Utc::now()`, `crate::storage::write_atomic` (reuse the helper the review introduced, mode 0600).

- [ ] **Step 4: Use it in `resolve_tuning`**

```
if !tune::enabled() { return None }
let key = uuid-or-name;
if !tune::reprobe() {
    if let Some(c) = store::load(&dir, &key) {
        if store::should_reuse(&c, Utc::now()) { info!("Smart tuning reused …"); return Some(c.tuning) }
    }
}
… probe, then store::save(&dir, &key, &t) (log, never fail the backup) …
```

`--reprobe` sets `tune::set_reprobe(true)` and forces the probe (this time the flag is real: the plan reintroduces it *with* the cache that gives it meaning).

- [ ] **Step 5: Run the tests and check the behaviour by hand**

Run: `cargo test 2>&1 | tail -3` then, on a machine with a key, `./target/debug/USBackup --once --smart -v 2>&1 | grep -i "tuning"` twice: the second run must print `reused` and finish in seconds.

- [ ] **Step 6: Commit** — `feat(tune): cache the smart probe result per device`.

---

### Task 3: Rotate the per-device log over several generations

**Files:**
- Modify: `src/handler/backup.rs` (`append_to_log`, `MAX_LOG_SIZE`)

**Interfaces:**
- Produces: `fn rotate(log: &Path, max: u64, generations: usize) -> io::Result<()>` (public to the module for tests), `const LOG_GENERATIONS: usize = 5;`

- [ ] **Step 1: Write the failing test**

```rust
#[test] fn rotation_keeps_five_generations() {
    let dir = tempdir().unwrap();
    let log = dir.path().join("k.log");
    for i in 0..7 {
        std::fs::write(&log, format!("generation {i}\n")).unwrap();
        rotate(&log, 1, LOG_GENERATIONS).unwrap();
    }
    assert!(!log.exists());
    assert_eq!(std::fs::read_to_string(dir.path().join("k.log.1")).unwrap().trim(), "generation 6");
    assert_eq!(std::fs::read_to_string(dir.path().join("k.log.5")).unwrap().trim(), "generation 2");
}
```

- [ ] **Step 2: Run it, expect failure.**

- [ ] **Step 3: Implement** — shift `.log.4 → .log.5`, …, `.log → .log.1`; ignore `NotFound` on the last shift; never fail the backup on a rotation error (log at warn).

- [ ] **Step 4: Run the suite.** Expected: green.

- [ ] **Step 5: Commit** — `fix(logs): keep five generations of per-device logs`.

---

### Task 4: Harden the systemd unit

**Files:**
- Modify: `usbackup.service`
- Modify: `README.md` / `docs/linux.md` (one line: what the sandbox forbids)

**Interfaces:** none.

- [ ] **Step 1: Add the directives**

```ini
NoNewPrivileges=yes
PrivateTmp=yes
ProtectSystem=strict
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectControlGroups=yes
ProtectClock=yes
RestrictSUIDSGID=yes
RestrictNamespaces=yes
```

Keep `ProtectHome` **off** (sources live in `$HOME`) and document why in `docs/linux.md`. `ProtectSystem=strict` makes the filesystem read-only, so add `ReadWritePaths=%t/usbackup` only if the agent writes under `$XDG_RUNTIME_DIR`; verify by reading `src/service/linux.rs` before adding.

- [ ] **Step 2: Validate the unit**

Run: `systemd-analyze security ./usbackup.service` (Linux only)
Expected: `NoNewPrivileges`, `ProtectSystem`, `PrivateTmp` reported as set; no `Failed` line for a directive we added.

- [ ] **Step 3: Commit** — `chore(service): harden the systemd user unit`.

---

### Task 5: Retry the atomic rename on Windows

**Files:**
- Modify: `src/sync/copy.rs` (`copy_file_atomic`)
- Modify: `src/sync/error.rs` if a new variant helps (probably not)

**Interfaces:**
- Produces: `fn rename_into_place(temp: &Path, dst: &Path) -> io::Result<()>` and `#[cfg(windows)] fn is_transient(e: &io::Error) -> bool` (raw_os_error 5 = ACCESS_DENIED, 32 = SHARING_VIOLATION, 33 = LOCK_VIOLATION).

- [ ] **Step 1: Write the tests**

```rust
#[test] fn rename_over_an_existing_file_replaces_it() { … two writes to the same path, second content wins … }
#[test] fn transient_errors_are_classified() {
    #[cfg(windows)] assert!(is_transient(&io::Error::from_raw_os_error(32)));
    assert!(!is_transient(&io::Error::from_raw_os_error(2))); // ENOENT, not transient
}
```

- [ ] **Step 2: Run, expect failure.**

- [ ] **Step 3: Implement** — on Windows only: three attempts at 50/150/400 ms; other platforms call `fs::rename` once. The retry wraps only the `rename`, not the copy.

- [ ] **Step 4: Run the suite** (the Windows leg in CI is the real test).

- [ ] **Step 5: Commit** — `fix(sync): retry the atomic rename when Windows holds the temp file`.

---

### Task 6: Property tests for the three sanitizers

**Files:**
- Modify: `Cargo.toml` (`[dev-dependencies] proptest = "1"`)
- Create: `src/sanitizer_props.rs` (`#[cfg(test)]`), declared as `#[cfg(test)] mod sanitizer_props;` in `main.rs`
- Modify: `src/handler/backup.rs` (`sanitize_dest`, `sanitize_log_name` → `pub(crate)`), `src/storage.rs` (`canonical_form` → `pub(crate)`)

**Interfaces:**
- Consumes: `crate::handler::backup::{sanitize_dest, sanitize_log_name}`, `crate::storage::canonical_form`.

- [ ] **Step 1: Write the properties**

```rust
proptest! {
    fn destination_never_escapes(s in ".*") {
        if let Some(d) = sanitizer_dest(&s) {
            assert!(!d.is_empty());
            assert!(!d.starts_with('/'));
            assert!(!d.split('/').any(|c| c == ".." || c == "."));
        }
    }
    fn log_name_is_a_single_safe_component(s in ".*") {
        let n = sanitize_log_name(&s);
        assert!(!n.is_empty());
        assert!(!n.contains('/') && !n.contains('\\'));
        assert!(n.len() <= 128);
    }
    fn canonical_form_is_injective(a in ".*", b in ".*") {
        if a != b { assert_ne!(canonical_form(a), canonical_form(b)); }
    }
}
```

The third property is the important one: it is exactly the “two different configs, same signature” bug the review fixed, and it keeps it fixed.

- [ ] **Step 2: Run** `cargo test sanitizer` — expect failures where the code is weaker than the property, fix the *code*, not the test (that is the point).

- [ ] **Step 3: Commit** — `test(security): pin the sanitizers and the signed payload with proptests`.

---

### Task 7: One end-to-end test of the real pipeline

**Files:**
- Create: `src/e2e_tests.rs`
- Modify: `src/main.rs` (`#[cfg(test)] mod e2e_tests;`)

**Interfaces:**
- Consumes: `handler::backup::run_engine_sync` (made `pub(crate)` if needed), `SyncEngine`, `SnapshotStore`.

- [ ] **Step 1: Write the test**

```rust
#[test] fn mirror_then_prune_then_snapshot() {
    // key = tempdir; src = tempdir with 3 files and one excluded pattern
    // 1) run_engine_sync(mirror, prune=false) -> 3 files on the key
    // 2) delete one source file, run with delete_missing=true -> 2 files on the key
    // 3) add an excluded file, run -> it never reaches the key
    // 4) run a snapshot rule twice with retention=1 -> exactly one snapshot dir,
    //    the second run links every file (stats.files_linked > 0)
    // 5) verify_snapshot(key, None) -> 0 mismatched
}
```

- [ ] **Step 2: Run it, expect failures** where the pipeline does not yet compose (this is the test that would have caught the duplicate-rule bug found in the review).

- [ ] **Step 3: Fix what it exposes**, one commit if it is a real bug, otherwise adjust the test setup.

- [ ] **Step 4: Commit** — `test: cover mirror, prune, snapshot and verify in one run`.

---

## Self-review

- Task 1 is the only destructive one and its Step 4 (grep) plus the test-count check make a mistake loud.
- Task 2 reintroduces `--reprobe` only because the cache gives it a meaning; this closes the loose end left by the review that removed a flag which did nothing.
- Tasks 3–5 are each one function with one test, no architecture.
- Task 6 is the one that protects the review's own fixes from regression; the proptest dependency is dev-only, so release binaries are untouched.
- Task 7 is the integration test the project never had; it depends on Tasks 1–2 being green and on the verify plan's Task 2 (`verify_snapshot`), so it runs last.
- Out of scope: encryption at rest (needs a decision), multi-target, scheduling.
