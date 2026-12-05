use crate::device::{find_usb_partitions, mount_partition};
use crate::models::device::BackupRule;
use crate::models::device::DeviceConfig;
use crate::notifications;
use crate::sync::SyncError;
use chrono;
use directories::ProjectDirs;
use indicatif::{ProgressBar, ProgressStyle};
use log::{debug, error, info, warn};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use tokio::process::Command as TokioCommand;

// Keep this public if you plan to call it elsewhere,
// otherwise mark it allowed or remove it.
#[allow(dead_code)]
pub async fn trigger_backup(device_config: &DeviceConfig) {
    let mut dc = device_config.clone();
    inner_trigger_backup(&mut dc, None, false).await;
}

pub async fn trigger_backup_by_uuid(
    vid: u16,
    pid: u16,
    uuid: &str,
    dry_run: bool,
) -> Option<DeviceConfig> {
    info!(
        "Waiting for device {} to be mounted to load local config...",
        uuid
    );

    // The detection loop in inner_trigger_backup already handles waiting,
    // but we still need a simplified wait here to find the mount point

    let mut found_mount_point = None;
    let mut attempts = 0;
    while attempts < 30 && found_mount_point.is_none() {
        if attempts > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
        }

        let usb_parts = find_usb_partitions();
        debug!(
            "Mount search attempt {}/30 for uuid {}: {} USB partition(s)",
            attempts + 1,
            uuid,
            usb_parts.len()
        );
        for part in usb_parts {
            debug!(
                "  {} uuid={:?} vid={:04x?} pid={:04x?}",
                part.devnode, part.uuid, part.vendor_id, part.product_id
            );
            if !part.matches(Some(uuid), Some(vid), Some(pid)) {
                continue;
            }
            debug!(
                "Partition {} matches; attempting udisksctl mount",
                part.devnode
            );
            if mount_partition(&part.devnode).await {
                debug!("Mounted {}", part.devnode);
            }
            // Locate where it is mounted. Only the partition we just mounted
            // is accepted: another key mounted under /media must not win.
            if let Some(mount_point) = crate::device::mount_point_of(&part.devnode) {
                debug!("Found mount point: {:?}", mount_point);
                found_mount_point = Some(mount_point);
                break;
            }
        }
        attempts += 1;
    }

    if let Some(mount_point) = found_mount_point {
        if let Some(conf) = crate::storage::load_device_config(&mount_point) {
            let main_config = crate::storage::load_config();
            debug!(
                "Loaded .usbackup.toml: name={:?} rules={} signature={:.16}…",
                conf.name,
                conf.backup_rules.len(),
                conf.signature.as_deref().unwrap_or("<none>")
            );
            if !config_matches_device(&conf, vid, pid, uuid) {
                error!(
                    "SECURITY ALERT: .usbackup.toml on {:?} describes another device; refusing to run it",
                    mount_point
                );
                notifications::notify_backup_error(
                    &conf.name,
                    "Configuration does not match this key. Backup cancelled.",
                );
                return None;
            }
            if main_config.secret_key.is_empty() {
                error!(
                    "Refusing to verify {:?}: the local config has no secret key (corrupt or unreadable)",
                    mount_point
                );
                notifications::notify_backup_error(
                    &conf.name,
                    "Local configuration is missing its secret key; backup cancelled.",
                );
                return None;
            }
            if crate::storage::verify_signature(&conf, &main_config.secret_key) {
                info!("Local config loaded and verified from {:?}", mount_point);
                let mut conf = conf;
                inner_trigger_backup(&mut conf, Some(mount_point), dry_run).await;
                return Some(conf);
            } else {
                error!("SECURITY ALERT: Invalid signature for local config on {:?}. The config may have been tampered with or created on another machine.", mount_point);
                notifications::notify_backup_error(
                    &conf.name,
                    "Invalid configuration signature! Backup cancelled for safety.",
                );
            }
        } else {
            error!(
                "Device approved but no .usbackup.toml found on {:?}",
                mount_point
            );
        }
    } else {
        error!("Unable to mount device {} after 30s.", uuid);
    }
    None
}

/// Whether a signed config describes the device the udev event reported.
/// A legacy config without a UUID is accepted on VID/PID alone.
fn config_matches_device(conf: &DeviceConfig, vid: u16, pid: u16, uuid: &str) -> bool {
    conf.vendor_id == vid
        && conf.product_id == pid
        && conf.uuid.as_deref().map_or(true, |u| u == uuid)
}

async fn inner_trigger_backup(
    device_config: &mut DeviceConfig,
    pre_found_mount: Option<std::path::PathBuf>,
    dry_run: bool,
) {
    info!("Preparing backup for {}", device_config.name);
    // Serialize runs for the same key: a repeated udev event or a manual run
    // must not write and prune the same destination concurrently.
    let lock_key = device_config
        .uuid
        .clone()
        .unwrap_or_else(|| device_config.name.clone());
    let _backup_guard = crate::backup_lock::lock(&lock_key).await;

    // A second *process* (daemon + cron `--once`) would otherwise write and
    // prune the same destination concurrently. Advisory locks die with the
    // process, so a killed run never leaves the key blocked.
    let _run_guard = match crate::run_lock::try_acquire(&lock_key) {
        Ok(Some(guard)) => Some(guard),
        Ok(None) => {
            warn!(
                "Another USBackup process is already backing up {}; skipping this run.",
                lock_key
            );
            notifications::send_notification(
                "USBackup",
                "A backup for this key is already running; this trigger was skipped.",
            );
            return;
        }
        Err(e) => {
            warn!(
                "Could not create the run lock ({}); continuing without cross-process protection.",
                e
            );
            None
        }
    };

    if device_config.backup_rules.is_empty() {
        warn!(
            "Device '{}' has ZERO backup rules — nothing will be synced. \
             Re-run the wizard and select at least one source folder.",
            device_config.name
        );
    } else {
        debug!(
            "Device '{}' has {} backup rule(s)",
            device_config.name,
            device_config.backup_rules.len()
        );
    }

    // Disk detection via sysinfo (Cross-platform) with retries
    let mut found_mount_point = pre_found_mount;
    let mut attempts = 0;

    if found_mount_point.is_none() {
        debug!("Monitoring mount (30 attempts)...");
        while attempts < 30 && found_mount_point.is_none() {
            if attempts > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
            }

            // Mount only the partition this config belongs to. Mounting every
            // USB partition can touch another plugged-in key.
            let usb_parts = find_usb_partitions();
            let config_uuid = device_config.uuid.as_deref();
            let config_vid = (device_config.vendor_id != 0).then_some(device_config.vendor_id);
            let config_pid = (device_config.product_id != 0).then_some(device_config.product_id);

            // Additional debug: show lsblk output during the attempt
            if attempts % 5 == 0 {
                let lsblk_out = TokioCommand::new("lsblk")
                    .arg("-o")
                    .arg("NAME,TRAN,MOUNTPOINT")
                    .output()
                    .await;
                if let Ok(out) = lsblk_out {
                    debug!("LSBLK Snapshot:\n{}", String::from_utf8_lossy(&out.stdout));
                }
            }

            for part in &usb_parts {
                if !part.matches(config_uuid, config_vid, config_pid) {
                    continue;
                }
                if mount_partition(&part.devnode).await {
                    info!("Mount successful for {}", part.devnode);
                }

                // Correlate the mounted volume with the exact udev partition
                // recorded in the config. No name or "removable" fallback: with
                // two keys plugged in it can select the wrong one.
                if let Some(mount) = crate::device::mount_point_of(&part.devnode) {
                    debug!(
                        "[Attempt {}] {} is mounted on {:?}",
                        attempts + 1,
                        part.devnode,
                        mount
                    );
                    found_mount_point = Some(mount);
                    break;
                }
            }
            attempts += 1;
        }
    }

    if let Some(usb_path) = found_mount_point {
        info!("Disk detected on: {:?}", usb_path);

        notifications::notify_backup_start(&device_config.name);

        let tuning = resolve_tuning(device_config, &usb_path);
        if let Some(t) = &tuning {
            if t.free_bytes > 0 && t.free_bytes < 64 * 1024 * 1024 {
                warn!(
                    "Smart probe: low free space on {:?}: {} bytes",
                    usb_path, t.free_bytes
                );
            }
        }

        // An incremental rule on a filesystem without hard links (FAT32, exFAT)
        // cannot link an unchanged file, so the snapshot records a pointer in
        // its index instead: say so once, whether the answer comes from the
        // smart probe or from a direct test.
        if device_config.backup_rules.iter().any(|r| r.incremental) {
            let hard_links = match &tuning {
                Some(t) => t.hard_links,
                None => crate::sync::link::supports_hardlinks(&usb_path),
            };
            if !hard_links {
                warn!(
                    "Target {:?} does not support hard links: unchanged files are referenced from the previous snapshot's index instead of being written again (restoring needs usbackup)",
                    usb_path
                );
            }
        }

        let mut has_errors = false;
        for rule in &device_config.backup_rules {
            let sanitized_dest = match sanitize_dest(&rule.destination_path) {
                Some(dest) => dest,
                None => {
                    error!(
                        "Invalid destination {:?} for {}: refusing to sync to the device root",
                        rule.destination_path, rule.source_path
                    );
                    notifications::notify_backup_error(
                        &device_config.name,
                        "Invalid backup destination in the configuration.",
                    );
                    has_errors = true;
                    continue;
                }
            };

            if sanitized_dest != rule.destination_path {
                warn!(
                    "Destination path '{}' is not a plain relative path. Using '{}' under the USB root instead.",
                    rule.destination_path, sanitized_dest
                );
            }

            let full_dest = usb_path.join(&sanitized_dest);

            info!("Syncing {} to {:?}", rule.source_path, full_dest);
            debug!(
                "Rule options: delete_missing={} incremental={} unmount_after={} excludes={} post_script={:?}",
                rule.delete_missing,
                rule.incremental,
                rule.unmount_after,
                rule.exclude.len(),
                rule.post_backup_script.as_deref().unwrap_or("<none>")
            );

            // Check if source exists
            if !Path::new(&rule.source_path).exists() {
                error!("Source missing: {}", rule.source_path);
                has_errors = true;
                continue;
            }

            // Create destination directory if it doesn't exist. A dry run must
            // create nothing at all, so it skips this and reports the plan.
            if dry_run {
                debug!("Dry run: not creating {:?}", full_dest);
            } else if let Err(e) = std::fs::create_dir_all(&full_dest) {
                error!("Unable to create destination {:?}: {}", full_dest, e);
                has_errors = true;
                continue;
            }
            // Sync engine path (default backend since sync-engine feature is enabled)
            {
                let pb = ProgressBar::new(100);
                pb.set_style(
                    ProgressStyle::with_template(
                        "{spinner:.green} [{elapsed_precise}] [{bar:40.cyan/blue}] {msg} ({pos}%)",
                    )
                    .unwrap()
                    .progress_chars("#>-"),
                );
                pb.set_message(format!(
                    "Syncing {}",
                    Path::new(&rule.source_path)
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                ));

                // The engine is synchronous (blocking I/O): run it off the async
                // executor with spawn_blocking, the pattern main.rs already uses.
                let rule_owned = rule.clone();
                let dest = full_dest.clone();
                let pb_progress = pb.clone();
                let tuning_for_task = tuning.clone();
                let join = tokio::task::spawn_blocking(move || {
                    run_engine_sync(
                        &rule_owned,
                        &dest,
                        pb_progress,
                        tuning_for_task.as_ref(),
                        dry_run,
                    )
                })
                .await;
                pb.finish_and_clear();

                match join {
                    Ok(Ok((summary, errors))) => {
                        debug!("sync-engine summary: {}", summary);
                        append_to_log(&device_config.name, &rule.source_path, &summary);
                        if errors > 0 {
                            error!(
                                "Sync for {} completed with {} error(s)",
                                rule.source_path, errors
                            );
                            append_to_log(
                                &device_config.name,
                                &rule.source_path,
                                &format!("PARTIAL: {}", summary),
                            );
                            notifications::notify_backup_error(
                                &device_config.name,
                                "Some files could not be copied. Check the logs.",
                            );
                            has_errors = true;
                        } else {
                            info!("Success for {}", rule.source_path);
                            // A dry run must not have side effects: no script.
                            if let (false, Some(script)) = (dry_run, &rule.post_backup_script) {
                                if !run_post_backup_script(
                                    script,
                                    &rule.source_path,
                                    &device_config.name,
                                )
                                .await
                                {
                                    has_errors = true;
                                }
                            }
                        }
                    }
                    Ok(Err(crate::sync::SyncError::NoSpace { path, needed, free })) => {
                        error!(
                            "Not enough space on {:?}: {} bytes needed, {} available",
                            path, needed, free
                        );
                        notifications::notify_backup_error(
                            &device_config.name,
                            "Not enough free space on the key. Backup aborted.",
                        );
                        append_to_log(
                            &device_config.name,
                            &rule.source_path,
                            &format!(
                                "FAILED: not enough space ({} of {} bytes free)",
                                free, needed
                            ),
                        );
                        has_errors = true;
                    }
                    Ok(Err(e)) => {
                        error!("Sync engine failed for {}: {}", rule.source_path, e);
                        notifications::notify_backup_error(
                            &device_config.name,
                            "Sync error. Check the logs.",
                        );
                        append_to_log(
                            &device_config.name,
                            &rule.source_path,
                            &format!("FAILED: {}", e),
                        );
                        has_errors = true;
                    }
                    Err(e) => {
                        error!("Sync task join error for {}: {}", rule.source_path, e);
                        has_errors = true;
                    }
                }
            }
        }

        if dry_run {
            debug!("Dry run finished: no notification sent.");
        } else if has_errors {
            notifications::notify_backup_error(
                &device_config.name,
                "Some syncs failed. Check the logs.",
            );
        } else {
            notifications::notify_backup_success(&device_config.name);
        }

        // Global Post-backup actions for the device
        let should_unmount = device_config.backup_rules.iter().any(|r| r.unmount_after);

        if should_unmount && crate::device::UNMOUNT_SUPPORTED && !dry_run {
            info!("Unmounting device {:?}", usb_path);
            if !crate::device::unmount_by_mount_point(&usb_path).await {
                error!("Failed to unmount {:?} after backup", usb_path);
                notifications::notify_backup_error(
                    &device_config.name,
                    "Backup done, but unmounting the device failed.",
                );
            }
        }
    } else {
        warn!("Unable to locate mount point.");
        notifications::notify_backup_error(
            &device_config.name,
            "Unable to locate the disk mount point.",
        );
    }
}

/// Turn a device name into a safe file stem: only ASCII alphanumerics, `.`,
/// `_` and `-`. A name from a malicious key (`../../.bashrc`) must not escape
/// the log directory.
pub(crate) fn sanitize_log_name(name: &str) -> String {
    let mut out: String = name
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
    // Trailing dots are invalid in Windows file names; all-dot names are
    // directory references.
    out.truncate(out.trim_end_matches('.').len());
    if out.is_empty() {
        out = "device".into();
    }
    // Windows reserves these names with or without an extension: "CON.log"
    // cannot be created, so a key called CON would lose its log.
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.iter().any(|r| out.eq_ignore_ascii_case(r)) {
        out.insert(0, '_');
    }
    out
}

fn get_log_path(device_name: &str) -> PathBuf {
    let file_name = format!("{}.log", sanitize_log_name(device_name));
    if let Some(proj_dirs) = ProjectDirs::from("com", "usbackup", "USBackup") {
        let log_dir = proj_dirs.data_dir().join("logs");
        if !log_dir.exists() {
            let _ = std::fs::create_dir_all(&log_dir);
        }
        return log_dir.join(file_name);
    }
    PathBuf::from(file_name)
}

/// Maximum size of a per-device log file before it is rotated to `.1`.
const MAX_LOG_SIZE: u64 = 10 * 1024 * 1024;
/// Rotated generations kept per device (`log.1` .. `log.5`).
const LOG_GENERATIONS: usize = 5;

/// Shift `log` to `log.1`, `log.1` to `log.2`, ... keeping `generations` files.
///
/// A missing generation is skipped (the older tail does not exist yet), and any
/// other error is reported: rotation is best-effort, never fatal for a backup.
fn rotate(log: &Path, max: u64, generations: usize) -> std::io::Result<()> {
    if std::fs::metadata(log).map(|m| m.len()).unwrap_or(0) <= max {
        return Ok(());
    }
    for gen in (1..=generations).rev() {
        let from = if gen == 1 {
            log.to_path_buf()
        } else {
            PathBuf::from(format!("{}.{}", log.display(), gen - 1))
        };
        let to = PathBuf::from(format!("{}.{}", log.display(), gen));
        match std::fs::rename(&from, &to) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn append_to_log(device_name: &str, source: &str, content: &str) {
    let log_file = get_log_path(device_name);

    if let Err(e) = rotate(&log_file, MAX_LOG_SIZE, LOG_GENERATIONS) {
        warn!("Could not rotate log {:?}: {}", log_file, e);
    }

    let mut file = match OpenOptions::new().create(true).append(true).open(&log_file) {
        Ok(f) => f,
        Err(e) => {
            error!("Could not open log file {:?}: {}", log_file, e);
            return;
        }
    };

    let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    let log_entry = format!(
        "\n--- [{}] Source: {} ---\n{}\n---------------------------\n",
        timestamp, source, content
    );

    if let Err(e) = file.write_all(log_entry.as_bytes()) {
        error!("Could not write to log file: {}", e);
    }
}

/// Run a rule's post-backup script to completion and report whether it
/// succeeded. Logs and notifies on failure; the caller decides whether that
/// counts as a backup error. Shared by the rsync and sync-engine paths.
async fn run_post_backup_script(script: &str, source: &str, device_name: &str) -> bool {
    info!("Running post-backup script: {}", script);
    // Free-form user command: sh -c on Unix, cmd /C on Windows.
    #[cfg(unix)]
    let (shell, shell_flag) = ("sh", "-c");
    #[cfg(windows)]
    let (shell, shell_flag) = ("cmd", "/C");
    match TokioCommand::new(shell)
        .arg(shell_flag)
        .arg(script)
        .output()
        .await
    {
        Ok(out) if out.status.success() => {
            info!("Post-backup script succeeded for {}", source);
            true
        }
        Ok(out) => {
            let code = out.status.code().unwrap_or(-1);
            let stderr = String::from_utf8_lossy(&out.stderr);
            error!(
                "Post-backup script failed (code {}): {} — {}",
                code, script, stderr
            );
            notifications::notify_backup_error(
                device_name,
                &format!("Post-backup script failed (code {}).", code),
            );
            false
        }
        Err(e) => {
            error!("Failed to spawn post-backup script {}: {}", script, e);
            false
        }
    }
}

/// Run one rule's engine sync on a blocking thread: build the exclusion
/// filter (the rule's `--exclude` patterns plus a local `.gitignore`, the
/// counterpart of rsync's `--exclude`/`--exclude-from`), then either create
/// an incremental snapshot or run a plain sync, reporting progress to
/// `progress`. Returns a human-readable summary.
///
/// Extracted from the backup flow so the exact composition backup.rs runs can
/// be exercised end-to-end in a test (`engine_e2e` below).
pub(crate) fn run_engine_sync(
    rule: &BackupRule,
    dest: &Path,
    progress: ProgressBar,
    tuning: Option<&crate::tune::Tuning>,
    dry_run: bool,
) -> Result<(String, u64), SyncError> {
    use crate::sync::filter::Filter;
    use crate::sync::{RetentionPolicy, SnapshotStore, SyncEngine};

    let mut filter_builder = Filter::builder().add_patterns(&rule.exclude);
    if let Ok(gi_path) = find_local_gitignore(&rule.source_path) {
        filter_builder = filter_builder.add_gitignore(&gi_path);
    }
    let filter = filter_builder.build();

    let src = Path::new(&rule.source_path);
    // The bar is shared by both branches. A snapshot reports its scan, its copy
    // and its hashing pass on one bar; the message names the pass and counts
    // that pass's own files, since the same file is counted once per pass.
    let bar = {
        let label = src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| src.display().to_string());
        let progress = progress.clone();
        // The scan has no percentage to give: what the copy will cost is still
        // unknown, so the bar drops to a spinner and the counter carries the
        // movement. Swapping back is what makes the bar determinate again.
        let full_style = progress.style();
        let scan_style =
            indicatif::ProgressStyle::with_template("{spinner:.green} [{elapsed_precise}] {msg}")
                .unwrap_or_else(|_| full_style.clone());
        let scanning = std::sync::atomic::AtomicBool::new(false);
        std::sync::Arc::new(move |p: &crate::sync::Progress| {
            use std::sync::atomic::Ordering;
            if p.phase == crate::sync::Phase::Scan {
                if !scanning.swap(true, Ordering::Relaxed) {
                    progress.set_style(scan_style.clone());
                }
                let message = if p.phase_total == 0 {
                    format!("{} · scanning {} files", label, p.phase_done)
                } else {
                    format!(
                        "{} · scanning {} / ≈{} files",
                        label, p.phase_done, p.phase_total
                    )
                };
                progress.set_message(message);
                // Nothing moves the bar itself during the scan, so the spinner
                // needs an explicit tick to prove the run is alive.
                progress.tick();
                return;
            }
            if scanning.swap(false, Ordering::Relaxed) {
                progress.set_style(full_style.clone());
            }
            let verb = match p.phase {
                crate::sync::Phase::Scan => "scanning",
                crate::sync::Phase::Copy => "copying",
                crate::sync::Phase::Index => "indexing",
            };
            // Message first, then the position: one redraw with both, instead
            // of a frame showing the new count next to the old percentage.
            progress.set_message(format!(
                "{} · {} {} / {} files",
                label, verb, p.phase_done, p.phase_total
            ));
            progress.set_position(p.percent());
        })
    };
    if rule.incremental {
        // The filter must reach the store: without it an incremental backup
        // would ignore --exclude/.gitignore, while rsync's --link-dest path
        // honours them. This keeps the two paths' exclusions in parity.
        let mut store = SnapshotStore::new(dest)
            .with_filter(filter)
            .with_durability(rule.durability)
            .with_progress(bar);
        if let Some(t) = tuning {
            store = store.with_params(t.into());
        }
        let policy = match rule.snapshot_retention {
            Some(n) if n > 0 => RetentionPolicy::keep_last(n),
            _ => RetentionPolicy::default(),
        };
        if dry_run {
            return store.preview(src, &policy).map(|p| {
                let mut message = format!(
                    "DRY RUN: would create snapshot {} with {} file(s) ({} bytes), {} to copy ({} bytes), {} reused",
                    p.dir_name, p.files, p.bytes, p.to_copy_files, p.to_copy, p.to_point
                );
                // Deleting old backups is the one destructive thing a run does,
                // so a dry run names them.
                if p.would_remove.is_empty() {
                    message.push_str("; retention would delete nothing");
                } else {
                    message.push_str(&format!(
                        "; retention would delete {}: {}",
                        p.would_remove.len(),
                        p.would_remove.join(", ")
                    ));
                }
                (message, 0)
            });
        }
        store.create_snapshot(src, &policy).map(|r| {
            (
                format!(
                    "snapshot {}: {} copied, {} linked, {} reused, {} symlinks preserved",
                    r.dir_name,
                    r.stats.files_copied,
                    r.stats.files_linked,
                    r.stats.files_pointed,
                    r.stats.symlinks_preserved
                ),
                0,
            )
        })
    } else {
        let mut engine = SyncEngine {
            exclude: filter,
            progress: Some(Box::new(move |p| bar(p))),
            ..SyncEngine::default()
        };
        engine = engine.with_durability(rule.durability);
        if let Some(t) = tuning {
            engine = engine.with_params(t.into());
        }
        // The plan knows exactly how many bytes will land on the key, so a
        // destination that cannot hold them is refused before the first write.
        let plan = engine.plan(src, dest, rule.delete_missing)?;
        if dry_run {
            // Reported before the space check: a dry run must not fail on a
            // destination it will not write to.
            let copies = plan
                .iter()
                .filter(|p| p.action == crate::sync::compare::Action::Copy)
                .count();
            let removes = plan
                .iter()
                .filter(|p| p.action == crate::sync::compare::Action::Remove)
                .count();
            return Ok((
                format!(
                    "DRY RUN: would copy {} file(s) ({} bytes), remove {} entr(ies)",
                    copies,
                    crate::sync::compare::bytes_to_copy(&plan),
                    removes
                ),
                0,
            ));
        }
        if let crate::sync::SpaceVerdict::Short { needed, free } =
            crate::sync::preflight::check_plan(&plan, dest)
        {
            return Err(SyncError::NoSpace {
                path: dest.to_path_buf(),
                needed,
                free,
            });
        }
        let s = engine.execute(src, dest, &plan)?;
        Ok((
            format!(
                "{} copied, {} removed, {} symlinks preserved ({} errors)",
                s.files_copied, s.files_removed, s.symlinks_preserved, s.errors
            ),
            s.errors,
        ))
    }
}

fn resolve_tuning(device_config: &DeviceConfig, usb_path: &Path) -> Option<crate::tune::Tuning> {
    if !crate::tune::enabled() {
        return None;
    }
    // The probe writes to the key to measure it, so its result is cached per
    // device and reused until it is stale (--reprobe forces a new one).
    let cache_key = device_config
        .uuid
        .clone()
        .unwrap_or_else(|| device_config.name.clone());
    let cache_dir = crate::storage::get_config_dir();
    if !crate::tune::reprobe() {
        if let Some(cached) = crate::tune::store::load(&cache_dir, &cache_key) {
            if crate::tune::store::should_reuse(&cached, chrono::Utc::now()) {
                info!(
                    "Smart tuning reused for {} (probed {}): metadata_concurrency={}, bulk_concurrency={}, buffer_size={}, bulk_threshold={}, hard_links={}, symlinks={}",
                    device_config.name,
                    cached.probed_at,
                    cached.tuning.metadata_concurrency,
                    cached.tuning.bulk_concurrency,
                    cached.tuning.buffer_size,
                    cached.tuning.bulk_threshold,
                    cached.tuning.hard_links,
                    cached.tuning.symlinks
                );
                return Some(cached.tuning);
            }
            debug!("Cached smart tuning for {} is stale", device_config.name);
        }
    }
    match crate::tune::probe(usb_path) {
        Ok(t) => {
            // Clamp whatever the probe measured to the engine's safe ranges.
            let t = t.sanitized();
            info!(
                "Smart tuning for {}: metadata_concurrency={}, bulk_concurrency={}, buffer_size={}, bulk_threshold={}, hard_links={}, symlinks={}, free_bytes={}",
                device_config.name,
                t.metadata_concurrency,
                t.bulk_concurrency,
                t.buffer_size,
                t.bulk_threshold,
                t.hard_links,
                t.symlinks,
                t.free_bytes
            );
            if let Some(note) = &t.note {
                info!("Smart tuning note: {}", note);
            }
            if t.note.is_none() {
                if let Err(e) = crate::tune::store::save(&cache_dir, &cache_key, &t) {
                    warn!(
                        "Could not cache smart tuning for {}: {}",
                        device_config.name, e
                    );
                }
            }
            Some(t)
        }
        Err(e) => {
            warn!(
                "Smart probe failed for {:?}: {}; using defaults",
                usb_path, e
            );
            None
        }
    }
}

fn find_local_gitignore(source_path: &str) -> Result<std::path::PathBuf, std::io::Error> {
    let source = Path::new(source_path);
    let gitignore = source.join(".gitignore");
    if gitignore.exists() {
        return Ok(gitignore);
    }
    // Check parent if source is a file/subdir but part of a git repo
    if let Some(parent) = source.parent() {
        let parent_gitignore = parent.join(".gitignore");
        if parent_gitignore.exists() {
            return Ok(parent_gitignore);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "No .gitignore found",
    ))
}

/// Turn a rule's destination into a relative path that stays under the USB
/// root. Absolute prefixes, root and `.`/`..` components are dropped; `None`
/// means the path would resolve to the device root itself (which a prune would
/// empty).
///
/// Both separators are accepted as such and the result is always
/// `/`-separated, whatever the platform: it is shown in logs, compared with
/// index paths, and Windows accepts `/` in a `Path::join`. Splitting by hand
/// rather than with `Path::components` keeps a rule such as `//a/b` (a UNC
/// share to Windows, two components to Unix) sanitising the same everywhere.
pub(crate) fn sanitize_dest(destination_path: &str) -> Option<String> {
    let mut rest = destination_path;
    // Windows volume markers name the device, never a directory under it:
    // `\\?\C:\dir` (verbatim), `C:\dir`, `C:/dir` and the drive-relative
    // `C:dir` all collapse to `dir`.
    loop {
        let bytes = rest.as_bytes();
        if rest.starts_with(r"\\?\") || rest.starts_with("//?/") {
            rest = &rest[4..];
        } else if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            rest = &rest[2..];
        } else {
            break;
        }
    }

    let mut parts: Vec<&str> = Vec::new();
    for part in rest.split(['/', '\\']) {
        // Empty means a doubled separator; `.` and `..` would move the path; a
        // bare `?` is the marker of `\\?\C:\`.
        if matches!(part, "" | "." | ".." | "?") {
            continue;
        }
        parts.push(part);
    }
    if parts.is_empty() {
        return None;
    }

    let dest = parts.join("/");
    // Last line of defence: what we hand to `Path::join` must be plain names.
    let all_plain = Path::new(&dest)
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)));
    if all_plain {
        Some(dest)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{rotate, sanitize_dest, LOG_GENERATIONS};
    use tempfile::tempdir;

    #[test]
    fn rotation_keeps_five_generations() {
        let dir = tempdir().unwrap();
        let log = dir.path().join("k.log");
        for i in 0..7 {
            std::fs::write(&log, format!("generation {i}\n")).unwrap();
            rotate(&log, 1, LOG_GENERATIONS).unwrap();
        }
        assert!(!log.exists());
        let read = |n: usize| {
            std::fs::read_to_string(dir.path().join(format!("k.log.{n}")))
                .unwrap()
                .trim()
                .to_string()
        };
        assert_eq!(read(1), "generation 6");
        assert_eq!(read(5), "generation 2");
        assert!(
            !dir.path().join("k.log.6").exists(),
            "only five generations are kept"
        );
    }

    #[test]
    fn rotation_leaves_a_small_log_alone() {
        let dir = tempdir().unwrap();
        let log = dir.path().join("k.log");
        std::fs::write(&log, b"small").unwrap();

        rotate(&log, 1024, LOG_GENERATIONS).unwrap();

        assert_eq!(std::fs::read(&log).unwrap(), b"small");
        assert!(!dir.path().join("k.log.1").exists());
    }

    #[test]
    fn rotation_on_a_missing_log_is_a_no_op() {
        let dir = tempdir().unwrap();
        rotate(&dir.path().join("absent.log"), 1, LOG_GENERATIONS).unwrap();
    }

    #[tokio::test]
    async fn post_backup_script_runs_once_per_rule() {
        use crate::models::device::{BackupRule, DeviceAction, DeviceConfig};
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let usb = dir.path().join("usb");
        let counter = dir.path().join("count.txt");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&usb).unwrap();
        std::fs::write(src.join("a.txt"), b"payload").unwrap();

        let mut conf = DeviceConfig {
            name: "review-test".into(),
            vendor_id: 0,
            product_id: 0,
            uuid: None,
            signature: None,
            action: DeviceAction::Whitelist,
            backup_rules: vec![BackupRule {
                source_path: src.to_string_lossy().into_owned(),
                destination_path: "dst".into(),
                exclude: vec![],
                delete_missing: true,
                incremental: false,
                snapshot_retention: None,
                post_backup_script: Some(format!("echo x >> {}", counter.display())),
                unmount_after: false,
                durability: crate::sync::Durability::default(),
            }],
        };
        super::inner_trigger_backup(&mut conf, Some(usb.clone()), false).await;

        let runs = std::fs::read_to_string(&counter)
            .map(|s| s.lines().count())
            .unwrap_or(0);
        let _ = std::fs::remove_file(super::get_log_path("review-test"));
        assert_eq!(runs, 1, "one rule must run its post-backup script once");
    }

    #[test]
    fn sanitize_strips_absolute_prefixes() {
        assert_eq!(
            sanitize_dest("/backups/docs").as_deref(),
            Some("backups/docs")
        );
        assert_eq!(sanitize_dest("//a/b").as_deref(), Some("a/b"));
        assert_eq!(sanitize_dest(r"C:\backups").as_deref(), Some("backups"));
        assert_eq!(sanitize_dest(r"C:backups").as_deref(), Some("backups"));
        assert_eq!(sanitize_dest(r"\\?\C:\backups").as_deref(), Some("backups"));
        assert_eq!(
            sanitize_dest(r"\\server\share").as_deref(),
            Some("server/share")
        );
    }

    #[test]
    fn sanitize_treats_both_separators_alike() {
        assert_eq!(
            sanitize_dest(r"backups\my_pc").as_deref(),
            Some("backups/my_pc")
        );
        assert_eq!(sanitize_dest(r"..\..\etc").as_deref(), Some("etc"));
        assert_eq!(sanitize_dest(r"a\..\..\b").as_deref(), Some("a/b"));
        // A colon is only special at the start of the path.
        assert_eq!(sanitize_dest("backups/a:b").as_deref(), Some("backups/a:b"));
    }

    #[test]
    fn sanitize_drops_parent_traversal() {
        assert_eq!(sanitize_dest("../etc").as_deref(), Some("etc"));
        assert_eq!(
            sanitize_dest("backups/../../etc").as_deref(),
            Some("backups/etc")
        );
    }

    #[test]
    fn sanitize_rejects_paths_that_reach_the_device_root() {
        assert_eq!(sanitize_dest(""), None);
        assert_eq!(sanitize_dest("/"), None);
        assert_eq!(sanitize_dest(".."), None);
        assert_eq!(sanitize_dest("./"), None);
    }

    #[test]
    fn sanitize_keeps_relative_paths() {
        assert_eq!(
            sanitize_dest("backups/my_pc").as_deref(),
            Some("backups/my_pc")
        );
        assert_eq!(sanitize_dest("a..b").as_deref(), Some("a..b"));
    }
}

/// End-to-end backup flow through the sync engine — the exact composition
/// `run_backup` runs when the `sync-engine` feature is on. A tempdir stands in
/// for the USB mount point; the engine writes the same layout it would on the
/// key. Proves `--exclude`/`.gitignore` are honoured on both the plain and the
/// incremental (snapshot) path.
#[cfg(test)]
mod engine_e2e {
    use super::run_engine_sync;
    use crate::models::device::BackupRule;
    use crate::sync::SnapshotStore;
    use indicatif::ProgressBar;
    use std::fs;
    use std::path::{Path, PathBuf};
    use tempfile::tempdir;

    /// A source tree with a local `.gitignore` excluding `dist/`, plus the
    /// rule backup.rs would build for it.
    fn setup(dir: &Path, incremental: bool) -> (BackupRule, PathBuf) {
        let src = dir.join("src");
        let dst = dir.join("dst");
        fs::create_dir_all(src.join("dist")).unwrap();
        fs::write(src.join("keep.txt"), b"keep").unwrap();
        fs::write(src.join("dist/out.js"), b"excluded").unwrap();
        fs::write(src.join(".gitignore"), b"dist/\n").unwrap();

        let rule = BackupRule {
            source_path: src.to_string_lossy().into_owned(),
            destination_path: "dst".into(),
            exclude: vec![],
            delete_missing: true,
            incremental,
            snapshot_retention: None,
            post_backup_script: None,
            unmount_after: false,
            durability: crate::sync::Durability::default(),
        };
        (rule, dst)
    }

    #[test]
    fn dry_run_mirror_writes_nothing() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"hello").unwrap();
        let dest = dir.path().join("dest");
        let rule = BackupRule {
            source_path: src.to_string_lossy().into_owned(),
            destination_path: "docs".into(),
            exclude: vec![],
            delete_missing: false,
            incremental: false,
            snapshot_retention: None,
            post_backup_script: None,
            unmount_after: false,
            durability: crate::sync::Durability::default(),
        };

        let (summary, errors) =
            run_engine_sync(&rule, &dest, ProgressBar::hidden(), None, true).unwrap();

        assert_eq!(errors, 0);
        assert!(summary.starts_with("DRY RUN"), "summary was: {}", summary);
        assert!(
            !dest.exists(),
            "a dry run must not create the destination directory"
        );
    }

    #[test]
    fn dry_run_snapshot_creates_no_snapshot() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"hello").unwrap();
        let dest = dir.path().join("key");
        let rule = BackupRule {
            source_path: src.to_string_lossy().into_owned(),
            destination_path: "docs".into(),
            exclude: vec![],
            delete_missing: false,
            incremental: true,
            snapshot_retention: None,
            post_backup_script: None,
            unmount_after: false,
            durability: crate::sync::Durability::default(),
        };

        let (summary, _) =
            run_engine_sync(&rule, &dest, ProgressBar::hidden(), None, true).unwrap();

        assert!(summary.starts_with("DRY RUN"), "summary was: {}", summary);
        assert!(
            summary.contains("retention would delete nothing"),
            "summary was: {}",
            summary
        );
        assert!(!dest.exists(), "a dry run must not create the store");
    }

    /// The dry run has to name what a real run would delete: retention is the
    /// only thing a backup does that cannot be undone.
    #[test]
    fn dry_run_names_the_snapshots_retention_would_delete() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"hello").unwrap();
        let dest = dir.path().join("key");
        let rule = BackupRule {
            source_path: src.to_string_lossy().into_owned(),
            destination_path: "docs".into(),
            exclude: vec![],
            delete_missing: false,
            incremental: true,
            snapshot_retention: Some(1),
            post_backup_script: None,
            unmount_after: false,
            durability: crate::sync::Durability::default(),
        };

        let (first, _) = run_engine_sync(&rule, &dest, ProgressBar::hidden(), None, false).unwrap();
        let created = first
            .split_whitespace()
            .nth(1)
            .unwrap()
            .trim_end_matches(':')
            .to_string();

        let (summary, _) =
            run_engine_sync(&rule, &dest, ProgressBar::hidden(), None, true).unwrap();

        assert!(
            summary.contains(&format!("retention would delete 1: {created}")),
            "summary was: {}",
            summary
        );
        let store = crate::sync::SnapshotStore::new(&dest);
        assert!(
            store.backups_dir.join(&created).is_dir(),
            "a dry run must not delete anything"
        );
    }

    #[test]
    fn plain_sync_honours_local_gitignore() {
        let dir = tempdir().unwrap();
        let (rule, dst) = setup(dir.path(), false);

        run_engine_sync(&rule, &dst, ProgressBar::hidden(), None, false).expect("sync succeeds");

        assert_eq!(fs::read(dst.join("keep.txt")).unwrap(), b"keep");
        assert!(
            !dst.join("dist").exists(),
            "gitignored tree must not be copied"
        );
        assert!(!dst.join("dist/out.js").exists());
    }

    #[test]
    fn incremental_snapshot_honours_local_gitignore() {
        let dir = tempdir().unwrap();
        let (rule, dst) = setup(dir.path(), true);

        run_engine_sync(&rule, &dst, ProgressBar::hidden(), None, false)
            .expect("snapshot succeeds");

        // The snapshot lives under dst/backups/<dir>/; the manifest names it.
        let store = SnapshotStore::new(&dst);
        let manifest = store.load().expect("manifest written");
        assert_eq!(manifest.snapshots.len(), 1, "one snapshot created");
        let snap = store.backups_dir.join(&manifest.snapshots[0].dir_name);

        assert_eq!(fs::read(snap.join("keep.txt")).unwrap(), b"keep");
        assert!(
            !snap.join("dist").exists(),
            "gitignored tree must not be snapshotted"
        );
        assert!(!snap.join("dist/out.js").exists());
    }

    #[test]
    fn snapshot_retention_is_applied() {
        let dir = tempdir().unwrap();
        let (mut rule, dst) = setup(dir.path(), true);
        rule.snapshot_retention = Some(1);

        run_engine_sync(&rule, &dst, ProgressBar::hidden(), None, false).expect("first snapshot");
        fs::write(dir.path().join("src/keep.txt"), b"changed").unwrap();
        run_engine_sync(&rule, &dst, ProgressBar::hidden(), None, false).expect("second snapshot");

        let manifest = SnapshotStore::new(&dst).load().unwrap();
        assert_eq!(
            manifest.snapshots.len(),
            1,
            "keep_last(1) must prune the older snapshot"
        );
    }

    #[cfg(unix)]
    #[test]
    fn plain_sync_reports_per_file_errors() {
        let dir = tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("ok.txt"), b"ok").unwrap();
        // Opening a socket file for reading fails, giving one per-file error
        // without needing a read-only filesystem.
        let _sock = std::os::unix::net::UnixListener::bind(src.join("bad.sock")).unwrap();

        let rule = BackupRule {
            source_path: src.to_string_lossy().into_owned(),
            destination_path: "dst".into(),
            exclude: vec![],
            delete_missing: false,
            incremental: false,
            snapshot_retention: None,
            post_backup_script: None,
            unmount_after: false,
            durability: crate::sync::Durability::default(),
        };

        let (summary, errors) = run_engine_sync(&rule, &dst, ProgressBar::hidden(), None, false)
            .expect("run completes");

        assert_eq!(errors, 1, "summary was: {}", summary);
        assert!(dst.join("ok.txt").exists());
    }
}

#[cfg(test)]
mod device_binding {
    use super::config_matches_device;
    use crate::models::device::{DeviceAction, DeviceConfig};

    fn config(uuid: Option<&str>) -> DeviceConfig {
        DeviceConfig {
            name: "k".into(),
            vendor_id: 0x1234,
            product_id: 0x5678,
            uuid: uuid.map(str::to_string),
            signature: None,
            action: DeviceAction::Whitelist,
            backup_rules: vec![],
        }
    }

    #[test]
    fn accepts_the_matching_key() {
        assert!(config_matches_device(
            &config(Some("AAAA")),
            0x1234,
            0x5678,
            "AAAA"
        ));
    }

    #[test]
    fn rejects_another_keys_config() {
        assert!(!config_matches_device(
            &config(Some("BBBB")),
            0x1234,
            0x5678,
            "AAAA"
        ));
        assert!(!config_matches_device(
            &config(Some("AAAA")),
            0x9999,
            0x5678,
            "AAAA"
        ));
        assert!(!config_matches_device(
            &config(Some("AAAA")),
            0x1234,
            0x9999,
            "AAAA"
        ));
    }

    #[test]
    fn accepts_a_legacy_config_without_uuid() {
        assert!(config_matches_device(&config(None), 0x1234, 0x5678, "AAAA"));
    }
}

#[cfg(test)]
mod log_names {
    use super::sanitize_log_name;

    #[test]
    fn a_device_name_cannot_escape_the_log_directory() {
        assert_eq!(sanitize_log_name("../../etc/passwd"), ".._.._etc_passwd");
        assert_eq!(sanitize_log_name("/root"), "_root");
        assert!(!sanitize_log_name("a/b").contains('/'));
        assert!(!sanitize_log_name("C:\\Windows").contains('\\'));
    }

    #[test]
    fn empty_and_dot_names_get_a_fallback() {
        assert_eq!(sanitize_log_name(""), "device");
        assert_eq!(sanitize_log_name(".."), "device");
        assert_eq!(sanitize_log_name("My Key"), "My_Key");
        assert_eq!(sanitize_log_name("abc."), "abc");
    }
}
