use super::*;

const READ: &str = "return await tools.fs.read({path:'out/file'})";
const WRITE: &str = "return await tools.fs.write({path:'out/file',content:'ours'})";
const EDIT: &str = "await tools.exec({cmd:'sh',args:['-c','printf edited > out/file']});";

fn project() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("out")).unwrap();
    fs::write(dir.path().join("out/file"), "original").unwrap();
    dir
}

#[test]
fn a_programs_edit_counts_even_in_the_same_script() {
    let dir = project();
    let home = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("ader.toml"), "[allow]\nexec = ['sh']\n").unwrap();
    if common::working_backends().is_empty() {
        fs::write(home.path().join("ader.toml"), "[sandbox]\nbackend = 'off'\n").unwrap();
    }
    let script = format!("await tools.fs.read({{path:'out/file'}}); {EDIT} {WRITE}");
    let out = common::task::run(dir.path(), home.path(), &[&script], |c| {
        c.env("HOME", home.path());
    });
    let calls = common::task::events(&out, "host_call");
    assert_eq!(calls.len(), 3, "{out:?}");
    assert_eq!(calls[2]["violation"], "changed", "{calls:?}");
    assert_eq!(calls[2]["rule"], "fs.write");
    assert_eq!(fs::read_to_string(dir.path().join("out/file")).unwrap(), "edited");
}

#[test]
fn an_edit_between_scripts_survives_until_the_next_read() {
    let dir = project();
    let path = dir.path().join("out/file");
    let (release, wait) = mpsc::channel();
    let mut second = scripts(&[WRITE]);
    second.1.insert(0, Part::Hold(wait));
    let reread = "const text = await tools.fs.read({path:'out/file'}); \
                  return await tools.fs.write({path:'out/file',content:text+'!'})";
    let mut t =
        Terminal::start(dir.path(), vec![scripts(&[READ]), second, scripts(&[reread]), answer("end")]);
    t.enter("update");
    t.until_requests(2);
    fs::write(&path, "manual").unwrap();
    release.send(()).unwrap();
    t.enter("/exit");
    assert_eq!(t.exit_code(), Some(0));
    assert_eq!(fs::read_to_string(path).unwrap(), "manual!");
}

#[test]
fn line_mode_remembers_an_edit_until_new() {
    let dir = project();
    let path = dir.path().join("out/file");
    let mut t = Terminal::start(
        dir.path(),
        vec![
            scripts(&[READ]),
            answer("one"),
            scripts(&[WRITE]),
            answer("two"),
            scripts(&[WRITE]),
            answer("three"),
        ],
    );
    t.enter("read");
    t.ready();
    fs::write(&path, "manual").unwrap();
    t.press("replace\n");
    t.enter("/new");
    assert_eq!(fs::read_to_string(&path).unwrap(), "manual");
    t.enter("replace");
    t.enter("/exit");
    assert_eq!(t.exit_code(), Some(0));
    assert_eq!(fs::read_to_string(path).unwrap(), "ours");
}
