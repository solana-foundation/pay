//! Plain-text files under `/.well-known/` that this host serves from
//! configuration, such as the domain-verification files connector
//! directories fetch to prove the Solana Foundation runs it (Meta's Muse:
//! `muse-challenge/<token>` holding `muse-challenge=<token>`).
//!
//! [`WELL_KNOWN_ENV`] holds a JSON object from a path under `/.well-known/`
//! to the file's exact contents, so a new file needs a configuration change,
//! not a code change. Only the configured paths are served, each with
//! exactly its configured contents: echoing a token taken from a request
//! would let anyone verify this host for their own account.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::http::{HeaderValue, header};
use axum::response::IntoResponse;
use axum::routing::get;

/// JSON object of path (under `/.well-known/`) to file contents.
pub const WELL_KNOWN_ENV: &str = "PAY_CONNECT_WELL_KNOWN";

/// Verification files are a handful at most; more is a mistake.
const FILES_MAX: usize = 32;
/// Longest path accepted: a name and a 64-character token fit with room.
const PATH_CHARACTERS_MAX: usize = 256;
/// Verification files are a line of text.
const CONTENTS_BYTES_MAX: usize = 4096;

/// Paths pay-connect's own routes serve (the OAuth metadata in `lib.rs`).
/// A configured file there would shadow them, and axum refuses the overlap.
const RESERVED_PREFIXES: &[&str] = &[
    "oauth-authorization-server",
    "oauth-protected-resource",
    "openid-configuration",
];

/// The configured files, validated once at startup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WellKnownFiles(BTreeMap<String, Arc<str>>);

impl WellKnownFiles {
    /// The files in `value`, the JSON of [`WELL_KNOWN_ENV`]. Unset or empty
    /// means none; anything malformed is an error, so a bad configuration
    /// stops the deploy instead of silently serving nothing.
    pub fn parse(value: Option<&str>) -> Result<Self, String> {
        let Some(json) = value.map(str::trim).filter(|json| !json.is_empty()) else {
            return Ok(Self::default());
        };
        let entries: BTreeMap<String, String> = serde_json::from_str(json).map_err(|error| {
            format!("{WELL_KNOWN_ENV} is not a JSON object of strings: {error}")
        })?;
        if entries.len() > FILES_MAX {
            return Err(format!(
                "{WELL_KNOWN_ENV} lists {} files, more than {FILES_MAX}",
                entries.len()
            ));
        }
        let mut files = BTreeMap::new();
        for (path, contents) in entries {
            check_path(&path)?;
            if contents.trim().is_empty() || contents.len() > CONTENTS_BYTES_MAX {
                return Err(format!(
                    "{WELL_KNOWN_ENV}: {path} needs 1 to {CONTENTS_BYTES_MAX} bytes of contents"
                ));
            }
            files.insert(path, Arc::from(contents.as_str()));
        }
        Ok(Self(files))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// One route per file, answering its contents as plain text.
    pub fn routes<S: Clone + Send + Sync + 'static>(&self) -> Router<S> {
        self.0
            .iter()
            .fold(Router::new(), |router, (path, contents)| {
                let contents = contents.clone();
                router.route(
                    &format!("/.well-known/{path}"),
                    get(move || {
                        let contents = contents.clone();
                        async move {
                            (
                                [(
                                    header::CONTENT_TYPE,
                                    HeaderValue::from_static("text/plain; charset=utf-8"),
                                )],
                                contents.to_string(),
                            )
                                .into_response()
                        }
                    }),
                )
            })
    }
}

/// A path is segments of letters, digits, `-`, `_` and `.`, joined by `/`:
/// nothing axum would read as a parameter, nothing that climbs out of
/// `/.well-known/`, and nothing pay-connect already serves.
fn check_path(path: &str) -> Result<(), String> {
    let invalid = |why: &str| Err(format!("{WELL_KNOWN_ENV}: \"{path}\" {why}"));
    if path.is_empty() || path.len() > PATH_CHARACTERS_MAX {
        return invalid("must be 1 to 256 characters");
    }
    for segment in path.split('/') {
        let is_name = !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if !is_name {
            return invalid("must be names of letters, digits, '-', '_' and '.' joined by '/'");
        }
    }
    if RESERVED_PREFIXES
        .iter()
        .any(|reserved| path.starts_with(reserved))
    {
        return invalid("is served by pay-connect itself");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    const TOKEN: &str = "015bc171ff1e371ee2db37baf0a9c6c3f14e99490ff8c2891222fd6edd6f463f";

    fn muse() -> String {
        format!(
            r#"{{"muse-challenge/{TOKEN}": "muse-challenge={TOKEN}", "openai-apps-challenge": "sRKbd9c"}}"#
        )
    }

    async fn get_path(app: Router, path: &str) -> (StatusCode, String, Option<String>) {
        let reply = app
            .oneshot(Request::get(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = reply.status();
        let content_type = reply
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|value| value.to_str().unwrap().to_string());
        let body = to_bytes(reply.into_body(), CONTENTS_BYTES_MAX)
            .await
            .unwrap();
        (
            status,
            String::from_utf8(body.to_vec()).unwrap(),
            content_type,
        )
    }

    #[tokio::test]
    async fn each_configured_file_is_served_as_plain_text() {
        let files = WellKnownFiles::parse(Some(&muse())).expect("valid");
        assert_eq!(files.len(), 2);
        let (status, body, content_type) = get_path(
            files.routes(),
            &format!("/.well-known/muse-challenge/{TOKEN}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, format!("muse-challenge={TOKEN}"));
        assert_eq!(content_type.as_deref(), Some("text/plain; charset=utf-8"));
        let (status, body, _) =
            get_path(files.routes(), "/.well-known/openai-apps-challenge").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "sRKbd9c");
    }

    /// Only configured paths answer, so no one can verify this host by
    /// asking for a token of their own.
    #[tokio::test]
    async fn an_unconfigured_path_is_not_found() {
        let files = WellKnownFiles::parse(Some(&muse())).expect("valid");
        for path in [
            "/.well-known/muse-challenge/deadbeef",
            "/.well-known/muse-challenge",
        ] {
            let (status, body, _) = get_path(files.routes(), path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            assert!(!body.contains("muse-challenge="), "{path}");
        }
    }

    #[test]
    fn unset_or_empty_serves_nothing() {
        for value in [None, Some(""), Some("  "), Some("{}")] {
            assert!(
                WellKnownFiles::parse(value).expect("valid").is_empty(),
                "{value:?}"
            );
        }
    }

    #[test]
    fn malformed_or_unsafe_configuration_is_refused() {
        let too_many: BTreeMap<String, String> = (0..=FILES_MAX)
            .map(|i| (format!("file-{i}"), "x".to_string()))
            .collect();
        let refused = [
            "not json".to_string(),
            r#"["muse-challenge"]"#.to_string(),
            r#"{"a": 1}"#.to_string(),
            r#"{"../etc/passwd": "x"}"#.to_string(),
            r#"{"a//b": "x"}"#.to_string(),
            r#"{"{token}": "x"}"#.to_string(),
            r#"{"a b": "x"}"#.to_string(),
            r#"{"oauth-protected-resource": "x"}"#.to_string(),
            r#"{"openid-configuration": "x"}"#.to_string(),
            r#"{"empty": "  "}"#.to_string(),
            format!(r#"{{"big": "{}"}}"#, "x".repeat(CONTENTS_BYTES_MAX + 1)),
            format!(r#"{{"{}": "x"}}"#, "a".repeat(PATH_CHARACTERS_MAX + 1)),
            serde_json::to_string(&too_many).unwrap(),
        ];
        for value in refused {
            assert!(WellKnownFiles::parse(Some(&value)).is_err(), "{value:.80}");
        }
    }

    /// The files merge into pay-connect's full router without overlapping
    /// its own `/.well-known/` routes (axum panics on an overlap).
    #[test]
    fn configured_files_merge_with_the_full_router() {
        let files = WellKnownFiles::parse(Some(&muse())).expect("valid");
        let _app =
            crate::router(crate::AppState::new("https://connect.test")).merge(files.routes());
    }
}
