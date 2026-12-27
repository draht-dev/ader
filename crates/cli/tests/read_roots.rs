//! What programs may read is what `allow.read` named when the task began.

mod common;

use std::fs;

use common::{code, each_backend, host, sh, Fixture, SECRET};

/// A directory of `allow.read` below one that programs may write to. A grant follows links, so what a
/// program puts in the place of the directory must not become readable.
#[test]
fn a_read_root_that_a_program_replaces_with_a_link_shows_nothing_new() {
    each_backend(|backend| {
        let f = Fixture::new();
        fs::create_dir_all(f.root().join("data/in")).unwrap();
        let h = host(f.root(), backend, |c| c.allow.read = vec![".".into(), "data/in".into()]);
        let ssh = f.outside().join(".ssh");
        let r = sh(&h, &format!("rm -r data/in && ln -s {} data/in", ssh.display()));
        assert_eq!(code(&r), 0, "{r}");
        for path in ["data/in/id_rsa".into(), ssh.join("id_rsa").display().to_string()] {
            let r = sh(&h, &format!("cat {path}"));
            assert!(code(&r) != 0 && !r.to_string().contains(SECRET), "{path}: {r}");
        }
        // The rest of the project is still there.
        assert_eq!(sh(&h, "cat src/a.txt")["stdout"], "source\n");
    });
}
