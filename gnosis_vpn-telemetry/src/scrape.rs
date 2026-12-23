//! One scrape: run `gnosis_vpn-ctl telemetry` and take its stdout.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use thiserror::Error;
use tokio::process::Command;

#[derive(Debug, Error)]
pub enum ScrapeError {
    #[error("unable to run the control binary: {0}")]
    Spawn(std::io::Error),
    #[error("the control binary did not answer within {0:?}")]
    Timeout(Duration),
    #[error("the control binary failed ({status}): {detail}")]
    Failed { status: String, detail: String },
    #[error("the control binary printed no metrics")]
    Empty,
}

fn ctl_command(ctl: &Path, socket: Option<&Path>) -> Command {
    let mut command = Command::new(ctl);
    if let Some(socket) = socket {
        command.arg("--socket-path").arg(socket);
    }
    command
}

/// The Prometheus text of the client, or why there is none.
pub async fn scrape(ctl: &Path, socket: Option<&Path>, timeout: Duration) -> Result<String, ScrapeError> {
    let mut command = ctl_command(ctl, socket);
    command
        .arg("telemetry")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = command.spawn().map_err(ScrapeError::Spawn)?;
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| ScrapeError::Timeout(timeout))?
        .map_err(ScrapeError::Spawn)?;
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = [stderr.trim(), stdout.trim()]
            .into_iter()
            .find(|text| !text.is_empty())
            .unwrap_or("no output");
        return Err(ScrapeError::Failed {
            status: output.status.to_string(),
            detail: detail.chars().take(200).collect(),
        });
    }
    if stdout.trim().is_empty() {
        return Err(ScrapeError::Empty);
    }
    Ok(stdout)
}

/// Whether the control binary can be started at all, so `start` can refuse a wrong path up front.
pub fn check_runnable(ctl: &Path) -> Result<(), std::io::Error> {
    std::process::Command::new(ctl)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    fn script(dir: &Path, body: &str) -> std::path::PathBuf {
        let path = dir.join("ctl.sh");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[tokio::test]
    async fn stdout_is_the_scrape() {
        let tmp = tempfile::tempdir().unwrap();
        let ctl = script(tmp.path(), "echo '# TYPE g gauge'; echo 'g 1'");
        let text = scrape(&ctl, None, Duration::from_secs(5)).await.unwrap();
        assert!(text.contains("g 1"));
    }

    #[tokio::test]
    async fn the_socket_is_handed_on_before_the_subcommand() {
        let tmp = tempfile::tempdir().unwrap();
        let ctl = script(tmp.path(), "echo \"$@\"");
        let text = scrape(&ctl, Some(Path::new("/run/x.sock")), Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(text.trim(), "--socket-path /run/x.sock telemetry");
    }

    #[tokio::test]
    async fn a_failing_ctl_reports_its_message() {
        let tmp = tempfile::tempdir().unwrap();
        let ctl = script(tmp.path(), "echo 'No telemetry information available.'; exit 69");
        let err = scrape(&ctl, None, Duration::from_secs(5)).await.unwrap_err();
        assert!(
            matches!(&err, ScrapeError::Failed { detail, .. } if detail.contains("No telemetry")),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_slow_ctl_times_out() {
        let tmp = tempfile::tempdir().unwrap();
        let ctl = script(tmp.path(), "sleep 5");
        let err = scrape(&ctl, None, Duration::from_millis(100)).await.unwrap_err();
        assert!(matches!(err, ScrapeError::Timeout(_)));
    }

    #[tokio::test]
    async fn a_missing_binary_is_a_spawn_error() {
        let err = scrape(Path::new("/nonexistent/ctl"), None, Duration::from_secs(1))
            .await
            .unwrap_err();
        assert!(matches!(err, ScrapeError::Spawn(_)));
        assert!(check_runnable(Path::new("/nonexistent/ctl")).is_err());
    }
}
