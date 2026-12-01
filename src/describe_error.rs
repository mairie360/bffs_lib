//! A loggable description of an error: its type and context, never the values it carries.
//!
//! An upstream error carries the request it failed to send: its URL may hold a query string, and an answer may echo
//! personal data. This keeps, for each error of the `source` chain, a message whose quoted values, e-mails, tokens and
//! long numbers are masked, and the path of an upstream URL without its host or query string.

use std::sync::LazyLock;

use regex::Regex;

const MAX_CAUSES: usize = 5;

static MASKS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r"(?i)Bearer\s+\S+", "Bearer …"),
        (r"\beyJ[\w-]+\.[\w-]+(?:\.[\w-]*)?", "<jwt>"),
        (r"[\w.+-]+@[\w-]+(?:\.[\w-]+)+", "<email>"),
        (r#""(?:[^"\\]|\\.)*""#, "\"…\""),
        (r"'(?:[^'\\]|\\.)*'", "'…'"),
        (r"`[^`]*`", "`…`"),
        (r"\+?\d[\d ]{5,}\d", "<number>"),
    ]
    .into_iter()
    .map(|(pattern, replacement)| (Regex::new(pattern).expect("valid mask"), replacement))
    .collect()
});

static URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b[a-z][a-z\d+.-]*://[^/\s]*(/[^?#\s)]*)?(?:[?#][^\s)]*)?").expect("valid url")
});

/// `text` with the values a message may quote masked: quoted strings, e-mails, Bearer and JWT tokens, numbers of
/// 7+ digits.
#[must_use]
pub fn mask_values(text: &str) -> String {
    MASKS
        .iter()
        .fold(text.to_owned(), |masked, (pattern, replacement)| {
            pattern.replace_all(&masked, *replacement).into_owned()
        })
}

/// `text` with every URL reduced to its path (no scheme, host or query string), then masked.
#[must_use]
pub fn mask_message(text: &str) -> String {
    let paths = URL.replace_all(text, |captures: &regex::Captures<'_>| {
        captures
            .get(1)
            .map_or_else(|| "/".to_owned(), |path| path.as_str().to_owned())
    });
    mask_values(&paths)
}

/// One line per error of the `source` chain: `Error: message` / `  caused by …`, each masked.
#[must_use]
pub fn describe_error(error: &(dyn std::error::Error + 'static)) -> String {
    let mut lines = vec![mask_message(&error.to_string())];
    let mut cause = error.source();
    let mut depth = 0;
    while let Some(current) = cause {
        if depth >= MAX_CAUSES {
            break;
        }
        lines.push(format!(
            "  caused by {}",
            mask_message(&current.to_string())
        ));
        cause = current.source();
        depth += 1;
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_tokens_emails_quotes_and_numbers() {
        let masked =
            mask_values("Bearer abc.def user a.b@c.fr said \"secret\" and 'x' `y` 0612345678");
        assert_eq!(
            masked,
            "Bearer … user <email> said \"…\" and '…' `…` <number>"
        );
        assert_eq!(mask_values("token eyJhbGci.eyJzdWIi.sig"), "token <jwt>");
    }

    #[test]
    fn keeps_only_the_path_of_urls() {
        assert_eq!(
            mask_message(
                "error sending request for url (http://core:3000/api/v1/users?email=a@b.fr)"
            ),
            "error sending request for url (/api/v1/users)"
        );
    }

    #[derive(Debug)]
    struct Outer(std::io::Error);
    impl std::fmt::Display for Outer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("outer failed")
        }
    }
    impl std::error::Error for Outer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn describes_the_cause_chain() {
        let error = Outer(std::io::Error::other("connect to \"10.0.0.1\" refused"));
        assert_eq!(
            describe_error(&error),
            "outer failed\n  caused by connect to \"…\" refused"
        );
    }
}
