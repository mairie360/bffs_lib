//! Calls to the upstream APIs and the error a failed call becomes.
//!
//! - no answer (network error, timeout) -> 502 `The <SERVICE> service is unavailable.`
//! - an answer the BFF could not read -> 502 `The <SERVICE> answer is invalid.`
//! - a 429 -> 429 with the upstream `Retry-After`, declared or not
//! - a 4xx the route declares -> same status, generic message
//! - anything else -> 502, so the BFF never answers a status its contract does not declare
//!
//! The upstream message and body are never forwarded; the error keeps a masked description for the logs.

use std::fmt;
use std::future::Future;
use std::sync::LazyLock;
use std::time::Duration;

use actix_web::http::header::HeaderMap;
use reqwest::header::{HeaderMap as ReqwestHeaders, HeaderName, HeaderValue};
use reqwest::{Client, Method, RequestBuilder, Response};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::auth::authorization;
use crate::config::base_url;
use crate::describe_error::{describe_error, mask_message};
use crate::errors::HttpError;

/// Default timeout of an upstream call.
pub const UPSTREAM_TIMEOUT_MS: u64 = 10_000;

static CLIENT: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .pool_idle_timeout(Duration::from_secs(30))
        .build()
        .expect("HTTP client")
});

/// The shared HTTP client of the upstream calls.
#[must_use]
pub fn http_client() -> &'static Client {
    &CLIENT
}

/// A failed upstream call.
#[derive(Debug)]
pub enum UpstreamError {
    /// Refused before any call (no session: 401, service not configured: 503).
    Http(HttpError),
    /// No answer: connection refused, DNS, timeout.
    Unanswered { call: String, reason: String },
    /// An answer with an error status. `body` stays inside the BFF (never forwarded).
    Status {
        call: String,
        status: u16,
        retry_after: Option<String>,
        body: Vec<u8>,
    },
    /// An answer the BFF could not read (not JSON, out of contract).
    Invalid { call: String, reason: String },
}

impl fmt::Display for UpstreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http(error) => write!(f, "{error}"),
            Self::Unanswered { call, reason } => {
                write!(f, "UpstreamError {call}: {}", mask_message(reason))
            }
            Self::Status { call, status, .. } => write!(f, "UpstreamError {status} {call}"),
            Self::Invalid { call, reason } => write!(
                f,
                "UpstreamError {call}: invalid answer: {}",
                mask_message(reason)
            ),
        }
    }
}

impl std::error::Error for UpstreamError {}

impl From<HttpError> for UpstreamError {
    fn from(error: HttpError) -> Self {
        Self::Http(error)
    }
}

impl UpstreamError {
    /// The HTTP error status of the answer, when there was one.
    #[must_use]
    pub const fn status(&self) -> Option<u16> {
        match self {
            Self::Status { status, .. } if *status >= 400 && *status < 600 => Some(*status),
            _ => None,
        }
    }

    /// The body of an error answer, for decisions inside the BFF only.
    #[must_use]
    pub fn body(&self) -> Option<&[u8]> {
        match self {
            Self::Status { body, .. } => Some(body),
            _ => None,
        }
    }

    /// The error body parsed as JSON, for decisions inside the BFF only.
    #[must_use]
    pub fn json_body(&self) -> Option<serde_json::Value> {
        self.body()
            .and_then(|body| serde_json::from_slice(body).ok())
    }

    /// `Retry-After` of a 429, in whole seconds (delay-seconds or HTTP date).
    #[must_use]
    pub fn retry_after_seconds(&self) -> Option<u64> {
        let Self::Status {
            retry_after: Some(raw),
            ..
        } = self
        else {
            return None;
        };
        parse_retry_after(raw, chrono::Utc::now())
    }
}

/// `Retry-After` in whole seconds (rounded up, at least 0): delay-seconds or an HTTP date.
#[must_use]
pub fn parse_retry_after(raw: &str, now: chrono::DateTime<chrono::Utc>) -> Option<u64> {
    let value = raw.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse().ok();
    }
    let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    let millis = (date.with_timezone(&chrono::Utc) - now)
        .num_milliseconds()
        .max(0);
    u64::try_from((millis + 999) / 1000).ok()
}

/// The `HttpError` a failed call becomes (see the module documentation).
#[must_use]
pub fn map_upstream_error(error: &UpstreamError, declared: &[u16]) -> HttpError {
    if let UpstreamError::Http(error) = error {
        return error.clone();
    }
    let cause = describe_error(error);
    match error.status() {
        Some(429) => HttpError::new(429)
            .retry_after(error.retry_after_seconds().unwrap_or(1))
            .cause(cause),
        Some(status) if (400..500).contains(&status) && declared.contains(&status) => {
            HttpError::new(status).cause(cause)
        }
        _ => HttpError::new(502).cause(cause),
    }
}

/// [`map_upstream_error`] with a message naming the service for an unanswered or unreadable call.
#[must_use]
pub fn upstream_error(service: &str, error: &UpstreamError, declared: &[u16]) -> HttpError {
    match error {
        UpstreamError::Unanswered { .. } => {
            HttpError::with_message(502, format!("The {service} service is unavailable."))
                .cause(describe_error(error))
        }
        UpstreamError::Invalid { .. } => {
            HttpError::with_message(502, format!("The {service} answer is invalid."))
                .cause(describe_error(error))
        }
        _ => map_upstream_error(error, declared),
    }
}

/// Retries of an upstream call.
#[derive(Debug, Clone, Copy)]
pub struct RetryOptions {
    /// Extra attempts after the first one.
    pub retries: u32,
    /// Delay before each extra attempt.
    pub delay_ms: u64,
    /// Longest `Retry-After` of a 429 worth waiting for; a longer one is answered at once.
    pub max_retry_after_ms: u64,
}

impl Default for RetryOptions {
    fn default() -> Self {
        Self {
            retries: 1,
            delay_ms: 200,
            max_retry_after_ms: 2000,
        }
    }
}

fn rate_limit_delay(error: &UpstreamError, options: RetryOptions) -> Option<u64> {
    let retry_after_ms = error
        .retry_after_seconds()
        .unwrap_or(0)
        .saturating_mul(1000);
    (retry_after_ms <= options.max_retry_after_ms).then(|| options.delay_ms.max(retry_after_ms))
}

fn transient_or_rate_limited(error: &UpstreamError, options: RetryOptions) -> Option<u64> {
    match (error, error.status()) {
        (UpstreamError::Http(_), _) => None,
        (_, Some(429)) => rate_limit_delay(error, options),
        (UpstreamError::Unanswered { .. }, _) | (_, Some(502..=504)) => Some(options.delay_ms),
        _ => None,
    }
}

fn rate_limited_only(error: &UpstreamError, options: RetryOptions) -> Option<u64> {
    (error.status() == Some(429))
        .then(|| rate_limit_delay(error, options))
        .flatten()
}

async fn retrying<T, F, Fut>(
    mut call: F,
    policy: fn(&UpstreamError, RetryOptions) -> Option<u64>,
    options: RetryOptions,
) -> Result<T, UpstreamError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, UpstreamError>>,
{
    let mut attempt = 0;
    loop {
        match call().await {
            Ok(value) => return Ok(value),
            Err(error) => {
                let delay = if attempt < options.retries {
                    policy(&error, options)
                } else {
                    None
                };
                let Some(delay) = delay else {
                    return Err(error);
                };
                tokio::time::sleep(Duration::from_millis(delay)).await;
                attempt += 1;
            }
        }
    }
}

/// Runs `call` again on a transient failure (no answer, 502, 503, 504) or a 429. **Idempotent calls only.**
///
/// # Errors
/// The last failure.
pub async fn with_retry<T, F, Fut>(call: F, options: RetryOptions) -> Result<T, UpstreamError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, UpstreamError>>,
{
    retrying(call, transient_or_rate_limited, options).await
}

/// Runs `call` again on a 429 only, after its `Retry-After`: safe for any method.
///
/// # Errors
/// The last failure.
pub async fn with_rate_limit_retry<T, F, Fut>(
    call: F,
    options: RetryOptions,
) -> Result<T, UpstreamError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, UpstreamError>>,
{
    retrying(call, rate_limited_only, options).await
}

/// Options of [`call_upstream`].
#[derive(Debug, Clone, Copy, Default)]
pub struct CallOptions<'a> {
    /// Upstream 4xx the route declares and relays as is.
    pub declared: &'a [u16],
    /// Retry transient failures and 429 (idempotent calls only).
    pub retry: Option<RetryOptions>,
    /// Retry a 429 only (any method); ignored when `retry` is set.
    pub retry_rate_limited: Option<RetryOptions>,
}

impl<'a> CallOptions<'a> {
    #[must_use]
    pub const fn declared(declared: &'a [u16]) -> Self {
        Self {
            declared,
            retry: None,
            retry_rate_limited: None,
        }
    }

    #[must_use]
    pub fn with_retry(mut self) -> Self {
        self.retry = Some(RetryOptions::default());
        self
    }

    #[must_use]
    pub fn with_rate_limit_retry(mut self) -> Self {
        self.retry_rate_limited = Some(RetryOptions::default());
        self
    }
}

/// Runs an upstream call and turns any failure into the `HttpError` to answer (see [`upstream_error`]).
///
/// # Errors
/// The mapped failure.
pub async fn call_upstream<T, F, Fut>(
    service: &str,
    options: CallOptions<'_>,
    call: F,
) -> Result<T, HttpError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, UpstreamError>>,
{
    let result = match (options.retry, options.retry_rate_limited) {
        (Some(retry), _) => with_retry(call, retry).await,
        (None, Some(retry)) => with_rate_limit_retry(call, retry).await,
        (None, None) => {
            let mut call = call;
            call().await
        }
    };
    result.map_err(|error| upstream_error(service, &error, options.declared))
}

/// Where and how to call one upstream service.
#[derive(Debug, Clone)]
pub struct Upstream {
    service: String,
    authorization: Option<String>,
    timeout: Duration,
    extra_headers: Vec<(String, String)>,
}

/// A call to `service` on behalf of the caller: the Bearer token is checked first (401), then the address (503).
///
/// # Errors
/// 401 without a Bearer token, 503 when the service is not configured.
pub fn as_caller(service: &str, headers: &HeaderMap) -> Result<Upstream, HttpError> {
    let authorization = authorization(headers)?;
    base_url(service)?;
    Ok(Upstream {
        service: service.to_owned(),
        authorization: Some(authorization),
        timeout: Duration::from_millis(UPSTREAM_TIMEOUT_MS),
        extra_headers: Vec::new(),
    })
}

/// A call to `service` with an `Authorization` header value already checked (a verified session).
#[must_use]
pub fn with_authorization(service: &str, authorization: impl Into<String>) -> Upstream {
    Upstream {
        service: service.to_owned(),
        authorization: Some(authorization.into()),
        timeout: Duration::from_millis(UPSTREAM_TIMEOUT_MS),
        extra_headers: Vec::new(),
    }
}

/// A call to `service` without a session (availability probes).
#[must_use]
pub fn without_session(service: &str) -> Upstream {
    Upstream {
        service: service.to_owned(),
        authorization: None,
        timeout: Duration::from_millis(UPSTREAM_TIMEOUT_MS),
        extra_headers: Vec::new(),
    }
}

impl Upstream {
    /// Name of the service (`CORE_API`...).
    #[must_use]
    pub fn service(&self) -> &str {
        &self.service
    }

    /// The `Authorization` header sent, if any.
    #[must_use]
    pub fn authorization(&self) -> Option<&str> {
        self.authorization.as_deref()
    }

    #[must_use]
    pub const fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// A header added to every call.
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    /// A call of `method` on `path` (starting with `/`), the base URL read now.
    #[must_use]
    pub fn request(&self, method: Method, path: &str) -> UpstreamCall {
        let label = format!("{method} {}", path.split(['?', '#']).next().unwrap_or(path));
        let builder = base_url(&self.service).map(|base| {
            let mut builder = http_client()
                .request(method, format!("{base}{path}"))
                .timeout(self.timeout);
            if let Some(authorization) = &self.authorization {
                builder = builder.header(reqwest::header::AUTHORIZATION, authorization);
            }
            for (name, value) in &self.extra_headers {
                builder = builder.header(name, value);
            }
            builder
        });
        UpstreamCall { builder, label }
    }

    #[must_use]
    pub fn get(&self, path: &str) -> UpstreamCall {
        self.request(Method::GET, path)
    }

    #[must_use]
    pub fn post(&self, path: &str) -> UpstreamCall {
        self.request(Method::POST, path)
    }

    #[must_use]
    pub fn put(&self, path: &str) -> UpstreamCall {
        self.request(Method::PUT, path)
    }

    #[must_use]
    pub fn patch(&self, path: &str) -> UpstreamCall {
        self.request(Method::PATCH, path)
    }

    #[must_use]
    pub fn delete(&self, path: &str) -> UpstreamCall {
        self.request(Method::DELETE, path)
    }
}

/// One upstream request being built.
#[derive(Debug)]
pub struct UpstreamCall {
    builder: Result<RequestBuilder, HttpError>,
    label: String,
}

/// A successful answer read whole.
#[derive(Debug, Clone)]
pub struct UpstreamBytes {
    pub status: u16,
    pub headers: ReqwestHeaders,
    pub body: Vec<u8>,
}

impl UpstreamCall {
    fn map(mut self, apply: impl FnOnce(RequestBuilder) -> RequestBuilder) -> Self {
        self.builder = self.builder.map(apply);
        self
    }

    /// Query string parameters.
    #[must_use]
    pub fn query<T: Serialize + ?Sized>(self, query: &T) -> Self {
        self.map(|builder| builder.query(query))
    }

    /// A JSON body.
    #[must_use]
    pub fn json<T: Serialize + ?Sized>(self, body: &T) -> Self {
        self.map(|builder| builder.json(body))
    }

    /// A raw body.
    #[must_use]
    pub fn body(self, body: impl Into<reqwest::Body>) -> Self {
        self.map(|builder| builder.body(body))
    }

    /// A header of this call.
    #[must_use]
    pub fn header(self, name: &str, value: &str) -> Self {
        let pair = HeaderName::from_bytes(name.as_bytes())
            .ok()
            .zip(HeaderValue::from_str(value).ok());
        self.map(|builder| match pair {
            Some((name, value)) => builder.header(name, value),
            None => builder,
        })
    }

    /// A timeout for this call only.
    #[must_use]
    pub fn timeout(self, timeout: Duration) -> Self {
        self.map(|builder| builder.timeout(timeout))
    }

    /// Sends the call; an error status is an `UpstreamError::Status`.
    ///
    /// # Errors
    /// See [`UpstreamError`].
    pub async fn send(self) -> Result<Response, UpstreamError> {
        let builder = self.builder?;
        let response = builder
            .send()
            .await
            .map_err(|error| UpstreamError::Unanswered {
                call: self.label.clone(),
                reason: error_chain(&error),
            })?;
        let status = response.status().as_u16();
        if status >= 400 {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let body = response
                .bytes()
                .await
                .map(|bytes| bytes.to_vec())
                .unwrap_or_default();
            return Err(UpstreamError::Status {
                call: self.label,
                status,
                retry_after,
                body,
            });
        }
        Ok(response)
    }

    /// Sends the call and reads a JSON answer.
    ///
    /// # Errors
    /// See [`UpstreamError`]; an unreadable body is `Invalid`.
    pub async fn send_json<T: DeserializeOwned>(self) -> Result<T, UpstreamError> {
        let label = self.label.clone();
        let response = self.send().await?;
        let bytes = response
            .bytes()
            .await
            .map_err(|error| UpstreamError::Unanswered {
                call: label.clone(),
                reason: error_chain(&error),
            })?;
        serde_json::from_slice(&bytes).map_err(|error| UpstreamError::Invalid {
            call: label,
            reason: format!(
                "{} at line {} column {}",
                classify(&error),
                error.line(),
                error.column()
            ),
        })
    }

    /// Sends the call and ignores the body of the answer.
    ///
    /// # Errors
    /// See [`UpstreamError`].
    pub async fn send_empty(self) -> Result<(), UpstreamError> {
        self.send().await.map(drop)
    }

    /// Sends the call and reads the answer whole (files, PDF...).
    ///
    /// # Errors
    /// See [`UpstreamError`].
    pub async fn send_bytes(self) -> Result<UpstreamBytes, UpstreamError> {
        let label = self.label.clone();
        let response = self.send().await?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let body = response
            .bytes()
            .await
            .map_err(|error| UpstreamError::Unanswered {
                call: label,
                reason: error_chain(&error),
            })?;
        Ok(UpstreamBytes {
            status,
            headers,
            body: body.to_vec(),
        })
    }
}

/// Kind of a JSON error without the value it quotes.
fn classify(error: &serde_json::Error) -> &'static str {
    match error.classify() {
        serde_json::error::Category::Io => "I/O error",
        serde_json::error::Category::Syntax => "not JSON",
        serde_json::error::Category::Data => "out of contract",
        serde_json::error::Category::Eof => "truncated JSON",
    }
}

fn error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut parts = vec![error.to_string()];
    let mut source = error.source();
    while let Some(current) = source {
        parts.push(current.to_string());
        source = current.source();
    }
    parts.join(": ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn status(code: u16, retry_after: Option<&str>) -> UpstreamError {
        UpstreamError::Status {
            call: "GET /x".into(),
            status: code,
            retry_after: retry_after.map(str::to_owned),
            body: Vec::new(),
        }
    }

    #[test]
    fn maps_statuses() {
        assert_eq!(map_upstream_error(&status(404, None), &[404]).status, 404);
        assert_eq!(map_upstream_error(&status(404, None), &[]).status, 502);
        assert_eq!(map_upstream_error(&status(500, None), &[500]).status, 502);
        let limited = map_upstream_error(&status(429, Some("7")), &[]);
        assert_eq!(
            (limited.status, limited.retry_after_seconds),
            (429, Some(7))
        );
        assert_eq!(
            map_upstream_error(&status(429, None), &[]).retry_after_seconds,
            Some(1)
        );
        let unanswered = UpstreamError::Unanswered {
            call: "GET /x".into(),
            reason: "refused".into(),
        };
        assert_eq!(
            upstream_error("CORE_API", &unanswered, &[]).message,
            "The CORE_API service is unavailable."
        );
        let invalid = UpstreamError::Invalid {
            call: "GET /x".into(),
            reason: "not JSON".into(),
        };
        assert_eq!(
            upstream_error("CORE_API", &invalid, &[]).message,
            "The CORE_API answer is invalid."
        );
        assert_eq!(
            upstream_error("CORE_API", &UpstreamError::Http(HttpError::new(401)), &[]).status,
            401
        );
    }

    #[test]
    fn parses_retry_after() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(parse_retry_after("12", now), Some(12));
        assert_eq!(
            parse_retry_after("Thu, 01 Jan 2026 00:00:05 GMT", now),
            Some(5)
        );
        assert_eq!(
            parse_retry_after("Wed, 31 Dec 2025 00:00:05 GMT", now),
            Some(0)
        );
        assert_eq!(parse_retry_after("soon", now), None);
    }

    #[actix_rt::test]
    async fn retries_transient_failures_only() {
        let options = RetryOptions {
            retries: 2,
            delay_ms: 1,
            max_retry_after_ms: 10,
        };
        let mut attempts = 0;
        let result: Result<u8, _> = with_retry(
            || {
                attempts += 1;
                let attempt = attempts;
                async move {
                    if attempt < 3 {
                        Err(status(503, None))
                    } else {
                        Ok(1)
                    }
                }
            },
            options,
        )
        .await;
        assert_eq!((result.unwrap(), attempts), (1, 3));

        let mut attempts = 0;
        let result: Result<u8, _> = with_rate_limit_retry(
            || {
                attempts += 1;
                async { Err(status(503, None)) }
            },
            options,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(attempts, 1);

        let mut attempts = 0;
        let result: Result<u8, _> = with_rate_limit_retry(
            || {
                attempts += 1;
                async { Err(status(429, Some("60"))) }
            },
            options,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            attempts, 1,
            "a Retry-After beyond the limit is answered at once"
        );
    }

    #[actix_rt::test]
    #[serial]
    async fn calls_an_upstream_on_behalf_of_the_caller() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/me"))
            .and(header("authorization", "Bearer abc"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 2})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/missing"))
            .respond_with(ResponseTemplate::new(404).set_body_string("secret detail"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v1/text"))
            .respond_with(ResponseTemplate::new(200).set_body_string("nope"))
            .mount(&server)
            .await;
        std::env::set_var("TEST_API_URL", server.uri());
        let mut headers = HeaderMap::new();
        headers.insert(
            actix_web::http::header::AUTHORIZATION,
            "Bearer abc".parse().unwrap(),
        );
        let api = as_caller("TEST_API", &headers).unwrap();

        let me: serde_json::Value = call_upstream("TEST_API", CallOptions::default(), || {
            api.get("/api/v1/me").send_json()
        })
        .await
        .unwrap();
        assert_eq!(me["id"], 2);
        let missing = call_upstream("TEST_API", CallOptions::declared(&[404]), || {
            api.get("/api/v1/missing").send_empty()
        })
        .await
        .unwrap_err();
        assert_eq!(
            (missing.status, missing.message.as_str()),
            (404, "Resource not found")
        );
        let error = api.get("/api/v1/missing").send().await.unwrap_err();
        assert_eq!(error.body(), Some(&b"secret detail"[..]));
        let invalid = call_upstream("TEST_API", CallOptions::default(), || {
            api.get("/api/v1/text").send_json::<serde_json::Value>()
        })
        .await
        .unwrap_err();
        assert_eq!(invalid.message, "The TEST_API answer is invalid.");
        let bytes = api.get("/api/v1/text").send_bytes().await.unwrap();
        assert_eq!(bytes.body, b"nope");

        assert_eq!(
            as_caller("TEST_API", &HeaderMap::new()).unwrap_err().status,
            401
        );
        std::env::set_var("TEST_API_URL", "http://127.0.0.1:1");
        let down = call_upstream("TEST_API", CallOptions::default(), || {
            without_session("TEST_API")
                .timeout(Duration::from_millis(500))
                .get("/health")
                .send_empty()
        })
        .await
        .unwrap_err();
        assert_eq!(down.message, "The TEST_API service is unavailable.");
        std::env::remove_var("TEST_API_URL");
        assert_eq!(as_caller("TEST_API", &headers).unwrap_err().status, 503);
        let unconfigured = without_session("TEST_API")
            .get("/health")
            .send_empty()
            .await
            .unwrap_err();
        assert!(matches!(unconfigured, UpstreamError::Http(ref error) if error.status == 503));
    }
}
