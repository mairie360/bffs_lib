//! Request validation: 400 naming every invalid field (`body.title`, `query.limit`...), and the APIs' text rules
//! so a bad value is refused by the BFF instead of reaching the API, whose 400 body is never relayed.

use actix_web::http::header;
use actix_web::HttpRequest;

use crate::errors::{ErrorDetail, HttpError};

/// Message of the 400 listing invalid fields.
pub const VALIDATION_FAILED_MESSAGE: &str = "Validation failed";

/// Most bytes of a JSON body, like Express' `express.json()` (100 kB).
pub const JSON_BODY_LIMIT: usize = 100 * 1024;

/// Where an invalid value was read from; it prefixes every detail path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestLocation {
    Body,
    Query,
    Params,
    Headers,
}

impl RequestLocation {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Body => "body",
            Self::Query => "query",
            Self::Params => "params",
            Self::Headers => "headers",
        }
    }
}

/// One invalid value: its path inside the location and the message the front shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationIssue {
    pub path: Vec<String>,
    pub message: String,
}

impl ValidationIssue {
    /// An issue at a dotted `path` (`title`, `items.0.id`, or empty for the whole location).
    pub fn new(path: &str, message: impl Into<String>) -> Self {
        Self {
            path: path
                .split('.')
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect(),
            message: message.into(),
        }
    }
}

/// 400 listing every issue as `{ path: "<location>.<path>", message }`.
#[must_use]
pub fn validation_error(location: RequestLocation, issues: &[ValidationIssue]) -> HttpError {
    let details = issues
        .iter()
        .map(|issue| {
            let mut parts = vec![location.as_str().to_owned()];
            parts.extend(issue.path.iter().cloned());
            ErrorDetail::at(parts.join("."), issue.message.clone())
        })
        .collect();
    HttpError::bad_request(VALIDATION_FAILED_MESSAGE).details(details)
}

/// Rules of a text field, as the Rust APIs validate it.
#[derive(Debug, Clone, Copy, Default)]
pub struct TextField {
    /// Most characters (code points).
    pub max: usize,
    /// Fewest characters once trimmed: `1` refuses an empty or blank text.
    pub min: usize,
    /// Line breaks and tabs allowed.
    pub multiline: bool,
    /// `<` and `>` refused.
    pub no_markup: bool,
}

const fn is_control(c: char, multiline: bool) -> bool {
    let code = c as u32;
    let control = code <= 0x1f || (code >= 0x7f && code <= 0x9f);
    control && !(multiline && matches!(c, '\n' | '\r' | '\t'))
}

impl TextField {
    /// The messages of every rule `value` breaks (empty when valid). Past `max`, only that message.
    #[must_use]
    pub fn check(&self, value: &str) -> Vec<String> {
        if value.chars().count() > self.max {
            return vec![format!("Must be at most {} characters", self.max)];
        }
        let mut messages = Vec::new();
        if value.trim().chars().count() < self.min {
            messages.push(if self.min == 1 {
                "Must not be empty".to_owned()
            } else {
                format!("Must be at least {} characters", self.min)
            });
        }
        if value.chars().any(|c| is_control(c, self.multiline)) {
            messages.push(
                if self.multiline {
                    "Must not contain control characters other than line breaks and tabs"
                } else {
                    "Must not contain line breaks or control characters"
                }
                .to_owned(),
            );
        }
        if self.no_markup && value.contains(['<', '>']) {
            messages.push("Must not contain < or >".to_owned());
        }
        messages
    }
}

/// The JSON body of a request, read like Express' `express.json()`: `None` (Express' `undefined`) when the content
/// type is not JSON, `{}` for an empty body (a body of whitespace only is a 400, like Express), 413 past [`JSON_BODY_LIMIT`], 400 when it does not parse or is not an
/// object or an array (strict mode).
///
/// # Errors
/// 413 or 400 in the envelope.
pub fn json_body(req: &HttpRequest, body: &[u8]) -> Result<Option<serde_json::Value>, HttpError> {
    let is_json = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| {
            let mime = mime.trim().to_ascii_lowercase();
            mime == "application/json"
                || (mime.starts_with("application/") && mime.ends_with("+json"))
        });
    if !is_json {
        return Ok(None);
    }
    if body.len() > JSON_BODY_LIMIT {
        return Err(HttpError::new(413));
    }
    if body.is_empty() {
        return Ok(Some(serde_json::Value::Object(serde_json::Map::new())));
    }
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(value @ (serde_json::Value::Object(_) | serde_json::Value::Array(_))) => Ok(Some(value)),
        _ => Err(HttpError::new(400)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::test::TestRequest;

    #[test]
    fn prefixes_the_paths_with_the_location() {
        let error = validation_error(
            RequestLocation::Body,
            &[
                ValidationIssue::new("items.0.id", "Required"),
                ValidationIssue::new("", "Expected object"),
            ],
        );
        assert_eq!(error.status, 400);
        assert_eq!(error.details[0].path.as_deref(), Some("body.items.0.id"));
        assert_eq!(error.details[1].path.as_deref(), Some("body"));
    }

    #[test]
    fn checks_text_rules() {
        let title = TextField {
            max: 5,
            min: 1,
            multiline: false,
            no_markup: true,
        };
        assert!(title.check("abc").is_empty());
        assert_eq!(title.check("abcdef"), ["Must be at most 5 characters"]);
        assert_eq!(title.check("  "), ["Must not be empty"]);
        assert_eq!(
            title.check("a\nb"),
            ["Must not contain line breaks or control characters"]
        );
        assert_eq!(title.check("<b>"), ["Must not contain < or >"]);
        let description = TextField {
            max: 50,
            min: 3,
            multiline: true,
            no_markup: false,
        };
        assert!(description.check("a\n\tb").is_empty());
        assert_eq!(
            description.check("a\u{7}bc"),
            ["Must not contain control characters other than line breaks and tabs"]
        );
        assert_eq!(description.check("a"), ["Must be at least 3 characters"]);
        assert_eq!(title.check("éééé"), Vec::<String>::new());
    }

    #[test]
    fn reads_json_bodies_like_express() {
        let json = TestRequest::default()
            .insert_header(("content-type", "application/json; charset=utf-8"))
            .to_http_request();
        assert_eq!(
            json_body(&json, br#"{"a":1}"#).unwrap(),
            Some(serde_json::json!({"a": 1}))
        );
        assert_eq!(json_body(&json, b"").unwrap(), Some(serde_json::json!({})));
        assert_eq!(json_body(&json, b"{oops").unwrap_err().status, 400);
        assert_eq!(json_body(&json, b"12").unwrap_err().status, 400);
        assert_eq!(
            json_body(&json, &vec![b' '; JSON_BODY_LIMIT + 1])
                .unwrap_err()
                .status,
            413
        );
        let text = TestRequest::default()
            .insert_header(("content-type", "text/plain"))
            .to_http_request();
        assert_eq!(json_body(&text, b"{}").unwrap(), None);
        assert_eq!(RequestLocation::Headers.as_str(), "headers");
        assert_eq!(RequestLocation::Params.as_str(), "params");
        assert_eq!(RequestLocation::Query.as_str(), "query");
    }

    #[test]
    fn mair_1236_whitespace_only_json_body_is_a_400_like_express() {
        let json = TestRequest::default()
            .insert_header(("content-type", "application/json"))
            .to_http_request();
        assert_eq!(json_body(&json, b" \n").unwrap_err().status, 400);
        assert_eq!(
            json_body(&json, b" {} \n").unwrap(),
            Some(serde_json::json!({}))
        );
    }
}
