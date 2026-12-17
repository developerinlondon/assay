//! Shared types and storage traits used across assay crates.
//!
//! Consumers: `assay-workflow`, `assay-auth`, `assay-engine`.
//! Backend impls live in the domain crates behind Cargo features.

pub mod engine;
pub mod events;
pub mod store;
pub mod supervise;
pub mod types;

pub use store::WorkflowStore;
pub use types::*;
