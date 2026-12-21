//! What `start` was asked to do, validated once.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use url::Url;

use crate::cli::StartArgs;
use crate::error::Error;

const METRICS_PATH: &str = "/v1/metrics";

#[derive(Clone, Debug)]
pub struct Settings {
    /// The full metrics URL.
    pub endpoint: Url,
    pub service_name: String,
    pub labels: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
    pub interval: Duration,
    pub timeout: Duration,
    pub ctl_path: PathBuf,
    pub socket_path: Option<PathBuf>,
}

impl Settings {
    pub fn from_args(args: &StartArgs) -> Result<Self, Error> {
        if !matches!(args.endpoint.scheme(), "http" | "https") {
            return Err(Error::InvalidArgument {
                what: "endpoint",
                reason: format!("scheme {:?} is not http or https", args.endpoint.scheme()),
            });
        }
        if args.service_name.trim().is_empty() {
            return Err(Error::InvalidArgument {
                what: "service name",
                reason: "must not be empty".into(),
            });
        }
        Ok(Self {
            endpoint: metrics_url(&args.endpoint),
            service_name: args.service_name.trim().to_owned(),
            labels: args.labels.iter().cloned().collect(),
            headers: args.headers.iter().cloned().collect(),
            interval: args.interval,
            timeout: args.timeout,
            ctl_path: args.ctl_path.clone(),
            socket_path: args.socket_path.clone(),
        })
    }
}

/// OTLP's rule for a base endpoint: the signal path is appended, unless it is there already.
pub fn metrics_url(base: &Url) -> Url {
    let mut url = base.clone();
    if !url.path().trim_end_matches('/').ends_with(METRICS_PATH) {
        let path = format!("{}{METRICS_PATH}", url.path().trim_end_matches('/'));
        url.set_path(&path);
    }
    url
}

/// The URL without credentials or query, safe to show and to store.
pub fn redacted(url: &Url) -> String {
    let mut url = url.clone();
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        s.parse().expect("url")
    }

    #[test]
    fn the_signal_path_is_appended_once() {
        assert_eq!(metrics_url(&url("http://c:4318")).path(), "/v1/metrics");
        assert_eq!(metrics_url(&url("http://c:4318/")).path(), "/v1/metrics");
        assert_eq!(metrics_url(&url("http://c/otel")).path(), "/otel/v1/metrics");
        assert_eq!(metrics_url(&url("http://c/v1/metrics")).path(), "/v1/metrics");
        assert_eq!(metrics_url(&url("http://c/v1/metrics/")).path(), "/v1/metrics/");
    }

    #[test]
    fn redaction_drops_credentials_and_query() {
        assert_eq!(
            redacted(&url("https://u:p@c:4318/v1/metrics?key=s")),
            "https://c:4318/v1/metrics"
        );
    }
}
