//! The single background process, as files in one directory.
//!
//! The process holds an exclusive advisory lock on `telemetry.lock` for as long as it lives, so
//! "started" means "the lock is held": it survives a crash (the OS drops the lock) and cannot be
//! confused by a reused pid. `state.json` describes the running process; it is not the source of truth.

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rustix::fs::{FlockOperation, flock};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::error::Error;

const LOCK_FILE: &str = "telemetry.lock";
const STATE_FILE: &str = "state.json";
const LOG_FILE: &str = "telemetry.log";

/// What the running process reports about itself; holds no credentials.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub pid: u32,
    pub started_at: DateTime<Utc>,
    pub endpoint: String,
    pub service_name: String,
    pub interval_secs: u64,
}

impl State {
    pub fn interval(&self) -> Duration {
        Duration::from_secs(self.interval_secs)
    }
}

#[derive(Clone, Debug)]
pub struct StateDir(PathBuf);

/// Held by the background process; dropping it (or dying) releases the lock.
#[derive(Debug)]
pub struct Lock(#[allow(dead_code)] File);

impl StateDir {
    /// `explicit`, else `$XDG_STATE_HOME/gnosisvpn/telemetry`, else `~/.local/state/gnosisvpn/telemetry`; created if missing.
    pub fn open(explicit: Option<PathBuf>) -> Result<Self, Error> {
        let path = match explicit {
            Some(path) => path,
            None => default_path()?,
        };
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&path)
            .map_err(|source| Error::StateDir {
                path: path.clone(),
                source,
            })?;
        Ok(Self(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn log_path(&self) -> PathBuf {
        self.0.join(LOG_FILE)
    }

    fn lock_path(&self) -> PathBuf {
        self.0.join(LOCK_FILE)
    }

    fn state_path(&self) -> PathBuf {
        self.0.join(STATE_FILE)
    }

    /// Takes the lock, which fails while another process holds it.
    pub fn try_lock(&self) -> Result<Option<Lock>, Error> {
        let path = self.lock_path();
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|source| Error::StateDir {
                path: path.clone(),
                source,
            })?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => Ok(Some(Lock(file))),
            Err(Errno::WOULDBLOCK) => Ok(None),
            Err(errno) => Err(Error::StateDir {
                path,
                source: errno.into(),
            }),
        }
    }

    pub fn is_running(&self) -> Result<bool, Error> {
        Ok(self.try_lock()?.is_none())
    }

    pub fn write_state(&self, state: &State) -> Result<(), Error> {
        let path = self.state_path();
        let json = serde_json::to_vec_pretty(state).map_err(|e| Error::StateFile {
            path: path.clone(),
            reason: e.to_string(),
        })?;
        // written whole under a temporary name, so a reader never sees half of it
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, json)
            .and_then(|()| fs::rename(&tmp, &path))
            .map_err(|e| Error::StateFile {
                path,
                reason: e.to_string(),
            })
    }

    /// The state file, none when absent or unreadable (a process still starting has not written it yet).
    pub fn read_state(&self) -> Option<State> {
        serde_json::from_slice(&fs::read(self.state_path()).ok()?).ok()
    }

    pub fn clear_state(&self) {
        let _ = fs::remove_file(self.state_path());
    }
}

fn default_path() -> Result<PathBuf, Error> {
    let non_empty = |key: &str| std::env::var_os(key).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(state_home) = non_empty("XDG_STATE_HOME") {
        return Ok(state_home.join("gnosisvpn").join("telemetry"));
    }
    non_empty("HOME")
        .map(|home| home.join(".local/state/gnosisvpn/telemetry"))
        .ok_or_else(|| Error::InvalidArgument {
            what: "state directory",
            reason: "neither --state-dir, XDG_STATE_HOME nor HOME is set".into(),
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir() -> (tempfile::TempDir, StateDir) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = StateDir::open(Some(tmp.path().join("nested/state"))).expect("open");
        (tmp, dir)
    }

    #[test]
    fn the_lock_has_one_holder_and_is_released_on_drop() {
        let (_tmp, dir) = dir();
        assert!(!dir.is_running().unwrap());
        let held = dir.try_lock().unwrap().expect("first lock");
        assert!(dir.is_running().unwrap());
        assert!(dir.try_lock().unwrap().is_none());
        drop(held);
        // a process forked by a parallel test holds the descriptor until its exec closes it
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while dir.is_running().unwrap() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!dir.is_running().unwrap());
    }

    #[test]
    fn state_round_trips_and_clears() {
        let (_tmp, dir) = dir();
        assert_eq!(dir.read_state(), None);
        let state = State {
            pid: 7,
            started_at: Utc::now(),
            endpoint: "http://c/v1/metrics".into(),
            service_name: "svc".into(),
            interval_secs: 15,
        };
        dir.write_state(&state).unwrap();
        assert_eq!(dir.read_state(), Some(state));
        dir.clear_state();
        assert_eq!(dir.read_state(), None);
    }
}
