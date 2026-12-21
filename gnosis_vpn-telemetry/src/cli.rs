use clap::{Args, Parser, Subcommand, ValueEnum};
use std::path::PathBuf;
use std::time::Duration;
use url::Url;

pub const ENV_STATE_DIR: &str = "GNOSISVPN_TELEMETRY_STATE_DIR";
pub const ENV_CTL: &str = "GNOSISVPN_CTL_BINARY";

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// One JSON value per line.
    Json,
    /// Human-readable lines (the default).
    Plain,
}

/// Forward the Gnosis VPN client's metrics to an OTLP collector, from a background process.
#[derive(Debug, Parser)]
#[command(name = "gnosis_vpn-telemetry", version, about, long_about = None)]
pub struct Cli {
    /// Output format of the result on stdout; stderr carries logs.
    #[arg(short = 'o', long = "output", value_enum, global = true)]
    pub output: Option<OutputFormat>,

    /// Directory for the background process's lock, state and log files.
    /// Defaults to `$XDG_STATE_HOME/gnosisvpn/telemetry`, else `~/.local/state/gnosisvpn/telemetry`.
    #[arg(long, env = ENV_STATE_DIR, global = true)]
    pub state_dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start forwarding in the background: every interval, run `gnosis_vpn-ctl telemetry` and push the result.
    Start(Box<StartArgs>),
    /// Show whether the background process is started or stopped.
    ///
    /// Exits 0 when started and 3 when stopped.
    Status,
    /// Stop the background process.
    Stop,
}

#[derive(Debug, Args)]
pub struct StartArgs {
    /// OTLP/HTTP collector, for example `http://collector:4318`. `/v1/metrics` is appended unless the URL already ends with it.
    #[arg(short, long, env = "OTEL_EXPORTER_OTLP_ENDPOINT")]
    pub endpoint: Url,

    /// The `service.name` resource attribute.
    #[arg(short = 'n', long, env = "OTEL_SERVICE_NAME", default_value = "gnosis_vpn")]
    pub service_name: String,

    /// Extra resource attribute as `key=value`; repeatable. Use it to tell nodes apart, such as `vm=e2e-1`.
    #[arg(short, long = "label", value_name = "KEY=VALUE", value_parser = parse_pair)]
    pub labels: Vec<(String, String)>,

    /// Extra HTTP header for the collector as `key=value`, for authentication; repeatable.
    ///
    /// Prefer the environment variable (comma separated): arguments are visible in the process list.
    #[arg(long = "header", value_name = "KEY=VALUE", env = "OTEL_EXPORTER_OTLP_HEADERS", value_delimiter = ',', value_parser = parse_pair)]
    pub headers: Vec<(String, String)>,

    /// Time between two scrapes, such as `15s` or `1m`.
    #[arg(short, long, default_value = "15s", value_parser = parse_duration)]
    pub interval: Duration,

    /// Deadline for one scrape and for one push.
    #[arg(long, default_value = "10s", value_parser = parse_duration)]
    pub timeout: Duration,

    /// The control binary to run.
    #[arg(long, env = ENV_CTL, default_value = "gnosis_vpn-ctl")]
    pub ctl_path: PathBuf,

    /// Socket of the client service, handed on to the control binary as `--socket-path`.
    #[arg(short, long)]
    pub socket_path: Option<PathBuf>,

    /// Run in the foreground instead of detaching; what the background process itself runs.
    #[arg(long)]
    pub foreground: bool,
}

fn parse_duration(value: &str) -> Result<Duration, String> {
    let duration = humantime::parse_duration(value).map_err(|e| e.to_string())?;
    if duration.is_zero() {
        return Err("must be greater than zero".into());
    }
    Ok(duration)
}

fn parse_pair(value: &str) -> Result<(String, String), String> {
    match value.split_once('=') {
        Some((key, val)) if !key.trim().is_empty() => Ok((key.trim().to_owned(), val.trim().to_owned())),
        _ => Err(format!("expected KEY=VALUE, got {value:?}")),
    }
}

pub fn parse() -> Cli {
    Cli::parse()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_need_a_key_and_an_equals_sign() {
        assert_eq!(parse_pair("a=b").unwrap(), ("a".into(), "b".into()));
        assert_eq!(parse_pair("a=b=c").unwrap(), ("a".into(), "b=c".into()));
        assert_eq!(parse_pair("a=").unwrap(), ("a".into(), String::new()));
        assert!(parse_pair("a").is_err());
        assert!(parse_pair("=b").is_err());
    }

    #[test]
    fn durations_are_human_and_nonzero() {
        assert_eq!(parse_duration("90s").unwrap(), Duration::from_secs(90));
        assert!(parse_duration("0s").is_err());
        assert!(parse_duration("soon").is_err());
    }

    #[test]
    fn start_parses_every_option() {
        let cli = Cli::try_parse_from([
            "t",
            "start",
            "-e",
            "http://c:4318",
            "-n",
            "svc",
            "-l",
            "vm=1",
            "-l",
            "env=e2e",
            "--header",
            "authorization=Bearer x",
            "-i",
            "5s",
            "--foreground",
        ])
        .expect("parses");
        let Command::Start(args) = cli.command else {
            panic!("start")
        };
        assert_eq!(args.endpoint.as_str(), "http://c:4318/");
        assert_eq!(args.service_name, "svc");
        assert_eq!(args.labels.len(), 2);
        assert_eq!(args.headers, vec![("authorization".to_owned(), "Bearer x".to_owned())]);
        assert_eq!(args.interval, Duration::from_secs(5));
        assert!(args.foreground);
    }
}
