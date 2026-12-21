use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("invalid {what}: {reason}")]
    InvalidArgument { what: &'static str, reason: String },
    #[error("already started (pid {pid}); stop it first")]
    AlreadyStarted { pid: u32 },
    #[error("`{ctl}` cannot be run: {source}")]
    CtlUnavailable { ctl: PathBuf, source: std::io::Error },
    #[error("unable to start the background process: {0}")]
    Spawn(std::io::Error),
    #[error("the background process exited during startup ({status}); see {log}\n{tail}")]
    StartFailed { status: String, log: PathBuf, tail: String },
    #[error("the background process did not report ready within {0:?}; see {1}")]
    StartTimeout(std::time::Duration, PathBuf),
    #[error("the process (pid {0}) did not stop within {1:?}")]
    StopTimeout(u32, std::time::Duration),
    #[error("unable to signal pid {pid}: {source}")]
    Signal { pid: u32, source: rustix::io::Errno },
    #[error("state directory {path}: {source}")]
    StateDir { path: PathBuf, source: std::io::Error },
    #[error("state file {path}: {reason}")]
    StateFile { path: PathBuf, reason: String },
    #[error("unable to build the HTTP client: {0}")]
    Http(#[from] reqwest::Error),
}

impl Error {
    pub fn exit_code(&self) -> exitcode::ExitCode {
        match self {
            Self::InvalidArgument { .. } => exitcode::USAGE,
            Self::AlreadyStarted { .. } => exitcode::TEMPFAIL,
            Self::CtlUnavailable { .. } => exitcode::UNAVAILABLE,
            Self::StateDir { .. } | Self::StateFile { .. } => exitcode::IOERR,
            _ => exitcode::SOFTWARE,
        }
    }
}
