//! The sandbox helper without the rest of `ader`: `ToolHost::with_helper` can point at this
//! binary where the running executable is not `ader` (the tests, other embedders).

use std::process::ExitCode;

fn main() -> ExitCode {
    ader_sandbox::dispatch(std::env::args_os()).unwrap_or(ExitCode::FAILURE)
}
