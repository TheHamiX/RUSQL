//! Disk-authoritative SQL command line interface.
#![forbid(unsafe_code)]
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
