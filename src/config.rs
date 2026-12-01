//! Upstream addresses: `<SERVICE>_URL` (scheme optional, `http` by default) and `<SERVICE>_PORT` (used only when the
//! URL has no port). Read on every call: tests and deployments change them without a restart of anything that cached
//! them. There is no `localhost` default: a missing or invalid variable is a 503, so a misconfigured BFF never calls
//! the wrong host.

use crate::errors::HttpError;

fn misconfigured(service: &str) -> HttpError {
    HttpError::with_message(503, format!("The {service} service is misconfigured."))
}

/// Base URL of `service`, without trailing slash, or a 503 naming the service.
///
/// # Errors
/// 503 when `<SERVICE>_URL` is missing, blank or invalid, or `<SERVICE>_PORT` is not a port.
pub fn base_url(service: &str) -> Result<String, HttpError> {
    let configured = std::env::var(format!("{service}_URL")).unwrap_or_default();
    let configured = configured.trim();
    if configured.is_empty() {
        return Err(HttpError::with_message(
            503,
            format!("The {service} service is not configured."),
        ));
    }
    let with_scheme = if configured
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case("http://"))
        || configured
            .get(..8)
            .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
    {
        configured.to_owned()
    } else {
        format!("http://{configured}")
    };
    let mut url = reqwest::Url::parse(&with_scheme).map_err(|_| misconfigured(service))?;
    if url.host_str().is_none_or(str::is_empty) {
        return Err(misconfigured(service));
    }
    let port = std::env::var(format!("{service}_PORT")).unwrap_or_default();
    let port = port.trim();
    if url.port().is_none() && !port.is_empty() {
        let number: u16 = port
            .parse()
            .ok()
            .filter(|_| port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit()))
            .ok_or_else(|| misconfigured(service))?;
        url.set_port(Some(number))
            .map_err(|()| misconfigured(service))?;
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

/// Fail-fast startup check naming every service whose `<SERVICE>_URL` is missing or invalid.
///
/// # Errors
/// `Missing or invalid upstream configuration: A_URL, B_URL`.
pub fn assert_configured(services: &[&str]) -> Result<(), String> {
    let invalid: Vec<String> = services
        .iter()
        .filter(|service| base_url(service).is_err())
        .map(|service| format!("{service}_URL"))
        .collect();
    if invalid.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "Missing or invalid upstream configuration: {}",
            invalid.join(", ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[test]
    #[serial]
    fn builds_the_url_from_the_variables() {
        temp_env::with_vars(
            [
                ("CORE_API_URL", Some("core-api")),
                ("CORE_API_PORT", Some("3000")),
            ],
            || {
                assert_eq!(base_url("CORE_API").unwrap(), "http://core-api:3000");
            },
        );
        temp_env::with_vars(
            [
                ("CORE_API_URL", Some("https://core.example/")),
                ("CORE_API_PORT", Some("3000")),
            ],
            || {
                assert_eq!(base_url("CORE_API").unwrap(), "https://core.example:3000");
            },
        );
        temp_env::with_vars(
            [
                ("CORE_API_URL", Some("http://core:4000")),
                ("CORE_API_PORT", Some("3000")),
            ],
            || {
                assert_eq!(base_url("CORE_API").unwrap(), "http://core:4000");
            },
        );
    }

    #[test]
    #[serial]
    fn refuses_a_missing_or_invalid_configuration() {
        temp_env::with_vars(
            [("CORE_API_URL", None::<&str>), ("CORE_API_PORT", None)],
            || {
                let error = base_url("CORE_API").unwrap_err();
                assert_eq!(
                    (error.status, error.message.as_str()),
                    (503, "The CORE_API service is not configured.")
                );
                assert_eq!(
                    assert_configured(&["CORE_API"]).unwrap_err(),
                    "Missing or invalid upstream configuration: CORE_API_URL"
                );
            },
        );
        temp_env::with_vars(
            [
                ("CORE_API_URL", Some("core")),
                ("CORE_API_PORT", Some("99999")),
            ],
            || {
                assert_eq!(
                    base_url("CORE_API").unwrap_err().message,
                    "The CORE_API service is misconfigured."
                );
            },
        );
        temp_env::with_vars(
            [("CORE_API_URL", Some("core")), ("CORE_API_PORT", None)],
            || {
                assert!(assert_configured(&["CORE_API"]).is_ok());
            },
        );
    }

    #[test]
    #[serial]
    fn mair_1236_non_ascii_url_without_scheme_does_not_panic() {
        temp_env::with_vars(
            [
                ("IDN_API_URL", Some("münché.example")),
                ("IDN_API_PORT", None::<&str>),
            ],
            || {
                let url = base_url("IDN_API").unwrap();
                assert!(url.starts_with("http://xn--"), "{url}");
                assert!(assert_configured(&["IDN_API"]).is_ok());
            },
        );
    }
}
