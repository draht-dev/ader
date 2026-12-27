//! A worker that misbehaves on purpose, for the tests of how the parent copes. Not part of the product.

use std::process::ExitCode;

fn main() -> ExitCode {
    ader_tools::code_parse_faulty(std::env::args_os()).unwrap_or(ExitCode::FAILURE)
}
