//! The code parser's worker, for tests of this crate that are not the ader binary. The ader binary runs the
//! same role when its first argument is `__code-parse`.

use std::process::ExitCode;

fn main() -> ExitCode {
    ader_tools::code_parse_dispatch(std::env::args_os()).unwrap_or(ExitCode::FAILURE)
}
