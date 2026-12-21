//! Logs go to stderr; `RUST_LOG` sets the level (default `info`). The detached daemon's stderr is its log file.

use std::io::IsTerminal as _;

use tracing_subscriber::EnvFilter;

pub fn setup() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(std::io::stderr().is_terminal())
        .init();
}
