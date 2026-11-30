pub mod backup;
pub mod github;
pub mod restore;
pub mod verify;
pub mod wizard;

pub use backup::trigger_backup_by_uuid;
pub use restore::restore_device;
pub use verify::verify_device;
pub use wizard::run_wizard;

/// Mount the partition with `uuid` (if needed) and return where it is mounted.
///
/// Shared by `verify` and `restore`: both need the key's filesystem before they
/// can do anything, and neither may assume the daemon mounted it.
pub async fn resolve_mount(uuid: &str) -> Option<std::path::PathBuf> {
    let part = crate::device::find_partition_by_uuid(uuid, None, None)?;
    if crate::device::mount_point_of(&part.devnode).is_none() {
        crate::device::mount_partition(&part.devnode).await;
    }
    crate::device::mount_point_of(&part.devnode)
}
