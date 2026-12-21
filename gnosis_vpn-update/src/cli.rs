use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

pub use gnosis_vpn_toolkit_common::output::OutputFormat;

use crate::manifest::Channel;

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum ChannelArg {
    Stable,
    Snapshot,
    Experimental,
}

impl From<ChannelArg> for Channel {
    fn from(value: ChannelArg) -> Self {
        match value {
            ChannelArg::Stable => Channel::Stable,
            ChannelArg::Snapshot => Channel::Snapshot,
            ChannelArg::Experimental => Channel::Experimental,
        }
    }
}

/// Gnosis VPN toolkit — companion utilities for the Gnosis VPN client.
/// stdout carries the result (NDJSON with `--output json`); stderr is logs.
#[derive(Debug, Parser)]
#[command(name = "gnosis_vpn-update", version, about, long_about = None)]
pub struct Cli {
    /// Output format for everything written to stdout. Defaults to `plain`;
    /// machine consumers pass `json`.
    #[arg(short = 'o', long = "output", value_enum, global = true)]
    pub output: Option<OutputFormat>,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Download and install an update, streaming progress on stdout.
    ///
    /// Must be run with privileges sufficient to install system packages
    /// (root). The caller decides whether the VPN must be connected first.
    Update(UpdateArgs),

    /// Download and verify an update without installing it, streaming
    /// progress on stdout.
    ///
    /// Needs no privileges: the package lands in the calling user's cache and
    /// the final status names its path, which `install --file` takes.
    Download(DownloadArgs),

    /// Install a package that `download` fetched, without using the network.
    ///
    /// Must be run with privileges sufficient to install system packages
    /// (root). The file is copied, then its signature and the version recorded
    /// inside it are checked before it is installed.
    Install(InstallArgs),

    /// Check whether an update is available; prints one result on stdout.
    CheckUpdate(CheckArgs),

    /// Print this toolkit's version and the installed package's. Human-readable
    /// unless `--output json` is passed.
    Version,
}

#[derive(Debug, clap::Args)]
pub struct UpdateArgs {
    /// Release channel to install from; defaults to the channel of the
    /// currently installed version
    #[arg(short = 'c', long, value_enum)]
    pub channel: Option<ChannelArg>,

    /// Permit installing an older release than the current one
    #[arg(long)]
    pub allow_downgrade: bool,

    /// Ignored: the caller decides about the VPN, older apps still pass it.
    #[arg(short = 'f', long, hide = true)]
    pub force: bool,
}

#[derive(Debug, clap::Args)]
pub struct DownloadArgs {
    /// Release channel to download from; defaults to the channel of the
    /// currently installed version
    #[arg(short = 'c', long, value_enum)]
    pub channel: Option<ChannelArg>,

    /// Permit downloading an older release than the current one
    #[arg(long)]
    pub allow_downgrade: bool,
}

#[derive(Debug, clap::Args)]
pub struct InstallArgs {
    /// The package to install: the path `download` reported
    #[arg(long, value_name = "PATH")]
    pub file: PathBuf,

    /// Release channel the package was downloaded from; defaults to the
    /// channel of the currently installed version. Naming another channel
    /// skips the newer-version check
    #[arg(short = 'c', long, value_enum)]
    pub channel: Option<ChannelArg>,

    /// Permit installing an older release than the current one
    #[arg(long)]
    pub allow_downgrade: bool,

    /// Leave the app closed once the install finishes, for an update started
    /// while the user was quitting
    #[arg(long)]
    pub no_launch: bool,
}

#[derive(Debug, clap::Args)]
pub struct CheckArgs {
    /// Release channel to check; defaults to the channel of the currently
    /// installed version
    #[arg(short = 'c', long, value_enum)]
    pub channel: Option<ChannelArg>,

    /// Ignored: the caller decides about the VPN, older apps still pass it.
    #[arg(short = 'f', long, hide = true)]
    pub force: bool,
}

pub fn parse() -> Cli {
    Cli::parse()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_from(args: &[&str]) -> Result<Command, clap::Error> {
        Cli::try_parse_from(std::iter::once(&"gnosis_vpn-update").chain(args)).map(|cli| cli.command)
    }

    #[test]
    fn download_takes_the_update_options() {
        let Command::Download(args) = parse_from(&["download", "--channel", "snapshot", "--allow-downgrade"]).unwrap()
        else {
            panic!("not a download command");
        };
        assert!(matches!(args.channel, Some(ChannelArg::Snapshot)));
        assert!(args.allow_downgrade);
    }

    #[test]
    fn install_requires_the_downloaded_file() {
        let Command::Install(args) = parse_from(&["install", "--file", "/tmp/gnosisvpn.pkg"]).unwrap() else {
            panic!("not an install command");
        };
        assert_eq!(args.file, PathBuf::from("/tmp/gnosisvpn.pkg"));
        assert!(args.channel.is_none());
        assert!(!args.no_launch);

        assert!(parse_from(&["install"]).is_err());
    }

    #[test]
    fn only_install_takes_no_launch() {
        let Command::Install(args) = parse_from(&["install", "--file", "/tmp/gnosisvpn.pkg", "--no-launch"]).unwrap()
        else {
            panic!("not an install command");
        };
        assert!(args.no_launch);

        assert!(parse_from(&["update", "--no-launch"]).is_err());
        assert!(parse_from(&["download", "--no-launch"]).is_err());
    }
}
