use crate::device::{is_removable_mount, mount_partition, to_devnode};
use crate::handler::github::{download_gitignore, fetch_gitignore_templates};
use crate::models::device::{BackupRule, DeviceAction, DeviceConfig};
use dialoguer::{Confirm, FuzzySelect, Input, MultiSelect, Select};
use log::{debug, error, info, warn};
use std::path::{Path, PathBuf};
use sysinfo::Disks;

pub async fn run_wizard(
    vid: u16,
    pid: u16,
    product: &str,
    uuid: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    println!("\n🚀 Configuration assistant for: {}", product);

    let name: String = Input::new()
        .with_prompt("Friendly name for this device")
        .default(product.into())
        .interact_text()?;

    // 1. Select the mount point of the key to find the destination
    info!("Searching for a mount point for the device (timeout 30s)...");
    let mut disks = Disks::new();
    // (display label, mount path) — keep the path structured so we never
    // have to re-parse a formatted string (fragile if names contain " on ").
    let mut mount_choices: Vec<(String, PathBuf)> = Vec::new();

    for i in 0..15 {
        // Attempt active mount for the partition matching our UUID + VID/PID
        if let Some(part) = crate::device::find_partition_by_uuid(uuid, Some(vid), Some(pid)) {
            if mount_partition(&part.devnode).await {
                info!("Mount successful for {}", part.devnode);
            }
        }

        disks.refresh(true);

        mount_choices = disks
            .iter()
            .filter(|d| {
                let mount = d.mount_point().to_string_lossy();
                if mount.starts_with("/boot")
                    || mount == "/"
                    || mount == "/home"
                    || mount.is_empty()
                {
                    return false;
                }
                // Prefer a strict match: disk backing devnode is our USB partition
                let disk_devnode = to_devnode(&d.name().to_string_lossy());
                let strict = crate::device::find_usb_partitions()
                    .iter()
                    .any(|p| p.uuid.as_deref() == Some(uuid) && p.devnode == disk_devnode);
                if strict {
                    return true;
                }
                // Fallback: any USB partition with our UUID exists and this disk
                // sits under a removable media mount point
                let uuid_present = crate::device::find_usb_partitions()
                    .iter()
                    .any(|p| p.uuid.as_deref() == Some(uuid));
                uuid_present && is_removable_mount(&mount)
            })
            .map(|d| {
                let name = d.name().to_string_lossy();
                let mount = d.mount_point().to_path_buf();
                let size_gb = d.total_space() / 1024 / 1024 / 1024;
                let label = format!("{} ({} GB) on {}", name, size_gb, mount.display());
                (label, mount)
            })
            .collect();

        if !mount_choices.is_empty() {
            info!("Mount points found!");
            break;
        }

        if i < 14 {
            debug!("No mount point found, waiting 2s...");
            tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;
        }
    }

    if mount_choices.is_empty() {
        error!("No external disk (USB key) detected with UUID {}. Please make sure it is properly mounted.", uuid);
        return Ok(());
    }

    let labels: Vec<&str> = mount_choices
        .iter()
        .map(|(label, _)| label.as_str())
        .collect();
    let selection = Select::new()
        .with_prompt("Which one is your USB disk?")
        .items(&labels)
        .default(0)
        .interact()?;

    let usb_root = mount_choices[selection].1.clone();

    // 2. Select the destination folder ON the key
    let dest_folder: String = Input::new()
        .with_prompt("Relative destination folder on the key (e.g., backups/my_pc)")
        .default("backups/default".into())
        .interact_text()?;

    // 3. Select source folders to backup (simplified UI)
    let home = directories::BaseDirs::new()
        .map(|d| d.home_dir().to_string_lossy().into_owned())
        .unwrap_or_else(|| "/".into());
    let common_dirs = vec![
        "Documents",
        "Pictures",
        "Desktop",
        "Music",
        "Videos",
        "Projects",
    ];
    let mut available_sources = Vec::new();

    for dir in common_dirs {
        let path = Path::new(&home).join(dir);
        if path.exists() {
            available_sources.push(path.to_string_lossy().to_string());
        }
    }

    let chosen_indices = MultiSelect::new()
        .with_prompt("Which folders do you want to clone automatically? (Space to check)")
        .items(&available_sources)
        .interact()?;

    // 4. Set exclusions
    let mut rules = Vec::new();
    let setup_exclusions = Confirm::new()
        .with_prompt("Do you want to configure exclusions via .gitignore templates (GitHub)?")
        .interact()?;

    // Load default exclusions packaged in the binary
    let default_excludes_str = include_str!("../exclude_list.txt");
    let mut exclusions: Vec<String> = default_excludes_str
        .lines()
        .map(|l: &str| l.trim())
        .filter(|l: &&str| !l.is_empty() && !l.starts_with("//"))
        .map(|l: &str| l.to_string())
        .collect();

    if setup_exclusions {
        let templates_res = tokio::task::spawn_blocking(fetch_gitignore_templates).await;

        if let Ok(Ok(templates)) = templates_res {
            let template_names: Vec<_> = templates
                .iter()
                .map(|(n, _): &(String, String)| n.as_str())
                .collect();

            loop {
                let selection = FuzzySelect::new()
                    .with_prompt("Select a .gitignore template (Esc/Empty to finish)")
                    .items(&template_names)
                    .interact_opt()?;

                if let Some(idx) = selection {
                    info!("Downloading template {}...", templates[idx].0);
                    let url = templates[idx].1.clone();
                    let download_res =
                        tokio::task::spawn_blocking(move || download_gitignore(&url)).await;

                    match download_res {
                        Ok(Ok(mut patterns)) => {
                            info!(
                                "{} patterns added from {}",
                                patterns.len(),
                                templates[idx].0
                            );
                            exclusions.append(&mut patterns);
                        }
                        _ => error!("Error during download."),
                    }
                    if !Confirm::new()
                        .with_prompt("Add another template?")
                        .interact()?
                    {
                        break;
                    }
                } else {
                    break;
                }
            }
        } else {
            warn!("Unable to fetch templates from GitHub. Falling back to manual entry.");
        }

        println!("\nAccepted .gitignore syntax (e.g., node_modules/, *.log, temp/**). Leave empty to finish.");
        loop {
            let pattern: String = Input::new()
                .with_prompt("Custom keyword or pattern (.gitignore style)")
                .allow_empty(true)
                .interact_text()?;

            if pattern.is_empty() {
                break;
            }
            exclusions.push(pattern);
        }
    }

    let delete_missing = Confirm::new()
        .with_prompt("Do you want to delete files on the key if they are deleted from the source (exact mirror)?")
        .default(true)
        .interact()?;

    let incremental = Confirm::new()
        .with_prompt("Enable incremental snapshots (versioning)?")
        .default(false)
        .interact()?;

    let snapshot_retention = if incremental {
        let keep: String = Input::new()
            .with_prompt("How many snapshots to keep (0 = keep all)")
            .default("10".into())
            .interact_text()?;
        keep.trim().parse::<usize>().ok().filter(|n| *n > 0)
    } else {
        None
    };

    // Windows has no unmount backend: asking would promise something the
    // post-backup step cannot do.
    let unmount_after = if crate::device::UNMOUNT_SUPPORTED {
        Confirm::new()
            .with_prompt("Automatically unmount the key after backup?")
            .default(true)
            .interact()?
    } else {
        false
    };

    // The flush policy is a speed/safety trade the user can only make if we
    // ask: a key that is never pulled mid-run does not need any fsync, while a
    // cheap stick is better served by the default whole-tree flush.
    let options = durability_options();
    let labels: Vec<&str> = options.iter().map(|(label, _)| *label).collect();
    let chosen = Select::new()
        .with_prompt("When should written data be forced to the key (durability)?")
        .items(&labels)
        .default(0)
        .interact()?;
    let durability = options[chosen].1;

    let post_script: String = Input::new()
        .with_prompt("Optional post-backup shell command (leave empty for none)")
        .allow_empty(true)
        .interact_text()?;

    let post_backup_script = if post_script.is_empty() {
        None
    } else {
        Some(post_script)
    };

    if chosen_indices.is_empty() {
        warn!("No source folder selected: the device will have no backup rules.");
    }
    let chosen_sources: Vec<String> = chosen_indices
        .iter()
        .map(|&idx| available_sources[idx].clone())
        .collect();
    let destinations = rule_destinations(&dest_folder, &chosen_sources);
    for (source, destination) in chosen_sources.into_iter().zip(destinations) {
        rules.push(BackupRule {
            source_path: source,
            destination_path: destination,
            exclude: exclusions.clone(),
            delete_missing,
            incremental,
            snapshot_retention,
            post_backup_script: post_backup_script.clone(),
            unmount_after,
            durability,
        });
    }

    let mut new_device = DeviceConfig {
        name: name.clone(),
        vendor_id: vid,
        product_id: pid,
        uuid: Some(uuid.to_string()),
        signature: None,
        action: DeviceAction::Whitelist,
        backup_rules: rules,
    };

    // Sign the configuration with the local secret key
    let config_main = crate::storage::load_config();
    crate::storage::sign_config(&mut new_device, &config_main.secret_key);

    crate::storage::save_device_config(&usb_root, &new_device)?;
    println!(
        "\n✅ Configuration registered locally on the key ({:?})!",
        usb_root.join(".usbackup.toml")
    );

    Ok(())
}

/// The durability choices offered, with the platform-appropriate set:
/// `Volume` is a `syncfs` and only exists on Linux.
fn durability_options() -> Vec<(&'static str, crate::sync::Durability)> {
    use crate::sync::Durability;

    let mut options = vec![(
        "After the run, in parallel (recommended)",
        Durability::BatchedFinal,
    )];
    if cfg!(target_os = "linux") {
        options.push((
            "Once per volume with syncfs (fastest on a key holding only backups)",
            Durability::Volume,
        ));
    }
    options.push((
        "After every file (slow, for fragile media)",
        Durability::PerFile,
    ));
    options.push((
        "Never (fastest, loses the tail if the key is pulled mid-run)",
        Durability::None,
    ));
    options
}

/// Destination folder for each selected source.
///
/// A single source keeps the user's folder as-is. With several sources each one
/// gets its own subdirectory: rules share the same `delete_missing` setting, so
/// a shared destination would let one rule prune another rule's files (and
/// incremental rules would share one snapshot manifest).
fn rule_destinations(base: &str, sources: &[String]) -> Vec<String> {
    if sources.len() <= 1 {
        return sources.iter().map(|_| base.to_string()).collect();
    }
    let mut used = std::collections::HashSet::new();
    sources
        .iter()
        .map(|source| {
            let raw = Path::new(source)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "backup".to_string());
            let base_name = sanitize_component(&raw);
            let mut name = base_name.clone();
            let mut n = 1;
            while !used.insert(name.clone()) {
                n += 1;
                name = format!("{}-{}", base_name, n);
            }
            join_dest(base, &name)
        })
        .collect()
}

/// Keep a source folder name safe as a single path component.
fn sanitize_component(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('.').to_string();
    if cleaned.is_empty() {
        "backup".to_string()
    } else {
        cleaned
    }
}

fn join_dest(base: &str, name: &str) -> String {
    let base = base.trim_end_matches('/');
    if base.is_empty() {
        name.to_string()
    } else {
        format!("{}/{}", base, name)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn durability_choices_are_offered_in_speed_order() {
        let options = super::durability_options();
        // The recommended default is first, so an Enter keeps the safe choice.
        assert_eq!(options[0].1, crate::sync::Durability::BatchedFinal);
        // Every option is distinct: the select index maps back to one mode.
        let mut modes: Vec<_> = options.iter().map(|(_, m)| *m).collect();
        modes.sort_by_key(|m| format!("{m:?}"));
        modes.dedup();
        assert_eq!(modes.len(), options.len());
        // syncfs exists on Linux only, so the choice must follow the platform.
        assert_eq!(
            options
                .iter()
                .any(|(_, m)| *m == crate::sync::Durability::Volume),
            cfg!(target_os = "linux")
        );
    }

    use super::*;

    fn sources(paths: &[&str]) -> Vec<String> {
        paths.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn single_source_keeps_the_base_destination() {
        assert_eq!(
            rule_destinations("backups/my_pc", &sources(&["/home/u/Documents"])),
            vec!["backups/my_pc"]
        );
    }

    #[test]
    fn several_sources_get_distinct_subdirectories() {
        let got = rule_destinations(
            "backups/my_pc",
            &sources(&["/home/u/Documents", "/home/u/Pictures"]),
        );
        assert_eq!(
            got,
            vec!["backups/my_pc/Documents", "backups/my_pc/Pictures"]
        );
    }

    #[test]
    fn duplicate_source_names_get_a_suffix() {
        let got = rule_destinations("b", &sources(&["/a/docs", "/b/docs"]));
        assert_eq!(got, vec!["b/docs", "b/docs-2"]);
    }

    #[test]
    fn unsafe_source_names_are_sanitized() {
        let got = rule_destinations("b", &sources(&["/x/a b", "/x/..", "/"]));
        assert_eq!(got[0], "b/a_b");
        assert_eq!(got[1], "b/backup");
        assert_eq!(got[2], "b/backup-2");
    }

    #[test]
    fn trailing_slashes_on_the_base_are_ignored() {
        assert_eq!(
            rule_destinations("backups/", &sources(&["/a/Docs", "/b/Pics"])),
            vec!["backups/Docs", "backups/Pics"]
        );
    }
}
