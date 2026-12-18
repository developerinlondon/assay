//! Tenant console API, scoped to the caller's own tenant. Routes take the
//! owner's session; a few read and grant routes also take a personal access
//! token with the route's scope. The admin api-key names no tenant.

pub mod account;
pub mod audit_store;
pub mod chain;
pub mod devices;
pub mod governance;
pub mod jcs;
pub mod notify;
pub mod orgs;
mod perm_schema;
mod perm_sql;
pub mod perm_store;
pub mod routes;
pub mod schema;
pub(crate) mod schema_v22;
pub mod services;
pub mod signin;
mod sql;
pub mod store;
mod store_forward;
pub mod tenancy;
mod tenancy_sql;
pub mod tenancy_store;
pub mod vocabulary;

pub use perm_schema::{PG_DDL_PERM, SQLITE_DDL_PERM};
pub use perm_store::*;
#[cfg(feature = "backend-postgres")]
pub use sql::PostgresConsoleStore;
#[cfg(feature = "backend-sqlite")]
pub use sql::SqliteConsoleStore;
pub use store::*;
pub use tenancy_store::*;
