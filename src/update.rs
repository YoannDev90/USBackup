//! `--update`: replace this binary with the latest published release.
//!
//! `install.sh` does the same job with curl and shasum, for a machine that has
//! no `usbackup` yet. This is the path for the machine that already has one:
//! it asks GitHub for the latest release, downloads the asset for this
//! platform, checks it against the release's `SHA256SUMS`, and swaps the
//! running binary in place.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::Path;

const REPO: &str = "YoannDev90/USBackup";
const USER_AGENT: &str = "USBackup-updater";
/// Release assets are a few megabytes; the 10 MiB ureq default is too close
/// for comfort on a debug build.
const MAX_DOWNLOAD: u64 = 64 * 1024 * 1024;

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
}

/// The asset built for the running platform, mirroring `install.sh`.
pub fn asset_name() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Some("usbackup-linux-amd64"),
        ("linux", "aarch64") => Some("usbackup-linux-arm64"),
        ("macos", _) => Some("usbackup-macos-universal"),
        ("windows", "x86_64") => Some("usbackup-windows-x64.exe"),
        ("windows", "aarch64") => Some("usbackup-windows-arm64.exe"),
        _ => None,
    }
}

/// The package manager that owns this install, if any.
///
/// Replacing the file behind Homebrew's or winget's back leaves them with a
/// checksum they cannot match, and the next `upgrade` overwrites the update
/// anyway. Naming the right command is friendlier than a half-broken install.
fn package_manager(exe: &Path) -> Option<(&'static str, &'static str)> {
    // Windows paths reach us with backslashes; one separator keeps the checks
    // readable.
    let path = exe.to_string_lossy().replace('\\', "/");
    if path.contains("/Cellar/") {
        // macOS (/opt/homebrew, /usr/local) and Linuxbrew all install there.
        Some(("Homebrew", "brew upgrade usbackup"))
    } else if path.contains("/WinGet/Packages/") {
        Some(("winget", "winget upgrade YoannDev90.USBackup"))
    } else {
        None
    }
}

pub fn run(force: bool) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let exe = std::env::current_exe()?;
    if let Some((manager, command)) = package_manager(&exe) {
        return Err(format!(
            "this copy is installed by {manager} ({}); update it with `{command}`",
            exe.display()
        )
        .into());
    }

    let asset = asset_name().ok_or_else(|| {
        format!(
            "no release asset for {} {}",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })?;

    let release_url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let body = http_get_text(&release_url)?;
    let release: Release = serde_json::from_str(&body)?;

    let current = env!("CARGO_PKG_VERSION");
    let latest = release.tag_name.trim_start_matches('v');
    if latest == current && !force {
        println!("USBackup {current} is the latest release.");
        println!("Re-run with --force to reinstall it anyway.");
        return Ok(());
    }
    println!("→ Updating USBackup {current} → {latest} ({asset})");

    let url = release
        .assets
        .iter()
        .find(|a| a.name == asset)
        .map(|a| a.browser_download_url.clone())
        .ok_or_else(|| format!("release {latest} has no asset named {asset}"))?;

    let bytes = http_get_bytes(&url)?;
    let sums_url = url
        .rsplit_once('/')
        .map(|(base, _)| format!("{base}/SHA256SUMS"))
        .ok_or("malformed asset URL")?;
    let sums = http_get_text(&sums_url)?;
    let expected = parse_checksum(&sums, asset)
        .ok_or_else(|| format!("SHA256SUMS has no entry for {asset}"))?;
    let actual = hex::encode(Sha256::digest(&bytes));
    if actual != expected {
        return Err(
            format!("checksum mismatch for {asset}: expected {expected}, got {actual}").into(),
        );
    }
    println!("  ✓ checksum {actual}");

    replace_binary(&exe, &bytes)?;
    println!("  ✓ installed {}", exe.display());

    // The service keeps the binary it started with, so a running agent has to
    // be restarted to pick up the new one. Do it when it is running, and say
    // what to do when it is not: an update that silently leaves the old build
    // running is the worst of both.
    match crate::service::restart_if_active() {
        Ok(Some(command)) => println!("  ✓ agent restarted ({command})"),
        Ok(None) => {
            println!();
            println!("No background service is running. Start the agent to use this build:");
            println!("  usbackup");
        }
        Err(e) => {
            println!();
            println!("The agent is running and could not be restarted: {e}");
            println!("Restart it by hand:");
            println!("  {}", crate::service::RESTART_HINT);
        }
    }
    Ok(())
}

/// Write `bytes` next to the running executable, then swap it in.
///
/// The old binary is moved aside first, so a failed install leaves a working
/// `usbackup` behind. On Windows the running executable cannot be deleted, but
/// it can be renamed: the leftover `.old` file is replaced by the next update.
fn replace_binary(
    exe: &Path,
    bytes: &[u8],
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let dir = exe
        .parent()
        .ok_or("the binary path has no parent directory")?;
    let name = exe
        .file_name()
        .ok_or("the binary path has no file name")?
        .to_string_lossy()
        .into_owned();
    let tmp = dir.join(format!(".{name}.update"));
    let old = dir.join(format!(".{name}.old"));

    fs::write(&tmp, bytes)
        .map_err(|e| format!("cannot write {}: {e} (re-run with sudo?)", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755))?;
    }

    let _ = fs::remove_file(&old);
    fs::rename(exe, &old)
        .map_err(|e| format!("cannot move the current binary aside: {e} (re-run with sudo?)"))?;
    if let Err(e) = fs::rename(&tmp, exe) {
        let _ = fs::rename(&old, exe);
        let _ = fs::remove_file(&tmp);
        return Err(format!("cannot install the new binary: {e}").into());
    }
    let _ = fs::remove_file(&old);
    Ok(())
}

fn http_get_text(url: &str) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    let mut response = ureq::get(url)
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/vnd.github+json")
        .call()?;
    Ok(response.body_mut().read_to_string()?)
}

fn http_get_bytes(url: &str) -> Result<Vec<u8>, Box<dyn std::error::Error + Send + Sync>> {
    let mut response = ureq::get(url).header("User-Agent", USER_AGENT).call()?;
    Ok(response
        .body_mut()
        .with_config()
        .limit(MAX_DOWNLOAD)
        .read_to_vec()?)
}

/// The hash `SHA256SUMS` records for `asset`. The file lists `<hash>  <name>`,
/// and `sha256sum -b` writes a `*` before the name.
fn parse_checksum(sums: &str, asset: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let hash = fields.next()?;
        let name = fields.next()?.trim_start_matches('*');
        (name == asset).then(|| hash.to_lowercase())
    })
}

#[cfg(test)]
mod tests {
    use super::{asset_name, package_manager, parse_checksum};
    use std::path::Path;

    #[test]
    fn picks_the_hash_of_our_asset() {
        let sums = "\
aaaa  usbackup-linux-amd64
bbbb *usbackup-linux-arm64
cccc  usbackup-macos-universal";
        assert_eq!(
            parse_checksum(sums, "usbackup-linux-amd64").as_deref(),
            Some("aaaa")
        );
        assert_eq!(
            parse_checksum(sums, "usbackup-linux-arm64").as_deref(),
            Some("bbbb")
        );
        assert_eq!(parse_checksum(sums, "usbackup-windows-x64.exe"), None);
    }

    #[test]
    fn a_package_managed_install_is_left_to_its_package_manager() {
        // macOS Homebrew, Linuxbrew, winget, then the plain cases.
        for managed in [
            "/opt/homebrew/Cellar/usbackup/2.2.0/bin/usbackup",
            "/usr/local/Cellar/usbackup/2.2.0/bin/usbackup",
            "/home/linuxbrew/.linuxbrew/Cellar/usbackup/2.2.0/bin/usbackup",
            "C:\\Users\\me\\AppData\\Local\\Microsoft\\WinGet\\Packages\\YoannDev90.USBackup_x\\usbackup.exe",
        ] {
            assert!(
                package_manager(Path::new(managed)).is_some(),
                "{managed} is owned by a package manager"
            );
        }
        for own in [
            "/usr/local/bin/usbackup",
            "/home/me/.local/bin/usbackup",
            "C:\\Users\\me\\bin\\usbackup.exe",
        ] {
            assert_eq!(
                package_manager(Path::new(own)),
                None,
                "{own} is ours to replace"
            );
        }
    }

    #[test]
    fn a_platform_asset_exists() {
        assert!(
            asset_name().is_some(),
            "supported build targets have an asset"
        );
    }
}
