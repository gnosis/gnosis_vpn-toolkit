//! Update install engine.
//!
//! Ported from `gnosis_vpn-lib::update`, decoupled from the root daemon and the
//! socket IPC. The engine ([`spawn_engine`]) drives the
//! download → verify → install pipeline and emits [`UpdateStatus`] on a tokio
//! mpsc channel; the binary forwards each status to stdout as newline-delimited
//! JSON (see `gnosis_vpn_toolkit_common::output`) instead of over a socket.
//!
//! The engine downloads a `.pkg`, verifies its SHA-256 and signature, and runs `installer(8)`. macOS only.
//! [`EngineMode`] picks the whole pipeline or one half: an unprivileged download, then a root install of that file.

mod download;
#[cfg(target_os = "macos")]
pub mod loader;
pub mod paths;
#[cfg(target_os = "macos")]
pub mod self_update;

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[cfg(test)]
use bytesize::ByteSize;
use reqwest::Client;
use rustix::fs::{FileType, Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::fs::OpenOptions;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

use crate::manifest::{self, Channel, ChannelRelease, EndOfLife, Manifest};

/// Shown when there is no install engine. Copied from the app's "How to update"
/// modal and the installer's apt path — keep the three in step.
pub const MANUAL_UPDATE_HINT: &str = "Automatic updates are macOS-only. \
Run the following in a terminal to update Gnosis VPN on Linux:\n\
sudo apt-get update\n\
sudo apt-get install -y gnosisvpn";

/// Install-gate failure modes — distinct from `manifest::Error`, which covers
/// the manifest-fetch path. These are the rejection reasons that apply *after*
/// a manifest is in hand and we're deciding whether a specific `ChannelRelease`
/// should be installed on this host.
#[derive(Debug, thiserror::Error)]
pub enum GateError {
    #[error("Channel {0} has no release in this manifest")]
    NoReleaseForChannel(Channel),
    #[error("Candidate {candidate} requires app {required} (have {current}); upgrade to an intermediate first")]
    AppTooOld {
        current: String,
        required: String,
        candidate: String,
    },
    #[error("Candidate {candidate} is older than installed {current}; pass --allow-downgrade to override")]
    Downgrade { current: String, candidate: String },
    #[error("Candidate {candidate} is already installed")]
    AlreadyInstalled { candidate: String },
}

// Kept at this path for the engine's callers; the reader itself is toolkit-wide.
pub use gnosis_vpn_toolkit_common::package_version::read_installed_version;

/// SemVer 2.0.0 precedence; build metadata is ignored.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    match (semver::Version::parse(a).ok(), semver::Version::parse(b).ok()) {
        (Some(a), Some(b)) => a.cmp_precedence(&b),
        // Legacy YYYY.MM.DD+build.HHMMSS is zero-padded, so string order is chronological.
        (None, None) => a.cmp(b),
        // Unparseable (legacy, garbage) sorts below every valid version.
        (a, b) => a.is_some().cmp(&b.is_some()),
    }
}

/// Infer the channel: plain `X.Y.Z` is stable, an `experimental` segment experimental,
/// anything else (prerelease, timestamp, build metadata) snapshot; `+` is slugged to `-`.
pub fn channel_of_version(version: &str) -> Channel {
    if version.split(['.', '-', '+']).any(|part| part == EXPERIMENTAL_SEGMENT) {
        return Channel::Experimental;
    }
    let is_plain_release = !version.is_empty()
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    if is_plain_release {
        Channel::Stable
    } else {
        Channel::Snapshot
    }
}

/// The version segment the publishing pipeline appends to experimental builds.
const EXPERIMENTAL_SEGMENT: &str = "experimental";

/// The earliest-ending EOL entry covering `current_version`, if any. Entries come
/// from the installed version's own channel, since they use its version scheme.
pub fn end_of_life_for(manifest: &Manifest, current_version: &str) -> Option<EndOfLife> {
    let channel = channel_of_version(current_version);
    manifest
        .pick(channel)?
        .end_of_life
        .iter()
        .filter(|eol| channel_of_version(&eol.version) == channel)
        .filter(|eol| compare_versions(current_version, &eol.version) != Ordering::Greater)
        .min_by_key(|eol| eol.ends_at)
        .cloned()
}

/// Validate a candidate release against the installed version. Cross-channel
/// switches skip every gate (incomparable schemes); `min_os_version` is not read.
pub fn ensure_installable(
    release: &ChannelRelease,
    current_app_version: &str,
    target_channel: Channel,
    allow_downgrade: bool,
) -> Result<Ordering, GateError> {
    let is_same_channel = channel_of_version(current_app_version) == target_channel;
    if is_same_channel && compare_versions(current_app_version, &release.min_app_version) == Ordering::Less {
        return Err(GateError::AppTooOld {
            current: current_app_version.to_string(),
            required: release.min_app_version.clone(),
            candidate: release.version.clone(),
        });
    }
    ensure_version_change(&release.version, current_app_version, target_channel, allow_downgrade)
}

/// The part of [`ensure_installable`] that needs only the candidate's version, so it also gates a pkg without a manifest.
pub fn ensure_version_change(
    candidate: &str,
    current_app_version: &str,
    target_channel: Channel,
    allow_downgrade: bool,
) -> Result<Ordering, GateError> {
    let ordering = compare_versions(candidate, current_app_version);
    if channel_of_version(current_app_version) != target_channel {
        return Ok(ordering);
    }

    match ordering {
        Ordering::Equal => Err(GateError::AlreadyInstalled {
            candidate: candidate.to_string(),
        }),
        Ordering::Less if !allow_downgrade => Err(GateError::Downgrade {
            current: current_app_version.to_string(),
            candidate: candidate.to_string(),
        }),
        _ => Ok(ordering),
    }
}

/// Stage labels carried by `UpdateStatus::Failed`. Mirrors the high-level
/// phases the engine moves through.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum UpdateStage {
    Check,
    Download,
    Verify,
    Install,
}

impl std::fmt::Display for UpdateStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpdateStage::Check => f.write_str("check"),
            UpdateStage::Download => f.write_str("download"),
            UpdateStage::Verify => f.write_str("verify"),
            UpdateStage::Install => f.write_str("install"),
        }
    }
}

/// Streaming status emitted by the install engine: phase markers
/// `Checking → Downloading → Installing`, then a terminal `Completed`/`Failed`.
/// `DownloadProgress` lines follow `Downloading`, one per whole percent.
/// A download-only run ends in `Downloaded` instead and never reaches `Installing`.
///
/// Rich release info (target version, notes, size) is available from the
/// separate `check-update` command ([`CheckOutcome::Available`]), not from
/// this stream. The download-finished moment is signalled by the arrival of
/// `Installing`.
///
/// Serialized to stdout as one JSON object per line.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum UpdateStatus {
    /// Looking for an applicable update (manifest fetch + integrity check).
    Checking,
    /// The update download has started.
    Downloading,
    /// Its own variant so a consumer that predates it still parses `Downloading`.
    DownloadProgress { percent: u8 },
    /// Download finished; the platform installer is now running.
    Installing,
    /// Terminal success — the newly installed version.
    Completed { new_version: String },
    /// Terminal success of a download-only run; `path` is what `install --file` takes.
    Downloaded { version: String, path: PathBuf },
    /// Terminal failure at `stage`.
    Failed { stage: UpdateStage, error: String },
}

impl UpdateStatus {
    /// `true` if no further status will follow this one (channel will close).
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            UpdateStatus::Completed { .. } | UpdateStatus::Downloaded { .. } | UpdateStatus::Failed { .. }
        )
    }

    /// `true` for a `Failed` terminal status (used to pick a process exit code).
    pub fn is_failure(&self) -> bool {
        matches!(self, UpdateStatus::Failed { .. })
    }
}

impl std::fmt::Display for UpdateStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpdateStatus::Checking => f.write_str("checking for updates"),
            UpdateStatus::Downloading => f.write_str("downloading update"),
            UpdateStatus::DownloadProgress { percent } => write!(f, "downloading update: {percent}%"),
            UpdateStatus::Installing => f.write_str("installing update"),
            UpdateStatus::Completed { new_version } => write!(f, "completed: {new_version}"),
            UpdateStatus::Downloaded { version, path } => write!(f, "downloaded: {version} at {}", path.display()),
            UpdateStatus::Failed { stage, error } => write!(f, "failed at {stage}: {error}"),
        }
    }
}

/// The gated decision a `check-update` run arrived at, carried inside
/// [`CheckResult`]. Serialized with serde's externally-tagged encoding.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum CheckOutcome {
    UpToDate {
        current: String,
    },
    Available {
        current: String,
        release: Box<ChannelRelease>,
    },
    /// Names `current` like the two above, so a consumer can tell when the verdict went stale.
    NoReleaseForChannel {
        current: String,
        channel: Channel,
    },
    IntegrityError(String),
    Error(String),
}

/// One `check-update` result. `manifest` carries every channel, and is absent only
/// when the fetch produced none — a consumer should keep its last one then.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CheckResult {
    /// Channel that was checked: the `--channel` value, or the channel inferred
    /// from the installed version (see [`channel_of_version`]).
    pub channel: Channel,
    pub outcome: CheckOutcome,
    /// Present only when the installed version is covered, see [`end_of_life_for`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_of_life: Option<EndOfLife>,
    /// `default` is required alongside `skip_serializing_if` so the type still
    /// deserializes when the key is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<manifest::Manifest>,
}

impl std::fmt::Display for CheckResult {
    /// The decision, the installed package version and the channel it was
    /// checked on — plus the end of life when the installed version is covered,
    /// and the chosen channel's changelog when one is offered.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.outcome {
            CheckOutcome::Available { current, release } => {
                writeln!(f, "Update needed to {}", release.version)?;
                writeln!(f, "Current installed version: {current}")?;
                write!(f, "Channel: {}", self.channel.title())
            }
            CheckOutcome::UpToDate { current } => {
                writeln!(f, "Currently on latest version")?;
                writeln!(f, "Current installed version: {current}")?;
                write!(f, "Channel: {}", self.channel.title())
            }
            CheckOutcome::NoReleaseForChannel { current, channel } => {
                writeln!(f, "No release published on {}", channel.title())?;
                write!(f, "Current installed version: {current}")
            }
            CheckOutcome::IntegrityError(e) => write!(f, "Integrity error: {e}"),
            CheckOutcome::Error(e) => write!(f, "Error: {e}"),
        }?;
        // Ahead of the changelog, which can run to many lines.
        if let Some(eol) = &self.end_of_life {
            write!(f, "\nEnd of life: {}", eol.ends_at)?;
            if !eol.reason.trim().is_empty() {
                write!(f, "\nReason: {}", eol.reason.trim())?;
            }
        }
        if let CheckOutcome::Available { release, .. } = &self.outcome {
            // Only stable carries notes today; an empty label reads as a bug.
            let notes = release.release_notes.trim();
            if !notes.is_empty() {
                write!(f, "\nChangelog: {notes}")?;
            }
        }
        Ok(())
    }
}

/// Decide whether `channel` has an update over `current_version`; the VPN is the caller's call.
pub async fn check(client: &Client, channel: Channel, current_version: &str) -> CheckResult {
    let bare = |outcome| CheckResult {
        channel,
        outcome,
        end_of_life: None,
        manifest: None,
    };

    let manifest = match manifest::download(client, channel).await {
        Ok(m) => m,
        Err(manifest::Error::Integrity(msg)) => return bare(CheckOutcome::IntegrityError(msg)),
        Err(e) => return bare(CheckOutcome::Error(e.to_string())),
    };

    // `pick` borrows `manifest`; cloning the candidate ends that borrow so the
    // whole manifest can be moved into the result below.
    let outcome = match manifest.pick(channel).cloned() {
        None => CheckOutcome::NoReleaseForChannel {
            current: current_version.to_string(),
            channel,
        },
        Some(release) => match ensure_installable(&release, current_version, channel, false) {
            Ok(_) => CheckOutcome::Available {
                current: current_version.to_string(),
                release: Box::new(release),
            },
            Err(GateError::AlreadyInstalled { .. }) | Err(GateError::Downgrade { .. }) => CheckOutcome::UpToDate {
                current: current_version.to_string(),
            },
            // `AppTooOld` is the one post-fetch rejection still reported as a
            // bare error; the manifest rides along regardless.
            Err(e) => CheckOutcome::Error(e.to_string()),
        },
    };

    CheckResult {
        channel,
        outcome,
        end_of_life: end_of_life_for(&manifest, current_version),
        manifest: Some(manifest),
    }
}

/// Engine input. Constructed by the binary before spawning the engine task.
#[derive(Clone, Debug)]
pub struct EngineInput {
    /// HTTPS client to use for manifest + artifact fetch.
    pub client: Client,
    /// Channel to install from.
    pub channel: Channel,
    /// Whether to permit installing an older release.
    pub allow_downgrade: bool,
    /// Currently-installed app version (from the installer's version file).
    pub current_app_version: String,
    /// Where the artifact lands: root-owned, except for [`EngineMode::Download`], which uses the caller's own cache.
    pub download_dir: PathBuf,
    /// Optional path to write `last_update_attempt.json` to.
    pub attempt_state_path: Option<PathBuf>,
    /// Optional audit log path; appended to on every terminal status.
    pub audit_log_path: Option<PathBuf>,
}

/// Which part of the pipeline a run drives.
#[derive(Clone, Debug)]
pub enum EngineMode {
    /// Download and install in one root run.
    Update,
    /// Download and verify only, ending in `Downloaded`. Needs no privileges.
    Download,
    /// Install a file an earlier `Download` run produced, without touching the network. Root.
    Install {
        file: PathBuf,
        /// Tell the pkg not to reopen the app.
        no_launch: bool,
    },
}

/// Spawn the install engine task and return an `mpsc::Receiver` that yields
/// each `UpdateStatus` until terminal, then closes.
///
/// [`EngineMode::Update`] emits this coarse sequence:
/// 1. `Checking` → resolve what to install (manifest fetch + integrity; SHA
///    only for now, PGP TODO)
/// 2. `Downloading` → the `.pkg` download has started, then `DownloadProgress`
///    per whole percent, followed by a silent SHA-256 and pkg signature verify
/// 3. `Installing` → download finished, `installer(8)` running
/// 4. terminal `Completed { new_version }`
///
/// [`EngineMode::Download`] stops after step 2 with `Downloaded { version, path }`,
/// skipping `Downloading` when a verified copy is already there;
/// [`EngineMode::Install`] skips step 2 and fetches no manifest: `Checking`
/// covers the file's signature and the version recorded inside it.
///
/// On any failure the engine emits `Failed { stage, error }` and stops. The
/// `stage` may be finer-grained than the status stream (e.g. `Verify` on a
/// SHA mismatch).
pub fn spawn_engine(input: EngineInput, mode: EngineMode) -> mpsc::Receiver<UpdateStatus> {
    let (tx, rx) = mpsc::channel(32);
    tokio::spawn(async move { run_engine(input, mode, tx).await });
    rx
}

/// [`spawn_engine`] for the whole pipeline.
pub fn install_engine(input: EngineInput) -> mpsc::Receiver<UpdateStatus> {
    spawn_engine(input, EngineMode::Update)
}

async fn run_engine(input: EngineInput, mode: EngineMode, tx: mpsc::Sender<UpdateStatus>) {
    let outcome = match &mode {
        EngineMode::Update => drive_update(&input, &tx).await,
        EngineMode::Download => drive_download(&input, &tx).await,
        EngineMode::Install { file, no_launch } => drive_install(&input, file, *no_launch, &tx).await,
    };
    let (last, updater_version) = match outcome {
        Ok(EngineOutcome::Installed {
            version,
            updater_version,
        }) => (UpdateStatus::Completed { new_version: version }, updater_version),
        Ok(EngineOutcome::Downloaded { version, path }) => (UpdateStatus::Downloaded { version, path }, None),
        Err((stage, error)) => (UpdateStatus::Failed { stage, error }, None),
    };
    persist_attempt(&input, &last).await;
    audit_log(&input, &last, updater_version.as_deref()).await;
    let _ = tx.send(last).await;
}

enum EngineOutcome {
    /// The installed release version, plus the new on-disk updater binary's
    /// own `version` output when the post-install self-update probe succeeded
    /// (see `self_update`) — recorded in the audit log as proof the updater
    /// replaced itself.
    Installed {
        version: String,
        updater_version: Option<String>,
    },
    Downloaded {
        version: String,
        path: PathBuf,
    },
}

type StageError = (UpdateStage, String);

enum ResolveError {
    Manifest(String),
    Gate(GateError),
}

impl From<ResolveError> for StageError {
    fn from(e: ResolveError) -> Self {
        let error = match e {
            ResolveError::Manifest(error) => error,
            ResolveError::Gate(gate) => gate.to_string(),
        };
        (UpdateStage::Check, error)
    }
}

/// Fetch the manifest and gate its release for `input.channel` against the installed version.
async fn resolve_release(input: &EngineInput, tx: &mpsc::Sender<UpdateStatus>) -> Result<ChannelRelease, ResolveError> {
    let _ = tx.send(UpdateStatus::Checking).await;

    let manifest = manifest::download(&input.client, input.channel)
        .await
        .map_err(|e| ResolveError::Manifest(e.to_string()))?;

    let release = manifest
        .pick(input.channel)
        .cloned()
        .ok_or(ResolveError::Gate(GateError::NoReleaseForChannel(input.channel)))?;

    ensure_installable(
        &release,
        &input.current_app_version,
        input.channel,
        input.allow_downgrade,
    )
    .map_err(ResolveError::Gate)?;

    Ok(release)
}

async fn drive_update(input: &EngineInput, tx: &mpsc::Sender<UpdateStatus>) -> Result<EngineOutcome, StageError> {
    let release = resolve_release(input, tx).await?;
    let artifact_path = fetch_verified(input, &release, tx).await?;
    install_verified(&artifact_path, release.version, false, tx).await
}

async fn drive_download(input: &EngineInput, tx: &mpsc::Sender<UpdateStatus>) -> Result<EngineOutcome, StageError> {
    let release = match resolve_release(input, tx).await {
        Ok(release) => release,
        Err(e) => {
            // Nothing left to install, so an earlier download is dead weight; a failed fetch proves nothing.
            if matches!(e, ResolveError::Gate(_)) {
                purge_except(&input.download_dir, None).await;
            }
            return Err(e.into());
        }
    };

    let filename = safe_artifact_filename(&release.download_url).ok_or_else(|| {
        (
            UpdateStage::Download,
            DownloadError::InvalidFilename(release.download_url.to_string()).to_string(),
        )
    })?;
    purge_except(&input.download_dir, Some(&filename)).await;

    let cached = input.download_dir.join(&filename);
    let path = if is_regular_file(&cached).await && verify_artifact(&cached, &release).await.is_ok() {
        tracing::info!(path = %cached.display(), "verified download already present — not downloading again");
        cached
    } else {
        fetch_verified(input, &release, tx).await?
    };

    Ok(EngineOutcome::Downloaded {
        version: release.version,
        path,
    })
}

async fn drive_install(
    input: &EngineInput,
    file: &Path,
    no_launch: bool,
    tx: &mpsc::Sender<UpdateStatus>,
) -> Result<EngineOutcome, StageError> {
    let _ = tx.send(UpdateStatus::Checking).await;

    let artifact_path = stage_download(file, &input.download_dir)
        .await
        .map_err(|e| (UpdateStage::Download, e.to_string()))?;
    let version = match inspect_package(&artifact_path, input).await {
        Ok(version) => version,
        Err(e) => {
            remove_leftover(&artifact_path).await;
            return Err(e);
        }
    };
    install_verified(&artifact_path, version, no_launch, tx).await
}

/// The manifest checks done offline: the signature proves the pkg is ours, the version signed into it feeds the gate.
async fn inspect_package(path: &Path, input: &EngineInput) -> Result<String, StageError> {
    install_platform::verify_signature(path)
        .await
        .map_err(|e| (UpdateStage::Verify, e))?;
    let version = install_platform::package_version(path)
        .await
        .map_err(|e| (UpdateStage::Verify, e))?;
    ensure_version_change(
        &version,
        &input.current_app_version,
        input.channel,
        input.allow_downgrade,
    )
    .map_err(|e| (UpdateStage::Check, e.to_string()))?;
    Ok(version)
}

/// Download the release into `input.download_dir` and verify it; a file that fails either step is removed.
async fn fetch_verified(
    input: &EngineInput,
    release: &ChannelRelease,
    tx: &mpsc::Sender<UpdateStatus>,
) -> Result<PathBuf, StageError> {
    let _ = tx.send(UpdateStatus::Downloading).await;

    let artifact_path = download_artifact(input, release, tx)
        .await
        .map_err(|e| (UpdateStage::Download, e.to_string()))?;
    verify_artifact(&artifact_path, release).await?;
    Ok(artifact_path)
}

/// SHA-256, then the pkg signature: installer(8) skips Gatekeeper, so an unsigned pkg would install as root.
async fn verify_artifact(path: &Path, release: &ChannelRelease) -> Result<(), StageError> {
    let verified = match verify_sha256(path, release).await {
        Ok(()) => install_platform::verify_signature(path).await,
        mismatch => mismatch,
    };
    if let Err(e) = verified {
        remove_leftover(path).await;
        return Err((UpdateStage::Verify, e));
    }
    Ok(())
}

/// Run the platform installer on an artifact that passed verification.
async fn install_verified(
    artifact_path: &Path,
    version: String,
    no_launch: bool,
    tx: &mpsc::Sender<UpdateStatus>,
) -> Result<EngineOutcome, StageError> {
    // From here on the install must run to completion: on an app-triggered
    // update the pkg preinstall kills the app that spawned this process and
    // the collateral signals must not take the updater down mid-install —
    // a half-applied install is worse than an ignored signal, and dying here
    // orphans the loader window, skips the self-update settling, and loses
    // the attempt/audit records. The process exits naturally right after the
    // engine finishes, so the dispositions are never restored.
    #[cfg(target_os = "macos")]
    shield_from_termination();

    // Show the loader window before announcing `Installing`. It must be
    // dismissed on every path out of the install — success and failure alike —
    // so no `?`/early return is allowed between here and `dismiss` below.
    #[cfg(target_os = "macos")]
    let loader = loader::show(no_launch).await;

    let _ = tx.send(UpdateStatus::Installing).await;

    // Rename the running binary aside so the pkg payload's new updater lands
    // instead of failing to overwrite the running Mach-O.
    #[cfg(target_os = "macos")]
    let aside = self_update::rename_aside();

    let install_result = install_platform::install(artifact_path, no_launch).await;

    // Dismiss as soon as installer(8) returns: on CLI installs the postinstall
    // relaunches the app *mid-postinstall* — before installer(8) even exits —
    // and the self-update probe below can stall for seconds on the fresh
    // binary's first exec (Gatekeeper). The loader must not outlive the app's
    // reappearance any longer than it has to.
    #[cfg(target_os = "macos")]
    loader::dismiss(loader).await;

    // Settle the rename-aside on both outcomes (failure restores the old
    // binary) — which is why `install_result` is not `?`-ed until after it.
    #[cfg(target_os = "macos")]
    let updater_version = self_update::finish(aside, install_result.is_ok()).await;
    #[cfg(target_os = "linux")]
    let updater_version = None;

    install_result.map_err(|e| (UpdateStage::Install, e))?;
    // The download is cache: nothing reads it after a successful install.
    remove_leftover(artifact_path).await;
    Ok(EngineOutcome::Installed {
        version,
        updater_version,
    })
}

async fn remove_leftover(path: &std::path::Path) {
    if let Err(e) = tokio::fs::remove_file(path).await {
        tracing::debug!(path = %path.display(), error = %e, "cannot remove install leftover");
    }
}

async fn is_regular_file(path: &Path) -> bool {
    tokio::fs::symlink_metadata(path).await.is_ok_and(|meta| meta.is_file())
}

/// Best-effort removal of every file in `dir` but `keep`: installers of releases that are no longer offered.
async fn purge_except(dir: &Path, keep: Option<&str>) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if keep.is_some_and(|keep| entry.file_name() == keep) {
            continue;
        }
        remove_leftover(&entry.path()).await;
    }
}

/// Ignore SIGTERM/SIGINT/SIGHUP for the rest of the process's life. `SIG_IGN`
/// dispositions are process-wide and inherited-safe (no handler code runs, so
/// this is compatible with `panic = "abort"`); SIGKILL cannot be shielded —
/// the loader applet's own exit conditions cover that case.
#[cfg(target_os = "macos")]
fn shield_from_termination() {
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
    }
}

#[derive(Debug, thiserror::Error)]
enum DownloadError {
    #[error("http: {0}")]
    Http(#[from] reqwest::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("not enough disk space: need {needed}, free {free}")]
    InsufficientSpace { needed: u64, free: u64 },
    #[error("download path is a symlink — refusing to write")]
    SymlinkDownloadPath,
    #[error("manifest size {expected} but downloaded {actual}")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("refusing to download artifact over insecure scheme: {0}")]
    InsecureUrl(String),
    #[error("manifest download URL has no safe artifact filename: {0}")]
    InvalidFilename(String),
    #[error("connection lost: gave up after {offline_secs}s offline at byte {bytes_done} of {expected}: {last_error}")]
    ConnectionLost {
        offline_secs: u64,
        bytes_done: u64,
        expected: u64,
        last_error: String,
    },
    #[error("unexpected http status: {0}")]
    UnexpectedStatus(reqwest::StatusCode),
    #[error("cannot read downloaded update {path}: {source}; run download first")]
    UnreadableDownload { path: String, source: std::io::Error },
}

const FREE_SPACE_HEADROOM: u64 = 500 * 1024 * 1024; // plan: size + 500 MB headroom

/// Derive a safe on-disk artifact filename from a download URL.
///
/// Manifest PGP verification is currently disabled, so the download URL is not
/// a fully trusted input. We take the URL's last path segment but require it to
/// be a single, *normal* basename: a value like `..`, `.`, or one carrying a
/// path separator could make `download_dir.join(name)` escape the download
/// directory and let a privileged run remove/overwrite arbitrary files when it
/// later operates on the target. Returns `None` for any URL without such a
/// segment so callers can treat it as a hard failure instead of guessing a
/// fallback name.
fn safe_artifact_filename(url: &url::Url) -> Option<String> {
    use std::path::{Component, Path};

    let segment = url
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| !s.is_empty())?;

    // `path_segments` yields percent-encoded ASCII, so the segment cannot itself
    // contain a literal `/`; the component check still guards `..`/`.` and any
    // separator a non-Unix `Path` would recognise.
    let mut components = Path::new(segment).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(name)), None) => name.to_str().map(str::to_string),
        _ => None,
    }
}

/// Whole percent of a non-zero `total_bytes` downloaded.
fn download_percent(bytes_done: u64, total_bytes: u64) -> u8 {
    (bytes_done.saturating_mul(100) / total_bytes).min(100) as u8
}

/// Turns the download's byte count into one status per new whole percent, until the download drops its sender.
/// A slow consumer delays these statuses, never the download: the watch keeps only the latest count.
async fn report_progress(mut bytes: watch::Receiver<u64>, total_bytes: u64, tx: mpsc::Sender<UpdateStatus>) {
    let mut last_percent = None;
    while bytes.changed().await.is_ok() {
        let percent = download_percent(*bytes.borrow_and_update(), total_bytes);
        if last_percent.replace(percent) == Some(percent) {
            continue;
        }
        if tx.send(UpdateStatus::DownloadProgress { percent }).await.is_err() {
            return;
        }
    }
}

async fn download_artifact(
    input: &EngineInput,
    release: &ChannelRelease,
    tx: &mpsc::Sender<UpdateStatus>,
) -> Result<PathBuf, DownloadError> {
    // The privileged updater must never fetch the artifact over cleartext.
    // Manifest PGP verification is currently disabled, so an http:// URL would
    // leave the SHA256 check as the sole integrity control over an exposed
    // channel — reject anything that isn't HTTPS before issuing the request.
    if release.download_url.scheme() != "https" {
        return Err(DownloadError::InsecureUrl(release.download_url.scheme().to_string()));
    }

    // Refuse to act on a download URL whose last path segment is not a safe
    // basename: a malformed URL is a hard failure rather than a guessed name.
    let filename = safe_artifact_filename(&release.download_url)
        .ok_or_else(|| DownloadError::InvalidFilename(release.download_url.to_string()))?;
    let expected = release.size_bytes.as_u64();
    let (target, mut file) = create_target(&input.download_dir, &filename, expected).await?;

    // The download runs over the VPN link itself — high latency, routine
    // connection drops. fetch_with_resume retries and continues via HTTP Range
    // requests instead of failing on the first drop; on error the partial file
    // is removed so a re-run starts fresh (no cross-run resume).
    let (progress, bytes) = watch::channel(0);
    // No size in the manifest, no percent to report.
    let reporter = (expected != 0).then(|| tokio::spawn(report_progress(bytes, expected, tx.clone())));
    let fetched = download::fetch_with_resume(
        &input.client,
        &release.download_url,
        &mut file,
        expected,
        &download::RetryPolicy::PROD,
        &progress,
    )
    .await;
    drop(progress);
    // Awaited so the last percent precedes `Installing`.
    if let Some(reporter) = reporter {
        let _ = reporter.await;
    }
    let bytes_done = match fetched {
        Ok(n) => n,
        Err(e) => {
            drop(file);
            let _ = tokio::fs::remove_file(&target).await;
            return Err(e);
        }
    };
    file.flush().await?;
    drop(file);

    if expected != 0 && bytes_done != expected {
        let _ = tokio::fs::remove_file(&target).await;
        return Err(DownloadError::SizeMismatch {
            expected,
            actual: bytes_done,
        });
    }

    Ok(target)
}

/// Create `dir` (owner-only) and a fresh owner-only `filename` in it, replacing a leftover of the same name.
async fn create_target(dir: &Path, filename: &str, size: u64) -> Result<(PathBuf, tokio::fs::File), DownloadError> {
    tokio::fs::create_dir_all(dir).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).await;
    }

    let target = dir.join(filename);
    if let Ok(meta) = tokio::fs::symlink_metadata(&target).await {
        if meta.file_type().is_symlink() {
            return Err(DownloadError::SymlinkDownloadPath);
        }
        // pre-existing regular file: remove it so we always create_new
        let _ = tokio::fs::remove_file(&target).await;
    }

    let need = size + FREE_SPACE_HEADROOM;
    if let Some(free) = free_bytes(dir)
        && free < need
    {
        return Err(DownloadError::InsufficientSpace { needed: need, free });
    }

    let file = OpenOptions::new().write(true).create_new(true).open(&target).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600)).await;
    }
    Ok((target, file))
}

/// Copy the caller's download into the root-only `dir`: its owner can still rewrite the original.
async fn stage_download(source: &Path, dir: &Path) -> Result<PathBuf, DownloadError> {
    let unreadable = |e: std::io::Error| DownloadError::UnreadableDownload {
        path: source.display().to_string(),
        source: e,
    };
    // `file_name` is a single normal component or nothing, so the name cannot leave `dir`.
    let filename = source
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| unreadable(std::io::Error::other("not a file path")))?;
    let reader = tokio::fs::File::from_std(open_regular_nofollow(source).map_err(unreadable)?);
    let size = reader.metadata().await.map_err(unreadable)?.len();

    let (target, mut file) = create_target(dir, filename, size).await?;
    // Bounded, so a source still growing cannot fill the disk.
    let copied = match tokio::io::copy(&mut reader.take(size), &mut file).await {
        Ok(_) => file.flush().await,
        Err(e) => Err(e),
    };
    drop(file);
    if let Err(e) = copied {
        let _ = tokio::fs::remove_file(&target).await;
        return Err(e.into());
    }
    Ok(target)
}

/// The path is caller-supplied and root reads it: a symlink is not followed and a FIFO never blocks (O_NONBLOCK).
fn open_regular_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = rustix::fs::open(path, flags, Mode::empty())?;
    let stat = rustix::fs::fstat(&fd)?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok(std::fs::File::from(fd))
}

async fn verify_sha256(path: &std::path::Path, release: &ChannelRelease) -> Result<(), String> {
    // Stream the artifact through the hasher with a fixed buffer instead of
    // reading the whole (potentially hundreds-of-MB) file into memory.
    let mut file = tokio::fs::File::open(path).await.map_err(|e| e.to_string())?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let got = hasher.finalize();
    if got.as_slice() != release.sha256.0.as_slice() {
        return Err(format!("sha256 mismatch: expected {}, got {:x}", release.sha256, got));
    }
    Ok(())
}

/// Team ID of the Developer ID Installer certificate that signs our pkgs.
#[cfg(any(target_os = "macos", test))]
const SIGNING_TEAM_ID: &str = "ZKG876RKJ8";

/// Accept a `pkgutil --check-signature` report only if notarized with our Developer ID Installer leaf.
#[cfg(any(target_os = "macos", test))]
fn check_signature_report(report: &str) -> Result<(), String> {
    let lines: Vec<&str> = report.lines().map(str::trim).collect();
    let is_signed = lines.contains(&"Status: signed by a developer certificate issued by Apple for distribution");
    let is_notarized = lines.contains(&"Notarization: trusted by the Apple notary service");
    // Only the leaf ("1.") counts: the team ID on any other chain line proves nothing.
    let expected_leaf_suffix = format!("({SIGNING_TEAM_ID})");
    let is_our_installer_cert = lines
        .iter()
        .any(|l| l.starts_with("1. Developer ID Installer: ") && l.ends_with(&expected_leaf_suffix));

    let problem = if !is_signed {
        "pkg is not signed for distribution"
    } else if !is_notarized {
        "pkg is not notarized"
    } else if !is_our_installer_cert {
        "pkg leaf certificate is not our Developer ID Installer"
    } else {
        return Ok(());
    };
    Err(format!("{problem} (team {SIGNING_TEAM_ID}): {}", report.trim()))
}

/// The version productbuild records in a pkg's `Distribution`, the same string the manifest publishes.
#[cfg(any(target_os = "macos", test))]
fn product_version(distribution: &str) -> Option<String> {
    let tag = distribution.split("<product ").nth(1)?.split('>').next()?;
    let version = tag.split("version=\"").nth(1)?.split('"').next()?;
    (!version.is_empty()).then(|| version.to_string())
}

/// Best-effort free-space probe using `statvfs(3)` on Unix. Returns `None` if
/// the call fails — callers should treat that as "skip the check" rather than
/// blocking the install.
fn free_bytes(path: &std::path::Path) -> Option<u64> {
    let stats = rustix::fs::statvfs(path).ok()?;
    Some(stats.f_bavail.saturating_mul(stats.f_frsize))
}

/// Persisted so a crash mid-install can be recorded. Written on every terminal
/// status when `attempt_state_path` is set.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LastUpdateAttempt {
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub channel: Channel,
    pub candidate_version: Option<String>,
    pub final_status: UpdateStatus,
}

async fn persist_attempt(input: &EngineInput, last: &UpdateStatus) {
    let Some(path) = input.attempt_state_path.as_ref() else {
        return;
    };
    let attempt = LastUpdateAttempt {
        timestamp: SystemTime::now().into(),
        channel: input.channel,
        candidate_version: None,
        final_status: last.clone(),
    };
    if let Ok(bytes) = serde_json::to_vec(&attempt) {
        if let Some(parent) = path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let _ = tokio::fs::write(path, bytes).await;
    }
}

/// Append one line per terminal status. `updater_version` is the new on-disk
/// updater binary's `version` output (only on a successful install with a
/// successful self-update probe) — its presence in the log is the proof that
/// the updater replaced itself.
async fn audit_log(input: &EngineInput, last: &UpdateStatus, updater_version: Option<&str>) {
    let Some(path) = input.audit_log_path.as_ref() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = tokio::fs::create_dir_all(parent).await;
    }
    let ts: chrono::DateTime<chrono::Utc> = SystemTime::now().into();
    let mut line = format!("{ts}\tchannel={}\tstatus={}", input.channel, last);
    if let Some(version) = updater_version {
        line.push_str(&format!("\tupdater_version={version}"));
    }
    line.push('\n');
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path).await {
        let _ = f.write_all(line.as_bytes()).await;
    }
}

/// The macOS install invocation (runs `installer(8)`).
#[cfg(target_os = "macos")]
pub(crate) mod install_platform {
    use std::path::Path;
    use tokio::process::Command;

    /// Install the `.pkg`; `no_launch` asks its postinstall to leave the app closed.
    pub async fn install(path: &Path, no_launch: bool) -> Result<(), String> {
        let marker = super::paths::no_launch_marker_path();
        if let Err(e) = set_no_launch_marker(&marker, no_launch) {
            tracing::warn!(error = %e, no_launch, "cannot set the no-launch marker");
        }
        let result = run_installer(path).await;
        // The postinstall deletes it; a failed preinstall leaves it behind.
        let _ = std::fs::remove_file(&marker);
        result
    }

    /// Writes the marker, or clears one an interrupted run left so a plain install reopens the app.
    pub(super) fn set_no_launch_marker(marker: &Path, no_launch: bool) -> std::io::Result<()> {
        if no_launch {
            return super::loader::write_status(marker, "");
        }
        match std::fs::remove_file(marker) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Spawn `installer(8)` for the downloaded `.pkg` and wait for it to exit.
    ///
    /// The process should be ready to exit immediately after this returns: the
    /// postinstall reloads launchd which respawns the new binary.
    ///
    /// INVARIANT: once this returns, the process is running from a
    /// replaced/unlinked image — `self_update` renamed the on-disk binary
    /// aside just before the spawn, and the pkg payload landed a *new* binary
    /// at `/usr/local/bin/gnosis_vpn-update`. All remaining work
    /// (loader dismiss — which deliberately runs before the probe so the
    /// window closes as soon as the install ends — `persist_attempt`,
    /// `audit_log`, the terminal NDJSON emit) must not re-read or re-exec
    /// this process's own binary; the only deliberate exec afterwards is
    /// `self_update::finish` probing the NEW on-disk binary's `version`.
    async fn run_installer(path: &Path) -> Result<(), String> {
        use std::process::Stdio;
        use std::time::Duration;

        let mut command = Command::new("installer");
        // No choice pinning: the pkg's startSelected() restores the previous picks from installed.plist.
        command.arg("-pkg").arg(path).arg("-target").arg("/");

        // Wait for the CHILD to exit, not for pipe EOF (`output()` waits for
        // the latter): anything the install scripts leave behind holding a
        // dup of these pipes would otherwise block the update — and the
        // loader's dismissal — indefinitely. The pipes only feed the error
        // message below, so draining them is best-effort with a short cap.
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|e| format!("installer spawn failed: {e}"))?;
        let stdout_task = drain(child.stdout.take());
        let stderr_task = drain(child.stderr.take());
        let status = child.wait().await.map_err(|e| format!("installer wait failed: {e}"))?;

        const DRAIN_CAP: Duration = Duration::from_secs(2);
        let stdout = tokio::time::timeout(DRAIN_CAP, stdout_task)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default();
        let stderr = tokio::time::timeout(DRAIN_CAP, stderr_task)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default();

        if status.success() {
            Ok(())
        } else {
            // installer(8) reports failures on stdout (and in
            // /var/log/install.log); stderr is usually empty.
            let detail = [stdout.trim(), stderr.trim()]
                .iter()
                .filter(|s| !s.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" | ");
            let detail = if detail.is_empty() {
                "no output; see /var/log/install.log".to_string()
            } else {
                detail
            };
            Err(format!("installer exited with {status}: {detail}"))
        }
    }

    /// Reject the pkg unless `pkgutil` reports our notarized Developer ID Installer signature.
    pub async fn verify_signature(path: &Path) -> Result<(), String> {
        let output = Command::new("/usr/sbin/pkgutil")
            .arg("--check-signature")
            .arg(path)
            .output()
            .await
            .map_err(|e| format!("pkgutil spawn failed: {e}"))?;
        let report = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() {
            return Err(format!("pkgutil exited with {}: {}", output.status, report.trim()));
        }
        super::check_signature_report(&report)
    }

    /// The pkg's own version. Only meaningful after [`verify_signature`], which covers the table xar checks `Distribution` against.
    pub async fn package_version(path: &Path) -> Result<String, String> {
        let scratch = path.with_extension("distribution");
        let _ = tokio::fs::remove_dir_all(&scratch).await;
        tokio::fs::create_dir(&scratch)
            .await
            .map_err(|e| format!("cannot create {}: {e}", scratch.display()))?;
        let output = Command::new("/usr/bin/xar")
            .arg("-x")
            .arg("-f")
            .arg(path)
            .arg("-C")
            .arg(&scratch)
            .arg("Distribution")
            .output()
            .await;
        let distribution = tokio::fs::read_to_string(scratch.join("Distribution")).await;
        let _ = tokio::fs::remove_dir_all(&scratch).await;

        let output = output.map_err(|e| format!("xar spawn failed: {e}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("xar exited with {}: {}", output.status, stderr.trim()));
        }
        let distribution = distribution.map_err(|e| format!("pkg has no readable Distribution: {e}"))?;
        super::product_version(&distribution).ok_or_else(|| "pkg Distribution names no product version".to_string())
    }

    /// Read `pipe` to a lossy string in the background so the child never
    /// stalls on a full pipe. The task is detached: if a stray fd-holder
    /// keeps the pipe open past the child's exit, `install`'s drain cap
    /// abandons it instead of waiting.
    fn drain<R>(pipe: Option<R>) -> tokio::task::JoinHandle<String>
    where
        R: tokio::io::AsyncRead + Unpin + Send + 'static,
    {
        tokio::spawn(async move {
            let mut buf = Vec::new();
            if let Some(mut pipe) = pipe {
                use tokio::io::AsyncReadExt;
                let _ = pipe.read_to_end(&mut buf).await;
            }
            String::from_utf8_lossy(&buf).into_owned()
        })
    }
}

/// Unreachable on Linux (the CLI refuses first), but the engine calls these unconditionally.
#[cfg(target_os = "linux")]
pub(crate) mod install_platform {
    use std::path::Path;

    pub async fn install(_path: &Path, _no_launch: bool) -> Result<(), String> {
        Err(super::MANUAL_UPDATE_HINT.to_string())
    }

    pub async fn verify_signature(_path: &Path) -> Result<(), String> {
        Err(super::MANUAL_UPDATE_HINT.to_string())
    }

    pub async fn package_version(_path: &Path) -> Result<String, String> {
        Err(super::MANUAL_UPDATE_HINT.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{Hash, Manifest, ManifestChannels};
    use url::Url;

    fn release(version: &str, min_app: &str, min_os: &str) -> ChannelRelease {
        ChannelRelease {
            version: version.to_string(),
            published_at: "2024-01-01T00:00:00Z".parse().unwrap(),
            download_url: Url::parse("https://download.gnosisvpn.io/artifact.pkg").unwrap(),
            size_bytes: ByteSize::mb(10),
            sha256: Hash([0u8; 32]),
            artifact_signature: String::new(),
            release_notes: String::new(),
            min_os_version: min_os.to_string(),
            min_app_version: min_app.to_string(),
            end_of_life: Vec::new(),
        }
    }

    /// Named `manifest_with` rather than `manifest` so it does not read as
    /// shadowing the `manifest` module.
    fn manifest_with(stable: Option<ChannelRelease>, snapshot: Option<ChannelRelease>) -> Manifest {
        Manifest {
            schema_version: 1,
            generated_at: "2026-04-24T09:50:07Z".to_string(),
            channels: ManifestChannels {
                stable,
                snapshot,
                experimental: None,
            },
        }
    }

    /// An `Available` result whose manifest holds a release on *both* channels.
    fn available_result() -> CheckResult {
        let stable = release("0.78.0", "0.77.0", "14.0");
        let snapshot = release("2026.04.24+build.030921", "0.77.0", "14.0");
        CheckResult {
            channel: Channel::Stable,
            outcome: CheckOutcome::Available {
                current: "0.77.0".to_string(),
                release: Box::new(stable.clone()),
            },
            end_of_life: None,
            manifest: Some(manifest_with(Some(stable), Some(snapshot))),
        }
    }

    fn json_of(result: &CheckResult) -> serde_json::Value {
        serde_json::to_value(result).expect("serialize CheckResult")
    }

    #[test]
    fn compare_versions_follows_semver_precedence() {
        let less_than = [
            ("0.86.0", "0.86.1"),
            ("1.0.0-alpha.1", "1.0.0-beta.1"),
            ("1.0.0-beta.1", "1.0.0-rc.1"),
            ("1.0.0-rc.1", "1.0.0"),
            ("1.0.0-rc.2", "1.0.0-rc.10"),
            ("1.0.1-0.20261117010203", "1.0.1-0.20261118010203"),
            ("1.0.1-0.20261118010203", "1.0.1-alpha.1"),
            ("1.1.0-rc.1", "1.1.0-rc.1.20261120010203"),
            ("1.1.0-rc.1.20261120010203", "1.1.0-rc.2"),
            ("2026.04.24+build.030921", "1.0.1-0.20261117010203"),
            ("2026.04.24+build.030921", "2026.04.25+build.000001"),
            ("2026.08.17+build.122640", "2026.08.18+build.000001"),
        ];
        for (lower, higher) in less_than {
            assert_eq!(compare_versions(lower, higher), Ordering::Less, "{lower} < {higher}");
            assert_eq!(compare_versions(higher, lower), Ordering::Greater, "{higher} > {lower}");
        }

        let equal = [
            ("0.86.0", "0.86.0"),
            ("1.0.0+pr.5", "1.0.0+pr.6"),
            ("1.0.0+pr.5", "1.0.0+commit.abc1234"),
            ("2026.04.24+build.030921", "2026.04.24+build.030921"),
        ];
        for (a, b) in equal {
            assert_eq!(compare_versions(a, b), Ordering::Equal, "{a} == {b}");
        }
    }

    #[test]
    fn channel_of_version_detects_snapshot_build_metadata() {
        assert_eq!(channel_of_version("0.91.1"), Channel::Stable);
        assert_eq!(channel_of_version("1.0.0"), Channel::Stable);
        assert_eq!(channel_of_version("1.0.1-0.20261117010203"), Channel::Snapshot);
        assert_eq!(channel_of_version("1.1.0-rc.1.20261120010203"), Channel::Snapshot);
        assert_eq!(channel_of_version("1.0.0-alpha.1"), Channel::Snapshot);
        assert_eq!(channel_of_version("1.0.0+pr.5"), Channel::Snapshot);
        assert_eq!(channel_of_version("2026.06.06+build.000005"), Channel::Snapshot);
        // Registry-slugged forms replace `+` with `-`; still not stable.
        assert_eq!(channel_of_version("2026.06.06-build.000005"), Channel::Snapshot);
        assert_eq!(channel_of_version("0.81.2-pr.305"), Channel::Snapshot);
        assert_eq!(channel_of_version("0.81.2+commit.abc1234"), Channel::Snapshot);
        // Degenerate values must not be mistaken for a stable release.
        assert_eq!(channel_of_version(""), Channel::Snapshot);
        assert_eq!(channel_of_version("0..1"), Channel::Snapshot);
    }

    #[test]
    fn plain_check_lists_decision_version_channel_and_changelog() {
        let mut rel = release("2026.09.20+build.144124.experimental", "0.77.0", "14.0");
        rel.release_notes = "fixed the thing".to_string();
        let r = CheckResult {
            channel: Channel::Experimental,
            outcome: CheckOutcome::Available {
                current: "2026.06.06+build.000005".to_string(),
                release: Box::new(rel),
            },
            end_of_life: None,
            manifest: None,
        };
        assert_eq!(
            r.to_string(),
            "Update needed to 2026.09.20+build.144124.experimental\n\
             Current installed version: 2026.06.06+build.000005\n\
             Channel: Experimental\n\
             Changelog: fixed the thing",
        );
    }

    #[test]
    fn plain_check_omits_an_empty_changelog() {
        // Snapshot and experimental releases ship empty notes; a bare
        // "Changelog:" line would read as a bug.
        let r = CheckResult {
            channel: Channel::Snapshot,
            outcome: CheckOutcome::Available {
                current: "2026.06.06+build.000005".to_string(),
                release: Box::new(release("2026.09.20+build.012829", "0.77.0", "14.0")),
            },
            end_of_life: None,
            manifest: None,
        };
        assert!(!r.to_string().contains("Changelog"), "got: {r}");
    }

    #[test]
    fn plain_check_up_to_date_and_other_outcomes() {
        let up_to_date = CheckResult {
            channel: Channel::Stable,
            outcome: CheckOutcome::UpToDate {
                current: "0.95.0".to_string(),
            },
            end_of_life: None,
            manifest: None,
        };
        assert_eq!(
            up_to_date.to_string(),
            "Currently on latest version\n\
             Current installed version: 0.95.0\n\
             Channel: Stable",
        );

        let no_release = CheckResult {
            channel: Channel::Experimental,
            outcome: CheckOutcome::NoReleaseForChannel {
                current: "2026.08.01+build.000001.experimental".to_string(),
                channel: Channel::Experimental,
            },
            end_of_life: None,
            manifest: None,
        };
        assert_eq!(
            no_release.to_string(),
            "No release published on Experimental\n\
             Current installed version: 2026.08.01+build.000001.experimental",
        );
    }

    #[test]
    fn channel_of_version_detects_experimental_builds() {
        assert_eq!(
            channel_of_version("2026.09.20+build.144124.experimental"),
            Channel::Experimental,
        );
        // Registry-slugged form, and the `-experimental` spelling.
        assert_eq!(
            channel_of_version("2026.09.20-build.144124.experimental"),
            Channel::Experimental,
        );
        assert_eq!(channel_of_version("0.95.0-experimental"), Channel::Experimental);
        // A plain snapshot must not be mistaken for one.
        assert_eq!(channel_of_version("2026.09.20+build.144124"), Channel::Snapshot);
    }

    #[test]
    fn experimental_manifest_entry_is_picked_and_optional() {
        // The publisher omits the key until the channel has built once.
        let without: manifest::Manifest = serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "generated_at": "2026-09-20T00:00:00Z",
            "channels": { "stable": null, "snapshot": null },
        }))
        .expect("a manifest without the key must still parse");
        assert!(without.pick(Channel::Experimental).is_none());

        // Round-trip a populated entry through serde so the wire key is exercised.
        let mut populated = manifest_with(None, None);
        populated.channels.experimental = Some(release("2026.09.20+build.144124.experimental", "0.77.0", "14.0"));
        let wire = serde_json::to_string(&populated).expect("serialize");
        assert!(wire.contains("\"experimental\""), "the key must round-trip: {wire}");
        let parsed: manifest::Manifest = serde_json::from_str(&wire).expect("reparse");
        assert_eq!(
            parsed.pick(Channel::Experimental).expect("experimental").version,
            "2026.09.20+build.144124.experimental",
        );
    }

    #[test]
    fn ensure_installable_skips_version_gates_across_channels() {
        // On snapshot, switching to stable is always allowed — even to a
        // release that would compare as a downgrade or already-installed.
        let r = release("0.85.0", "0.80.0", "0.0");
        assert!(ensure_installable(&r, "1.0.1-0.20260606000005", Channel::Stable, false).is_ok());

        // On stable, switching to snapshot is likewise ungated, including the
        // min-app gate (its version scheme is incomparable across channels).
        let r = release("1.0.1-0.20260606000005", "1.0.1-0.20260101000001", "0.0");
        assert!(ensure_installable(&r, "0.86.0", Channel::Snapshot, false).is_ok());
    }

    #[test]
    fn ensure_installable_gates_within_snapshot_channel() {
        let r = release("1.0.1-0.20260606000005", "0.0.0", "0.0");
        let err = ensure_installable(&r, "1.0.1-0.20260606000005", Channel::Snapshot, false).unwrap_err();
        assert!(matches!(err, GateError::AlreadyInstalled { .. }));
        let err = ensure_installable(&r, "1.0.1-0.20260701000001", Channel::Snapshot, false).unwrap_err();
        assert!(matches!(err, GateError::Downgrade { .. }));
        let ord = ensure_installable(&r, "1.0.1-0.20260501000009", Channel::Snapshot, false).unwrap();
        assert_eq!(ord, Ordering::Greater);

        // A final release is never a downgrade from its own prerelease snapshots.
        let r = release("1.0.0", "0.0.0", "0.0");
        let ord = ensure_installable(&r, "1.0.0-rc.3.20261110010203", Channel::Snapshot, false).unwrap();
        assert_eq!(ord, Ordering::Greater);
    }

    #[test]
    fn snapshot_fixture_in_semver_form_gates_by_precedence() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/linux-amd64-semver-snapshot.json"
        );
        let manifest: Manifest = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let snapshot = manifest.pick(Channel::Snapshot).unwrap();

        let ord = ensure_installable(snapshot, "1.0.1-0.20261116010203", Channel::Snapshot, false).unwrap();
        assert_eq!(ord, Ordering::Greater);
        let err = ensure_installable(snapshot, "1.0.1-alpha.1", Channel::Snapshot, false).unwrap_err();
        assert!(matches!(err, GateError::Downgrade { .. }));
        // Legacy hosts sort below min_app_version and reinstall by hand.
        let err = ensure_installable(snapshot, "2026.04.24+build.030921", Channel::Snapshot, false).unwrap_err();
        assert!(matches!(err, GateError::AppTooOld { .. }));
    }

    #[test]
    fn ensure_installable_rejects_downgrade_unless_allowed() {
        let r = release("0.85.0", "0.80.0", "0.0");
        let err = ensure_installable(&r, "0.86.0", Channel::Stable, false).unwrap_err();
        assert!(matches!(err, GateError::Downgrade { .. }));
        let ord = ensure_installable(&r, "0.86.0", Channel::Stable, true).unwrap();
        assert_eq!(ord, Ordering::Less);
    }

    #[test]
    fn ensure_installable_rejects_when_app_too_old() {
        let r = release("1.0.0", "0.90.0", "0.0");
        let err = ensure_installable(&r, "0.86.0", Channel::Stable, false).unwrap_err();
        assert!(matches!(err, GateError::AppTooOld { .. }));
    }

    #[test]
    fn ensure_installable_ignores_min_os_version() {
        // The manifest's min_os_version is not gated here; the macOS `.pkg`
        // postinstall catches real incompatibility at install time.
        let r = release("0.87.0", "0.80.0", "22.04");
        let ord = ensure_installable(&r, "0.86.0", Channel::Stable, false).unwrap();
        assert_eq!(ord, Ordering::Greater);
    }

    #[test]
    fn ensure_installable_rejects_same_version() {
        let r = release("0.86.0", "0.80.0", "0.0");
        let err = ensure_installable(&r, "0.86.0", Channel::Stable, false).unwrap_err();
        assert!(matches!(err, GateError::AlreadyInstalled { .. }));
    }

    #[test]
    fn ensure_installable_accepts_upgrade() {
        let r = release("0.87.0", "0.80.0", "0.0");
        let ord = ensure_installable(&r, "0.86.0", Channel::Stable, false).unwrap();
        assert_eq!(ord, Ordering::Greater);
    }

    #[test]
    fn update_status_terminal_variants() {
        assert!(
            UpdateStatus::Completed {
                new_version: "1.0.0".into()
            }
            .is_terminal()
        );
        assert!(
            UpdateStatus::Failed {
                stage: UpdateStage::Check,
                error: "x".into()
            }
            .is_terminal()
        );
        assert!(!UpdateStatus::Checking.is_terminal());
        assert!(!UpdateStatus::Downloading.is_terminal());
        assert!(!UpdateStatus::Installing.is_terminal());
    }

    #[test]
    fn downloaded_is_a_terminal_success_naming_the_file() {
        let status = UpdateStatus::Downloaded {
            version: "1.2.3".into(),
            path: PathBuf::from("/cache/gnosisvpn_1.2.3_arm64.pkg"),
        };
        assert!(status.is_terminal());
        assert!(!status.is_failure());
        assert_eq!(
            status.to_string(),
            "downloaded: 1.2.3 at /cache/gnosisvpn_1.2.3_arm64.pkg"
        );

        let json = serde_json::to_string(&status).expect("ser");
        assert_eq!(
            json,
            r#"{"Downloaded":{"version":"1.2.3","path":"/cache/gnosisvpn_1.2.3_arm64.pkg"}}"#
        );
        assert!(matches!(
            serde_json::from_str::<UpdateStatus>(&json).expect("de"),
            UpdateStatus::Downloaded { version, .. } if version == "1.2.3"
        ));
    }

    #[test]
    fn download_percent_floors_and_caps() {
        assert_eq!(download_percent(0, 1000), 0);
        assert_eq!(download_percent(999, 1000), 99);
        assert_eq!(download_percent(1000, 1000), 100);
        assert_eq!(download_percent(1500, 1000), 100);
    }

    #[tokio::test]
    async fn report_progress_sends_each_new_percent_and_the_final_count() {
        let (progress, bytes) = watch::channel(0);
        let (tx, mut rx) = mpsc::channel(8);
        let reporter = tokio::spawn(report_progress(bytes, 1000, tx));

        let mut percents = Vec::new();
        for bytes_done in [340, 345, 0] {
            progress.send_replace(bytes_done);
            if bytes_done != 345 {
                let Some(UpdateStatus::DownloadProgress { percent }) = rx.recv().await else {
                    panic!("no progress status");
                };
                percents.push(percent);
            }
        }
        progress.send_replace(1000);
        drop(progress);
        reporter.await.expect("reporter");
        while let Some(UpdateStatus::DownloadProgress { percent }) = rx.recv().await {
            percents.push(percent);
        }

        assert_eq!(percents, [34, 0, 100]);
    }

    #[test]
    fn update_status_roundtrips_through_json() {
        // Unit phase markers serialize as a bare tag string.
        let j = serde_json::to_string(&UpdateStatus::Downloading).expect("ser");
        assert_eq!(j, "\"Downloading\"");
        assert!(matches!(
            serde_json::from_str::<UpdateStatus>(&j).expect("de"),
            UpdateStatus::Downloading
        ));

        let progress = UpdateStatus::DownloadProgress { percent: 34 };
        assert_eq!(
            serde_json::to_string(&progress).expect("ser"),
            r#"{"DownloadProgress":{"percent":34}}"#
        );
        assert!(!progress.is_terminal());
        assert_eq!(progress.to_string(), "downloading update: 34%");

        // A data-carrying terminal variant round-trips its payload.
        let c = UpdateStatus::Completed {
            new_version: "1.2.3".into(),
        };
        let j = serde_json::to_string(&c).expect("ser");
        let back: UpdateStatus = serde_json::from_str(&j).expect("de");
        match back {
            UpdateStatus::Completed { new_version } => assert_eq!(new_version, "1.2.3"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn safe_artifact_filename_accepts_normal_basenames() {
        let cases = [
            ("https://download.gnosisvpn.io/artifact.pkg", "artifact.pkg"),
            (
                "https://download.gnosisvpn.io/a/b/gnosis_vpn-1.2.3.dmg",
                "gnosis_vpn-1.2.3.dmg",
            ),
        ];
        for (url, expected) in cases {
            let got = safe_artifact_filename(&Url::parse(url).unwrap());
            assert_eq!(got.as_deref(), Some(expected), "url={url}");
        }
    }

    #[test]
    fn safe_artifact_filename_rejects_malformed_or_escaping_urls() {
        // Either no usable last segment, or a segment that would escape the
        // download dir. Dot-segments must never yield a name regardless of
        // whether the URL parser normalises them away or our component check
        // catches a literal `..`/`.`.
        let bad = [
            "https://download.gnosisvpn.io/",       // trailing slash → empty segment
            "https://download.gnosisvpn.io",        // no path at all
            "https://download.gnosisvpn.io/a/..",   // parent-dir traversal
            "https://download.gnosisvpn.io/..",     // parent-dir traversal
            "https://download.gnosisvpn.io/a/.",    // current-dir segment
            "https://download.gnosisvpn.io/%2e%2e", // percent-encoded `..`
            "data:text/plain,hi",                   // cannot-be-a-base URL, no path segments
        ];
        for url in bad {
            assert_eq!(safe_artifact_filename(&Url::parse(url).unwrap()), None, "url={url}");
        }
    }

    #[test]
    fn check_result_carries_channel_and_both_manifest_channels() {
        let v = json_of(&available_result());

        let mut keys: Vec<_> = v.as_object().expect("object").keys().cloned().collect();
        keys.sort();
        assert_eq!(keys, ["channel", "manifest", "outcome"]);
        assert_eq!(v["channel"], "stable");

        // The whole point of carrying the manifest: the channel that was *not*
        // resolved is on the wire too.
        assert_eq!(v["manifest"]["schema_version"], 1);
        assert_eq!(v["manifest"]["generated_at"], "2026-04-24T09:50:07Z");
        assert_eq!(
            v["manifest"]["channels"]["snapshot"]["version"],
            "2026.04.24+build.030921"
        );
        assert_eq!(
            v["outcome"]["Available"]["release"]["version"],
            v["manifest"]["channels"]["stable"]["version"]
        );

        // ByteSize serializes human-readable; the app's schema expects a string.
        assert!(v["manifest"]["channels"]["stable"]["size_bytes"].is_string());
    }

    #[test]
    fn check_result_manifest_survives_up_to_date_and_no_release() {
        let stable = release("0.78.0", "0.77.0", "14.0");
        let snapshot = release("2026.04.24+build.030921", "0.77.0", "14.0");

        let up_to_date = CheckResult {
            channel: Channel::Stable,
            outcome: CheckOutcome::UpToDate {
                current: "0.78.0".to_string(),
            },
            end_of_life: None,
            manifest: Some(manifest_with(Some(stable.clone()), Some(snapshot))),
        };
        let v = json_of(&up_to_date);
        assert_eq!(v["outcome"]["UpToDate"]["current"], "0.78.0");
        assert_eq!(
            v["manifest"]["channels"]["snapshot"]["version"],
            "2026.04.24+build.030921"
        );

        // An empty channel still fetched a manifest, so it still reports one.
        let no_release = CheckResult {
            channel: Channel::Snapshot,
            outcome: CheckOutcome::NoReleaseForChannel {
                current: "2026.04.20+build.000001".to_string(),
                channel: Channel::Snapshot,
            },
            end_of_life: None,
            manifest: Some(manifest_with(Some(stable), None)),
        };
        let v = json_of(&no_release);
        assert_eq!(v["channel"], "snapshot");
        assert_eq!(v["outcome"]["NoReleaseForChannel"]["channel"], "snapshot");
        assert_eq!(
            v["outcome"]["NoReleaseForChannel"]["current"],
            "2026.04.20+build.000001"
        );
        assert!(v["manifest"]["channels"]["stable"].is_object());
        assert!(v["manifest"]["channels"]["snapshot"].is_null());
    }

    #[test]
    fn check_result_omits_manifest_when_fetch_failed() {
        for outcome in [
            CheckOutcome::IntegrityError("boom".to_string()),
            CheckOutcome::Error("boom".to_string()),
        ] {
            let v = json_of(&CheckResult {
                channel: Channel::Stable,
                outcome,
                end_of_life: None,
                manifest: None,
            });
            assert!(v.get("manifest").is_none(), "manifest key should be absent: {v}");
        }

        // The outcome variants keep the shapes they had before `CheckResult`.
        let v = json_of(&CheckResult {
            channel: Channel::Stable,
            outcome: CheckOutcome::Error("boom".to_string()),
            end_of_life: None,
            manifest: None,
        });
        assert_eq!(v["outcome"]["Error"], "boom");
    }

    #[test]
    fn check_result_roundtrips_through_json() {
        let json = serde_json::to_string(&available_result()).expect("ser");
        let back: CheckResult = serde_json::from_str(&json).expect("de");

        assert_eq!(back.channel, Channel::Stable);
        match back.outcome {
            CheckOutcome::Available { current, release } => {
                assert_eq!(current, "0.77.0");
                assert_eq!(release.version, "0.78.0");
            }
            other => panic!("unexpected {other:?}"),
        }
        // size_bytes does not round-trip exactly (ByteSize renders "9.5 MiB"), so only
        // the channel structure is asserted.
        let manifest = back.manifest.expect("manifest");
        assert!(manifest.channels.snapshot.is_some());
        assert_eq!(manifest.channels.stable.expect("stable").version, "0.78.0");
    }

    #[test]
    fn plain_check_reports_only_the_chosen_channel() {
        // `available_result` carries entries for other channels; the rendering
        // describes the checked one only, never the whole manifest.
        let rendered = available_result().to_string();
        assert_eq!(
            rendered,
            "Update needed to 0.78.0\n\
             Current installed version: 0.77.0\n\
             Channel: Stable",
        );
        assert!(!rendered.contains("2026.04.24+build.030921"), "{rendered}");
    }

    #[test]
    fn check_result_display_is_one_line_without_a_manifest() {
        for outcome in [
            CheckOutcome::IntegrityError("boom".to_string()),
            CheckOutcome::Error("boom".to_string()),
        ] {
            let rendered = CheckResult {
                channel: Channel::Stable,
                outcome,
                end_of_life: None,
                manifest: None,
            }
            .to_string();
            assert_eq!(rendered.lines().count(), 1, "{rendered}");
        }
    }

    fn eol(version: &str, ends_at: &str) -> EndOfLife {
        EndOfLife {
            version: version.to_string(),
            ends_at: ends_at.parse().unwrap(),
            reason: "legacy endpoints shut down".to_string(),
        }
    }

    fn with_eol(mut release: ChannelRelease, entries: Vec<EndOfLife>) -> ChannelRelease {
        release.end_of_life = entries;
        release
    }

    #[test]
    fn end_of_life_for_matches_only_covered_versions() {
        let m = manifest_with(
            Some(with_eol(
                release("0.95.2", "0.77.0", "14.0"),
                vec![eol("0.92.0", "2026-10-15T00:00:00Z")],
            )),
            Some(with_eol(
                release("1.0.1-0.20261002070036", "0.77.0", "14.0"),
                vec![eol("1.0.1-0.20260817122640", "2026-10-15T00:00:00Z")],
            )),
        );

        let covered_versions = [
            "0.92.0",
            "0.90.1",
            "1.0.1-0.20260817122640",
            "1.0.1-0.20260816235959",
            "1.0.0-rc.3.20260801000000",
        ];
        for covered in covered_versions {
            assert!(end_of_life_for(&m, covered).is_some(), "{covered} should be covered");
        }
        let newer_versions = [
            "0.92.1",
            "0.95.2",
            "1.0.1-0.20260817122641",
            "1.0.1-0.20261002070036",
            "1.0.1-rc.1",
        ];
        for newer in newer_versions {
            assert_eq!(end_of_life_for(&m, newer), None, "{newer} should not be covered");
        }
        assert_eq!(
            end_of_life_for(&m, "1.0.1-0.20260817122640").unwrap().version,
            "1.0.1-0.20260817122640",
        );
    }

    #[test]
    fn end_of_life_for_orders_legacy_snapshot_cutoffs() {
        let m = manifest_with(
            None,
            Some(with_eol(
                release("2026.10.02+build.070036", "0.77.0", "14.0"),
                vec![eol("2026.08.17+build.122640", "2026-10-15T00:00:00Z")],
            )),
        );
        assert!(end_of_life_for(&m, "2026.08.17+build.122640").is_some());
        assert!(end_of_life_for(&m, "2026.08.16+build.235959").is_some());
        assert_eq!(end_of_life_for(&m, "2026.08.18+build.000001"), None);
    }

    #[test]
    fn end_of_life_for_picks_the_earliest_covering_entry() {
        let m = manifest_with(
            Some(with_eol(
                release("0.95.2", "0.77.0", "14.0"),
                vec![
                    eol("0.92.0", "2026-12-01T00:00:00Z"),
                    eol("0.93.0", "2026-11-01T00:00:00Z"),
                    // ends first, but 0.85.0 is above it
                    eol("0.80.0", "2026-10-01T00:00:00Z"),
                ],
            )),
            None,
        );
        assert_eq!(
            end_of_life_for(&m, "0.85.0"),
            Some(eol("0.93.0", "2026-11-01T00:00:00Z"))
        );
    }

    #[test]
    fn end_of_life_for_ignores_other_schemes_and_missing_entries() {
        // A snapshot-scheme entry sorts above every stable version; it must not match.
        let mixed = manifest_with(
            Some(with_eol(
                release("0.95.2", "0.77.0", "14.0"),
                vec![eol("2026.08.17+build.122640", "2026-10-15T00:00:00Z")],
            )),
            None,
        );
        assert_eq!(end_of_life_for(&mixed, "0.95.0"), None);
        // The installed version's channel has no entry at all.
        assert_eq!(end_of_life_for(&mixed, "2026.08.01+build.000001"), None);
        assert_eq!(end_of_life_for(&mixed, "2026.08.01+build.000001.experimental"), None);
        // Schema v1: no lists.
        let v1 = manifest_with(Some(release("0.95.2", "0.77.0", "14.0")), None);
        assert_eq!(end_of_life_for(&v1, "0.50.0"), None);
    }

    #[test]
    fn v2_manifest_entries_parse_end_of_life() {
        let m: manifest::Manifest = serde_json::from_value(serde_json::json!({
            "schema_version": 2,
            "generated_at": "2026-10-02T07:07:34Z",
            "channels": {
                "stable": {
                    "version": "0.95.2",
                    "published_at": "2026-10-01T00:00:00Z",
                    "download_url": "https://download.gnosisvpn.io/stable/gnosisvpn_amd64.deb",
                    "size_bytes": 28369426,
                    "sha256": "b839afa4f389249d969f9f2be98720e8d3a3cc6b4f085a1ff54ab312950116fa",
                    "artifact_signature": "sig",
                    "release_notes": "",
                    "min_os_version": "",
                    "min_app_version": "0.77.0",
                    "end_of_life": [
                        { "version": "0.92.0", "ends_at": "2026-10-15T00:00:00Z", "reason": "legacy endpoints shut down" }
                    ]
                },
                "snapshot": null
            }
        }))
        .expect("a v2 manifest must parse");
        let stable = m.pick(Channel::Stable).expect("stable");
        assert_eq!(stable.end_of_life, vec![eol("0.92.0", "2026-10-15T00:00:00Z")]);
    }

    #[test]
    fn check_result_emits_only_the_covering_end_of_life() {
        let entries = vec![
            eol("0.92.0", "2026-10-15T00:00:00Z"),
            eol("0.60.0", "2026-09-01T00:00:00Z"),
        ];
        let stable = with_eol(release("0.95.2", "0.77.0", "14.0"), entries);
        let manifest = manifest_with(Some(stable.clone()), None);
        let v = json_of(&CheckResult {
            channel: Channel::Stable,
            outcome: CheckOutcome::Available {
                current: "0.91.0".to_string(),
                release: Box::new(stable),
            },
            end_of_life: end_of_life_for(&manifest, "0.91.0"),
            manifest: Some(manifest),
        });

        assert_eq!(v["end_of_life"]["version"], "0.92.0");
        assert_eq!(v["end_of_life"]["ends_at"], "2026-10-15T00:00:00Z");
        assert_eq!(v["end_of_life"]["reason"], "legacy endpoints shut down");
        // The raw lists, including the entry that does not cover 0.91.0, stay off the wire.
        assert!(v["manifest"]["channels"]["stable"].get("end_of_life").is_none(), "{v}");
        assert!(v["outcome"]["Available"]["release"].get("end_of_life").is_none(), "{v}");
        assert!(!v.to_string().contains("0.60.0"), "{v}");
    }

    #[test]
    fn plain_check_shows_end_of_life_only_when_covered() {
        let mut rel = release("0.95.2", "0.77.0", "14.0");
        rel.release_notes = "fixed the thing".to_string();
        let mut r = CheckResult {
            channel: Channel::Stable,
            outcome: CheckOutcome::Available {
                current: "0.92.0".to_string(),
                release: Box::new(rel),
            },
            end_of_life: Some(eol("0.92.0", "2026-10-15T00:00:00Z")),
            manifest: None,
        };
        assert_eq!(
            r.to_string(),
            "Update needed to 0.95.2\n\
             Current installed version: 0.92.0\n\
             Channel: Stable\n\
             End of life: 2026-10-15 00:00:00 UTC\n\
             Reason: legacy endpoints shut down\n\
             Changelog: fixed the thing",
        );

        r.end_of_life = None;
        assert!(!r.to_string().contains("End of life"), "{r}");

        let up_to_date = CheckResult {
            channel: Channel::Stable,
            outcome: CheckOutcome::UpToDate {
                current: "0.92.0".to_string(),
            },
            end_of_life: Some(eol("0.92.0", "2026-10-15T00:00:00Z")),
            manifest: None,
        };
        assert!(
            up_to_date
                .to_string()
                .ends_with("Channel: Stable\nEnd of life: 2026-10-15 00:00:00 UTC\nReason: legacy endpoints shut down"),
            "{up_to_date}",
        );
    }

    #[test]
    fn manual_update_hint_matches_the_app_modal() {
        // Keep in step with gnosis_vpn-app's HowToUpdateModal.tsx.
        assert!(MANUAL_UPDATE_HINT.contains("sudo apt-get update"));
        assert!(MANUAL_UPDATE_HINT.contains("sudo apt-get install -y gnosisvpn"));
    }

    /// `pkgutil --check-signature` on the 1.1.0 stable pkg.
    const SIGNED_REPORT: &str = r#"Package "u.pkg":
   Status: signed by a developer certificate issued by Apple for distribution
   Notarization: trusted by the Apple notary service
   Signed with a trusted timestamp on: 2026-11-19 12:44:15 +0000
   Certificate Chain:
    1. Developer ID Installer: Gnosis Ltd. (ZKG876RKJ8)
       Expires: 2027-02-01 22:12:15 +0000
       ------------------------------------------------------------------------
    2. Developer ID Certification Authority
       Expires: 2027-02-01 22:12:15 +0000
       ------------------------------------------------------------------------
    3. Apple Root CA
       Expires: 2035-02-09 21:40:36 +0000
"#;

    #[test]
    fn signature_report_accepts_our_notarized_installer_pkg() {
        assert_eq!(check_signature_report(SIGNED_REPORT), Ok(()));
    }

    #[test]
    fn signature_report_rejects_unsigned_and_unnotarized_pkgs() {
        let unsigned = "Package \"unsigned.pkg\":\n   Status: no signature\n";
        let err = check_signature_report(unsigned).unwrap_err();
        assert!(err.starts_with("pkg is not signed for distribution"), "{err}");

        let unnotarized = SIGNED_REPORT.replace("   Notarization: trusted by the Apple notary service\n", "");
        let err = check_signature_report(&unnotarized).unwrap_err();
        assert!(err.starts_with("pkg is not notarized"), "{err}");
    }

    #[test]
    fn signature_report_rejects_a_foreign_or_wrong_kind_leaf() {
        let other_team = SIGNED_REPORT.replace("Gnosis Ltd. (ZKG876RKJ8)", "Someone (ABCDE12345)");
        let application_cert = SIGNED_REPORT.replace("Developer ID Installer:", "Developer ID Application:");
        let team_only_on_intermediate = other_team.replace(
            "2. Developer ID Certification Authority",
            "2. Developer ID Installer: Gnosis Ltd. (ZKG876RKJ8)",
        );
        for report in [other_team, application_cert, team_only_on_intermediate] {
            let err = check_signature_report(&report).unwrap_err();
            assert!(
                err.starts_with("pkg leaf certificate is not our Developer ID Installer"),
                "{err}"
            );
        }
    }

    const PKG_NAME: &str = "gnosisvpn_1.2.3_arm64.pkg";
    const PKG_BYTES: &[u8] = b"not really a pkg, but bytes with a known hash";

    /// A release whose manifest entry describes `content` published as `filename`.
    fn release_of(filename: &str, content: &[u8]) -> ChannelRelease {
        ChannelRelease {
            download_url: Url::parse(&format!("https://download.gnosisvpn.io/macos/stable/{filename}")).unwrap(),
            size_bytes: ByteSize::b(content.len() as u64),
            sha256: Hash(Sha256::digest(content).into()),
            ..release("1.2.3", "1.0.0", "14.0")
        }
    }

    /// `<temp>/user` holds what a `download` run left, `<temp>/root` is the engine's own directory.
    fn staging_dirs(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("gnosis_vpn-update-stage-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let user = base.join("user");
        std::fs::create_dir_all(&user).unwrap();
        (base.clone(), user, base.join("root"))
    }

    #[tokio::test]
    async fn stage_download_copies_the_file_into_the_engine_directory() {
        use std::os::unix::fs::PermissionsExt;

        let (base, user, root) = staging_dirs("copy");
        let source = user.join(PKG_NAME);
        std::fs::write(&source, PKG_BYTES).unwrap();

        let staged = stage_download(&source, &root).await.unwrap();

        assert_eq!(staged, root.join(PKG_NAME));
        assert_eq!(std::fs::read(&staged).unwrap(), PKG_BYTES);
        assert_eq!(std::fs::metadata(&staged).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(&root).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(source.exists(), "the caller's file is left alone");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn stage_download_refuses_anything_but_a_regular_file() {
        let (base, user, root) = staging_dirs("planted");
        let source = user.join(PKG_NAME);

        let err = stage_download(&source, &root).await.unwrap_err();
        assert!(matches!(err, DownloadError::UnreadableDownload { .. }), "{err}");
        assert!(err.to_string().ends_with("run download first"), "{err}");

        let elsewhere = user.join("elsewhere");
        std::fs::write(&elsewhere, PKG_BYTES).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &source).unwrap();
        let err = stage_download(&source, &root).await.unwrap_err();
        assert!(matches!(err, DownloadError::UnreadableDownload { .. }), "{err}");
        std::fs::remove_file(&source).unwrap();

        assert!(
            std::process::Command::new("mkfifo")
                .arg(&source)
                .status()
                .unwrap()
                .success()
        );
        let err = stage_download(&source, &root).await.unwrap_err();
        assert!(matches!(err, DownloadError::UnreadableDownload { .. }), "{err}");
        std::fs::remove_file(&source).unwrap();

        std::fs::create_dir(&source).unwrap();
        let err = stage_download(&source, &root).await.unwrap_err();
        assert!(matches!(err, DownloadError::UnreadableDownload { .. }), "{err}");

        assert!(!root.join(PKG_NAME).exists(), "nothing was staged");
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn ensure_version_change_gates_a_package_by_its_own_version() {
        let gate =
            |candidate, allow_downgrade| ensure_version_change(candidate, "1.5.0", Channel::Stable, allow_downgrade);

        assert_eq!(gate("1.5.1", false).unwrap(), Ordering::Greater);
        assert!(matches!(gate("1.5.0", false), Err(GateError::AlreadyInstalled { .. })));
        assert!(matches!(gate("1.4.3", false), Err(GateError::Downgrade { .. })));
        assert_eq!(gate("1.4.3", true).unwrap(), Ordering::Less);
        // An older build of another channel is still a downgrade unless that channel was asked for.
        assert!(matches!(
            gate("1.4.3-0.20261218092216", false),
            Err(GateError::Downgrade { .. })
        ));
        assert_eq!(
            ensure_version_change("1.4.3-0.20261218092216", "1.5.0", Channel::Snapshot, false).unwrap(),
            Ordering::Less
        );
    }

    #[test]
    fn product_version_reads_what_productbuild_recorded() {
        let distribution = |product: &str| {
            format!(
                "<installer-gui-script minSpecVersion=\"2\">\n    <title>Gnosis VPN</title>\n    \
                 <pkg-ref id=\"com.gnosisvpn.gnosisvpnclient\" version=\"9.9.9\" auth=\"root\">#GnosisVPN.pkg</pkg-ref>\n    \
                 {product}\n</installer-gui-script>"
            )
        };

        assert_eq!(
            product_version(&distribution(r#"<product version="1.5.0"/>"#)).as_deref(),
            Some("1.5.0")
        );
        assert_eq!(
            product_version(&distribution(r#"<product id="x" version="1.5.1-0.20261219010918"/>"#)).as_deref(),
            Some("1.5.1-0.20261219010918")
        );
        assert_eq!(product_version(&distribution("")), None);
        assert_eq!(product_version(&distribution(r#"<product version=""/>"#)), None);
        assert_eq!(product_version(&distribution(r#"<product id="x"/>"#)), None);
    }

    #[tokio::test]
    async fn verify_artifact_removes_a_file_with_the_wrong_hash() {
        let (base, user, _root) = staging_dirs("hash");
        let path = user.join(PKG_NAME);
        std::fs::write(&path, b"tampered").unwrap();

        let (stage, error) = verify_artifact(&path, &release_of(PKG_NAME, PKG_BYTES))
            .await
            .unwrap_err();

        assert_eq!(stage, UpdateStage::Verify);
        assert!(error.starts_with("sha256 mismatch"), "{error}");
        assert!(!path.exists());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[tokio::test]
    async fn purge_except_keeps_only_the_named_file() {
        let (base, user, root) = staging_dirs("purge");
        for name in ["old.pkg", PKG_NAME, "older.pkg"] {
            std::fs::write(user.join(name), b"x").unwrap();
        }
        let names = |dir: &Path| -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };

        purge_except(&user, Some(PKG_NAME)).await;
        assert_eq!(names(&user), [PKG_NAME]);

        purge_except(&user, None).await;
        assert!(names(&user).is_empty());

        // A directory that was never created is not an error.
        purge_except(&root, None).await;
        std::fs::remove_dir_all(base).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn no_launch_marker_is_written_on_request_and_cleared_otherwise() {
        let base = std::env::temp_dir().join(format!("gnosis_vpn-update-no-launch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let marker = base.join("installer").join("no_launch");

        install_platform::set_no_launch_marker(&marker, true).unwrap();
        assert!(marker.is_file());

        install_platform::set_no_launch_marker(&marker, false).unwrap();
        assert!(!marker.exists());
        // nothing to clear is not an error
        install_platform::set_no_launch_marker(&marker, false).unwrap();

        std::fs::remove_dir_all(base).unwrap();
    }
}
