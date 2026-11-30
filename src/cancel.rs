// Child-process registry - tracks in-flight yt-dlp/ffmpeg children by job id
// so the `/api/queue/jobs/:id/cancel` endpoint can kill them mid-download.

use std::collections::HashMap;
use std::process::{Child, ExitStatus};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Handles to in-flight child processes keyed by job id.
struct Store {
    children: Mutex<HashMap<u64, Arc<Mutex<Option<Child>>>>>,
}

fn store() -> &'static Store {
    static STORE: OnceLock<Arc<Store>> = OnceLock::new();
    STORE.get_or_init(|| Arc::new(Store {
        children: Mutex::new(HashMap::new()),
    }))
}

/// Register a child process for a job. The returned handle is owned by the
/// caller; it must be dropped at the end of the call so that `drop()` can
/// remove the entry. Callers must NOT remove the handle themselves - call
/// `drop(job_id)` at the end instead.
pub fn register(job_id: u64, child: Child) -> Arc<Mutex<Option<Child>>> {
    let handle = Arc::new(Mutex::new(Some(child)));
    let mut guard = store().children.lock().unwrap();
    guard.insert(job_id, handle.clone());
    handle
}

/// Drop the child handle from the registry (the job finished or errored).
/// Call this after the pipeline had fully completed (or returned error) -
/// after the call, `kill()` for this job becomes a no-op.
pub fn drop(job_id: u64) {
    store().children.lock().unwrap().remove(&job_id);
}

/// Kill the child registered for a job id. Returns `true` if a live child
/// was found and killed, `false` if there is nothing to kill (already done,
/// already exited, or never registered).
pub fn kill(job_id: u64) -> bool {
    let handle = {
        let guard = store().children.lock().unwrap();
        guard.get(&job_id).cloned()
    };
    let Some(handle) = handle else {
        return false;
    };
    let mut guard = handle.lock().unwrap();
    let Some(child) = guard.as_mut() else {
        return false;
    };
    // ignore the error (the child may have already exited or been killed)
    let _ = child.kill();
    true
}

/// Wait for a registered child without holding its handle for the process's
/// lifetime. `kill()` needs brief access to the same handle; waiting while
/// holding it deadlocks cancellation and blocks the Tokio worker running the
/// cancel endpoint.
pub fn wait_registered(handle: &Arc<Mutex<Option<Child>>>) -> std::io::Result<ExitStatus> {
    loop {
        let status = {
            let mut guard = handle.lock().unwrap();
            let child = guard.as_mut().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "child is no longer registered",
                )
            })?;
            let status = child.try_wait()?;
            if status.is_some() {
                guard.take();
            }
            status
        };
        if let Some(status) = status {
            return Ok(status);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    #[test]
    fn kill_returns_while_conversion_wait_is_in_progress() {
        let job_id = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64;
        let child = Command::new("sleep").arg("5").spawn().expect("spawn sleep");
        let handle = register(job_id, child);

        // Mirror hls(): the worker waits on the registered child while cancel
        // needs to reach the same handle.
        let waiter_handle = handle.clone();
        let (started_tx, started_rx) = mpsc::channel();
        let waiter = thread::spawn(move || {
            started_tx.send(()).unwrap();
            wait_registered(&waiter_handle).unwrap()
        });
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("worker should hold the child handle");

        let (killed_tx, killed_rx) = mpsc::channel();
        let killer = thread::spawn(move || {
            let killed = kill(job_id);
            killed_tx.send(killed).unwrap();
        });
        let killed = killed_rx
            .recv_timeout(Duration::from_millis(500))
            .expect("cancel must not block behind the conversion's child wait");
        assert!(killed, "cancel should report that it killed the child");

        let status = waiter.join().unwrap();
        assert!(
            !status.success(),
            "killed child should not exit successfully"
        );
        killer.join().unwrap();
        drop(job_id);
    }
}
