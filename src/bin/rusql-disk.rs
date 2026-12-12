//! Disk-authoritative SQL script runner.
#![forbid(unsafe_code)]
#[path = "../disk_cli.rs"]
mod disk_cli;
fn main() -> std::process::ExitCode {
    match disk_cli::run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}
