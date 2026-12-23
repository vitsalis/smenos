use std::path::Path;
use std::process::ExitCode;

const EXIT_USAGE: u8 = 2;

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [command, directory] = arguments.as_slice() else {
        eprintln!("usage: agent run <session>");
        return ExitCode::from(EXIT_USAGE);
    };
    if command != "run" {
        eprintln!("usage: agent run <session>");
        return ExitCode::from(EXIT_USAGE);
    }
    agent::run_session_cli(Path::new(directory))
}
