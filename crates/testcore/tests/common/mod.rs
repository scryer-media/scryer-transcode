//! What the tests that start a worker again share.

use std::fs::File;
use std::path::Path;
use std::time::Duration;

use scryer_transcode_worker::fsx::WORK_DIR;

/// Wait until the worker told to stop has let go of its scratch folder
/// `scratch`. Between two processes the first one's end does that. Here both
/// workers live in the test's process, and the lock goes with the last task
/// that still holds the worker, which can end after its `run` has returned.
///
/// Waits on the lock itself, so the caller drops its own `Arc` of the worker
/// first. `limit` is only a failure bound.
pub async fn scratch_let_go(scratch: &Path, limit: Duration) {
    let lock = File::options().write(true).open(scratch.join(WORK_DIR).join(".lock")).expect("the worker's lock file");
    let (tell, told) = tokio::sync::oneshot::channel();
    // Not on the runtime: a wait that never ends would keep it from closing.
    std::thread::spawn(move || {
        let locked = lock.lock();
        // Free again before the caller hears of it.
        drop(lock);
        let _ = tell.send(locked);
    });
    tokio::time::timeout(limit, told).await.expect("the worker let go of its scratch folder").unwrap().unwrap();
}
