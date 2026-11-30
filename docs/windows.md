# Windows

Native support: WMI discovery, auto-mount handled by the OS itself, Task
Scheduler background agent. Releases ship x64 and arm64 `.exe`.

## Requirements

- **Nothing to install** — the sync engine is built in, and Windows mounts
  removable drives by itself, so there is no `udisksctl` equivalent either.

## Install

```powershell
irm https://raw.githubusercontent.com/YoannDev90/USBackup/master/install.ps1 | iex
```

The script resolves the latest release, verifies its SHA256 checksum,
installs the binary to `%LOCALAPPDATA%\Programs\USBackup`, and offers to
register the scheduled task — the same flow as `install.sh`. Saved to
disk it also accepts `-Prefix`, `-Version`, `-NoService` and `-Force`.

## Background service (Task Scheduler, runs at logon)

```powershell
USBackup.exe --install-service
schtasks /Run /TN USBackup
```

The task runs in your interactive session (not Session 0), so toast
notifications and `%APPDATA%` access keep working.

## Behaviour & quirks

- **Discovery & mounting** — devices come from WMI (`Win32_DiskDrive`
  joined to `Win32_LogicalDisk` by volume serial); Windows mounts
  removable drives itself, so there is no `udisksctl` step.
- **Incremental snapshots** — supported on NTFS (same-volume hard links). If
  the key is formatted exFAT/FAT32 there are no hard links: an unchanged file
  is not written again, the snapshot's index points at the snapshot that owns
  the bytes. Nothing is lost, but reading such a snapshot goes through
  `usbackup restore` rather than the file explorer alone.
- **Verify / restore** — `usbackup verify` and `usbackup restore` work
  offline against a mounted key and only read it; restore writes to a local
  folder, never to the key.
- **SmartScreen** — release `.exe` files are not code-signed yet;
  SmartScreen may prompt on first launch ("More info" → "Run anyway").

## File locations

| What | Path |
| :-- | :-- |
| Local config (secret key + whitelists) | `%APPDATA%\usbackup\USBackup\config\backup_config.toml` |
| Pending device queue | `%APPDATA%\usbackup\USBackup\config\pending_devices.toml` |
| Per-device backup logs | `%APPDATA%\usbackup\USBackup\data\logs\<name>.log` |
| Scheduled task | Task Scheduler task `USBackup` (`schtasks /Query /TN USBackup`) |
