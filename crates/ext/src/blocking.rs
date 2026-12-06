use tokio::runtime::{Handle, RuntimeFlavor};

/// Runs `run`, which may block, on the calling thread while a multi-threaded runtime keeps
/// serving: there it goes through [`tokio::task::block_in_place`], which hands the worker's
/// queued tasks and its turn at the I/O driver to another thread. On a current-thread runtime,
/// or outside a runtime, `run` runs as a plain call.
pub fn off_the_workers<R>(run: impl FnOnce() -> R) -> R {
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(run)
        }
        _ => run(),
    }
}
