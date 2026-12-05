use nusb::hotplug::HotplugEvent;

mod backup_lock;
mod device;
mod handler;
mod models;
mod notifications;

#[cfg(test)]
mod e2e_tests;
mod run_lock;

#[cfg(test)]
mod sanitizer_props;
mod service;
mod storage;
mod sync;
mod tui_lock;
mod tune;
mod update;

use crate::storage::{load_config, PendingDevice};
use log::{debug, error, info, warn};
use std::io::IsTerminal;

const USAGE: &str = "\
USBackup - automated USB backup agent

Usage:
  usbackup [FLAGS] [COMMAND]

Commands (default = daemon):
  (none)                    Start the background agent
  approve <uuid> [--configure]
                            Approve a pending device; --configure also
                            runs the interactive backup wizard
  list-devices              List approved / ask-each-time / ignored /
                            pending devices
  verify <uuid> [--snapshot <name|latest>]
                            Re-hash a snapshot on the key and report files
                            that are missing, corrupted or unexpected
  restore <uuid> [--snapshot <name|latest>] [--dest <path>]
                 [--to <dir>] [--keep-existing]
                            Copy a snapshot back out of the key; the target
                            defaults to the rule's original source folder
  --once                    Back up the keys plugged in right now, then exit
  --dry-run                 Plan the run and report what would change,
                            including the snapshots retention would delete;
                            write nothing (combine with --once or the daemon)
  --install-service         Install and enable the background service
  --update                  Download the latest release and replace this
                            binary (checks its SHA256 first), then restart
                            the background service if it is running; refuses
                            on a Homebrew or winget install
  --help, -h                Show this help
  --version, -V             Show version

Log verbosity flags (combinable with any command):
  (none)                    info   — normal runtime events
  -v,  --verbose            debug  — USB scan details, sync engine lines,
                                   mount search, config decisions
  -vv                       trace  — everything, incl. per-line hotplug
  -q,  --quiet              warn   — warnings and errors only
  RUST_LOG=<filter>         overrides the flags above
                                   (e.g. RUST_LOG=usbackup::handler=debug)

Update flags:
  --force                   With --update: reinstall even when the running
                            build is already the latest release

Smart probe flags (combinable with any command):
  --smart                   Probe target key before backup and tune engine
                            (the result is cached per device for 30 days)
  --reprobe                 Ignore the cache and probe the key again

Examples:
  cargo run -- --verbose
  usbackup approve 5E6E-... -v
  RUST_LOG=debug usbackup

In a terminal the agent prompts interactively for unknown devices.
Under systemd (no TTY) it stores them as pending and sends a desktop
notification; approve them with `usbackup approve <uuid>`.";
/// Startup sanity check. Backups need no external sync tool, but on Linux the
/// key is mounted and unmounted through `udisksctl`; warn once at startup
/// instead of failing every backup later.
fn check_dependencies() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    #[cfg(target_os = "linux")]
    if !command_on_path("udisksctl") {
        warn!(
            "udisksctl not found on PATH: mounting and unmounting USB keys will fail \
             (install udisks2)"
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn command_on_path(name: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(name).is_file()))
        .unwrap_or(false)
}

fn cmd_list_devices() {
    let config = load_config();
    println!("Whitelist (automatic backup):");
    for u in &config.approved_uuids {
        println!("  {}", u);
    }
    println!("AskEachTime (prompt on plug-in):");
    for u in &config.ask_each_time_uuids {
        println!("  {}", u);
    }
    println!("IgnoreForever:");
    for u in &config.ignored_uuids {
        println!("  {}", u);
    }
    println!("Pending approval:");
    for p in storage::load_pending() {
        println!(
            "  {}  \"{}\"  (vid={:04x} pid={:04x})",
            p.uuid, p.product, p.vendor_id, p.product_id
        );
    }
}

/// `usbackup verify <uuid> [--snapshot <name|latest>]`.
///
/// Read-only: it opens the snapshot's files, hashes them and reports. Exit
/// status is 1 when anything is missing or corrupted, so a cron job or a
/// monitoring script can act on it.
async fn cmd_verify(args: &[String]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let uuid = args
        .first()
        .ok_or("usage: usbackup verify <uuid> [--snapshot <name|latest>]")?;
    let mut snapshot = None;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--snapshot" => {
                snapshot = args.get(i + 1).map(|s| s.as_str());
                i += 2;
            }
            other => return Err(format!("unknown argument '{}' for verify", other).into()),
        }
    }

    let reports = crate::handler::verify_device(uuid, snapshot)
        .await
        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;

    let mut all_ok = true;
    for r in &reports {
        println!(
            "{}: {} file(s) checked, {} missing, {} corrupted, {} unexpected",
            r.snapshot,
            r.checked,
            r.missing.len(),
            r.mismatched.len(),
            r.extra.len()
        );
        for path in &r.missing {
            println!("  MISSING    {}", path);
        }
        for path in &r.mismatched {
            println!("  CORRUPTED  {}", path);
        }
        for path in &r.extra {
            println!("  UNEXPECTED {}", path);
        }
        all_ok &= r.ok();
    }

    if all_ok {
        println!("OK");
        Ok(())
    } else {
        std::process::exit(1);
    }
}

/// `usbackup restore <uuid> [--snapshot <name|latest>] [--dest <path>]
/// [--to <dir>] [--keep-existing]`.
///
/// Copies a snapshot out of the key. Defaults to the newest snapshot and to the
/// rule's original source folder, so the common case is `usbackup restore UUID`.
async fn cmd_restore(args: &[String]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let uuid = args.first().ok_or(
        "usage: usbackup restore <uuid> [--snapshot <name|latest>] [--dest <path>] [--to <dir>] [--keep-existing]",
    )?;
    let mut snapshot = None;
    let mut dest = None;
    let mut to: Option<std::path::PathBuf> = None;
    let mut keep_existing = false;
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--snapshot" => {
                snapshot = args.get(i + 1).map(|s| s.as_str());
                i += 2;
            }
            "--dest" => {
                dest = args.get(i + 1).map(|s| s.as_str());
                i += 2;
            }
            "--to" => {
                to = args.get(i + 1).map(std::path::PathBuf::from);
                i += 2;
            }
            "--keep-existing" => {
                keep_existing = true;
                i += 1;
            }
            other => return Err(format!("unknown argument '{}' for restore", other).into()),
        }
    }

    let report = crate::handler::restore_device(uuid, dest, snapshot, to.as_deref(), keep_existing)
        .await
        .map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { e.into() })?;

    println!(
        "restored {} to {}: {} file(s), {} bytes, {} kept, {} error(s)",
        report.snapshot,
        report.target.display(),
        report.files_restored,
        report.bytes,
        report.files_kept,
        report.errors
    );
    for path in &report.mismatched {
        println!("  CORRUPTED {}", path);
    }
    if report.ok() {
        Ok(())
    } else {
        std::process::exit(1);
    }
}

async fn cmd_approve(args: &[String]) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let uuid = args
        .first()
        .ok_or("usage: usbackup approve <uuid> [--configure]")?;
    let configure = args.iter().any(|a| a == "--configure");

    let pending = storage::load_pending();
    let device = pending.iter().find(|p| p.uuid == *uuid).cloned();

    let mut config = load_config();
    if !config.approved_uuids.contains(uuid) {
        // Move across lists if it was previously ignored / ask-each-time
        config.ask_each_time_uuids.retain(|u| u != uuid);
        config.ignored_uuids.retain(|u| u != uuid);
        config.approved_uuids.push(uuid.clone());
        storage::save_config(&config)?;
    }
    storage::remove_pending(uuid);
    println!("Device {} approved (Whitelist).", uuid);

    if configure {
        match device {
            Some(dev) => {
                let _guard = tui_lock::lock().await;
                println!("Running configuration wizard for \"{}\"...", dev.product);
                handler::run_wizard(dev.vendor_id, dev.product_id, &dev.product, uuid).await?;
            }
            None => {
                eprintln!(
                    "No pending record for {}; cannot run the wizard (VID/PID unknown).\n\
                     Plug the device in again, or approve without --configure.",
                    uuid
                );
            }
        }
    }
    Ok(())
}

async fn handle_new_device_interactive(vid: u16, pid: u16, product: &str, uuid: &str) {
    let _guard = tui_lock::lock().await;
    let options = [
        "Approve and configure backups (Whitelist)",
        "Approve, but ask every time (AskEachTime)",
        "Ignore this device forever (IgnoreForever)",
        "Cancel",
    ];
    let selection = dialoguer::Select::new()
        .with_prompt(format!(
            "New device '{}' detected ({}). Choose an action:",
            product, uuid
        ))
        .items(options)
        .default(0)
        .interact()
        .unwrap_or(3);

    let mut config = load_config();
    match selection {
        0 => {
            if !config.approved_uuids.contains(&uuid.to_string()) {
                config.approved_uuids.push(uuid.to_string());
                if let Err(e) = storage::save_config(&config) {
                    error!("Failed to save config: {}", e);
                }
            }

            if let Err(e) = handler::run_wizard(vid, pid, product, uuid).await {
                error!("Wizard error: {}", e);
            }
        }
        1 => {
            if !config.ask_each_time_uuids.contains(&uuid.to_string()) {
                config.ask_each_time_uuids.push(uuid.to_string());
                if let Err(e) = storage::save_config(&config) {
                    error!("Failed to save config: {}", e);
                }
            }
            info!("Device {} set to AskEachTime.", uuid);
        }
        2 => {
            if !config.ignored_uuids.contains(&uuid.to_string()) {
                config.ignored_uuids.push(uuid.to_string());
                if let Err(e) = storage::save_config(&config) {
                    error!("Failed to save config: {}", e);
                }
            }
            info!("Device {} set to IgnoreForever.", uuid);
        }
        _ => {
            debug!("Device {} approval cancelled.", uuid);
        }
    }
}

fn handle_new_device_noninteractive(vid: u16, pid: u16, product: &str, uuid: &str) {
    storage::add_pending(PendingDevice {
        uuid: uuid.to_string(),
        vendor_id: vid,
        product_id: pid,
        product: product.to_string(),
    });
    warn!(
        "No TTY available; device {} ({}) recorded as pending approval.",
        product, uuid
    );
    notifications::send_notification(
        "New USB device detected",
        &format!(
            "'{}' is not approved. Run: usbackup approve {}",
            product, uuid
        ),
    );
}

async fn run_daemon(
    once: bool,
    dry_run: bool,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    check_dependencies()?;
    // Note: systemd service install is now an explicit --install-service flag.

    if once {
        return run_once(dry_run).await;
    }

    info!("USBackup service started. Waiting for devices...");

    // The hotplug stream only reports *changes*: a key that was already
    // plugged in when the agent started would never produce an event, and
    // never be backed up. Handle those once before waiting for new ones.
    for (vid, pid, product) in usb_storage_devices() {
        handle_connected(vid, pid, product, false, dry_run).await;
    }

    // A failure here is fatal: exiting 0 would tell the service manager the
    // daemon shut down cleanly and it would not restart it.
    let watch = nusb::watch_devices().map_err(|e| format!("Failed to watch USB devices: {}", e))?;

    use futures_lite::StreamExt;
    let mut stream = watch;

    while let Some(event) = stream.next().await {
        match event {
            HotplugEvent::Connected(device) => {
                let vid = device.vendor_id();
                let pid = device.product_id();
                let product = device.product_string().unwrap_or("Unknown").to_string();
                handle_connected(vid, pid, product, false, dry_run).await;
            }
            HotplugEvent::Disconnected(_) => {
                info!("[-] Device disconnected");
            }
        }
    }

    Ok(())
}

/// `--once`: process the keys already plugged in, then exit. Useful for a
/// systemd timer or cron, and for testing without a hotplug event.
async fn run_once(dry_run: bool) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let devices = usb_storage_devices();
    if devices.is_empty() {
        info!("No USB storage device plugged in.");
        return Ok(());
    }
    for (vid, pid, product) in devices {
        handle_connected(vid, pid, product, true, dry_run).await;
    }
    Ok(())
}

/// The plugged-in USB devices that expose a partition, as
/// `(vendor_id, product_id, product)`.
///
/// Both the hotplug stream and `nusb::list_devices` report every USB device:
/// webcams, keyboards and hubs have no partition and can never hold a backup,
/// so they are filtered out here rather than after a five-second UUID lookup.
fn usb_storage_devices() -> Vec<(u16, u16, String)> {
    use nusb::MaybeFuture;

    let parts = crate::device::find_usb_partitions();
    if parts.is_empty() {
        return Vec::new();
    }
    let devices = match nusb::list_devices().wait() {
        Ok(devices) => devices,
        Err(e) => {
            warn!("Failed to list USB devices: {}", e);
            return Vec::new();
        }
    };
    let mut out: Vec<(u16, u16, String)> = Vec::new();
    for device in devices {
        let (vid, pid) = (device.vendor_id(), device.product_id());
        if !crate::device::has_partition_for(vid, pid, &parts) {
            continue;
        }
        if out.iter().any(|(v, p, _)| *v == vid && *p == pid) {
            continue;
        }
        let product = device.product_string().unwrap_or("Unknown").to_string();
        out.push((vid, pid, product));
    }
    out
}

/// Handle one connected device. `wait` runs the backup inline (`--once`)
/// instead of spawning it, so the process does not exit mid-backup.
async fn handle_connected(vid: u16, pid: u16, product: String, wait: bool, dry_run: bool) {
    {
        let device_key = format!("{:04x}:{:04x}", vid, pid);

        debug!(
            "Hotplug details: vid=0x{:04x} pid=0x{:04x} product={:?}",
            vid, pid, product
        );

        // Reload the approved-UUID config
        let config = load_config();
        debug!(
            "Config: {} whitelist, {} ask-each-time, {} ignored",
            config.approved_uuids.len(),
            config.ask_each_time_uuids.len(),
            config.ignored_uuids.len()
        );

        // Find this device's UUID, correlating by VID/PID so we never
        // pick up a different plugged-in key.
        let mut device_uuid = None;
        let mut saw_partition = false;
        for i in 0..5 {
            if i > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(1000)).await;
            }

            let parts = crate::device::find_usb_partitions();
            debug!(
                "UUID lookup attempt {}/5: {} USB partition(s) visible",
                i + 1,
                parts.len()
            );

            for part in parts {
                let ids_match = part.vendor_id == Some(vid) && part.product_id == Some(pid);
                debug!(
                    "  candidate {} uuid={:?} vid={:04x?} pid={:04x?} vidpid_match={}",
                    part.devnode, part.uuid, part.vendor_id, part.product_id, ids_match
                );
                if ids_match {
                    if !saw_partition {
                        saw_partition = true;
                        info!("[+] Device detected: {} ({})", product, device_key);
                    }
                    if let Some(u) = part.uuid {
                        device_uuid = Some(u);
                        break;
                    } else {
                        debug!(
                            "  {} matches VID/PID but has no filesystem UUID yet",
                            part.devnode
                        );
                    }
                }
            }
            if device_uuid.is_some() {
                break;
            }
        }

        if let Some(uuid) = device_uuid {
            debug!("Resolved device UUID: {}", uuid);
            if config.ignored_uuids.contains(&uuid) {
                debug!("Device {} is set to IgnoreForever; skipping.", uuid);
                return;
            }
            if config.approved_uuids.contains(&uuid) {
                debug!("Device {} is whitelisted; starting backup task", uuid);
                // Whitelist: run the backup automatically
                if wait {
                    if let Some(dev_conf) =
                        crate::handler::trigger_backup_by_uuid(vid, pid, &uuid, dry_run).await
                    {
                        info!("Backup finished for {}", dev_conf.name);
                    }
                } else {
                    tokio::spawn(async move {
                        // Wait for the key to mount so its local config can be read
                        if let Some(dev_conf) =
                            crate::handler::trigger_backup_by_uuid(vid, pid, &uuid, dry_run).await
                        {
                            info!("Backup finished for {}", dev_conf.name);
                        }
                    });
                }
            } else if wait {
                // An explicit one-shot run is itself the confirmation.
                if let Some(dev_conf) =
                    crate::handler::trigger_backup_by_uuid(vid, pid, &uuid, dry_run).await
                {
                    info!("Backup finished for {}", dev_conf.name);
                }
            } else if config.ask_each_time_uuids.contains(&uuid) {
                // AskEachTime: prompt on every plug-in (TTY only)
                if std::io::stdin().is_terminal() {
                    let product_clone = product.clone();
                    tokio::task::spawn_blocking(move || {
                        let _guard = tokio::runtime::Handle::current().block_on(tui_lock::lock());
                        let run_now = dialoguer::Confirm::new()
                            .with_prompt(format!(
                                "Device '{}' ({}) is set to AskEachTime. Run a backup now?",
                                product_clone, uuid
                            ))
                            .default(true)
                            .interact()
                            .unwrap_or(false);
                        if run_now {
                            tokio::spawn(async move {
                                if let Some(dev_conf) =
                                    crate::handler::trigger_backup_by_uuid(vid, pid, &uuid, dry_run)
                                        .await
                                {
                                    info!("Backup finished for {}", dev_conf.name);
                                }
                            });
                        }
                    });
                } else {
                    warn!(
                        "Device {} is AskEachTime but no TTY is available; skipping backup.",
                        uuid
                    );
                    notifications::send_notification(
                        "USBackup",
                        &format!(
                            "'{}' is AskEachTime; open a terminal to approve a backup.",
                            product
                        ),
                    );
                }
            } else if std::io::stdin().is_terminal() {
                // New device with a TTY: interactive Select menu
                if wait {
                    handle_new_device_interactive(vid, pid, &product, &uuid).await;
                } else {
                    let product_clone = product.clone();
                    let uuid_clone = uuid.clone();
                    tokio::spawn(async move {
                        handle_new_device_interactive(vid, pid, &product_clone, &uuid_clone).await;
                    });
                }
            } else {
                // New device without a TTY: record as pending + notify
                handle_new_device_noninteractive(vid, pid, &product, &uuid);
            }
        } else if saw_partition {
            warn!("Unable to extract UUID for device {}.", product);
        } else {
            // Webcam, keyboard, hub: nothing to back up.
            debug!(
                "{} ({}) exposes no USB partition; ignoring.",
                product, device_key
            );
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let args: Vec<String> = std::env::args().skip(1).collect();

    // Extract global verbosity flags anywhere in argv; the rest goes to
    // the subcommand dispatcher. RUST_LOG still wins when set.
    let mut verbosity = 0u8; // 0=info, 1=debug, 2=trace
    let mut quiet = false;
    let mut dry_run = false;
    let mut force = false;
    let mut rest: Vec<String> = Vec::new();
    for arg in &args {
        match arg.as_str() {
            "-q" | "--quiet" => quiet = true,
            "-v" | "--verbose" => verbosity = (verbosity + 1).min(2),
            "-vv" => verbosity = 2,
            "--smart" => crate::tune::set_enabled(true),
            "--reprobe" => {
                crate::tune::set_enabled(true);
                crate::tune::set_reprobe(true);
            }
            "--dry-run" => dry_run = true,
            "--force" => force = true,
            other => rest.push(other.to_string()),
        }
    }

    let default_filter = if std::env::var_os("RUST_LOG").is_some() {
        "info" // placeholder; env_logger reads RUST_LOG instead
    } else if quiet {
        "warn"
    } else {
        match verbosity {
            0 => "info",
            1 => "debug",
            _ => "trace",
        }
    };
    if verbosity > 0 && !quiet && std::env::var_os("RUST_LOG").is_none() {
        eprintln!(
            "[usbackup] verbose logging: {}",
            match verbosity {
                1 => "debug (-v)",
                _ => "trace (-vv)",
            }
        );
    }
    env_logger::init_from_env(env_logger::Env::default().default_filter_or(default_filter));

    match rest.first().map(|s| s.as_str()) {
        Some("--help") | Some("-h") => {
            println!("{}", USAGE);
            Ok(())
        }
        Some("--version") | Some("-V") => {
            println!("USBackup {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("--install-service") => service::install(),
        Some("--update") => update::run(force),
        Some("approve") => cmd_approve(&rest[1..]).await,
        Some("verify") => cmd_verify(&rest[1..]).await,
        Some("restore") => cmd_restore(&rest[1..]).await,
        Some("list-devices") => {
            cmd_list_devices();
            Ok(())
        }
        // Service backends launch the agent with this explicit token
        // (usbackup.xml, usbackup.plist); bare invocation does the same.
        Some("daemon") => run_daemon(false, dry_run).await,
        Some("--once") => run_daemon(true, dry_run).await,
        Some(other) => {
            eprintln!("Unknown argument: {}\n", other);
            eprintln!("{}", USAGE);
            std::process::exit(2);
        }
        None => run_daemon(false, dry_run).await,
    }
}
