//! The real binary, start to stop: a fake `gnosis_vpn-ctl` prints metrics, a fake collector
//! receives them over OTLP.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::mpsc;
use std::time::Duration;

use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value;
use prost::Message as _;

const BIN: &str = env!("CARGO_BIN_EXE_gnosis_vpn-telemetry");

const METRICS: &str = "# HELP gvpn_probe_total probe\n# TYPE gvpn_probe_total counter\ngvpn_probe_total 7\n\
                       # TYPE gvpn_probe_gauge gauge\ngvpn_probe_gauge{session_id=\"aa\"} 1.5\n";

struct Collected {
    path: String,
    headers: String,
    body: Vec<u8>,
}

/// Accepts connections forever, answers 200 and hands each request to the returned channel.
fn collector() -> (u16, mpsc::Receiver<Collected>) {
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
            stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .expect("respond");
            let _ = tx.send(Collected {
                path: head.split_whitespace().nth(1).unwrap_or_default().to_owned(),
                headers: head.to_lowercase(),
                body: buf[head_end..].to_vec(),
            });
        }
    });
    (port, rx)
}

fn fake_ctl(dir: &Path, body: &str) -> std::path::PathBuf {
    let path = dir.join("fake-ctl.sh");
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).expect("write ctl");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    path
}

fn run(state: &Path, args: &[&str]) -> Output {
    Command::new(BIN)
        .arg("--state-dir")
        .arg(state)
        .args(args)
        .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
        .env_remove("OTEL_EXPORTER_OTLP_HEADERS")
        .env_remove("OTEL_SERVICE_NAME")
        .output()
        .expect("run binary")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn start_status_stop_forward_metrics_over_otlp() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = tmp.path().join("state");
    let ctl = fake_ctl(tmp.path(), &format!("cat <<'EOF'\n{METRICS}EOF"));
    let (port, collected) = collector();
    let endpoint = format!("http://127.0.0.1:{port}");

    // nothing is running yet
    let out = run(&state, &["status", "-o", "json"]);
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    assert_eq!(stdout(&out).trim(), r#"{"state":"stopped"}"#);

    let out = run(
        &state,
        &[
            "start",
            "--endpoint",
            &endpoint,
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
            "-o",
            "json",
        ],
    );
    assert!(out.status.success(), "start failed: {out:?}");
    let started: serde_json::Value = serde_json::from_str(stdout(&out).trim()).expect("json");
    assert_eq!(started["state"], "started");
    let pid = started["pid"].as_u64().expect("pid");

    // started, with its settings but not its credentials
    let out = run(&state, &["status", "-o", "json"]);
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    let status: serde_json::Value = serde_json::from_str(stdout(&out).trim()).expect("json");
    assert_eq!(status["state"], "started");
    assert_eq!(status["pid"].as_u64(), Some(pid));
    assert_eq!(status["service_name"], "e2e-test");
    assert_eq!(status["interval_secs"], 1);
    assert!(!stdout(&out).contains("secret"));

    // a second start is refused
    let out = run(
        &state,
        &[
            "start",
            "--endpoint",
            &endpoint,
            "--ctl-path",
            ctl.to_str().expect("utf8"),
        ],
    );
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("already started"),
        "{out:?}"
    );

    // the collector gets the metrics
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

    // stop ends the process and the state
    let out = run(&state, &["stop", "-o", "json"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(stdout(&out).trim(), r#"{"state":"stopped"}"#);
    let out = run(&state, &["status"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(stdout(&out).contains("state: stopped"));

    // stopping again is not an error
    let out = run(&state, &["stop", "-o", "json"]);
    assert!(out.status.success());
    assert_eq!(stdout(&out).trim(), r#"{"state":"not_started"}"#);
}

#[test]
fn start_refuses_a_control_binary_that_cannot_run() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let out = run(
        &tmp.path().join("state"),
        &[
            "start",
            "--endpoint",
            "http://127.0.0.1:1",
            "--ctl-path",
            "/nonexistent/gnosis_vpn-ctl",
        ],
    );
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cannot be run"),
        "{out:?}"
    );
}
