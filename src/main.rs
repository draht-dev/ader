//! ader: minimal coding-agent harness with exactly one tool, `codemode`.
//!
//! Status: scaffold only. Architecture and slices: draht-dev/ops#198.

fn main() {
    println!("ader {}", env!("CARGO_PKG_VERSION"));
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_is_set() {
        assert!(!env!("CARGO_PKG_VERSION").is_empty());
    }
}
