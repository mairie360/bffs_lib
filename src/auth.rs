//! The only credential a BFF accepts: `Authorization: Bearer <token>`. The fronts' proxy turns the `accessToken`
//! cookie into this header, so cookies and other schemes are ignored.

use std::sync::LazyLock;

use actix_web::body::MessageBody;
use actix_web::dev::{ServiceRequest, ServiceResponse};
use actix_web::http::header::{self, HeaderMap, HeaderValue};
use actix_web::middleware::Next;
use base64::Engine;
use regex::Regex;

use crate::errors::HttpError;

/// Message of the 401 answered without a Bearer token.
pub const INVALID_SESSION_MESSAGE: &str = "Invalid session.";

static BEARER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^Bearer[ \t]+(\S+)$").expect("valid regex"));

/// The token of a `Bearer` authorization header, or `None` when it is missing or uses another scheme.
#[must_use]
pub fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let header = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    BEARER
        .captures(header.trim())
        .map(|captures| captures[1].to_owned())
}

/// The caller's `Authorization` header to forward upstream, normalised to `Bearer <token>`.
///
/// # Errors
/// 401 `Invalid session.` without a Bearer token, before any upstream call.
pub fn authorization(headers: &HeaderMap) -> Result<String, HttpError> {
    bearer_token(headers)
        .map(|token| format!("Bearer {token}"))
        .ok_or_else(|| HttpError::with_message(401, INVALID_SESSION_MESSAGE))
}

/// The numeric `sub` claim of a JWT, read **without verifying the signature**. Only to shape a request sent upstream
/// with the same token; never to grant access.
#[must_use]
pub fn unverified_subject(token_or_header: &str) -> Option<i64> {
    let token = token_or_header.trim();
    let token = if token.len() > 7
        && token
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer"))
    {
        token[6..].trim_start()
    } else {
        token
    };
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    positive_id(claims.get("sub")?)
}

/// A positive safe integer from a JSON number or a string of digits.
pub(crate) fn positive_id(value: &serde_json::Value) -> Option<i64> {
    const MAX_SAFE: i64 = 9_007_199_254_740_991;
    let id = match value {
        serde_json::Value::String(text)
            if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) =>
        {
            text.parse::<i64>().ok()?
        }
        serde_json::Value::Number(number) => {
            let float = number.as_f64()?;
            if float.fract() != 0.0 || !(1.0..=9_007_199_254_740_991.0).contains(&float) {
                return None;
            }
            #[allow(clippy::cast_possible_truncation)]
            let id = float as i64;
            id
        }
        _ => return None,
    };
    (1..=MAX_SAFE).contains(&id).then_some(id)
}

/// Middleware setting `Cache-Control: no-store` on every answer: session-bound answers must never be cached.
///
/// # Errors
/// The inner service's errors.
pub async fn no_store(
    req: ServiceRequest,
    next: Next<impl MessageBody>,
) -> Result<ServiceResponse<impl MessageBody>, actix_web::Error> {
    let mut response = next.call(req).await?;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// How many proxies are trusted to set `X-Forwarded-For` (`TRUST_PROXY`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustProxy {
    /// Unset or `false`: the TCP peer is the client.
    None,
    /// `true`: every hop.
    All,
    /// A number of hops.
    Hops(u32),
    /// Trusted addresses or subnets, comma-separated (`loopback, 10.0.0.0/8`).
    List(String),
}

/// Parses `TRUST_PROXY`.
#[must_use]
pub fn parse_trust_proxy(value: Option<&str>) -> TrustProxy {
    let trimmed = value.map(str::trim).unwrap_or_default();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("false") {
        TrustProxy::None
    } else if trimmed.eq_ignore_ascii_case("true") {
        TrustProxy::All
    } else if let Ok(hops) = trimmed.parse::<u32>() {
        TrustProxy::Hops(hops)
    } else {
        TrustProxy::List(trimmed.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::http::header::HeaderName;

    fn headers(value: &str) -> HeaderMap {
        let mut map = HeaderMap::new();
        map.insert(
            HeaderName::from_static("authorization"),
            HeaderValue::from_str(value).unwrap(),
        );
        map
    }

    #[test]
    fn reads_only_bearer_tokens() {
        assert_eq!(bearer_token(&headers("bearer abc")), Some("abc".into()));
        assert_eq!(bearer_token(&headers("Basic abc")), None);
        assert_eq!(bearer_token(&HeaderMap::new()), None);
        assert_eq!(
            authorization(&headers("BEARER  xyz ")).unwrap(),
            "Bearer xyz"
        );
        assert_eq!(authorization(&HeaderMap::new()).unwrap_err().status, 401);
    }

    #[test]
    fn reads_the_unverified_subject() {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"sub":"42"}"#);
        assert_eq!(
            unverified_subject(&format!("Bearer h.{payload}.s")),
            Some(42)
        );
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"sub":-1}"#);
        assert_eq!(unverified_subject(&format!("h.{payload}.s")), None);
        assert_eq!(unverified_subject("garbage"), None);
    }

    #[test]
    fn parses_trust_proxy() {
        assert_eq!(parse_trust_proxy(None), TrustProxy::None);
        assert_eq!(parse_trust_proxy(Some("false")), TrustProxy::None);
        assert_eq!(parse_trust_proxy(Some("TRUE")), TrustProxy::All);
        assert_eq!(parse_trust_proxy(Some("2")), TrustProxy::Hops(2));
        assert_eq!(
            parse_trust_proxy(Some("loopback")),
            TrustProxy::List("loopback".into())
        );
    }

    #[test]
    fn mair_1236_unverified_subject_does_not_panic_on_non_ascii_input() {
        assert_eq!(unverified_subject("aéééé.x"), None);
        assert_eq!(unverified_subject("béarer x.y.z"), None);
    }
}
