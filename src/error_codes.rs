//! Machine-readable error codes shared by every BFF. The HTTP status is the source of truth for the code.

use serde::{Deserialize, Serialize};

/// Code of the error envelope.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    BadRequest,
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    PayloadTooLarge,
    UnprocessableEntity,
    TooManyRequests,
    InternalError,
    BadGateway,
    ServiceUnavailable,
    GatewayTimeout,
}

/// Every code, in the order of the contract's enum.
pub const ERROR_CODES: [ErrorCode; 12] = [
    ErrorCode::BadRequest,
    ErrorCode::Unauthorized,
    ErrorCode::Forbidden,
    ErrorCode::NotFound,
    ErrorCode::Conflict,
    ErrorCode::PayloadTooLarge,
    ErrorCode::UnprocessableEntity,
    ErrorCode::TooManyRequests,
    ErrorCode::InternalError,
    ErrorCode::BadGateway,
    ErrorCode::ServiceUnavailable,
    ErrorCode::GatewayTimeout,
];

impl ErrorCode {
    /// The code as it is written in the envelope (`BAD_REQUEST`...).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BadRequest => "BAD_REQUEST",
            Self::Unauthorized => "UNAUTHORIZED",
            Self::Forbidden => "FORBIDDEN",
            Self::NotFound => "NOT_FOUND",
            Self::Conflict => "CONFLICT",
            Self::PayloadTooLarge => "PAYLOAD_TOO_LARGE",
            Self::UnprocessableEntity => "UNPROCESSABLE_ENTITY",
            Self::TooManyRequests => "TOO_MANY_REQUESTS",
            Self::InternalError => "INTERNAL_ERROR",
            Self::BadGateway => "BAD_GATEWAY",
            Self::ServiceUnavailable => "SERVICE_UNAVAILABLE",
            Self::GatewayTimeout => "GATEWAY_TIMEOUT",
        }
    }

    /// Generic, non-leaking message of the code.
    #[must_use]
    pub const fn default_message(self) -> &'static str {
        match self {
            Self::BadRequest => "Invalid request",
            Self::Unauthorized => "Authentication required",
            Self::Forbidden => "Access denied",
            Self::NotFound => "Resource not found",
            Self::Conflict => "Conflict with the current state of the resource",
            Self::PayloadTooLarge => "Request body too large",
            Self::UnprocessableEntity => "Unprocessable request",
            Self::TooManyRequests => "Too many requests",
            Self::InternalError => "Internal server error",
            Self::BadGateway => "Upstream service error",
            Self::ServiceUnavailable => "Service unavailable",
            Self::GatewayTimeout => "Upstream service timed out",
        }
    }
}

/// Code for an HTTP status; unlisted 4xx fall back to `BAD_REQUEST`, everything else to `INTERNAL_ERROR`.
#[must_use]
pub const fn code_for_status(status: u16) -> ErrorCode {
    match status {
        400 => ErrorCode::BadRequest,
        401 => ErrorCode::Unauthorized,
        403 => ErrorCode::Forbidden,
        404 => ErrorCode::NotFound,
        409 => ErrorCode::Conflict,
        413 => ErrorCode::PayloadTooLarge,
        422 => ErrorCode::UnprocessableEntity,
        429 => ErrorCode::TooManyRequests,
        500 => ErrorCode::InternalError,
        502 => ErrorCode::BadGateway,
        503 => ErrorCode::ServiceUnavailable,
        504 => ErrorCode::GatewayTimeout,
        402..=499 => ErrorCode::BadRequest,
        _ => ErrorCode::InternalError,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_listed_and_unlisted_statuses() {
        assert_eq!(code_for_status(404), ErrorCode::NotFound);
        assert_eq!(code_for_status(418), ErrorCode::BadRequest);
        assert_eq!(code_for_status(501), ErrorCode::InternalError);
        assert_eq!(code_for_status(200), ErrorCode::InternalError);
    }

    #[test]
    fn serializes_like_the_contract() {
        for code in ERROR_CODES {
            assert_eq!(serde_json::to_value(code).unwrap(), code.as_str());
            assert!(!code.default_message().is_empty());
        }
    }
}
