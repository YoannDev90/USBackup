//! Cross-platform device layer.
//!
//! One backend per supported OS, selected at compile time:
//! `linux.rs` (udev + udisksctl), `macos.rs` (diskutil), `windows.rs`
//! (WMI). Any other target fails to compile instead of silently
//! falling back to a non-functional backend.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::*;
#[cfg(target_os = "macos")]
pub use macos::*;
#[cfg(target_os = "windows")]
pub use windows::*;

/// Where the partition `devnode` (`/dev/sdb1`, `\\?\Volume{...}`) is
/// mounted, if anywhere. System and home mounts are ignored so a lookup can
/// never resolve to the running system's root partition.
pub fn mount_point_of(devnode: &str) -> Option<std::path::PathBuf> {
    if let Some(mount) = native_mount_point(devnode) {
        return Some(mount);
    }
    let want = to_devnode(devnode);
    let disks = sysinfo::Disks::new_with_refreshed_list();
    disks
        .iter()
        .find(|d| {
            let mount = d.mount_point().to_string_lossy();
            if mount == "/"
                || mount.starts_with("/boot")
                || mount.starts_with("/home")
                || mount.starts_with("/run/user")
            {
                return false;
            }
            to_devnode(&d.name().to_string_lossy()) == want
        })
        .map(|d| d.mount_point().to_path_buf())
}

/// Whether one of `parts` belongs to the USB device `vid:pid`.
///
/// The hotplug stream reports every USB device — webcams, keyboards, hubs —
/// but only a device that exposes a partition can hold a backup.
pub fn has_partition_for(vid: u16, pid: u16, parts: &[UsbPartition]) -> bool {
    parts
        .iter()
        .any(|p| p.vendor_id == Some(vid) && p.product_id == Some(pid))
}

/// Whether this backend can unmount a volume after a backup.
#[cfg(windows)]
pub const UNMOUNT_SUPPORTED: bool = false;
#[cfg(not(windows))]
pub const UNMOUNT_SUPPORTED: bool = true;

/// A USB block partition with the metadata needed to correlate it to a
/// hotplug event (vendor_id/product_id) and to a backup config (uuid).
#[derive(Debug, Clone)]
pub struct UsbPartition {
    pub devnode: String,
    pub uuid: Option<String>,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
}

/// Return the USB partition matching both a filesystem UUID and, when
/// provided, a vendor/product id pair. Matching on VID/PID avoids
/// picking up another plugged-in key when several are present.
pub fn find_partition_by_uuid(
    uuid: &str,
    vendor_id: Option<u16>,
    product_id: Option<u16>,
) -> Option<UsbPartition> {
    find_usb_partitions()
        .into_iter()
        .find(|part| part.matches(Some(uuid), vendor_id, product_id))
}

impl UsbPartition {
    /// Whether this partition belongs to a configured device.
    ///
    /// `uuid` is the filesystem UUID from the signed config. When it is `None`
    /// (legacy config), the vendor/product ids are required. A missing id on
    /// the partition is treated as unknown, not as a mismatch, when a UUID is
    /// available — udev does not always report it.
    pub fn matches(
        &self,
        uuid: Option<&str>,
        vendor_id: Option<u16>,
        product_id: Option<u16>,
    ) -> bool {
        let ids_match = match (vendor_id, product_id) {
            (Some(v), Some(p)) => {
                self.vendor_id.map_or(true, |pv| pv == v)
                    && self.product_id.map_or(true, |pp| pp == p)
            }
            _ => true,
        };
        match uuid {
            Some(u) => self.uuid.as_deref() == Some(u) && ids_match,
            None => {
                vendor_id.is_some() && self.vendor_id == vendor_id && self.product_id == product_id
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::UsbPartition;

    fn part(uuid: Option<&str>, vid: Option<u16>, pid: Option<u16>) -> UsbPartition {
        UsbPartition {
            devnode: "/dev/sdb1".into(),
            uuid: uuid.map(str::to_string),
            vendor_id: vid,
            product_id: pid,
        }
    }

    #[test]
    fn uuid_match_ignores_unknown_ids() {
        assert!(part(Some("AAAA"), None, None).matches(Some("AAAA"), Some(1), Some(2)));
    }

    #[test]
    fn uuid_match_rejects_another_key() {
        assert!(!part(Some("BBBB"), Some(1), Some(2)).matches(Some("AAAA"), Some(1), Some(2)));
        assert!(!part(Some("AAAA"), Some(9), Some(2)).matches(Some("AAAA"), Some(1), Some(2)));
    }

    #[test]
    fn storage_filter_ignores_non_storage_devices() {
        let parts = vec![part(Some("AAAA"), Some(0x0781), Some(0x55c5))];
        assert!(super::has_partition_for(0x0781, 0x55c5, &parts));
        // A webcam on the same bus exposes no partition.
        assert!(!super::has_partition_for(0x30c9, 0x0069, &parts));
        assert!(!super::has_partition_for(0x0781, 0x55c5, &[]));
    }

    #[test]
    fn legacy_config_falls_back_to_vid_pid() {
        assert!(part(Some("AAAA"), Some(1), Some(2)).matches(None, Some(1), Some(2)));
        assert!(!part(Some("AAAA"), Some(9), Some(2)).matches(None, Some(1), Some(2)));
        assert!(!part(Some("AAAA"), Some(1), Some(2)).matches(None, None, None));
    }
}
