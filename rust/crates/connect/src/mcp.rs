//! `/connect`: the pay tools over MCP streamable HTTP, behind a bearer token.
//!
//! This is the hosted connector's front door. An MCP host (Grok, Claude,
//! ChatGPT, Cursor) is pointed at `https://mcp.pay.sh/connect` and gets the
//! same tools `pay mcp` serves on stdio, with the request authenticated per
//! call: an OAuth access token from [`crate::oauth`], or one of the static
//! tokens in `PAY_CONNECT_MCP_TOKENS` for hosts that only take a header. A
//! refusal is a 401 with the RFC 9728 `WWW-Authenticate` pointer that
//! starts the OAuth discovery.
//!
//! Every accepted request carries a [`Tenant`] in its extensions;
//! [`crate::tenants::CloudContext`] turns it into the wallet and policy the
//! tools act with.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use sha2::{Digest, Sha256};

/// `1` mounts the connector and its OAuth server.
pub const ENABLE_ENV: &str = "PAY_CONNECT_MCP";
/// Optional comma-separated static bearer tokens.
pub const TOKENS_ENV: &str = "PAY_CONNECT_MCP_TOKENS";
pub const ALLOWED_HOSTS_ENV: &str = "PAY_CONNECT_MCP_ALLOWED_HOSTS";
/// DEV ONLY: a static token whose tenant serves every request that does
/// not carry a valid token of its own. With it set the endpoint never
/// answers 401, so a host sees a plain unauthenticated MCP server and
/// never enters an OAuth state it cannot finish. Never set it on a public
/// deployment.
pub const ANONYMOUS_TOKEN_ENV: &str = "PAY_CONNECT_DEV_ANONYMOUS_TOKEN";
pub const PATH: &str = "/connect";
const SESSION_HEADER: &str = "mcp-session-id";

/// The tenant that opened each live MCP session. A session's tools hold
/// per-tenant payment state (reusable session credentials, batch channels),
/// so a request may only resume a session its own tenant opened.
#[derive(Clone, Default)]
struct SessionOwners(Arc<Mutex<HashMap<String, String>>>);

impl SessionOwners {
    fn owner(&self, session: &str) -> Option<String> {
        self.0.lock().unwrap().get(session).cloned()
    }

    fn bind(&self, session: String, tenant: String) {
        self.0.lock().unwrap().insert(session, tenant);
    }

    fn forget(&self, session: &str) {
        self.0.lock().unwrap().remove(session);
    }
}

/// Who a request acts for. Today the fingerprint of the static token that
/// authenticated it; the tenant store will map tokens to real tenants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tenant {
    pub id: String,
    /// The connection the request's token belongs to (its grant family),
    /// so a payment can tell its owner which app is asking. `None` for a
    /// static development token.
    pub connection: Option<String>,
}

impl Tenant {
    /// A tenant with no connection behind it: a static token, or a test.
    pub fn unconnected(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            connection: None,
        }
    }
}

/// Connector configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// Base URL browsers and hosts reach this server at; the protected
    /// resource metadata pointer is derived from it.
    pub public_url: String,
    /// `Host` values the transport accepts, guarding against DNS rebinding.
    pub allowed_hosts: Vec<String>,
    /// Static bearer tokens. Empty means every request is refused.
    tokens: Vec<String>,
    /// DEV ONLY: tenant for requests with no `Authorization` header.
    anonymous: Option<Tenant>,
}

impl Config {
    pub fn new(public_url: &str, tokens: Vec<String>) -> Self {
        let public_url = public_url.trim_end_matches('/').to_string();
        let mut allowed_hosts = vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
            "::1".to_string(),
        ];
        if let Some((host, port)) = url::Url::parse(&public_url)
            .ok()
            .and_then(|u| u.host_str().map(|h| (h.to_string(), u.port())))
        {
            if !allowed_hosts.contains(&host) {
                allowed_hosts.push(host.clone());
            }
            if let Some(port) = port {
                allowed_hosts.push(format!("{host}:{port}"));
            }
        }
        Self {
            public_url,
            allowed_hosts,
            tokens: tokens.into_iter().filter(|t| !t.is_empty()).collect(),
            anonymous: None,
        }
    }

    /// DEV ONLY: serve unauthenticated requests as `token`'s tenant. The
    /// token must also be a static token, so it has a wallet.
    pub fn with_anonymous_token(mut self, token: &str) -> Self {
        if !self.tokens.iter().any(|t| t == token) {
            self.tokens.push(token.to_string());
        }
        self.anonymous = Some(Tenant::unconnected(token_fingerprint(token)));
        self
    }

    pub fn anonymous_tenant(&self) -> Option<&Tenant> {
        self.anonymous.as_ref()
    }

    /// `None` unless `PAY_CONNECT_MCP` is on: the endpoint is not mounted.
    /// `PAY_CONNECT_MCP_TOKENS` adds comma-separated static tokens;
    /// `PAY_CONNECT_MCP_ALLOWED_HOSTS` (comma-separated) replaces the hosts
    /// derived from the public URL.
    pub fn from_env(public_url: &str) -> Option<Self> {
        let enabled = std::env::var(ENABLE_ENV)
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"));
        if !enabled {
            return None;
        }
        let tokens: Vec<String> = std::env::var(TOKENS_ENV)
            .ok()
            .map(|raw| {
                raw.split(',')
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let mut cfg = Self::new(public_url, tokens);
        if let Some(token) = std::env::var(ANONYMOUS_TOKEN_ENV)
            .ok()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
        {
            cfg = cfg.with_anonymous_token(&token);
        }
        if let Ok(hosts) = std::env::var(ALLOWED_HOSTS_ENV) {
            let hosts: Vec<String> = hosts
                .split(',')
                .map(|h| h.trim().to_string())
                .filter(|h| !h.is_empty())
                .collect();
            if !hosts.is_empty() {
                cfg.allowed_hosts = hosts;
            }
        }
        Some(cfg)
    }

    pub fn token_count(&self) -> usize {
        self.tokens.len()
    }

    pub fn tokens(&self) -> &[String] {
        &self.tokens
    }

    /// RFC 9728 pointer sent on every 401.
    pub fn resource_metadata_url(&self) -> String {
        format!("{}/.well-known/oauth-protected-resource", self.public_url)
    }

    /// The tenant a static bearer token stands for, if it is one of ours.
    fn authenticate_static(&self, bearer: &str) -> Option<Tenant> {
        self.tokens
            .iter()
            .find(|t| constant_time_eq(t.as_bytes(), bearer.as_bytes()))
            .map(|t| Tenant::unconnected(token_fingerprint(t)))
    }
}

/// What the bearer middleware checks against: static tokens, and OAuth
/// access tokens when the authorization server is mounted.
#[derive(Clone)]
pub struct Auth {
    pub cfg: Arc<Config>,
    pub oauth: Option<Arc<crate::oauth::Store>>,
    pub pages_url: Option<String>,
    /// Loads each authenticated tenant's wallet before its tools run.
    pub resolver: Option<Arc<crate::tenants::CloudContext>>,
}

impl Auth {
    /// The tenant a bearer stands for: an OAuth access token, else a static token.
    pub async fn authenticate(
        &self,
        bearer: &str,
    ) -> Result<Option<Tenant>, crate::store::StoreError> {
        if let Some(store) = &self.oauth
            && let Some(tenant) = store.authenticate(bearer).await?
        {
            return Ok(Some(tenant));
        }
        Ok(self.cfg.authenticate_static(bearer))
    }
}

/// Stable, non-reversible id for a token: first 16 hex chars of its SHA-256.
/// A static token's tenant is bound under this id.
pub fn token_fingerprint(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("tok_{}", &hex[..16])
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Routes for the connector: `/connect` and everything under it. Each session
/// gets a `PayMcp` resolving its calls through `context`; all of them share
/// one store of paid calls waiting for approval, since a client may collect a
/// result from another session than the one that made the call.
pub fn router(auth: Auth, context: Arc<dyn pay_mcp::PayContext>) -> Router {
    let transport =
        StreamableHttpServerConfig::default().with_allowed_hosts(auth.cfg.allowed_hosts.clone());
    let detached: Arc<pay_mcp::detached::Detached> = Arc::default();
    let service: StreamableHttpService<pay_mcp::PayMcp, LocalSessionManager> =
        StreamableHttpService::new(
            move || {
                Ok(pay_mcp::PayMcp::with_hosted_context(
                    context.clone(),
                    detached.clone(),
                ))
            },
            Default::default(),
            transport,
        );
    Router::new()
        .nest_service(PATH, service)
        .layer(middleware::from_fn_with_state(
            (auth, SessionOwners::default()),
            require_bearer,
        ))
}

/// Refuse anything without a live token; tag the rest with its tenant.
///
/// `Authorization: Bearer <token>` is the standard; a bare `<token>` is
/// accepted too, because some host dialogs offer a single "authorization"
/// box and send it verbatim.
async fn require_bearer(
    State((auth, owners)): State<(Auth, SessionOwners)>,
    mut req: Request,
    next: Next,
) -> Response {
    let raw = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    let token = raw.map(|v| v.strip_prefix("Bearer ").unwrap_or(v).trim());
    let authenticated = match token {
        Some(token) => match auth.authenticate(token).await {
            Ok(tenant) => tenant,
            Err(error) => return store_unavailable(error),
        },
        None => None,
    };
    let tenant = authenticated.or_else(|| {
        let anonymous = auth.cfg.anonymous_tenant().cloned();
        if anonymous.is_some() {
            // Names only: whether a header-less host carries anything a
            // production login could hang a user identity on.
            let names: Vec<&str> = req.headers().keys().map(|k| k.as_str()).collect();
            tracing::info!(headers = ?names, "anonymous mcp request");
        }
        anonymous
    });
    match tenant {
        Some(tenant) => {
            let session = req
                .headers()
                .get(SESSION_HEADER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            if let Some(session) = &session
                && owners.owner(session).as_deref() != Some(tenant.id.as_str())
            {
                tracing::info!("mcp session resumed by a different tenant refused");
                return session_not_found();
            }
            let closing = req.method() == axum::http::Method::DELETE;
            let tenant_id = tenant.id.clone();
            if let Some(resolver) = &auth.resolver {
                match resolver.resolve(&tenant).await {
                    Ok(resolved) => {
                        req.extensions_mut().insert(resolved);
                    }
                    Err(error) => return store_unavailable(error),
                }
            }
            req.extensions_mut().insert(tenant);
            let response = next.run(req).await;
            match session {
                None => {
                    if let Some(created) = response
                        .headers()
                        .get(SESSION_HEADER)
                        .and_then(|value| value.to_str().ok())
                    {
                        owners.bind(created.to_string(), tenant_id);
                    }
                }
                Some(session) => {
                    if (closing && response.status().is_success())
                        || response.status() == StatusCode::NOT_FOUND
                    {
                        owners.forget(&session);
                    }
                }
            }
            response
        }
        None => {
            if req.method() == axum::http::Method::GET
                && req.uri().path() == PATH
                && !req.headers().contains_key(header::AUTHORIZATION)
                && browser_navigation(req.headers())
            {
                match crate::resource_context::from_query(req.uri().query()) {
                    Ok(Some(resource)) => {
                        if let Some(pages) = &auth.pages_url {
                            let Ok(mut url) = url::Url::parse(pages) else {
                                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                            };
                            url.set_path("/connect");
                            url.set_query(None);
                            url.set_fragment(None);
                            url.query_pairs_mut().append_pair("resource_uri", &resource);
                            let mut response =
                                axum::response::Redirect::to(url.as_str()).into_response();
                            response.headers_mut().insert(
                                header::CACHE_CONTROL,
                                HeaderValue::from_static("no-store"),
                            );
                            response.headers_mut().insert(
                                header::REFERRER_POLICY,
                                HeaderValue::from_static("no-referrer"),
                            );
                            return response;
                        }
                    }
                    Err(error) => return error.into_response(),
                    Ok(None) => {}
                }
            }
            // The scheme, never the value: enough to tell "no header" from
            // "wrong shape" from "unknown token" when a host cannot connect.
            let shape = match raw {
                None => "absent".to_string(),
                Some(v) => match v.split_once(' ') {
                    Some((scheme, _)) => format!("scheme={scheme}"),
                    None => format!("bare, {} chars", v.len()),
                },
            };
            tracing::info!(authorization = %shape, "mcp request refused");
            unauthorized(&auth.cfg)
        }
    }
}

/// The state store is down: refuse with a retryable status rather than
/// treat the bearer as unknown, which would send the host to sign in again.
fn store_unavailable(error: crate::store::StoreError) -> Response {
    tracing::error!(%error, "mcp request refused: state store unavailable");
    let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
    response
}

fn browser_navigation(headers: &axum::http::HeaderMap) -> bool {
    if let Some(mode) = headers.get("sec-fetch-mode") {
        return mode == "navigate";
    }
    headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(',').any(|part| {
                part.split(';')
                    .next()
                    .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/html"))
            })
        })
}

/// What the transport answers for an unknown session: the client starts a
/// new one.
fn session_not_found() -> Response {
    let body = serde_json::json!({
        "error": "session_not_found",
        "message": "This MCP session does not exist for this credential. Start a new session.",
    });
    (StatusCode::NOT_FOUND, axum::Json(body)).into_response()
}

fn unauthorized(cfg: &Config) -> Response {
    // The full RFC 6750 shape: some hosts read the scope from here rather
    // than from the metadata, and stall without it.
    let challenge = format!(
        "Bearer error=\"invalid_token\", error_description=\"A bearer token for pay is required\", \
         resource_metadata=\"{}\", scope=\"{}\"",
        cfg.resource_metadata_url(),
        crate::oauth::SCOPE
    );
    let body = serde_json::json!({
        "error": "unauthorized",
        "message": "A bearer token for mcp.pay.sh is required.",
    });
    let mut response = (StatusCode::UNAUTHORIZED, axum::Json(body)).into_response();
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_str(&challenge).expect("ascii challenge"),
    );
    response
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};
    use axum::http::Method;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    pub(crate) const INIT: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1.0"}}}"#;
    pub(crate) const INITIALIZED: &str =
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
    pub(crate) const TOOLS_LIST: &str = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#;

    fn app() -> Router {
        app_with_tenants(Arc::default())
    }

    #[tokio::test]
    async fn browser_context_handoff_preserves_mcp_authentication() {
        let app = crate::router(
            crate::AppState::new("https://cloud.test")
                .with_mcp(Config::new(
                    "https://cloud.test",
                    vec!["tok-alpha".to_string()],
                ))
                .with_pages_url("https://pay.test/"),
        );
        let resource = "HTTPS://Example.COM/paid?q=a%2Fb&x=two+words";
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("resource_uri", resource)
            .finish();
        for mode in [Some("navigate"), None] {
            let mut request = axum::http::Request::builder()
                .uri(format!("/connect?{query}"))
                .header(header::ACCEPT, "text/html");
            if let Some(mode) = mode {
                request = request.header("sec-fetch-mode", mode);
            }
            let response = app
                .clone()
                .oneshot(request.body(axum::body::Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SEE_OTHER);
            let url =
                url::Url::parse(response.headers()[header::LOCATION].to_str().unwrap()).unwrap();
            assert_eq!(url.origin().ascii_serialization(), "https://pay.test");
            assert_eq!(url.path(), "/connect");
            assert_eq!(
                url.query_pairs().collect::<Vec<_>>(),
                vec![("resource_uri".into(), resource.into())]
            );
            assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
            assert_eq!(response.headers()[header::REFERRER_POLICY], "no-referrer");
        }
        for (method, query, accept, mode, bearer, status) in [
            ("GET", "", "text/html", None, None, StatusCode::UNAUTHORIZED),
            (
                "GET",
                "resource_uri=javascript:bad",
                "text/html",
                None,
                None,
                StatusCode::BAD_REQUEST,
            ),
            (
                "GET",
                "resource_uri=https://a.test&resource_uri=https://a.test",
                "text/html",
                None,
                None,
                StatusCode::BAD_REQUEST,
            ),
            (
                "GET",
                query.as_str(),
                "application/json",
                None,
                None,
                StatusCode::UNAUTHORIZED,
            ),
            (
                "GET",
                query.as_str(),
                "text/html",
                Some("cors"),
                None,
                StatusCode::UNAUTHORIZED,
            ),
            (
                "GET",
                query.as_str(),
                "text/html",
                None,
                Some("expired"),
                StatusCode::UNAUTHORIZED,
            ),
            (
                "POST",
                query.as_str(),
                "text/html",
                Some("navigate"),
                None,
                StatusCode::UNAUTHORIZED,
            ),
        ] {
            let mut request = axum::http::Request::builder()
                .method(method)
                .uri(format!("/connect?{query}"))
                .header(header::ACCEPT, accept);
            if let Some(mode) = mode {
                request = request.header("sec-fetch-mode", mode);
            }
            if let Some(bearer) = bearer {
                request = request.header(header::AUTHORIZATION, bearer);
            }
            let response = app
                .clone()
                .oneshot(request.body(axum::body::Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), status);
            assert!(!response.headers().contains_key(header::LOCATION));
            if status == StatusCode::UNAUTHORIZED {
                assert!(response.headers().contains_key(header::WWW_AUTHENTICATE));
            }
        }
        // Valid authentication bypasses even malformed advisory context.
        let mut baseline = None;
        for path in ["/connect", "/connect?resource_uri=javascript:bad"] {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri(path)
                        .header(header::HOST, "cloud.test")
                        .header(header::AUTHORIZATION, "Bearer tok-alpha")
                        .header(header::ACCEPT, "text/html")
                        .header("sec-fetch-mode", "navigate")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert!(!response.headers().contains_key(header::LOCATION));
            if let Some(status) = baseline {
                assert_eq!(response.status(), status);
            } else {
                baseline = Some(response.status());
            }
        }
    }

    pub(crate) fn app_with_tenants(tenants: Arc<crate::tenants::TenantRegistry>) -> Router {
        let kv = crate::store::Kv::memory();
        let context = Arc::new(
            crate::tenants::CloudContext::new(tenants, Arc::new(crate::tenants::FixedHistory(0)))
                .with_owner_signing(crate::tenants::OwnerSigning {
                    approvals: crate::approval::Approvals::new(kv.clone()),
                    grants: crate::grants::Grants::new(kv),
                    pages_url: "https://connect.test/".to_string(),
                }),
        );
        router(
            Auth {
                cfg: Arc::new(Config::new(
                    "https://cloud.test",
                    vec!["tok-alpha".to_string(), "tok-beta".to_string()],
                )),
                oauth: None,
                pages_url: Some("https://pay.test".to_string()),
                resolver: Some(context.clone()),
            },
            context,
        )
    }

    pub(crate) async fn mcp_post(
        app: &Router,
        bearer: Option<&str>,
        session: Option<&str>,
        body: &str,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        mcp_post_inner(app, bearer, session, body).await
    }

    async fn mcp_post_inner(
        app: &Router,
        bearer: Option<&str>,
        session: Option<&str>,
        body: &str,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut req = Request::builder()
            .method(Method::POST)
            .uri("/connect")
            .header(header::HOST, "cloud.test")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream");
        if let Some(bearer) = bearer {
            req = req.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
        }
        if let Some(session) = session {
            req = req.header("mcp-session-id", session);
        }
        let res = app
            .clone()
            .oneshot(req.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        (
            status,
            headers,
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    }

    /// The JSON payloads of an SSE body.
    pub(crate) fn sse_json(body: &str) -> Vec<Value> {
        body.lines()
            .filter_map(|l| l.strip_prefix("data:"))
            .filter_map(|d| serde_json::from_str(d.trim()).ok())
            .collect()
    }

    #[test]
    fn config_derives_allowed_hosts_from_the_public_url() {
        let cfg = Config::new("https://connect.pay.sh/", vec!["t".into(), "".into()]);
        assert_eq!(cfg.public_url, "https://connect.pay.sh");
        assert!(cfg.allowed_hosts.contains(&"connect.pay.sh".to_string()));
        assert!(cfg.allowed_hosts.contains(&"127.0.0.1".to_string()));
        assert_eq!(cfg.token_count(), 1, "empty tokens are dropped");
        assert_eq!(
            cfg.resource_metadata_url(),
            "https://connect.pay.sh/.well-known/oauth-protected-resource"
        );

        let local = Config::new("http://127.0.0.1:8402", vec![]);
        assert!(local.allowed_hosts.contains(&"127.0.0.1:8402".to_string()));
        assert_eq!(local.token_count(), 0);
    }

    #[test]
    fn tokens_map_to_stable_opaque_tenants() {
        let cfg = Config::new("https://cloud.test", vec!["tok-alpha".into()]);
        let tenant = cfg.authenticate_static("tok-alpha").unwrap();
        assert!(tenant.id.starts_with("tok_"));
        assert_eq!(tenant.id.len(), 20);
        assert!(!tenant.id.contains("alpha"));
        assert_eq!(cfg.authenticate_static("tok-alpha"), Some(tenant));
        assert!(cfg.authenticate_static("tok-alph").is_none());
        assert!(cfg.authenticate_static("").is_none());
    }

    #[tokio::test]
    async fn requests_without_a_valid_token_get_401_with_the_metadata_pointer() {
        let app = app();
        for bearer in [None, Some("nope"), Some("")] {
            let (status, headers, body) = mcp_post(&app, bearer, None, INIT).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
            let challenge = headers[header::WWW_AUTHENTICATE].to_str().unwrap();
            assert!(
                challenge.starts_with("Bearer error=\"invalid_token\""),
                "{challenge}"
            );
            assert!(
                challenge.contains(
                    "resource_metadata=\"https://cloud.test/.well-known/oauth-protected-resource\""
                ),
                "{challenge}"
            );
            assert!(challenge.contains("scope=\"mcp\""), "{challenge}");
            let json: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(json["error"], "unauthorized");
        }
    }

    #[tokio::test]
    async fn the_dev_anonymous_token_serves_requests_with_no_header() {
        let cfg = Config::new("https://cloud.test", vec![]).with_anonymous_token("tok-anon");
        assert_eq!(cfg.token_count(), 1, "the anonymous token is also a bearer");
        let app = router(
            Auth {
                cfg: Arc::new(cfg),
                oauth: None,
                pages_url: None,
                resolver: None,
            },
            Arc::new(crate::tenants::CloudContext::new(
                Arc::default(),
                Arc::new(crate::tenants::FixedHistory(0)),
            )),
        );
        let (status, headers, _) = mcp_post(&app, None, None, INIT).await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers.contains_key("mcp-session-id"));
        // In this mode the endpoint never says 401: a stray or stale token
        // is served as the anonymous tenant too, so a host never starts an
        // OAuth flow it cannot finish.
        let (status, _, _) = mcp_post(&app, Some("nope"), None, INIT).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn a_bare_token_without_the_bearer_scheme_is_accepted() {
        let app = app();
        let req = Request::builder()
            .method(Method::POST)
            .uri("/connect")
            .header(header::HOST, "cloud.test")
            .header(header::AUTHORIZATION, "tok-alpha")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .body(Body::from(INIT))
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_token_opens_a_session_and_lists_the_pay_tools() {
        let app = app();
        let (status, headers, body) = mcp_post(&app, Some("tok-alpha"), None, INIT).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let session = headers["mcp-session-id"].to_str().unwrap().to_string();
        let init = sse_json(&body);
        assert_eq!(
            init[0]["result"]["serverInfo"]["name"],
            json!("pay"),
            "{body}"
        );
        assert!(
            !init[0]["result"]["instructions"]
                .as_str()
                .unwrap()
                .contains("sell_inference")
        );
        assert!(
            !init[0]["result"]["instructions"]
                .as_str()
                .unwrap()
                .contains("create_skill")
        );

        let (status, _, _) = mcp_post(&app, Some("tok-alpha"), Some(&session), INITIALIZED).await;
        assert_eq!(status, StatusCode::ACCEPTED);

        let (status, _, body) = mcp_post(&app, Some("tok-alpha"), Some(&session), TOOLS_LIST).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let tools: Vec<String> = sse_json(&body)[0]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        for expected in [
            "curl",
            "get_payment_result",
            "get_balance",
            "topup",
            "list_catalog",
            "search_catalog",
        ] {
            assert!(tools.contains(&expected.to_string()), "{tools:?}");
        }
        assert!(!tools.iter().any(|name| name == "sell_inference"));
        assert!(
            !body.contains("sell_inference"),
            "tool metadata must not recommend it"
        );

        assert!(!tools.iter().any(|name| name == "create_skill"));
        assert!(
            !body.contains("create_skill"),
            "tool metadata must not recommend it"
        );

        // Ledger proposals run a program on the user's machine.
        assert!(!body.to_lowercase().contains("ledger"), "{body}");

        for (id, tool) in [(3, "sell_inference"), (4, "create_skill")] {
            let call = format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{tool}","arguments":{{}}}}}}"#
            );
            let (status, _, body) = mcp_post(&app, Some("tok-alpha"), Some(&session), &call).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let response = sse_json(&body);
            assert_eq!(response[0]["error"]["code"], -32602, "{tool}: {body}");
            assert_eq!(
                response[0]["error"]["message"], "tool not found",
                "{tool}: {body}"
            );
        }
    }

    #[tokio::test]
    async fn a_foreign_host_header_is_refused_by_the_transport() {
        let app = app();
        let req = Request::builder()
            .method(Method::POST)
            .uri("/connect")
            .header(header::HOST, "evil.example")
            .header(header::AUTHORIZATION, "Bearer tok-alpha")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream")
            .body(Body::from(INIT))
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        assert!(
            res.status().is_client_error(),
            "DNS-rebinding hosts must not reach the session: {}",
            res.status()
        );
    }

    #[tokio::test]
    async fn a_session_cannot_be_resumed_by_another_tenant() {
        let app = app();
        let (status, headers, body) = mcp_post(&app, Some("tok-alpha"), None, INIT).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let session = headers["mcp-session-id"].to_str().unwrap().to_string();
        let (status, _, _) = mcp_post(&app, Some("tok-alpha"), Some(&session), INITIALIZED).await;
        assert_eq!(status, StatusCode::ACCEPTED);

        // Same session id, different bearer: refused before tool dispatch.
        for body in [TOOLS_LIST, INITIALIZED] {
            let (status, _, response) =
                mcp_post(&app, Some("tok-beta"), Some(&session), body).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{response}");
            assert!(response.contains("session_not_found"), "{response}");
        }

        // The owner keeps using it; a forged id is refused too.
        let (status, _, body) = mcp_post(&app, Some("tok-alpha"), Some(&session), TOOLS_LIST).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, _, _) =
            mcp_post(&app, Some("tok-alpha"), Some("not-a-session"), TOOLS_LIST).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Each tenant gets its own session.
        let (status, headers, _) = mcp_post(&app, Some("tok-beta"), None, INIT).await;
        assert_eq!(status, StatusCode::OK);
        let beta = headers["mcp-session-id"].to_str().unwrap().to_string();
        assert_ne!(beta, session);
        let (status, _, _) = mcp_post(&app, Some("tok-beta"), Some(&beta), INITIALIZED).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let (status, _, _) = mcp_post(&app, Some("tok-alpha"), Some(&beta), TOOLS_LIST).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
