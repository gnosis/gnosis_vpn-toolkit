use std::process;

use serde::Serialize;

use gnosis_vpn_telemetry::cli::{self, Command};
use gnosis_vpn_telemetry::commands;
use gnosis_vpn_telemetry::error::Error;
use gnosis_vpn_telemetry::state::StateDir;
use gnosis_vpn_toolkit_common::logging;
use gnosis_vpn_toolkit_common::output::OutputFormat;

#[tokio::main]
async fn main() {
    logging::setup(None);
    let cli = cli::parse();
    let format = cli.output.unwrap_or(OutputFormat::Plain);
    let code = match run(cli, format).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            err.exit_code()
        }
    };
    process::exit(code);
}

async fn run(cli: cli::Cli, format: OutputFormat) -> Result<exitcode::ExitCode, Error> {
    let dir = StateDir::open(cli.state_dir)?;
    match cli.command {
        Command::Start(args) => {
            if let Some(status) = commands::start(&dir, &args).await? {
                print(format, &status);
            }
            Ok(exitcode::OK)
        }
        Command::Status => {
            let status = commands::status(&dir)?;
            print(format, &status);
            Ok(status.exit_code())
        }
        Command::Stop => {
            print(format, &commands::stop(&dir).await?);
            Ok(exitcode::OK)
        }
    }
}

fn print<T: Serialize + std::fmt::Display>(format: OutputFormat, value: &T) {
    match format {
        OutputFormat::Plain => println!("{value}"),
        OutputFormat::Json => match serde_json::to_string(value) {
            Ok(line) => println!("{line}"),
            Err(err) => eprintln!("error: unable to render the result: {err}"),
        },
    }
}
