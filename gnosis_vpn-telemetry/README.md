# gnosis_vpn-telemetry

Forwards the Gnosis VPN client's metrics to an OTLP collector, as a plain foreground process. It is
for monitoring, such as end-to-end test environments or users who agree to share their telemetry.
It lives here and not in the client so the client does not carry the OTLP dependencies.

Every interval it runs `gnosis_vpn-ctl telemetry`, parses the Prometheus text that prints, and pushes
it as OTLP/HTTP protobuf (`POST <endpoint>/v1/metrics`). Counters, gauges, histograms and summaries are
all forwarded; cumulative series start at the moment the process started.

## Usage

```console
# credentials go through the environment, not the command line
# OTLP_TOKEN is base64 of user:password
export OTEL_EXPORTER_OTLP_HEADERS="Authorization=Basic ${OTLP_TOKEN}"

# test the endpoint and the credentials: one scrape and one push, then exit
gnosis_vpn-telemetry --check --endpoint https://otlp.staging.hoprnet.link

# forward until SIGTERM or Ctrl-C; logs go to stderr
gnosis_vpn-telemetry --endpoint https://otlp.staging.hoprnet.link \
    --service-name gnosis_vpn --label vm=e2e-1 --interval 15s
```

Use the scheme the collector's gateway expects: `Basic <base64 user:password>` for the gateway.
The value is sent as written, so use a plain space, not `%20`.

Only OTLP/HTTP is supported, so the endpoint is the collector's HTTP port (`4318`, or the HTTPS gateway in
front of it). gRPC (port `4317`) is not supported. To feed a gRPC-only collector, point this tool at an
OpenTelemetry Collector with an `otlp` HTTP receiver and a gRPC exporter.

It refuses to run when `gnosis_vpn-ctl` cannot be run (exit `69`). Run it as the same user that runs
`gnosis_vpn-ctl`.

| Option                  | Env                           | Meaning                                                                             |
| ----------------------- | ----------------------------- | ----------------------------------------------------------------------------------- |
| `-e, --endpoint`        | `OTEL_EXPORTER_OTLP_ENDPOINT` | Collector base URL. `/v1/metrics` is appended unless it is already there. Required. |
| `-n, --service-name`    | `OTEL_SERVICE_NAME`           | `service.name` resource attribute. Default `gnosis_vpn`.                            |
| `-l, --label KEY=VALUE` |                               | Extra resource attribute; repeatable.                                               |
| `--header KEY=VALUE`    | `OTEL_EXPORTER_OTLP_HEADERS`  | Extra HTTP header, for authentication; repeatable, comma separated in the env var.  |
| `-i, --interval`        |                               | Time between scrapes, default `15s`.                                                |
| `--timeout`             |                               | Deadline for one scrape and for one push, default `10s`.                            |
| `--ctl-path`            | `GNOSISVPN_CTL_BINARY`        | The control binary, default `gnosis_vpn-ctl` from `PATH`.                           |
| `-s, --socket-path`     |                               | Client socket, handed to `gnosis_vpn-ctl --socket-path`.                            |
| `--check`               |                               | Scrape once and push once, print the outcome and exit.                              |

Arguments are visible in the process list: pass credentials through `OTEL_EXPORTER_OTLP_HEADERS`.
Set `RUST_LOG=debug` to also log every successful push.

## How it runs

- One process, in the foreground, no files: no pid file, lock or state directory. A service manager starts it,
  restarts it and stops it with SIGTERM; running two is the manager's concern.
- Logs go to stderr (journald under systemd). A failing scrape or push is logged once, with the HTTP status and
  the start of the collector's answer, and retried every interval; the recovery is logged too. Nothing is queued:
  the next push carries the current values.
- `--check` exits `0` on success and `69` when the scrape or the push fails; the error says which, for example
  `the collector answered 401 Unauthorized: …`.

## As a service

Keep the credentials in a file only the service user can read, not in the unit.

### systemd (Linux)

`/etc/gnosisvpn/telemetry.env`, mode `0600`, owned by the user that runs the client:

```ini
OTEL_EXPORTER_OTLP_ENDPOINT=https://otlp.staging.hoprnet.link
OTEL_EXPORTER_OTLP_HEADERS="Authorization=Basic <base64 user:password>"
```

`/etc/systemd/system/gnosis_vpn-telemetry.service`:

```ini
[Unit]
Description=Gnosis VPN telemetry forwarder
Wants=network-online.target
# also order it after the client's own unit, whatever it is called on your system
After=network-online.target

[Service]
User=gnosisvpn
EnvironmentFile=/etc/gnosisvpn/telemetry.env
ExecStart=/usr/local/bin/gnosis_vpn-telemetry --service-name gnosis_vpn --label vm=e2e-1 --interval 15s
Restart=on-failure
RestartSec=10
# the loop only reads metrics and talks to the collector
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
PrivateTmp=true

[Install]
WantedBy=multi-user.target
```

```console
$ sudo systemctl daemon-reload && sudo systemctl enable --now gnosis_vpn-telemetry
$ systemctl status gnosis_vpn-telemetry    # running or not
$ journalctl -u gnosis_vpn-telemetry -f    # why a push fails
```

If `gnosis_vpn-ctl` needs the client's socket under a path the sandbox hides, drop `ProtectSystem` and
`ProtectHome` or pass `--socket-path`. For a test run without a unit file:
`systemd-run --unit gvpn-telemetry --setenv=OTEL_EXPORTER_OTLP_HEADERS=… gnosis_vpn-telemetry --endpoint …`.

### launchd (macOS)

`~/Library/LaunchAgents/org.gnosisvpn.telemetry.plist`, mode `0600` because it holds the token, as the user
that runs the client:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>org.gnosisvpn.telemetry</string>
  <key>ProgramArguments</key>
  <array>
    <string>/usr/local/bin/gnosis_vpn-telemetry</string>
    <string>--service-name</string>
    <string>gnosis_vpn</string>
    <string>--interval</string>
    <string>15s</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>OTEL_EXPORTER_OTLP_ENDPOINT</key>
    <string>https://otlp.staging.hoprnet.link</string>
    <key>OTEL_EXPORTER_OTLP_HEADERS</key>
    <string>Authorization=Basic &lt;base64 user:password&gt;</string>
    <!-- launchd's PATH is short: say where gnosis_vpn-ctl is -->
    <key>GNOSISVPN_CTL_BINARY</key>
    <string>/usr/local/bin/gnosis_vpn-ctl</string>
  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ThrottleInterval</key>
  <integer>10</integer>
  <key>StandardErrorPath</key>
  <string>/tmp/gnosis_vpn-telemetry.log</string>
</dict>
</plist>
```

```console
$ chmod 600 ~/Library/LaunchAgents/org.gnosisvpn.telemetry.plist
$ launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/org.gnosisvpn.telemetry.plist
$ launchctl print gui/$(id -u)/org.gnosisvpn.telemetry | head    # running or not
$ tail -f /tmp/gnosis_vpn-telemetry.log                          # why a push fails
$ launchctl bootout gui/$(id -u)/org.gnosisvpn.telemetry         # stop and unload
```

## The killswitch

This process talks to the collector from the machine the client runs on, so the client's killswitch applies.
A collector on a private address (`10/8`, `172.16/12`, `192.168/16`, link-local) stays reachable while the
killswitch is armed unless `lan_lockdown = true`. Any other collector is blocked until the tunnel is up and then
reached through it.
