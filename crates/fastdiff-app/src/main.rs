//! fastdiff: fast directory, file and git ref comparison.

mod cli;
mod config;
mod definition;
mod headless;
mod headless_review;
mod textdiff;
mod input;
mod mcp;
mod mcp_text;
#[cfg(test)]
mod test_util;
mod ui;

use std::process::ExitCode;

use clap::Parser;

fn main() -> ExitCode {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let args = cli::Args::parse();
    if args.mcp {
        return mcp::bridge();
    }
    if args.serve {
        ui::serve();
        return ExitCode::SUCCESS;
    }
    if args.review_status || args.review_report {
        return match headless_review::run(&args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("fastdiff: {e:#}");
                ExitCode::from(2)
            }
        };
    }
    let request = match cli::resolve(&args) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("fastdiff: {e:#}");
            return ExitCode::from(2);
        }
    };
    if args.stat || args.json || args.brief {
        return match headless::run(&request, &args) {
            Ok(differs) => ExitCode::from(u8::from(differs)),
            Err(e) => {
                eprintln!("fastdiff: {e:#}");
                ExitCode::from(2)
            }
        };
    }
    // A running fastdiff shows it in the window of its project, and this waits until it is closed.
    if mcp::hand_over(&args) {
        return ExitCode::SUCCESS;
    }
    let origin = (!matches!(request, input::Request::Start)).then(|| cli::origin(&args));
    ui::run(request, origin, args);
    ExitCode::SUCCESS
}
