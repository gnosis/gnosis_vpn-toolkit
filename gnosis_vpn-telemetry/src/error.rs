use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("invalid {what}: {reason}")]
    InvalidArgument { what: &'static str, reason: String },
    #[error("`{ctl}` cannot be run: {source}")]
    CtlUnavailable { ctl: PathBuf, source: std::io::Error },
    #[error("check failed: {0}")]
    CheckFailed(String),
    #[error("unable to install the signal handlers: {0}")]
    SignalHandlers(std::io::Error),
    #[error("unable to build the HTTP client: {0}")]
    Http(#[from] reqwest::Error),
}

impl Error {
    pub fn exit_code(&self) -> exitcode::ExitCode {
        match self {
            Self::InvalidArgument { .. } => exitcode::USAGE,
            Self::CtlUnavailable { .. } | Self::CheckFailed(_) => exitcode::UNAVAILABLE,
            _ => exitcode::SOFTWARE,
        }
    }
}
