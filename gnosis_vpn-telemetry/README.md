# gnosis_vpn-telemetry

Forwards the Gnosis VPN client's metrics to an OTLP collector, from a background process. It is
for monitoring, such as end-to-end test environments or users who agree to share their telemetry.
It lives here and not in the client so the client does not carry the OTLP dependencies.

Every interval it runs `gnosis_vpn-ctl telemetry`, parses the Prometheus text that prints, and pushes
it as OTLP/HTTP protobuf (`POST <endpoint>/v1/metrics`). Counters, gauges, histograms and summaries are
all forwarded; cumulative series start at the moment the process started.

## Usage

```console
# start forwarding in the background
gnosis_vpn-telemetry start --endpoint http://collector:4318 \
    --service-name gnosis_vpn --label vm=e2e-1 --interval 15s

gnosis_vpn-telemetry status
gnosis_vpn-telemetry stop
```

`start` returns once the background process is up; it refuses to start a second one and refuses a
`gnosis_vpn-ctl` it cannot run. Run it as the same user that runs `gnosis_vpn-ctl`.

| Option                  | Env                             | Meaning                                                                                                                       |
| ----------------------- | ------------------------------- | ----------------------------------------------------------------------------------------------------------------------------- |
| `-e, --endpoint`        | `OTEL_EXPORTER_OTLP_ENDPOINT`   | Collector base URL. `/v1/metrics` is appended unless it is already there. Required.                                           |
| `-n, --service-name`    | `OTEL_SERVICE_NAME`             | `service.name` resource attribute. Default `gnosis_vpn`.                                                                      |
| `-l, --label KEY=VALUE` |                                 | Extra resource attribute; repeatable.                                                                                         |
| `--header KEY=VALUE`    | `OTEL_EXPORTER_OTLP_HEADERS`    | Extra HTTP header, for authentication; repeatable, comma separated in the env var.                                            |
| `-i, --interval`        |                                 | Time between scrapes, default `15s`.                                                                                          |
| `--timeout`             |                                 | Deadline for one scrape and for one push, default `10s`.                                                                      |
| `--ctl-path`            | `GNOSISVPN_CTL_BINARY`          | The control binary, default `gnosis_vpn-ctl` from `PATH`.                                                                     |
| `-s, --socket-path`     |                                 | Client socket, handed to `gnosis_vpn-ctl --socket-path`.                                                                      |
| `--foreground`          |                                 | Run in the foreground instead of detaching, for a service manager or a container.                                             |
| `--state-dir`           | `GNOSISVPN_TELEMETRY_STATE_DIR` | Where the lock, state and log live. Default `$XDG_STATE_HOME/gnosisvpn/telemetry`, else `~/.local/state/gnosisvpn/telemetry`. |

Arguments are visible in the process list: pass credentials through `OTEL_EXPORTER_OTLP_HEADERS`.

## Status

```console
$ gnosis_vpn-telemetry status
state: started
pid: 4242
started: 2026-12-21T10:00:00Z (running for 5m)
endpoint: http://collector:4318/v1/metrics
service: gnosis_vpn
interval: 15s
```

`status` exits `0` when started and `3` when stopped. With `-o json` every command prints one JSON line,
such as `{"state":"started","pid":4242,"started_at":"…","endpoint":"…","service_name":"…","interval_secs":15}`
or `{"state":"stopped"}`. `stop` answers `{"state":"stopped"}`, or `{"state":"not_started"}` when
there was nothing to stop, and exits `0` either way. Credentials are never stored or shown.

## How it runs

- The background process is this binary again, started with `--foreground`, in its own process group,
  logging to `telemetry.log` in the state directory (replaced on every start).
- It holds an exclusive lock on `telemetry.lock` while it lives, and "started" means "the lock is held". A crash
  therefore cannot leave a stale "started", and a reused pid cannot fake one. `state.json` only describes the
  running process.
- `stop` sends SIGTERM and waits for the lock to be released.
- A scrape or push that fails is logged once and retried every interval, and logged again when it recovers.
  Nothing is queued: the next push carries the current values.

## The killswitch

This process talks to the collector from the machine the client runs on, so the client's killswitch applies.
A collector on a private address (`10/8`, `172.16/12`, `192.168/16`, link-local) stays reachable while the
killswitch is armed unless `lan_lockdown = true`. Any other collector is blocked until the tunnel is up and then
reached through it.
