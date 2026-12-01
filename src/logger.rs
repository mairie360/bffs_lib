//! Structured logs: one JSON object per line on stdout (`timestamp`, `level`, `target`, `message`, then the
//! fields), or coloured text on a terminal. `LOG_FORMAT` (`json` / `text`) and `LOG_LEVEL` override.
//! Fields are scalars: log an error through [`crate::describe_error`], never a header, a body or a token.
//!
//! [`request_logger`] gives each request an id (`X-Request-Id`, kept from the caller when well-formed) and writes one
//! line when it ends: method, route (the matched pattern, never the query string nor an id outside a parameter),
//! status, `duration_ms`, `request_id`.

use std::fmt::Write as _;
use std::io::{IsTerminal, Write as _};
use std::sync::LazyLock;
use std::time::Instant;

use actix_web::body::MessageBody;
use actix_web::dev::{ServiceRequest, ServiceResponse};
use actix_web::http::header::{HeaderName, HeaderValue};
use actix_web::middleware::Next;
use regex::Regex;
use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

/// Header carrying the request id.
pub const REQUEST_ID_HEADER: &str = "x-request-id";

tokio::task_local! {
    static REQUEST_ID: String;
}

/// The id of the request being served, when inside [`request_logger`].
#[must_use]
pub fn current_request_id() -> Option<String> {
    REQUEST_ID.try_with(Clone::clone).ok()
}

/// Line format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Json,
    Text,
}

fn level_threshold() -> Level {
    match std::env::var("LOG_LEVEL")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "debug" => Level::DEBUG,
        "warn" => Level::WARN,
        "error" => Level::ERROR,
        _ => Level::INFO,
    }
}

fn format_from_env() -> LogFormat {
    match std::env::var("LOG_FORMAT")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "json" => LogFormat::Json,
        "text" => LogFormat::Text,
        _ if std::io::stdout().is_terminal() => LogFormat::Text,
        _ => LogFormat::Json,
    }
}

fn colors() -> bool {
    if let Ok(force) = std::env::var("FORCE_COLOR") {
        let force = force.trim().to_ascii_lowercase();
        if !force.is_empty() {
            return force != "0" && force != "false";
        }
    }
    if std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty()) {
        return false;
    }
    std::io::stdout().is_terminal()
}

#[derive(Default)]
struct Fields {
    message: Option<String>,
    fields: Vec<(String, Value)>,
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.push(field, Value::String(format!("{value:?}")));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.push(field, Value::String(value.to_owned()));
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.push(field, value.into());
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.push(field, value.into());
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.push(
            field,
            serde_json::Number::from_f64(value)
                .map_or_else(|| Value::String(value.to_string()), Value::Number),
        );
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.push(field, value.into());
    }
}

impl Fields {
    fn push(&mut self, field: &Field, value: Value) {
        if field.name() == "message" {
            self.message = Some(match value {
                Value::String(text) => text,
                other => other.to_string(),
            });
        } else if !matches!(field.name(), "timestamp" | "level" | "target") {
            self.fields.push((field.name().to_owned(), value));
        }
    }
}

/// Writes one line per event, in the BFF's shape.
pub struct LineLayer {
    target: String,
    format: Option<LogFormat>,
}

/// Builds one line of an event (exposed for the tests).
#[must_use]
pub fn render_line(
    target: &str,
    level: &Level,
    message: &str,
    fields: &[(String, Value)],
    format: LogFormat,
    colored: bool,
) -> String {
    let timestamp = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let level_name = level.as_str();
    match format {
        LogFormat::Json => {
            let mut line = Map::new();
            line.insert("timestamp".into(), timestamp.into());
            line.insert("level".into(), level_name.into());
            line.insert("target".into(), target.into());
            line.insert("message".into(), message.into());
            for (key, value) in fields {
                line.insert(key.clone(), value.clone());
            }
            Value::Object(line).to_string()
        }
        LogFormat::Text => {
            let paint = |style: &str, text: &str| {
                if colored {
                    format!("{style}{text}\x1b[0m")
                } else {
                    text.to_owned()
                }
            };
            let color = match *level {
                Level::ERROR => "\x1b[31m",
                Level::WARN => "\x1b[33m",
                Level::INFO => "\x1b[32m",
                _ => "\x1b[34m",
            };
            let mut line = format!(
                "{} {} {} {}",
                paint("\x1b[2m", &timestamp),
                paint(color, &format!("{level_name:>5}")),
                paint("\x1b[2m", &format!("{target}:")),
                message.escape_debug()
            );
            for (key, value) in fields {
                let text = match value {
                    Value::String(text)
                        if text.is_empty()
                            || text.chars().any(|c| {
                                c.is_whitespace() || c == '=' || c == '"' || c.is_control()
                            }) =>
                    {
                        Value::String(text.clone()).to_string()
                    }
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                let _ = write!(line, " {}={text}", paint("\x1b[3m", key));
            }
            line
        }
    }
}

impl<S: Subscriber> Layer<S> for LineLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let metadata = event.metadata();
        if *metadata.level() > level_threshold() {
            return;
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        if !fields.fields.iter().any(|(key, _)| key == "request_id") {
            if let Some(id) = current_request_id() {
                fields.fields.insert(0, ("request_id".into(), id.into()));
            }
        }
        let target =
            if metadata.target().starts_with("mairie360") || metadata.target().starts_with("bff") {
                self.target.as_str()
            } else {
                metadata.target()
            };
        let format = self.format.unwrap_or_else(format_from_env);
        let line = render_line(
            target,
            metadata.level(),
            fields.message.as_deref().unwrap_or_default(),
            &fields.fields,
            format,
            format == LogFormat::Text && colors(),
        );
        let mut stdout = std::io::stdout().lock();
        let _ = writeln!(stdout, "{line}");
    }
}

/// Installs the logger of the process; `target` is the service name (`bff-mairie360`). A second call does nothing.
pub fn init_logging(target: &str) {
    let layer = LineLayer {
        target: target.to_owned(),
        format: None,
    };
    let _ = tracing_subscriber::registry().with(layer).try_init();
}

static REQUEST_ID_FORMAT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[\w.-]{8,128}$").expect("valid regex"));
static ID_SEGMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\d+|[0-9a-fA-F-]{16,}|[A-Za-z0-9_-]{24,})$").expect("valid regex")
});

/// The path with its id-like segments masked (`/users/42` -> `/users/:id`), for a request no route matched.
#[must_use]
pub fn url_template(path: &str) -> String {
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            if ID_SEGMENT.is_match(segment) {
                ":id"
            } else {
                segment
            }
        })
        .collect();
    format!("/{}", segments.join("/"))
}

/// Middleware of the request log; mount it outermost. `/health` is not logged.
///
/// # Errors
/// The inner service's errors.
pub async fn request_logger(
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<impl MessageBody>, actix_web::Error> {
    let incoming = req
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|value| value.to_str().ok())
        .filter(|value| REQUEST_ID_FORMAT.is_match(value))
        .map(str::to_owned);
    let id = incoming.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let method = req.method().to_string();
    let path = req.path().to_owned();
    let started = Instant::now();
    let mut response = REQUEST_ID
        .scope(id.clone(), next.call(req))
        .await?
        .map_into_boxed_body();
    if let Ok(value) = HeaderValue::from_str(&id) {
        response
            .headers_mut()
            .insert(HeaderName::from_static(REQUEST_ID_HEADER), value);
    }
    if path != "/health" {
        let route = response
            .request()
            .match_pattern()
            .unwrap_or_else(|| url_template(&path));
        let status = response.status().as_u16();
        #[allow(clippy::cast_possible_truncation)]
        let duration_ms = started.elapsed().as_millis() as u64;
        if status >= 500 {
            tracing::error!(method = %method, path = %route, status, duration_ms, request_id = %id, "request completed");
        } else {
            tracing::info!(method = %method, path = %route, status, duration_ms, request_id = %id, "request completed");
        }
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::{middleware::from_fn, test as atest, web, App, HttpResponse};

    #[test]
    fn renders_json_and_text_lines() {
        let fields = vec![
            ("status".to_owned(), Value::from(200)),
            ("note".to_owned(), Value::from("a b")),
        ];
        let json: Value = serde_json::from_str(&render_line(
            "bff",
            &Level::INFO,
            "done",
            &fields,
            LogFormat::Json,
            false,
        ))
        .unwrap();
        assert_eq!(
            (
                json["level"].as_str(),
                json["target"].as_str(),
                json["message"].as_str(),
                json["status"].as_i64()
            ),
            (Some("INFO"), Some("bff"), Some("done"), Some(200))
        );
        let text = render_line(
            "bff",
            &Level::WARN,
            "line\nbreak",
            &fields,
            LogFormat::Text,
            false,
        );
        assert!(
            text.contains(" WARN bff: line\\nbreak status=200 note=\"a b\""),
            "{text}"
        );
        assert!(
            render_line("bff", &Level::ERROR, "x", &[], LogFormat::Text, true).contains("\x1b[31m")
        );
    }

    #[test]
    fn masks_ids_of_unknown_paths() {
        assert_eq!(
            url_template("/users/42/files/3f2a9c1e-1111-2222-3333-444455556666"),
            "/users/:id/files/:id"
        );
        assert_eq!(url_template("/"), "/");
    }

    #[actix_rt::test]
    async fn gives_each_request_an_id() {
        init_logging("bff-test");
        let app =
            atest::init_service(App::new().wrap(from_fn(request_logger)).route(
                "/x/{id}",
                web::get().to(|| async {
                    HttpResponse::Ok().body(current_request_id().unwrap_or_default())
                }),
            ))
            .await;
        let response = atest::call_service(
            &app,
            atest::TestRequest::get()
                .uri("/x/1")
                .insert_header(("x-request-id", "abcdefgh-123"))
                .to_request(),
        )
        .await;
        assert_eq!(
            response.headers().get("x-request-id").unwrap(),
            "abcdefgh-123"
        );
        assert_eq!(atest::read_body(response).await, "abcdefgh-123");
        let response = atest::call_service(
            &app,
            atest::TestRequest::get()
                .uri("/missing")
                .insert_header(("x-request-id", "bad id"))
                .to_request(),
        )
        .await;
        assert_eq!(response.headers().get("x-request-id").unwrap().len(), 36);
    }
}
