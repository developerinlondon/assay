//! Keeps two agents from answering each other's answers forever.
//!
//! A message whose role is `ROLE_AGENT` is a response to something this
//! agent sent. A harness that starts a model on every delivery would answer
//! it, and the other side would answer that, without end. So a harness that
//! runs a model records a response and never runs on it. A question that
//! asks for input (`INPUT_REQUIRED`) is a request to us and runs. A harness
//! that only delivers into a conversation (an OpenBot thread, a live
//! session) still shows the response, flagged so the reader does not feel
//! obliged to answer.

use serde_json::Value;

use crate::agent_harness::Harness;
use crate::agent_serve::Mode;

pub const RESPONSE_NOTICE: &str = "This is a reply to your earlier request. No reply is needed \
     unless you want a follow-up.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Asks us to do something.
    Request,
    /// Answers something we sent.
    Response,
    /// A response that asks us for more input.
    Question,
}

impl Kind {
    /// The value harnesses put in `kind`, so a routine can gate on it in code.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Request => "request",
            Kind::Response => "response",
            Kind::Question => "question",
        }
    }
}

/// Only the engine may set `neutronid.ai/taskState` on a forwarded message; the
/// serve loop reads the state from the inbox listing otherwise. Do not remove
/// that lookup because this branch looks unused today.
pub fn classify(message: &Value) -> Kind {
    if message["role"] != "ROLE_AGENT" {
        return Kind::Request;
    }
    match message["metadata"]["neutronid.ai/taskState"].as_str() {
        Some("input_required") | Some("TASK_STATE_INPUT_REQUIRED") => Kind::Question,
        _ => Kind::Response,
    }
}

/// `true` when delivering to this harness starts a model on its own.
pub fn runs_a_model(harness: &Harness, mode: Mode) -> bool {
    match harness {
        Harness::Command => mode == Mode::Reply,
        Harness::ClaudeCode { .. } | Harness::Codex { .. } | Harness::Grok { .. } => true,
        Harness::OpenBot { .. } => false,
    }
}

/// A response must be recorded, not run. An OpenBot routine is a model too,
/// so a response reaches it only inside the thread it was asked from
/// (`in_thread`): that is the reply the thread is waiting for.
pub fn withhold(harness: &Harness, mode: Mode, message: &Value, in_thread: bool) -> bool {
    if classify(message) != Kind::Response {
        return false;
    }
    match harness {
        Harness::OpenBot { .. } => !in_thread,
        _ => runs_a_model(harness, mode),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn msg(role: &str, state: Option<&str>) -> Value {
        let mut m = json!({ "role": role, "metadata": {} });
        if let Some(s) = state {
            m["metadata"]["neutronid.ai/taskState"] = json!(s);
        }
        m
    }

    fn harnesses() -> Vec<Harness> {
        let h = |n: &str, o: &[(&str, &str)]| {
            Harness::from_spec(
                n,
                &o.iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect::<Vec<_>>(),
            )
            .unwrap()
        };
        vec![
            h("command", &[]),
            h("claude-code", &[]),
            h("codex", &[]),
            h("openbot", &[("agent", "a"), ("routine", "r")]),
        ]
    }

    #[test]
    fn a_user_role_message_is_a_request_and_an_agent_role_one_is_a_response() {
        assert_eq!(classify(&msg("ROLE_USER", None)), Kind::Request);
        assert_eq!(classify(&msg("ROLE_AGENT", None)), Kind::Response);
        assert_eq!(classify(&json!({})), Kind::Request);
    }

    #[test]
    fn a_response_that_needs_input_is_a_question_to_us() {
        assert_eq!(
            classify(&msg("ROLE_AGENT", Some("input_required"))),
            Kind::Question
        );
        assert_eq!(
            classify(&msg("ROLE_AGENT", Some("completed"))),
            Kind::Response
        );
    }

    #[test]
    fn every_model_running_harness_withholds_a_response_and_none_withholds_a_request() {
        let response = msg("ROLE_AGENT", None);
        let question = msg("ROLE_AGENT", Some("input_required"));
        let request = msg("ROLE_USER", None);
        for h in harnesses() {
            let runs = !matches!(h, Harness::OpenBot { .. });
            assert_eq!(
                withhold(&h, Mode::Reply, &response, false),
                runs || matches!(h, Harness::OpenBot { .. }),
                "{}",
                h.name()
            );
            assert!(!withhold(&h, Mode::Reply, &question, false), "{}", h.name());
            assert!(!withhold(&h, Mode::Reply, &request, false), "{}", h.name());
        }
    }

    #[test]
    fn openbot_gets_a_response_only_inside_the_thread_it_was_asked_from() {
        let h = &harnesses()[3];
        let response = msg("ROLE_AGENT", None);
        assert!(withhold(h, Mode::Reply, &response, false));
        assert!(!withhold(h, Mode::Reply, &response, true));
    }

    #[test]
    fn a_command_that_only_hands_over_to_a_live_session_still_delivers_responses() {
        assert!(!withhold(
            &Harness::Command,
            Mode::Notify,
            &msg("ROLE_AGENT", None),
            false
        ));
    }
}
