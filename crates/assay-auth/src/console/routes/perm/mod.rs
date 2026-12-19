//! Permissions console API: agents, per-action grants, the messaging
//! matrix and policy, and staged changes, mounted under `/permissions`.

pub mod actors;
pub mod agents;
pub mod audit_view;
pub mod changes;
pub mod grants;
pub mod matrix;
pub mod messaging_policy;
pub mod model;
pub mod reports;
mod svg;
