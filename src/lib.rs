//! Shared library of the Mairie360 BFFs (actix-web).
//!
//! - one error envelope `{ "error": { "code", "message", "details" } }` ([`errors`], [`security::error_envelope`]),
//! - upstream calls on behalf of the caller and the error a failed call becomes ([`upstream`]),
//! - session tokens verified with Core's Ed25519 public key ([`session`]),
//! - feature flags: routes of a disabled feature answer 404 and its fields leave the answers ([`features`]),
//! - security headers, rate limiting, request logs, validation, dates, roles, caches, the global search.

pub mod auth;
pub mod cache;
pub mod check_apis;
pub mod concurrency;
pub mod config;
pub mod dates;
pub mod describe_error;
pub mod error_codes;
pub mod errors;
pub mod features;
pub mod global_search;
pub mod logger;
pub mod roles;
pub mod security;
pub mod session;
pub mod upstream;
pub mod validation;

pub use error_codes::{code_for_status, ErrorCode};
pub use errors::{ErrorDetail, ErrorResponse, HttpError, HttpResult};
pub use features::{FeatureFlags, RequireFeature};
pub use session::{Session, VerifiedSession};

/// Longest drain after SIGTERM before the process stops anyway, well under the 30 s Kubernetes grace period: give it
/// to actix's `HttpServer::shutdown_timeout`.
pub const SHUTDOWN_TIMEOUT_SECS: u64 = 10;
