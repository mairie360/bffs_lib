//! `GET /check_apis`: probes every upstream in parallel and answers `{ status: "OK" | "Error", <name>: "Connected" |
//! "Unreachable" }`, 200 when every probe succeeds, 502 otherwise. The network detail is only logged.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use actix_web::HttpResponse;
use futures_util::future::join_all;

use crate::describe_error::describe_error;
use crate::logger::current_request_id;
use crate::upstream::{without_session, UpstreamError};

/// One probe, keyed by its name in the answer (`core_api`...).
pub type Probe = (
    String,
    Pin<Box<dyn Future<Output = Result<(), UpstreamError>>>>,
);

/// Probe of `service`: `GET <base>{path}` without a session, within `timeout`.
pub fn health_probe(name: &str, service: &str, path: &str, timeout: Duration) -> Probe {
    let call = without_session(service).timeout(timeout).get(path);
    (name.to_owned(), Box::pin(call.send_empty()))
}

/// Runs the probes in parallel and builds the answer.
pub async fn check_apis(probes: Vec<Probe>) -> HttpResponse {
    let (names, futures): (Vec<String>, Vec<_>) = probes.into_iter().unzip();
    let results = join_all(futures).await;
    let mut body = serde_json::Map::new();
    let mut ok = true;
    let mut services = Vec::new();
    for (name, result) in names.into_iter().zip(results) {
        let state = match result {
            Ok(()) => "Connected",
            Err(error) => {
                tracing::warn!(request_id = current_request_id().as_deref(), upstream = %name, error = %describe_error(&error), "upstream unreachable");
                ok = false;
                "Unreachable"
            }
        };
        services.push((name, state));
    }
    body.insert("status".into(), (if ok { "OK" } else { "Error" }).into());
    for (name, state) in services {
        body.insert(name, state.into());
    }
    if ok {
        HttpResponse::Ok().json(body)
    } else {
        HttpResponse::BadGateway().json(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::body::to_bytes;
    use serial_test::serial;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[actix_rt::test]
    #[serial]
    async fn reports_each_upstream() {
        let server = MockServer::start().await;
        Mock::given(path("/health"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        std::env::set_var("UP_API_URL", server.uri());
        std::env::remove_var("DOWN_API_URL");
        let response = check_apis(vec![health_probe(
            "up_api",
            "UP_API",
            "/health",
            Duration::from_secs(1),
        )])
        .await;
        assert_eq!(response.status(), 200);
        let response = check_apis(vec![
            health_probe("up_api", "UP_API", "/health", Duration::from_secs(1)),
            health_probe("down_api", "DOWN_API", "/health", Duration::from_secs(1)),
        ])
        .await;
        assert_eq!(response.status(), 502);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body()).await.unwrap()).unwrap();
        assert_eq!(
            body,
            serde_json::json!({"status": "Error", "up_api": "Connected", "down_api": "Unreachable"})
        );
        std::env::remove_var("UP_API_URL");
    }
}
