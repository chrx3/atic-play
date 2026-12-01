//! Supervision: a crashed adapter restarts lazily with backoff, then gives up.
//!
//! A crash or a vanished connection marks the adapter «caído». The next call waits a backoff
//! (100 ms, 400 ms, 1.6 s…) and spawns again. After 3 consecutive failures the adapter is
//! disabled until the user reactivates it by hand.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::error::ExternalError;
use crate::manifest::AdapterManifest;
use crate::process::AdapterConnection;
use crate::sandbox::SandboxMode;

/// How many consecutive crashes disable the adapter.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// Backoff before respawn attempt `failures` (1-based): 100 ms × 4ⁿ⁻¹.
pub fn backoff_for(failures: u32) -> Duration {
    let shift = failures.saturating_sub(1).min(6) * 2;
    Duration::from_millis(100 * (1 << shift))
}

/// Whether the adapter may run right now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SupervisorState {
    /// Never started or cleanly stopped.
    #[default]
    Idle,
    Running,
    /// The process died; the next call respawns it after the backoff.
    Crashed,
    /// Too many consecutive crashes: needs a manual reactivation.
    Disabled,
}

/// One supervised adapter: its manifest, its folders and its live connection.
pub struct SupervisedAdapter {
    manifest: AdapterManifest,
    dir: PathBuf,
    data_dir: PathBuf,
    sandbox: Mutex<SandboxMode>,
    state: Mutex<State>,
}

struct State {
    supervisor: SupervisorState,
    consecutive_failures: u32,
    connection: Option<Arc<AdapterConnection>>,
}

impl SupervisedAdapter {
    pub fn new(manifest: AdapterManifest, dir: &Path, data_dir: &Path) -> Self {
        Self {
            manifest,
            dir: dir.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            sandbox: Mutex::new(SandboxMode::Auto),
            state: Mutex::new(State { supervisor: SupervisorState::Idle, consecutive_failures: 0, connection: None }),
        }
    }

    /// Which sandbox mode its next spawn uses (macOS only; a no-op elsewhere).
    pub fn set_sandbox_mode(&self, mode: SandboxMode) {
        *self.sandbox.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = mode;
    }

    /// Which sandbox mode its next spawn uses.
    pub fn sandbox_mode(&self) -> SandboxMode {
        *self.sandbox.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn manifest(&self) -> &AdapterManifest {
        &self.manifest
    }

    pub fn state(&self) -> SupervisorState {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).supervisor
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).consecutive_failures
    }

    /// Forgets the disabled state so the next call tries again.
    pub fn reactivate(&self) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.supervisor == SupervisorState::Disabled {
            state.supervisor = SupervisorState::Crashed;
            state.consecutive_failures = 0;
        }
    }

    /// Stops the adapter and forgets its connection.
    pub fn stop(&self) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(connection) = state.connection.take() {
            connection.shutdown();
        }
        state.supervisor = SupervisorState::Idle;
        state.consecutive_failures = 0;
    }

    /// The current live connection without spawning anything (`None` when the adapter
    /// is not running). `status` uses it so asking never starts the process.
    pub fn live(&self) -> Option<Arc<AdapterConnection>> {
        let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.connection.as_ref().filter(|connection| !connection.is_dead()).cloned()
    }

    /// The live connection, spawning (or respawning with backoff) when needed.
    pub fn connection(&self) -> Result<Arc<AdapterConnection>, ExternalError> {
        // Fast path: a live connection.
        {
            let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(connection) = state.connection.as_ref()
                && !connection.is_dead()
            {
                return Ok(Arc::clone(connection));
            }
        }
        self.respawn()
    }

    fn respawn(&self) -> Result<Arc<AdapterConnection>, ExternalError> {
        let mode = self.sandbox_mode();
        let (backoff, disabled) = {
            let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // Drops the dead connection, if any.
            let dead = state.connection.as_ref().is_some_and(|connection| connection.is_dead());
            if dead {
                state.connection = None;
            }
            if state.supervisor == SupervisorState::Disabled {
                (Duration::ZERO, true)
            } else {
                // Counts the respawn: a crash that nobody saw still backs off.
                let failures = state.consecutive_failures.saturating_add(1);
                (backoff_for(failures), false)
            }
        };
        if disabled {
            return Err(ExternalError::Disabled);
        }
        // Sleeps outside the lock so concurrent calls back off in parallel instead of
        // serializing on the mutex; the loser just reuses the winner's connection.
        if !backoff.is_zero() {
            std::thread::sleep(backoff);
        }
        // Another thread may have respawned while we slept.
        {
            let state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(connection) = state.connection.as_ref()
                && !connection.is_dead()
            {
                return Ok(Arc::clone(connection));
            }
            if state.supervisor == SupervisorState::Disabled {
                return Err(ExternalError::Disabled);
            }
        }
        match AdapterConnection::spawn_with_mode(&self.manifest, &self.dir, &self.data_dir, mode) {
            Ok(connection) => {
                let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                state.supervisor = SupervisorState::Running;
                state.consecutive_failures = 0;
                state.connection = Some(Arc::clone(&connection));
                Ok(connection)
            }
            Err(error) => {
                let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                // A hash change is not a crash: it needs a new approval, not a respawn.
                let counts = !matches!(error, ExternalError::HashChanged | ExternalError::Incompatible);
                if counts {
                    state.consecutive_failures = state.consecutive_failures.saturating_add(1);
                }
                state.connection = None;
                if counts && state.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                    state.supervisor = SupervisorState::Disabled;
                    log::debug!(
                        "external {}: disabled after {} failures",
                        self.manifest.provider_id,
                        state.consecutive_failures
                    );
                    Err(ExternalError::Disabled)
                } else {
                    state.supervisor = SupervisorState::Crashed;
                    Err(error)
                }
            }
        }
    }

    /// Notes that the live connection died (a failed call reports it).
    pub fn note_failure(&self) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.connection.as_ref().is_some_and(|connection| connection.is_dead()) {
            state.connection = None;
            if state.supervisor == SupervisorState::Running {
                state.supervisor = SupervisorState::Crashed;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_grows_exponentially() {
        assert_eq!(backoff_for(1), Duration::from_millis(100));
        assert_eq!(backoff_for(2), Duration::from_millis(400));
        assert_eq!(backoff_for(3), Duration::from_millis(1600));
        assert!(backoff_for(10) >= backoff_for(3));
    }
}
