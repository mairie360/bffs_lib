//! The single error envelope of every BFF, `{ "error": { "code", "message", "details" } }`, and `HttpError`, the
//! error a handler returns to answer with a precise status.

use std::fmt;
use std::sync::Arc;

use actix_web::http::header::{self, HeaderValue};
use actix_web::http::StatusCode;
use actix_web::{HttpResponse, ResponseError};
use serde::{Deserialize, Serialize};

use crate::error_codes::{code_for_status, ErrorCode};
use crate::logger::current_request_id;

/// One problem inside an error, e.g. an invalid field. `path` is a dotted location such as `body.title`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorDetail {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub message: String,
}

impl ErrorDetail {
    /// A detail naming the field at `path`.
    pub fn at(path: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            path: Some(path.into()),
            message: message.into(),
        }
    }
}

/// Body of the envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
    pub details: Vec<ErrorDetail>,
}

/// The error envelope returned by every BFF.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: ErrorBody,
}

/// Builds an envelope.
#[must_use]
pub fn build_error_response(
    code: ErrorCode,
    message: impl Into<String>,
    details: Vec<ErrorDetail>,
) -> ErrorResponse {
    ErrorResponse {
        error: ErrorBody {
            code,
            message: message.into(),
            details,
        },
    }
}

/// An error a handler returns to answer with a precise status; its message is sent to the client as is.
///
/// Its `cause` is a *description* of the original error (see [`crate::describe_error`]), logged for 5xx answers,
/// never sent to the client and never holding a token or a body.
#[derive(Debug, Clone)]
pub struct HttpError {
    pub status: u16,
    pub code: ErrorCode,
    pub message: String,
    pub details: Vec<ErrorDetail>,
    pub cause: Option<Arc<str>>,
    /// Seconds the client should wait before retrying, sent as `Retry-After`.
    pub retry_after_seconds: Option<u64>,
}

impl HttpError {
    /// An error with the status's code and its generic message.
    #[must_use]
    pub fn new(status: u16) -> Self {
        let code = code_for_status(status);
        Self {
            status,
            code,
            message: code.default_message().to_owned(),
            details: Vec::new(),
            cause: None,
            retry_after_seconds: None,
        }
    }

    /// An error with the status's code and `message`.
    #[must_use]
    pub fn with_message(status: u16, message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::new(status)
        }
    }

    #[must_use]
    pub fn code(mut self, code: ErrorCode) -> Self {
        self.code = code;
        self
    }

    #[must_use]
    pub fn details(mut self, details: Vec<ErrorDetail>) -> Self {
        self.details = details;
        self
    }

    #[must_use]
    pub fn cause(mut self, cause: impl Into<String>) -> Self {
        self.cause = Some(Arc::from(cause.into()));
        self
    }

    #[must_use]
    pub const fn retry_after(mut self, seconds: u64) -> Self {
        self.retry_after_seconds = Some(seconds);
        self
    }

    /// 400 `Invalid request`.
    #[must_use]
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::with_message(400, message)
    }

    /// 403 with `message`.
    #[must_use]
    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::with_message(403, message)
    }

    /// 404 with `message`.
    #[must_use]
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::with_message(404, message)
    }

    /// The envelope of this error.
    #[must_use]
    pub fn body(&self) -> ErrorResponse {
        build_error_response(self.code, self.message.clone(), self.details.clone())
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "HttpError {} {}: {}",
            self.status,
            self.code.as_str(),
            crate::describe_error::mask_values(&self.message)
        )?;
        if let Some(cause) = &self.cause {
            write!(f, "\n  caused by {cause}")?;
        }
        Ok(())
    }
}

impl std::error::Error for HttpError {}

impl ResponseError for HttpError {
    fn status_code(&self) -> StatusCode {
        StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
    }

    fn error_response(&self) -> HttpResponse {
        if self.status >= 500 {
            tracing::error!(request_id = current_request_id().as_deref(), status = self.status, error = %self, "request failed");
        }
        let mut response = HttpResponse::build(self.status_code());
        if let Some(seconds) = self.retry_after_seconds {
            response.insert_header((header::RETRY_AFTER, HeaderValue::from(seconds)));
        }
        response.json(self.body())
    }
}

/// Message of the answer of an unknown route.
pub const ROUTE_NOT_FOUND_MESSAGE: &str = "Route not found";

/// The answer of an unknown route: 404 `Route not found` in the envelope. Also the answer of a route whose feature
/// is disabled ([`crate::features::RequireFeature`]), so that both look the same.
#[must_use]
pub fn not_found_response() -> HttpResponse {
    HttpResponse::NotFound().json(build_error_response(
        ErrorCode::NotFound,
        ROUTE_NOT_FOUND_MESSAGE,
        Vec::new(),
    ))
}

/// Answer of an unknown route: 404 `Route not found` in the envelope. Mount it as the app's `default_service`.
pub async fn not_found_handler() -> HttpResponse {
    not_found_response()
}

/// Result of a BFF handler.
pub type HttpResult<T> = Result<T, HttpError>;

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::body::to_bytes;

    #[actix_rt::test]
    async fn answers_the_envelope_with_retry_after() {
        let error = HttpError::new(429).retry_after(3);
        let response = error.error_response();
        assert_eq!(response.status(), 429);
        assert_eq!(response.headers().get("retry-after").unwrap(), "3");
        let body = to_bytes(response.into_body()).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"error": {"code": "TOO_MANY_REQUESTS", "message": "Too many requests", "details": []}})
        );
    }

    #[actix_rt::test]
    async fn keeps_details_and_hides_the_cause() {
        let error = HttpError::new(502).cause("ConnectError GET /api/v1/x");
        let body = to_bytes(error.error_response().into_body()).await.unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(!text.contains("ConnectError"));
        let detailed = HttpError::bad_request("Validation failed")
            .details(vec![ErrorDetail::at("body.title", "Required")]);
        let json = serde_json::to_value(detailed.body()).unwrap();
        assert_eq!(json["error"]["details"][0]["path"], "body.title");
        assert!(format!("{error}").contains("caused by ConnectError"));
    }

    #[actix_rt::test]
    async fn unknown_route_is_a_json_404() {
        let response = not_found_handler().await;
        assert_eq!(response.status(), 404);
        let body = to_bytes(response.into_body()).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["error"]["message"], "Route not found");
        let detail = ErrorDetail {
            path: None,
            message: "x".into(),
        };
        assert_eq!(
            serde_json::to_value(detail).unwrap(),
            serde_json::json!({"message": "x"})
        );
    }
}
