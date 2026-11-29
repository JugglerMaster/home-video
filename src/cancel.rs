// Child-process registry - tracks in-flight yt-dlp/ffmpeg children by job id
// so the `/api/queue/jobs/:id/cancel` endpoint can kill them mid-download.

use std::collections::HashMap;
use std::process::Child;
use std::sync::{Arc, Mutex, OnceLock};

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
