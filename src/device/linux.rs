use super::UsbPartition;
use log::{debug, error, info};
use std::fs;
use std::path::Path;
use tokio::process::Command as TokioCommand;

fn parse_hex_u16(s: &str) -> Option<u16> {
    u16::from_str_radix(s.trim(), 16).ok()
}

/// Extract VID/PID for a partition: prefer ID_VENDOR_ID/ID_MODEL_ID
/// properties, fall back to walking up to the USB parent device's
/// idVendor/idProduct sysfs attributes.
fn usb_ids_for_partition(device: &udev::Device) -> (Option<u16>, Option<u16>) {
    let vid = device
        .property_value("ID_VENDOR_ID")
        .and_then(|v| parse_hex_u16(&v.to_string_lossy()));
    let pid = device
        .property_value("ID_MODEL_ID")
        .and_then(|v| parse_hex_u16(&v.to_string_lossy()));
    if vid.is_some() && pid.is_some() {
        return (vid, pid);
    }

    let mut current = device.parent();
    while let Some(parent) = current {
        if let Some(v) = parent.attribute_value("idVendor") {
            let vid = parse_hex_u16(&v.to_string_lossy());
            let pid = parent
                .attribute_value("idProduct")
                .and_then(|p| parse_hex_u16(&p.to_string_lossy()));
            return (vid, pid);
        }
        current = parent.parent();
    }
    (None, None)
}

pub fn find_usb_partitions() -> Vec<UsbPartition> {
    let mut partitions = Vec::new();
    let mut enumerator = match udev::Enumerator::new() {
        Ok(e) => e,
        Err(_) => return partitions,
    };

    let _ = enumerator.match_subsystem("block");
    let _ = enumerator.match_property("DEVTYPE", "partition");

    if let Ok(devices) = enumerator.scan_devices() {
        for device in devices {
            let mut current = Some(device.clone());
            let mut is_usb = false;
            while let Some(parent) = current {
                if let Some(bus) = parent.property_value("ID_BUS") {
                    if bus == "usb" {
                        is_usb = true;
                        break;
                    }
                }
                current = parent.parent();
            }

            if !is_usb {
                continue;
            }
            if let Some(devnode) = device.devnode() {
                let (vendor_id, product_id) = usb_ids_for_partition(&device);
                let uuid = device
                    .property_value("ID_FS_UUID")
                    .map(|v| v.to_string_lossy().to_string());
                let part = UsbPartition {
                    devnode: devnode.to_string_lossy().to_string(),
                    uuid,
                    vendor_id,
                    product_id,
                };
                debug!(
                    "udev: {} bus=usb uuid={:?} id_vendor={:04x?} id_model={:04x?} fs_type={:?}",
                    part.devnode,
                    part.uuid,
                    part.vendor_id,
                    part.product_id,
                    device
                        .property_value("ID_FS_TYPE")
                        .map(|v| v.to_string_lossy().to_string())
                );
                partitions.push(part);
            }
        }
    }
    partitions
}

pub async fn mount_partition(part: &str) -> bool {
    let output = TokioCommand::new("udisksctl")
        .arg("mount")
        .arg("-b")
        .arg(part)
        .output()
        .await;

    match output {
        Ok(out) if out.status.success() => {
            debug!("Successfully mounted partition {}", part);
            true
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            // Log at debug when already mounted: frequent and normal
            if stderr.contains("already mounted") {
                debug!("Partition {} is already mounted.", part);
                true
            } else {
                debug!("udisksctl mount failed for {}: {}", part, stderr);
                false
            }
        }
        Err(e) => {
            debug!("Failed to execute udisksctl: {}", e);
            false
        }
    }
}

/// Decode the octal escapes `/proc/self/mounts` uses for space, tab, newline
/// and backslash (`\040`, `\011`, `\012`, `\134`). Without this, unmount fails
/// for volume labels containing a space.
fn unescape_mount_path(field: &str) -> String {
    let mut out = String::with_capacity(field.len());
    let mut chars = field.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut digits = String::new();
        while digits.len() < 3 {
            match chars.peek() {
                Some(d) if d.is_digit(8) => {
                    digits.push(*d);
                    chars.next();
                }
                _ => break,
            }
        }
        if digits.len() == 3 {
            if let Some(decoded) = u32::from_str_radix(&digits, 8)
                .ok()
                .and_then(char::from_u32)
            {
                out.push(decoded);
                continue;
            }
        }
        out.push('\\');
        out.push_str(&digits);
    }
    out
}

/// Resolve the block device node backing a mount point by parsing /proc/self/mounts.
/// `udisksctl unmount -b` expects a device node (e.g. /dev/sdb1), not a mount point.
pub fn find_devnode_for_mount(mount_point: &Path) -> Option<String> {
    let mounts = fs::read_to_string("/proc/self/mounts").ok()?;
    let target = mount_point.to_string_lossy();
    for line in mounts.lines() {
        let mut parts = line.split_whitespace();
        let devnode = parts.next()?;
        let mount = unescape_mount_path(parts.next()?);
        if mount == target {
            return Some(devnode.to_string());
        }
    }
    None
}

/// Unmount a device given its mount point. Resolves the real block device
/// first because `udisksctl unmount -b` takes a device node, not a path.
pub async fn unmount_by_mount_point(mount_point: &Path) -> bool {
    let devnode = match find_devnode_for_mount(mount_point) {
        Some(d) => d,
        None => {
            error!(
                "Unable to resolve a block device for mount point {:?}",
                mount_point
            );
            return false;
        }
    };

    let output = TokioCommand::new("udisksctl")
        .arg("unmount")
        .arg("-b")
        .arg(&devnode)
        .output()
        .await;

    match output {
        Ok(out) if out.status.success() => {
            info!("Successfully unmounted {}", devnode);
            true
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            if stderr.contains("not mounted") {
                debug!("{} is already unmounted.", devnode);
                true
            } else {
                error!("udisksctl unmount failed for {}: {}", devnode, stderr);
                false
            }
        }
        Err(e) => {
            error!("Failed to execute udisksctl unmount for {}: {}", devnode, e);
            false
        }
    }
}

/// Whether a mount point hosts removable media. Linux desktops mount
/// USB volumes under /media or /run/media.
pub fn is_removable_mount(mount_point: &str) -> bool {
    mount_point.starts_with("/run/media/") || mount_point.starts_with("/media/")
}

/// Device node for a disk name. sysinfo reports the *spec* of
/// `/proc/self/mounts`, which is already `/dev/sda1`; udev hands out
/// `/dev/sda1` too. Both forms are accepted, so the prefix is added only when
/// it is missing.
pub fn to_devnode(name: &str) -> String {
    if name.starts_with("/dev/") {
        name.to_string()
    } else {
        format!("/dev/{}", name)
    }
}

/// Where `devnode` is mounted, read straight from `/proc/self/mounts`.
///
/// This is the authority on Linux: it holds the device that was actually
/// mounted, whatever sysinfo decides to keep in its disk list.
pub fn native_mount_point(devnode: &str) -> Option<std::path::PathBuf> {
    let mounts = fs::read_to_string("/proc/self/mounts").ok()?;
    parse_mount_point(&mounts, devnode)
}

fn parse_mount_point(mounts: &str, devnode: &str) -> Option<std::path::PathBuf> {
    mounts.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let spec = fields.next()?;
        let mount = unescape_mount_path(fields.next()?);
        (spec == devnode).then(|| std::path::PathBuf::from(mount))
    })
}

#[cfg(test)]
mod tests {
    use super::{parse_mount_point, to_devnode, unescape_mount_path};

    #[test]
    fn devnode_prefix_is_added_once() {
        assert_eq!(to_devnode("/dev/sda1"), "/dev/sda1");
        assert_eq!(to_devnode("sda1"), "/dev/sda1");
    }

    #[test]
    fn finds_the_mount_of_a_device() {
        let mounts = "\
overlay / overlay rw,relatime 0 0
/dev/sda1 /run/media/u/MY\\040KEY vfat rw,nosuid 0 0
/dev/sdb1 /media/u/other exfat rw 0 0";
        assert_eq!(
            parse_mount_point(mounts, "/dev/sda1"),
            Some(std::path::PathBuf::from("/run/media/u/MY KEY"))
        );
        assert_eq!(
            parse_mount_point(mounts, "/dev/sdb1"),
            Some(std::path::PathBuf::from("/media/u/other"))
        );
        assert_eq!(parse_mount_point(mounts, "/dev/sdz1"), None);
    }

    #[test]
    fn decodes_kernel_octal_escapes() {
        assert_eq!(
            unescape_mount_path(r"/run/media/u/MY\040KEY"),
            "/run/media/u/MY KEY"
        );
        assert_eq!(unescape_mount_path(r"/a\011b\012c\134d"), "/a\tb\nc\\d");
    }

    #[test]
    fn leaves_other_paths_untouched() {
        assert_eq!(unescape_mount_path("/run/media/u/Clé"), "/run/media/u/Clé");
        assert_eq!(unescape_mount_path(r"/a\q"), r"/a\q");
        assert_eq!(unescape_mount_path("/a\\"), "/a\\");
    }
}
