//! Dashboard — typed asset bundle + axum router composition.
//!
//! Three consoles are always compiled in: workflow,
//! auth, and engine-core. The engine binary mounts them all; runtime
//! visibility per console is gated by `engine.modules` rows.

pub mod assets;
pub mod auth_router;
pub mod ctx;
pub mod engine_router;
pub mod router;
pub mod vault_router;
pub mod whitelabel;

pub use auth_router::{
    console_router as auth_console_router, public_router as auth_public_router,
    public_router_at as auth_public_router_at, router as auth_router,
};
pub use ctx::DashboardCtx;
pub use engine_router::router as engine_router;
pub use router::router as workflow_router;
pub use vault_router::router as vault_router;
pub use whitelabel::{WHITELABEL, WhitelabelConfig};
