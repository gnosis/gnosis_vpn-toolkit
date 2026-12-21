use std::process;

use gnosis_vpn_telemetry::cli;
use gnosis_vpn_telemetry::error::Error;
use gnosis_vpn_telemetry::forward;
use gnosis_vpn_telemetry::settings::Settings;
use gnosis_vpn_toolkit_common::logging;

#[tokio::main]
async fn main() {
    logging::setup(None);
    let code = match run(cli::parse()).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err}");
            err.exit_code()
        }
    };
    process::exit(code);
}

async fn run(cli: cli::Cli) -> Result<exitcode::ExitCode, Error> {
    let settings = Settings::from_args(&cli)?;
    if cli.check {
        println!("{}", forward::check(&settings).await?);
    } else {
        forward::run(&settings).await?;
    }
    Ok(exitcode::OK)
}
