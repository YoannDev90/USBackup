//! Task Scheduler backend (plan_windows.md §7): a logon-triggered task
//! running in the interactive user session, so toast notifications and
//! %APPDATA% access keep working (unlike a Session 0 Windows service).
use log::info;

/// What the user would type to restart the agent by hand.
pub const RESTART_HINT: &str = "schtasks /End /TN USBackup && schtasks /Run /TN USBackup";

pub fn install() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let exe_path = std::env::current_exe()?;
    let exe = exe_path
        .display()
        .to_string()
        .replace('&', "&amp;")
        .replace('<', "&lt;");
    let xml = include_str!("../../usbackup.xml").replace("%EXE_PATH%", &exe);

    // schtasks /XML reads the task definition from a file.
    let xml_path = std::env::temp_dir().join("usbackup-task.xml");
    std::fs::write(&xml_path, &xml)?;

    let out = std::process::Command::new("schtasks")
        .args(["/Create", "/TN", "USBackup", "/XML"])
        .arg(&xml_path)
        .arg("/F")
        .output()?;

    let _ = std::fs::remove_file(&xml_path);

    if out.status.success() {
        info!("Task Scheduler task 'USBackup' installed");
        println!("Service installed. It starts automatically at logon.");
        println!("Start it now with: schtasks /Run /TN USBackup");
        println!("Remove it with:    schtasks /Delete /TN USBackup /F");
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        Err(format!("schtasks failed: {}", stderr.trim()).into())
    }
}

/// Restart the scheduled task when it exists, so the binary that `--update`
/// just replaced takes over. `Ok(None)` means the task was never installed.
pub fn restart_if_active() -> Result<Option<String>, String> {
    match std::process::Command::new("schtasks")
        .args(["/Query", "/TN", "USBackup"])
        .output()
    {
        Ok(out) if out.status.success() => {}
        _ => return Ok(None),
    }
    // `schtasks` prints the task state in the system language, so ask it to
    // stop the task rather than parse "Running": /End on a stopped task just
    // fails, and the /Run below decides the outcome.
    let _ = std::process::Command::new("schtasks")
        .args(["/End", "/TN", "USBackup"])
        .output();
    let run = std::process::Command::new("schtasks")
        .args(["/Run", "/TN", "USBackup"])
        .output()
        .map_err(|e| e.to_string())?;
    if run.status.success() {
        Ok(Some(RESTART_HINT.to_string()))
    } else {
        Err(String::from_utf8_lossy(&run.stderr).trim().to_string())
    }
}
