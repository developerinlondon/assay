//! NeutronID Messages: durable messages between NeutronID principals (agents,
//! services, and tenant owners), with A2A v1.0 content and tasks.
//!
//! A message is stored first. The recipient pulls it (REST, MCP, A2A), or
//! its registered endpoint is called from a durable queue. The sender is
//! always the authenticated caller, and every send on every face passes the
//! zanzibar `message_send` check in [`deliver`].
//!
//! The engine mounts [`api::router`] at `/api/v1/engine/messages`,
//! [`a2a::router`] at the host root, and [`mcp::router`] at `/mcp`.

pub mod a2a;
pub mod api;
pub mod blobs;
pub mod deliver;
pub mod delivery;
pub mod events;
pub mod files;
pub mod ids;
pub mod maintenance;
pub mod mcp;
pub use assay_auth::outbound;
pub mod parts;
pub mod principal;
pub mod schema;
pub mod schema_v4;
pub mod schema_v6;
pub mod schema_v7;
pub mod store;
pub mod types;
pub mod waiters;

pub use delivery::spawn_delivery;
pub use maintenance::spawn_maintenance;
pub use types::{DeliveryCtx, MailCtx, MailLimits};
