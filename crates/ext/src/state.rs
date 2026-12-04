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
    seed_backup: Mutex<Option<(S, S)>>,
}

impl<S: ExtState> ExtStore<S> {
    #[must_use]
    pub fn new(initial: S) -> ExtStore<S> {
        let snapshot = initial.clone();
        ExtStore {
            state: RwLock::new(initial),
            snapshot: Mutex::new(snapshot),
            seed_backup: Mutex::new(None),
        }
    }

    /// Runs `f` under a shared read lock. Never hold the closure across `.await` and never query
    /// [`crate::GitHubCatalog`] inside `f` (lock order is GitHub store -> `ExtStore`).
    ///
    /// # Errors
    ///
    /// Returns whatever `f` returns.
    pub fn view<R, E>(&self, f: impl FnOnce(&S) -> Result<R, E>) -> Result<R, E> {
        f(&self.state.read())
    }

    /// Runs `f` under an exclusive write lock. If `f` returns `Err` or panics, state rolls back
    /// to its exact pre-call value. Never hold the closure across `.await` and never query
    /// [`crate::GitHubCatalog`] inside `f` (lock order is GitHub store -> `ExtStore`).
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

    /// Runs a mutation directly under the exclusive write lock without cloning state for rollback.
    /// Callers returning `Result` must finish all validation before mutating state, and must never
    /// query [`crate::GitHubCatalog`] inside `f` (lock order is GitHub store -> `ExtStore`).
    pub fn update_in_place<R>(&self, f: impl FnOnce(&mut S) -> R) -> R {
        f(&mut self.state.write())
    }

    /// Replaces the live state with `seeded` and records it as the reset snapshot, retaining the
    /// prior state and snapshot until [`ExtStore::commit_seed`] or [`ExtStore::rollback_seed`].
    pub fn replace_and_snapshot(&self, seeded: S) {
        let snap = seeded.clone();
        let mut state = self.state.write();
        let mut snapshot = self.snapshot.lock();
        let prev_state = std::mem::replace(&mut *state, seeded);
        let prev_snapshot = std::mem::replace(&mut *snapshot, snap);
        *self.seed_backup.lock() = Some((prev_state, prev_snapshot));
    }

    /// Drops the pre-seed backup once every service seed has succeeded.
    pub fn commit_seed(&self) {
        *self.seed_backup.lock() = None;
    }

    /// Restores the live state and reset snapshot from before the last
    /// [`ExtStore::replace_and_snapshot`].
    pub fn rollback_seed(&self) {
        let backup = self.seed_backup.lock().take();
        if let Some((prev_state, prev_snapshot)) = backup {
            let mut state = self.state.write();
            let mut snapshot = self.snapshot.lock();
            *state = prev_state;
            *snapshot = prev_snapshot;
        }
    }

    /// Restores live state to the snapshot via [`ExtState::restore_from`].
    pub fn reset(&self) {
        let mut state = self.state.write();
        let snap = self.snapshot.lock();
        state.restore_from(&snap);
    }

    /// Restores live state from the snapshot using `f` atomically under the write lock.
    pub fn reset_with(&self, f: impl FnOnce(&mut S, &S)) {
        let mut state = self.state.write();
        let snap = self.snapshot.lock();
        f(&mut state, &snap);
    }
}
