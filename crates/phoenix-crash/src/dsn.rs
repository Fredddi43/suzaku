//! The address reports go to: a Sentry DSN, `https://<public key>@<host>/<project>`.

/// A parsed DSN. The key in it only allows sending events, so it may ship inside a build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dsn {
    pub(crate) key: String,
    pub(crate) endpoint: String,
    pub(crate) https: bool,
}

impl Dsn {
    /// Parses a DSN. `None` for anything malformed, so a typo in the build setting leaves crash
    /// reports off. Plain `http` is accepted for this machine only (tests).
    pub fn parse(raw: &str) -> Option<Self> {
        let url = reqwest::Url::parse(raw.trim()).ok()?;
        let https = match (url.scheme(), url.host_str()?) {
            ("https", _) => true,
            ("http", "127.0.0.1" | "localhost") => false,
            _ => return None,
        };
        let key = url.username();
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return None;
        }
        let (prefix, project) = url.path().trim_end_matches('/').rsplit_once('/')?;
        if project.is_empty() || !project.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let host = url.host_str()?;
        let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
        Some(Self {
            key: key.to_string(),
            endpoint: format!(
                "{}://{host}{port}{prefix}/api/{project}/envelope/",
                url.scheme()
            ),
            https,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_dsn_gives_the_envelope_endpoint() {
        let dsn = Dsn::parse("https://abc123@o1.ingest.de.sentry.io/456").unwrap();
        assert_eq!(dsn.key, "abc123");
        assert_eq!(
            dsn.endpoint,
            "https://o1.ingest.de.sentry.io/api/456/envelope/"
        );
        let nested = Dsn::parse("https://abc@errors.example.com:8443/sentry/7/").unwrap();
        assert_eq!(
            nested.endpoint,
            "https://errors.example.com:8443/sentry/api/7/envelope/"
        );
    }

    #[test]
    fn anything_else_is_no_dsn() {
        for raw in [
            "",
            "   ",
            "not a url",
            "https://o1.ingest.sentry.io/456",
            "https://abc@o1.ingest.sentry.io/",
            "https://abc@o1.ingest.sentry.io/project",
            "http://abc@o1.ingest.sentry.io/456",
            "ftp://abc@o1.ingest.sentry.io/456",
        ] {
            assert_eq!(Dsn::parse(raw), None, "{raw:?}");
        }
    }
}
