//! AWS Signature Version 4: header signing and query-string presigning.
//!
//! Bodies are never read: pass a streamed SHA-256 or `UNSIGNED-PAYLOAD`.
//! Malformed input is a [`SigV4Error`], never a panic. Secrets are
//! [`SecretKey`]s: `Debug` prints `[redacted]`, memory is zeroized on drop.

mod encode;
mod presign;
mod sign;
mod signer;

pub use crate::encode::{PathRules, encode_s3_key, uri_encode};
pub use crate::presign::{
    MAX_EXPIRES_SECS, PresignRequest, PresignedUrl, presign, redact_url, s3_path_style_url,
};
pub use crate::sign::{HeaderRequest, SignedHeaders, sign_headers};
pub use crate::signer::{Credentials, Payload, SecretKey, SigningParams, now_amz_date};

/// Why a request could not be signed.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum SigV4Error {
    #[error("invalid url: {0}")]
    InvalidUrl(&'static str),
    #[error("invalid percent-encoding")]
    InvalidPercentEncoding,
    #[error("amz date must be YYYYMMDDTHHMMSSZ")]
    InvalidDate,
    #[error("invalid {0}")]
    InvalidScope(&'static str),
    #[error("invalid header name")]
    InvalidHeaderName,
    #[error("invalid header value")]
    InvalidHeaderValue,
    #[error("header {0} is set by the signer")]
    ReservedHeader(String),
    #[error("query parameter {0} is set by the signer")]
    ReservedQueryParam(String),
    #[error("payload hash must be 64 lowercase hex characters")]
    InvalidPayloadHash,
    #[error("expiry must be between 1 and {max} seconds")]
    InvalidExpiry { max: u64 },
    #[error("invalid bucket name")]
    InvalidBucket,
    #[error("invalid object key")]
    InvalidKey,
}
