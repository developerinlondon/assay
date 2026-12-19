//! `assay agent serve` end to end against a stand-in engine: a signed
//! SendMessage runs the command once, and its output comes back as the reply.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use assay::agent_harness::Harness;
use assay::agent_serve::{Mode, ServeConfig, router, sign};
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{Request, StatusCode};
use axum::routing::post;
use serde_json::{Value, json};
use tower::ServiceExt;

const SECRET: &str = "whsec_C2FVsBQIhrscChlQIMV+b5sSYspob7oD";

type Calls = Arc<Mutex<Vec<(String, Value)>>>;

async fn engine() -> (String, Calls) {
    let calls: Calls = Arc::default();
    async fn token() -> axum::Json<Value> {
        axum::Json(json!({ "access_token": "machine-token" }))
    }
    async fn record(
        State(calls): State<Calls>,
        Path((id, action)): Path<(String, String)>,
        body: Bytes,
    ) -> axum::Json<Value> {
        let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        calls.lock().unwrap().push((format!("{id}/{action}"), v));
        axum::Json(json!({}))
    }
    async fn inbox() -> axum::Json<Value> {
        axum::Json(json!({"messages": [
            {"id": "01MSG0000000000000000000NN", "task_state": "input_required"},
            {"id": "01MSG0000000000000000000PP", "task_state": "working"},
        ]}))
    }
    let app = Router::new()
        .route("/api/v1/engine/auth/agent-token", post(token))
        .route("/api/v1/engine/messages/inbox", axum::routing::get(inbox))
        .route(
            "/api/v1/engine/messages/messages/{id}/{action}",
            post(record),
        )
        .with_state(calls.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, calls)
}

fn config(engine_url: &str, command: &[&str]) -> ServeConfig {
    ServeConfig {
        secret: SECRET.to_string(),
        engine_url: engine_url.to_string(),
        did: "did:web:neutronid.ai:usr_a:agent0000001".to_string(),
        private_key: assay::neutronid::keygen().private_key,
        command: command.iter().map(|s| s.to_string()).collect(),
        concurrency: 1,
        timeout: Duration::from_secs(10),
        text_input: false,
        mode: Mode::Reply,
        harness: Harness::Command,
        bindings: None,
        extras: Default::default(),
    }
}

fn send_message(id: &str) -> Value {
    json!({
        "jsonrpc": "2.0", "id": "job", "method": "SendMessage",
        "params": { "message": {
            "messageId": id, "taskId": "T1", "contextId": "C1", "role": "ROLE_USER",
            "parts": [{ "text": "what is 2+2?" }],
            "metadata": { "neutronid.ai/messageId": id, "neutronid.ai/sender": { "did": "did:web:x" } },
        } },
    })
}

async fn deliver(
    app: &Router,
    webhook_id: &str,
    body: &Value,
    secret: &str,
) -> (StatusCode, Value) {
    let raw = body.to_string();
    let ts = assay::neutronid::now_secs();
    let sig = sign(secret, webhook_id, ts, raw.as_bytes()).unwrap();
    let req = Request::post("/")
        .header("content-type", "application/json")
        .header("a2a-version", "1.0")
        .header("webhook-id", webhook_id)
        .header("webhook-timestamp", ts.to_string())
        .header("webhook-signature", sig)
        .body(Body::from(raw))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn wait_for(calls: &Calls, n: usize) -> Vec<(String, Value)> {
    for _ in 0..200 {
        if calls.lock().unwrap().len() >= n {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    calls.lock().unwrap().clone()
}

#[tokio::test]
async fn a_signed_message_runs_the_command_once_and_its_output_is_the_reply() {
    let (url, calls) = engine().await;
    let app = router(config(&url, &["sh", "-c", "grep -q '2+2' && echo four"])).unwrap();
    let msg = send_message("01MSG0000000000000000000AA");
    let (status, body) = deliver(&app, "msg_1", &msg, SECRET).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["result"]["task"]["status"]["state"],
        "TASK_STATE_WORKING"
    );
    let (again, _) = deliver(&app, "msg_1", &msg, SECRET).await;
    assert_eq!(again, StatusCode::OK, "a retried delivery is acknowledged");
    let seen = wait_for(&calls, 2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let seen_after = calls.lock().unwrap().clone();
    assert_eq!(
        seen_after.len(),
        2,
        "the retry did not run the command again: {seen_after:?}"
    );
    assert_eq!(seen[0].0, "01MSG0000000000000000000AA/reply");
    assert_eq!(seen[0].1, json!({ "body": "four" }));
    assert_eq!(seen[1].0, "01MSG0000000000000000000AA/ack");
}

#[tokio::test]
async fn a_failing_command_acks_the_message_as_failed() {
    let (url, calls) = engine().await;
    let app = router(config(&url, &["sh", "-c", "exit 3"])).unwrap();
    deliver(
        &app,
        "msg_2",
        &send_message("01MSG0000000000000000000BB"),
        SECRET,
    )
    .await;
    let seen = wait_for(&calls, 1).await;
    assert_eq!(seen[0].0, "01MSG0000000000000000000BB/ack");
    assert_eq!(seen[0].1["outcome"], "failed");
    assert_eq!(seen[0].1["reason"], "exit status 3");
}

#[tokio::test]
async fn unsigned_stale_or_unversioned_requests_are_refused() {
    let (url, calls) = engine().await;
    let app = router(config(&url, &["sh", "-c", "echo should-not-run"])).unwrap();
    let msg = send_message("01MSG0000000000000000000CC");
    let (forged, _) = deliver(
        &app,
        "msg_3",
        &msg,
        "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw",
    )
    .await;
    assert_eq!(forged, StatusCode::UNAUTHORIZED);

    let raw = msg.to_string();
    let old = assay::neutronid::now_secs() - 3600;
    let stale = Request::post("/")
        .header("a2a-version", "1.0")
        .header("webhook-id", "msg_4")
        .header("webhook-timestamp", old.to_string())
        .header(
            "webhook-signature",
            sign(SECRET, "msg_4", old, raw.as_bytes()).unwrap(),
        )
        .body(Body::from(raw.clone()))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(stale).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    let now = assay::neutronid::now_secs();
    let unversioned = Request::post("/")
        .header("webhook-id", "msg_5")
        .header("webhook-timestamp", now.to_string())
        .header(
            "webhook-signature",
            sign(SECRET, "msg_5", now, raw.as_bytes()).unwrap(),
        )
        .body(Body::from(raw))
        .unwrap();
    let resp = app.clone().oneshot(unversioned).await.unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["error"]["code"], -32009);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(calls.lock().unwrap().is_empty(), "nothing ran");
}

#[tokio::test]
async fn notify_mode_hands_the_message_over_and_never_answers_for_the_live_session() {
    let (url, calls) = engine().await;
    let dir = std::env::temp_dir().join(format!("agent-serve-notify-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let inbox = dir.join("inbox.jsonl");
    let script = format!("cat >> {}", inbox.display());
    let mut cfg = config(&url, &["sh", "-c", &script]);
    cfg.mode = Mode::Notify;
    let app = router(cfg).unwrap();
    deliver(
        &app,
        "msg_n1",
        &send_message("01MSG0000000000000000000DD"),
        SECRET,
    )
    .await;
    for _ in 0..100 {
        if inbox.exists() && std::fs::read_to_string(&inbox).unwrap().contains("2+2") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        std::fs::read_to_string(&inbox).unwrap().contains("2+2"),
        "the live inbox got the message"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        calls.lock().unwrap().is_empty(),
        "no reply or ack on the session's behalf"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn a_short_signing_key_refuses_to_start() {
    let mut cfg = config("http://127.0.0.1:1", &["true"]);
    cfg.secret = "whsec_c2hvcnQ=".to_string();
    assert!(router(cfg).is_err());
    for empty in ["", "whsec_"] {
        let mut cfg = config("http://127.0.0.1:1", &["true"]);
        cfg.secret = empty.to_string();
        assert!(router(cfg).is_err(), "empty key {empty:?} must be refused");
    }
}

#[tokio::test]
async fn output_past_the_cap_kills_the_command_and_fails_the_message() {
    let (url, calls) = engine().await;
    let app = router(config(&url, &["sh", "-c", "yes x"])).unwrap();
    deliver(
        &app,
        "msg_cap",
        &send_message("01MSG0000000000000000000EE"),
        SECRET,
    )
    .await;
    let seen = wait_for(&calls, 1).await;
    assert_eq!(seen[0].0, "01MSG0000000000000000000EE/ack");
    assert!(
        seen[0].1["reason"]
            .as_str()
            .unwrap()
            .starts_with("output exceeds")
    );
}

#[tokio::test]
async fn a_command_that_never_reads_stdin_still_times_out() {
    let (url, calls) = engine().await;
    let mut cfg = config(&url, &["sh", "-c", "sleep 30"]);
    cfg.timeout = Duration::from_millis(300);
    let app = router(cfg).unwrap();
    let mut big = send_message("01MSG0000000000000000000FF");
    big["params"]["message"]["parts"][0]["text"] = json!("y".repeat(1 << 20));
    deliver(&app, "msg_to", &big, SECRET).await;
    let seen = wait_for(&calls, 1).await;
    assert_eq!(seen[0].1["reason"], "timed out");
}

#[tokio::test]
async fn a_full_queue_answers_503_so_neutronid_retries_later() {
    let (url, _calls) = engine().await;
    let mut cfg = config(&url, &["sh", "-c", "sleep 5"]);
    cfg.timeout = Duration::from_secs(10);
    let app = router(cfg).unwrap();
    let mut statuses = Vec::new();
    for i in 0..20 {
        let msg = send_message(&format!("01MSG00000000000000000Q{i:03}"));
        statuses.push(deliver(&app, &format!("msg_q{i}"), &msg, SECRET).await.0);
    }
    assert_eq!(
        statuses.iter().filter(|s| **s == StatusCode::OK).count(),
        16
    );
    assert!(
        statuses[16..]
            .iter()
            .all(|s| *s == StatusCode::SERVICE_UNAVAILABLE)
    );
}

#[tokio::test]
async fn ack_is_posted_first_and_placeholders_reply_file_and_record_work() {
    let (url, calls) = engine().await;
    let dir = std::env::temp_dir().join(format!("assay-serve-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let record = dir.join("inbox.jsonl");
    let mut cfg = config(
        &url,
        &[
            "sh",
            "-c",
            "echo stdout-ignored; printf 'from %s %s' \"$1\" \"$(pwd)\" > \"$2\"",
            "sh",
            "{task_id}",
            "{reply_file}",
        ],
    );
    cfg.text_input = true;
    cfg.extras = assay::agent_serve::ServeExtras {
        ack: Some("working on it".to_string()),
        record: Some(record.clone()),
        preamble: Some("PREAMBLE for {sender_did}".to_string()),
        cwd: Some(dir.clone()),
        ..Default::default()
    };
    let app = router(cfg).unwrap();
    let msg = send_message("01MSG0000000000000000000CC");
    deliver(&app, "msg_ack", &msg, SECRET).await;
    let seen = wait_for(&calls, 3).await;
    assert_eq!(seen[0].0, "01MSG0000000000000000000CC/reply");
    assert_eq!(seen[0].1, json!({ "body": "working on it" }));
    let reply = seen[1].1["body"].as_str().unwrap();
    assert!(
        reply.starts_with("from "),
        "reply file wins over stdout: {reply}"
    );
    assert!(
        reply.ends_with(dir.file_name().unwrap().to_str().unwrap()),
        "cwd applied: {reply}"
    );
    assert_eq!(seen[2].0, "01MSG0000000000000000000CC/ack");
    let recorded = std::fs::read_to_string(&record).unwrap();
    assert_eq!(recorded.lines().count(), 1);
    assert!(recorded.contains("01MSG0000000000000000000CC"));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn preamble_prefixes_stdin_with_ids_filled_in() {
    let (url, calls) = engine().await;
    let mut cfg = config(&url, &["sh", "-c", "head -1"]);
    cfg.text_input = true;
    cfg.extras.preamble = Some("TASK {task_id}".to_string());
    let app = router(cfg).unwrap();
    let msg = send_message("01MSG0000000000000000000DD");
    deliver(&app, "msg_pre", &msg, SECRET).await;
    let seen = wait_for(&calls, 1).await;
    assert!(
        seen[0].1["body"].as_str().unwrap().starts_with("TASK "),
        "{seen:?}"
    );
}

#[tokio::test]
async fn preamble_is_in_the_prompt_file_and_prompt_argument() {
    let (url, calls) = engine().await;
    let mut cfg = config(
        &url,
        &[
            "sh",
            "-c",
            "head -1 \"$1\"; echo \"$2\" | head -1",
            "sh",
            "{prompt_file}",
            "{prompt}",
        ],
    );
    cfg.text_input = true;
    cfg.extras.preamble = Some("TASK {task_id}".to_string());
    let app = router(cfg).unwrap();
    deliver(
        &app,
        "msg_pp",
        &send_message("01MSG0000000000000000000FF"),
        SECRET,
    )
    .await;
    let seen = wait_for(&calls, 1).await;
    let body = seen[0].1["body"].as_str().unwrap();
    assert_eq!(
        body.lines().filter(|l| l.starts_with("TASK ")).count(),
        2,
        "{body}"
    );
}

#[tokio::test]
async fn prompt_file_is_private_and_removed_even_when_the_command_cannot_start() {
    let (url, calls) = engine().await;
    let probe = std::env::temp_dir().join(format!("assay-serve-mode-{}", std::process::id()));
    let script = format!("stat -c %a \"$1\" > {}; dirname \"$1\"", probe.display());
    let mut cfg = config(&url, &["sh", "-c", &script, "sh", "{prompt_file}"]);
    cfg.text_input = true;
    let app = router(cfg).unwrap();
    deliver(
        &app,
        "msg_pf",
        &send_message("01MSG0000000000000000000EE"),
        SECRET,
    )
    .await;
    let seen = wait_for(&calls, 2).await;
    assert_eq!(std::fs::read_to_string(&probe).unwrap().trim(), "600");
    let dir = seen[0].1["body"].as_str().unwrap().to_string();
    assert!(
        !std::path::Path::new(&dir).exists(),
        "scratch directory removed: {dir}"
    );
    let _ = std::fs::remove_file(&probe);

    let (url, calls) = engine().await;
    let app = router(config(&url, &["/nonexistent/program", "{prompt_file}"])).unwrap();
    deliver(
        &app,
        "msg_pf2",
        &send_message("01MSG0000000000000000000FF"),
        SECRET,
    )
    .await;
    let seen = wait_for(&calls, 1).await;
    assert_eq!(seen[0].1["outcome"], "failed");
}

#[tokio::test]
async fn an_oversized_reply_file_fails_the_message() {
    let (url, calls) = engine().await;
    let app = router(config(
        &url,
        &[
            "sh",
            "-c",
            "head -c 300000 /dev/zero | tr '\\0' a > \"$1\"",
            "sh",
            "{reply_file}",
        ],
    ))
    .unwrap();
    deliver(
        &app,
        "msg_big",
        &send_message("01MSG0000000000000000000GG"),
        SECRET,
    )
    .await;
    let seen = wait_for(&calls, 1).await;
    assert_eq!(seen[0].1["outcome"], "failed");
    assert!(seen[0].1["reason"].as_str().unwrap().contains("reply file"));
}

#[test]
fn ack_with_notify_and_a_bad_cwd_are_refused_at_startup() {
    let run = |extra: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_assay"))
            .args([
                "agent",
                "serve",
                "--secret-file",
                "/nonexistent",
                "--key-file",
                "/nonexistent",
            ])
            .args(extra)
            .args(["--", "true"])
            .output()
            .unwrap()
    };
    let notify = run(&["--mode", "notify", "--ack", "hi"]);
    assert!(!notify.status.success());
    assert!(String::from_utf8_lossy(&notify.stderr).contains("--mode notify"));
    let cwd = run(&["--cwd", "/nonexistent/dir"]);
    assert!(String::from_utf8_lossy(&cwd.stderr).contains("not a directory"));
}

fn as_role(mut msg: Value, role: &str) -> Value {
    msg["params"]["message"]["role"] = json!(role);
    msg
}

#[tokio::test]
async fn a_response_on_a_task_we_started_is_acked_but_never_run() {
    let (url, calls) = engine().await;
    let app = router(config(&url, &["sh", "-c", "echo answered"])).unwrap();
    let msg = as_role(send_message("01MSG0000000000000000000HH"), "ROLE_AGENT");
    deliver(&app, "msg_r1", &msg, SECRET).await;
    let seen = wait_for(&calls, 1).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = calls.lock().unwrap().clone();
    assert_eq!(seen.len(), 1, "{seen:?}");
    assert_eq!(after.len(), 1, "the command did not run: {after:?}");
    assert_eq!(after[0].0, "01MSG0000000000000000000HH/ack");
    assert!(
        after[0].1.get("outcome").is_none(),
        "acked plainly, not failed"
    );
}

#[tokio::test]
async fn a_follow_up_on_a_task_someone_else_started_runs_at_once() {
    let (url, calls) = engine().await;
    let app = router(config(&url, &["sh", "-c", "echo answered"])).unwrap();
    for (i, id) in ["01MSG0000000000000000000JJ", "01MSG0000000000000000000KK"]
        .iter()
        .enumerate()
    {
        let msg = as_role(send_message(id), "ROLE_USER");
        deliver(&app, &format!("msg_f{i}"), &msg, SECRET).await;
    }
    let seen = wait_for(&calls, 4).await;
    let replies = seen
        .iter()
        .filter(|(path, _)| path.ends_with("/reply"))
        .count();
    assert_eq!(
        replies, 2,
        "both the request and its quick follow-up were answered: {seen:?}"
    );
}

#[tokio::test]
async fn a_follow_up_during_a_long_run_is_acked_at_once_and_answered_after() {
    let (url, calls) = engine().await;
    let mut cfg = config(&url, &["sh", "-c", "sleep 1; echo done"]);
    cfg.timeout = Duration::from_secs(10);
    cfg.extras.ack = Some("working on it".to_string());
    let app = router(cfg).unwrap();
    deliver(
        &app,
        "msg_l1",
        &send_message("01MSG0000000000000000000LL"),
        SECRET,
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    deliver(
        &app,
        "msg_l2",
        &send_message("01MSG0000000000000000000MM"),
        SECRET,
    )
    .await;
    let early = wait_for(&calls, 2).await;
    let acks: Vec<_> = early
        .iter()
        .filter(|(_, b)| b["body"] == "working on it")
        .collect();
    assert_eq!(
        acks.len(),
        2,
        "both messages were acked while the first was still running: {early:?}"
    );
    let all = wait_for(&calls, 6).await;
    let answers: Vec<_> = all
        .iter()
        .filter(|(p, b)| p.ends_with("/reply") && b["body"] == "done")
        .map(|(p, _)| p.clone())
        .collect();
    assert_eq!(answers.len(), 2, "the follow-up got its own reply: {all:?}");
}

#[tokio::test]
async fn a_response_that_asks_us_a_question_runs_and_a_plain_answer_does_not() {
    let (url, calls) = engine().await;
    let app = router(config(&url, &["sh", "-c", "echo my answer"])).unwrap();
    let question = as_role(send_message("01MSG0000000000000000000NN"), "ROLE_AGENT");
    deliver(&app, "msg_n1", &question, SECRET).await;
    let seen = wait_for(&calls, 2).await;
    assert_eq!(
        seen[0].1,
        json!({ "body": "my answer" }),
        "the question was answered: {seen:?}"
    );
    let plain = as_role(send_message("01MSG0000000000000000000PP"), "ROLE_AGENT");
    deliver(&app, "msg_n2", &plain, SECRET).await;
    let seen = wait_for(&calls, 3).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let after = calls.lock().unwrap().clone();
    assert_eq!(after.len(), 3, "{seen:?}");
    assert_eq!(after[2].0, "01MSG0000000000000000000PP/ack");
}
