//! `start`, `status` and `stop`.

use std::fmt;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use rustix::process::{Pid, Signal, kill_process};
use serde::Serialize;

use crate::cli::StartArgs;
use crate::daemon;
use crate::error::Error;
use crate::scrape;
use crate::settings::Settings;
use crate::state::{State, StateDir};

/// How long `start` waits for the background process to publish itself.
const START_TIMEOUT: Duration = Duration::from_secs(10);
/// How long `stop` waits for the process to release its lock.
const STOP_TIMEOUT: Duration = Duration::from_secs(15);
const POLL: Duration = Duration::from_millis(50);

/// What `status` reports; also the result of a successful `start`.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Status {
    Started {
        pid: u32,
        started_at: DateTime<Utc>,
        endpoint: String,
        service_name: String,
        interval_secs: u64,
    },
    /// The lock is held but the process has not published its state yet.
    Starting,
    Stopped,
}

impl Status {
    fn started(state: State) -> Self {
        Self::Started {
            pid: state.pid,
            started_at: state.started_at,
            endpoint: state.endpoint,
            service_name: state.service_name,
            interval_secs: state.interval_secs,
        }
    }

    /// The `status` exit code: 0 when it runs, 3 when it does not, as init scripts do.
    pub fn exit_code(&self) -> exitcode::ExitCode {
        match self {
            Self::Stopped => 3,
            _ => exitcode::OK,
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stopped => write!(f, "state: stopped"),
            Self::Starting => write!(f, "state: started (starting up)"),
            Self::Started {
                pid,
                started_at,
                endpoint,
                service_name,
                interval_secs,
            } => {
                let running = Utc::now().signed_duration_since(*started_at);
                writeln!(f, "state: started")?;
                writeln!(f, "pid: {pid}")?;
                writeln!(
                    f,
                    "started: {} (running for {})",
                    started_at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    humantime::format_duration(Duration::from_secs(running.num_seconds().max(0).unsigned_abs()))
                )?;
                writeln!(f, "endpoint: {endpoint}")?;
                writeln!(f, "service: {service_name}")?;
                write!(
                    f,
                    "interval: {}",
                    humantime::format_duration(Duration::from_secs(*interval_secs))
                )
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum StopOutcome {
    Stopped,
    NotStarted,
}

impl fmt::Display for StopOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stopped => write!(f, "stopped"),
            Self::NotStarted => write!(f, "not started"),
        }
    }
}

pub fn status(dir: &StateDir) -> Result<Status, Error> {
    if !dir.is_running()? {
        // a crash leaves its state file behind
        dir.clear_state();
        return Ok(Status::Stopped);
    }
    Ok(dir.read_state().map_or(Status::Starting, Status::started))
}

/// Detaches a background process and returns once it reports itself started; with `foreground`
/// runs the loop here instead.
pub async fn start(dir: &StateDir, args: &StartArgs) -> Result<Option<Status>, Error> {
    let settings = Settings::from_args(args)?;
    if args.foreground {
        daemon::run(dir, &settings).await?;
        return Ok(None);
    }
    if dir.is_running()? {
        return Err(Error::AlreadyStarted {
            pid: dir.read_state().map_or(0, |s| s.pid),
        });
    }
    scrape::check_runnable(&settings.ctl_path).map_err(|source| Error::CtlUnavailable {
        ctl: settings.ctl_path.clone(),
        source,
    })?;
    // a leftover from a crash must not be mistaken for this run's
    dir.clear_state();

    let log = std::fs::File::create(dir.log_path()).map_err(Error::Spawn)?;
    // the same command line again, plus --foreground, so the child parses exactly what this process did
    let mut child = Command::new(std::env::current_exe().map_err(Error::Spawn)?)
        .args(std::env::args_os().skip(1))
        .arg("--foreground")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone().map_err(Error::Spawn)?))
        .stderr(Stdio::from(log))
        // its own group, so Ctrl-C in this terminal does not reach it
        .process_group(0)
        .spawn()
        .map_err(Error::Spawn)?;

    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(state) = dir.read_state().filter(|s| s.pid == child.id()) {
            return Ok(Some(Status::started(state)));
        }
        if let Some(status) = child.try_wait().map_err(Error::Spawn)? {
            return Err(Error::StartFailed {
                status: status.to_string(),
                log: dir.log_path(),
                tail: log_tail(dir),
            });
        }
        if Instant::now() >= deadline {
            return Err(Error::StartTimeout(START_TIMEOUT, dir.log_path()));
        }
        tokio::time::sleep(POLL).await;
    }
}

fn log_tail(dir: &StateDir) -> String {
    let log = std::fs::read_to_string(dir.log_path()).unwrap_or_default();
    let lines: Vec<&str> = log.lines().collect();
    lines[lines.len().saturating_sub(5)..].join("\n")
}

/// Asks the background process to stop and waits until it has.
pub async fn stop(dir: &StateDir) -> Result<StopOutcome, Error> {
    if !dir.is_running()? {
        dir.clear_state();
        return Ok(StopOutcome::NotStarted);
    }
    let deadline = Instant::now() + STOP_TIMEOUT;
    // the process may still be starting, and publishes its pid a moment after taking the lock
    let pid = loop {
        if let Some(state) = dir.read_state() {
            break state.pid;
        }
        if !dir.is_running()? {
            return Ok(StopOutcome::NotStarted);
        }
        if Instant::now() >= deadline {
            return Err(Error::StopTimeout(0, STOP_TIMEOUT));
        }
        tokio::time::sleep(POLL).await;
    };
    let target = i32::try_from(pid).ok().and_then(Pid::from_raw);
    match target {
        Some(target) => match kill_process(target, Signal::TERM) {
            Ok(()) => {}
            // it ended between the check and the signal
            Err(rustix::io::Errno::SRCH) => {}
            Err(source) => return Err(Error::Signal { pid, source }),
        },
        None => {
            return Err(Error::StateFile {
                path: dir.path().to_path_buf(),
                reason: format!("pid {pid} is not valid"),
            });
        }
    }
    while dir.is_running()? {
        if Instant::now() >= deadline {
            return Err(Error::StopTimeout(pid, STOP_TIMEOUT));
        }
        tokio::time::sleep(POLL).await;
    }
    Ok(StopOutcome::Stopped)
}
