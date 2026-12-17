//! The object store behind the files tier: the trait, the S3 adapter, the
//! retry layer and the in-memory store tests use.

pub mod memory;
pub mod object_store;
pub mod retry;
pub mod s3;
pub(crate) mod xml;
