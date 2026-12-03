use parking_lot::{Mutex, RwLock};

/// State owned by a single extension inside [`ExtStore`].
pub trait ExtState: Clone + Send + Sync + 'static {
    /// Restores `self` to `seeded` while keeping monotonic ID sequences and any state preserved
    /// across reset.
    fn restore_from(&mut self, seeded: &Self);
}

struct Rollback<'a, S: Clone> {
    guard: parking_lot::RwLockWriteGuard<'a, S>,
    backup: Option<S>,
}

impl<S: Clone> Drop for Rollback<'_, S> {
    fn drop(&mut self) {
        if let Some(backup) = self.backup.take() {
            *self.guard = backup;
        }
    }
}

/// Isolated in-memory state store for an extension, with atomic rollback on error or panic and
/// post-seed snapshot/reset semantics.
pub struct ExtStore<S: ExtState> {
    state: RwLock<S>,
    snapshot: Mutex<S>,
}

impl<S: ExtState> ExtStore<S> {
    #[must_use]
    pub fn new(initial: S) -> ExtStore<S> {
        let snapshot = initial.clone();
        ExtStore {
            state: RwLock::new(initial),
            snapshot: Mutex::new(snapshot),
        }
    }

    /// Runs `f` under a shared read lock. Never hold the closure across `.await`.
    ///
    /// # Errors
    ///
    /// Returns whatever `f` returns.
    pub fn view<R, E>(&self, f: impl FnOnce(&S) -> Result<R, E>) -> Result<R, E> {
        f(&self.state.read())
    }

    /// Runs `f` under an exclusive write lock. If `f` returns `Err` or panics, state rolls back
    /// to its exact pre-call value.
    ///
    /// # Errors
    ///
    /// Returns whatever `f` returns.
    pub fn update<R, E>(&self, f: impl FnOnce(&mut S) -> Result<R, E>) -> Result<R, E> {
        let guard = self.state.write();
        let backup = guard.clone();
        let mut rollback = Rollback {
            guard,
            backup: Some(backup),
        };
        let result = f(&mut rollback.guard)?;
        rollback.backup = None;
        Ok(result)
    }

    /// Replaces the live state with `seeded` and records it as the reset snapshot.
    pub fn replace_and_snapshot(&self, seeded: S) {
        let snap = seeded.clone();
        *self.state.write() = seeded;
        *self.snapshot.lock() = snap;
    }

    /// Restores live state to the snapshot via [`ExtState::restore_from`].
    pub fn reset(&self) {
        let snap = self.snapshot.lock().clone();
        self.state.write().restore_from(&snap);
    }
}
