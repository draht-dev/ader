//! `allow.read` and `allow.write` take paths, not patterns.

use std::fs;
use std::path::Path;

use ader_config::Config;

/// `["**"]` would be a folder of that name, so that everything is refused and nobody knows why.
#[test]
fn a_star_in_an_allowed_path_is_an_error_in_both_files() {
    let dir = tempfile::tempdir().unwrap();
    let global = dir.path().join("global.toml");
    let project = dir.path().join("ader.toml");
    for field in ["read", "write"] {
        for entry in ["**", "*", "src/**", "src/*.rs", "a*b"] {
            let text = format!("[allow]\n{field} = [\"src\",\n  \"{entry}\"]\n");
            for file in [&global, &project] {
                fs::write(&global, "").unwrap();
                fs::write(&project, "").unwrap();
                fs::write(file, &text).unwrap();
                let e = Config::load_layered(Some(&global), dir.path()).expect_err(&text);
                let key = format!("allow.{field}");
                assert_eq!((e.line, e.field.as_deref()), (Some(3), Some(key.as_str())), "{e}");
                assert_eq!(e.path.file_name(), file.file_name(), "{e}");
                assert!(e.message.contains(&format!("`{key}` takes paths, not patterns")), "{e}");
            }
        }
    }
}

#[test]
fn other_signs_of_patterns_are_normal_in_folder_names() {
    let text =
        "[allow]\nread = [\"app/[id]\", \"app/(group)\", \"what?\", \"{a}\"]\nwrite = [\"app/[id]\"]\n";
    let config = Config::parse(text, Path::new("ader.toml")).unwrap();
    assert_eq!(config.allow.read, ["app/[id]", "app/(group)", "what?", "{a}"]);
}
