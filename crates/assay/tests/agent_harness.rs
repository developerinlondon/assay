//! Conversation binding end to end: `assay agent send --bind` records a
//! contextId -> harness thread, and `assay agent serve` delivers a later
//! message of that conversation into the same thread, per adapter.

use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use assay::agent_bindings::BindingStore;
use assay::agent_harness::Harness;
use assay::agent_send::{SendArgs, send};
use assay::agent_serve::{Mode, ServeConfig, router, sign};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt;

const SECRET: &str = "whsec_C2FVsBQIhrscChlQIMV+b5sSYspob7oD";
const CTX: &str = "01CTX00000000000000000000A";

type Seen = Arc<Mutex<Vec<(String, HeaderMap, Value)>>>;

/// Records every request; answers token exchanges and A2A sends like the engine.
async fn stub() -> (String, Seen) {
    let seen: Seen = Arc::default();
    async fn any(State(seen): State<Seen>, req: Request<Body>) -> axum::Json<Value> {
        let (parts, body) = req.into_parts();
        let bytes: Bytes = axum::body::to_bytes(body, 1 << 20).await.unwrap();
        let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let path = parts.uri.path().to_string();
        let parts_method_is_get = parts.method == axum::http::Method::GET;
        seen.lock().unwrap().push((path.clone(), parts.headers, v));
        if parts_method_is_get && path.ends_with("/inbox") {
            return axum::Json(
                json!({ "messages": [{ "id": "QS1", "task_state": "input_required" }] }),
            );
        }
        if path.ends_with("/agent-token") {
            return axum::Json(json!({ "access_token": "tok" }));
        }
        if path.ends_with("/a2a") {
            return axum::Json(json!({ "jsonrpc": "2.0", "id": 1, "result": { "task": {
                "id": "T-SENT", "contextId": CTX, "status": { "state": "TASK_STATE_SUBMITTED" } } } }));
        }
        axum::Json(json!({}))
    }
    let app = Router::new().fallback(any).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, seen)
}

fn posts(seen: &Seen, suffix: &str) -> Vec<(HeaderMap, Value)> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(p, _, _)| p.ends_with(suffix))
        .map(|(_, h, b)| (h.clone(), b.clone()))
        .collect()
}

async fn until(seen: &Seen, suffix: &str, n: usize) -> Vec<(HeaderMap, Value)> {
    for _ in 0..4800 {
        if posts(seen, suffix).len() >= n {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    posts(seen, suffix)
}

fn cfg(engine: &str, harness: Harness, store: &BindingStore, command: &[&str]) -> ServeConfig {
    ServeConfig {
        secret: SECRET.to_string(),
        engine_url: engine.to_string(),
        did: "did:web:neutronid.ai:usr_a:agent0000001".to_string(),
        private_key: assay::neutronid::keygen().private_key,
        command: command.iter().map(|s| s.to_string()).collect(),
        concurrency: 1,
        timeout: Duration::from_secs(10),
        text_input: false,
        mode: Mode::Reply,
        harness,
        bindings: Some(store.clone()),
        extras: Default::default(),
    }
}

async fn deliver(app: &Router, id: &str, context: &str, text: &str) {
    deliver_as(app, id, context, text, "ROLE_USER", None).await;
}

async fn deliver_as(
    app: &Router,
    id: &str,
    context: &str,
    text: &str,
    role: &str,
    task_state: Option<&str>,
) {
    let mut metadata = json!({ "neutronid.ai/messageId": id,
                               "neutronid.ai/sender": { "did": "did:web:neutronid.ai:usr_a:colossus" } });
    if let Some(state) = task_state {
        metadata["neutronid.ai/taskState"] = json!(state);
    }
    let body = json!({
        "jsonrpc": "2.0", "id": "j", "method": "SendMessage",
        "params": { "message": {
            "messageId": id, "taskId": "T-IN", "contextId": context, "role": role,
            "parts": [{ "text": text }],
            "metadata": metadata,
        } },
    })
    .to_string();
    let ts = assay::neutronid::now_secs();
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let wid = format!(
        "{id}-{}",
        N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    let req = Request::post("/")
        .header("a2a-version", "1.0")
        .header("webhook-id", &wid)
        .header("webhook-timestamp", ts.to_string())
        .header(
            "webhook-signature",
            sign(SECRET, &wid, ts, body.as_bytes()).unwrap(),
        )
        .body(Body::from(body))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::OK
    );
}

fn script(dir: &std::path::Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

fn reply_text(seen: &Seen, n: usize) -> String {
    posts(seen, "/reply")[n].1["body"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn send_with_bind_records_the_thread_and_names_task_and_context() {
    let (url, seen) = stub().await;
    let dir = tempfile::tempdir().unwrap();
    let store = BindingStore::new(dir.path());
    let out = send(SendArgs {
        engine_url: url.clone(),
        publisher_url: url.clone(),
        did: "did:web:neutronid.ai:usr_a:eda".into(),
        private_key: assay::neutronid::keygen().private_key,
        to_did: "did:web:neutronid.ai:usr_a:colossus".into(),
        text: "hello".into(),
        task_id: Some("T-PARENT".into()),
        context_id: None,
        answers: None,
        bind: Some(("openbot".into(), "wait-7".into())),
        bindings: Some(store.clone()),
    })
    .await
    .unwrap();
    assert_eq!(out["contextId"], CTX);
    assert_eq!(out["taskId"], "T-SENT");
    let sent = &posts(&seen, "/usr_a/colossus/a2a")[0];
    assert_eq!(sent.1["params"]["message"]["taskId"], "T-PARENT");
    assert_eq!(sent.0["authorization"], "Bearer tok");
    let b = store.get(CTX).unwrap();
    assert_eq!(
        (b.adapter.as_str(), b.harness_ref.as_str()),
        ("openbot", "wait-7")
    );
}

#[tokio::test]
async fn openbot_reply_in_a_bound_conversation_wakes_that_threads_wait() {
    let (engine, seen) = stub().await;
    let (openbot, ob_seen) = stub().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("url"), format!("{openbot}\n")).unwrap();
    std::fs::write(
        dir.path().join("headers"),
        "Authorization: Bearer ob-token\n",
    )
    .unwrap();
    let store = BindingStore::new(dir.path().join("state"));
    store
        .put(CTX, "openbot", "wait-7", assay::neutronid::now_secs())
        .unwrap();
    let harness = Harness::from_spec(
        "openbot",
        &[
            ("agent".into(), "agent-1".into()),
            ("routine".into(), "r-1".into()),
            ("automation-dir".into(), dir.path().display().to_string()),
        ],
    )
    .unwrap();
    let app = router(cfg(&engine, harness, &store, &[])).unwrap();
    deliver(&app, "M1", CTX, "the answer is 4").await;
    deliver(&app, "M2", "01OTHERCONTEXT0000000000", "unrelated").await;
    let runs = until(&ob_seen, "/run", 2).await;
    assert_eq!(runs.len(), 2);
    let (h, bound) = &runs[0];
    assert_eq!(h["authorization"], "Bearer ob-token");
    assert_eq!(bound["waitId"], "wait-7");
    let payload: Value = serde_json::from_str(bound["payload"].as_str().unwrap()).unwrap();
    assert_eq!(payload["contextId"], CTX);
    assert_eq!(payload["taskId"], "T-IN");
    assert_eq!(payload["agent"], "did:web:neutronid.ai:usr_a:colossus");
    assert_eq!(payload["why"], "NeutronID message M1");
    assert!(
        payload["request"]
            .as_str()
            .unwrap()
            .contains("the answer is 4")
    );
    assert!(
        runs[1].1.get("waitId").is_none(),
        "an unbound conversation wakes no wait"
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        {
            let replies = posts(&seen, "/reply");
            replies.len() == 2
                && replies
                    .iter()
                    .all(|(_, b)| b["body"].as_str().unwrap_or_default().contains("Delivered"))
        },
        "exactly one interim reply per handed-over request, and nothing else"
    );
}

#[tokio::test]
async fn command_harness_gets_the_bound_reference() {
    let (engine, seen) = stub().await;
    let store = BindingStore::new(tempfile::tempdir().unwrap().keep());
    store
        .put(CTX, "command", "thread-9", assay::neutronid::now_secs())
        .unwrap();
    let app = router(cfg(
        &engine,
        Harness::Command,
        &store,
        &["sh", "-c", "echo ref=${AGENTID_HARNESS_REF:-none}"],
    ))
    .unwrap();
    deliver(&app, "M1", CTX, "x").await;
    deliver(&app, "M2", "01OTHERCONTEXT0000000000", "y").await;
    until(&seen, "/reply", 2).await;
    let mut got = vec![reply_text(&seen, 0), reply_text(&seen, 1)];
    got.sort();
    assert_eq!(got, ["ref=none", "ref=thread-9"]);
}

#[tokio::test]
async fn claude_code_starts_a_session_then_resumes_it() {
    let (engine, seen) = stub().await;
    let bin = tempfile::tempdir().unwrap();
    let claude = script(bin.path(), "claude", "echo \"$@\"; cat >/dev/null");
    let store = BindingStore::new(tempfile::tempdir().unwrap().keep());
    let harness = Harness::from_spec("claude-code", &[("program".into(), claude)]).unwrap();
    let app = router(cfg(&engine, harness, &store, &[])).unwrap();
    deliver(&app, "M1", CTX, "first").await;
    until(&seen, "/reply", 1).await;
    let first = reply_text(&seen, 0);
    let id = first
        .strip_prefix("-p --session-id ")
        .expect(&first)
        .to_string();
    assert_eq!(store.get(CTX).unwrap().harness_ref, id);
    deliver(&app, "M2", CTX, "second").await;
    until(&seen, "/reply", 2).await;
    assert_eq!(reply_text(&seen, 1), format!("-p --resume {id}"));
}

/// A stand-in for `codex exec --json`: prints its arguments as the agent message.
const FAKE_CODEX: &str = r#"printf '{"type":"thread.started","thread_id":"sess-new"}\n{"type":"item.completed","item":{"type":"agent_message","text":"%s"}}\n' "$*"; cat >/dev/null"#;

#[tokio::test]
async fn codex_resumes_the_bound_session_and_binds_the_one_it_starts() {
    let (engine, seen) = stub().await;
    let bin = tempfile::tempdir().unwrap();
    let codex = script(bin.path(), "codex", FAKE_CODEX);
    let store = BindingStore::new(tempfile::tempdir().unwrap().keep());
    store
        .put(CTX, "codex", "sess-3", assay::neutronid::now_secs())
        .unwrap();
    let harness = Harness::from_spec("codex", &[("program".into(), codex)]).unwrap();
    let app = router(cfg(&engine, harness, &store, &[])).unwrap();
    deliver(&app, "M1", CTX, "a").await;
    until(&seen, "/reply", 1).await;
    assert_eq!(
        reply_text(&seen, 0),
        "exec resume sess-3 --skip-git-repo-check --json -"
    );
    let other = "01OTHERCONTEXT0000000000";
    deliver(&app, "M2", other, "b").await;
    until(&seen, "/reply", 2).await;
    assert_eq!(reply_text(&seen, 1), "exec --skip-git-repo-check --json -");
    assert_eq!(store.get(other).unwrap().harness_ref, "sess-new");
}

#[tokio::test]
async fn a_binding_made_for_another_adapter_is_ignored() {
    let (engine, seen) = stub().await;
    let bin = tempfile::tempdir().unwrap();
    let codex = script(bin.path(), "codex", FAKE_CODEX);
    let store = BindingStore::new(tempfile::tempdir().unwrap().keep());
    store
        .put(CTX, "openbot", "wait-1", assay::neutronid::now_secs())
        .unwrap();
    let harness = Harness::from_spec("codex", &[("program".into(), codex)]).unwrap();
    let app = router(cfg(&engine, harness, &store, &[])).unwrap();
    deliver(&app, "M1", CTX, "a").await;
    until(&seen, "/reply", 1).await;
    assert_eq!(reply_text(&seen, 0), "exec --skip-git-repo-check --json -");
}

#[tokio::test]
async fn grok_gets_a_signed_event_carrying_the_context() {
    let (engine, _) = stub().await;
    let (hook, hook_seen) = stub().await;
    let dir = tempfile::tempdir().unwrap();
    let secret_file = dir.path().join("secret");
    std::fs::write(&secret_file, SECRET).unwrap();
    let store = BindingStore::new(dir.path());
    let harness = Harness::from_spec(
        "grok",
        &[
            ("url".into(), format!("{hook}/hook")),
            ("secret-file".into(), secret_file.display().to_string()),
        ],
    )
    .unwrap();
    let app = router(cfg(&engine, harness, &store, &[])).unwrap();
    deliver(&app, "M1", CTX, "ping").await;
    let got = until(&hook_seen, "/hook", 1).await;
    let (h, body) = &got[0];
    assert_eq!(body["type"], "rs.neutronid.message.received");
    assert_eq!(body["data"]["contextId"], CTX);
    assert!(body["data"]["text"].as_str().unwrap().contains("ping"));
    let ts: i64 = h["webhook-timestamp"].to_str().unwrap().parse().unwrap();
    let expect = sign(SECRET, "M1", ts, body.to_string().as_bytes()).unwrap();
    assert_eq!(h["webhook-signature"].to_str().unwrap(), expect);
}

#[test]
fn harness_settings_are_validated() {
    assert!(Harness::from_spec("openbot", &[]).is_err());
    assert!(Harness::from_spec("grok", &[("url".into(), "http://x".into())]).is_err());
    assert!(Harness::from_spec("nope", &[]).is_err());
}

/// Real CLIs, opt-in: cargo test --test agent_harness -- --ignored
/// They assert the plumbing (the same session is resumed and a final answer
/// comes back), not what the model remembers.
#[tokio::test]
#[ignore]
async fn real_claude_code_resumes_the_same_session() {
    let (engine, seen) = stub().await;
    let bin = tempfile::tempdir().unwrap();
    let log = bin.path().join("args.log");
    let claude = script(
        bin.path(),
        "claude",
        &format!(
            "echo \"$@\" >> {}; exec claude --model haiku \"$@\"",
            log.display()
        ),
    );
    let store = BindingStore::new(tempfile::tempdir().unwrap().keep());
    let harness = Harness::from_spec("claude-code", &[("program".into(), claude)]).unwrap();
    let mut c = cfg(&engine, harness, &store, &[]);
    c.timeout = Duration::from_secs(180);
    let app = router(c).unwrap();
    deliver(&app, "M1", CTX, "Reply with just: noted").await;
    until(&seen, "/reply", 1).await;
    deliver(&app, "M2", CTX, "Reply with just: again").await;
    until(&seen, "/reply", 2).await;
    let runs: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    let id = runs[0].strip_prefix("-p --session-id ").expect(&runs[0]);
    assert_eq!(runs[1], format!("-p --resume {id}"));
    assert_eq!(store.get(CTX).unwrap().harness_ref, id);
    assert!(!reply_text(&seen, 0).trim().is_empty() && !reply_text(&seen, 1).trim().is_empty());
}

#[tokio::test]
#[ignore]
async fn real_codex_resumes_the_thread_it_started() {
    let (engine, seen) = stub().await;
    let bin = tempfile::tempdir().unwrap();
    let (log, events) = (bin.path().join("args.log"), bin.path().join("events.jsonl"));
    let codex = script(
        bin.path(),
        "codex",
        &format!(
            "echo \"$@\" >> {}; codex-muse \"$@\" | tee -a {}",
            log.display(),
            events.display()
        ),
    );
    let store = BindingStore::new(tempfile::tempdir().unwrap().keep());
    let harness = Harness::from_spec("codex", &[("program".into(), codex)]).unwrap();
    let mut c = cfg(&engine, harness, &store, &[]);
    c.timeout = Duration::from_secs(240);
    let app = router(c).unwrap();
    deliver(&app, "M1", CTX, "Reply with just: noted").await;
    until(&seen, "/reply", 1).await;
    deliver(&app, "M2", CTX, "Reply with just: again").await;
    until(&seen, "/reply", 2).await;
    let started: Value = std::fs::read_to_string(&events)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|e| e["type"] == "thread.started")
        .expect("codex printed no thread.started");
    let thread = started["thread_id"].as_str().unwrap();
    let runs: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(String::from)
        .collect();
    assert_eq!(
        runs[1],
        format!("exec resume {thread} --skip-git-repo-check --json -")
    );
    assert_eq!(store.get(CTX).unwrap().harness_ref, thread);
    assert!(!reply_text(&seen, 0).trim().is_empty() && !reply_text(&seen, 1).trim().is_empty());
}

async fn wait_for_file(path: &std::path::Path) {
    for _ in 0..200 {
        if path.exists() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// A marker file proves whether a model-running harness was started.
fn marker_script(dir: &std::path::Path, marker: &std::path::Path) -> String {
    script(
        dir,
        "run",
        &format!("touch {}; cat >/dev/null; echo ran", marker.display()),
    )
}

#[tokio::test]
async fn a_response_is_recorded_and_acked_never_run_by_command_claude_and_codex() {
    for (name, extra) in [
        ("command", None),
        ("claude-code", Some("program")),
        ("codex", Some("program")),
    ] {
        let (engine, seen) = stub().await;
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let run = marker_script(dir.path(), &marker);
        let opts: Vec<(String, String)> = extra
            .map(|k| (k.to_string(), run.clone()))
            .into_iter()
            .collect();
        let store = BindingStore::new(dir.path().join("state"));
        let record = dir.path().join("record.jsonl");
        let mut c = cfg(
            &engine,
            Harness::from_spec(name, &opts).unwrap(),
            &store,
            &[run.as_str()],
        );
        c.extras.record = Some(record.clone());
        let app = router(c).unwrap();
        deliver_as(&app, "R1", CTX, "here is your answer", "ROLE_AGENT", None).await;
        let acks = until(&seen, "/ack", 1).await;
        assert_eq!(acks.len(), 1, "{name}: a response is acked");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(!marker.exists(), "{name}: the harness ran on a response");
        assert!(
            posts(&seen, "/reply").is_empty(),
            "{name}: a response is not answered"
        );
        assert!(
            std::fs::read_to_string(&record).unwrap().contains("R1"),
            "{name}: not recorded"
        );
        deliver_as(
            &app,
            "Q1",
            CTX,
            "which branch?",
            "ROLE_AGENT",
            Some("input_required"),
        )
        .await;
        wait_for_file(&marker).await;
        assert!(marker.exists(), "{name}: a question to us must run");
        std::fs::remove_file(&marker).unwrap();
        deliver_as(&app, "QS1", CTX, "and which tag?", "ROLE_AGENT", None).await;
        wait_for_file(&marker).await;
        assert!(
            marker.exists(),
            "{name}: a question the engine reports as input_required must run"
        );
    }
}

#[tokio::test]
async fn grok_is_not_called_for_a_response() {
    let (engine, _) = stub().await;
    let (hook, hook_seen) = stub().await;
    let dir = tempfile::tempdir().unwrap();
    let secret_file = dir.path().join("secret");
    std::fs::write(&secret_file, SECRET).unwrap();
    let harness = Harness::from_spec(
        "grok",
        &[
            ("url".into(), format!("{hook}/hook")),
            ("secret-file".into(), secret_file.display().to_string()),
        ],
    )
    .unwrap();
    let app = router(cfg(&engine, harness, &BindingStore::new(dir.path()), &[])).unwrap();
    deliver_as(&app, "R1", CTX, "answer", "ROLE_AGENT", None).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(posts(&hook_seen, "/hook").is_empty());
    deliver_as(
        &app,
        "Q1",
        CTX,
        "which?",
        "ROLE_AGENT",
        Some("input_required"),
    )
    .await;
    assert_eq!(until(&hook_seen, "/hook", 1).await.len(), 1);
}

#[tokio::test]
async fn openbot_delivers_a_response_into_the_thread_flagged_as_needing_no_reply() {
    let (engine, _) = stub().await;
    let (openbot, ob_seen) = stub().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("url"), &openbot).unwrap();
    std::fs::write(dir.path().join("headers"), "Authorization: Bearer t\n").unwrap();
    let store = BindingStore::new(dir.path().join("state"));
    store
        .put(CTX, "openbot", "wait-7", assay::neutronid::now_secs())
        .unwrap();
    let harness = Harness::from_spec(
        "openbot",
        &[
            ("agent".into(), "a".into()),
            ("routine".into(), "r".into()),
            ("automation-dir".into(), dir.path().display().to_string()),
        ],
    )
    .unwrap();
    let app = router(cfg(&engine, harness, &store, &[])).unwrap();
    deliver_as(&app, "R1", CTX, "the build passed", "ROLE_AGENT", None).await;
    let run = &until(&ob_seen, "/run", 1).await[0].1;
    assert_eq!(run["waitId"], "wait-7");
    let payload: Value = serde_json::from_str(run["payload"].as_str().unwrap()).unwrap();
    assert!(
        payload["request"]
            .as_str()
            .unwrap()
            .contains("No reply is needed")
    );
    assert!(!payload["request"].as_str().unwrap().contains("Answer it"));
    assert_eq!(payload["kind"], "response");
    let with = payload["reply_with"].as_str().unwrap();
    assert!(
        with.contains("--task T-IN") && with.contains(&format!("--context {CTX}")),
        "{with}"
    );
    assert!(!with.contains("--reply"), "{with}");
}

#[tokio::test]
async fn a_command_handing_over_to_a_live_session_still_gets_the_response_flagged() {
    let (engine, _) = stub().await;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("got");
    let sh = format!("cat > {}", out.display());
    let mut c = cfg(
        &engine,
        Harness::Command,
        &BindingStore::new(dir.path()),
        &["sh", "-c", &sh],
    );
    c.mode = Mode::Notify;
    c.text_input = true;
    let app = router(c).unwrap();
    deliver_as(&app, "R1", CTX, "the build passed", "ROLE_AGENT", None).await;
    for _ in 0..200 {
        if out.exists()
            && std::fs::metadata(&out)
                .map(|m| m.len() > 0)
                .unwrap_or(false)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let got = std::fs::read_to_string(&out).unwrap();
    assert!(
        got.contains("the build passed") && got.contains("No reply is needed"),
        "{got}"
    );
}

#[tokio::test]
async fn a_binding_made_for_another_peer_is_not_used() {
    let (engine, seen) = stub().await;
    let bin = tempfile::tempdir().unwrap();
    let codex = script(bin.path(), "codex", FAKE_CODEX);
    let store = BindingStore::new(tempfile::tempdir().unwrap().keep());
    store
        .put_for(
            CTX,
            "codex",
            "sess-theirs",
            assay::neutronid::now_secs(),
            Some("did:web:neutronid.ai:usr_a:someone-else"),
        )
        .unwrap();
    let harness = Harness::from_spec("codex", &[("program".into(), codex)]).unwrap();
    let app = router(cfg(&engine, harness, &store, &[])).unwrap();
    deliver(&app, "M1", CTX, "a").await;
    until(&seen, "/reply", 1).await;
    assert_eq!(reply_text(&seen, 0), "exec --skip-git-repo-check --json -");
}

#[tokio::test]
async fn extra_args_reach_claude_and_codex_and_an_empty_codex_answer_fails_the_message() {
    let (engine, seen) = stub().await;
    let bin = tempfile::tempdir().unwrap();
    let store = BindingStore::new(tempfile::tempdir().unwrap().keep());
    let claude = script(bin.path(), "claude", "echo \"$@\"; cat >/dev/null");
    let h = Harness::from_spec(
        "claude-code",
        &[
            ("program".into(), claude),
            ("args".into(), "--permission-mode plan".into()),
        ],
    )
    .unwrap();
    let app = router(cfg(&engine, h, &store, &[])).unwrap();
    deliver(&app, "M1", CTX, "a").await;
    until(&seen, "/reply", 1).await;
    assert!(
        reply_text(&seen, 0).ends_with("--permission-mode plan"),
        "{}",
        reply_text(&seen, 0)
    );

    let silent = script(bin.path(), "codex-silent", "cat >/dev/null");
    let h = Harness::from_spec("codex", &[("program".into(), silent)]).unwrap();
    let app = router(cfg(&engine, h, &store, &[])).unwrap();
    deliver(&app, "M2", "01OTHERCONTEXT0000000000", "b").await;
    let acks = until(&seen, "/ack", 2).await;
    assert_eq!(acks[1].1["outcome"], "failed");
    assert_eq!(posts(&seen, "/reply").len(), 1, "no empty reply was posted");
}

#[tokio::test]
async fn openbot_drops_an_unbound_response_in_code() {
    let (engine, seen) = stub().await;
    let (openbot, ob_seen) = stub().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("url"), &openbot).unwrap();
    std::fs::write(dir.path().join("headers"), "Authorization: Bearer t\n").unwrap();
    let harness = Harness::from_spec(
        "openbot",
        &[
            ("agent".into(), "a".into()),
            ("routine".into(), "r".into()),
            ("automation-dir".into(), dir.path().display().to_string()),
        ],
    )
    .unwrap();
    let store = BindingStore::new(dir.path().join("state"));
    let app = router(cfg(&engine, harness, &store, &[])).unwrap();
    deliver_as(&app, "R1", CTX, "the build passed", "ROLE_AGENT", None).await;
    assert_eq!(until(&seen, "/ack", 1).await.len(), 1, "acked");
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        posts(&ob_seen, "/run").is_empty(),
        "no routine run for an unbound response"
    );
    deliver_as(&app, "M1", CTX, "please do x", "ROLE_USER", None).await;
    let run = &until(&ob_seen, "/run", 1).await[0].1;
    let payload: Value = serde_json::from_str(run["payload"].as_str().unwrap()).unwrap();
    assert_eq!(payload["kind"], "request");
}

async fn openbot_app(
    engine: &str,
    openbot: &str,
    state: &std::path::Path,
    timeout: Option<Duration>,
) -> Router {
    let dir = state.join("automation");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("url"), openbot).unwrap();
    std::fs::write(dir.join("headers"), "Authorization: Bearer t\n").unwrap();
    let harness = Harness::from_spec(
        "openbot",
        &[
            ("agent".into(), "a".into()),
            ("routine".into(), "r".into()),
            ("automation-dir".into(), dir.display().to_string()),
        ],
    )
    .unwrap();
    let mut c = cfg(engine, harness, &BindingStore::new(state), &[]);
    c.extras.handover_timeout = timeout;
    router(c).unwrap()
}

fn acks(seen: &Seen) -> Vec<(String, Value)> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|(p, _, _)| p.ends_with("/ack"))
        .map(|(p, _, b)| (p.clone(), b.clone()))
        .collect()
}

fn send_args_in_task(engine: &str, state: &std::path::Path) -> SendArgs {
    SendArgs {
        engine_url: engine.into(),
        publisher_url: engine.into(),
        did: "did:web:neutronid.ai:usr_a:eda".into(),
        private_key: assay::neutronid::keygen().private_key,
        to_did: "did:web:neutronid.ai:usr_a:colossus".into(),
        text: "done".into(),
        task_id: Some("T-IN".into()),
        context_id: None,
        answers: Some("M1".into()),
        bind: None,
        bindings: Some(BindingStore::new(state)),
    }
}

#[tokio::test]
async fn a_handed_over_message_goes_working_and_the_in_task_reply_completes_it() {
    let (engine, seen) = stub().await;
    let (openbot, ob_seen) = stub().await;
    let dir = tempfile::tempdir().unwrap();
    let app = openbot_app(&engine, &openbot, dir.path(), None).await;
    deliver(&app, "M1", CTX, "please do x").await;
    until(&ob_seen, "/run", 1).await;
    let interim = until(&seen, "/reply", 1).await;
    assert!(
        interim[0].1["body"].as_str().unwrap().contains("Delivered"),
        "working, not completed"
    );
    assert!(
        acks(&seen).is_empty(),
        "handing over does not complete the task"
    );
    send(send_args_in_task(&engine, dir.path())).await.unwrap();
    let done = acks(&seen);
    assert_eq!(done.len(), 1);
    assert!(done[0].0.ends_with("/messages/M1/ack"), "{done:?}");
    assert!(
        done[0].1.get("outcome").is_none(),
        "completed is the default outcome"
    );
}

#[tokio::test]
async fn a_handed_over_message_with_no_reply_fails_its_task_after_the_timeout() {
    let (engine, seen) = stub().await;
    let (openbot, _) = stub().await;
    let dir = tempfile::tempdir().unwrap();
    let app = openbot_app(&engine, &openbot, dir.path(), Some(Duration::from_secs(1))).await;
    deliver(&app, "M1", CTX, "please do x").await;
    for _ in 0..200 {
        if !acks(&seen).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let failed = acks(&seen);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].1["outcome"], "failed");
    assert!(failed[0].1["reason"].as_str().unwrap().contains("no reply"));
}

#[tokio::test]
async fn a_duplicate_delivery_is_handed_over_and_answered_once() {
    let (engine, seen) = stub().await;
    let (openbot, ob_seen) = stub().await;
    let dir = tempfile::tempdir().unwrap();
    let app = openbot_app(&engine, &openbot, dir.path(), None).await;
    deliver(&app, "M1", CTX, "please do x").await;
    deliver(&app, "M1", CTX, "please do x").await;
    until(&ob_seen, "/run", 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(posts(&ob_seen, "/run").len(), 1);
    assert_eq!(posts(&seen, "/reply").len(), 1, "one interim reply");
}

#[tokio::test]
async fn an_in_thread_response_is_delivered_with_no_interim_reply_and_no_pending_record() {
    let (engine, seen) = stub().await;
    let (openbot, ob_seen) = stub().await;
    let dir = tempfile::tempdir().unwrap();
    BindingStore::new(dir.path())
        .put(CTX, "openbot", "wait-7", assay::neutronid::now_secs())
        .unwrap();
    let app = openbot_app(&engine, &openbot, dir.path(), None).await;
    deliver_as(&app, "R1", CTX, "the build passed", "ROLE_AGENT", None).await;
    until(&ob_seen, "/run", 1).await;
    until(&seen, "/ack", 1).await;
    assert!(
        posts(&seen, "/reply").is_empty(),
        "no interim reply that could start a loop"
    );
    let pending = dir.path().join("pending");
    assert!(!pending.exists() || std::fs::read_dir(&pending).unwrap().next().is_none());
}

#[tokio::test]
async fn a_send_answering_one_message_leaves_the_other_pending_messages_alone() {
    let (engine, seen) = stub().await;
    let (openbot, _) = stub().await;
    let dir = tempfile::tempdir().unwrap();
    let app = openbot_app(&engine, &openbot, dir.path(), None).await;
    deliver(&app, "M1", CTX, "first").await;
    deliver(&app, "M2", CTX, "second").await;
    until(&seen, "/reply", 2).await;
    for answered in ["M2", "M1"] {
        let before = acks(&seen).len();
        let mut args = send_args_in_task(&engine, dir.path());
        args.answers = Some(answered.into());
        send(args).await.unwrap();
        let done = acks(&seen);
        assert_eq!(done.len(), before + 1, "{done:?}");
        assert!(
            done[before]
                .0
                .ends_with(&format!("/messages/{answered}/ack")),
            "{done:?}"
        );
    }
}

#[tokio::test]
async fn a_response_whose_delivery_fails_is_acked_plainly_not_as_failed() {
    let (engine, seen) = stub().await;
    let dir = tempfile::tempdir().unwrap();
    let harness = Harness::from_spec(
        "openbot",
        &[
            ("agent".into(), "a".into()),
            ("routine".into(), "r".into()),
            (
                "automation-dir".into(),
                dir.path().join("missing").display().to_string(),
            ),
        ],
    )
    .unwrap();
    let store = BindingStore::new(dir.path().join("state"));
    store
        .put(CTX, "openbot", "wait-7", assay::neutronid::now_secs())
        .unwrap();
    let app = router(cfg(&engine, harness, &store, &[])).unwrap();
    deliver_as(&app, "R1", CTX, "the build passed", "ROLE_AGENT", None).await;
    let done = until(&seen, "/ack", 1).await;
    assert!(
        done[0].1.get("outcome").is_none(),
        "a response is never failed: {:?}",
        done[0].1
    );
}
