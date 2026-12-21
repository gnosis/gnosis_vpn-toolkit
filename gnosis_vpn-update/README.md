# gnosis_vpn-update

Self-updater for the Gnosis VPN client. Spawned as root by `gnosis_vpn-app`
(`sudo -n /usr/local/bin/gnosis_vpn-update update ...`); emits NDJSON statuses
(`Checking | Downloading | Installing | Completed | Failed`) on stdout. While
downloading it adds one `{"DownloadProgress":{"percent":34}}`
line per whole percent; a download restarted from byte 0 drops back. An
`update` run also appends its log to `/Library/Logs/GnosisVPN/updates.log`,
which the app's log export includes. See the module docs in `src/` for the
engine details.

`download` (no root) and `install --file <path>` (root) are the two halves of
`update`: the first ends in `{"Downloaded":{"version":…,"path":…}}`, the second
copies that file into the root-only cache and installs it offline, after
checking its pkg signature and the version recorded inside it.

`check-update` instead prints a single object — the checked `channel`, the
gated `outcome`, the `end_of_life` covering the installed version (omitted when
none does), and the update `manifest` with every channel entry (stable,
snapshot, experimental) minus their raw `end_of_life` lists — so the app can
render the complete release picture from one invocation.

The install engine is **macOS-only**: `check-update` and `version` work the same
on Linux, but `update`, `download` and `install` there refuse immediately and
print the apt commands instead (`update::MANUAL_UPDATE_HINT`, kept in step with the app's
`HowToUpdateModal.tsx`).

## assets/

### `update-loader.applescript`

While `installer(8)` runs, the pkg preinstall has already killed the
"Gnosis VPN.app" UI and the postinstall only relaunches it at the very end, so
the updater shows a small loader window for the duration of the install
(`src/update/loader.rs`). At compile time `build.rs` runs `osacompile` on this
script and zips the resulting `GnosisVPNUpdateLoader.app` applet bundle with
`zip -X` (into `OUT_DIR`, with pinned mtimes so builds stay reproducible); the
zip is embedded into the binary with `include_bytes!`, extracted to a temp dir
at install time, and launched into the console user's GUI session.

The loader must never depend on the updater surviving the install: on an
app-triggered update the pkg preinstall kills the app that spawned the
updater, which can take the updater down with it before it signals the
loader. The loader polls `/Library/Application Support/GnosisVPN/installer/update_status`
(written as `updating <updater pid>`) every 0.2 s and quits on the first of:

1. the status file contains `done` (written by `dismiss`);
2. the client app (bundle id `com.gnosisvpn.gnosisvpnclient`) was observed
   gone and is running again — the postinstall relaunched it;
3. the status file has been missing for ~2 s — the updater already cleaned up;
4. the updater pid is dead and no `installer(8)` is running (checked every
   ~2 s, two strikes) — orphaned by a failed install;
5. a ~120 s self-timeout, so it can never linger.

For `install --no-launch` the status line is `updating <updater pid> no-launch`.
The loader reads it once at start and replaces "The app will reopen when the
update finishes." with "Gnosis VPN will stay closed when the update finishes."
The app never comes back in that run, so the window closes on `done`.

Because `osacompile` and `zip` are macOS system tools (`/usr/bin`), the
crate builds only on macOS hosts — which the toolkit requires anyway. Inside
`nix build` this works because Nix on darwin runs with `sandbox = false`.

Constraints when touching the loader:

- Neither the bundle name nor any path it runs from may contain the substring
  `Gnosis VPN` (with the space): the pkg preinstall runs
  `pkill -f "Gnosis VPN"` and would kill the loader mid-install. For the same
  reason, app-presence checks stay in-process (`NSRunningApplication` via
  AppleScriptObjC) — never shell out with `Gnosis VPN` on a command line.
- The `appBundleId` property must track the Tauri `identifier` of
  `gnosis_vpn-app` (`com.gnosisvpn.gnosisvpnclient`).
- The bundle stays unsigned; it must only ever be written by this (root)
  process, never downloaded, so it carries no quarantine attribute and
  Gatekeeper does not assess it.

### `gnosisvpn-public-key.asc`

PGP key for manifest verification (currently stubbed, same gap as the client).

## Nix

All files under `assets/` that the build reads (including
`update-loader.applescript`, consumed by `build.rs`) must be listed in
`nix/toolkit.nix` `sources.*.extraFiles`, and must be git-tracked — the flake
sandbox silently omits untracked files.
