//! `[sandbox] read` and `[sandbox.env]`: programs that need a toolchain or a package cache from the
//! home directory (draht-dev/ader#42). The home directory here is always a temporary one.

mod common;

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use ader_config::{Config, SandboxBackend};
use ader_engine::CallContext;
use ader_hooks::Redactor;
use ader_tools::{ServiceError, ServiceProgram, ToolHost};
use common::{call, call_tool, code, each_backend, on_path, sh, task, SECRET};
use serde_json::{json, Value};
use tempfile::TempDir;

/// `home/.cargo` with a package and a credential next to it, `bin` for programs on `PATH`, a project
/// and a place for the global file.
struct Machine {
    _dir: TempDir,
    root: PathBuf,
}

impl Machine {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for sub in ["home/.cargo/registry", "bin", "project", "config"] {
            fs::create_dir_all(root.join(sub)).unwrap();
        }
        fs::write(root.join("home/.cargo/registry/package"), "a package\n").unwrap();
        fs::write(root.join("home/.cargo/credentials.toml"), SECRET).unwrap();
        Self { _dir: dir, root }
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    fn script(&self, path: &str, text: &str) {
        fs::create_dir_all(self.at(path).parent().unwrap()).unwrap();
        fs::write(self.at(path), text).unwrap();
        fs::set_permissions(self.at(path), fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// `bin` and the test's own `PATH`.
    fn search(&self) -> OsString {
        let path = std::env::var_os("PATH").unwrap_or_default();
        std::env::join_paths([self.at("bin")].into_iter().chain(std::env::split_paths(&path))).unwrap()
    }

    /// A host whose global file has `sandbox` in its `[sandbox]` section. `@` stands for the root of
    /// this machine.
    fn host(&self, backend: SandboxBackend, sandbox: &str) -> ToolHost {
        self.host_with(backend, sandbox, |_| {})
    }

    fn host_with(&self, backend: SandboxBackend, sandbox: &str, tweak: impl FnOnce(&mut Config)) -> ToolHost {
        let global = self.at("config/ader.toml");
        let text = format!("[sandbox]\n{}\n", sandbox.replace('@', self.root.to_str().unwrap()));
        fs::write(&global, text).unwrap();
        let mut config = Config::load_layered(Some(&global), &self.at("project")).unwrap();
        config.sandbox.backend = backend;
        config.allow.exec = vec!["sh".into()];
        tweak(&mut config);
        common::tool_host(&self.at("project"), &config, Redactor::default(), Some(&self.search()))
    }

    /// `sh -c script`, with `@` as above.
    fn sh(&self, h: &ToolHost, script: &str) -> Value {
        sh(h, &script.replace('@', self.root.to_str().unwrap()))
    }
}

fn stdout(result: &Value) -> &str {
    result["stdout"].as_str().unwrap_or_else(|| panic!("{result}"))
}

#[test]
fn programs_read_the_listed_directory_and_nothing_next_to_it() {
    each_backend(|backend| {
        let m = Machine::new();
        m.script("home/.cargo/registry/tool", "#!/bin/sh\necho ran\n");
        let h = m.host(backend, "read = [\"@/home/.cargo/registry\"]");
        let r = m.sh(&h, "cat @/home/.cargo/registry/package && @/home/.cargo/registry/tool");
        assert_eq!(stdout(&r), "a package\nran\n", "{r}");

        let r = m.sh(&h, "cat @/home/.cargo/credentials.toml");
        assert_ne!(code(&r), 0, "{r}");
        assert!(!r.to_string().contains(SECRET), "{r}");

        let r = m.sh(&h, "echo x > @/home/.cargo/registry/new; echo x >> @/home/.cargo/registry/package");
        assert_ne!(code(&r), 0, "{r}");
        assert!(!m.at("home/.cargo/registry/new").exists());
        assert_eq!(fs::read_to_string(m.at("home/.cargo/registry/package")).unwrap(), "a package\n");

        // The host functions do not know about it.
        let path = m.at("home/.cargo/registry/package");
        let error = call_tool(&h, "fs.read", json!({ "path": path })).unwrap_err();
        assert_eq!(error.fields.get("rule"), Some(&json!("allow.read")), "{error:?}");

        // Without the key nothing of it is there.
        let r = m.sh(&m.host(backend, ""), "cat @/home/.cargo/registry/package");
        assert_ne!(code(&r), 0, "{r}");
    });
}

#[test]
fn a_linked_entry_is_found_under_its_name_and_where_it_leads() {
    each_backend(|backend| {
        let m = Machine::new();
        // The directory above the entry is a link, as with a `~/.cargo` on another disk.
        fs::rename(m.at("home/.cargo"), m.at("disk")).unwrap();
        symlink(m.at("disk"), m.at("home/.cargo")).unwrap();
        // One entry is a link itself, inside another entry.
        m.script("versions/v2/bin/tool", "#!/bin/sh\necho v2\n");
        symlink(m.at("versions/v2"), m.at("home/.cargo/registry/current")).unwrap();
        let h = m.host(
            backend,
            "read = [\"@/home/.cargo/registry\", \"@/home/.cargo/registry/current\", \"@/home/none\"]",
        );
        for path in [
            "home/.cargo/registry/package",
            "disk/registry/package",
            "home/.cargo/registry/current/bin/tool",
            "disk/registry/current/bin/tool",
            "versions/v2/bin/tool",
        ] {
            let r = m.sh(&h, &format!("cat @/{path}"));
            assert_eq!(code(&r), 0, "{path}: {r}");
        }
        for path in ["home/.cargo/credentials.toml", "disk/credentials.toml"] {
            let r = m.sh(&h, &format!("cat @/{path}"));
            assert!(code(&r) != 0 && !r.to_string().contains(SECRET), "{path}: {r}");
        }
    });
}

/// A listed link stays a link: what a relative link behind it leads to depends on where that one lies.
#[test]
fn a_name_that_leads_over_two_links_is_found_with_and_without_the_first_one_listed() {
    each_backend(|backend| {
        let m = Machine::new();
        for dir in ["disk/cache", "disk/versions/v2"] {
            fs::create_dir_all(m.at(dir)).unwrap();
        }
        fs::write(m.at("disk/cache/plain"), "plain\n").unwrap();
        fs::write(m.at("disk/versions/v2/item"), "v2\n").unwrap();
        fs::write(m.at("disk/versions/other"), SECRET).unwrap();
        symlink("../disk/cache", m.at("home/cache")).unwrap();
        symlink("../versions/v2", m.at("disk/cache/current")).unwrap();
        for entries in [
            "\"@/home/cache\", \"@/home/cache/current\"",
            "\"@/home/cache/current\", \"@/home/cache\"",
            "\"@/home/cache/current\"",
        ] {
            let h = m.host(backend, &format!("read = [{entries}]"));
            for path in ["home/cache/current/item", "disk/cache/current/item", "disk/versions/v2/item"] {
                let r = m.sh(&h, &format!("cat @/{path}"));
                assert_eq!(r["stdout"], "v2\n", "{entries}: {path}: {r}");
            }
            let r = m.sh(&h, "cat @/home/cache/plain");
            assert_eq!(code(&r) == 0, entries.contains("cache\""), "{entries}: {r}");
            let r = m.sh(&h, "cat @/disk/versions/other");
            assert!(code(&r) != 0 && !r.to_string().contains(SECRET), "{entries}: {r}");
        }
    });
}

/// A home directory that is a link itself: the directory ader makes for each call lies behind it, too.
#[test]
fn an_entry_and_the_directory_of_the_call_can_lie_behind_the_same_link() {
    each_backend(|backend| {
        let m = Machine::new();
        fs::rename(m.at("home"), m.at("disk")).unwrap();
        symlink("disk", m.at("home")).unwrap();
        let h = m
            .host(backend, "read = [\"@/home/.cargo/registry\"]")
            .with_stage_root(m.at("home/.cache/ader/stage"));
        let r = m.sh(&h, "echo mine > \"$HOME/file\" && cat \"$HOME/file\" @/home/.cargo/registry/package");
        assert_eq!(stdout(&r), "mine\na package\n", "{r}");
    });
}

#[test]
fn an_entry_around_the_project_leaves_the_projects_own_rules_alone() {
    each_backend(|backend| {
        let m = Machine::new();
        for dir in ["work/app/out", "work/app/.git", "work/lib"] {
            fs::create_dir_all(m.at(dir)).unwrap();
        }
        fs::write(m.at("work/lib/data"), "shared\n").unwrap();
        fs::write(m.at("work/app/.git/config"), "[core]\n").unwrap();
        fs::write(m.at("config/ader.toml"), format!("[sandbox]\nread = [{:?}]\n", m.at("work"))).unwrap();
        let mut config = Config::load_layered(Some(&m.at("config/ader.toml")), &m.at("work/app")).unwrap();
        config.sandbox.backend = backend;
        config.allow.exec = vec!["sh".into()];
        config.allow.write = vec!["out".into()];
        let h = common::tool_host(&m.at("work/app"), &config, Redactor::default(), None);
        let r = sh(&h, "cat ../lib/data && echo built > out/file && cat out/file");
        assert_eq!(stdout(&r), "shared\nbuilt\n", "{r}");
        assert_eq!(fs::read_to_string(m.at("work/app/out/file")).unwrap(), "built\n");
        for target in ["../lib/data", "../lib/new", "new", ".git/config"] {
            let r = sh(&h, &format!("echo x >> {target}"));
            assert_ne!(code(&r), 0, "{target}: {r}");
        }
        assert_eq!(fs::read_to_string(m.at("work/lib/data")).unwrap(), "shared\n");
        assert_eq!(fs::read_to_string(m.at("work/app/.git/config")).unwrap(), "[core]\n");
        assert!(!m.at("work/lib/new").exists() && !m.at("work/app/new").exists());
    });
}

/// What a script or a cloned repository can put in the place of an entry must not decide what
/// programs may read.
#[test]
fn a_link_that_scripts_can_change_is_not_followed() {
    each_backend(|backend| {
        let m = Machine::new();
        fs::create_dir_all(m.at("home/.ssh")).unwrap();
        fs::write(m.at("home/.ssh/id_rsa"), SECRET).unwrap();
        // One came with the repository, the other one is a directory until a program replaces it.
        fs::create_dir_all(m.at("project/sub/tools")).unwrap();
        symlink(m.at("home/.ssh"), m.at("project/sub/planted")).unwrap();
        let entries =
            "read = [\"@/project/sub/planted\", \"@/project/sub/tools\", \"@/home/.cargo/registry\"]";
        let h = m.host(backend, entries);
        let r = m.sh(&h, "rm -r sub/tools && ln -s @/home/.ssh sub/tools; ls -l sub");
        assert_eq!(code(&r), 0, "{r}");
        assert!(m.at("project/sub/tools").is_symlink(), "{r}");
        for host in [&h, &m.host(backend, entries)] {
            for path in ["sub/planted/id_rsa", "sub/tools/id_rsa", "@/home/.ssh/id_rsa"] {
                let r = m.sh(host, &format!("cat {path}"));
                assert!(code(&r) != 0 && !r.to_string().contains(SECRET), "{path}: {r}");
            }
            // The other entries still hold.
            assert_eq!(stdout(&m.sh(host, "cat @/home/.cargo/registry/package")), "a package\n");
        }
    });
}

#[test]
fn programs_get_the_fixed_variables_in_every_backend() {
    let check = |backend| {
        let m = Machine::new();
        let h =
            m.host(backend, "env = { CARGO_HOME = \"@/home/.cargo\", PLAIN = \"a $HOME b\", LANG = \"xx\" }");
        let r = m.sh(&h, "printf '%s|%s|%s' \"$CARGO_HOME\" \"$PLAIN\" \"$LANG\"");
        assert_eq!(stdout(&r), format!("{}|a $HOME b|xx", m.at("home/.cargo").display()), "{backend:?}: {r}");
    };
    each_backend(check);
    check(SandboxBackend::Off);
}

#[test]
fn a_program_that_leads_out_of_reach_is_named_with_the_key() {
    each_backend(|backend| {
        let m = Machine::new();
        // As npm lays out a global package, and as pipx lays out a virtual environment.
        m.script("home/npm/lib/tool/cli.sh", "#!/bin/sh\necho linked\n");
        symlink(m.at("home/npm/lib/tool/cli.sh"), m.at("bin/tool")).unwrap();
        fs::create_dir_all(m.at("home/venv/bin")).unwrap();
        symlink("/bin/sh", m.at("home/venv/bin/python")).unwrap();
        m.script(
            "bin/venv-tool",
            &format!("#!{} -u\necho in venv\n", m.at("home/venv/bin/python").display()),
        );
        m.script("bin/broken", "#!/nonexistent/interpreter\n");
        let allow = |c: &mut Config| {
            c.allow.exec = ["tool", "venv-tool", "broken"].map(String::from).into();
        };

        let h = m.host_with(backend, "", allow);
        let error = |cmd: &str| call(&h, json!({ "cmd": cmd })).unwrap_err().message;
        let message = error("tool");
        assert!(message.contains(m.at("home/npm/lib/tool/cli.sh").to_str().unwrap()), "{message}");
        assert!(message.contains("sandbox.read"), "{message}");
        // Under Landlock a link may be followed through a directory that cannot be read.
        if backend == SandboxBackend::Bwrap {
            let message = error("venv-tool");
            assert!(message.contains(m.at("home/venv/bin/python").to_str().unwrap()), "{message}");
            assert!(message.contains("sandbox.read"), "{message}");
        }
        // Nothing the key could help with.
        let message = error("broken");
        assert!(message.contains("could not start `broken`"), "{message}");
        assert!(!message.contains("sandbox.read"), "{message}");

        let h = m.host_with(backend, "read = [\"@/home/npm\", \"@/home/venv\"]", allow);
        for (cmd, says) in [("tool", "linked\n"), ("venv-tool", "in venv\n")] {
            let r = call(&h, json!({ "cmd": cmd })).unwrap();
            assert_eq!(stdout(&r), says, "{r}");
        }
    });
}

/// npm links the program of a package from a `bin` folder, and Node looks for what it loads in every `node_modules`
/// folder above it, so the outermost one is what has to be listed.
#[test]
fn a_program_of_an_npm_package_is_named_with_the_folder_its_dependencies_are_in() {
    each_backend(|backend| {
        let m = Machine::new();
        let folder = m.at("home/lib/node_modules");
        let package = "home/lib/node_modules/@scope/tool/node_modules/inner/cli.sh";
        m.script(
            package,
            &format!("#!/bin/sh\nread -r line < {}/dep/text\necho \"$line\"\n", folder.display()),
        );
        fs::create_dir_all(folder.join("dep")).unwrap();
        fs::write(folder.join("dep/text"), "found\n").unwrap();
        symlink(m.at(package), m.at("bin/tool")).unwrap();

        let run = |sandbox: &str| {
            let h = m.host_with(backend, sandbox, |c| c.allow.exec = vec!["tool".into()]);
            call(&h, json!({ "cmd": "tool" })).map_err(|e| e.message)
        };
        let serve = |sandbox: &str| {
            let (cancel, until) = (AtomicBool::new(false), Instant::now() + Duration::from_secs(30));
            let ctx = CallContext::new(until, &cancel);
            let program = ServiceProgram {
                name: "tool".into(),
                args: vec![],
                env: vec![],
                global: true,
                sandbox: true,
            };
            let mut service = m.host(backend, sandbox).launcher().start(&program, &ctx).unwrap();
            match service.receive(until, &ctx) {
                Err(e) => Err(format!("{e:?}")),
                Ok(line) => Ok(json!({ "stdout": String::from_utf8(line).unwrap() + "\n" })),
            }
        };
        for refused in [run("").unwrap_err(), serve("").unwrap_err()] {
            let named = refused.split(['`', ' ', ',', '"']).any(|word| Path::new(word) == folder);
            assert!(named && refused.contains("sandbox.read"), "{backend:?}: {refused}");
        }
        let listed = "read = [\"@/home/lib/node_modules\"]";
        for ran in [run(listed), serve(listed)] {
            assert_eq!(stdout(&ran.unwrap()), "found\n", "{backend:?}");
        }
    });
}

/// The program of an MCP server gets the same directories and variables, its own `env` last, and the same
/// explanation when it cannot start.
#[test]
fn the_program_of_a_server_is_treated_like_any_other() {
    let ask = |m: &Machine, backend, sandbox: &str| {
        let env = vec![("BOTH".to_owned(), "its own".to_owned())];
        let program =
            ServiceProgram { name: "server".into(), args: vec![], env, global: true, sandbox: true };
        let (cancel, until) = (AtomicBool::new(false), Instant::now() + Duration::from_secs(30));
        let ctx = CallContext::new(until, &cancel);
        let h = m.host(backend, sandbox);
        let mut service = h.launcher().start(&program, &ctx).unwrap_or_else(|e| panic!("{}", e.message));
        let answer = service.send(b"hello", until, &ctx).and_then(|()| service.receive(until, &ctx));
        answer.map(|line| String::from_utf8(line).unwrap())
    };
    let machine = || {
        let m = Machine::new();
        m.script("home/npm/lib/server.sh", "#!/bin/sh\nread -r line\necho \"$line, $LISTED, $BOTH\"\n");
        symlink(m.at("home/npm/lib/server.sh"), m.at("bin/server")).unwrap();
        m
    };
    let answers = |backend| {
        let sandbox = "read = [\"@/home/npm\"]\nenv = { LISTED = \"listed\", BOTH = \"listed\" }";
        assert_eq!(ask(&machine(), backend, sandbox).unwrap(), "hello, listed, its own", "{backend:?}");
    };
    each_backend(|backend| {
        let m = machine();
        let Err(ServiceError::NotStarted(message)) = ask(&m, backend, "") else {
            panic!("{backend:?}: it started")
        };
        assert!(message.starts_with("the sandbox could not start it: "), "{message}");
        assert!(message.contains(m.at("home/npm/lib/server.sh").to_str().unwrap()), "{message}");
        assert!(message.contains("sandbox.read"), "{message}");
        answers(backend);
    });
    answers(SandboxBackend::Off);
}

/// The place a program is in may be listed while a link on the way there is missing. The error names what
/// to list, and with that the program starts.
#[test]
fn a_link_that_is_missing_on_the_way_to_a_program_is_named() {
    each_backend(|backend| {
        let m = Machine::new();
        // As version managers lay it out.
        m.script("versions/v1/tool", "#!/bin/sh\necho tool\n");
        symlink("v1", m.at("versions/current")).unwrap();
        symlink("../versions/current/tool", m.at("bin/tool")).unwrap();
        fs::create_dir_all(m.at("runtime/v1")).unwrap();
        symlink("/bin/sh", m.at("runtime/v1/sh")).unwrap();
        symlink("v1", m.at("runtime/current")).unwrap();
        m.script("bin/script", &format!("#!{}\necho script\n", m.at("runtime/current/sh").display()));

        for (cmd, dir) in [("tool", "versions"), ("script", "runtime")] {
            let run = |read: &str| {
                let h = m.host_with(backend, read, |c| c.allow.exec = vec![cmd.into()]);
                call(&h, json!({ "cmd": cmd }))
            };
            let started = |read: &str| {
                let r = run(read).unwrap_or_else(|e| panic!("{read}: {}", e.message));
                assert_eq!(stdout(&r), format!("{cmd}\n"), "{read}: {r}");
            };
            let only_the_end = format!("read = [\"@/{dir}/v1\"]");
            // Landlock follows a link without asking about it.
            if backend == SandboxBackend::Landlock {
                started(&only_the_end);
            } else {
                let link = m.at(&format!("{dir}/current"));
                for read in [&only_the_end, ""] {
                    let message = run(read).unwrap_err().message;
                    let named = message.split([' ', ',']).any(|word| Path::new(word) == link);
                    assert!(named && message.contains("sandbox.read"), "{read}: {message}");
                }
            }
            started(&format!("read = [\"@/{dir}/v1\", \"@/{dir}/current\"]"));
            started(&format!("read = [\"@/{dir}/current\"]"));
        }
    });
}

/// What a package manager prints when it cannot get a dependency, one line for each way it says so: the
/// program, where it prints and the line. Those of cargo 1.99 and go 1.26 were seen, those of Maven are
/// from its documentation.
const NOT_FETCHED: [(&str, u8, &str); 11] = [
    ("cargo", 2, "error: no matching package named `itoa` found"),
    ("cargo", 2, "  unable to update registry `crates-io`"),
    ("cargo", 2, "error: failed to download `itoa v1.0.0`"),
    ("cargo", 2, "  network failure seems to have happened"),
    ("cargo", 2, "  can't checkout from 'https://github.com/dtolnay/itoa': you are in the offline mode (--offline)"),
    ("go", 2, "go: example.com/dep@v1.0.0: Get \"https://proxy.golang.org/example.com/dep/@v/v1.0.0.mod\": dial tcp"),
    ("go", 2, "a_test.go:3:20: example.com/dep@v1.0.0: module lookup disabled by GOPROXY=off"),
    ("go", 2, "unrecognized import path \"example.com/dep\": https fetch: Get \"https://example.com/dep?go-get=1\""),
    ("mvn", 1, "[ERROR] Failed to execute goal on project app: Could not resolve dependencies for project a:app:jar:1"),
    ("mvn", 1, "[ERROR] Plugin org.example:plugin:3.0 or one of its dependencies could not be resolved"),
    ("mvn", 1, "[FATAL] Non-resolvable parent POM for a:app:1: Could not transfer artifact"),
];

/// What they print when something else went wrong.
const OTHER_FAILURES: [(&str, u8, &str); 6] = [
    ("cargo", 2, "warning: spurious network error (3 tries remaining): [6] Could not resolve hostname"),
    ("cargo", 1, "test t ... FAILED\n\nassertion `left == right` failed\ntest result: FAILED. 0 passed; 1 failed"),
    ("cargo", 2, "error[E0308]: mismatched types\nerror: could not compile `app` (lib) due to 1 previous error"),
    ("go", 1, "--- FAIL: TestTwo (0.00s)\n    a_test.go:5: wrong\nFAIL\nFAIL\tapp\t0.006s"),
    ("go", 2, "a_test.go:3:20: missing go.sum entry for module providing package example.com/dep"),
    ("mvn", 1, "[ERROR] Failed to execute goal surefire:test (default-test) on project app: There are test failures."),
];

/// The real binary, because it reads `HOME` from its environment.
#[test]
fn a_package_manager_that_cannot_get_a_dependency_gets_a_hint() {
    each_backend(|backend| {
        let m = Machine::new();
        for tool in ["cargo", "go", "mvn", "npm"] {
            m.script(&format!("bin/{tool}"), "#!/bin/sh\nprintf '%s\\n' \"$3\" >&\"$2\"\nexit \"$1\"\n");
        }
        fs::create_dir_all(m.at("home/go/pkg/mod")).unwrap();
        fs::write(m.at("project/ader.toml"), "[allow]\nexec = [\"cargo\", \"go\", \"mvn\", \"npm\"]\n")
            .unwrap();
        // The hint for each call, which prints one line and ends with `exit`.
        let hints = |keys: &str, exit: u8, calls: &[(&str, u8, &str)]| -> Vec<Value> {
            let bwrap = common::bwrap_path().map_or(String::new(), |p| format!("bwrap_path = {p:?}\n"));
            let backend = format!("{backend:?}").to_lowercase();
            let global = format!("[sandbox]\nbackend = \"{backend}\"\n{bwrap}{keys}\n");
            fs::write(m.at("config/ader.toml"), global).unwrap();
            let script = format!(
                "const out = []; \
                 for (const [cmd, to, line] of {}) \
                 out.push((await tools.exec({{ cmd, args: ['{exit}', String(to), line] }})).sandbox_hint ?? null); \
                 await tools.fs.write({{ path: 'out.json', content: JSON.stringify(out) }})",
                json!(calls)
            );
            let out = task::run(&m.at("project"), &m.at("config"), &[&script], |c| {
                c.env("HOME", m.at("home")).env("PATH", m.search());
            });
            assert_eq!(out.status.code(), Some(0), "{out:?}");
            let text =
                fs::read_to_string(m.at("project/out.json")).unwrap_or_else(|e| panic!("{e}: {out:?}"));
            serde_json::from_str(&text).unwrap()
        };
        let none = |calls: &[(&str, u8, &str)]| vec![Value::Null; calls.len()];

        // There is no such cache.
        assert_eq!(hints("", 1, &NOT_FETCHED[8..]), none(&NOT_FETCHED[8..]));
        fs::create_dir_all(m.at("home/.m2/repository")).unwrap();
        for ((cmd, _, line), hint) in NOT_FETCHED.iter().zip(hints("", 1, &NOT_FETCHED)) {
            let hint = hint.as_str().unwrap_or_else(|| panic!("no hint for {line}"));
            let cache = match *cmd {
                "cargo" => "~/.cargo/registry",
                "go" => "~/go/pkg/mod",
                _ => "~/.m2/repository",
            };
            for part in [cache, "sandbox.read", "sandbox.env"] {
                assert!(hint.contains(part), "{hint}");
            }
            assert!(!hint.contains(m.at("home").to_str().unwrap()), "{hint}");
        }
        // Everyday work; it worked in the end; there is no entry for this program; the cache is listed.
        for hint in hints("", 1, &OTHER_FAILURES) {
            assert!(!hint.as_str().unwrap_or_default().contains("sandbox.read"), "{hint}");
        }
        assert_eq!(hints("", 0, &NOT_FETCHED), none(&NOT_FETCHED));
        assert_eq!(hints("", 1, &[("npm", 2, NOT_FETCHED[0].2)]), [Value::Null]);
        let listed = "read = [\"~/.cargo/registry\", \"~/go/pkg\", \"~/.m2/repository\"]";
        assert_eq!(hints(listed, 1, &NOT_FETCHED), none(&NOT_FETCHED));
    });
}

/// What the guide tells users of rustup to list, for a `cargo` that is rustup's: more entries for `read` and for
/// `env`, each after a comma. Rustup names its directory and the toolchain to every program it starts, so also to
/// `cargo test` and this process.
fn rustup() -> (String, String) {
    let var = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
    let Some(home) = var("RUSTUP_HOME") else { return Default::default() };
    let toolchain =
        var("RUSTUP_TOOLCHAIN").map(|name| format!(", RUSTUP_TOOLCHAIN = {name:?}")).unwrap_or_default();
    (format!(", {home:?}"), format!(", RUSTUP_HOME = {home:?}{toolchain}"))
}

/// A dependency from a package cache in the home directory, without a network: the cache here is a
/// directory of sources that `config.toml` in the same place names instead of crates.io.
#[test]
fn cargo_builds_with_a_package_from_the_cache_in_the_home_directory() {
    each_backend(|backend| {
        if !on_path("cargo") {
            return eprintln!("SKIPPED: cargo is not on PATH");
        }
        let m = Machine::new();
        let cache = m.at("home/.cargo/registry/sources");
        let files = [
            (cache.join("dep/Cargo.toml"), "[package]\nname = \"dep\"\nversion = \"1.2.0\"\nedition = \"2021\"\n".into()),
            (cache.join("dep/src/lib.rs"), "pub fn two() -> u8 { 2 }\n".into()),
            (cache.join("dep/.cargo-checksum.json"), "{\"files\":{},\"package\":null}".into()),
            (
                m.at("home/.cargo/config.toml"),
                format!(
                    "[source.crates-io]\nreplace-with = \"home\"\n[source.home]\ndirectory = {cache:?}\n"
                ),
            ),
            (
                m.at("project/app/Cargo.toml"),
                "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n[dependencies]\ndep = \"1\"\n".into(),
            ),
            (m.at("project/app/src/lib.rs"), "#[test]\nfn it_adds() { assert_eq!(dep::two(), 2); }\n".into()),
        ];
        for (path, text) in files {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        let test = |sandbox: &str| {
            let h = m.host_with(backend, sandbox, |c| c.allow.exec = vec!["cargo".into()]);
            let args = json!({"cmd": "cargo", "args": ["test", "--offline"], "cwd": "app", "timeout_s": 300});
            call(&h, args).unwrap()
        };
        let (read, env) = rustup();
        let list = |entries: &str| entries.trim_start_matches(", ").to_owned();
        let r = test(&format!("read = [{}]\nenv = {{ {} }}", list(&read), list(&env)));
        assert_ne!(code(&r), 0, "{r}");
        assert!(r["stderr"].as_str().unwrap().contains("no matching package named `dep` found"), "{r}");
        let r = test(&format!(
            "read = [\"@/home/.cargo/registry\", \"@/home/.cargo/config.toml\"{read}]\n\
             env = {{ CARGO_HOME = \"@/home/.cargo\"{env} }}"
        ));
        assert_eq!(code(&r), 0, "{r}");
        assert!(stdout(&r).contains("test it_adds ... ok"), "{r}");
    });
}

/// The keys belong to the user: a cloned project cannot show programs another directory. What it wrote
/// there is not even looked at, so the answer does not depend on what is in the home directory.
#[test]
fn a_project_file_that_sets_a_key_ends_with_a_usage_error() {
    let m = Machine::new();
    fs::create_dir_all(m.at("home/closed/lib")).unwrap();
    fs::set_permissions(m.at("home/closed"), fs::Permissions::from_mode(0o000)).unwrap();
    let home = m.at("home");
    let results = [
        ("read = [\"~/.ssh\"]", home.as_path()),
        ("read = [\"~/closed/lib\"]", &home),
        ("read = [\"~/.ssh\"]", Path::new("")),
        ("read = 1", &home),
        ("env = { CARGO_HOME = \"/x\" }", &home),
        ("env = { CARGO_HOME = \"~/x\" }", Path::new("")),
    ]
    .map(|(key, home)| {
        fs::write(m.at("project/ader.toml"), format!("[sandbox]\n{key}\n")).unwrap();
        let out = task::run(&m.at("project"), &m.at("config"), &[], |c| {
            c.env("HOME", home);
        });
        (key, home, out)
    });
    // Before anything can fail, so that the directory can be removed.
    fs::set_permissions(m.at("home/closed"), fs::Permissions::from_mode(0o700)).unwrap();
    for (key, home, out) in results {
        let error = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(2), "{key} with HOME={home:?}: {error}");
        let field = format!("sandbox.{}", key.split(' ').next().unwrap());
        let file = m.at("config/ader.toml");
        let says = format!("ader.toml:2: {field}: only the global file {} may set this", file.display());
        assert!(error.starts_with(&says), "{error}");
    }
}
