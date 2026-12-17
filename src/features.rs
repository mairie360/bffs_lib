//! Feature flags (MAIR-1462): a feature that is not enabled on the instance can neither be called nor show in the
//! answers of the BFF.
//!
//! The flags come from `FEATURE_FLAGS`, read once at startup, the same contract as the APIs (`mairie360_api_lib`
//! `features`), the fronts and the Helm chart:
//!
//! - a comma-separated list of flag names (each entry trimmed, empty entries ignored), or exactly `*`, which enables
//!   every flag;
//! - unset or empty: every flag is disabled;
//! - a flag name is lowercase kebab-case (`^[a-z][a-z0-9]*(-[a-z0-9]+)*$`), named after the feature, never after a
//!   ticket (`mair-1462` is refused). An invalid entry is ignored with a warning; a name no code checks enables
//!   nothing.
//!
//! Deploiment injects `FEATURE_FLAGS=*` in dev and staging and the validated list in prod; the local and test stacks
//! set `*`.
//!
//! A BFF reads [`FeatureFlags::from_env`] once, registers it as `web::Data<FeatureFlags>`, then:
//!
//! - wraps the routes of a feature in [`RequireFeature`]: while the flag is off they answer the JSON 404 of an
//!   unknown route (`Route not found`), whatever the method or the session;
//! - drops the fields of a disabled feature from its answers with [`FeatureFlags::strip_fields`]. Those fields must
//!   be optional in the OpenAPI contract, so that the answer stays valid in both states.

use std::collections::BTreeSet;
use std::fmt;
use std::rc::Rc;
use std::sync::LazyLock;

use actix_web::body::{EitherBody, MessageBody};
use actix_web::dev::{forward_ready, Payload, Service, ServiceRequest, ServiceResponse, Transform};
use actix_web::{web, Error, FromRequest, HttpRequest};
use futures_util::future::{ready, LocalBoxFuture, Ready};
use regex::Regex;
use serde_json::Value;

use crate::errors::not_found_response;

/// Environment variable holding the enabled flags.
pub const FEATURE_FLAGS_ENV: &str = "FEATURE_FLAGS";

/// Value of [`FEATURE_FLAGS_ENV`] enabling every flag.
pub const ALL_FEATURES: &str = "*";

static FLAG_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z][a-z0-9]*(-[a-z0-9]+)*$").expect("valid regex"));

static TICKET_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^mair-[0-9]+$").expect("valid regex"));

/// Longest part of an invalid entry written to the logs.
const LOGGED_ENTRY_MAX_CHARS: usize = 64;

/// Whether `name` is a valid flag name: lowercase kebab-case, named after a feature, not a ticket number.
#[must_use]
pub fn is_valid_flag_name(name: &str) -> bool {
    FLAG_NAME.is_match(name) && !TICKET_NAME.is_match(name)
}

/// The feature flags of the instance. The default value enables nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FeatureFlags {
    all: bool,
    names: BTreeSet<String>,
}

impl FeatureFlags {
    /// Every flag disabled: what an instance without configuration gets.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// Every flag enabled (`FEATURE_FLAGS=*`).
    #[must_use]
    pub fn all() -> Self {
        Self {
            all: true,
            names: BTreeSet::new(),
        }
    }

    /// Flags of a `FEATURE_FLAGS` value. Never fails: an invalid entry is ignored with a warning.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        let value = value.trim();
        if value == ALL_FEATURES {
            return Self::all();
        }
        let mut names = BTreeSet::new();
        for entry in value.split(',').map(str::trim) {
            if entry.is_empty() {
                continue;
            }
            if is_valid_flag_name(entry) {
                names.insert(entry.to_owned());
            } else {
                let shown: String = entry.chars().take(LOGGED_ENTRY_MAX_CHARS).collect();
                // Expected: a lowercase kebab-case feature name, never a ticket number.
                tracing::warn!(entry = %shown, "invalid feature flag ignored");
            }
        }
        Self { all: false, names }
    }

    /// Flags of the `FEATURE_FLAGS` environment variable, every flag disabled when it is unset or empty. Read it once
    /// at startup.
    #[must_use]
    pub fn from_env() -> Self {
        std::env::var(FEATURE_FLAGS_ENV)
            .map(|value| Self::parse(&value))
            .unwrap_or_default()
    }

    /// Whether the feature `flag` is enabled.
    #[must_use]
    pub fn is_enabled(&self, flag: &str) -> bool {
        self.all || self.names.contains(flag)
    }

    /// Whether every flag is enabled (`*`).
    #[must_use]
    pub const fn allows_all(&self) -> bool {
        self.all
    }

    /// The enabled flags, sorted: `["*"]` when every flag is enabled, empty when none is. For the startup log.
    #[must_use]
    pub fn enabled_names(&self) -> Vec<String> {
        if self.all {
            vec![ALL_FEATURES.to_owned()]
        } else {
            self.names.iter().cloned().collect()
        }
    }

    /// Removes from `value`, while `flag` is disabled, the fields the feature adds to an answer. Nothing changes
    /// while it is enabled.
    ///
    /// Each pointer is a JSON pointer (RFC 6901, `~0` / `~1` escapes); a `*` segment stands for every element of an
    /// array (or every value of an object), e.g. `/items/*/reactions`. A pointer that ends on an object field removes
    /// the field; one that ends on an array element removes the element (`/items/0`), or every element with `*`
    /// (`/items/*` leaves `[]`). Indexes are read when the pointer is applied, so list pointers to the same array from
    /// the highest index down. A pointer that matches nothing is ignored, and the root (`""`) is never removed. The
    /// fields must be optional in the OpenAPI contract.
    pub fn strip_fields(&self, value: &mut Value, flag: &str, pointers: &[&str]) {
        if self.is_enabled(flag) {
            return;
        }
        for pointer in pointers {
            let Some(path) = pointer.strip_prefix('/') else {
                continue;
            };
            let segments: Vec<String> = path.split('/').map(unescape).collect();
            // `split` yields at least one segment.
            let (head, rest) = segments.split_at(1);
            remove_at(value, &head[0], rest);
        }
    }
}

impl fmt::Display for FeatureFlags {
    /// The flags as `FEATURE_FLAGS` would write them: `*`, `a,b` or an empty string.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.enabled_names().join(","))
    }
}

/// The flags registered as `web::Data<FeatureFlags>`, every flag disabled when the app has none.
impl FromRequest for FeatureFlags {
    type Error = Error;
    type Future = Ready<Result<Self, Error>>;

    fn from_request(req: &HttpRequest, _: &mut Payload) -> Self::Future {
        ready(Ok(req
            .app_data::<web::Data<Self>>()
            .map(|flags| flags.get_ref().clone())
            .unwrap_or_default()))
    }
}

fn unescape(segment: &str) -> String {
    segment.replace("~1", "/").replace("~0", "~")
}

/// Removes the field `head` of `value` once `rest` is empty, else walks down to the children `head` names.
fn remove_at(value: &mut Value, head: &str, rest: &[String]) {
    let Some((next, rest)) = rest.split_first() else {
        match value {
            Value::Object(map) if head == "*" => map.clear(),
            Value::Object(map) => {
                map.remove(head);
            }
            Value::Array(items) if head == "*" => items.clear(),
            Value::Array(items) => {
                if let Some(index) = head
                    .parse::<usize>()
                    .ok()
                    .filter(|index| *index < items.len())
                {
                    items.remove(index);
                }
            }
            _ => {}
        }
        return;
    };
    let children: Vec<&mut Value> = match value {
        Value::Array(items) if head == "*" => items.iter_mut().collect(),
        Value::Object(map) if head == "*" => map.values_mut().collect(),
        Value::Array(items) => head
            .parse::<usize>()
            .ok()
            .and_then(|index| items.get_mut(index))
            .into_iter()
            .collect(),
        Value::Object(map) => map.get_mut(head).into_iter().collect(),
        _ => Vec::new(),
    };
    for child in children {
        remove_at(child, next, rest);
    }
}

/// Middleware of the routes of a feature: while the flag is off (or the app registers no `web::Data<FeatureFlags>`)
/// they answer the JSON 404 of an unknown route, so that a disabled feature cannot be told from a route that does
/// not exist.
///
/// Wrap it last on the scope or resource (`.wrap(from_fn(require_session)).wrap(RequireFeature::new("x"))`): the
/// last wrap runs first, so a disabled feature answers 404 before the session is checked, like an unknown route.
#[derive(Debug, Clone)]
pub struct RequireFeature {
    flag: Rc<str>,
}

impl RequireFeature {
    /// The gate of the feature `flag`.
    #[must_use]
    pub fn new(flag: &str) -> Self {
        debug_assert!(is_valid_flag_name(flag), "invalid feature flag name");
        Self {
            flag: Rc::from(flag),
        }
    }
}

impl<S, B> Transform<S, ServiceRequest> for RequireFeature
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: MessageBody + 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type Transform = RequireFeatureMiddleware<S>;
    type InitError = ();
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ready(Ok(RequireFeatureMiddleware {
            service: Rc::new(service),
            flag: Rc::clone(&self.flag),
        }))
    }
}

/// The service [`RequireFeature`] wraps around the routes of a feature.
pub struct RequireFeatureMiddleware<S> {
    service: Rc<S>,
    flag: Rc<str>,
}

impl<S, B> Service<ServiceRequest> for RequireFeatureMiddleware<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: MessageBody + 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    forward_ready!(service);

    fn call(&self, req: ServiceRequest) -> Self::Future {
        let enabled = req
            .app_data::<web::Data<FeatureFlags>>()
            .is_some_and(|flags| flags.is_enabled(&self.flag));
        if !enabled {
            let response = req.into_response(not_found_response());
            return Box::pin(ready(Ok(response.map_into_right_body())));
        }
        let service = Rc::clone(&self.service);
        Box::pin(async move {
            service
                .call(req)
                .await
                .map(ServiceResponse::map_into_left_body)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::test::{call_service, init_service, read_body_json, TestRequest};
    use actix_web::{App, HttpResponse};
    use serde_json::json;
    use serial_test::serial;

    #[test]
    fn parses_a_list_of_names() {
        let flags = FeatureFlags::parse(" messaging-v2 , ,project-budget,");
        assert!(flags.is_enabled("messaging-v2"));
        assert!(flags.is_enabled("project-budget"));
        assert!(!flags.is_enabled("calendar"));
        assert!(!flags.allows_all());
        assert_eq!(
            flags.enabled_names(),
            vec!["messaging-v2".to_owned(), "project-budget".to_owned()]
        );
        assert_eq!(flags.to_string(), "messaging-v2,project-budget");
    }

    #[test]
    fn a_star_enables_every_flag() {
        for value in ["*", " * "] {
            let flags = FeatureFlags::parse(value);
            assert_eq!(flags, FeatureFlags::all());
            assert!(flags.is_enabled("anything"));
            assert_eq!(flags.enabled_names(), vec!["*".to_owned()]);
        }
        // `*` is only meaningful alone: inside a list it is an invalid name.
        let flags = FeatureFlags::parse("*,chat");
        assert!(!flags.allows_all());
        assert!(flags.is_enabled("chat"));
        assert!(!flags.is_enabled("other"));
    }

    #[test]
    fn empty_means_every_flag_disabled() {
        for value in ["", "  ", ",", " , , "] {
            let flags = FeatureFlags::parse(value);
            assert_eq!(flags, FeatureFlags::none());
            assert!(!flags.is_enabled("chat"));
            assert!(flags.enabled_names().is_empty());
            assert_eq!(flags.to_string(), "");
        }
    }

    /// Collects the `entry` field of every event.
    #[derive(Clone, Default)]
    struct Entries(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl tracing::field::Visit for Entries {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn fmt::Debug) {
            if field.name() == "entry" {
                self.0.lock().unwrap().push(format!("{value:?}"));
            }
        }
    }

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Entries {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            event.record(&mut self.clone());
        }
    }

    #[test]
    fn warns_about_each_invalid_entry_without_its_whole_value() {
        use tracing_subscriber::layer::SubscriberExt;
        let entries = Entries::default();
        let subscriber = tracing_subscriber::registry().with(entries.clone());
        let long = "X".repeat(200);
        let flags = tracing::subscriber::with_default(subscriber, || {
            FeatureFlags::parse(&format!("ok, mair-12 ,{long}"))
        });
        assert_eq!(flags.enabled_names(), vec!["ok".to_owned()]);
        let logged = entries.0.lock().unwrap().clone();
        assert_eq!(logged, vec!["mair-12".to_owned(), "X".repeat(64)]);
    }

    #[test]
    fn invalid_names_are_ignored() {
        let flags = FeatureFlags::parse(
            "Chat,mair-1462,chat_v2,-chat,chat-,chat--v2,2fa,chat v2,ok-name,mair-board,a1-b2",
        );
        assert_eq!(
            flags.enabled_names(),
            vec![
                "a1-b2".to_owned(),
                "mair-board".to_owned(),
                "ok-name".to_owned()
            ]
        );
        assert!(!flags.is_enabled("mair-1462"));
        assert!(!flags.is_enabled("Chat"));
        assert!(is_valid_flag_name("x"));
        assert!(!is_valid_flag_name(""));
        assert!(!is_valid_flag_name("mair-1"));
    }

    #[test]
    #[serial]
    fn reads_the_environment() {
        temp_env::with_var(FEATURE_FLAGS_ENV, None::<&str>, || {
            assert_eq!(FeatureFlags::from_env(), FeatureFlags::none());
        });
        temp_env::with_var(FEATURE_FLAGS_ENV, Some(""), || {
            assert_eq!(FeatureFlags::from_env(), FeatureFlags::none());
        });
        temp_env::with_var(FEATURE_FLAGS_ENV, Some("*"), || {
            assert_eq!(FeatureFlags::from_env(), FeatureFlags::all());
        });
        temp_env::with_var(FEATURE_FLAGS_ENV, Some("chat, budget"), || {
            assert_eq!(
                FeatureFlags::from_env().enabled_names(),
                vec!["budget".to_owned(), "chat".to_owned()]
            );
        });
    }

    fn answer() -> Value {
        json!({
            "id": 1,
            "budget": { "voted": 10 },
            "a/b": 1,
            "items": [
                { "id": 1, "reactions": [], "keep": true },
                { "id": 2, "reactions": ["x"] },
                "not an object"
            ],
            "byId": { "1": { "reactions": [] }, "2": { "keep": 1, "reactions": [] } }
        })
    }

    #[test]
    fn strips_the_fields_of_a_disabled_feature() {
        let mut value = answer();
        FeatureFlags::none().strip_fields(
            &mut value,
            "reactions",
            &[
                "/budget",
                "/a~1b",
                "/items/*/reactions",
                "/byId/*/reactions",
                "/missing/field",
                "/items/9/reactions",
                "/id/x",
                "/id/x/y",
                "",
                "no-slash",
            ],
        );
        assert_eq!(
            value,
            json!({
                "id": 1,
                "items": [{ "id": 1, "keep": true }, { "id": 2 }, "not an object"],
                "byId": { "1": {}, "2": { "keep": 1 } }
            })
        );
    }

    #[test]
    fn strips_by_index_and_whole_objects() {
        let mut value = answer();
        FeatureFlags::parse("other").strip_fields(
            &mut value,
            "reactions",
            &["/items/1/reactions", "/byId/*"],
        );
        assert_eq!(value["items"][0]["reactions"], json!([]));
        assert!(value["items"][1].get("reactions").is_none());
        assert_eq!(value["byId"], json!({}));
    }

    #[test]
    fn strips_array_elements() {
        let flags = FeatureFlags::none();
        let mut whole = json!({ "items": [1, 2], "nested": { "tags": ["a", "b", "c"] } });
        flags.strip_fields(
            &mut whole,
            "reactions",
            &[
                "/items/*",
                "/nested/tags/1",
                "/nested/tags/9",
                "/nested/tags/x",
            ],
        );
        assert_eq!(
            whole,
            json!({ "items": [], "nested": { "tags": ["a", "c"] } })
        );
    }

    #[test]
    fn keeps_the_fields_of_an_enabled_feature() {
        for flags in [FeatureFlags::all(), FeatureFlags::parse("reactions")] {
            let mut value = answer();
            flags.strip_fields(&mut value, "reactions", &["/budget", "/items/*/reactions"]);
            assert_eq!(value, answer());
        }
    }

    async fn status_and_body(
        flags: Option<FeatureFlags>,
        path: &str,
        method: actix_web::http::Method,
    ) -> (u16, Value) {
        let mut app = App::new();
        if let Some(flags) = flags {
            app = app.app_data(web::Data::new(flags));
        }
        let app = init_service(
            app.service(
                web::scope("/chat")
                    .wrap(RequireFeature::new("chat"))
                    .route(
                        "",
                        web::get().to(|| async { HttpResponse::Ok().json(json!({"ok": true})) }),
                    )
                    .route(
                        "",
                        web::post()
                            .to(|| async { HttpResponse::Created().json(json!({"ok": true})) }),
                    ),
            )
            .route(
                "/flags",
                web::get().to(|flags: FeatureFlags| async move {
                    HttpResponse::Ok().json(json!({ "flags": flags.to_string() }))
                }),
            )
            .route(
                "/plain",
                web::get().to(|| async { HttpResponse::Ok().json(json!({"ok": true})) }),
            ),
        )
        .await;
        let response = call_service(
            &app,
            TestRequest::default().method(method).uri(path).to_request(),
        )
        .await;
        let status = response.status().as_u16();
        (status, read_body_json(response).await)
    }

    fn route_not_found() -> Value {
        json!({ "error": { "code": "NOT_FOUND", "message": "Route not found", "details": [] } })
    }

    #[actix_rt::test]
    async fn the_gate_lets_an_enabled_feature_through() {
        use actix_web::http::Method;
        for flags in [FeatureFlags::parse("chat"), FeatureFlags::all()] {
            assert_eq!(
                status_and_body(Some(flags.clone()), "/chat", Method::GET).await,
                (200, json!({"ok": true}))
            );
            assert_eq!(
                status_and_body(Some(flags), "/chat", Method::POST).await,
                (201, json!({"ok": true}))
            );
        }
    }

    #[actix_rt::test]
    async fn the_gate_answers_the_json_404_of_an_unknown_route() {
        use actix_web::http::Method;
        let cases = [
            Some(FeatureFlags::none()),
            Some(FeatureFlags::parse("other")),
            Some(FeatureFlags::parse("")),
            // No `web::Data<FeatureFlags>` in the app: disabled.
            None,
        ];
        for flags in cases {
            for method in [Method::GET, Method::POST] {
                assert_eq!(
                    status_and_body(flags.clone(), "/chat", method).await,
                    (404, route_not_found())
                );
            }
        }
    }

    #[actix_rt::test]
    async fn a_disabled_feature_answers_404_before_the_session_check() {
        use actix_web::middleware::from_fn;
        let app = |flags: FeatureFlags| {
            App::new().app_data(web::Data::new(flags)).service(
                web::scope("/chat")
                    .wrap(from_fn(crate::session::require_session))
                    .wrap(RequireFeature::new("chat"))
                    .route("", web::get().to(HttpResponse::Ok)),
            )
        };
        let disabled = init_service(app(FeatureFlags::none())).await;
        let response = call_service(&disabled, TestRequest::get().uri("/chat").to_request()).await;
        assert_eq!(response.status(), 404);
        assert_eq!(
            read_body_json::<Value, _>(response).await,
            route_not_found()
        );
        let enabled = init_service(app(FeatureFlags::all())).await;
        let response = call_service(&enabled, TestRequest::get().uri("/chat").to_request()).await;
        assert_eq!(response.status(), 401);
    }

    #[actix_rt::test]
    async fn routes_without_a_flag_are_unchanged() {
        use actix_web::http::Method;
        for flags in [None, Some(FeatureFlags::none()), Some(FeatureFlags::all())] {
            assert_eq!(
                status_and_body(flags, "/plain", Method::GET).await,
                (200, json!({"ok": true}))
            );
        }
    }

    #[actix_rt::test]
    async fn handlers_read_the_flags_of_the_app() {
        use actix_web::http::Method;
        assert_eq!(
            status_and_body(Some(FeatureFlags::parse("b,a")), "/flags", Method::GET).await,
            (200, json!({"flags": "a,b"}))
        );
        assert_eq!(
            status_and_body(None, "/flags", Method::GET).await,
            (200, json!({"flags": ""}))
        );
    }
}
