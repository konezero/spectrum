use std::process::ExitCode;

use spectrum_cli::{Command, USAGE, diagnose, parse, run, snapshot_to, version_line};

mod canvas_adapter;
mod capture_worker;
mod component_tracks;
mod compose;
mod headless_mcp;
mod input_lock;
mod input_worker;
mod interaction_batch;
mod mcp;
mod tool_domains;
mod wait_response;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "mcp") {
        return match mcp::run(&args[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("spectrum mcp: {error}");
                ExitCode::from(2)
            }
        };
    }
    match parse(&args) {
        Ok(Command::Help) => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Ok(Command::Version) => {
            println!("{}", version_line());
            ExitCode::SUCCESS
        }
        Ok(Command::Diagnose) => {
            println!("{}", diagnose());
            ExitCode::SUCCESS
        }
        Ok(command @ (Command::Run(_) | Command::Snapshot(..))) => {
            let outcome = match &command {
                Command::Snapshot(opts, out) => snapshot_to(opts, out),
                Command::Run(opts) => run(opts),
                Command::Help | Command::Version | Command::Diagnose => {
                    unreachable!("matched above")
                }
            };
            println!("{}", outcome.report);
            if outcome.failed {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(message) => {
            eprintln!("spectrum: {message}\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
