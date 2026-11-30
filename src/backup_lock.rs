//! Per-device serialization of backup runs.
//!
//! Two triggers for the same key (a repeated udev event, a manual backup
//! while the daemon runs) would otherwise write and prune the same
//! destination concurrently. The lock is keyed by UUID, falling back to the
//! device name, so distinct keys still run in parallel.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use tokio::sync::{Mutex, OwnedMutexGuard};

type Locks = Mutex<HashMap<String, Arc<Mutex<()>>>>;

fn locks() -> &'static Locks {
    static LOCKS: OnceLock<Locks> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Wait until no other backup holds `key`, then hold it until the returned
/// guard is dropped.
pub async fn lock(key: &str) -> OwnedMutexGuard<()> {
    let device = {
        let mut map = locks().lock().await;
        map.entry(key.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    };
    device.lock_owned().await
}

#[cfg(test)]
mod tests {
    use super::lock;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    static ACTIVE: AtomicUsize = AtomicUsize::new(0);

    async fn run(key: &'static str) {
        let _guard = lock(key).await;
        let active = ACTIVE.fetch_add(1, Ordering::SeqCst) + 1;
        assert_eq!(active, 1, "two backups held the same device lock");
        tokio::time::sleep(Duration::from_millis(5)).await;
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }

    #[tokio::test]
    async fn same_device_runs_are_serialized() {
        let mut handles = Vec::new();
        for _ in 0..4 {
            handles.push(tokio::spawn(run("same-device")));
        }
        for handle in handles {
            handle.await.unwrap();
        }
        assert_eq!(ACTIVE.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn different_devices_do_not_block_each_other() {
        let a = lock("device-a").await;
        let b = tokio::time::timeout(Duration::from_secs(1), lock("device-b"))
            .await
            .expect("a different key must not wait for device-a");
        drop((a, b));
    }
}
