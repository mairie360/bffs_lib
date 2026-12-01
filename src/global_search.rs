//! Global search of the header: the BFF queries the business APIs' `GET /api/v1/search` in parallel with the caller's
//! session and merges their answers by module. An API that fails, times out, answers out of contract or is not
//! configured is listed in `unavailable`; a 401 from any of them is a 401. The search term is never logged.

use std::time::Duration;

use futures_util::future::join_all;
use serde::{Deserialize, Serialize};

use crate::describe_error::describe_error;
use crate::errors::HttpError;
use crate::logger::current_request_id;
use crate::upstream::{with_authorization, UpstreamError};
use crate::validation::{validation_error, RequestLocation, ValidationIssue};

/// Modules of the answer, in display order, with the upstream service of each.
pub const SEARCH_MODULES: [(&str, &str); 5] = [
    ("agents", "CORE_API"),
    ("projects", "PROJECT_API"),
    ("calendar", "CALENDAR_API"),
    ("messages", "MESSAGE_API"),
    ("elearning", "ELEARNING_API"),
];
/// Path of the search route on every business API.
pub const SEARCH_API_PATH: &str = "/api/v1/search";
/// Most time given to each API.
pub const SEARCH_TIMEOUT_MS: u64 = 1_500;
pub const SEARCH_MIN_LENGTH: usize = 2;
pub const SEARCH_MAX_LENGTH: usize = 100;
pub const SEARCH_DEFAULT_LIMIT: u32 = 8;
pub const SEARCH_MAX_LIMIT: u32 = 20;

/// One result, as every business API returns it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchItem {
    pub kind: SearchKind,
    pub id: i64,
    pub title: String,
    /// Required, `null` allowed: an item without the key is out of contract.
    #[serde(deserialize_with = "Option::deserialize")]
    pub excerpt: Option<String>,
    /// The project of a task; `null` otherwise. Required, like `excerpt`.
    #[serde(deserialize_with = "Option::deserialize")]
    pub parent_id: Option<i64>,
    pub updated_at: String,
}

/// Kind of a result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchKind {
    Agent,
    Project,
    Task,
    Event,
    Conversation,
    Message,
    Course,
}

/// One module's results.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SearchGroup {
    pub module: &'static str,
    pub items: Vec<SearchItem>,
}

/// Answer of `GET /search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GlobalSearchResponse {
    pub groups: Vec<SearchGroup>,
    pub unavailable: Vec<&'static str>,
}

/// Validated `?q=&limit=`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalSearchQuery {
    pub q: String,
    pub limit: Option<u32>,
}

const fn is_control(c: char) -> bool {
    let code = c as u32;
    code <= 0x1f || (code >= 0x7f && code <= 0x9f)
}

/// A query value read like JavaScript's `Number(text)` (the former `z.coerce.number()`): decimal, exponent and the
/// unsigned `0x`, `0o` and `0b` forms. `None` for a blank text (`Number("")` is 0, refused anyway) or a non-number.
fn js_number(raw: &str) -> Option<f64> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    for (prefix, radix) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if text
            .get(..2)
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
        {
            let digits = &text[2..];
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return None;
            }
            #[allow(clippy::cast_precision_loss)]
            return Some(
                u128::from_str_radix(digits, radix).map_or(f64::INFINITY, |value| value as f64),
            );
        }
    }
    text.parse::<f64>().ok().filter(|value| value.is_finite())
}

/// Validates the raw `q` and `limit` with the APIs' rules (400 naming the field).
///
/// # Errors
/// 400 `Validation failed` with `query.q` / `query.limit` details.
pub fn parse_search_query(
    q: Option<&str>,
    limit: Option<&str>,
) -> Result<GlobalSearchQuery, HttpError> {
    let mut issues = Vec::new();
    let mut term = String::new();
    match q {
        None => issues.push(ValidationIssue::new("q", "Required")),
        Some(raw) if raw.chars().any(is_control) => issues.push(ValidationIssue::new(
            "q",
            "Must not contain control characters",
        )),
        Some(raw) => {
            term = raw.trim().to_owned();
            let length = term.chars().count();
            if length < SEARCH_MIN_LENGTH {
                issues.push(ValidationIssue::new(
                    "q",
                    format!("Must be at least {SEARCH_MIN_LENGTH} characters"),
                ));
            } else if length > SEARCH_MAX_LENGTH {
                issues.push(ValidationIssue::new(
                    "q",
                    format!("Must be at most {SEARCH_MAX_LENGTH} characters"),
                ));
            }
        }
    }
    let limit = match limit {
        None => None,
        Some(raw) => {
            let parsed = js_number(raw).filter(|value| {
                value.fract() == 0.0 && (1.0..=f64::from(SEARCH_MAX_LIMIT)).contains(value)
            });
            if parsed.is_none() {
                issues.push(ValidationIssue::new(
                    "limit",
                    format!("Must be an integer between 1 and {SEARCH_MAX_LIMIT}"),
                ));
            }
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            parsed.map(|value| value as u32)
        }
    };
    if issues.is_empty() {
        Ok(GlobalSearchQuery { q: term, limit })
    } else {
        Err(validation_error(RequestLocation::Query, &issues))
    }
}

#[derive(Deserialize)]
struct ApiSearchResponse {
    items: Vec<SearchItem>,
}

/// Queries the business APIs in parallel with `authorization` and merges their results.
///
/// # Errors
/// 401 when one of the APIs refuses the session.
pub async fn global_search(
    authorization: &str,
    query: &GlobalSearchQuery,
    timeout: Duration,
) -> Result<GlobalSearchResponse, HttpError> {
    let limit = query.limit.unwrap_or(SEARCH_DEFAULT_LIMIT).to_string();
    let calls = SEARCH_MODULES.iter().map(|(_, service)| {
        with_authorization(service, authorization)
            .timeout(timeout)
            .get(SEARCH_API_PATH)
            .query(&[("q", query.q.as_str()), ("limit", limit.as_str())])
            .header("accept", "application/json")
            .send_json::<ApiSearchResponse>()
    });
    let results = join_all(calls).await;
    if results
        .iter()
        .any(|result| matches!(result, Err(error) if error.status() == Some(401)))
    {
        return Err(HttpError::new(401));
    }
    let mut answer = GlobalSearchResponse {
        groups: Vec::new(),
        unavailable: Vec::new(),
    };
    for ((module, service), result) in SEARCH_MODULES.iter().zip(results) {
        match result {
            Ok(found) if found.items.is_empty() => {}
            Ok(found) => answer.groups.push(SearchGroup {
                module,
                items: found.items,
            }),
            Err(error) => {
                answer.unavailable.push(module);
                let error: &UpstreamError = &error;
                tracing::warn!(request_id = current_request_id().as_deref(), upstream = service, error = %describe_error(error), "search upstream unavailable");
            }
        }
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;
    use wiremock::matchers::{header, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn validates_the_query() {
        assert_eq!(
            parse_search_query(Some(" ab "), Some("3")).unwrap(),
            GlobalSearchQuery {
                q: "ab".into(),
                limit: Some(3)
            }
        );
        let paths = |error: HttpError| {
            error
                .details
                .into_iter()
                .filter_map(|detail| detail.path)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            paths(parse_search_query(None, Some("0")).unwrap_err()),
            ["query.q", "query.limit"]
        );
        assert_eq!(
            parse_search_query(Some("a"), None).unwrap_err().details[0].message,
            "Must be at least 2 characters"
        );
        assert_eq!(
            parse_search_query(Some(&"a".repeat(101)), None)
                .unwrap_err()
                .details[0]
                .message,
            "Must be at most 100 characters"
        );
        assert_eq!(
            parse_search_query(Some("a\u{1}b"), None)
                .unwrap_err()
                .details[0]
                .message,
            "Must not contain control characters"
        );
        assert!(parse_search_query(Some("ab"), Some("2.5")).is_err());
    }

    #[test]
    fn mair_1236_limit_accepts_the_numeric_forms_of_javascript_number() {
        let limit = |raw: &str| parse_search_query(Some("ab"), Some(raw)).map(|query| query.limit);
        assert_eq!(limit("0x10").unwrap(), Some(16));
        assert_eq!(limit("0X0a").unwrap(), Some(10));
        assert_eq!(limit("0b101").unwrap(), Some(5));
        assert_eq!(limit("0o7").unwrap(), Some(7));
        assert_eq!(limit(" 1e1 ").unwrap(), Some(10));
        assert_eq!(limit("+5").unwrap(), Some(5));
        assert_eq!(limit("5.0").unwrap(), Some(5));
        for refused in [
            "-0x10", "0x", "0x+1", "0x15", "0x1_0", "", " ", "inf", "NaN", "0x1.8", "1_0",
        ] {
            assert_eq!(
                limit(refused).unwrap_err().details[0].message,
                "Must be an integer between 1 and 20",
                "{refused:?}"
            );
        }
    }

    #[test]
    fn mair_1236_search_items_require_excerpt_and_parent_id() {
        let item = serde_json::json!({"kind": "task", "id": 3, "title": "T", "excerpt": null, "parent_id": null, "updated_at": "x"});
        let parsed: SearchItem = serde_json::from_value(item.clone()).unwrap();
        assert_eq!((parsed.excerpt, parsed.parent_id), (None, None));
        for key in ["excerpt", "parent_id"] {
            let mut missing = item.clone();
            missing.as_object_mut().unwrap().remove(key);
            assert!(
                serde_json::from_value::<SearchItem>(missing).is_err(),
                "{key}"
            );
        }
    }

    #[actix_rt::test]
    #[serial]
    async fn merges_the_modules() {
        let server = MockServer::start().await;
        let item = serde_json::json!({"kind": "project", "id": 1, "title": "Voirie", "excerpt": null, "parent_id": null, "updated_at": "2026-01-01T00:00:00Z"});
        Mock::given(path(SEARCH_API_PATH))
            .and(query_param("q", "voi"))
            .and(query_param("limit", "8"))
            .and(header("authorization", "Bearer t"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": [item]})),
            )
            .mount(&server)
            .await;
        for service in ["CORE_API", "PROJECT_API", "CALENDAR_API", "MESSAGE_API"] {
            std::env::set_var(format!("{service}_URL"), server.uri());
        }
        std::env::remove_var("ELEARNING_API_URL");
        let query = GlobalSearchQuery {
            q: "voi".into(),
            limit: None,
        };
        let answer = global_search("Bearer t", &query, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(answer.groups.len(), 4);
        assert_eq!(answer.groups[0].module, "agents");
        assert_eq!(answer.unavailable, ["elearning"]);

        let refusing = MockServer::start().await;
        Mock::given(path(SEARCH_API_PATH))
            .respond_with(ResponseTemplate::new(401))
            .mount(&refusing)
            .await;
        std::env::set_var("ELEARNING_API_URL", refusing.uri());
        assert_eq!(
            global_search("Bearer t", &query, Duration::from_secs(2))
                .await
                .unwrap_err()
                .status,
            401
        );
        for service in [
            "CORE_API",
            "PROJECT_API",
            "CALENDAR_API",
            "MESSAGE_API",
            "ELEARNING_API",
        ] {
            std::env::remove_var(format!("{service}_URL"));
        }
    }
}
