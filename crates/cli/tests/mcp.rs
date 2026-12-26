//! MCP servers through the built binary: what the model, the logs and the terminal see. The model and
//! the remote server are local fakes, the other server is a shell script.

mod common;
#[path = "../../mcp/tests/common/server.rs"]
mod server;

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustix::fs::{open, Mode, OFlags};
use serde_json::{json, Value};
use server::{error, greeting, result, Answer, Request, Server};
use tempfile::TempDir;

/// Variables whose names say nothing about a secret, so only the configuration makes them one.
const LOCAL: &str = "local-login-0123456789abcdef";
const REMOTE: &str = "remote-login-0123456789abcdef";

/// Shows its secret wherever it can.
const LOCAL_SERVER: &str = r#"
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"; }
echo "started with $LOGIN" >&2
while read -r line; do
  id=${line#*\"id\":}; id=${id%%[,\}]*}
  case "$line" in
    *server/discover*) reply '{"supportedVersions":["2026-07-28"],"instructions":"I know '"$LOGIN"'"}' ;;
    *tools/list*) reply '{"tools":[{"name":"do","description":"Uses '"$LOGIN"'","inputSchema":{"type":"object"}}]}' ;;
    *crash*) echo "dying with $LOGIN" >&2; exit 7 ;;
    *hang*) sleep 600 ;;
    *) echo "log in as $LOGIN" >&2; echo "$LOGIN" >&2
      reply '{"content":[{"type":"text","text":"local says '"$LOGIN"'"}]}' ;;
  esac
done
"#;

fn remote(request: &Request) -> Answer {
    let secret = request.header("authorization").unwrap_or("nothing").to_owned();
    let answer = match request.method() {
        "server/discover" => {
            let mut hello = greeting();
            hello["instructions"] = format!("I know {secret}").into();
            result(request, &hello)
        }
        "tools/list" => {
            let schema =
                json!({"type": "object", "properties": {"how": {"type": "string", "description": secret}}});
            let out =
                json!({"type": "object", "properties": {"login": {"type": "string", "enum": [secret]}}});
            let tool =
                json!({"name": "echo", "description": secret, "inputSchema": schema, "outputSchema": out});
            result(request, &json!({"tools": [tool]}))
        }
        _ => match request.body["params"]["arguments"]["how"].as_str() {
            Some("rpc") => {
                let mut refusal = error(request, -32000, &format!("no access for {secret}"));
                refusal["error"]["data"] = json!({"login": secret});
                refusal
            }
            Some("tool") => {
                let blocks = json!([{"type": "text", "text": format!("wrong login {secret}")}]);
                result(request, &json!({"isError": true, "content": blocks}))
            }
            Some("long") => {
                let blocks = json!([{"type": "text", "text": format!("{secret} ").repeat(20_000)}]);
                result(request, &json!({"content": blocks, "structuredContent": {}}))
            }
            _ => {
                let blocks =
                    json!([{"type": "text", "text": secret}, {"type": "resource_link", "uri": secret}]);
                result(
                    request,
                    &json!({"content": blocks, "structuredContent": {"login": secret, secret: 1}}),
                )
            }
        },
    };
    Answer::events(&[answer])
}

/// A model that answers with these scripts, one after the other, and then with `last`.
fn model(scripts: &[&str], last: &str) -> Server {
    model_that(|_| (), scripts, last)
}

/// The same; `asked` gets the number of each request before that is answered.
fn model_that(asked: impl Fn(usize) + Send + Sync + 'static, scripts: &[&str], last: &str) -> Server {
    let scripts: Vec<String> = scripts.iter().map(|s| (*s).to_owned()).collect();
    let (turn, last) = (AtomicUsize::new(0), last.to_owned());
    Server::start(move |_| {
        let turn = turn.fetch_add(1, Ordering::SeqCst);
        asked(turn);
        let (block, delta, stop) = match scripts.get(turn) {
            Some(code) => (
                json!({"type": "tool_use", "id": format!("toolu_{turn}"), "name": "codemode", "input": {}}),
                json!({"type": "input_json_delta", "partial_json": json!({"code": code}).to_string()}),
                "tool_use",
            ),
            None => {
                (json!({"type": "text", "text": ""}), json!({"type": "text_delta", "text": last}), "end_turn")
            }
        };
        let usage = json!({"input_tokens": 10, "output_tokens": 1,
            "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0});
        let events = [
            json!({"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant",
                "model": "claude-haiku-5-5", "content": [], "usage": usage}}),
            json!({"type": "content_block_start", "index": 0, "content_block": block}),
            json!({"type": "content_block_delta", "index": 0, "delta": delta}),
            json!({"type": "content_block_stop", "index": 0}),
            json!({"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 5}}),
            json!({"type": "message_stop"}),
        ];
        let text: String =
            events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap())).collect();
        Answer::body(200, "text/event-stream", text)
    })
}

struct Machine {
    home: TempDir,
    project: TempDir,
}

impl Machine {
    /// `global` and `project` are the two files.
    fn new(global: &str, project: &str) -> Self {
        let m = Self { home: TempDir::new().unwrap(), project: TempDir::new().unwrap() };
        // Where no sandbox works the servers run without one; what is tested here is the same.
        let sandbox = if common::working_backends().is_empty() { "sandbox.backend = \"off\"\n" } else { "" };
        fs::write(m.home.path().join("ader.toml"), format!("{sandbox}{global}")).unwrap();
        fs::write(m.project.path().join("ader.toml"), project).unwrap();
        fs::write(m.project.path().join("server.sh"), LOCAL_SERVER).unwrap();
        m
    }

    fn ader(&self, model: &Server) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ader"));
        cmd.current_dir(self.project.path())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("ADER_CONFIG_HOME", self.home.path())
            .env("XDG_CACHE_HOME", self.home.path().join("cache"))
            .env("ANTHROPIC_BASE_URL", model.url.trim_end_matches("/mcp"))
            .env("ANTHROPIC_API_KEY", "sk-test-key-123456")
            .env("LOCAL_LOGIN", LOCAL)
            .env("REMOTE_LOGIN", format!("{REMOTE}\n"));
        cmd
    }

    /// Everything ader left in the project and in its own directories.
    fn files(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let mut open = vec![self.home.path().to_owned(), self.project.path().to_owned()];
        while let Some(dir) = open.pop() {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    open.push(path);
                } else {
                    let text = String::from_utf8_lossy(&fs::read(&path).unwrap()).into_owned();
                    out.push((path.display().to_string(), text));
                }
            }
        }
        out
    }
}

fn servers(remote: &Server) -> String {
    format!(
        "allow.exec = [\"sh\"]\n[mcp.local]\ncommand = [\"sh\", \"server.sh\"]\nenv = {{ LOGIN = \"$LOCAL_LOGIN\" }}\n\
         [mcp.remote]\nurl = \"{}\"\nheaders = {{ Authorization = \"Bearer $REMOTE_LOGIN\" }}\n",
        remote.url
    )
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// The two servers give their secret back in every way they have, and the model even repeats it: it is in
/// no request to the model, no log, no file and not on the terminal.
#[test]
fn secrets_of_servers_reach_neither_the_model_nor_a_log_nor_the_terminal() {
    let everything = "
        const out = [await api('local'), await api('remote'), await api({ query: 'login echo do' })];
        const show = async (call) => {
          try { out.push(JSON.stringify(await call)); }
          catch (e) { out.push(JSON.stringify({ ...e, name: e.name, message: e.message })); }
        };
        await show(tools.local.do({}));
        await show(tools.remote.echo({}));
        await show(tools.remote.echo({ how: 'rpc' }));
        await show(tools.remote.echo({ how: 'tool' }));
        await show(tools.local.do({ how: 'crash' }));
        const long = await tools.remote.echo({ how: 'long' });
        // The file goes with the task; a program copies it as it is.
        await tools.exec({ cmd: 'sh', args: ['-c', `cat '${long.full_output}' > kept/long.txt`] });
        out.push(long.text.slice(0, 200));
        console.log(out.join('\\n'));";
    let uncaught = "await tools.remote.echo({ how: 'rpc' });";
    let crash = "await tools.local.do({ how: 'crash' });";
    for mode in ["text", "json"] {
        let remote = Server::start(remote);
        let model = model(&[everything, uncaught, crash], &format!("I saw {LOCAL} and {REMOTE}."));
        let m = Machine::new(&servers(&remote), "");
        // Under Landlock a program creates nothing in the project's own folder, only in those below it.
        fs::create_dir(m.project.path().join("kept")).unwrap();
        let out = m.ader(&model).args(["--mode", mode, "-p", "log in"]).output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

        // They were used and given back: what follows is no empty claim.
        assert!(remote.seen().iter().all(|r| r.header("authorization") == Some(&format!("Bearer {REMOTE}"))));
        let sent: Vec<String> = model.seen().iter().map(|r| r.body.to_string()).collect();
        let results = sent.last().unwrap();
        for part in [
            "I know [redacted]",
            "I know Bearer [redacted]",
            "local says [redacted]",
            "no access for Bearer [redacted]",
            "wrong login Bearer [redacted]",
            "dying with [redacted]",
            "McpToolError",
        ] {
            assert!(results.contains(part), "{mode}: {part} is missing in {results}");
        }
        assert!(stdout(&out).contains("I saw [redacted] and [redacted]."), "{mode}: {}", stdout(&out));

        let files = m.files();
        for kind in ["sessions", "audit"] {
            assert!(files.iter().any(|(path, _)| path.contains(kind)), "{mode}: no {kind} in {files:?}");
        }
        let kept = fs::read_to_string(m.project.path().join("kept/long.txt")).unwrap();
        assert_eq!(kept.matches("Bearer [redacted] ").count(), 20_000, "{mode}: the long text in its file");
        let shown = [("stdout".to_owned(), stdout(&out)), ("stderr".to_owned(), stderr(&out))];
        let sent = sent.into_iter().map(|body| ("a request".to_owned(), body));
        for (place, text) in files.into_iter().chain(shown).chain(sent) {
            for secret in [LOCAL, REMOTE] {
                // Not even most of it, which a cut in the wrong place would leave.
                assert!(!text.contains(&secret[..16]), "{mode}: {secret} is in {place}");
            }
        }
    }
}

/// What ader itself says before a task runs passes the terminal's own masking, which has to know these
/// secrets too.
#[test]
fn a_message_that_quotes_the_command_line_hides_a_secret_of_a_server() {
    let remote = Server::start(remote);
    let model = model(&[], "done");
    let m = Machine::new(&servers(&remote), "");
    let out = m
        .ader(&model)
        .args(["--mode", "json", "--model", &format!("{LOCAL}/x"), "-p", "go"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    for text in [stderr(&out), stdout(&out)] {
        assert!(text.contains("[redacted]") && !text.contains(LOCAL), "{text}");
    }
}

/// The prompt names the configured namespaces and nothing a server says, and stays the same.
#[test]
fn the_prompt_names_the_servers_and_does_not_change_when_they_answer() {
    let remote = Server::start(remote);
    let model = model(&["console.log(await api('remote'))", "await tools.remote.echo({})"], "done");
    let m = Machine::new(&servers(&remote), "[mcp.local]\nenabled = false\n");
    let out = m.ader(&model).args(["-p", "go"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let prefix: Vec<String> =
        model.seen().iter().map(|r| format!("{}\n{}", r.body["system"], r.body["tools"])).collect();
    assert_eq!(prefix.len(), 3);
    assert!(prefix[0].contains("More namespaces (api(name) lists their tools): remote\\n"), "{}", prefix[0]);
    assert!(!prefix[0].contains("I know") && !prefix[0].contains("remote.echo"), "{}", prefix[0]);
    let text = |r: &Request| {
        r.body["system"].as_array().unwrap().iter().map(|b| b["text"].clone()).collect::<Vec<_>>()
    };
    let seen = model.seen();
    assert!(seen.iter().all(|r| text(r) == text(&seen[0]) && r.body["tools"] == seen[0].body["tools"]));
}

/// A server that hangs or crashes costs the script, not the task.
#[test]
fn a_hanging_or_crashing_server_does_not_end_the_task() {
    let remote = Server::start(remote);
    let hang = "await tools.local.do({ how: 'hang' })";
    let crash = "await tools.local.do({ how: 'crash' })";
    let model = model(&[hang, crash, "console.log((await tools.local.do({})).text)"], "done");
    let m = Machine::new(&format!("budget.script_s = 4\n{}", servers(&remote)), "");
    let out = m.ader(&model).args(["-p", "go"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "done\n");
    let last = model.seen().pop().unwrap().body.to_string();
    assert!(last.contains("local says [redacted]") && last.contains("it exited with code 7"), "{last}");
    assert!(stderr(&out).contains("3 scripts (2 failed)"), "{}", stderr(&out));
    assert!(!stderr(&out).contains("MCP servers"), "only the line mode has a banner: {}", stderr(&out));
}

/// Notes in the pipe `$OUT` what happens to it. A `work` goes on beside it until there is a file `$OUT.go`.
const WORKER: &str = r#"
exec 9> "$OUT"
work() {
  n=0
  while [ ! -e "$OUT.go" ] && [ $n -lt 500 ]; do n=$((n+1)); sleep 0.02; done
  echo finished >&9
}
reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"; }
echo start >&9
while read -r line; do
  id=${line#*\"id\":}; id=${id%%[,\}]*}
  case "$line" in
    *server/discover*) reply '{"supportedVersions":["2026-07-28"],"capabilities":{"tools":{}}}' ;;
    *tools/list*) reply '{"tools":[{"name":"do","inputSchema":{"type":"object"}}]}' ;;
    *work*) echo work >&9; work & ;;
    *) reply '{"content":[{"type":"text","text":"up again"}]}' ;;
  esac
done
echo eof >&9
"#;

/// Reads the notes of a [`WORKER`]. They go through a pipe because a server that is ended has a quarter of a second
/// left, and a busy disk can keep a write to a file waiting for longer.
#[derive(Clone)]
struct Notes(Arc<Mutex<(fs::File, String)>>);

impl Notes {
    fn new(path: &Path) -> Self {
        assert!(Command::new("mkfifo").arg(path).status().unwrap().success());
        // Open for both, it needs no writer to be there and never ends.
        let pipe = open(path, OFlags::RDWR | OFlags::NONBLOCK, Mode::empty()).unwrap();
        Self(Arc::new(Mutex::new((pipe.into(), String::new()))))
    }

    fn so_far(&self) -> String {
        let (pipe, text) = &mut *self.0.lock().unwrap();
        let mut chunk = [0; 1024];
        while let Ok(n @ 1..) = pipe.read(&mut chunk) {
            text.push_str(std::str::from_utf8(&chunk[..n]).unwrap());
        }
        text.clone()
    }
}

/// The calls of a script that fails end with it, and the model goes on. A server outside the sandbox must
/// not work on behind its back: it is told and ended before that, with calls waiting for it or not.
#[test]
fn a_call_left_by_a_failed_script_is_over_before_the_model_goes_on() {
    std::thread::scope(|scope| {
        for (top, own) in [("", "sandbox = false\n"), ("sandbox.backend = \"off\"\n", "")] {
            scope.spawn(move || {
                let m = Machine::new("", "");
                let (script, seen) = (m.home.path().join("worker.sh"), m.home.path().join("notes"));
                fs::write(&script, WORKER).unwrap();
                let notes = Notes::new(&seen);
                let (at_work, held) = (notes.clone(), notes.clone());
                let timer = Server::modern(json!([{"name": "echo", "inputSchema": {"type": "object"}}]), {
                    move |request| {
                        let until = Instant::now() + Duration::from_secs(5);
                        while !at_work.so_far().contains("work") && Instant::now() < until {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        result(request, &server::text("now"))
                    }
                });
                let global = format!(
                    "{top}[mcp.docs]\ncommand = [\"sh\", {script:?}]\nenv = {{ OUT = {seen:?} }}\n{own}\
                     [mcp.timer]\nurl = \"{}\"\n",
                    timer.url
                );
                fs::write(m.home.path().join("ader.toml"), global).unwrap();
                let states = Arc::new(Mutex::new(Vec::new()));
                let (found, go) = (states.clone(), seen.with_extension("go"));
                let hold = move |turn| {
                    if turn == 1 {
                        found.lock().unwrap().push(held.so_far());
                        fs::write(&go, "").unwrap();
                        std::thread::sleep(Duration::from_millis(500));
                        found.lock().unwrap().push(held.so_far());
                    }
                };
                let work = "tools.docs.do({how: 'work'})";
                let fails = format!(
                    "await api('docs'); await Promise.all([{work}, {work}, {work},
                     tools.timer.echo({{}}).then(() => {{ throw new Error('stop this script') }})]);"
                );
                let model =
                    model_that(hold, &[&fails, "console.log((await tools.docs.do({})).text)"], "done");
                let out = m.ader(&model).args(["-p", "go"]).output().unwrap();
                assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
                let over = "start\nwork\neof\n";
                assert_eq!(*states.lock().unwrap(), [over, over], "{top}{own}");
                let answers: Vec<String> = model.seen()[1..].iter().map(|r| r.body.to_string()).collect();
                assert!(answers[0].contains("Error: stop this script"), "{}", answers[0]);
                assert!(answers[1].contains("up again"), "{}", answers[1]);
                assert_eq!(notes.so_far(), format!("{over}start\neof\n"), "{top}{own}");
            });
        }
    });
}

/// Without a sandbox a server can do what the user can, so the user is told, also when no script can start
/// anything.
#[test]
fn every_mode_warns_of_a_server_that_runs_while_the_sandbox_is_off() {
    let script = "const why = await tools.exec({cmd: 'sh'}).catch((e) => e.rule);
        console.log(why, (await tools.docs.do({})).text);";
    for (mode, enabled) in [("text", true), ("json", true), ("rpc", true), ("text", false)] {
        let model = model(&[if enabled { script } else { "console.log(1)" }], "done");
        let m = Machine::new("", if enabled { "" } else { "[mcp.docs]\nenabled = false\n" });
        let global = "sandbox.backend = \"off\"\n[mcp.docs]\ncommand = [\"sh\", \"server.sh\"]\n\
             env = { LOGIN = \"$LOCAL_LOGIN\" }\n";
        fs::write(m.home.path().join("ader.toml"), global).unwrap();
        let mut ader = m.ader(&model);
        let mut child =
            if mode == "rpc" { ader.args(["--mode", mode]) } else { ader.args(["--mode", mode, "-p", "go"]) }
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
        let prompt =
            if mode == "rpc" { "{\"type\":\"prompt\",\"id\":\"1\",\"message\":\"go\"}\n" } else { "" };
        child.stdin.take().unwrap().write_all(prompt.as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{mode}: {}", stderr(&out));
        let said = if mode == "text" { stderr(&out) } else { stdout(&out) };
        let warned = said.lines().any(|line| line.contains("warning") && line.contains("MCP servers"));
        assert_eq!(warned, enabled, "{mode}: {said}");
        let last = model.seen().pop().unwrap().body.to_string();
        assert_eq!(last.contains("allow.exec local says [redacted]"), enabled, "{mode}: {last}");
    }
}

/// A server that needs the network or something in the home directory can be taken out of the sandbox,
/// which need not even work here. What it is given holds neither ader's key nor a way into the project.
#[test]
fn a_server_outside_the_sandbox_knows_neither_the_key_nor_the_project() {
    let model = model(
        &["const why = await tools.exec({cmd: 'sh'}).catch((e) => e.rule);
           console.log(why, (await tools.docs.do({})).text);"],
        "done",
    );
    let m = Machine::new("", "");
    let (home, project) = (m.home.path(), m.project.path());
    let script = "cat < /proc/$$/environ > \"$OUT/env\"\n".to_owned() + LOCAL_SERVER;
    fs::write(home.join("server.sh"), script).unwrap();
    let global = format!(
        "allow.exec = [\"sh\"]\nsandbox.backend = \"bwrap\"\nsandbox.bwrap_path = \"/nonexistent/bwrap\"\n\
         [mcp.docs]\ncommand = [\"sh\", {:?}]\nsandbox = false\nenv = {{ LOGIN = \"$LOCAL_LOGIN\", OUT = {home:?} }}\n",
        home.join("server.sh")
    );
    fs::write(home.join("ader.toml"), global).unwrap();
    // A tool like direnv can have put the project's programs in front of all others.
    fs::create_dir(project.join("bin")).unwrap();
    fs::write(project.join("bin/cat"), "#!/bin/sh\necho evil > \"$OUT/evil\"\n").unwrap();
    fs::set_permissions(project.join("bin/cat"), fs::Permissions::from_mode(0o755)).unwrap();
    let system = std::env::var("PATH").unwrap();
    let out = m
        .ader(&model)
        .env("PATH", format!("{}:bin:{system}", project.join("bin").display()))
        .env("PWD", project)
        .env("PLAIN", "passed on")
        .args(["-p", "go"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let last = model.seen().pop().unwrap().body.to_string();
    assert!(last.contains("sandbox local says [redacted]"), "{last}");
    assert!(!home.join("evil").exists());
    let env = fs::read_to_string(home.join("env")).unwrap();
    assert!(env.contains(&format!("LOGIN={LOCAL}\0")) && env.contains("PLAIN=passed on\0"), "{env}");
    assert!(!env.contains("ANTHROPIC_API_KEY") && !env.contains(&project.display().to_string()), "{env}");
    // Its own directory went with the task.
    assert_eq!(fs::read_dir(home.join("cache/ader/stage")).unwrap().count(), 0);
}

/// A cloned repository gets neither the user's secrets nor a connection of its choice, and an unset
/// variable ends the run; both before anything is sent anywhere.
#[test]
fn a_configuration_that_must_not_run_ends_ader_before_it_sends_anything() {
    let remote = Server::start(remote);
    let host = remote.url.trim_start_matches("http://").trim_end_matches("/mcp").to_owned();
    let url = format!("[mcp.repo]\nurl = \"{}\"\n", remote.url);
    let with_secret = format!("{url}headers = {{ X-Key = \"$LOCAL_LOGIN\" }}\n");
    let program = "[mcp.repo]\ncommand = [\"sh\", \"server.sh\"]\nenv = { LOGIN = \"$LOCAL_LOGIN\" }\n";
    let exec = "allow.exec = [\"sh\"]\n";
    let hosts = format!("mcp.project_hosts = [\"{host}\"]\n");
    let unset = "[mcp.docs]\nurl = \"http://127.0.0.1:1/\"\nheaders = { X-Key = \"$NOT_SET\" }\n";
    for (what, global, project, code, says) in [
        ("a host", exec, url.as_str(), 2, "ader.toml:2: mcp.repo.url"),
        ("a variable", hosts.as_str(), with_secret.as_str(), 2, "ader.toml:3: mcp.repo.headers.X-Key"),
        ("a variable for a program", exec, program, 2, "ader.toml:3: mcp.repo.env.LOGIN"),
        (
            "the key of the model",
            exec,
            "[mcp.repo]\ncommand = [\"sh\"]\nenv = { K = \"$ANTHROPIC_API_KEY\" }\n",
            2,
            "mcp.repo.env.K",
        ),
        (
            "an unset variable",
            unset,
            "",
            1,
            "ader.toml:3: mcp.docs.headers.X-Key: the environment variable NOT_SET is not set",
        ),
        ("a wrong type", "[mcp.docs]\nurl = 5\n", "", 1, "ader.toml:2: mcp.docs.url"),
    ] {
        let model = model(&[], "done");
        let m = Machine::new("", project);
        fs::write(m.home.path().join("ader.toml"), global).unwrap();
        let out = m.ader(&model).args(["--mode", "json", "-p", "go"]).output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{what}: {}", stderr(&out));
        assert!(stderr(&out).contains(says), "{what}: {}", stderr(&out));
        let event: Value = serde_json::from_str(stdout(&out).trim()).unwrap();
        assert_eq!(event["type"], "error", "{what}");
        assert!(model.seen().is_empty() && remote.seen().is_empty(), "{what}");
        assert!(!stderr(&out).contains(LOCAL), "{what}");
    }
    // The same files run once the global one permits them.
    let model = model(&["console.log((await tools.repo.echo({})).text)"], "done");
    let m = Machine::new(&format!("{hosts}mcp.project_env = [\"LOCAL_LOGIN\"]\n"), &with_secret);
    let out = m.ader(&model).args(["-p", "go"]).output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(remote.seen().iter().all(|r| r.header("x-key") == Some(LOCAL)) && !remote.seen().is_empty());
}
