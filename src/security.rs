//! Security headers identical in every BFF, the JSON envelope on every framework error, and an in-memory rate limiter.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use actix_web::body::{BoxBody, EitherBody, MessageBody};
use actix_web::dev::{ServiceRequest, ServiceResponse};
use actix_web::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use actix_web::middleware::Next;
use actix_web::HttpResponse;
use sha2::{Digest, Sha256};

use crate::auth::bearer_token;
use crate::error_codes::{code_for_status, ErrorCode};
use crate::errors::{build_error_response, HttpError};

/// Path of the interactive documentation, which keeps the looser policy (it needs scripts and styles).
pub const DOCS_PATH: &str = "/docs";

/// Helmet's defaults (what the Express BFFs sent), without `upgrade-insecure-requests`: the BFFs are served over HTTP
/// behind the reverse proxy.
const DEFAULT_HEADERS: [(&str, &str); 12] = [
    (
        "content-security-policy",
        "default-src 'self';base-uri 'self';font-src 'self' https: data:;form-action 'self';frame-ancestors 'self';img-src 'self' data:;object-src 'none';script-src 'self';script-src-attr 'none';style-src 'self' https: 'unsafe-inline'",
    ),
    ("cross-origin-opener-policy", "same-origin"),
    ("cross-origin-resource-policy", "same-origin"),
    ("origin-agent-cluster", "?1"),
    ("referrer-policy", "no-referrer"),
    ("strict-transport-security", "max-age=31536000; includeSubDomains"),
    ("x-content-type-options", "nosniff"),
    ("x-dns-prefetch-control", "off"),
    ("x-download-options", "noopen"),
    ("x-frame-options", "SAMEORIGIN"),
    ("x-permitted-cross-domain-policies", "none"),
    ("x-xss-protection", "0"),
];

/// Stricter headers of the JSON API surface (`default-src 'none'`), on every path but the documentation.
const API_ONLY_HEADERS: [(&str, &str); 4] = [
    ("x-content-type-options", "nosniff"),
    ("content-security-policy", "default-src 'none'"),
    (
        "permissions-policy",
        "geolocation=(), camera=(), microphone=()",
    ),
    ("cross-origin-resource-policy", "same-origin"),
];

/// Applies the security headers to an answer of `path`, keeping a header the handler set itself.
pub fn apply_security_headers(path: &str, headers: &mut HeaderMap) {
    let api_only = !path.starts_with(DOCS_PATH);
    if api_only {
        for (name, value) in API_ONLY_HEADERS {
            insert_if_absent(headers, name, value);
        }
    }
    for (name, value) in DEFAULT_HEADERS {
        insert_if_absent(headers, name, value);
    }
    headers.remove("x-powered-by");
}

fn insert_if_absent(headers: &mut HeaderMap, name: &'static str, value: &'static str) {
    let name = HeaderName::from_static(name);
    if !headers.contains_key(&name) {
        headers.insert(name, HeaderValue::from_static(value));
    }
}

/// Middleware of the security headers: mount it outermost so it also covers the errors of the other layers.
///
/// # Errors
/// The inner service's errors (the BFF's middlewares answer theirs instead of failing).
pub async fn security_headers(
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<BoxBody>, actix_web::Error> {
    let path = req.path().to_owned();
    let mut response = next.call(req).await?.map_into_boxed_body();
    apply_security_headers(&path, response.headers_mut());
    Ok(response)
}

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"))
}

/// Middleware giving every error answer the envelope, like the Express final handler: an answer of the framework
/// (405, 413, a payload or path error...) that is not JSON is replaced by `{ error: { code, message, details: [] } }`
/// with the generic message of its status; a 405 becomes the JSON 404 of an unknown route, as in Express.
///
/// # Errors
/// The inner service's errors (the BFF's middlewares answer theirs instead of failing).
pub async fn error_envelope(
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<EitherBody<BoxBody>>, actix_web::Error> {
    let response = next.call(req).await?.map_into_boxed_body();
    let status = response.status().as_u16();
    if status == 405 {
        let (request, _) = response.into_parts();
        let body = HttpResponse::NotFound().json(build_error_response(
            ErrorCode::NotFound,
            "Route not found",
            Vec::new(),
        ));
        return Ok(ServiceResponse::new(request, body).map_into_right_body());
    }
    if status >= 400 && !is_json(response.headers()) {
        let (request, original) = response.into_parts();
        let code = code_for_status(status);
        let mut body = HttpResponse::build(original.status());
        for name in [header::RETRY_AFTER, header::CACHE_CONTROL] {
            if let Some(value) = original.headers().get(&name) {
                body.insert_header((name, value.clone()));
            }
        }
        let body = body.json(build_error_response(
            code,
            code.default_message(),
            Vec::new(),
        ));
        return Ok(ServiceResponse::new(request, body).map_into_right_body());
    }
    Ok(response.map_into_left_body())
}

/// Rate-limit key part of the caller's session: SHA-256 of its Bearer token (empty without one). A caller cannot pick
/// it to use or exhaust another user's counter.
#[must_use]
pub fn session_key(headers: &HeaderMap) -> String {
    bearer_token(headers)
        .map(|token| {
            Sha256::digest(token.as_bytes()).iter().fold(
                String::with_capacity(64),
                |mut hex, byte| {
                    let _ = write!(hex, "{byte:02x}");
                    hex
                },
            )
        })
        .unwrap_or_default()
}

/// Fixed-window rate limiter, counters in memory (per replica).
#[derive(Debug)]
pub struct RateLimiter {
    window: Duration,
    limit: u32,
    enabled: bool,
    counters: Mutex<Counters>,
}

/// Counters per key, with the last time the expired ones were dropped.
#[derive(Debug)]
struct Counters {
    windows: HashMap<String, (Instant, u32)>,
    last_prune: Instant,
}

/// Number of keys from which expired windows are dropped.
const PRUNE_FROM_KEYS: usize = 10_000;
/// Shortest time between two prunes: with many live keys, a prune on every request would scan them all under the lock.
const PRUNE_INTERVAL: Duration = Duration::from_secs(1);

/// Options of a [`RateLimiter`], read from `<prefix>_ENABLED`, `<prefix>_WINDOW_MS` and `<prefix>_MAX` when not given.
#[derive(Debug, Clone, Default)]
pub struct RateLimiterOptions {
    pub env_prefix: Option<String>,
    pub window_ms: Option<u64>,
    pub limit: Option<u32>,
    pub enabled: Option<bool>,
}

fn positive<T: std::str::FromStr + PartialOrd + Default>(value: Option<String>) -> Option<T> {
    value
        .and_then(|value| value.trim().parse::<T>().ok())
        .filter(|value| *value > T::default())
}

impl RateLimiter {
    #[must_use]
    pub fn new(options: &RateLimiterOptions) -> Self {
        let prefix = options
            .env_prefix
            .clone()
            .unwrap_or_else(|| "RATE_LIMIT".to_owned());
        let env = |suffix: &str| std::env::var(format!("{prefix}_{suffix}")).ok();
        let enabled = options.enabled.unwrap_or_else(|| {
            env("ENABLED").is_none_or(|value| !value.trim().eq_ignore_ascii_case("false"))
        });
        let window_ms = options
            .window_ms
            .or_else(|| positive(env("WINDOW_MS")))
            .unwrap_or(15 * 60 * 1000);
        let limit = options.limit.or_else(|| positive(env("MAX"))).unwrap_or(10);
        Self {
            window: Duration::from_millis(window_ms),
            limit,
            enabled,
            counters: Mutex::new(Counters {
                windows: HashMap::new(),
                last_prune: Instant::now(),
            }),
        }
    }

    /// Counts one request of `key`.
    ///
    /// # Errors
    /// 429 `Too many requests` with `Retry-After` once the window's limit is passed.
    pub fn check(&self, key: &str) -> Result<(), HttpError> {
        if !self.enabled {
            return Ok(());
        }
        let now = Instant::now();
        let mut counters = self
            .counters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if counters.windows.len() > PRUNE_FROM_KEYS
            && now.duration_since(counters.last_prune) >= PRUNE_INTERVAL
        {
            counters
                .windows
                .retain(|_, (start, _)| now.duration_since(*start) < self.window);
            counters.last_prune = now;
        }
        let entry = counters.windows.entry(key.to_owned()).or_insert((now, 0));
        if now.duration_since(entry.0) >= self.window {
            *entry = (now, 0);
        }
        entry.1 += 1;
        if entry.1 > self.limit {
            let left = self.window.saturating_sub(now.duration_since(entry.0));
            let seconds = left.as_millis().div_ceil(1000).max(1);
            drop(counters);
            return Err(HttpError::new(429).retry_after(u64::try_from(seconds).unwrap_or(u64::MAX)));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{middleware::from_fn, test as atest, web, App, HttpResponse};

    /// The sha2 0.11 digest no longer formats itself as hex: the key must stay the same across replicas and versions.
    #[test]
    fn renovate_sha2_bump_keeps_the_session_key_in_lowercase_hex() {
        let request = atest::TestRequest::default()
            .insert_header((header::AUTHORIZATION, "Bearer abc"))
            .to_http_request();

        assert_eq!(
            session_key(request.headers()),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(session_key(&HeaderMap::new()), "");
    }

    #[actix_rt::test]
    async fn sets_the_headers_and_the_envelope() {
        let app = atest::init_service(
            App::new()
                .wrap(from_fn(error_envelope))
                .wrap(from_fn(security_headers))
                .route(
                    "/ok",
                    web::get().to(|| async { HttpResponse::Ok().json(serde_json::json!({})) }),
                )
                .route(
                    "/docs/x",
                    web::get().to(|| async { HttpResponse::Ok().body("doc") }),
                )
                .route(
                    "/text",
                    web::get().to(|| async { HttpResponse::PayloadTooLarge().body("too big") }),
                ),
        )
        .await;
        let response =
            atest::call_service(&app, atest::TestRequest::get().uri("/ok").to_request()).await;
        assert_eq!(
            response.headers().get("content-security-policy").unwrap(),
            "default-src 'none'"
        );
        assert_eq!(
            response.headers().get("x-frame-options").unwrap(),
            "SAMEORIGIN"
        );
        let docs =
            atest::call_service(&app, atest::TestRequest::get().uri("/docs/x").to_request()).await;
        assert!(docs
            .headers()
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("default-src 'self'"));
        assert!(docs.headers().get("permissions-policy").is_none());

        let text =
            atest::call_service(&app, atest::TestRequest::get().uri("/text").to_request()).await;
        assert_eq!(text.status(), 413);
        let body: serde_json::Value = atest::read_body_json(text).await;
        assert_eq!(body["error"]["code"], "PAYLOAD_TOO_LARGE");

        let wrong_method =
            atest::call_service(&app, atest::TestRequest::post().uri("/ok").to_request()).await;
        assert_eq!(wrong_method.status(), 404);
        assert!(wrong_method
            .headers()
            .get("x-content-type-options")
            .is_some());
        let body: serde_json::Value = atest::read_body_json(wrong_method).await;
        assert_eq!(body["error"]["message"], "Route not found");
    }

    #[test]
    fn limits_per_key() {
        let limiter = RateLimiter::new(&RateLimiterOptions {
            env_prefix: Some("TEST_LIMIT".into()),
            window_ms: Some(60_000),
            limit: Some(2),
            enabled: Some(true),
        });
        assert!(limiter.check("a").is_ok());
        assert!(limiter.check("a").is_ok());
        let error = limiter.check("a").unwrap_err();
        assert_eq!(error.status, 429);
        assert!(error.retry_after_seconds.unwrap() >= 1);
        assert!(limiter.check("b").is_ok());
        let off = RateLimiter::new(&RateLimiterOptions {
            enabled: Some(false),
            limit: Some(1),
            ..RateLimiterOptions::default()
        });
        for _ in 0..3 {
            assert!(off.check("a").is_ok());
        }
    }

    #[test]
    fn hashes_the_session() {
        let mut headers = HeaderMap::new();
        assert_eq!(session_key(&headers), "");
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer abc"),
        );
        assert_eq!(session_key(&headers).len(), 64);
    }

    #[test]
    fn mair_1236_prunes_expired_windows_at_most_once_per_interval() {
        let limiter = RateLimiter::new(&RateLimiterOptions {
            env_prefix: Some("TEST_LIMIT".into()),
            window_ms: Some(200),
            limit: Some(5),
            enabled: Some(true),
        });
        let keys = |limiter: &RateLimiter| limiter.counters.lock().unwrap().windows.len();
        for key in 0..=PRUNE_FROM_KEYS {
            limiter.check(&key.to_string()).unwrap();
        }
        std::thread::sleep(Duration::from_millis(250));
        // Expired, but the last prune is too recent: nothing is scanned (set here, so the test does not depend on how
        // long the inserts took).
        limiter.counters.lock().unwrap().last_prune = Instant::now();
        limiter.check("late").unwrap();
        assert_eq!(keys(&limiter), PRUNE_FROM_KEYS + 2);
        {
            let mut counters = limiter.counters.lock().unwrap();
            counters.last_prune = counters.last_prune.checked_sub(PRUNE_INTERVAL).unwrap();
        }
        limiter.check("later").unwrap();
        assert_eq!(keys(&limiter), 2);
        // The live counters are untouched by the prune.
        for _ in 0..4 {
            limiter.check("later").unwrap();
        }
        assert_eq!(limiter.check("later").unwrap_err().status, 429);
    }
}
