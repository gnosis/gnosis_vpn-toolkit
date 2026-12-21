use clap::Parser;
use std::path::PathBuf;
use std::time::Duration;
use url::Url;

pub const ENV_CTL: &str = "GNOSISVPN_CTL_BINARY";

/// Forward the Gnosis VPN client's metrics to an OTLP collector.
///
/// Runs in the foreground until SIGTERM or SIGINT: every interval it runs `gnosis_vpn-ctl telemetry` and
/// pushes the result. Run it under a service manager (systemd, launchd) to keep it going; logs go to stderr.
#[derive(Debug, Parser)]
#[command(name = "gnosis_vpn-telemetry", version, about, long_about = None)]
pub struct Cli {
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

    /// Scrape once and push once, print the outcome and exit instead of looping.
    ///
    /// Exits non-zero when the scrape or the push fails, with the HTTP status and the start of the
    /// response body. Use it to test the endpoint and the credentials.
    #[arg(long)]
    pub check: bool,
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
    fn every_option_parses() {
        let cli = Cli::try_parse_from([
            "t",
            "-e",
            "http://c:4318",
            "-n",
            "svc",
            "-l",
            "vm=1",
            "-l",
            "env=e2e",
            "--header",
            "authorization=Basic x",
            "-i",
            "5s",
            "--check",
        ])
        .expect("parses");
        assert_eq!(cli.endpoint.as_str(), "http://c:4318/");
        assert_eq!(cli.service_name, "svc");
        assert_eq!(
            cli.labels,
            vec![("vm".into(), "1".into()), ("env".into(), "e2e".into())]
        );
        assert_eq!(cli.headers, vec![("authorization".into(), "Basic x".into())]);
        assert_eq!(cli.interval, Duration::from_secs(5));
        assert!(cli.check);
    }

    #[test]
    fn the_endpoint_is_required() {
        assert!(Cli::try_parse_from(["t"]).is_err());
    }
}
