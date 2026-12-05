# Changelog

All notable changes to this project are documented in this file.
Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

## [2.2.0] — 2026-12-05

### Changed

- **The bar moves from the first second** — the walk of the source used to be
  silent, so a run showed nothing until the first file was copied. It now
  reports itself: a spinner, the files seen so far, and an estimate taken from
  the previous snapshot's file count (the same folder, so a good one, and the
  only number available without walking the tree twice). No percentage during
  that pass: what the copy will cost is not known yet, so the bar switches to a
  spinner and comes back determinate for the copy and the index.

- **The progress bar now covers the whole snapshot run** — the copy reached
  100 % and then the hashing pass re-read every new file off the key in
  silence, which on a big folder looks like a hang. Both passes now share one
  monotonic bar: the copy fills it up to its share of the bytes, then the index
  pass carries on from there, and the message names the pass ("copying 120 /
  300 files", then "indexing 12 / 40 files").

- **`--update` restarts the agent** — a service keeps running the binary it
  started with, so a successful update now restarts it when it is active
  (systemd user unit, launchd agent, Task Scheduler task) and prints the manual
  command when it is not.

### Added

- **`--dry-run` says what retention would delete** — the dry run named the
  snapshot it would create but stayed silent on the ones a real run would
  remove, which is the only thing a backup does that cannot be undone. It now
  simulates the manifest once the new snapshot exists, so `keep_last(1)` on a
  key holding two snapshots reports the one that would go, before anything is
  touched.

### Fixed

- **`--update` leaves package-managed installs alone** — replacing the file
  behind Homebrew's or winget's back leaves the package manager with a checksum
  it cannot match, and the next upgrade overwrites the update anyway. The
  updater now refuses, names the manager, and gives the right command
  (`brew upgrade usbackup`, `winget upgrade YoannDev90.USBackup`).

## [2.1.0] — 2026-11-30

### Added

- **`usbackup --update`** — asks GitHub for the latest release, downloads the
  asset for this platform, checks it against the release's `SHA256SUMS`, and
  swaps the running binary in place. The old binary is moved aside first, so a
  failed install leaves a working `usbackup` behind. `--force` reinstalls the
  same version. `install.sh` and `install.ps1` do the same job for a machine
  that has no binary yet.

### Changed

- **Re-running the installer updates, with no flag** — `install.sh` (and
  `install.ps1`) now read the installed version and replace an older build
  directly; the same version is reported as up to date instead of failing with
  "exists, re-run with --force". `--force` keeps meaning "reinstall anyway".

### Fixed

- **The progress bar moves during a snapshot** — incremental runs passed no
  progress callback to the engine, so the bar sat at 0 % for the whole copy
  and the run looked hung. It now reports copied files and bytes like the
  mirror path, and `percent()` is used on both paths so a run that only links
  files (no bytes to transfer) still advances.

## [2.0.1] — 2026-11-30

### Fixed

- **A run finds the key instead of waiting 30 s** — the mount lookup compared
  the device name from sysinfo (already `/dev/sda1`) with a second `/dev/`
  prefix glued on, so it never matched and the run gave up with "unable to
  mount". The lookup reads `/proc/self/mounts` directly on Linux and accepts
  both forms of the name, so `verify` and `restore` find the volume too.
- **A key plugged in before the agent starts is backed up** — the agent only
  listened for hotplug events, so a key already in place was never seen. It
  scans once at startup, before waiting for new events.
- **Webcams and keyboards are ignored** — every USB device produced a
  "Device detected" line and five seconds of UUID polling. Only devices that
  expose a partition are considered, and `--once` now says when there is
  nothing to do instead of exiting silently.

## [2.0.0] — 2026-11-30

### Removed

- **The `latest` symlink** — the snapshot store is described by
  `.usbackup/snapshots.json` now. The symlink was an internal pointer, not user
  data: it broke on Windows and misled tools that followed it. `usbackup
  restore` without `--snapshot` still picks the newest snapshot.
- **Unreachable engine modules** — the chunker, Rabin-Karp delta, LZ4
  compressor, copy pipeline and sparse-file helpers were never wired into
  the engine (about 2,100 lines plus the `lz4_flex` dependency). Removed so
  the engine only contains code that runs.

### Changed

- **The flush pass runs in parallel** — the end-of-run fsync of every written
  file and directory is now spread over the metadata pool instead of being
  issued one after another, and both scans of a run (source and destination)
  run concurrently. A 10k-small-file copy went from 13.3 s to 3.9 s and an
  unchanged re-run from 136 ms to 91 ms.
- **Each path is indexed once** — the scan index shares one `Arc<Path>` between
  its key and its entry instead of keeping two copies, and plan items clone a
  refcount instead of the string.
- **Snapshots no longer re-read what they already hashed** — a file linked from
  the previous snapshot shares its inode, so its hash is taken from that
  snapshot's index instead of reading the key again; only copied files are
  hashed, in parallel, and the source and base trees are scanned concurrently.
  Ten thousand unchanged files went from 654 ms to 266 ms on the development
  container, and the index is now written in path order so two snapshots can
  be diffed.
- **Exclusions are decided once per directory** — the plan asks the filter about
  every entry and every ancestor, so the answer is memoised per directory, and
  a filter with no pattern short-circuits before touching the glob engine. An
  unchanged re-run went from 97 ms to 91 ms, and the same re-run with three
  patterns from 98 ms to 90 ms (development container).
- **Path hashing uses FxHash** — the in-memory indexes hash paths this process
  just read from the disk, where SipHash's collision resistance buys nothing;
  a 10k-file scan is 4% faster.
- **Progress is throttled to one callback per 100 ms** — the CLI formatted a
  message and took the progress bar's lock after every file; the first item and
  the final totals are always reported.
- **One stat less per copied file** — on Unix the permission bits are set
  straight from the source mode instead of reading the destination's first.
- **The native sync engine is the only backend** — `rsync` is no longer
  required or invoked; the `sync-engine` cargo feature is an accepted no-op
  so existing build scripts keep working. Incremental snapshots now use
  `fs::hard_link` directly and are available on Windows NTFS.

### Added

- **Snapshots no longer rewrite unchanged files on FAT32/exFAT** — a volume
  without hard links used to copy every file of every snapshot. The index now
  carries a `from` field naming the snapshot that owns the bytes, so an
  unchanged file is written once and only referenced afterwards; `restore` and
  `verify` follow it, and pruning moves the bytes into a survivor before
  deleting a snapshot that still owned some. Ten thousand unchanged files:
  0 bytes and 0 file writes, 104 ms per snapshot instead of 3.9 s on the
  development container. The index also records each file's mtime, which is
  what makes change detection work when the base directory no longer holds the
  files. A snapshot of such a volume is not a self-contained mirror: reading
  the files it points at needs `usbackup`.
- **`durability` per rule** — `none`, `batched_final` (default), `volume`
  (one `syncfs` per run, Linux) and `per_file`, asked for by the wizard and
  stored in `.usbackup.toml`. On a 10k-file copy `volume` costs 0.7 s against
  4.1 s for one fsync per file.
- **A warning when snapshots cannot link** — an incremental rule on FAT32 or
  exFAT says up front that unchanged files are referenced from the previous
  snapshot's index rather than written again, and that restoring needs
  `usbackup`.
- **`usbackup verify <uuid>`** — re-hashes a snapshot against its index and
  reports missing, corrupted and unexpected files (exit status 1 on a
  problem). Checks integrity, not authenticity.
- **`usbackup restore <uuid>`** — copies a snapshot back out of the key, to
  the rule's original source folder or `--to <dir>`, with `--keep-existing`
  to only bring back what is missing. Never writes to the key.
- **`--reprobe` and a tuning cache** — `--smart` now caches what it measured
  per device for 30 days instead of rewriting hundreds of megabytes to the
  key on every run; `--reprobe` forces a fresh measurement.
- **`--dry-run`** — plan a run and report what would be copied and removed
  without writing anything.
- **Per-file snapshot index** — `<key>/.usbackup/indexes/<snapshot>.jsonl`
  holds `{path, len, xxh3}` per file; older keys keep working and simply
  cannot be verified until the next backup.
- **`--once`** — back up the keys plugged in right now and exit, for cron
  and systemd timers.
- **Per-rule snapshot retention** — `snapshot_retention` in `.usbackup.toml`
  (asked for by the wizard, default 10) keeps only the N newest snapshots.

### Fixed

- **No more half-full keys** — a run whose plan does not fit in the
  destination's free space is refused before the first write, and a snapshot
  that would not fit leaves no empty directory behind.
- **Reserved log names** — a key whose name sanitises to a Windows device name
  (`CON`, `NUL`, `COM1`, …) no longer loses its log file.
- **Hardened systemd unit** — the user service now runs with
  `PrivateTmp`, `ProtectSystem=full`, protected kernel interfaces, restricted
  namespaces and `UMask=0077`.
- **Cross-process lock** — two processes (daemon + `--once` timer) can no
  longer back up the same key at the same time.
- **Type changes converge** — a file replaced by a directory, or the reverse,
  no longer fails the copy with `EISDIR`/`ENOTDIR`; the destination entry is
  removed first. A destination symlink can no longer redirect a write outside
  the backup root.
- **Partial runs are failures** — per-file errors and failed post-backup
  scripts make the run report failure (no success notification, non-zero
  status) instead of a green "backup finished".
- **No orphan snapshots** — a snapshot whose copy fails is removed instead of
  being left half-written in the manifest's directory.
- **Config writes are atomic** — config and `.usbackup.toml` writes go to a
  temporary file, fsync and rename (mode `0600`), never follow a symlink, and
  an empty HMAC key is refused instead of signing everything.
- **Signed payload is unambiguous and device-bound** — values are escaped
  before hashing, and a config whose vendor/product/UUID does not match the
  key that triggered the event is rejected.
- **Prune protects the snapshot store** — excludes are honoured and the
  snapshot directories are never deleted by a mirror prune.
- **Destinations are validated by component** — absolute prefixes, `..` and
  `.` are dropped, and a destination that resolves to the device root is
  refused (a mirror prune there would empty the key).
- **Log names are sanitized** — a device name such as `../../.bashrc` can no
  longer append to an arbitrary file.
- **One backup per device at a time** — a repeated udev event or a manual run
  cannot write and prune the same destination concurrently.
- **Unmount works with spaces** — octal escapes in `/proc/self/mounts`
  (`\040`) are decoded before `udisksctl unmount`.
- **Daemon fails loudly** — a USB watch initialization error now exits
  non-zero instead of looking like a clean shutdown. Windows no longer
  advertises an unmount it cannot perform.
- **Fsync batching** — one flush per written file and touched directory at
  the end of a run instead of one per file during the copy, which serialized
  small-file runs on USB.


- **`--smart` flag** — before a backup, probe the target key (bounded in
  files, bytes and wall time) and derive the engine tuning
  (`metadata_concurrency`, `bulk_concurrency`, `buffer_size`,
  `bulk_threshold`) plus capability info (hard links, symlinks, free
  space). Shared `src/tune` module used by both the CLI and the criterion
  bench (`smart_probe` group). Probe failures degrade gracefully to
  defaults; a backup is never blocked by the probe.
  - Tuning is applied to both the plain sync and incremental snapshot paths
    via `EngineParams` / `SyncEngine::with_params` /
    `SnapshotStore::with_params`; `Tuning::sanitized()` clamps persisted
    values.
  - Capability alerts: warns when the target lacks hard-link support on an
    incremental rule, and on low free space.

- **Pure-Rust sync engine** — an in-process, portable alternative to the
  external `rsync` binary, gated behind the `sync-engine` cargo feature.
  Off by default: `rsync` remains the shipped backend until the engine is
  validated end-to-end on Linux, macOS and Windows.
  - Metadata-only change detection (mtime + size, 2 s FAT tolerance) with
    per-rule excludes, bundled defaults and `.gitignore` — honored on
    incremental snapshots too.
  - Atomic copy (temp file + rename) preserving mtime and permissions;
    symlinks are kept as-is, never dereferenced.
  - Bounded parallel execution with separate metadata and bulk-I/O pools.
  - Incremental hard-link snapshots with retention, or a plain mirror.
  - Optional delta transfer (Rabin-Karp rolling hash) for large files,
    off by default.
  - No `unsafe`, no C toolchain — cross-compiles to Linux, macOS, Windows.
- **Criterion benchmark suite** (`benches/sync_engine.rs`) covering scan
  throughput, cold/noop sync at 10 k and 100 k files, snapshot linking, and
  the pool-size sweeps behind the default tuning (metadata 8, bulk 2,
  1 MiB bulk threshold).
- **Windows support** — USBackup now runs natively on Windows (x64 and
  arm64 release `.exe`):
  - Device discovery through WMI (`Win32_DiskDrive` joined to
    `Win32_LogicalDisk` by volume serial), keeping VID/PID + serial
    identification; Windows auto-mounts volumes itself, so no `udisksctl`
    equivalent is involved.
  - Background agent via a Task Scheduler logon task
    (`usbackup --install-service` + `usbackup.xml`) running in the
    interactive session, so toast notifications and `%APPDATA%` keep
    working.
  - **`install.ps1`** PowerShell installer mirroring `install.sh`
    (SHA256 verification, `%LOCALAPPDATA%` install, optional scheduled
    task).
  - Incremental snapshots are disabled there: the rsync ports cannot
    create the hard links `--link-dest` needs, so `incremental` is forced
    to `false` at backup time with a logged warning and backups run as
    plain mirrors (README "Windows notes").
  - `$PATH` lookup understands `PATHEXT`, so a bare `rsync` resolves to
    `rsync.exe`.
- **Platform device layer** — `udev`/`udisksctl` extracted from
  `udev_utils.rs` into `src/device/` behind `#[cfg(target_os = ...)]`,
  with a shared public API (`find_usb_partitions`,
  `find_partition_by_uuid`, `mount_partition`, `unmount_by_mount_point`,
  `is_removable_mount`, `to_devnode`) and a matching `src/service/`
  module (systemd on Linux, Task Scheduler on Windows, launchd on macOS).
- **macOS support** — USBackup now runs natively on macOS (universal
  binary for Apple Silicon and Intel):
  - Device discovery through `diskutil list -plist external physical`
    (with a per-disk fallback for volumes without a UUID) and
    `system_profiler SPUSBDataType -json` for the USB vendor/product ids;
    volumes auto-mount under `/Volumes`, so no udisks equivalent is
    involved.
  - Background agent via a launchd LaunchAgent
    (`usbackup --install-service` + `usbackup.plist`) loaded into the
    user's `gui` domain with `launchctl bootstrap`; logs at
    `~/Library/Logs/usbackup.log`.
  - **`install.sh` supports Darwin** — fetches the universal
    `usbackup-macos-universal` asset and falls back to `shasum -a 256`
    for the checksum (macOS ships no `sha256sum`).
  - **`usbackup daemon`** is now an accepted explicit argument: the
    service templates pass it (the Windows task previously exited with
    code 2 at every logon because `main.rs` rejected it).

### Changed

- **Dependency checks are platform-aware** — `rsync` + `udisksctl` on
  Linux, `rsync` only on Windows (the OS auto-mounts), `rsync` +
  `diskutil` on macOS.
- **Documentation split per platform** — OS-specific details
  (dependencies, service setup, behaviour, file locations) moved from
  the README to `docs/linux.md`, `docs/windows.md` and `docs/macos.md`;
  the README stays platform-neutral and links to the guides.

### CI

- **Windows legs** — `rust.yml` runs build, tests and a `--version` smoke
  test on `windows-latest` next to Ubuntu; `release.yml` builds
  `usbackup-windows-x64.exe` and `usbackup-windows-arm64.exe` and attaches
  them to the release with SHA256SUMS.
- **macOS legs** — `rust.yml` also runs on `macos-latest` (tests +
  smoke test), every OS leg runs to completion (`fail-fast: false`), and
  Ubuntu cross-checks the macOS target through `scripts/check-macos.sh`
  (stub-libc `cargo check`, no Apple SDK needed); `release.yml` builds
  both Apple targets and merges them with `lipo` into
  `usbackup-macos-universal`.

## [0.1.0] — 2026-10-15

First stable feature release after the v0.0.x experimental series. Focus on
correctness, security hardening, headless operation, and a proper CLI.

### Added

- **CLI surface** — `usbackup` with subcommands and flags:
  - `approve <uuid> [--configure]` — approve a device detected without a TTY
  - `list-devices` — show whitelist / ask-each-time / ignored / pending
  - `--install-service` — explicit systemd user-service install (no longer a
    side effect of every daemon start)
  - `--help`, `--version`
- **Headless-safe UX** — under systemd (no TTY) unknown devices are queued in
  `pending_devices.toml` and a desktop notification points to
  `usbackup approve <uuid>`. Interactive prompts only run on a real TTY.
- **Device actions implemented** — `Whitelist`, `AskEachTime`, and
  `IgnoreForever` are now honoured (previously defined but never read).
- **Verbose logging** — `-v` (debug) / `-vv` (trace) / `-q` (warn), or
  `RUST_LOG` for fine-grained control. Debug output covers the full USB scan,
  mount search, rsync command lines, and config decisions.
- **`curl | bash` installer** (`install.sh`) — detects OS/arch, downloads the
  matching release binary, verifies its SHA256 checksum, installs to
  `~/.local/bin`, and optionally sets up the systemd user service.
- **Unit tests** — HMAC sign/verify round-trip, tamper detection, canonical
  serialization, and destination-path sanitization (12 tests, no hardware
  required).
- **Multi-arch release builds** — amd64 and arm64 binaries with SHA256SUMS
  attached to every release.
- **Package metadata** — `rust-version`, `description`, `license`, `readme`
  in `Cargo.toml`; release builds use LTO and symbol stripping.

### Changed

- **HMAC over a stable canonical form** — signing no longer depends on
  `toml::to_string` output (whose formatting is not a stability guarantee
  across crate versions). *Existing on-key signatures must be regenerated
  via the wizard.*
- **USB identification** — partitions are now matched by the VID/PID of the
  device that triggered the hotplug event *and* the filesystem UUID, so a
  second plugged-in key is never misidentified.
- **Unmount via real block device** — `udisksctl unmount -b` is given the
  resolved `/dev/...` node (not a mount point); failures are logged and
  surfaced as notifications.
- **Post-backup scripts are supervised** — run to completion with exit-code
  checking; failures mark the backup as errored.
- **TTY interactions serialized** — a process-wide tokio Mutex prevents two
  simultaneous wizards from corrupting each other's terminal input.
- **`reqwest` replaced with `ureq`** — much smaller binary; tokio features
  trimmed from `full` to what the code actually uses.
- **`rsync -z` dropped** — compression only pays off over the network.
- **Config written `0600`** — the file contains the HMAC secret key.
- **Logs rotated** at 10 MB per device (single `.1` previous generation).
- **Dependencies checked via `$PATH`**, not the `which` binary (absent on
  minimal systems).
- **All log messages and comments unified to English** (`README_FR.md`
  removed).

### Fixed

- **Corrupt config no longer overwritten** — a parse error previously
  replaced `backup_config.toml` with a fresh secret, losing every approved
  UUID and invalidating every device signature. The file is now kept
  untouched and an in-memory default is used.
- **Nested tokio runtime removed** around the wizard.
- **Wizard mount selection is structured** — no more `split(" on ")` on a
  formatted string (broke if a disk name contained " on ").
- **`pending_devices.toml` serialization** — wrapped in a `PendingFile`
  struct; TOML has no top-level array value.
- **systemd unit hardened** — quoted `ExecStart`, `TimeoutStopSec=60`,
  `NoNewPrivileges=yes`, `SyslogIdentifier`; dropped the unnecessary
  `After=network.target`.

### CI

- Release workflow builds both `linux-amd64` and `linux-arm64`, generates
  SHA256SUMS, and attaches everything via `gh release create`.
- Actions pinned to full commit SHAs; least-privilege `permissions` blocks
  added.

## [0.0.2] — 2026-04-26

- Incremental snapshot support via `rsync --link-dest`.
- Systemd user-service auto-install on first run.
- XDG-compliant config and log paths.
- Documentation overhaul.

## [0.0.1] — 2026-04-25

- Switched device config extension to `.usbackup.toml`.
- Improved UUID retrieval logic for USB partitions.

## [0.0.0] — 2026-04-25

- Initial experimental release.
- Decentralized TOML configuration stored on the USB key.
- HMAC-SHA256 signature verification with a per-machine secret.
- Hotplug detection via `nusb`, auto-mount via `udisksctl`.
- Interactive device whitelisting wizard.
- Post-backup actions (script / unmount).

[Unreleased]: https://github.com/YoannDev90/USBackup/compare/v2.2.0...HEAD
[2.2.0]: https://github.com/YoannDev90/USBackup/compare/v2.1.0...v2.2.0
[2.1.0]: https://github.com/YoannDev90/USBackup/compare/v2.0.1...v2.1.0
[2.0.1]: https://github.com/YoannDev90/USBackup/compare/v2.0.0...v2.0.1
[2.0.0]: https://github.com/YoannDev90/USBackup/compare/v1.0.0...v2.0.0
[0.1.0]: https://github.com/YoannDev90/USBackup/compare/v0.0.2...v0.1.0
[0.0.2]: https://github.com/YoannDev90/USBackup/compare/v0.0.1...v0.0.2
[0.0.1]: https://github.com/YoannDev90/USBackup/compare/v0.0.0...v0.0.1
[0.0.0]: https://github.com/YoannDev90/USBackup/releases/tag/v0.0.0
