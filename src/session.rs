//! Session tokens verified by the BFF itself.
//!
//! Core signs the session JWTs with an Ed25519 private key (`alg` `EdDSA`, `kid` = RFC 7638 thumbprint of its public
//! key, `iss` [`SESSION_JWT_ISSUER`], `aud` [`SESSION_JWT_AUDIENCE`]); the BFF only holds the public key(s), in
//! `JWT_PUBLIC_KEY` (PEM, several `PUBLIC KEY` blocks during a rotation). Any other algorithm is refused, HS256
//! included. `exp` must be in the future (no leeway) and `sub` a positive integer. Revocation is only known upstream:
//! the token still goes to the API.

use std::collections::HashMap;
use std::future::{ready, Ready};
use std::sync::{Arc, LazyLock, Mutex};

use actix_web::body::{EitherBody, MessageBody};
use actix_web::dev::{Payload, ServiceRequest, ServiceResponse};
use actix_web::http::header::HeaderMap;
use actix_web::middleware::Next;
use actix_web::{FromRequest, HttpMessage, HttpRequest};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ed25519_dalek::pkcs8::DecodePublicKey;
use ed25519_dalek::{Signature, VerifyingKey};
use regex::Regex;
use sha2::{Digest, Sha256};

use crate::auth::{bearer_token, positive_id, INVALID_SESSION_MESSAGE};
use crate::errors::HttpError;

/// Message of the 401 answered for a malformed, forged or expired token.
pub const INVALID_TOKEN_MESSAGE: &str = "Invalid or expired session token.";
/// Message of the 503 answered when the instance has no `JWT_PUBLIC_KEY`.
pub const SESSION_NOT_CONFIGURED_MESSAGE: &str = "The session check is not configured.";
/// `iss` claim of the session tokens Core signs.
pub const SESSION_JWT_ISSUER: &str = "mairie360-core";
/// `aud` claim of the session tokens: every API and BFF of the platform.
pub const SESSION_JWT_AUDIENCE: &str = "mairie360";

/// Core's Ed25519 public keys, by `kid` (RFC 7638 thumbprint).
#[derive(Debug, Clone, Default)]
pub struct SessionKeys {
    pub public_keys: HashMap<String, VerifyingKey>,
}

/// Claims of a verified session token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedSession {
    /// Id of the caller (`users.id`), from `sub`.
    pub user_id: i64,
    /// Expiry, in seconds since the epoch.
    pub expires_at: i64,
    /// The `role` claim, `None` when missing or blank: the role is then read from Core API.
    pub role: Option<String>,
    /// The raw token, to forward upstream.
    pub token: String,
}

static PUBLIC_KEY_BLOCK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-----BEGIN PUBLIC KEY-----[\s\S]*?-----END PUBLIC KEY-----").expect("valid regex")
});

/// RFC 7638 thumbprint of an Ed25519 public key: the `kid` of the tokens it verifies.
#[must_use]
pub fn thumbprint(key: &VerifyingKey) -> String {
    let x = URL_SAFE_NO_PAD.encode(key.as_bytes());
    URL_SAFE_NO_PAD.encode(Sha256::digest(format!(
        r#"{{"crv":"Ed25519","kty":"OKP","x":"{x}"}}"#
    )))
}

/// Parses Core's Ed25519 public keys from PEM text (several blocks allowed; `\n` escapes accepted).
///
/// # Errors
/// When no block is found or a block is not an Ed25519 public key.
pub fn parse_session_public_keys(pem: &str) -> Result<SessionKeys, String> {
    let text = pem.replace("\\n", "\n");
    let mut keys = SessionKeys::default();
    for block in PUBLIC_KEY_BLOCK.find_iter(&text) {
        let key = VerifyingKey::from_public_key_pem(block.as_str())
            .map_err(|_| "JWT_PUBLIC_KEY holds a key that is not Ed25519".to_owned())?;
        keys.public_keys.insert(thumbprint(&key), key);
    }
    if keys.public_keys.is_empty() {
        return Err("JWT_PUBLIC_KEY holds no PUBLIC KEY PEM block".to_owned());
    }
    Ok(keys)
}

type CachedKeys = Option<(String, Arc<SessionKeys>)>;

static CACHED_KEYS: LazyLock<Mutex<CachedKeys>> = LazyLock::new(|| Mutex::new(None));

/// The keys of `JWT_PUBLIC_KEY`, parsed once per value; `Ok(None)` when it is not set.
///
/// # Errors
/// When it is set but malformed.
pub fn session_keys_from_env() -> Result<Option<Arc<SessionKeys>>, String> {
    let pem = std::env::var("JWT_PUBLIC_KEY").unwrap_or_default();
    let pem = pem.trim();
    if pem.is_empty() {
        return Ok(None);
    }
    let mut cached = CACHED_KEYS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((value, keys)) = cached.as_ref() {
        if value == pem {
            return Ok(Some(Arc::clone(keys)));
        }
    }
    let keys = Arc::new(parse_session_public_keys(pem)?);
    *cached = Some((pem.to_owned(), Arc::clone(&keys)));
    drop(cached);
    Ok(Some(keys))
}

fn decode_part(part: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    let bytes = URL_SAFE_NO_PAD.decode(part).ok()?;
    match serde_json::from_slice(&bytes).ok()? {
        serde_json::Value::Object(map) => Some(map),
        _ => None,
    }
}

fn verify(token: &str, keys: &SessionKeys, now_seconds: i64) -> Option<VerifiedSession> {
    let mut parts = token.split('.');
    let (encoded_header, encoded_payload, signature) =
        (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let header = decode_part(encoded_header)?;
    if header.get("alg")?.as_str()? != "EdDSA" {
        return None;
    }
    let key = keys.public_keys.get(header.get("kid")?.as_str()?)?;
    let signature = Signature::from_slice(&URL_SAFE_NO_PAD.decode(signature).ok()?).ok()?;
    key.verify_strict(
        format!("{encoded_header}.{encoded_payload}").as_bytes(),
        &signature,
    )
    .ok()?;

    let payload = decode_part(encoded_payload)?;
    if payload.get("iss").and_then(serde_json::Value::as_str) != Some(SESSION_JWT_ISSUER) {
        return None;
    }
    let audience_ok = match payload.get("aud")? {
        serde_json::Value::Array(values) => values
            .iter()
            .any(|value| value.as_str() == Some(SESSION_JWT_AUDIENCE)),
        value => value.as_str() == Some(SESSION_JWT_AUDIENCE),
    };
    if !audience_ok {
        return None;
    }
    let exp = payload.get("exp")?.as_f64()?;
    #[allow(clippy::cast_precision_loss)]
    if !exp.is_finite() || exp <= now_seconds as f64 {
        return None;
    }
    let user_id = positive_id(payload.get("sub")?)?;
    let role = payload
        .get("role")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|role| !role.is_empty())
        .map(str::to_owned);
    #[allow(clippy::cast_possible_truncation)]
    let expires_at = exp as i64;
    Some(VerifiedSession {
        user_id,
        expires_at,
        role,
        token: token.to_owned(),
    })
}

/// Verifies a session token (without its `Bearer ` prefix) against `keys`.
///
/// # Errors
/// 401 `Invalid or expired session token.` whatever check failed.
pub fn verify_session_token(
    token: &str,
    keys: &SessionKeys,
    now_seconds: i64,
) -> Result<VerifiedSession, HttpError> {
    verify(token, keys, now_seconds)
        .ok_or_else(|| HttpError::with_message(401, INVALID_TOKEN_MESSAGE))
}

/// Verifies the Bearer token of `headers` with the keys of the environment.
///
/// # Errors
/// 401 without a Bearer token or with an invalid one; 503 when `JWT_PUBLIC_KEY` is not set or malformed.
pub fn session_from_headers(headers: &HeaderMap) -> Result<VerifiedSession, HttpError> {
    let token = bearer_token(headers)
        .ok_or_else(|| HttpError::with_message(401, INVALID_SESSION_MESSAGE))?;
    let keys = session_keys_from_env()
        .ok()
        .flatten()
        .ok_or_else(|| HttpError::with_message(503, SESSION_NOT_CONFIGURED_MESSAGE))?;
    verify_session_token(&token, &keys, chrono::Utc::now().timestamp())
}

/// Middleware verifying the session of every request of a scope, before any route of it (an unknown path of the scope
/// is a 401 too); the session is then available to [`Session`] and [`session_of`].
///
/// # Errors
/// The 401 / 503 of [`session_from_headers`], or the inner service's errors.
pub async fn require_session(
    req: ServiceRequest,
    next: Next<impl MessageBody>,
) -> Result<ServiceResponse<EitherBody<impl MessageBody>>, actix_web::Error> {
    if req.extensions().get::<VerifiedSession>().is_none() {
        match session_from_headers(req.headers()) {
            Ok(session) => {
                req.extensions_mut().insert(session);
            }
            // Answered here rather than failed: the outer middlewares (headers, envelope, logs) still see the answer.
            Err(error) => return Ok(req.error_response(error).map_into_right_body()),
        }
    }
    Ok(next.call(req).await?.map_into_left_body())
}

/// The verified session of `req`: the one [`require_session`] recorded, else verified now.
///
/// # Errors
/// See [`session_from_headers`].
pub fn session_of(req: &HttpRequest) -> Result<VerifiedSession, HttpError> {
    if let Some(session) = req.extensions().get::<VerifiedSession>() {
        return Ok(session.clone());
    }
    let session = session_from_headers(req.headers())?;
    req.extensions_mut().insert(session.clone());
    Ok(session)
}

/// Extractor of the verified session: put it first among a handler's arguments so the 401 comes before any 400.
#[derive(Debug, Clone)]
pub struct Session(pub VerifiedSession);

impl std::ops::Deref for Session {
    type Target = VerifiedSession;
    fn deref(&self) -> &VerifiedSession {
        &self.0
    }
}

impl Session {
    /// `Authorization` header value to forward upstream.
    #[must_use]
    pub fn authorization(&self) -> String {
        format!("Bearer {}", self.0.token)
    }
}

impl FromRequest for Session {
    type Error = HttpError;
    type Future = Ready<Result<Self, HttpError>>;

    fn from_request(req: &HttpRequest, _payload: &mut Payload) -> Self::Future {
        ready(session_of(req).map(Session))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ed25519_dalek::pkcs8::EncodePublicKey;
    use ed25519_dalek::{Signer, SigningKey};
    use serial_test::serial;

    pub fn signing_key() -> SigningKey {
        SigningKey::from_bytes(&[7u8; 32])
    }

    pub fn public_pem(key: &SigningKey) -> String {
        key.verifying_key()
            .to_public_key_pem(ed25519_dalek::pkcs8::spki::der::pem::LineEnding::LF)
            .unwrap()
    }

    pub fn sign(
        key: &SigningKey,
        header: &serde_json::Value,
        claims: &serde_json::Value,
    ) -> String {
        let head = URL_SAFE_NO_PAD.encode(header.to_string());
        let body = URL_SAFE_NO_PAD.encode(claims.to_string());
        let signature = key.sign(format!("{head}.{body}").as_bytes());
        format!(
            "{head}.{body}.{}",
            URL_SAFE_NO_PAD.encode(signature.to_bytes())
        )
    }

    pub fn token(key: &SigningKey, claims: &serde_json::Value) -> String {
        sign(
            key,
            &serde_json::json!({"alg": "EdDSA", "typ": "JWT", "kid": thumbprint(&key.verifying_key())}),
            claims,
        )
    }

    fn keys() -> SessionKeys {
        parse_session_public_keys(&public_pem(&signing_key())).unwrap()
    }

    fn claims(extra: &serde_json::Value) -> serde_json::Value {
        let mut base = serde_json::json!({"sub": "2", "exp": 4_000_000_000_i64, "iss": SESSION_JWT_ISSUER, "aud": SESSION_JWT_AUDIENCE});
        for (key, value) in extra.as_object().unwrap() {
            base[key] = value.clone();
        }
        base
    }

    #[test]
    fn verifies_a_core_token() {
        let session = verify_session_token(
            &token(
                &signing_key(),
                &claims(&serde_json::json!({"role": " Admin "})),
            ),
            &keys(),
            1,
        )
        .unwrap();
        assert_eq!(
            (session.user_id, session.role.as_deref()),
            (2, Some("Admin"))
        );
        let session = verify_session_token(
            &token(
                &signing_key(),
                &claims(&serde_json::json!({"role": "", "aud": ["x", "mairie360"]})),
            ),
            &keys(),
            1,
        )
        .unwrap();
        assert_eq!(session.role, None);
    }

    #[test]
    fn refuses_forged_expired_or_foreign_tokens() {
        let key = signing_key();
        let cases = [
            token(&key, &claims(&serde_json::json!({"exp": 1}))),
            token(&key, &claims(&serde_json::json!({"iss": "other"}))),
            token(&key, &claims(&serde_json::json!({"aud": "other"}))),
            token(&key, &claims(&serde_json::json!({"sub": "0"}))),
            token(
                &SigningKey::from_bytes(&[9u8; 32]),
                &claims(&serde_json::json!({})),
            ),
            sign(
                &key,
                &serde_json::json!({"alg": "HS256", "kid": thumbprint(&key.verifying_key())}),
                &claims(&serde_json::json!({})),
            ),
            "a.b".to_owned(),
        ];
        for case in cases {
            let error = verify_session_token(&case, &keys(), 10).unwrap_err();
            assert_eq!(
                (error.status, error.message.as_str()),
                (401, INVALID_TOKEN_MESSAGE)
            );
        }
    }

    #[test]
    fn parses_several_keys_and_refuses_garbage() {
        let pem = format!(
            "{}{}",
            public_pem(&signing_key()),
            public_pem(&SigningKey::from_bytes(&[9u8; 32]))
        )
        .replace('\n', "\\n");
        assert_eq!(
            parse_session_public_keys(&pem).unwrap().public_keys.len(),
            2
        );
        assert!(parse_session_public_keys("nothing").is_err());
        assert!(parse_session_public_keys(
            "-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----"
        )
        .is_err());
    }

    #[test]
    #[serial]
    fn reads_the_session_from_headers() {
        let mut headers = HeaderMap::new();
        temp_env::with_var("JWT_PUBLIC_KEY", None::<&str>, || {
            assert_eq!(session_from_headers(&headers).unwrap_err().status, 401);
            headers.insert(
                actix_web::http::header::AUTHORIZATION,
                format!(
                    "Bearer {}",
                    token(&signing_key(), &claims(&serde_json::json!({})))
                )
                .parse()
                .unwrap(),
            );
            assert_eq!(session_from_headers(&headers).unwrap_err().status, 503);
        });
        temp_env::with_var("JWT_PUBLIC_KEY", Some(public_pem(&signing_key())), || {
            assert_eq!(session_from_headers(&headers).unwrap().user_id, 2);
        });
    }

    #[actix_rt::test]
    #[serial]
    async fn guards_a_scope_and_feeds_the_extractor() {
        use actix_web::{middleware::from_fn, test as atest, web, App, HttpResponse};
        let pem = public_pem(&signing_key());
        std::env::set_var("JWT_PUBLIC_KEY", &pem);
        let app = atest::init_service(
            App::new().service(
                web::scope("/private")
                    .wrap(from_fn(crate::auth::no_store))
                    .wrap(from_fn(require_session))
                    .route(
                        "/me",
                        web::get().to(|session: Session| async move {
                            HttpResponse::Ok().body(format!(
                                "{} {}",
                                session.user_id,
                                session.authorization().len()
                            ))
                        }),
                    ),
            ),
        )
        .await;
        let anonymous = atest::call_service(
            &app,
            atest::TestRequest::get()
                .uri("/private/unknown")
                .to_request(),
        )
        .await;
        assert_eq!(anonymous.status(), 401);
        let bearer = format!(
            "Bearer {}",
            token(&signing_key(), &claims(&serde_json::json!({})))
        );
        let response = atest::call_service(
            &app,
            atest::TestRequest::get()
                .uri("/private/me")
                .insert_header(("authorization", bearer.as_str()))
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
        assert_eq!(
            atest::read_body(response).await,
            format!("2 {}", bearer.len())
        );
        std::env::remove_var("JWT_PUBLIC_KEY");
    }
}
