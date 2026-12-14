#![forbid(unsafe_code)]

use std::process::ExitCode;

use bitefoundry_runtime::cli::{run_with_adaptive_runtime, JsonErrorEnvelope};
use clap::Parser;
use xlsx_cli::cli::{self, Cli};

fn main() -> ExitCode {
    // Usage errors exit 1 like every other failure; help and version exit 0.
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            let _ = err.print();
            return if err.use_stderr() {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            };
        }
    };
    let json = cli.wants_json();
    let multi_thread = matches!(cli.command, Some(cli::Command::Serve { .. }));
    if matches!(
        cli::resolve_launch(&cli),
        Ok(cli::LaunchPlan::Interactive(_))
    ) {
        bitefoundry_tui_chrome::install_panic_hook();
    }
    match run_with_adaptive_runtime(multi_thread, move || cli::run(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if json {
                println!(
                    "{}",
                    JsonErrorEnvelope::from_anyhow("command_error", &err).to_json_string()
                );
            } else {
                eprintln!("error: {err:#}");
            }
            ExitCode::FAILURE
        }
    }
}
