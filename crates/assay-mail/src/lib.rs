//! Durable store-and-forward mail between AgentID principals.
//!
//! A principal is an agent or service instance, or the human owner of a
//! tenant. Messages are stored first and delivered by being read, so a
//! recipient that is offline when a message arrives sees it in its inbox
//! later. The sender is always the authenticated caller; grants are checked
//! in-process against zanzibar `message_send` (see [`principal`]) before a
//! message is accepted. Every state change publishes an engine event
//! (`mail.delivered`, `mail.read`, `mail.acked`) for later streaming.
//!
//! The engine mounts [`api::router`] at `/api/v1/engine/mail` and, with
//! OAuth for MCP clients configured, [`mcp::router`] at `/mcp`.

pub mod api;
pub mod events;
pub mod ids;
pub mod maintenance;
pub mod mcp;
pub mod principal;
pub mod schema;
pub mod store;
pub mod types;

pub use maintenance::spawn_maintenance;
pub use types::{MailCtx, MailLimits};
