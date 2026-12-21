//! The real binary: a fake `gnosis_vpn-ctl` prints metrics, a fake collector receives them over OTLP.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value;
use prost::Message as _;

const BIN: &str = env!("CARGO_BIN_EXE_gnosis_vpn-telemetry");

const METRICS: &str = "# HELP gvpn_probe_total probe\n# TYPE gvpn_probe_total counter\ngvpn_probe_total 7\n\
                       # TYPE gvpn_probe_gauge gauge\ngvpn_probe_gauge{session_id=\"aa\"} 1.5\n";

const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
const UNAUTHORIZED: &str = "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

struct Collected {
    path: String,
    headers: String,
    body: Vec<u8>,
}

/// Accepts connections forever, answers `response` and hands each request to the returned channel.
fn collector(response: &'static str) -> (u16, mpsc::Receiver<Collected>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.expect("accept");
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let (head_end, len) = loop {
                let n = stream.read(&mut chunk).expect("read");
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let head = String::from_utf8_lossy(&buf[..pos]).to_lowercase();
                    let len = head
                        .lines()
                        .find_map(|l| l.strip_prefix("content-length:"))
                        .and_then(|v| v.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    break (pos + 4, len);
                }
            };
            while buf.len() < head_end + len {
                let n = stream.read(&mut chunk).expect("read body");
                buf.extend_from_slice(&chunk[..n]);
            }
            let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
            stream.write_all(response.as_bytes()).expect("respond");
            let _ = tx.send(Collected {
                path: head.split_whitespace().nth(1).unwrap_or_default().to_owned(),
                headers: head.to_lowercase(),
                body: buf[head_end..].to_vec(),
            });
        }
    });
    (port, rx)
}

fn fake_ctl(dir: &Path) -> PathBuf {
    let path = dir.join("fake-ctl.sh");
    std::fs::write(&path, format!("#!/bin/sh\ncat <<'EOF'\n{METRICS}EOF\n")).expect("write ctl");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

fn command(args: &[&str]) -> Command {
    let mut command = Command::new(BIN);
    command
        .args(args)
        .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_HEADERS")
        .env_remove("OTEL_SERVICE_NAME")
        .env_remove("RUST_LOG")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// The loop, running in the background.
fn spawn(args: &[&str]) -> Child {
    command(args).spawn().expect("spawn")
}

/// SIGTERM, as a service manager sends it, and the process's output once it has exited.
fn terminate(child: Child) -> Output {
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(child.id().to_string())
        .status()
        .expect("kill");
    assert!(status.success());
    child.wait_with_output().expect("exit")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn forwards_metrics_over_otlp_until_sigterm() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ctl = fake_ctl(tmp.path());
    let (port, collected) = collector(OK);
    let child = command(&[
        "--endpoint",
        &format!("http://127.0.0.1:{port}"),
        "--service-name",
        "e2e-test",
        "--label",
        "vm=e2e-1",
        "--header",
        "x-api-key=secret",
        "--interval",
        "1s",
        "--ctl-path",
        ctl.to_str().expect("utf8"),
    ])
    .spawn()
    .expect("spawn");

    let got = collected
        .recv_timeout(Duration::from_secs(15))
        .expect("a push within 15s");
    assert_eq!(got.path, "/v1/metrics");
    assert!(
        got.headers.contains("content-type: application/x-protobuf"),
        "{}",
        got.headers
    );
    assert!(got.headers.contains("x-api-key: secret"), "{}", got.headers);
    let request = ExportMetricsServiceRequest::decode(got.body.as_slice()).expect("protobuf body");
    let resource = request.resource_metrics[0].resource.as_ref().expect("resource");
    let attr = |key: &str| {
        resource
            .attributes
            .iter()
            .find(|kv| kv.key == key)
            .and_then(|kv| kv.value.as_ref())
            .and_then(|v| v.value.clone())
    };
    assert_eq!(attr("service.name"), Some(Value::StringValue("e2e-test".into())));
    assert_eq!(attr("vm"), Some(Value::StringValue("e2e-1".into())));
    let names: Vec<&str> = request.resource_metrics[0].scope_metrics[0]
        .metrics
        .iter()
        .map(|m| m.name.as_str())
        .collect();
    assert_eq!(names, vec!["gvpn_probe_total", "gvpn_probe_gauge"]);

    // SIGTERM ends it cleanly, and the credentials never reach the log
    let out = terminate(child);
    assert!(out.status.success(), "{out:?}");
    let log = text(&out.stderr);
    assert!(log.contains("stopping"), "{log}");
    assert!(!log.contains("secret"), "{log}");
}

#[test]
fn a_failing_push_is_logged_once_and_the_loop_keeps_going() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ctl = fake_ctl(tmp.path());
    let (port, collected) = collector(UNAUTHORIZED);
    let child = spawn(&[
        "--endpoint",
        &format!("http://127.0.0.1:{port}"),
        "--interval",
        "1s",
        "--ctl-path",
        ctl.to_str().expect("utf8"),
    ]);
    // three rejected pushes
    for _ in 0..3 {
        collected.recv_timeout(Duration::from_secs(15)).expect("a push");
    }
    let out = terminate(child);
    assert!(out.status.success(), "{out:?}");
    let log = text(&out.stderr);
    assert_eq!(log.matches("unable to forward metrics").count(), 1, "{log}");
    assert!(log.contains("401"), "{log}");
}

#[test]
fn check_pushes_once_and_says_what_the_collector_answered() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let ctl = fake_ctl(tmp.path());
    let ctl = ctl.to_str().expect("utf8");

    let (port, collected) = collector(OK);
    let out = command(&[
        "--check",
        "--endpoint",
        &format!("http://127.0.0.1:{port}"),
        "--ctl-path",
        ctl,
    ])
    .output()
    .expect("run");
    assert!(out.status.success(), "{out:?}");
    assert!(text(&out.stdout).starts_with("ok: pushed 2 metric families"), "{out:?}");
    collected.recv_timeout(Duration::from_secs(5)).expect("one push");

    let (port, _rejected) = collector(UNAUTHORIZED);
    let out = command(&[
        "--check",
        "--endpoint",
        &format!("http://127.0.0.1:{port}"),
        "--ctl-path",
        ctl,
    ])
    .output()
    .expect("run");
    assert_eq!(out.status.code(), Some(69), "{out:?}");
    let stderr = text(&out.stderr);
    assert!(stderr.contains("check failed") && stderr.contains("401"), "{stderr}");
}

#[test]
fn a_control_binary_that_cannot_run_is_refused_at_once() {
    let out = command(&[
        "--endpoint",
        "http://127.0.0.1:1",
        "--ctl-path",
        "/nonexistent/gnosis_vpn-ctl",
    ])
    .output()
    .expect("run");
    assert_eq!(out.status.code(), Some(69), "{out:?}");
    assert!(text(&out.stderr).contains("cannot be run"), "{out:?}");
}
