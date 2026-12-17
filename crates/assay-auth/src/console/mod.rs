//! Tenant console API, scoped to the caller's own tenant. Routes take the
//! owner's session; a few read and grant routes also take a personal access
//! token with the route's scope. The admin api-key names no tenant.

pub mod routes;
pub mod schema;
mod sql;
pub mod store;
pub mod tenancy;
mod tenancy_sql;
pub mod tenancy_store;
pub mod vocabulary;

#[cfg(feature = "backend-postgres")]
pub use sql::PostgresConsoleStore;
#[cfg(feature = "backend-sqlite")]
pub use sql::SqliteConsoleStore;
pub use store::*;
pub use tenancy_store::*;
