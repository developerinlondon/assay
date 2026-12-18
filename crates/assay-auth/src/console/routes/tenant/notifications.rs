//! Notification preferences: an event by channel matrix plus quiet hours,
//! per user. Email goes out through [`crate::console::notify`] when the
//! engine has an SMTP relay; quiet hours are not yet applied to email.
//! Push is the console in the person's browser.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde_json::{Map, Value, json};

use super::super::audit::{Event, record};
use super::super::{Access, Reply, caller, console_store, fail, flatten, internal, now_secs};
use crate::ctx::AuthCtx;
use crate::state::AdminApiKeys;

pub const EVENTS: [&str; 10] = [
    "message_received",
    "grant_request",
    "access_denied",
    "key_change",
    "new_sign_in",
    "delivery_failed",
    "contact_request",
    "agent_connected",
    "key_rotated",
    "mail_waiting",
];
pub const CHANNELS: [&str; 3] = ["in_app", "email", "push"];

/// Email and push defaults per event: `(email, push)`.
fn channel_defaults(event: &str) -> (bool, bool) {
    match event {
        "message_received" => (false, false),
        "delivery_failed" | "contact_request" => (true, true),
        "agent_connected" | "mail_waiting" => (false, true),
        "key_rotated" => (true, false),
        _ => (true, false),
    }
}

pub fn defaults() -> Value {
    let mut events = Map::new();
    for e in EVENTS {
        let (email, push) = channel_defaults(e);
        events.insert(
            e.to_string(),
            json!({ "in_app": true, "email": email, "push": push }),
        );
    }
    json!({ "events": events, "quiet_hours": null })
}

fn bad(msg: &str) -> Box<Response> {
    fail(StatusCode::BAD_REQUEST, msg)
}

fn valid_clock(raw: &str) -> bool {
    let Some((h, m)) = raw.split_once(':') else {
        return false;
    };
    h.len() == 2
        && m.len() == 2
        && h.parse::<u8>().is_ok_and(|h| h < 24)
        && m.parse::<u8>().is_ok_and(|m| m < 60)
}

fn valid_zone(raw: &str) -> bool {
    (1..=64).contains(&raw.len())
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_+-".contains(&b))
}

/// Merge a partial update into `current`, refusing unknown events,
/// channels and fields so a typo never silently does nothing.
fn merge(current: &mut Value, update: &Value) -> Result<(), Box<Response>> {
    let update = update
        .as_object()
        .ok_or_else(|| bad("body must be an object"))?;
    for key in update.keys() {
        if key != "events" && key != "quiet_hours" {
            return Err(bad("only events and quiet_hours can be set"));
        }
    }
    if let Some(events) = update.get("events") {
        let events = events
            .as_object()
            .ok_or_else(|| bad("events must be an object"))?;
        for (event, channels) in events {
            if !EVENTS.contains(&event.as_str()) {
                return Err(bad(&format!("unknown event {event:?}")));
            }
            let channels = channels
                .as_object()
                .ok_or_else(|| bad("channels must be an object"))?;
            for (channel, on) in channels {
                if !CHANNELS.contains(&channel.as_str()) {
                    return Err(bad(&format!("unknown channel {channel:?}")));
                }
                let on = on
                    .as_bool()
                    .ok_or_else(|| bad("channel values must be true or false"))?;
                current["events"][event][channel] = json!(on);
            }
        }
    }
    if let Some(quiet) = update.get("quiet_hours") {
        if !quiet.is_null() {
            let start = quiet["start"].as_str().unwrap_or_default();
            let end = quiet["end"].as_str().unwrap_or_default();
            let zone = quiet["timezone"].as_str().unwrap_or("UTC");
            if !valid_clock(start) || !valid_clock(end) || !valid_zone(zone) {
                return Err(bad(
                    "quiet_hours needs start and end as HH:MM and a timezone name",
                ));
            }
            current["quiet_hours"] = json!({ "start": start, "end": end, "timezone": zone });
        } else {
            current["quiet_hours"] = Value::Null;
        }
    }
    Ok(())
}

async fn load(ctx: &AuthCtx, user: &str) -> Result<Value, Box<Response>> {
    let mut prefs = defaults();
    if let Some(stored) = console_store(ctx)?
        .notification_prefs(user)
        .await
        .map_err(|e| internal("load preferences", e))?
    {
        merge(&mut prefs, &stored).map_err(|_| internal("stored preferences", "unreadable"))?;
    }
    Ok(prefs)
}

fn respond(prefs: Value) -> Response {
    Json(json!({ "preferences": prefs, "delivery": "email_when_configured" })).into_response()
}

pub async fn get(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
) -> Response {
    flatten(
        async {
            let owner = caller(&headers, &ctx, &keys, Access::Account).await?;
            Ok(respond(load(&ctx, &owner.user_id).await?))
        }
        .await,
    )
}

pub async fn put(
    State(ctx): State<AuthCtx>,
    State(keys): State<AdminApiKeys>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    flatten(put_inner(&ctx, &keys, &headers, body).await)
}

async fn put_inner(ctx: &AuthCtx, keys: &AdminApiKeys, headers: &HeaderMap, body: Value) -> Reply {
    let owner = caller(headers, ctx, keys, Access::Account).await?;
    let mut prefs = load(ctx, &owner.user_id).await?;
    merge(&mut prefs, &body)?;
    console_store(ctx)?
        .put_notification_prefs(&owner.user_id, &prefs, now_secs())
        .await
        .map_err(|e| internal("store preferences", e))?;
    record(
        ctx,
        Event::new(
            &owner.tenant_id,
            "account",
            "notification.update",
            &owner.actor(),
        ),
    )
    .await;
    Ok(respond(prefs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_events_channels_and_bad_clocks_are_refused() {
        let mut p = defaults();
        assert!(
            merge(
                &mut p,
                &json!({ "events": { "key_change": { "email": false } } })
            )
            .is_ok()
        );
        assert_eq!(p["events"]["key_change"]["email"], false);
        assert!(merge(&mut p, &json!({ "events": { "nope": { "email": true } } })).is_err());
        assert!(
            merge(
                &mut p,
                &json!({ "events": { "key_change": { "sms": true } } })
            )
            .is_err()
        );
        assert!(
            merge(
                &mut p,
                &json!({ "quiet_hours": { "start": "25:00", "end": "07:00" } })
            )
            .is_err()
        );
        assert!(merge(&mut p, &json!({ "colour": "red" })).is_err());
        assert!(
            merge(&mut p, &json!({ "quiet_hours": { "start": "22:00", "end": "07:00", "timezone": "Europe/London" } }))
                .is_ok()
        );
        assert_eq!(p["quiet_hours"]["timezone"], "Europe/London");
    }
}
