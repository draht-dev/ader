use super::*;

#[test]
fn after_new_session_the_next_rpc_prompt_has_not_seen_the_first_prompts_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    fs::write(&path, "original").unwrap();
    let api = mock(vec![
        script_reply("return await tools.fs.read({path: 'file'})", 20),
        text_reply("read", 20),
        script_reply("return await tools.fs.write({path: 'file', content: 'new'})", 20),
        text_reply("wrote", 20),
    ]);
    let mut rpc = Rpc::start(dir.path(), &api);
    for prompt in ["first", "second"] {
        rpc.send(&json!({"type":"prompt", "message":prompt}).to_string());
        let end = rpc.until("task end", |v| v["type"] == "task_end");
        assert_eq!(end["scripts_failed"], 0, "{end}");
        if prompt == "first" {
            fs::write(&path, "edited").unwrap();
            rpc.send(r#"{"id":"n","type":"new_session"}"#);
            assert_eq!(rpc.response("n")["success"], true);
        }
    }
    assert!(rpc.finish().status.success());
    assert_eq!(fs::read_to_string(path).unwrap(), "new");
}
