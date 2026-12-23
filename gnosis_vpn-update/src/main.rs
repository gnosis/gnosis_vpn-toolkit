use std::process;
use std::time::Duration;

use exitcode::{self, ExitCode};

use gnosis_vpn_toolkit_common::{logging, output};
use gnosis_vpn_update::cli::{self, Command, OutputFormat};
use gnosis_vpn_update::manifest::Channel;
#[cfg(target_os = "macos")]
use gnosis_vpn_update::update::EngineInput;
use gnosis_vpn_update::update::{self, CheckOutcome, CheckResult, EngineMode, UpdateStage, UpdateStatus};

#[tokio::main]
async fn main() {
    let cli = cli::parse();
    logging::setup(log_file(&cli.command).as_deref());
    // Plain throughout: the app passes `--output json`. Either format goes to
    // stdout; stderr stays logs.
    let format = cli.output.unwrap_or(OutputFormat::Plain);

    let code = match cli.command {
        Command::Version => {
            print_version(format);
            exitcode::OK
        }
        Command::CheckUpdate(args) => run_check(format, args).await,
        Command::Update(args) => run_engine(format, args.channel, args.allow_downgrade, EngineMode::Update).await,
        Command::Download(args) => run_engine(format, args.channel, args.allow_downgrade, EngineMode::Download).await,
        Command::Install(args) => {
            let mode = EngineMode::Install {
                file: args.file,
                no_launch: args.no_launch,
            };
            run_engine(format, args.channel, args.allow_downgrade, mode).await
        }
    };

    process::exit(code);
}

/// Only `update` and `install` run as root and can write there; the app's log export reads this file.
#[cfg(target_os = "macos")]
fn log_file(command: &Command) -> Option<std::path::PathBuf> {
    matches!(command, Command::Update(_) | Command::Install(_)).then(update::paths::audit_log_path)
}

#[cfg(target_os = "linux")]
fn log_file(_command: &Command) -> Option<std::path::PathBuf> {
    None
}

/// Connect (TCP+TLS) deadline per attempt. A TLS 1.3 handshake over a 3 s-RTT
/// VPN link needs ~4 round trips; lost handshake packets are absorbed by the
/// download's retry loop, not by a longer timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// Max idle gap between body reads — the stall detector for silently dead
/// connections. Deliberately NOT a total request deadline: a healthy-but-slow
/// multi-hundred-MB artifact download must be allowed to take arbitrarily
/// long (see `update::download`). Small fetches that want a total deadline
/// set one per request (see `manifest::REQUEST_TIMEOUT`).
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Required, not cosmetic: the ENS gateway serving the stable manifest answers
/// 403 without one, and reqwest sends none by default.
const USER_AGENT: &str = concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION"));

fn build_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())
}

fn print_version(format: OutputFormat) {
    let version = env!("CARGO_PKG_VERSION");
    // A missing or empty version file is expected (client not installed), so it
    // is reported rather than failing: the app calls this to probe the toolkit.
    let package_version = installed_version()
        .inspect_err(|e| tracing::debug!(error = %e, "no installed client version"))
        .ok();
    match format {
        OutputFormat::Json => output::emit(&serde_json::json!({
            "version": version,
            "package_version": package_version,
        })),
        // Both lines on stdout: the version is this subcommand's output, not a
        // diagnostic. Machine callers pass `--output json`.
        OutputFormat::Plain => {
            println!("Updater version: {version}");
            println!(
                "Package version: {}",
                package_version.as_deref().unwrap_or("not installed")
            );
        }
    }
}

/// The installed client version, read from the version file the installer
/// writes (not caller-supplied — see `update::paths::installed_version_path`).
fn installed_version() -> Result<String, String> {
    update::read_installed_version(&update::paths::installed_version_path())
}

async fn run_check(format: OutputFormat, args: cli::CheckArgs) -> ExitCode {
    let result = match (installed_version(), build_client()) {
        (Ok(current_version), Ok(client)) => {
            // No --channel: stay on the channel the installed version came from.
            let channel = match args.channel {
                Some(c) => c.into(),
                None => update::channel_of_version(&current_version),
            };
            update::check(&client, channel, &current_version).await
        }
        // Without an installed version the channel cannot be inferred; fall
        // back to whatever was asked for. The outcome is an error either way.
        (Err(e), _) | (_, Err(e)) => CheckResult {
            channel: args.channel.map(Into::into).unwrap_or(Channel::Stable),
            outcome: CheckOutcome::Error(e),
            end_of_life: None,
            manifest: None,
        },
    };

    match format {
        OutputFormat::Json => output::emit(&result),
        // stdout, like `version`: this is the subcommand's output, not a
        // diagnostic. Machine callers pass `--output json`.
        OutputFormat::Plain => println!("{result}"),
    }
    exit_for_check(&result)
}

/// Linux has no install engine: refuse before touching the version file or the network, and point at apt.
#[cfg(target_os = "linux")]
async fn run_engine(
    format: OutputFormat,
    _channel: Option<cli::ChannelArg>,
    _allow_downgrade: bool,
    _mode: EngineMode,
) -> ExitCode {
    let status = UpdateStatus::Failed {
        stage: UpdateStage::Install,
        error: update::MANUAL_UPDATE_HINT.to_string(),
    };
    emit_status(format, &status);
    exit_for_update(&status)
}

#[cfg(target_os = "macos")]
async fn run_engine(
    format: OutputFormat,
    channel: Option<cli::ChannelArg>,
    allow_downgrade: bool,
    mode: EngineMode,
) -> ExitCode {
    let fail = |error: String| {
        let status = UpdateStatus::Failed {
            stage: UpdateStage::Check,
            error,
        };
        emit_status(format, &status);
        exit_for_update(&status)
    };

    let (current_app_version, client) = match installed_version().and_then(|v| build_client().map(|c| (v, c))) {
        Ok(pair) => pair,
        Err(e) => return fail(e),
    };

    // No --channel: stay on the channel the installed version came from.
    let channel = match channel {
        Some(c) => c.into(),
        None => update::channel_of_version(&current_app_version),
    };

    // A download run is unprivileged: it stays out of the root-owned cache, state and log.
    let unprivileged = matches!(mode, EngineMode::Download);
    let download_dir = if unprivileged {
        match update::paths::user_download_dir() {
            Some(dir) => dir,
            None => return fail("HOME is not set, so there is no cache to download into".to_string()),
        }
    } else {
        update::paths::download_dir()
    };

    let input = EngineInput {
        client,
        channel,
        allow_downgrade,
        current_app_version,
        download_dir,
        attempt_state_path: (!unprivileged).then(update::paths::attempt_state_path),
        audit_log_path: (!unprivileged).then(update::paths::audit_log_path),
    };

    let mut rx = update::spawn_engine(input, mode);
    let mut last: Option<UpdateStatus> = None;
    while let Some(status) = rx.recv().await {
        emit_status(format, &status);
        let terminal = status.is_terminal();
        last = Some(status);
        if terminal {
            break;
        }
    }

    match last {
        Some(status) => exit_for_update(&status),
        // The engine always ends with a terminal status; a closed channel with
        // nothing received means it died unexpectedly.
        None => exitcode::SOFTWARE,
    }
}

fn emit_status(format: OutputFormat, status: &UpdateStatus) {
    match format {
        OutputFormat::Json => output::emit(status),
        OutputFormat::Plain => println!("{status}"),
    }
}

fn exit_for_check(result: &CheckResult) -> ExitCode {
    match &result.outcome {
        CheckOutcome::UpToDate { .. } | CheckOutcome::Available { .. } => exitcode::OK,
        CheckOutcome::NoReleaseForChannel { .. } => exitcode::UNAVAILABLE,
        CheckOutcome::IntegrityError(_) => exitcode::SOFTWARE,
        CheckOutcome::Error(_) => exitcode::UNAVAILABLE,
    }
}

fn exit_for_update(status: &UpdateStatus) -> ExitCode {
    if status.is_failure() {
        exitcode::SOFTWARE
    } else {
        exitcode::OK
    }
}
