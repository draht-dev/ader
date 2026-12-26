//! A worker that misbehaves on purpose, for the tests of how the parent copes. Not part of the product.

use std::process::ExitCode;

fn main() -> ExitCode {
    if let Err(why) = ader_sandbox::close_inherited(None) {
        eprintln!("{why}");
        return ExitCode::FAILURE;
    }
    ader_tools::code_parse_faulty(std::env::args_os()).unwrap_or(ExitCode::FAILURE)
}
