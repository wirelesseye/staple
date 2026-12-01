//! The macro server for programs that embed the compiler, such as its own
//! tests: the same server `staple __macro-server` runs, started the same way.

use std::process::ExitCode;

fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    if arguments.len() != 1 || arguments[0] != "__macro-server" {
        eprintln!("staple-macro-server: expected `__macro-server` and nothing else");
        return ExitCode::FAILURE;
    }
    match staple_compiler::macro_runtime::server::run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("staple-macro-server: {message}");
            ExitCode::FAILURE
        }
    }
}
