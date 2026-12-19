//! A2A v1.0 JSON-RPC face: conformance of the methods NeutronID serves, and
//! the same authorisation rules REST and MCP enforce.

mod common;

use assay_mail::MailLimits;
use axum::http::StatusCode;
use common::a2a::{code, path_for, reason};
use common::{Who, World};
use data_encoding::BASE64;
use serde_json::{Value, json};

struct Lab {
    world: World,
    owner: String,
    paul: String,
    ada: String,
    eve: String,
}

/// Tenant `usr_a`: owner, agents Paul and Ada (Paul may write to Ada, Ada
/// back to Paul). Tenant `usr_b`: agent Eve, with no grants at all.
async fn lab_with(limits: MailLimits) -> Lab {
    let world = World::with_limits(limits).await;
    let owner = world.add_owner("usr_a", "nayeem").await;
    let paul = world.add_agent("usr_a", "paul00000001", "Paul").await;
    let ada = world.add_agent("usr_a", "ada000000002", "Ada").await;
    let eve = world.add_agent("usr_b", "eve000000003", "Eve").await;
    world.allow(&ada, World::agent_subject(&paul)).await;
    world.allow(&paul, World::agent_subject(&ada)).await;
    Lab {
        world,
        owner,
        paul,
        ada,
        eve,
    }
}

async fn lab() -> Lab {
    lab_with(MailLimits::default()).await
}

fn task(reply: &common::Reply) -> &Value {
    &reply.body["result"]["task"]
}

#[tokio::test]
async fn a_token_on_the_retired_did_domain_is_refused_on_the_a2a_endpoint() {
    let l = lab().await;
    let old = l
        .paul
        .replace("did:web:neutronid.ai:", "did:web:agentid.rs:");
    sqlx::query("UPDATE auth.agent_instances SET did = ? WHERE did = ?")
        .bind(&old)
        .bind(&l.paul)
        .execute(&l.world.pool)
        .await
        .unwrap();
    let r = l
        .world
        .a2a_send(Who::Token(&old), &l.ada, "m-legacy", "hi")
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{:?}", r.body);
}

#[tokio::test]
async fn a2a_version_1_0_is_required_by_header_or_query() {
    let l = lab().await;
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "ListTasks", "params": {} });
    let path = path_for(&l.ada);
    for headers in [vec![], vec![("a2a-version", "0.3")]] {
        let r = l
            .world
            .request(
                Who::Token(&l.paul),
                "POST",
                &path,
                &headers,
                Some(body.clone()),
            )
            .await;
        assert_eq!(code(&r), -32009, "{headers:?}");
        assert_eq!(reason(&r), "VERSION_NOT_SUPPORTED");
    }
    let r = l
        .world
        .request(
            Who::Token(&l.paul),
            "POST",
            &format!("{path}?A2A-Version=1.0"),
            &[],
            Some(body),
        )
        .await;
    assert!(r.body["result"]["tasks"].is_array(), "{:?}", r.body);
}

#[tokio::test]
async fn credentials_are_checked_before_any_json_rpc_processing() {
    let l = lab().await;
    let none = l
        .world
        .a2a(Who::Nobody, &l.ada, "ListTasks", json!({}))
        .await;
    assert_eq!(none.status, StatusCode::UNAUTHORIZED);
    let admin = l
        .world
        .a2a(Who::Admin, &l.ada, "ListTasks", json!({}))
        .await;
    assert_eq!(
        admin.status,
        StatusCode::FORBIDDEN,
        "the admin key has no identity"
    );
    assert!(none.body.get("jsonrpc").is_none());
}

#[tokio::test]
async fn unsupported_methods_answer_with_their_spec_codes() {
    let l = lab().await;
    let who = || Who::Token(&l.paul);
    for (method, expected) in [
        ("SendStreamingMessage", -32004),
        ("SubscribeToTask", -32004),
        ("GetExtendedAgentCard", -32007),
        ("message/send", -32601),
    ] {
        let r = l.world.a2a(who(), &l.ada, method, json!({})).await;
        assert_eq!(code(&r), expected, "{method}");
    }
}

#[tokio::test]
async fn send_message_returns_a_task_and_parts_round_trip_byte_for_byte() {
    let l = lab().await;
    let raw: Vec<u8> = (0u8..=255).collect();
    let sent = l
        .world
        .a2a_message(
            Who::Token(&l.paul),
            &l.ada,
            json!({
                "messageId": "m-1",
                "role": "ROLE_USER",
                "parts": [
                    { "text": "hello", "mediaType": "text/markdown" },
                    { "data": { "n": 1, "list": [true, null] } },
                    { "raw": BASE64.encode(&raw), "filename": "bytes.bin",
                      "mediaType": "application/octet-stream" },
                ],
            }),
        )
        .await;
    let t = task(&sent);
    assert_eq!(
        t["status"]["state"], "TASK_STATE_SUBMITTED",
        "{:?}",
        sent.body
    );
    let task_id = t["id"].as_str().unwrap().to_string();

    let got = l
        .world
        .a2a(
            Who::Token(&l.ada),
            &l.paul,
            "GetTask",
            json!({ "id": task_id }),
        )
        .await;
    let parts = &got.body["result"]["history"][0]["parts"];
    assert_eq!(parts[0]["text"], "hello");
    assert_eq!(parts[0]["mediaType"], "text/markdown");
    assert_eq!(parts[1]["data"], json!({ "n": 1, "list": [true, null] }));
    assert_eq!(
        BASE64
            .decode(parts[2]["raw"].as_str().unwrap().as_bytes())
            .unwrap(),
        raw
    );
    assert_eq!(
        parts[2]["metadata"]["neutronid.ai/sha256"],
        assay_mail::parts::hex_sha256(&raw)
    );
    let msg = &got.body["result"]["history"][0];
    assert_eq!(msg["role"], "ROLE_USER");
    assert_eq!(msg["messageId"], "m-1");
    assert_eq!(
        msg["metadata"]["neutronid.ai/sender"]["did"],
        l.paul.as_str()
    );

    let read = l
        .world
        .call(
            Who::Token(&l.ada),
            "GET",
            &format!("/messages/{task_id}"),
            None,
        )
        .await;
    assert_eq!(read.body["parts"], *parts, "REST read shows the same parts");
}

#[tokio::test]
async fn message_id_is_the_idempotency_key() {
    let l = lab().await;
    let a = l
        .world
        .a2a_send(Who::Token(&l.paul), &l.ada, "k-1", "once")
        .await;
    let b = l
        .world
        .a2a_send(Who::Token(&l.paul), &l.ada, "k-1", "once")
        .await;
    assert_eq!(task(&a)["id"], task(&b)["id"]);
    let c = l
        .world
        .a2a_send(Who::Token(&l.paul), &l.ada, "k-1", "different")
        .await;
    assert_eq!(code(&c), -32602);
    assert_eq!(reason(&c), "IDEMPOTENCY_KEY_REUSED");
}

#[tokio::test]
async fn unknown_revoked_and_ungranted_recipients_get_one_identical_refusal() {
    let l = lab().await;
    let ghost = "did:web:neutronid.ai:usr_z:nobody000000";
    let ungranted = l
        .world
        .a2a_send(Who::Token(&l.paul), &l.eve, "x1", "hi")
        .await;
    let unknown = l
        .world
        .a2a_send(Who::Token(&l.paul), ghost, "x2", "hi")
        .await;
    l.world.revoke_agent("usr_a", "ada000000002").await;
    let revoked = l
        .world
        .a2a_send(Who::Token(&l.paul), &l.ada, "x3", "hi")
        .await;
    for r in [&ungranted, &unknown, &revoked] {
        assert_eq!(r.status, StatusCode::OK);
        assert_eq!(r.body["error"], ungranted.body["error"]);
    }
    assert_eq!(reason(&ungranted), "RECIPIENT_NOT_REACHABLE");
    assert_eq!(code(&ungranted), -32000);
    let stored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM mail.messages")
        .fetch_one(&l.world.pool)
        .await
        .unwrap();
    assert_eq!(stored, 0);
}

#[tokio::test]
async fn reserved_metadata_from_the_client_is_dropped() {
    let l = lab().await;
    let sent = l
        .world
        .a2a_message(
            Who::Token(&l.paul),
            &l.ada,
            json!({
                "messageId": "spoof",
                "role": "ROLE_USER",
                "parts": [{ "text": "hi", "metadata": { "neutronid.ai/sender": "did:web:evil" } }],
                "metadata": { "neutronid.ai/sender": { "did": l.owner } },
            }),
        )
        .await;
    let history = &task(&sent)["history"][0];
    assert_eq!(
        history["metadata"]["neutronid.ai/sender"]["did"],
        l.paul.as_str()
    );
    assert!(history["parts"][0].get("metadata").is_none());
}

#[tokio::test]
async fn third_parties_cannot_see_cancel_or_join_someone_elses_task() {
    let l = lab().await;
    let sent = l
        .world
        .a2a_send(Who::Token(&l.paul), &l.ada, "t1", "private")
        .await;
    let id = task(&sent)["id"].as_str().unwrap().to_string();
    let ctx = task(&sent)["contextId"].as_str().unwrap().to_string();
    l.world.allow(&l.ada, World::agent_subject(&l.eve)).await;
    for method in ["GetTask", "CancelTask"] {
        let r = l
            .world
            .a2a(Who::Token(&l.eve), &l.ada, method, json!({ "id": id }))
            .await;
        assert_eq!(code(&r), -32001, "{method}");
    }
    let join = l
        .world
        .a2a(
            Who::Token(&l.eve),
            &l.ada,
            "SendMessage",
            json!({ "message": { "messageId": "j", "role": "ROLE_USER", "taskId": id,
                                 "parts": [{ "text": "me too" }] } }),
        )
        .await;
    assert_eq!(code(&join), -32001);
    let context = l
        .world
        .a2a(
            Who::Token(&l.eve),
            &l.ada,
            "SendMessage",
            json!({ "message": { "messageId": "c", "role": "ROLE_USER", "contextId": ctx,
                                 "parts": [{ "text": "me too" }] } }),
        )
        .await;
    assert_eq!(code(&context), -32001);
    let unknown = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "GetTask",
            json!({ "id": "01J00000000000000000000000" }),
        )
        .await;
    assert_eq!(unknown.body["error"], {
        let r = l
            .world
            .a2a(Who::Token(&l.eve), &l.ada, "GetTask", json!({ "id": id }))
            .await;
        r.body["error"].clone()
    });
}

async fn state_of(l: &Lab, id: &str) -> String {
    let r = l
        .world
        .a2a(Who::Token(&l.paul), &l.ada, "GetTask", json!({ "id": id }))
        .await;
    r.body["result"]["status"]["state"]
        .as_str()
        .unwrap_or("")
        .to_string()
}

#[tokio::test]
async fn task_state_follows_read_input_required_reply_and_ack() {
    let l = lab().await;
    let sent = l
        .world
        .a2a_send(Who::Token(&l.paul), &l.ada, "s1", "do it")
        .await;
    let id = task(&sent)["id"].as_str().unwrap().to_string();
    l.world
        .call(Who::Token(&l.ada), "GET", &format!("/messages/{id}"), None)
        .await;
    assert_eq!(state_of(&l, &id).await, "TASK_STATE_WORKING");

    let ask = l
        .world
        .call(
            Who::Token(&l.ada),
            "POST",
            &format!("/messages/{id}/reply"),
            Some(json!({ "body": "which branch?", "input_required": true })),
        )
        .await;
    assert_eq!(ask.status, StatusCode::CREATED);
    let got = l
        .world
        .a2a(Who::Token(&l.paul), &l.ada, "GetTask", json!({ "id": id }))
        .await;
    assert_eq!(
        got.body["result"]["status"]["state"],
        "TASK_STATE_INPUT_REQUIRED"
    );
    assert_eq!(
        got.body["result"]["status"]["message"]["parts"][0]["text"],
        "which branch?"
    );
    assert_eq!(
        got.body["result"]["status"]["message"]["role"],
        "ROLE_AGENT"
    );

    let answer = l
        .world
        .a2a_message(
            Who::Token(&l.paul),
            &l.ada,
            json!({ "messageId": "s2", "role": "ROLE_USER", "taskId": id,
                    "parts": [{ "text": "main" }] }),
        )
        .await;
    assert_eq!(task(&answer)["status"]["state"], "TASK_STATE_SUBMITTED");
    assert_eq!(
        task(&answer)["id"],
        id.as_str(),
        "a reply stays in its task"
    );

    let reply_id = l.world.inbox(Who::Token(&l.ada)).await.body["messages"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    l.world
        .call(
            Who::Token(&l.ada),
            "POST",
            &format!("/messages/{reply_id}/ack"),
            None,
        )
        .await;
    assert_eq!(state_of(&l, &id).await, "TASK_STATE_COMPLETED");

    let late = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "SendMessage",
            json!({ "message": { "messageId": "s3", "role": "ROLE_USER", "taskId": id,
                                 "parts": [{ "text": "one more" }] } }),
        )
        .await;
    assert_eq!(
        code(&late),
        -32004,
        "a terminal task takes no further messages"
    );
}

#[tokio::test]
async fn ack_outcome_rejected_and_reason_reach_the_task() {
    let l = lab().await;
    let sent = l
        .world
        .a2a_send(Who::Token(&l.paul), &l.ada, "r1", "please")
        .await;
    let id = task(&sent)["id"].as_str().unwrap().to_string();
    let acked = l
        .world
        .call(
            Who::Token(&l.ada),
            "POST",
            &format!("/messages/{id}/ack"),
            Some(json!({ "outcome": "rejected", "reason": "out of scope" })),
        )
        .await;
    assert_eq!(acked.body["task_state"], "rejected");
    let got = l
        .world
        .a2a(Who::Token(&l.paul), &l.ada, "GetTask", json!({ "id": id }))
        .await;
    assert_eq!(got.body["result"]["status"]["state"], "TASK_STATE_REJECTED");
    assert_eq!(
        got.body["result"]["metadata"]["neutronid.ai/reason"],
        "out of scope"
    );
    let bad = l
        .world
        .call(
            Who::Token(&l.ada),
            "POST",
            &format!("/messages/{id}/ack"),
            Some(json!({ "outcome": "done" })),
        )
        .await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn only_the_sender_cancels_and_only_while_submitted() {
    let l = lab().await;
    let sent = l
        .world
        .a2a_send(Who::Token(&l.paul), &l.ada, "c1", "maybe")
        .await;
    let id = task(&sent)["id"].as_str().unwrap().to_string();
    let by_recipient = l
        .world
        .a2a(
            Who::Token(&l.ada),
            &l.paul,
            "CancelTask",
            json!({ "id": id }),
        )
        .await;
    assert_eq!(code(&by_recipient), -32002);
    let canceled = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "CancelTask",
            json!({ "id": id }),
        )
        .await;
    assert_eq!(
        canceled.body["result"]["status"]["state"],
        "TASK_STATE_CANCELED"
    );
    assert!(
        l.world.inbox(Who::Token(&l.ada)).await.body["messages"]
            .as_array()
            .unwrap()
            .is_empty(),
        "a canceled task leaves the recipient's inbox"
    );
    let again = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "CancelTask",
            json!({ "id": id }),
        )
        .await;
    assert_eq!(code(&again), -32002);
}

#[tokio::test]
async fn blocking_send_waits_for_the_task_to_settle_up_to_the_cap() {
    let limits = MailLimits {
        a2a_blocking_wait_secs: 1,
        ..MailLimits::default()
    };
    let l = lab_with(limits).await;
    let started = std::time::Instant::now();
    let unanswered = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "SendMessage",
            json!({ "message": { "messageId": "b1", "role": "ROLE_USER", "parts": [{ "text": "?" }] } }),
        )
        .await;
    assert!(started.elapsed() >= std::time::Duration::from_millis(900));
    assert_eq!(task(&unanswered)["status"]["state"], "TASK_STATE_SUBMITTED");

    let world = l.world.clone();
    let ada = l.ada.clone();
    let first = task(&unanswered)["id"].as_str().unwrap().to_string();
    let acker = tokio::spawn(async move {
        for _ in 0..40 {
            let inbox = world.inbox(Who::Token(&ada)).await;
            let newest = inbox.body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["state"] == "unread" && m["id"] != first.as_str())
                .and_then(|m| m["id"].as_str())
                .map(str::to_string);
            if let Some(id) = newest {
                world
                    .call(
                        Who::Token(&ada),
                        "POST",
                        &format!("/messages/{id}/ack"),
                        None,
                    )
                    .await;
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    });
    let answered = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "SendMessage",
            json!({ "message": { "messageId": "b2", "role": "ROLE_USER", "parts": [{ "text": "?" }] } }),
        )
        .await;
    acker.await.unwrap();
    assert_eq!(task(&answered)["status"]["state"], "TASK_STATE_COMPLETED");
}

#[tokio::test]
async fn list_tasks_shows_what_the_caller_sent_here_or_everything_on_its_own_endpoint() {
    let l = lab().await;
    l.world
        .a2a_send(Who::Token(&l.paul), &l.ada, "l1", "one")
        .await;
    l.world
        .a2a_send(Who::Token(&l.paul), &l.ada, "l2", "two")
        .await;
    l.world
        .a2a_send(Who::Token(&l.ada), &l.paul, "l3", "back")
        .await;
    let mine = l
        .world
        .a2a(Who::Token(&l.paul), &l.ada, "ListTasks", json!({}))
        .await;
    assert_eq!(mine.body["result"]["tasks"].as_array().unwrap().len(), 2);
    assert_eq!(mine.body["result"]["totalSize"], 2);
    let own = l
        .world
        .a2a(Who::Token(&l.ada), &l.ada, "ListTasks", json!({}))
        .await;
    assert_eq!(own.body["result"]["tasks"].as_array().unwrap().len(), 3);
    let paged = l
        .world
        .a2a(
            Who::Token(&l.ada),
            &l.ada,
            "ListTasks",
            json!({ "pageSize": 2 }),
        )
        .await;
    let token = paged.body["result"]["nextPageToken"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(!token.is_empty());
    let rest = l
        .world
        .a2a(
            Who::Token(&l.ada),
            &l.ada,
            "ListTasks",
            json!({ "pageSize": 2, "pageToken": token }),
        )
        .await;
    assert_eq!(rest.body["result"]["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(rest.body["result"]["nextPageToken"], "");
    let none = l
        .world
        .a2a(Who::Token(&l.eve), &l.ada, "ListTasks", json!({}))
        .await;
    assert!(none.body["result"]["tasks"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn opening_new_tasks_in_a_context_does_not_reset_the_hop_count() {
    let limits = MailLimits {
        hop_cap: 2,
        ..MailLimits::default()
    };
    let l = lab_with(limits).await;
    let first = l
        .world
        .a2a_send(Who::Token(&l.paul), &l.ada, "h0", "0")
        .await;
    let ctx = task(&first)["contextId"].as_str().unwrap().to_string();
    let in_context = |id: &str| {
        json!({ "message": { "messageId": id, "role": "ROLE_USER", "contextId": ctx,
                             "parts": [{ "text": id }] },
                "configuration": { "returnImmediately": true } })
    };
    for (i, expect_ok) in [(1, true), (2, true), (3, false)] {
        let r = l
            .world
            .a2a(
                Who::Token(&l.paul),
                &l.ada,
                "SendMessage",
                in_context(&format!("h{i}")),
            )
            .await;
        if expect_ok {
            assert!(
                r.body["result"]["task"].is_object(),
                "hop {i}: {:?}",
                r.body
            );
        } else {
            assert_eq!(reason(&r), "HOP_LIMIT_EXCEEDED");
        }
    }
}

#[tokio::test]
async fn parts_over_the_limits_are_refused_as_payload_too_large() {
    let limits = MailLimits {
        max_inline_part_bytes: 8,
        max_parts: 2,
        ..MailLimits::default()
    };
    let l = lab_with(limits).await;
    for parts in [
        json!([{ "text": "123456789" }]),
        json!([{ "text": "a" }, { "text": "b" }, { "text": "c" }]),
    ] {
        let r = l
            .world
            .a2a(
                Who::Token(&l.paul),
                &l.ada,
                "SendMessage",
                json!({ "message": { "messageId": "p", "role": "ROLE_USER", "parts": parts } }),
            )
            .await;
        assert_eq!(reason(&r), "PAYLOAD_TOO_LARGE", "{:?}", r.body);
    }
    let both = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "SendMessage",
            json!({ "message": { "messageId": "p2", "role": "ROLE_USER",
                                 "parts": [{ "text": "a", "data": 1 }] } }),
        )
        .await;
    assert_eq!(code(&both), -32602);
}

#[tokio::test]
async fn the_per_sender_rate_limit_applies_on_the_a2a_face() {
    let limits = MailLimits {
        rate_limit_per_instance: 2,
        ..MailLimits::default()
    };
    let l = lab_with(limits).await;
    for i in 0..2 {
        let r = l
            .world
            .a2a_send(Who::Token(&l.paul), &l.ada, &format!("q{i}"), "x")
            .await;
        assert!(r.body["result"].is_object());
    }
    let third = l
        .world
        .a2a_send(Who::Token(&l.paul), &l.ada, "q2", "x")
        .await;
    assert_eq!(reason(&third), "RATE_LIMITED");
    assert!(third.body["error"]["data"][0]["metadata"]["retryAfter"].is_string());
}

#[tokio::test]
async fn list_tasks_sends_no_history_by_default_caps_it_and_never_inlines_raw_bytes() {
    let l = lab_with(MailLimits {
        hop_cap: 20,
        ..MailLimits::default()
    })
    .await;
    let sent = l
        .world
        .a2a_message(
            Who::Token(&l.paul),
            &l.ada,
            json!({ "messageId": "big", "role": "ROLE_USER",
                    "parts": [{ "raw": BASE64.encode(b"secret-bytes") }] }),
        )
        .await;
    let id = task(&sent)["id"].as_str().unwrap().to_string();
    for i in 0..12 {
        l.world
            .a2a_message(
                Who::Token(&l.paul),
                &l.ada,
                json!({ "messageId": format!("r{i}"), "role": "ROLE_USER", "taskId": id,
                        "parts": [{ "text": format!("more {i}") }] }),
            )
            .await;
    }
    let plain = l
        .world
        .a2a(Who::Token(&l.paul), &l.ada, "ListTasks", json!({}))
        .await;
    assert!(
        plain.body["result"]["tasks"][0].get("history").is_none(),
        "{:?}",
        plain.body
    );
    let asked = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "ListTasks",
            json!({ "historyLength": 50 }),
        )
        .await;
    let history = asked.body["result"]["tasks"][0]["history"]
        .as_array()
        .unwrap();
    assert_eq!(history.len(), 10);
    let all = l
        .world
        .a2a(
            Who::Token(&l.paul),
            &l.ada,
            "ListTasks",
            json!({ "historyLength": 10 }),
        )
        .await
        .body
        .to_string();
    assert!(!all.contains(&BASE64.encode(b"secret-bytes")));
    let one = l
        .world
        .a2a(Who::Token(&l.paul), &l.ada, "GetTask", json!({ "id": id }))
        .await;
    assert_eq!(
        one.body["result"]["history"][0]["parts"][0]["raw"],
        BASE64.encode(b"secret-bytes"),
        "GetTask still returns the bytes"
    );
}

#[tokio::test]
async fn reads_draw_on_their_own_rate_window() {
    let limits = MailLimits {
        rate_limit_per_instance: 2,
        ..MailLimits::default()
    };
    let l = lab_with(limits).await;
    for _ in 0..2 {
        let r = l
            .world
            .a2a(Who::Token(&l.paul), &l.ada, "ListTasks", json!({}))
            .await;
        assert!(r.body["result"].is_object());
    }
    let third = l
        .world
        .a2a(Who::Token(&l.paul), &l.ada, "GetTask", json!({ "id": "x" }))
        .await;
    assert_eq!(reason(&third), "RATE_LIMITED");
    let send = l
        .world
        .a2a_send(Who::Token(&l.paul), &l.ada, "still", "ok")
        .await;
    assert!(
        send.body["result"].is_object(),
        "sends keep their own window"
    );
}

#[tokio::test]
async fn bad_parts_are_refused_before_the_recipient_is_looked_up() {
    let l = lab().await;
    let ghost = "did:web:neutronid.ai:usr_z:nobody000000";
    let bad =
        json!({ "messageId": "b", "role": "ROLE_USER", "parts": [{ "text": "a", "data": 1 }] });
    let real = l
        .world
        .a2a_message(Who::Token(&l.paul), &l.eve, bad.clone())
        .await;
    let missing = l.world.a2a_message(Who::Token(&l.paul), ghost, bad).await;
    assert_eq!(code(&real), -32602);
    assert_eq!(
        real.body["error"], missing.body["error"],
        "no existence oracle"
    );
}

#[tokio::test]
async fn a_foreign_browser_origin_is_refused() {
    let l = lab().await;
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": "ListTasks", "params": {} });
    let path = path_for(&l.ada);
    let foreign = l
        .world
        .request(
            Who::Session("usr_a"),
            "POST",
            &path,
            &[("a2a-version", "1.0"), ("origin", "https://evil.example")],
            Some(body.clone()),
        )
        .await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN);
    let own = l
        .world
        .request(
            Who::Session("usr_a"),
            "POST",
            &path,
            &[("a2a-version", "1.0"), ("origin", "https://neutronid.ai")],
            Some(body),
        )
        .await;
    assert_eq!(own.status, StatusCode::OK);
}
