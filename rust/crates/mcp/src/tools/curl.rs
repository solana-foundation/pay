#![allow(deprecated)] // Keep serving roots to legacy MCP clients during version negotiation.

use base64::{Engine, engine::general_purpose};
use pay_core::client::fetch::{RedirectPolicy, RequestBody};
use rmcp::model::{CallToolResult, ContentBlock as Content, Resource as RawResource, Root};
use rmcp::schemars;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::context::LocalFiles;

/// Reusable MPP session authorizations for one MCP server connection.
///
/// The `PayMcp` instance is created for one stdio MCP connection. Keys are
/// normalized HTTP method-and-path routes so sessions cannot cross providers,
/// accounts, or metered endpoints.
/// The mutex intentionally serializes session-backed requests: an operator
/// meters each use against one channel's remaining capacity.
#[derive(Default)]
pub(crate) struct SessionCache {
    authority_operations: crate::authority::Operations,
    authorizations: Mutex<HashMap<String, String>>,
    request_lock: Mutex<()>,
    /// Open x402 `batch-settlement` channels for this connection.
    ///
    /// Batch-settlement is stateful in the same way an MPP session is: one
    /// escrow channel backs many requests and the client tracks the cumulative
    /// amount the server has confirmed charging. Holding it here lets a
    /// long-lived MCP connection reuse one channel instead of opening a new
    /// channel per request. It currently tops up one request at a time.
    pub(crate) batch_channels: pay_core::client::batch::BatchChannelCache,
}

impl SessionCache {
    fn authorization(&self, origin: &str) -> Option<String> {
        self.authorizations.lock().ok()?.get(origin).cloned()
    }

    fn store(&self, origin: String, authorization: String) {
        if let Ok(mut authorizations) = self.authorizations.lock() {
            authorizations.insert(origin, authorization);
        }
    }

    fn remove(&self, origin: &str) {
        if let Ok(mut authorizations) = self.authorizations.lock() {
            authorizations.remove(origin);
        }
    }
}

/// Return the gateway route that owns an MPP session authorization.
///
/// Query parameters are excluded because the gateway resolves session pricing
/// by the configured HTTP method and path. Including the method avoids the
/// server's session-credential path fallback sharing a channel with another
/// operation that happens to use the same path.
fn session_cache_key(
    payer: &str,
    method: &str,
    resource_url: &str,
) -> Result<String, pay_core::Error> {
    let origin = pay_core::session::canonical_session_origin(resource_url)?;
    let url = reqwest::Url::parse(resource_url)
        .map_err(|error| pay_core::Error::Mpp(format!("invalid MPP session URL: {error}")))?;
    Ok(format!("{payer} {method} {origin}{}", url.path()))
}

/// The wallet a call pays from, partitioning reusable session credentials so
/// one payer's authorization is never attached to another payer's request.
fn session_payer(
    store: &dyn pay_core::accounts::AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
) -> String {
    let network = network_override.unwrap_or(pay_core::accounts::MAINNET_NETWORK);
    let Ok(accounts) = store.load() else {
        return String::new();
    };
    let account = match account_override {
        Some(name) => accounts.named_account_for_network(network, name),
        None => accounts
            .account_for_network(network)
            .map(|(_, account)| account),
    };
    account
        .and_then(|account| account.pubkey.clone())
        .unwrap_or_default()
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Params {
    #[schemars(
        description = "Stable caller-scoped operation ID. Required only when the server enables an external spending authority; only an explicit authority rejection before execution permits an identical request to retry."
    )]
    pub operation_id: Option<String>,
    #[schemars(description = "The URL to fetch (e.g. https://api.example.com/data)")]
    pub url: String,
    #[schemars(description = "HTTP method. Defaults to GET.")]
    pub method: Option<String>,
    #[schemars(
        description = "Request headers as key-value pairs (e.g. {\"Accept\": \"application/json\"}). Pay adds payment credentials itself."
    )]
    pub headers: Option<std::collections::HashMap<String, String>>,
    #[schemars(
        description = "Request body for POST/PUT/PATCH. Pass either a string or a JSON value; JSON values are serialized before sending and validated locally against cached Pay catalog OpenAPI schemas when available."
    )]
    pub body: Option<BodyParam>,
    #[schemars(
        description = "Local file to use as the request body. The path must be within an MCP client-declared filesystem root. Pay snapshots the file and asks the user to approve its size, method, and destination before sending it. Cannot be combined with body."
    )]
    pub body_file: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum BodyParam {
    Text(String),
    Json(Value),
}

impl JsonSchema for BodyParam {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "BodyParam".into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        // Schemars represents arbitrary JSON as the boolean schema `true`.
        // Some inference engines reject boolean tool schemas; `{}` has the
        // same accept-anything semantics and is broadly compatible.
        schemars::json_schema!({})
    }
}

impl BodyParam {
    fn into_string(self) -> Result<String, serde_json::Error> {
        match self {
            Self::Text(body) => Ok(body),
            Self::Json(value) => serde_json::to_string(&value),
        }
    }
}

/// Prepare request headers from params — auto-injects Accept and Content-Type.
pub fn prepare_headers(
    user_headers: &Option<std::collections::HashMap<String, String>>,
    has_body: bool,
) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = Vec::new();
    if let Some(h) = user_headers {
        for (k, v) in h {
            headers.push((k.clone(), v.clone()));
        }
    }
    if !headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("accept"))
    {
        headers.push(("Accept".to_string(), "application/json".to_string()));
    }
    if has_body
        && !headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("content-type"))
    {
        headers.push(("Content-Type".to_string(), "application/json".to_string()));
    }
    headers
}

fn prepare_headers_with_content_type(
    user_headers: &Option<std::collections::HashMap<String, String>>,
    default_content_type: Option<&str>,
) -> Vec<(String, String)> {
    let mut headers = prepare_headers(user_headers, false);
    if let Some(content_type) = default_content_type
        && !headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("content-type"))
    {
        headers.push(("Content-Type".to_string(), content_type.to_string()));
    }
    headers
}

fn normalize_http_method(method: Option<&str>) -> Result<String, String> {
    let method = method.unwrap_or("GET");
    if method.is_empty() || !method.bytes().all(is_http_token_byte) {
        return Err(format!(
            "Invalid HTTP method `{method}`. Use an HTTP token such as GET, POST, PUT, PATCH, or DELETE."
        ));
    }
    Ok(method.to_ascii_uppercase())
}

fn is_http_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(
            byte,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

pub async fn run(
    params: Params,
    peer: rmcp::Peer<rmcp::service::RoleServer>,
    session_cache: Arc<SessionCache>,
    scope: crate::context::CallScope,
    authority: Option<crate::authority::AuthorityBinding>,
) -> Result<CallToolResult, rmcp::ErrorData> {
    // First, before a body file is read or anything is sent or paid.
    if let Err(refusal) = check_reach(&scope, &params.url).await {
        return Ok(super::tool_error(refusal.message()));
    }
    if params.body.is_some() && params.body_file.is_some() {
        return Ok(super::tool_error(
            "Pass either `body` or `body_file`, not both.",
        ));
    }

    let method = match normalize_http_method(params.method.as_deref()) {
        Ok(method) => method,
        Err(error) => return Ok(super::tool_error(error)),
    };
    let is_file_body = params.body_file.is_some();
    let body_and_content_type = match (params.body, params.body_file) {
        (Some(body), None) => match body.into_string() {
            Ok(body) => (
                Some(RequestBody::text(body)),
                Some("application/json".to_string()),
            ),
            Err(error) => {
                return Ok(super::tool_error(format!(
                    "Failed to serialize request body: {error}"
                )));
            }
        },
        (None, Some(path)) => {
            let Some(files) = scope.local_files.as_ref() else {
                return Ok(super::tool_error(
                    "`body_file` is not available on this server: it has no access to your files. \
                     Pass the body inline with `body`.",
                ));
            };
            match approved_body_file(files, &peer, &path, &method, &params.url).await {
                Ok(body) => (Some(body.body), Some(body.content_type)),
                Err(error) => return Ok(super::tool_error(error)),
            }
        }
        (None, None) => (None, None),
        (Some(_), Some(_)) => unreachable!("body/body_file conflict returned above"),
    };
    let headers =
        prepare_headers_with_content_type(&params.headers, body_and_content_type.1.as_deref());
    let url = params.url;
    let body = body_and_content_type.0;
    let redirect_policy = if is_file_body {
        RedirectPolicy::None
    } else {
        RedirectPolicy::Follow
    };

    let files = scope.local_files.clone();
    let authority = match authority
        .map(|binding| {
            session_cache.authority_operations.start(
                binding,
                params.operation_id.as_deref(),
                &method,
                &url,
                &headers,
                body.as_ref(),
            )
        })
        .transpose()
    {
        Ok(authority) => authority,
        Err(error) => return Ok(pay_error_to_tool_result(error)),
    };
    let using_authority = authority.is_some();
    let response = tokio::task::spawn_blocking(move || {
        do_paid_fetch(
            &method,
            &url,
            &headers,
            body.as_ref(),
            redirect_policy,
            Some(peer),
            session_cache.as_ref(),
            &scope,
            authority.as_ref(),
        )
    })
    .await
    .map_err(|e| {
        rmcp::ErrorData::internal_error(
            if using_authority {
                "External spending authority: EXECUTION_INTERRUPTED".to_string()
            } else {
                e.to_string()
            },
            None,
        )
    })?;

    match response {
        Ok(response) => Ok(response.into_tool_result(files.as_ref())),
        Err(err) => Ok(pay_error_to_tool_result(err)),
    }
}

/// Refuse a URL outside the caller's [`crate::context::CurlReach`], using
/// the cached catalog (refreshed when stale, as `search_catalog` does).
async fn check_reach(
    scope: &crate::context::CallScope,
    url: &str,
) -> Result<(), crate::catalog_reach::Refusal> {
    // A catalog origin is admitted for the first request only; the hosted
    // transport is what keeps redirects on that origin.
    assert!(
        scope.curl_reach == crate::context::CurlReach::AnyUrl
            || scope.outbound_policy == pay_core::client::fetch::OutboundPolicy::PublicInternetOnly,
        "a catalog-only reach requires the public-only transport"
    );
    crate::catalog_reach::check(scope.curl_reach, url, || {
        pay_core::skills::load_skills_for(pay_core::ClientApp::Mcp)
    })
    .await
}

struct ApprovedBodyFile {
    body: RequestBody,
    content_type: String,
}

/// Resolve a local body file, obtain user approval, then snapshot the approved
/// file. A changed file is rejected rather than silently sent after approval.
async fn approved_body_file(
    _files: &crate::context::LocalFiles,
    peer: &rmcp::Peer<rmcp::service::RoleServer>,
    requested_path: &str,
    method: &str,
    url: &str,
) -> Result<ApprovedBodyFile, String> {
    // Filesystem roots remain necessary for body-file authorization on clients
    // that implement the current roots capability; rmcp marks the helper
    // deprecated while the protocol transition is underway.
    #[allow(deprecated)]
    let roots = peer
        .list_roots()
        .await
        .map_err(|error| format!("Could not obtain MCP filesystem roots: {error}"))?;
    let file = resolve_body_file_path(requested_path, &roots.roots)?;
    let destination = destination_label(url);
    let display_path = file.path.display().to_string();
    crate::auth::confirm_file_upload(peer, &display_path, file.bytes, method, &destination).await?;

    let path = file.path.clone();
    let expected = file.identity;
    let (body, content_type) =
        tokio::task::spawn_blocking(move || snapshot_approved_body_file(&path, expected))
            .await
            .map_err(|error| format!("Could not read approved request body file: {error}"))?
            .map_err(|error| error.to_string())?;
    Ok(ApprovedBodyFile { body, content_type })
}

#[derive(Debug)]
struct ResolvedBodyFile {
    path: PathBuf,
    bytes: u64,
    identity: BodyFileIdentity,
}

#[derive(Debug)]
struct BodyFileIdentity {
    bytes: u64,
    modified: SystemTime,
    handle: same_file::Handle,
}

fn resolve_body_file_path(
    requested_path: &str,
    roots: &[Root],
) -> Result<ResolvedBodyFile, String> {
    if requested_path.is_empty() {
        return Err("`body_file` must not be empty.".to_string());
    }
    if roots.is_empty() {
        return Err(
            "The MCP client did not provide any filesystem roots. Add the file's directory as an MCP root, then retry `body_file`."
                .to_string(),
        );
    }

    let root_paths = roots
        .iter()
        .map(mcp_root_path)
        .collect::<Result<Vec<_>, _>>()?;
    let requested = PathBuf::from(requested_path);
    let path = if requested.is_absolute() {
        requested
    } else if root_paths.len() == 1 && root_paths[0].is_dir() {
        root_paths[0].join(requested)
    } else {
        return Err(
            "A relative `body_file` needs exactly one directory MCP root. Use an absolute path inside a declared root when more than one root is available."
                .to_string(),
        );
    };

    let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
        format!(
            "Could not inspect `body_file` `{}`: {error}",
            path.display()
        )
    })?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "`body_file` `{}` must not be a symlink.",
            path.display()
        ));
    }
    if !metadata.file_type().is_file() {
        return Err(format!(
            "`body_file` `{}` must be a regular file.",
            path.display()
        ));
    }
    if metadata.len() > pay_core::client::fetch::MAX_REQUEST_BODY_BYTES as u64 {
        return Err(format!(
            "`body_file` `{}` exceeds the 64 MiB limit.",
            path.display()
        ));
    }

    let canonical_file = std::fs::canonicalize(&path).map_err(|error| {
        format!(
            "Could not resolve `body_file` `{}`: {error}",
            path.display()
        )
    })?;
    let permitted = root_paths.iter().any(|root| {
        let root_metadata = std::fs::metadata(root).ok();
        root_metadata.is_some_and(|metadata| {
            if metadata.is_file() {
                canonical_file == *root
            } else {
                canonical_file.starts_with(root)
            }
        })
    });
    if !permitted {
        return Err(format!(
            "`body_file` `{}` is outside the MCP client's declared filesystem roots.",
            canonical_file.display()
        ));
    }

    let modified = metadata.modified().map_err(|error| {
        format!(
            "Could not read modification time for `body_file` `{}`: {error}",
            path.display()
        )
    })?;
    let handle = same_file::Handle::from_path(&canonical_file).map_err(|error| {
        format!(
            "Could not open `body_file` `{}` for approval: {error}",
            canonical_file.display()
        )
    })?;
    Ok(ResolvedBodyFile {
        path: canonical_file,
        bytes: metadata.len(),
        identity: BodyFileIdentity {
            bytes: metadata.len(),
            modified,
            handle,
        },
    })
}

fn snapshot_approved_body_file(
    path: &std::path::Path,
    expected: BodyFileIdentity,
) -> pay_core::Result<(RequestBody, String)> {
    let file = File::open(path).map_err(|error| {
        pay_core::Error::RequestValidation(format!(
            "Could not open approved `body_file` `{}`: {error}",
            path.display()
        ))
    })?;
    let handle = same_file::Handle::from_file(file.try_clone().map_err(|error| {
        pay_core::Error::RequestValidation(format!(
            "Could not verify approved `body_file` `{}`: {error}",
            path.display()
        ))
    })?)
    .map_err(|error| {
        pay_core::Error::RequestValidation(format!(
            "Could not verify approved `body_file` `{}`: {error}",
            path.display()
        ))
    })?;
    let metadata = file.metadata()?;
    let unchanged = handle == expected.handle
        && metadata.file_type().is_file()
        && metadata.len() == expected.bytes
        && metadata.modified().ok() == Some(expected.modified);
    if !unchanged {
        return Err(pay_core::Error::RequestValidation(
            "The local file changed after approval. Review and retry the request.".to_string(),
        ));
    }
    let mut bytes = Vec::with_capacity(expected.bytes as usize);
    file.take(pay_core::client::fetch::MAX_REQUEST_BODY_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > pay_core::client::fetch::MAX_REQUEST_BODY_BYTES {
        return Err(pay_core::Error::RequestValidation(
            "The local file exceeds the 64 MiB upload limit.".to_string(),
        ));
    }
    let content_type = mime_guess::from_path(path)
        .first_raw()
        .unwrap_or("application/octet-stream")
        .to_string();
    Ok((RequestBody::bytes(bytes), content_type))
}

fn mcp_root_path(root: &Root) -> Result<PathBuf, String> {
    let uri = reqwest::Url::parse(&root.uri)
        .map_err(|error| format!("MCP root `{}` is not a valid URI: {error}", root.uri))?;
    if uri.scheme() != "file" {
        return Err(format!("MCP root `{}` is not a local file URI.", root.uri));
    }
    let path = uri
        .to_file_path()
        .map_err(|_| format!("MCP root `{}` is not a valid local file path.", root.uri))?;
    std::fs::canonicalize(&path)
        .map_err(|error| format!("Could not resolve MCP root `{}`: {error}", path.display()))
}

fn destination_label(url: &str) -> String {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|parsed| {
            parsed.host_str().map(|host| match parsed.port() {
                Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                None => format!("{}://{host}", parsed.scheme()),
            })
        })
        .unwrap_or_else(|| url.to_string())
}

/// Route a response body to the right MCP content kind based on its MIME type.
///
/// - `image/*` → base64-encoded `Content::image` (so the LLM can see it)
/// - other binary (`application/pdf`, `application/octet-stream`, etc.) →
///   spilled to a tempfile, response carries the path as `Content::text`
///   (the JSON-RPC transport mangles raw bytes; tempfile keeps them intact)
/// - text-typed (`text/*`, `application/json`, `application/xml`) → handed to
///   [`text_body_to_content`], which extracts base64-embedded media (Gemini
///   `inlineData`, OpenAI `b64_json`, data: URLs) into files and caps the
///   inline size so a multi-megabyte JSON envelope never floods the context
/// - empty body → `Content::text(empty_message)`
///
/// Without [`LocalFiles`] (hosted) nothing is written to disk: files are
/// omitted with a note, and inline work is bounded by
/// [`MAX_HOSTED_INLINE_BYTES`].
fn body_to_mcp_content(
    body: Vec<u8>,
    content_type: Option<&str>,
    empty_message: &str,
    files: Option<&LocalFiles>,
) -> Vec<Content> {
    if body.is_empty() {
        return vec![Content::text(empty_message.to_string())];
    }

    let mime = mime_from_content_type(content_type);

    if mime.starts_with("image/") && (files.is_some() || body.len() <= MAX_HOSTED_INLINE_BYTES) {
        let encoded = general_purpose::STANDARD.encode(&body);
        return vec![Content::image(encoded, mime)];
    }

    if is_binary_content_type(&mime) {
        let Some(files) = files else {
            return vec![Content::text(format!(
                "Binary response ({} bytes, {mime}) omitted: this hosted server cannot hand files to your client.",
                body.len()
            ))];
        };
        return match write_body_to_tempfile(files, &body, &mime) {
            Ok(path) => {
                let note = Content::text(format!(
                    "Binary response ({} bytes, {mime}) written to {path}",
                    body.len()
                ));
                // Media types get a native resource link the client can open;
                // generic binary (zip, octet-stream, …) just gets the path.
                if mime.starts_with("audio/")
                    || mime.starts_with("video/")
                    || mime == "application/pdf"
                {
                    vec![note, resource_link_for_file(&path, &mime, body.len())]
                } else {
                    vec![note]
                }
            }
            Err(err) => vec![Content::text(format!(
                "Binary response ({} bytes, {mime}) — failed to spill to tempfile: {err}",
                body.len()
            ))],
        };
    }

    let text = String::from_utf8(body)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
    text_body_to_content(text, files)
}

fn mime_from_content_type(content_type: Option<&str>) -> String {
    content_type
        .and_then(|v| v.split(';').next())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "application/octet-stream".to_string())
}

/// True for MIME types whose payloads are not safe to embed as UTF-8 text.
/// Text-typed MIMEs (`text/*`, `application/json`, `application/xml`,
/// `application/*+json`, `application/*+xml`) return false.
fn is_binary_content_type(mime: &str) -> bool {
    if mime.starts_with("text/") {
        return false;
    }
    if mime == "application/json" || mime == "application/xml" {
        return false;
    }
    if mime.starts_with("application/") && (mime.ends_with("+json") || mime.ends_with("+xml")) {
        return false;
    }
    true
}

fn write_body_to_tempfile(files: &LocalFiles, body: &[u8], mime: &str) -> std::io::Result<String> {
    let path = files.write_temp("pay-curl", &extension_for_mime(mime), body)?;
    Ok(path.to_string_lossy().into_owned())
}

/// Pick a sensible filename extension for a MIME type using `mime_guess`'s
/// MIME→ext map. The extension is purely a hint for the human reading the
/// tempfile path — readers should always trust `Content-Type`, not the
/// suffix.
fn extension_for_mime(mime: &str) -> String {
    let parsed: Option<mime_guess::Mime> = mime.parse().ok();
    parsed
        .as_ref()
        .and_then(|m| mime_guess::get_mime_extensions(m))
        .and_then(|exts| exts.first())
        .map(|ext| format!(".{ext}"))
        .unwrap_or_else(|| ".bin".to_string())
}

/// Largest text/JSON body we embed inline before spilling it to a tempfile.
/// Above this the context-window cost outweighs the convenience.
const MAX_TEXT_INLINE_BYTES: usize = 256 * 1024;
/// How much of an over-cap text body to keep inline as a preview.
const TEXT_PREVIEW_BYTES: usize = 4 * 1024;
/// Minimum *decoded* size for a base64 string embedded in JSON to be worth
/// extracting to a file. Smaller blobs (icons, thumbnails) stay inline.
const MIN_BASE64_EXTRACT_BYTES: usize = 8 * 1024;
/// Hosted bound on a body we inline as an image or parse for embedded media.
/// Parsing into `serde_json::Value` can cost ~20x the body size.
const MAX_HOSTED_INLINE_BYTES: usize = 8 * 1024 * 1024;

/// Media decoded out of a JSON envelope, written to disk when local.
struct ExtractedMedia {
    mime: String,
    path: Option<String>,
    /// Standard-base64 re-encoding of the decoded bytes, for `Content::image`.
    encoded: String,
    bytes: usize,
}

/// Turn a text-typed response into MCP content.
///
/// If the body is JSON, base64-embedded media (Gemini `inlineData.data`,
/// OpenAI `b64_json`, data: URLs, or any large base64 string that sniffs as a
/// known media type) is decoded, written to a tempfile, and replaced in the
/// JSON with a `<mime, N bytes → /path>` placeholder. Images are additionally
/// surfaced as `Content::image` so the model can see them. Whatever text
/// remains is size-capped by [`text_content_capped`].
fn text_body_to_content(text: String, files: Option<&LocalFiles>) -> Vec<Content> {
    let scan = files.is_some() || text.len() <= MAX_HOSTED_INLINE_BYTES;
    if !scan {
        return vec![text_content_capped(text, files)];
    }
    let mut extracted = Vec::new();
    let slimmed = if let Ok(mut value) = serde_json::from_str::<Value>(&text) {
        extract_media_from_json(&mut value, &mut extracted, files);
        serde_json::to_string(&value).ok()
    } else if looks_like_event_stream(&text) {
        // Streaming APIs (Gemini `?alt=sse`, OpenAI `stream: true`) send media
        // inside one `data:` event; the body as a whole is not JSON.
        extract_media_from_event_stream(&text, &mut extracted, files)
    } else {
        None
    };
    match slimmed {
        Some(slimmed) if !extracted.is_empty() => {
            let mut content = vec![text_content_capped(slimmed, files)];
            for media in &extracted {
                if let Some(block) = media_as_content_block(media) {
                    content.push(block);
                }
            }
            content
        }
        _ => vec![text_content_capped(text, files)],
    }
}

/// Events parsed from one Server-Sent Events body. Image streams send a
/// handful; the cap bounds the work an adversarial body can cause.
const MAX_EVENT_STREAM_EVENTS: usize = 10_000;

/// Events carrying `data`, counted up to one past the cap.
fn event_stream_events(text: &str) -> usize {
    let mut events = 0_usize;
    let mut in_event = false;
    for line in text.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if in_event {
                events += 1;
                if events > MAX_EVENT_STREAM_EVENTS {
                    return events;
                }
            }
            in_event = false;
        } else if line.starts_with("data:") {
            in_event = true;
        }
    }
    events
}

/// A body is an event stream when its first meaningful line is an SSE field.
fn looks_like_event_stream(text: &str) -> bool {
    text.lines()
        .map(str::trim_start)
        .find(|line| !line.is_empty())
        .is_some_and(|line| {
            line.starts_with("data:")
                || line.starts_with("event:")
                || line.starts_with("id:")
                || line.starts_with("retry:")
                || line.starts_with(':')
        })
}

/// Extract media from each event's JSON `data` and return the stream with
/// the media replaced by placeholders, or `None` when no event carried media
/// or the stream is longer than [`MAX_EVENT_STREAM_EVENTS`].
fn extract_media_from_event_stream(
    text: &str,
    out: &mut Vec<ExtractedMedia>,
    files: Option<&LocalFiles>,
) -> Option<String> {
    // Count first: extraction writes files, and a stream abandoned halfway
    // would leave them behind with no path returned to the caller.
    if event_stream_events(text) > MAX_EVENT_STREAM_EVENTS {
        return None;
    }
    let mut slimmed = String::with_capacity(text.len().min(MAX_TEXT_INLINE_BYTES));
    let mut data = String::new();
    let mut events = 0_usize;
    // A trailing empty line ends the last event even without one in the body.
    for line in text.lines().chain(std::iter::once("")) {
        if line.is_empty() {
            if data.is_empty() {
                continue;
            }
            events += 1;
            assert!(
                events <= MAX_EVENT_STREAM_EVENTS,
                "events were counted first"
            );
            let payload = match serde_json::from_str::<Value>(&data) {
                Ok(mut value) => {
                    extract_media_from_json(&mut value, out, files);
                    serde_json::to_string(&value).unwrap_or_else(|_| data.clone())
                }
                Err(_) => data.clone(),
            };
            slimmed.push_str("data: ");
            slimmed.push_str(&payload);
            slimmed.push_str("\n\n");
            data.clear();
        } else if let Some(value) = line.strip_prefix("data:") {
            // The spec joins multi-line data with newlines and strips one space.
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(value.strip_prefix(' ').unwrap_or(value));
        }
    }
    Some(slimmed)
}

/// Surface extracted media as a native MCP content block.
///
/// - `image/*` → `Content::image` (base64 inline, so the model can see it)
/// - `audio/*`, `video/*`, `application/pdf` → `Content::resource_link`
///   pointing at the file on disk. A resource link is the native MCP primitive
///   for handing a client a file by reference — clients that support these
///   types can open/play them, and we avoid inlining multi-megabyte base64
///   that would flood the context.
fn media_as_content_block(media: &ExtractedMedia) -> Option<Content> {
    if media.mime.starts_with("image/") {
        return Some(Content::image(media.encoded.clone(), media.mime.clone()));
    }
    if media.mime.starts_with("audio/")
        || media.mime.starts_with("video/")
        || media.mime == "application/pdf"
    {
        return media
            .path
            .as_deref()
            .map(|path| resource_link_for_file(path, &media.mime, media.bytes));
    }
    None
}

/// Build a `resource_link` content block referencing a media file on disk.
fn resource_link_for_file(path: &str, mime: &str, bytes: usize) -> Content {
    let name = path
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
        .to_string();
    let mut resource = RawResource::new(format!("file://{path}"), name);
    resource.mime_type = Some(mime.to_string());
    resource.size = u64::try_from(bytes).ok();
    Content::resource_link(resource)
}

/// Return the text as inline `Content::text`, or — when it exceeds
/// [`MAX_TEXT_INLINE_BYTES`] — spill the full body to a tempfile and return a
/// short preview plus the path, so a huge response can't flood the context.
fn text_content_capped(text: String, files: Option<&LocalFiles>) -> Content {
    if text.len() <= MAX_TEXT_INLINE_BYTES {
        return Content::text(text);
    }
    let preview: String = text.chars().take(TEXT_PREVIEW_BYTES).collect();
    let Some(files) = files else {
        return Content::text(format!(
            "Large text response ({} bytes) truncated. First {} chars:\n{preview}",
            text.len(),
            preview.len()
        ));
    };
    match write_body_to_tempfile(files, text.as_bytes(), "text/plain") {
        Ok(path) => Content::text(format!(
            "Large text response ({} bytes) written to {path}. First {} chars:\n{preview}",
            text.len(),
            preview.len()
        )),
        Err(err) => Content::text(format!(
            "Large text response ({} bytes) — failed to spill to tempfile: {err}. First {} chars:\n{preview}",
            text.len(),
            preview.len()
        )),
    }
}

/// Recursively walk a JSON value, extracting large base64 media strings to
/// files and replacing each with a `<mime, N bytes → /path>` placeholder.
fn extract_media_from_json(
    value: &mut Value,
    out: &mut Vec<ExtractedMedia>,
    files: Option<&LocalFiles>,
) {
    match value {
        Value::Object(map) => {
            let sibling_mime = mime_hint_from_object(map);
            let keys: Vec<String> = map.keys().cloned().collect();
            for key in keys {
                let Some(slot) = map.get_mut(&key) else {
                    continue;
                };
                if let Value::String(s) = slot
                    && let Some(media) =
                        try_extract_base64_media(s.as_str(), sibling_mime.as_deref(), files)
                {
                    *slot = Value::String(match &media.path {
                        Some(path) => format!("<{}, {} bytes → {path}>", media.mime, media.bytes),
                        None => format!("<{}, {} bytes>", media.mime, media.bytes),
                    });
                    out.push(media);
                    continue;
                }
                extract_media_from_json(slot, out, files);
            }
        }
        Value::Array(items) => {
            for item in items.iter_mut() {
                extract_media_from_json(item, out, files);
            }
        }
        _ => {}
    }
}

/// Find a MIME-type hint among an object's own keys (e.g. Gemini's
/// `inlineData` carries a sibling `mimeType` next to `data`).
fn mime_hint_from_object(map: &serde_json::Map<String, Value>) -> Option<String> {
    for key in [
        "mimeType",
        "mime_type",
        "contentType",
        "content_type",
        "mime",
    ] {
        if let Some(Value::String(s)) = map.get(key) {
            let s = s.trim();
            if !s.is_empty() {
                return Some(s.to_ascii_lowercase());
            }
        }
    }
    None
}

/// Try to interpret a JSON string as base64-encoded media worth spilling to a
/// file. Returns `None` for ordinary strings — only large blobs that decode as
/// base64 *and* are identifiable as media (by magic bytes, a data: URL prefix,
/// or a sibling MIME hint) are extracted.
fn try_extract_base64_media(
    s: &str,
    hint: Option<&str>,
    files: Option<&LocalFiles>,
) -> Option<ExtractedMedia> {
    // Cheap length gate: decoded ≈ 3/4 of encoded, so a sub-threshold string
    // can't possibly yield enough bytes. Avoids decoding every short field.
    if s.len() < MIN_BASE64_EXTRACT_BYTES {
        return None;
    }

    let (data_url_mime, payload) = match strip_data_url(s) {
        Some((mime, payload)) => (Some(mime), payload),
        None => (None, s),
    };

    let decoded = decode_base64_relaxed(payload)?;
    if decoded.len() < MIN_BASE64_EXTRACT_BYTES {
        return None;
    }

    let sniffed = sniff_media_mime(&decoded);
    let hint_is_media = hint.map(mime_is_media).unwrap_or(false);
    // Require positive media evidence — never extract opaque base64 (tokens,
    // signatures, arbitrary blobs) that merely happens to be large.
    if data_url_mime.is_none() && sniffed.is_none() && !hint_is_media {
        return None;
    }

    // Prefer bytes-derived MIME (magic) over a data: URL label over a sibling
    // hint — the bytes don't lie.
    let mime = sniffed
        .map(str::to_string)
        .or(data_url_mime)
        .or_else(|| hint.map(str::to_string))
        .unwrap_or_else(|| "application/octet-stream".to_string());

    let path = match files {
        Some(files) => Some(write_body_to_tempfile(files, &decoded, &mime).ok()?),
        None => None,
    };
    Some(ExtractedMedia {
        encoded: general_purpose::STANDARD.encode(&decoded),
        bytes: decoded.len(),
        mime,
        path,
    })
}

/// Split a `data:<mime>;base64,<payload>` URL into its MIME type and payload.
fn strip_data_url(s: &str) -> Option<(String, &str)> {
    let rest = s.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    let meta = meta.strip_suffix(";base64")?;
    let mime = meta
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if mime.is_empty() {
        return None;
    }
    Some((mime, payload))
}

/// Decode base64 tolerantly across the common variants APIs emit (standard,
/// unpadded, URL-safe).
fn decode_base64_relaxed(s: &str) -> Option<Vec<u8>> {
    general_purpose::STANDARD
        .decode(s)
        .or_else(|_| general_purpose::STANDARD_NO_PAD.decode(s))
        .or_else(|_| general_purpose::URL_SAFE.decode(s))
        .or_else(|_| general_purpose::URL_SAFE_NO_PAD.decode(s))
        .ok()
}

/// True for MIME types that name real media we'd want materialized as a file.
fn mime_is_media(mime: &str) -> bool {
    let mime = mime.trim();
    mime.starts_with("image/")
        || mime.starts_with("audio/")
        || mime.starts_with("video/")
        || mime == "application/pdf"
}

/// Identify common media formats by their leading magic bytes. Returns a
/// canonical MIME type, or `None` when the bytes aren't a recognized format.
fn sniff_media_mime(bytes: &[u8]) -> Option<&'static str> {
    const PNG: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.starts_with(PNG) {
        return Some("image/png");
    }
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WAVE" {
        return Some("audio/wav");
    }
    if bytes.starts_with(b"OggS") {
        return Some("audio/ogg");
    }
    if bytes.starts_with(b"fLaC") {
        return Some("audio/flac");
    }
    if bytes.starts_with(b"%PDF") {
        return Some("application/pdf");
    }
    // MP3: ID3 tag or an MPEG audio frame sync (11 set bits).
    if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xFF && (bytes[1] & 0xE0) == 0xE0)
    {
        return Some("audio/mpeg");
    }
    // ISO base media (MP4/M4V/MOV): `....ftyp` box at offset 4.
    if bytes.len() >= 12 && &bytes[4..8] == b"ftyp" {
        return Some("video/mp4");
    }
    None
}

/// A completed fetch retains its execution status alongside the raw body and
/// advertised content-type, including when the response follows a payment.
struct PaidFetchResult {
    exit_code: i32,
    body: Vec<u8>,
    content_type: Option<String>,
}

impl PaidFetchResult {
    fn into_tool_result(self, files: Option<&LocalFiles>) -> CallToolResult {
        let is_error = self.exit_code != 0;
        let content = body_to_mcp_content(
            self.body,
            self.content_type.as_deref(),
            if is_error {
                "Request failed."
            } else {
                "Request completed."
            },
            files,
        );
        if is_error {
            CallToolResult::error(content)
        } else {
            CallToolResult::success(content)
        }
    }
}

fn hardware_address_matches(expected: Option<&str>, actual: &str) -> bool {
    expected.is_none_or(|expected| actual == expected)
}

fn prepare_hardware_account(
    store: &dyn pay_core::accounts::AccountsStore,
    network: &str,
    account_override: Option<String>,
    peer: Option<&rmcp::Peer<rmcp::service::RoleServer>>,
) -> Result<Option<String>, pay_core::Error> {
    let accounts = store.load()?;
    let selected = match account_override.as_deref() {
        Some(name) => accounts
            .named_account_for_network(network, name)
            .or_else(|| {
                (network != pay_core::accounts::MAINNET_NETWORK)
                    .then(|| {
                        accounts
                            .named_account_for_network(pay_core::accounts::MAINNET_NETWORK, name)
                    })
                    .flatten()
                    .filter(|account| account.backend == pay_core::accounts::BackendKind::Remote)
            })
            .map(|account| (name.to_string(), account)),
        None => accounts
            .account_for_network(network)
            .map(|(name, account)| (name.to_string(), account)),
    };
    let Some((selected_name, selected_account)) = selected else {
        return Ok(account_override);
    };
    let backend = selected_account.descriptor()?;
    if backend.custody() != pay_core::backend::Custody::Hardware {
        return Ok(account_override);
    }
    let provider_id = selected_account.provider.as_deref().ok_or_else(|| {
        pay_core::Error::Config(format!(
            "Hardware account `{selected_name}` is missing its provider."
        ))
    })?;
    let provider = pay_core::remote::provider(provider_id).ok_or_else(|| {
        pay_core::Error::Config(format!(
            "Hardware provider `{provider_id}` is not available in this build."
        ))
    })?;
    let wallet_id = selected_account.account.as_deref().ok_or_else(|| {
        pay_core::Error::Config(format!(
            "Hardware account `{selected_name}` is missing its wallet id."
        ))
    })?;

    // Being attached does not mean the device is ready: it may still be
    // locked. Only skip elicitation after an actual account connection works.
    if backend.is_available()
        && let Ok(signer) = provider.connect(&pay_core::remote::Credentials::new(), wallet_id)
        && hardware_address_matches(
            selected_account.pubkey.as_deref(),
            &signer.pubkey().to_string(),
        )
    {
        return Ok(account_override);
    }

    let alternatives = accounts
        .accounts
        .get(network)
        .into_iter()
        .flat_map(|network_accounts| network_accounts.iter())
        .filter(|(name, account)| {
            *name != &selected_name
                && account.pubkey.is_some()
                && account.descriptor().is_ok_and(|candidate| {
                    candidate.custody() != pay_core::backend::Custody::Hardware
                        || candidate.is_available()
                })
        })
        .map(|(name, _)| name.clone())
        .collect::<Vec<_>>();

    let Some(peer) = peer.filter(|peer| crate::context::peer_supports_elicitation(peer)) else {
        let alternative_hint = if alternatives.is_empty() {
            String::new()
        } else {
            format!(" Available alternatives: {}.", alternatives.join(", "))
        };
        return Err(pay_core::Error::PaymentRejected(format!(
            "Payment requires a hardware wallet. Plug in your Ledger and unlock it.{alternative_hint}"
        )));
    };

    loop {
        match crate::auth::choose_hardware_account(peer, &selected_name, &alternatives)
            .map_err(pay_core::Error::PaymentRejected)?
        {
            crate::auth::HardwareAccountChoice::UseAccount(name) => return Ok(Some(name)),
            crate::auth::HardwareAccountChoice::ConnectDevice => {
                let connected = provider
                    .connect_interactive_for(
                        &pay_core::remote::Credentials::new(),
                        wallet_id,
                        std::time::Duration::from_secs(1),
                    )
                    .map_err(|error| {
                        pay_core::Error::PaymentRejected(format!(
                            "Could not connect hardware account `{selected_name}`: {error}"
                        ))
                    })?;
                if connected.as_ref().is_some_and(|signer| {
                    hardware_address_matches(
                        selected_account.pubkey.as_deref(),
                        &signer.pubkey().to_string(),
                    )
                }) {
                    return Ok(account_override);
                }
                // The device was not usable within the visible attempt. Ask
                // again instead of polling forever after the dialog closes.
            }
        }
    }
}

fn authorize_batch_escrow(
    scope: &crate::context::CallScope,
    challenge: &pay_core::client::x402::BatchChallenge,
    resource_url: &str,
    escrow: u64,
) -> Result<(), pay_core::Error> {
    match &scope.payment_permissions {
        Some(permissions) => permissions.authorize_batch_escrow(challenge, resource_url, escrow),
        None => Ok(()),
    }
}

/// Hosted payments settle only challenges issued by the origin the caller
/// requested; the paid retry is sent to that origin.
fn reject_cross_origin_challenge(
    requested_url: &str,
    outcome: &pay_core::client::runner::RunOutcome,
) -> Result<(), pay_core::Error> {
    use pay_core::client::runner::RunOutcome;

    let resource_url = match outcome {
        RunOutcome::MppChallenge { resource_url, .. }
        | RunOutcome::SessionChallenge { resource_url, .. }
        | RunOutcome::SubscriptionChallenge { resource_url, .. }
        | RunOutcome::X402Challenge { resource_url, .. }
        | RunOutcome::X402UptoChallenge { resource_url, .. }
        | RunOutcome::X402BatchChallenge { resource_url, .. }
        | RunOutcome::X402SignInChallenge { resource_url, .. } => resource_url,
        _ => return Ok(()),
    };
    if pay_core::client::fetch::same_origin(requested_url, resource_url) {
        return Ok(());
    }
    Err(pay_core::Error::RequestValidation(format!(
        "The payment challenge came from {resource_url}, not the requested origin. \
         Request that URL directly if you intend to pay it."
    )))
}

#[allow(clippy::too_many_arguments)]
fn do_paid_fetch(
    method: &str,
    url: &str,
    extra_headers: &[(String, String)],
    body: Option<&RequestBody>,
    redirect_policy: RedirectPolicy,
    peer: Option<rmcp::Peer<rmcp::service::RoleServer>>,
    session_cache: &SessionCache,
    scope: &crate::context::CallScope,
    authority: Option<&crate::authority::AuthorityAttempt>,
) -> Result<PaidFetchResult, pay_core::Error> {
    use pay_core::client::runner::RunOutcome;

    validate_cached_catalog_body(method, url, extra_headers, body)?;
    // A channel's available capacity is consumed by each request. MCP clients
    // may issue tool calls concurrently, so keep the full request/retry cycle
    // serialized until the gateway has accepted and metered it.
    let _session_request = session_cache
        .request_lock
        .lock()
        .map_err(|_| pay_core::Error::Mpp("MPP session request lock poisoned".to_string()))?;

    // A quoted URL is immutable in authority mode: neither probe nor paid retry
    // may redirect to a different resource without a fresh authorization.
    let redirect_policy = if authority.is_some() {
        RedirectPolicy::None
    } else {
        redirect_policy
    };
    let fetch_request = |headers: &[(String, String)]| {
        pay_core::client::fetch::fetch_request_with_body_for_policy(
            pay_core::ClientApp::Mcp,
            method,
            url,
            headers,
            body,
            redirect_policy,
            scope.outbound_policy,
        )
    };

    // A definitive answer to a paid retry ends the attempt; a transport or
    // server error keeps its idempotency material for the caller's retry.
    let attempt = pay_core::client::attempt::PaymentAttempt::new(
        method,
        url,
        body.map(RequestBody::as_bytes),
    );
    let paid_fetch = |headers: &[(String, String)]| {
        let outcome = fetch_request(headers)?;
        if !matches!(
            outcome,
            RunOutcome::Completed { exit_code, .. } if exit_code != 0
        ) {
            attempt.resolved();
        }
        Ok::<_, pay_core::Error>(outcome)
    };

    // Every signing operation runs under `scope.with_approval`: a fresh gate
    // chosen by the caller's context (the platform prompt or the client's
    // elicitation on a laptop, the tenant's spending policy in the cloud),
    // whose reservation is released unless a signature is produced.

    let store: &dyn pay_core::accounts::AccountsStore = scope.accounts.as_ref();
    let network_override = scope.network_override.clone();
    let mut account_override = scope.account_override.clone();

    // SIWMPP pre-attach: if a cached authenticate token covers this URL
    // (URL-prefix match against a tracked Active subscription with a
    // non-expired token), attach it BEFORE the first fetch. On hit the
    // server validates the token and skips the 402 entirely — no Touch
    // ID prompt, no extra round trip. On miss this is a no-op.
    let cached_auth_header = authority
        .is_none()
        .then(|| {
            pay_core::client::authenticate::cached_header_for_account(
                store,
                network_override.as_deref(),
                account_override.as_deref(),
                url,
            )
        })
        .flatten();
    let mut initial_headers: Vec<(String, String)> = match cached_auth_header.as_deref() {
        Some(token)
            if !extra_headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization")) =>
        {
            let mut h = extra_headers.to_vec();
            h.push(("Authorization".to_string(), token.to_string()));
            h
        }
        _ => extra_headers.to_vec(),
    };
    let session_key = if authority.is_none() {
        let payer = session_payer(
            store,
            network_override.as_deref(),
            account_override.as_deref(),
        );
        session_cache_key(&payer, method, url).ok()
    } else {
        None
    };
    let cached_session = session_key.as_deref().and_then(|key| {
        (!initial_headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("authorization")))
        .then(|| session_cache.authorization(key))
        .flatten()
    });
    if let Some(authorization) = cached_session.as_ref() {
        initial_headers.push(("Authorization".to_string(), authorization.clone()));
    }

    let outcome = fetch_request(&initial_headers)?;
    if scope.outbound_policy == pay_core::client::fetch::OutboundPolicy::PublicInternetOnly {
        reject_cross_origin_challenge(url, &outcome)?;
    }
    if authority.is_some()
        && !matches!(
            &outcome,
            RunOutcome::X402Challenge { .. } | RunOutcome::Completed { .. }
        )
    {
        return Err(crate::authority::unsupported());
    }
    if authority.is_none()
        && let Some(payment_network) = outcome.payment_network(network_override.as_deref())?
    {
        account_override =
            prepare_hardware_account(store, &payment_network, account_override, peer.as_ref())?;
    }
    let outcome = if authority.is_none() {
        let signer_support = outcome.configured_signer_support(
            store,
            network_override.as_deref(),
            account_override.as_deref(),
        )?;
        outcome.for_signer_support(signer_support)
    } else {
        outcome
    };

    // A reused authorization that receives a 402 is no longer trustworthy.
    // Drop it before negotiating a fresh session from the server challenge.
    if cached_session.is_some()
        && !matches!(&outcome, RunOutcome::Completed { .. })
        && let Some(key) = session_key.as_deref()
    {
        session_cache.remove(key);
    }

    match outcome {
        RunOutcome::MppChallenge {
            challenge,
            alternatives,
            x402_alternative,
            x402_upto_accepts,
            resource_url,
            ..
        } => {
            use pay_core::client::mpp::ChosenPayment;
            let mut challenges = Vec::with_capacity(1 + alternatives.len());
            challenges.push((*challenge).clone());
            challenges.extend(alternatives);
            // Balance- and cost-aware, cross-scheme pick: settle the cheapest
            // option the wallet can fund across MPP charge, x402 exact, and
            // every advertised x402 upto currency.
            let chosen = pay_core::client::mpp::choose_payment(
                &challenges,
                x402_alternative.as_deref(),
                &x402_upto_accepts,
                store,
                network_override.as_deref(),
                account_override.as_deref(),
            )?;
            let mut headers = extra_headers.to_vec();
            match chosen {
                ChosenPayment::Mpp(ch) => {
                    if let Some(permissions) = &scope.payment_permissions {
                        permissions.authorize_mpp(ch.as_ref(), &resource_url)?;
                    }
                    // An unresolved earlier try resends its credential, so a
                    // retry after a lost response never signs a second charge.
                    let (auth_header, _ephemeral) = scope.with_approval(peer.as_ref(), |auth| {
                        pay_core::client::mpp::build_credential_for_attempt(
                            ch.as_ref(),
                            store,
                            network_override.as_deref(),
                            account_override.as_deref(),
                            Some(url),
                            auth,
                            &attempt,
                        )
                    })?;
                    headers.push(("Authorization".to_string(), auth_header));
                }
                ChosenPayment::X402(challenge) => {
                    if let Some(permissions) = &scope.payment_permissions {
                        permissions.authorize_x402(challenge.as_ref(), &resource_url)?;
                    }
                    let built_payment = scope.with_approval(peer.as_ref(), |auth| {
                        pay_core::client::x402::build_payment_for_attempt(
                            challenge.as_ref(),
                            store,
                            network_override.as_deref(),
                            account_override.as_deref(),
                            Some(url),
                            auth,
                            Some(&attempt),
                        )
                    })?;
                    headers.extend(
                        built_payment
                            .headers
                            .into_iter()
                            .map(|(name, value)| (name.to_string(), value)),
                    );
                }
                ChosenPayment::X402Upto(challenge) => {
                    if let Some(permissions) = &scope.payment_permissions {
                        permissions.authorize_upto(challenge.as_ref(), &resource_url)?;
                    }
                    let built_payment = scope.with_approval(peer.as_ref(), |auth| {
                        pay_core::client::x402::build_upto_payment_for_attempt(
                            challenge.as_ref(),
                            store,
                            network_override.as_deref(),
                            account_override.as_deref(),
                            Some(url),
                            auth,
                            &attempt,
                        )
                    })?;
                    headers.extend(
                        built_payment
                            .headers
                            .into_iter()
                            .map(|(name, value)| (name.to_string(), value)),
                    );
                }
            }
            interpret_retry(paid_fetch(&headers)?)
        }
        RunOutcome::X402Challenge {
            challenge,
            resource_url,
            ..
        } => {
            if let Some(permissions) = &scope.payment_permissions {
                permissions.authorize_x402(&challenge, &resource_url)?;
            }
            if let Some(authority) = authority {
                let network = pay_core::client::x402::challenge_network(
                    &challenge,
                    network_override.as_deref(),
                );
                authority.authorize(&challenge, &network)?;
                let selected = prepare_hardware_account(
                    store,
                    &network,
                    account_override.clone(),
                    peer.as_ref(),
                )?;
                // An interactive wallet switch changes the execution identity.
                // Do not silently apply an earlier authority decision to it.
                if selected != account_override {
                    return Err(crate::authority::unsupported());
                }
                account_override = selected;
            }
            let built_payment = scope.with_approval(peer.as_ref(), |auth| {
                pay_core::client::x402::build_payment_for_attempt(
                    &challenge,
                    store,
                    network_override.as_deref(),
                    account_override.as_deref(),
                    Some(url),
                    auth,
                    Some(&attempt),
                )
            })?;

            let mut headers = extra_headers.to_vec();
            headers.extend(
                built_payment
                    .headers
                    .into_iter()
                    .map(|(name, value)| (name.to_string(), value)),
            );
            interpret_retry(paid_fetch(&headers)?)
        }
        RunOutcome::X402UptoChallenge {
            challenge,
            resource_url,
            ..
        } => {
            if let Some(permissions) = &scope.payment_permissions {
                permissions.authorize_upto(&challenge, &resource_url)?;
            }
            let built_payment = scope.with_approval(peer.as_ref(), |auth| {
                pay_core::client::x402::build_upto_payment_for_attempt(
                    &challenge,
                    store,
                    network_override.as_deref(),
                    account_override.as_deref(),
                    Some(url),
                    auth,
                    &attempt,
                )
            })?;
            let mut headers = extra_headers.to_vec();
            headers.extend(
                built_payment
                    .headers
                    .into_iter()
                    .map(|(name, value)| (name.to_string(), value)),
            );
            interpret_retry(paid_fetch(&headers)?)
        }
        RunOutcome::X402BatchChallenge {
            challenge,
            resource_url,
            ..
        } => {
            if let Some(permissions) = &scope.payment_permissions {
                permissions.authorize_batch(&challenge, &resource_url)?;
            }
            let built = scope.with_approval(peer.as_ref(), |auth| {
                pay_core::client::x402::build_batch_payment_checked(
                    &challenge,
                    store,
                    &session_cache.batch_channels,
                    None,
                    network_override.as_deref(),
                    account_override.as_deref(),
                    Some(url),
                    auth,
                    &|escrow| authorize_batch_escrow(scope, &challenge, &resource_url, escrow),
                )
            })?;
            let mut headers = extra_headers.to_vec();
            headers.extend(
                built
                    .payment
                    .headers
                    .into_iter()
                    .map(|(name, value)| (name.to_string(), value)),
            );
            let outcome = paid_fetch(&headers)?;

            // A corrective 402 means the server's watermark is ahead of ours
            // (a previous response was lost in flight). It proves where it is
            // with a voucher we signed ourselves, so we can resynchronize and
            // retry once rather than re-sending a stale amount forever.
            if let RunOutcome::X402BatchChallenge {
                challenge: corrective,
                ..
            } = &outcome
                && corrective.error.is_some()
                && session_cache
                    .batch_channels
                    .adopt_corrective(&corrective.requirements)
                    .is_ok_and(|adopted| adopted.is_some())
            {
                if let Some(permissions) = &scope.payment_permissions {
                    permissions.authorize_batch(corrective, &resource_url)?;
                }
                let retry = scope.with_approval(peer.as_ref(), |auth| {
                    pay_core::client::x402::build_batch_payment_checked(
                        corrective,
                        store,
                        &session_cache.batch_channels,
                        None,
                        network_override.as_deref(),
                        account_override.as_deref(),
                        Some(url),
                        auth,
                        &|escrow| authorize_batch_escrow(scope, corrective, &resource_url, escrow),
                    )
                })?;
                let mut headers = extra_headers.to_vec();
                headers.extend(
                    retry
                        .payment
                        .headers
                        .into_iter()
                        .map(|(name, value)| (name.to_string(), value)),
                );
                let outcome = paid_fetch(&headers)?;
                commit_batch_settlement(
                    session_cache,
                    &corrective.requirements,
                    &retry.submission,
                    &outcome,
                );
                return interpret_retry(outcome);
            }

            commit_batch_settlement(
                session_cache,
                &challenge.requirements,
                &built.submission,
                &outcome,
            );
            interpret_retry(outcome)
        }
        RunOutcome::X402SignInChallenge {
            challenge,
            payment_fallback,
            resource_url,
            ..
        } => {
            // Prefer spending existing credits: sign in with the wallet and
            // retry. The sign-in signature takes its own approval (hosted
            // callers need a client prompt for it); if sign-in is refused or
            // doesn't grant access and we fall back to paying below, the
            // payment signature requires a second approval.
            let signed_in = scope.with_approval(peer.as_ref(), |auth| {
                pay_core::client::x402::build_siwx_auth_header_with_override(
                    &challenge,
                    store,
                    network_override.as_deref(),
                    account_override.as_deref(),
                    Some(url),
                    auth,
                )
            });
            let retry = match signed_in {
                Ok(built) => {
                    let mut headers = extra_headers.to_vec();
                    headers.extend(
                        built
                            .headers
                            .into_iter()
                            .map(|(name, value)| (name.to_string(), value)),
                    );
                    Some(paid_fetch(&headers)?)
                }
                Err(error) if payment_fallback.is_none() => return Err(error),
                Err(_) => None,
            };

            // If sign-in granted access, we're done — credits were spent, no
            // payment made. If the server still refuses (e.g. the wallet has
            // no credits yet) and the same 402 also offered a payment option,
            // fall back to paying so the call can still go through.
            if let Some(retry @ RunOutcome::Completed { .. }) = retry {
                interpret_retry(retry)
            } else if let Some(pay_challenge) = payment_fallback {
                if let Some(permissions) = &scope.payment_permissions {
                    permissions.authorize_x402(&pay_challenge, &resource_url)?;
                }
                let built_payment = scope.with_approval(peer.as_ref(), |auth| {
                    pay_core::client::x402::build_payment_for_attempt(
                        &pay_challenge,
                        store,
                        network_override.as_deref(),
                        account_override.as_deref(),
                        Some(url),
                        auth,
                        Some(&attempt),
                    )
                })?;
                let mut headers = extra_headers.to_vec();
                headers.extend(
                    built_payment
                        .headers
                        .into_iter()
                        .map(|(name, value)| (name.to_string(), value)),
                );
                interpret_retry(paid_fetch(&headers)?)
            } else if let Some(RunOutcome::PaymentRejected { reason, .. }) = retry {
                Err(pay_core::Error::PaymentRejected(reason))
            } else {
                // Sign-in didn't grant access and the 402 offered no payment
                // option to fall back to — typically the wallet has no credits
                // yet. Don't claim a payment was made/rejected here.
                Err(pay_core::Error::Mpp(
                    "Server returned 402 again after sign-in — the wallet has no usable credits \
                     and the endpoint offered no payment option"
                        .to_string(),
                ))
            }
        }
        RunOutcome::SessionChallenge {
            challenge,
            resource_url,
            ..
        } => {
            let approved_payout = scope
                .payment_permissions
                .as_ref()
                .map(|permissions| permissions.authorize_session(&challenge, &resource_url))
                .transpose()?;
            let key = session_key.ok_or_else(|| {
                pay_core::Error::Mpp(
                    "MPP session payments require an absolute HTTP(S) URL".to_string(),
                )
            })?;
            let (open_authorization, use_authorization) =
                scope.with_approval(peer.as_ref(), |auth| {
                    pay_core::session::open_operator_signed_session_authorizations(
                        &challenge,
                        store,
                        network_override.as_deref(),
                        account_override.as_deref(),
                        url,
                        auth,
                        Some(&attempt),
                        approved_payout.as_ref(),
                    )
                })?;
            let mut headers = extra_headers.to_vec();
            headers.push(("Authorization".to_string(), open_authorization));
            // Retain the channel's reusable authorization before the open is
            // sent. If the answer is lost, the next request presents it
            // instead of funding a second channel; a gateway that never saw
            // the open answers that with a 402, which drops it.
            session_cache.store(key.clone(), use_authorization);
            let retry = paid_fetch(&headers);
            if !session_open_may_have_landed(&retry) {
                session_cache.remove(&key);
            }
            interpret_retry(retry?)
        }
        RunOutcome::SubscriptionChallenge {
            challenge,
            authenticate,
            ..
        } => {
            if let Some(permissions) = &scope.payment_permissions {
                permissions.reject_unsupported("MPP subscription payments")?;
            }
            // Build + send the activation credential, same flow as
            // `pay http`. Touch ID (or whatever keystore the active
            // account uses) gates the signature, so an agent invocation
            // can't silently commit a recurring on-chain delegation —
            // the user still has to approve in the system prompt. On
            // success we persist a local record to accounts.yml via
            // pay-core's shared helper so the MCP path stays in sync
            // with `pay subscriptions list`. When the server bundled an
            // `authenticate` challenge in the 402, we sign it with the
            // same unlocked signer and cache the resulting token so
            // subsequent requests in the period skip the prompt.
            let built = scope.with_approval(peer.as_ref(), |auth| {
                pay_core::client::subscription::build_credential_with_authenticate_and_override(
                    &challenge,
                    authenticate.as_deref(),
                    store,
                    network_override.as_deref(),
                    account_override.as_deref(),
                    Some(url),
                    auth,
                )
            })?;
            let mut headers = extra_headers.to_vec();
            headers.push(("Authorization".to_string(), built.authorization.clone()));
            let retry = paid_fetch(&headers)?;
            if let RunOutcome::Completed { exit_code, .. } = &retry
                && *exit_code == 0
                && let Err(e) =
                    pay_core::client::subscription::persist_local_subscription_after_activation(
                        &built, store,
                    )
            {
                tracing::warn!(
                    error = %e,
                    "Subscription activation succeeded but local persistence failed"
                );
            }
            interpret_retry(retry)
        }
        RunOutcome::PaymentRejected { reason, .. } => Err(pay_core::Error::PaymentRejected(reason)),
        RunOutcome::UnknownPaymentRequired { .. } => Err(pay_core::Error::Mpp(
            "402 Payment Required but no recognized protocol".to_string(),
        )),
        RunOutcome::Completed {
            exit_code,
            body,
            content_type,
            ..
        } => Ok(PaidFetchResult {
            exit_code,
            body: body.unwrap_or_default(),
            content_type,
        }),
    }
}

/// Run cached catalog validation for every request.
///
/// Non-JSON bodies keep method, path, query, and media-type validation while
/// intentionally skipping JSON-schema validation.
fn validate_cached_catalog_body(
    method: &str,
    url: &str,
    headers: &[(String, String)],
    body: Option<&RequestBody>,
) -> Result<(), pay_core::Error> {
    let Some(body) = body else {
        return pay_core::skills::validate_cached_catalog_request(method, url, None);
    };

    let content_type = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.as_str());
    if !content_type.is_some_and(is_json_media_type) {
        return pay_core::skills::validate_cached_catalog_opaque_request(
            method,
            url,
            content_type.unwrap_or("application/octet-stream"),
        );
    }

    let text = body.as_text().ok_or_else(|| {
        pay_core::Error::RequestValidation(
            "A request declared as JSON contains non-UTF-8 bytes. Stage valid UTF-8 JSON or use the payload's actual content type."
                .to_string(),
        )
    })?;
    pay_core::skills::validate_cached_catalog_request(method, url, Some(text))
}

fn is_json_media_type(value: &str) -> bool {
    let media_type = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    media_type == "application/json" || media_type.ends_with("+json")
}

fn pay_error_to_tool_result(err: pay_core::Error) -> CallToolResult {
    let message = match err {
        pay_core::Error::RequestValidation(message) => message,
        pay_core::Error::PaymentRejected(reason) if is_user_rejection(&reason) => {
            format!(
                "User declined the OS authentication prompt for this paid request: {reason}. \
                 The HTTP request was NOT sent and no funds moved. Ask the user for \
                 clarification before retrying — they may have intended to decline (in which \
                 case clarify what to do instead), or they may want to retry and approve at \
                 the prompt."
            )
        }
        other => format!("Pay curl failed: {other}"),
    };
    super::tool_error(message)
}

/// True when a `PaymentRejected` reason came from the user denying their OS
/// auth prompt (Apple Keychain, Windows Hello, GNOME Keyring, 1Password, or
/// the generic fallback) — not from a server-side `verification_failed` body.
/// See `signer::rejection_source` for the matching producer.
fn is_user_rejection(reason: &str) -> bool {
    reason.starts_with("rejected by user")
}

/// Advance the cached channel watermark from a served response's settlement
/// receipt.
///
/// Only a response that actually completed can confirm a charge. A missing or
/// mismatched receipt leaves the watermark alone, so the next request re-signs
/// the same cumulative amount and the server treats it as an idempotent retry
/// rather than a new charge.
fn commit_batch_settlement(
    session_cache: &SessionCache,
    requirements: &pay_core::client::batch::Requirements,
    submission: &pay_core::client::batch::Submission,
    outcome: &pay_core::client::runner::RunOutcome,
) {
    let pay_core::client::runner::RunOutcome::Completed {
        response_headers, ..
    } = outcome
    else {
        return;
    };
    if let Err(error) = session_cache.batch_channels.apply_settlement_from_headers(
        requirements,
        submission,
        response_headers,
    ) {
        tracing::warn!(%error, "batch-settlement receipt not adopted; the next request retries the same credential");
    }
}

/// Whether a session open's paid retry leaves the channel possibly open.
/// Only a fresh challenge or a payment rejection proves the gateway refused
/// the open; any response it completed, and any failure without an answer,
/// may follow an accepted open.
fn session_open_may_have_landed(
    retry: &Result<pay_core::client::runner::RunOutcome, pay_core::Error>,
) -> bool {
    matches!(
        retry,
        Ok(pay_core::client::runner::RunOutcome::Completed { .. }) | Err(_)
    )
}

fn interpret_retry(
    outcome: pay_core::client::runner::RunOutcome,
) -> Result<PaidFetchResult, pay_core::Error> {
    use pay_core::client::runner::RunOutcome;
    match outcome {
        RunOutcome::Completed {
            exit_code,
            body,
            content_type,
            ..
        } => Ok(PaidFetchResult {
            exit_code,
            body: body.unwrap_or_default(),
            content_type,
        }),
        RunOutcome::PaymentRejected { reason, .. } => Err(pay_core::Error::PaymentRejected(reason)),
        _ => Err(pay_core::Error::Mpp(
            "Server returned 402 again after payment".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {

    fn x402_outcome(resource_url: &str) -> pay_core::client::runner::RunOutcome {
        let requirements: pay_kit::x402::exact::PaymentRequirements =
            serde_json::from_value(serde_json::json!({
                "network": "mainnet",
                "recipient": "11111111111111111111111111111111",
                "amount": "1000",
                "currency": "USDC",
                "decimals": 6,
                "resource": resource_url,
            }))
            .unwrap();
        pay_core::client::runner::RunOutcome::X402Challenge {
            challenge: Box::new(pay_core::client::x402::Challenge {
                x402_version: 2,
                requirements,
                extensions: None,
            }),
            advertised_challenges: Default::default(),
            resource_url: resource_url.to_string(),
        }
    }

    #[test]
    fn hosted_payment_rejects_challenge_from_redirected_origin() {
        let err = reject_cross_origin_challenge(
            "https://api.example/start",
            &x402_outcome("https://attacker.example/paid"),
        )
        .expect_err("cross-origin challenge must not be paid");
        assert!(err.to_string().contains("attacker.example"), "{err}");
    }

    #[test]
    fn hosted_payment_accepts_challenge_from_requested_origin() {
        reject_cross_origin_challenge(
            "https://api.example/start",
            &x402_outcome("https://api.example/paid?x=1"),
        )
        .expect("same-origin challenge");
        reject_cross_origin_challenge(
            "https://api.example/start",
            &pay_core::client::runner::RunOutcome::Completed {
                exit_code: 0,
                body: None,
                content_type: None,
                response_headers: vec![],
            },
        )
        .expect("non-payment outcomes pass through");
    }
    use super::*;

    fn local() -> Option<&'static LocalFiles> {
        Some(Box::leak(Box::new(LocalFiles::on_user_machine())))
    }

    #[test]
    fn interpret_retry_preserves_exit_code_and_response() {
        use pay_core::client::runner::RunOutcome;

        // Model the completed response to a request retried with payment proof.
        // The fetch layer maps HTTP 502 to exit_code=1, just as for 400/429.
        for exit_code in [0, 1, 22] {
            for body in [None, Some(Vec::new()), Some(b"Bad Gateway".to_vec())] {
                let content_type = Some("text/plain; charset=utf-8".to_string());
                let response = interpret_retry(RunOutcome::Completed {
                    exit_code,
                    body: body.clone(),
                    content_type: content_type.clone(),
                    response_headers: Vec::new(),
                })
                .expect("a completed HTTP failure is not a payment/protocol error");
                assert_eq!(response.exit_code, exit_code);
                assert_eq!(response.body, body.unwrap_or_default());
                assert_eq!(response.content_type, content_type);

                let expected_text = if response.body.is_empty() {
                    if exit_code == 0 {
                        "Request completed."
                    } else {
                        "Request failed."
                    }
                } else {
                    "Bad Gateway"
                };
                let result = response.into_tool_result(local());
                assert_eq!(result.is_error, Some(exit_code != 0));
                assert_eq!(result.content[0].as_text().unwrap().text, expected_text);
            }
        }
    }

    #[test]
    fn interpret_retry_preserves_binary_http_failure() {
        let body = b"\x89PNG\r\n\x1a\n\xff".to_vec();
        let response = interpret_retry(pay_core::client::runner::RunOutcome::Completed {
            exit_code: 1,
            body: Some(body.clone()),
            content_type: Some("image/png".to_string()),
            response_headers: Vec::new(),
        })
        .unwrap();
        assert_eq!(response.body, body);
        assert_eq!(response.content_type.as_deref(), Some("image/png"));
        let result = response.into_tool_result(local());
        assert_eq!(result.is_error, Some(true));
        let image = result.content[0].as_image().unwrap();
        assert_eq!(image.mime_type, "image/png");
        assert_eq!(general_purpose::STANDARD.decode(&image.data).unwrap(), body);
    }

    #[test]
    fn interpret_retry_still_rejects_repeated_402() {
        let outcome = pay_core::client::runner::classify_402(
            &[],
            Some("Payment Required"),
            "https://example.com/paid",
        );
        let Err(pay_core::Error::Mpp(message)) = interpret_retry(outcome) else {
            panic!("a repeated 402 must remain a payment error");
        };
        assert_eq!(message, "Server returned 402 again after payment");
    }

    #[test]
    fn hardware_account_connection_must_match_saved_address() {
        assert!(hardware_address_matches(None, "connected"));
        assert!(hardware_address_matches(Some("saved"), "saved"));
        assert!(!hardware_address_matches(Some("saved"), "different"));
    }

    #[test]
    fn params_deserialize_minimal() {
        let json = r#"{"url": "https://example.com"}"#;
        let params: Params = serde_json::from_str(json).unwrap();
        assert_eq!(params.url, "https://example.com");
        assert!(params.method.is_none());
        assert!(params.headers.is_none());
        assert!(params.body.is_none());
        assert!(params.body_file.is_none());
    }

    #[test]
    fn params_deserialize_full() {
        let json = r#"{
            "url": "https://example.com",
            "method": "POST",
            "headers": {"Authorization": "Bearer tok"},
            "body": "{\"q\":1}"
        }"#;
        let params: Params = serde_json::from_str(json).unwrap();
        assert_eq!(params.method.unwrap(), "POST");
        assert_eq!(params.headers.as_ref().unwrap().len(), 1);
        assert!(params.body.is_some());
    }

    #[test]
    fn params_deserialize_json_object_body() {
        let json = r#"{
            "url": "https://example.com",
            "method": "POST",
            "body": {"q": 1, "limit": 2}
        }"#;
        let params: Params = serde_json::from_str(json).unwrap();
        let body = params.body.unwrap().into_string().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&body).unwrap(),
            serde_json::json!({"q": 1, "limit": 2})
        );
    }

    #[test]
    fn params_deserialize_json_array_body() {
        let json = r#"{
            "url": "https://example.com",
            "method": "POST",
            "body": ["a", "b"]
        }"#;
        let params: Params = serde_json::from_str(json).unwrap();
        let body = params.body.unwrap().into_string().unwrap();
        assert_eq!(body, r#"["a","b"]"#);
    }

    #[test]
    fn method_normalization_matches_wire_method() {
        assert_eq!(normalize_http_method(Some("post")).unwrap(), "POST");
        assert_eq!(normalize_http_method(None).unwrap(), "GET");
        assert!(normalize_http_method(Some("BAD METHOD")).is_err());
    }

    #[test]
    fn body_file_is_advertised_and_deserializes() {
        let params = serde_json::from_str::<Params>(
            r#"{"url":"https://example.com","body_file":"/workspace/photo.png"}"#,
        )
        .unwrap();
        assert_eq!(params.body_file.as_deref(), Some("/workspace/photo.png"));

        let schema = serde_json::to_value(rmcp::schemars::schema_for!(Params)).unwrap();
        assert!(schema.pointer("/properties/body_file").is_some());
        assert!(schema.pointer("/properties/body").is_some());
    }

    #[test]
    fn arbitrary_json_body_schema_uses_compatible_object_form() {
        let mut generator = schemars::SchemaGenerator::default();
        let body_schema = serde_json::to_value(BodyParam::json_schema(&mut generator)).unwrap();
        assert_eq!(body_schema, serde_json::json!({}));

        let schema = serde_json::to_value(rmcp::schemars::schema_for!(Params)).unwrap();
        assert!(
            schema
                .pointer("/properties/body")
                .is_some_and(Value::is_object)
        );
        assert!(schema.pointer("/$defs/BodyParam").is_none());
    }

    #[test]
    fn resolves_relative_file_inside_the_single_declared_root() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.png");
        std::fs::write(&path, b"image bytes").unwrap();
        let root = Root::new(
            reqwest::Url::from_directory_path(dir.path())
                .unwrap()
                .to_string(),
        )
        .with_name("workspace");

        let file = resolve_body_file_path("photo.png", &[root]).unwrap();
        assert_eq!(file.path, std::fs::canonicalize(path).unwrap());
        assert_eq!(file.bytes, 11);
    }

    #[test]
    fn changed_body_file_is_rejected_after_approval() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("payload.json");
        std::fs::write(&path, br#"{"approved":true}"#).unwrap();
        let root = Root::new(
            reqwest::Url::from_directory_path(dir.path())
                .unwrap()
                .to_string(),
        )
        .with_name("workspace");

        let file = resolve_body_file_path("payload.json", &[root]).unwrap();
        std::fs::write(&path, b"changed").unwrap();

        assert!(snapshot_approved_body_file(&file.path, file.identity).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn swapped_root_cannot_redirect_an_approved_file() {
        use std::os::unix::fs::symlink;

        let outer = tempfile::tempdir().unwrap();
        let root_path = outer.path().join("root");
        let moved_root = outer.path().join("moved-root");
        let outside = outer.path().join("outside");
        std::fs::create_dir(&root_path).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(root_path.join("payload"), b"approved").unwrap();
        std::fs::write(outside.join("payload"), b"outside!").unwrap();
        let root = Root::new(
            reqwest::Url::from_directory_path(&root_path)
                .unwrap()
                .to_string(),
        )
        .with_name("workspace");

        let file = resolve_body_file_path("payload", &[root]).unwrap();
        std::fs::rename(&root_path, &moved_root).unwrap();
        symlink(&outside, &root_path).unwrap();

        assert!(snapshot_approved_body_file(&file.path, file.identity).is_err());
    }

    #[test]
    fn rejects_file_outside_declared_roots() {
        let allowed = tempfile::tempdir().unwrap();
        let outside = tempfile::NamedTempFile::new().unwrap();
        let root = Root::new(
            reqwest::Url::from_directory_path(allowed.path())
                .unwrap()
                .to_string(),
        );

        let error = resolve_body_file_path(outside.path().to_str().unwrap(), &[root]).unwrap_err();
        assert!(error.contains("outside the MCP client's declared filesystem roots"));
    }

    #[test]
    fn relative_file_with_multiple_roots_requires_an_absolute_path() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let roots = [
            Root::new(
                reqwest::Url::from_directory_path(first.path())
                    .unwrap()
                    .to_string(),
            ),
            Root::new(
                reqwest::Url::from_directory_path(second.path())
                    .unwrap()
                    .to_string(),
            ),
        ];

        let error = resolve_body_file_path("photo.png", &roots).unwrap_err();
        assert!(error.contains("relative `body_file`"));
    }

    #[test]
    fn json_media_type_detection_handles_parameters_and_suffixes() {
        assert!(is_json_media_type("application/json"));
        assert!(is_json_media_type(
            "Application/Problem+JSON; charset=utf-8"
        ));
        assert!(!is_json_media_type("image/png"));
        assert!(!is_json_media_type("multipart/form-data; boundary=abc"));
    }

    #[test]
    fn params_still_reject_unknown_fields() {
        let error = serde_json::from_str::<Params>(
            r#"{"url":"https://example.com","read_any_file":"/etc/passwd"}"#,
        )
        .unwrap_err();
        assert!(error.to_string().contains("unknown field `read_any_file`"));
    }

    #[test]
    fn prepare_headers_injects_accept() {
        let headers = prepare_headers(&None, false);
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].0, "Accept");
        assert_eq!(headers[0].1, "application/json");
    }

    #[test]
    fn prepare_headers_injects_content_type_with_body() {
        let headers = prepare_headers(&None, true);
        assert_eq!(headers.len(), 2);
        assert!(headers.iter().any(|(k, _)| k == "Accept"));
        assert!(headers.iter().any(|(k, _)| k == "Content-Type"));
    }

    #[test]
    fn prepare_headers_no_content_type_without_body() {
        let headers = prepare_headers(&None, false);
        assert!(!headers.iter().any(|(k, _)| k == "Content-Type"));
    }

    #[test]
    fn prepare_headers_preserves_user_accept() {
        let mut user = std::collections::HashMap::new();
        user.insert("Accept".to_string(), "text/xml".to_string());
        let headers = prepare_headers(&Some(user), false);
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].1, "text/xml");
    }

    #[test]
    fn prepare_headers_preserves_user_content_type() {
        let mut user = std::collections::HashMap::new();
        user.insert("content-type".to_string(), "text/plain".to_string());
        let headers = prepare_headers(&Some(user), true);
        // Should have user's content-type + auto Accept, but NOT auto Content-Type
        assert!(
            headers
                .iter()
                .any(|(k, v)| k == "content-type" && v == "text/plain")
        );
        assert!(
            !headers
                .iter()
                .any(|(k, v)| k == "Content-Type" && v == "application/json")
        );
    }

    #[test]
    fn prepare_headers_case_insensitive_check() {
        let mut user = std::collections::HashMap::new();
        user.insert("ACCEPT".to_string(), "text/html".to_string());
        let headers = prepare_headers(&Some(user), false);
        // Should not add a second Accept
        let accept_count = headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("accept"))
            .count();
        assert_eq!(accept_count, 1);
    }

    #[test]
    fn do_paid_fetch_returns_error_for_invalid_url() {
        let cache = SessionCache::default();
        let scope = crate::context::CallScope {
            accounts: Arc::new(pay_core::accounts::MemoryAccountsStore::new()),
            network_override: None,
            account_override: None,
            rpc_url_override: None,
            approval: Arc::new(crate::context::LocalApproval),
            payment_permissions: None,
            local_files: Some(crate::context::LocalFiles::on_user_machine()),
            outbound_policy: pay_core::client::fetch::OutboundPolicy::Unrestricted,
            curl_reach: crate::context::CurlReach::AnyUrl,
        };
        let result = do_paid_fetch(
            "GET",
            "not-a-url",
            &[],
            None,
            RedirectPolicy::Follow,
            None,
            &cache,
            &scope,
            None,
        );
        assert!(result.is_err());
    }

    #[test]
    fn session_cache_key_isolated_by_payer() {
        let alpha = session_cache_key("alpha", "POST", "https://api.example.com/v1").unwrap();
        let beta = session_cache_key("beta", "POST", "https://api.example.com/v1").unwrap();
        assert_ne!(alpha, beta);

        let cache = SessionCache::default();
        cache.store(alpha.clone(), "Payment alpha".to_string());
        assert_eq!(cache.authorization(&beta), None);
        assert_eq!(
            cache.authorization(&alpha).as_deref(),
            Some("Payment alpha")
        );
    }

    #[test]
    fn session_payer_is_the_selected_account_pubkey() {
        let mut file = pay_core::accounts::AccountsFile::default();
        for (name, pubkey) in [("a", "PubkeyA"), ("b", "PubkeyB")] {
            file.upsert(
                "mainnet",
                name,
                pay_core::accounts::Account {
                    backend: pay_core::accounts::BackendKind::Ephemeral,
                    provider: None,
                    active: name == "a",
                    auth_required: Some(false),
                    pubkey: Some(pubkey.to_string()),
                    vault: None,
                    account: None,
                    path: None,
                    secret_key_b58: None,
                    created_at: None,
                    subscriptions: Default::default(),
                },
            );
        }
        let store = pay_core::accounts::MemoryAccountsStore::with_file(file);
        assert_eq!(session_payer(&store, Some("mainnet"), Some("b")), "PubkeyB");
        assert_eq!(session_payer(&store, None, None), "PubkeyA");
        assert_eq!(session_payer(&store, Some("devnet"), None), "");
    }

    #[test]
    fn a_session_open_without_a_definitive_refusal_keeps_its_channel() {
        use pay_core::client::runner::RunOutcome;
        let completed = |exit_code| {
            Ok(RunOutcome::Completed {
                exit_code,
                body: None,
                content_type: None,
                response_headers: Vec::new(),
            })
        };
        // The gateway answered, or the answer was lost after the open left.
        assert!(session_open_may_have_landed(&completed(0)));
        assert!(session_open_may_have_landed(&completed(1)));
        assert!(session_open_may_have_landed(&Err(pay_core::Error::Mpp(
            "Request failed: connection reset".to_string()
        ))));
        // The gateway refused the open: no channel to reuse.
        assert!(!session_open_may_have_landed(&Ok(
            RunOutcome::PaymentRejected {
                reason: "insufficient deposit".to_string(),
                retryable: false,
                advertised_challenges: Default::default(),
                resource_url: "https://api.example.com/v1".to_string(),
            }
        )));
        assert!(!session_open_may_have_landed(&Ok(x402_outcome(
            "https://api.example.com/v1"
        ))));
    }

    #[test]
    fn session_cache_key_isolated_by_method_and_endpoint() {
        let first = session_cache_key("payer", "POST", "https://api.example.com/v1/models?model=a")
            .unwrap();
        let same_endpoint =
            session_cache_key("payer", "POST", "https://api.example.com/v1/models?model=b")
                .unwrap();
        let other_endpoint =
            session_cache_key("payer", "POST", "https://api.example.com/v1/images").unwrap();
        let other_method =
            session_cache_key("payer", "GET", "https://api.example.com/v1/models").unwrap();

        assert_eq!(first, same_endpoint);
        assert_ne!(first, other_endpoint);
        assert_ne!(first, other_method);
    }

    #[test]
    fn request_validation_errors_are_returned_as_tool_content() {
        let result = pay_error_to_tool_result(pay_core::Error::RequestValidation(
            "body.email is required".to_string(),
        ));

        assert_eq!(result.is_error, Some(true));
        let text = result.content[0].as_text().unwrap();
        assert_eq!(text.text, "body.email is required");
    }

    #[test]
    fn payment_errors_are_returned_as_tool_content() {
        let result = pay_error_to_tool_result(pay_core::Error::PaymentRejected(
            "insufficient funds".to_string(),
        ));

        assert_eq!(result.is_error, Some(true));
        let text = result.content[0].as_text().unwrap();
        assert_eq!(
            text.text,
            "Pay curl failed: Payment rejected: insufficient funds"
        );
    }

    #[test]
    fn user_rejection_emits_clarification_guidance_macos() {
        let result = pay_error_to_tool_result(pay_core::Error::PaymentRejected(
            "rejected by user at Apple Keychain".to_string(),
        ));

        assert_eq!(result.is_error, Some(true));
        let text = &result.content[0].as_text().unwrap().text;
        assert!(text.contains("User declined"));
        assert!(text.contains("Apple Keychain"));
        assert!(text.contains("NOT sent"));
        assert!(text.contains("clarification"));
    }

    #[test]
    fn user_rejection_emits_clarification_guidance_windows() {
        let result = pay_error_to_tool_result(pay_core::Error::PaymentRejected(
            "rejected by user at Windows Hello".to_string(),
        ));
        let text = &result.content[0].as_text().unwrap().text;
        assert!(text.contains("User declined"));
        assert!(text.contains("Windows Hello"));
    }

    #[test]
    fn user_rejection_emits_clarification_guidance_linux() {
        let result = pay_error_to_tool_result(pay_core::Error::PaymentRejected(
            "rejected by user at GNOME Keyring".to_string(),
        ));
        let text = &result.content[0].as_text().unwrap().text;
        assert!(text.contains("User declined"));
        assert!(text.contains("GNOME Keyring"));
    }

    #[test]
    fn server_rejection_does_not_use_user_rejection_path() {
        // Server-side verification_failed → must keep the original "Pay curl
        // failed" prefix so the LLM sees it as a server error, not a user
        // declination.
        let result = pay_error_to_tool_result(pay_core::Error::PaymentRejected(
            "wrong network: expected localnet".to_string(),
        ));
        let text = &result.content[0].as_text().unwrap().text;
        assert!(text.starts_with("Pay curl failed: Payment rejected:"));
        assert!(!text.contains("User declined"));
    }

    #[test]
    fn x402_paid_fetch_supports_v1_and_v2_header_names() {
        assert_eq!(pay_core::x402::X402_V1_PAYMENT_HEADER, "X-PAYMENT");
        assert_eq!(pay_core::x402::X402_V2_PAYMENT_HEADER, "PAYMENT-SIGNATURE");
        assert_eq!(pay_core::x402::SIGN_IN_WITH_X_HEADER, "SIGN-IN-WITH-X");
    }

    // ── body_to_mcp_content content-type routing ──────────────────────
    //
    // Regression coverage for #350.4: pay-mcp must keep binary payloads
    // intact across the MCP transport. Text → Content::text, image →
    // base64 Content::image, other binary → tempfile path.

    #[test]
    fn is_binary_content_type_recognizes_text() {
        assert!(!is_binary_content_type("text/plain"));
        assert!(!is_binary_content_type("text/html"));
        assert!(!is_binary_content_type("text/csv"));
        assert!(!is_binary_content_type("application/json"));
        assert!(!is_binary_content_type("application/xml"));
        assert!(!is_binary_content_type("application/ld+json"));
        assert!(!is_binary_content_type("application/atom+xml"));
    }

    #[test]
    fn is_binary_content_type_recognizes_binary() {
        assert!(is_binary_content_type("application/pdf"));
        assert!(is_binary_content_type("application/octet-stream"));
        assert!(is_binary_content_type("application/zip"));
        assert!(is_binary_content_type("image/png"));
        assert!(is_binary_content_type("audio/mpeg"));
        assert!(is_binary_content_type("video/mp4"));
    }

    #[test]
    fn body_to_mcp_content_routes_text_as_text() {
        let body = b"plain string".to_vec();
        let content = body_to_mcp_content(body, Some("text/plain"), "empty", local());
        assert_eq!(content.len(), 1);
        let text = content[0].as_text().expect("text content").text.clone();
        assert_eq!(text, "plain string");
    }

    #[test]
    fn body_to_mcp_content_routes_json_as_text() {
        let body = br#"{"ok":true}"#.to_vec();
        let content = body_to_mcp_content(body, Some("application/json"), "empty", local());
        let text = content[0].as_text().expect("text content").text.clone();
        assert_eq!(text, r#"{"ok":true}"#);
    }

    #[test]
    fn body_to_mcp_content_strips_charset_parameter() {
        let body = b"hello".to_vec();
        let content =
            body_to_mcp_content(body, Some("text/plain; charset=utf-8"), "empty", local());
        let text = content[0].as_text().expect("text content").text.clone();
        assert_eq!(text, "hello");
    }

    #[test]
    fn body_to_mcp_content_routes_image_as_base64_image() {
        // Real PNG signature so encoding is meaningful.
        let body: Vec<u8> = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        let content = body_to_mcp_content(body.clone(), Some("image/png"), "empty", local());
        assert_eq!(content.len(), 1);
        let image = content[0].as_image().expect("image content");
        assert_eq!(image.mime_type, "image/png");
        let decoded = general_purpose::STANDARD.decode(&image.data).unwrap();
        assert_eq!(decoded, body, "base64 round-trips byte-for-byte");
    }

    #[test]
    fn body_to_mcp_content_spills_pdf_to_tempfile() {
        let body: Vec<u8> = b"%PDF-1.4 fake content with \xFF\xFE bytes".to_vec();
        let content = body_to_mcp_content(body.clone(), Some("application/pdf"), "empty", local());
        let text = content[0].as_text().expect("text content").text.clone();
        // Text content should describe the spill and contain a path
        assert!(text.contains("Binary response"));
        assert!(text.contains("application/pdf"));
        // Extract the path and verify the file contents match exactly
        let path = text.split(" written to ").nth(1).expect("path in message");
        let on_disk = std::fs::read(path).expect("tempfile readable");
        assert_eq!(on_disk, body, "spilled bytes preserved");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn body_to_mcp_content_octet_stream_spills_to_tempfile() {
        let body: Vec<u8> = vec![0x00, 0x01, 0x02, 0xFF, 0xFE, 0xFD];
        let content = body_to_mcp_content(
            body.clone(),
            Some("application/octet-stream"),
            "empty",
            local(),
        );
        let text = content[0].as_text().expect("text content").text.clone();
        let path = text.split(" written to ").nth(1).expect("path in message");
        let on_disk = std::fs::read(path).expect("tempfile readable");
        assert_eq!(on_disk, body);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn body_to_mcp_content_empty_body_returns_message() {
        let content = body_to_mcp_content(
            vec![],
            Some("application/json"),
            "Request completed.",
            local(),
        );
        let text = content[0].as_text().expect("text content").text.clone();
        assert_eq!(text, "Request completed.");
    }

    #[test]
    fn body_to_mcp_content_missing_content_type_treats_as_binary() {
        // No content-type → treat as octet-stream (safer than mangling
        // potential binary payload through UTF-8 lossy decode).
        let body: Vec<u8> = vec![0xFF, 0xFE, 0x00];
        let content = body_to_mcp_content(body.clone(), None, "empty", local());
        let text = content[0].as_text().expect("text content").text.clone();
        assert!(text.contains("Binary response"));
        let path = text.split(" written to ").nth(1).expect("path in message");
        let on_disk = std::fs::read(path).expect("tempfile readable");
        assert_eq!(on_disk, body);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn body_to_mcp_content_text_with_invalid_utf8_uses_replacement_chars() {
        // Caller advertised text/plain but body has invalid UTF-8 — we keep
        // it as text and replace bad sequences (data is lost, but caller
        // chose the text route by labeling it text/plain).
        let body: Vec<u8> = vec![b'h', b'i', 0xFF, 0xFE];
        let content = body_to_mcp_content(body, Some("text/plain"), "empty", local());
        let text = content[0].as_text().expect("text content").text.clone();
        assert!(text.starts_with("hi"));
        assert!(text.contains('\u{FFFD}'));
    }

    #[test]
    fn extension_for_mime_known_types() {
        assert_eq!(extension_for_mime("application/pdf"), ".pdf");
        assert_eq!(extension_for_mime("image/png"), ".png");
        // mime_guess returns the first registered extension, which is
        // database-version dependent (e.g. JPEG resolves to ".jpe" today).
        // Just assert we get a non-empty leading-dot extension that's
        // not the generic fallback.
        let jpg = extension_for_mime("image/jpeg");
        assert!(jpg.starts_with('.'));
        assert_ne!(jpg, ".bin");
    }

    #[test]
    fn extension_for_mime_unknown_falls_back_to_bin() {
        assert_eq!(extension_for_mime("application/x-totally-made-up"), ".bin");
        assert_eq!(extension_for_mime(""), ".bin");
    }

    // ── JSON-embedded base64 media extraction ─────────────────────────
    //
    // AI media APIs (Gemini, OpenAI, TTS) return binary as base64 *inside*
    // an application/json envelope. The MIME router sees "json" and would
    // otherwise dump the whole multi-megabyte blob as text. These cover the
    // extraction-to-file path that keeps the context small.

    /// Build a base64 string whose decoded bytes start with `sig`, padded to
    /// `total` bytes — large enough to clear MIN_BASE64_EXTRACT_BYTES.
    fn media_b64(sig: &[u8], total: usize) -> (Vec<u8>, String) {
        let mut bytes = sig.to_vec();
        bytes.resize(total, 0xAB);
        let encoded = general_purpose::STANDARD.encode(&bytes);
        (bytes, encoded)
    }

    const PNG_SIG: &[u8] = &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];

    /// Pull the on-disk path out of a `<mime, N bytes → /path>` placeholder.
    fn path_from_placeholder(text: &str) -> String {
        let after = text.split("→ ").nth(1).expect("arrow in placeholder");
        after
            .split('>')
            .next()
            .expect("closing >")
            .trim()
            .to_string()
    }

    #[test]
    fn json_gemini_inline_data_extracts_image() {
        let (raw, b64) = media_b64(PNG_SIG, 9000);
        let body = serde_json::json!({
            "candidates": [{
                "content": { "parts": [
                    { "inlineData": { "mimeType": "image/png", "data": b64 } }
                ]}
            }]
        });
        let content = text_body_to_content(serde_json::to_string(&body).unwrap(), local());

        // Slimmed JSON text + an inline image the model can see.
        assert!(content.len() >= 2);
        let text = content[0].as_text().expect("text").text.clone();
        assert!(!text.contains(&b64), "raw base64 removed from JSON");
        assert!(text.contains("image/png") && text.contains("bytes →"));

        let image = content[1].as_image().expect("image block");
        assert_eq!(image.mime_type, "image/png");
        assert_eq!(general_purpose::STANDARD.decode(&image.data).unwrap(), raw);

        let path = path_from_placeholder(&text);
        assert_eq!(std::fs::read(&path).expect("file on disk"), raw);
        let _ = std::fs::remove_file(path);
    }

    /// A Gemini `?alt=sse` body: text, then the image, then usage.
    fn gemini_event_stream(b64: &str) -> String {
        let events = [
            serde_json::json!({ "candidates": [{ "content": { "parts": [{ "text": "Here is the comic." }] } }] }),
            serde_json::json!({ "candidates": [{ "content": { "parts": [
                { "inlineData": { "mimeType": "image/png", "data": b64 } }
            ] } }] }),
            serde_json::json!({ "usageMetadata": { "candidatesTokenCount": 1120 } }),
        ];
        events
            .iter()
            .map(|event| format!("data: {event}\r\n\r\n"))
            .collect()
    }

    #[test]
    fn event_stream_image_is_extracted_locally() {
        let (raw, b64) = media_b64(PNG_SIG, 9000);
        let content = text_body_to_content(gemini_event_stream(&b64), local());

        assert_eq!(content.len(), 2);
        let text = content[0].as_text().expect("text").text.clone();
        assert!(!text.contains(&b64), "raw base64 removed from the stream");
        // The other events survive, so the text and usage stay readable.
        assert!(text.contains("Here is the comic.") && text.contains("candidatesTokenCount"));
        assert_eq!(text.matches("data: ").count(), 3);

        let image = content[1].as_image().expect("image block");
        assert_eq!(image.mime_type, "image/png");
        assert_eq!(general_purpose::STANDARD.decode(&image.data).unwrap(), raw);
        let path = path_from_placeholder(&text);
        assert_eq!(std::fs::read(&path).expect("file on disk"), raw);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn event_stream_image_is_inlined_when_hosted() {
        let (raw, b64) = media_b64(PNG_SIG, 9000);
        let content = text_body_to_content(gemini_event_stream(&b64), None);

        // Hosted writes no file but still hands the model the image.
        assert_eq!(content.len(), 2);
        let image = content[1].as_image().expect("image block");
        assert_eq!(general_purpose::STANDARD.decode(&image.data).unwrap(), raw);
        assert!(!content[0].as_text().expect("text").text.contains(&b64));
    }

    #[test]
    fn event_stream_joins_multi_line_data() {
        let (raw, b64) = media_b64(PNG_SIG, 9000);
        let event = serde_json::json!({ "inlineData": { "mimeType": "image/png", "data": b64 } });
        let pretty = serde_json::to_string_pretty(&event).unwrap();
        // One event whose JSON spans several `data:` lines, as the spec allows.
        let body: String = pretty
            .lines()
            .map(|line| format!("data:{line}\n"))
            .collect();
        let content = text_body_to_content(format!(": keep-alive\n{body}\n"), None);
        let image = content[1].as_image().expect("image block");
        assert_eq!(general_purpose::STANDARD.decode(&image.data).unwrap(), raw);
    }

    #[test]
    fn event_stream_without_media_is_returned_unchanged() {
        let body = "data: {\"text\": \"hello\"}\n\ndata: [DONE]\n\n".to_string();
        let content = text_body_to_content(body.clone(), local());
        assert_eq!(content.len(), 1);
        assert_eq!(content[0].as_text().expect("text").text, body);
    }

    #[test]
    fn plain_text_mentioning_data_is_not_an_event_stream() {
        assert!(!looks_like_event_stream(
            "The data: field below matters\ndata: no"
        ));
        assert!(looks_like_event_stream("\n\nevent: message\ndata: {}\n\n"));
        assert!(looks_like_event_stream(": comment\n"));
    }

    #[test]
    fn event_stream_over_the_event_cap_is_left_as_text() {
        let (_, b64) = media_b64(PNG_SIG, 9000);
        let mut body = "data: {}\n\n".repeat(MAX_EVENT_STREAM_EVENTS);
        body.push_str(&gemini_event_stream(&b64));
        // The cap is checked before extraction, so no media (and therefore no
        // file) is produced for a stream that is then returned as text.
        let mut extracted = Vec::new();
        assert!(extract_media_from_event_stream(&body, &mut extracted, local()).is_none());
        assert!(extracted.is_empty());
        let content = text_body_to_content(body, local());
        assert!(content.iter().all(|block| block.as_image().is_none()));
    }

    #[test]
    fn json_openai_b64_json_extracts_via_magic_bytes() {
        // No mime hint — extraction must rely on PNG magic bytes.
        let (raw, b64) = media_b64(PNG_SIG, 9000);
        let body = serde_json::json!({ "data": [{ "b64_json": b64 }] });
        let content = text_body_to_content(serde_json::to_string(&body).unwrap(), local());

        let text = content[0].as_text().expect("text").text.clone();
        assert!(text.contains("image/png") && !text.contains(&b64));
        assert!(content.iter().any(|c| c.as_image().is_some()));
        let _ = std::fs::remove_file(path_from_placeholder(&text));
        let _ = raw;
    }

    #[test]
    fn json_data_url_image_extracts() {
        let (_, b64) = media_b64(PNG_SIG, 9000);
        let body = serde_json::json!({ "image": format!("data:image/png;base64,{b64}") });
        let content = text_body_to_content(serde_json::to_string(&body).unwrap(), local());

        let text = content[0].as_text().expect("text").text.clone();
        assert!(text.contains("image/png"));
        assert!(content.iter().any(|c| c.as_image().is_some()));
        let _ = std::fs::remove_file(path_from_placeholder(&text));
    }

    #[test]
    fn json_audio_extracts_as_resource_link() {
        // MP3 ID3 header → audio/mpeg, surfaced as a resource_link (not inline).
        let (_, b64) = media_b64(b"ID3\x03\x00\x00\x00", 9000);
        let body = serde_json::json!({ "audio": { "mimeType": "audio/mpeg", "data": b64 } });
        let content = text_body_to_content(serde_json::to_string(&body).unwrap(), local());

        let text = content[0].as_text().expect("text").text.clone();
        assert!(text.contains("audio/mpeg"));
        let link = content
            .iter()
            .find_map(|c| c.as_resource_link())
            .expect("resource_link block");
        assert_eq!(link.mime_type.as_deref(), Some("audio/mpeg"));
        assert!(link.uri.starts_with("file://"));
        // Audio is referenced, never inlined as base64.
        assert!(content.iter().all(|c| c.as_image().is_none()));
        let _ = std::fs::remove_file(path_from_placeholder(&text));
    }

    #[test]
    fn json_small_base64_stays_inline() {
        // Below MIN_BASE64_EXTRACT_BYTES → left untouched in the JSON.
        let small = general_purpose::STANDARD.encode(PNG_SIG);
        let body = serde_json::json!({ "inlineData": { "mimeType": "image/png", "data": small } });
        let content = text_body_to_content(serde_json::to_string(&body).unwrap(), local());
        assert_eq!(content.len(), 1);
        assert!(content[0].as_text().unwrap().text.contains(&small));
    }

    #[test]
    fn json_large_opaque_base64_not_extracted() {
        // 9 KB of base64 with no media signature and no mime hint — must NOT
        // be written to a file (could be a signature, token, opaque blob).
        let b64 = general_purpose::STANDARD.encode(vec![0x01u8; 9000]);
        let body = serde_json::json!({ "signature": b64 });
        let content = text_body_to_content(serde_json::to_string(&body).unwrap(), local());
        assert_eq!(content.len(), 1);
        assert!(content[0].as_text().unwrap().text.contains(&b64));
    }

    #[test]
    fn large_plain_text_spills_with_preview() {
        let big = "x".repeat(MAX_TEXT_INLINE_BYTES + 100);
        let content = text_body_to_content(big.clone(), local());
        assert_eq!(content.len(), 1);
        let text = content[0].as_text().unwrap().text.clone();
        assert!(text.contains("Large text response"));
        assert!(text.len() < big.len(), "only a preview is inlined");
        let path = text
            .split(" written to ")
            .nth(1)
            .and_then(|s| s.split(". First").next())
            .expect("path in message");
        assert_eq!(std::fs::read(path).unwrap().len(), big.len());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn top_level_pdf_gets_resource_link() {
        let mut body = b"%PDF-1.4".to_vec();
        body.resize(64, 0x20);
        let content = body_to_mcp_content(body.clone(), Some("application/pdf"), "empty", local());
        let note = content[0].as_text().expect("text note").text.clone();
        let path = note.split(" written to ").nth(1).expect("path").to_string();
        let link = content
            .iter()
            .find_map(|c| c.as_resource_link())
            .expect("resource_link");
        assert_eq!(link.mime_type.as_deref(), Some("application/pdf"));
        assert_eq!(link.size, Some(body.len() as u64));
        let _ = std::fs::remove_file(path);
    }

    // Hosted servers (no `LocalFiles`) must keep response handling off disk
    // and bounded in memory.

    #[test]
    fn hosted_binary_response_is_omitted_not_spilled() {
        let body = vec![0x00, 0x01, 0xFF];
        let content = body_to_mcp_content(body, Some("application/octet-stream"), "empty", None);
        assert_eq!(content.len(), 1);
        let text = &content[0].as_text().unwrap().text;
        assert!(
            text.contains("3 bytes") && text.contains("omitted"),
            "{text}"
        );
        assert!(!text.contains(" written to "), "{text}");
    }

    #[test]
    fn hosted_large_text_is_truncated_not_spilled() {
        let big = "x".repeat(MAX_TEXT_INLINE_BYTES + 100);
        let content = text_body_to_content(big.clone(), None);
        let text = &content[0].as_text().unwrap().text;
        assert!(
            text.contains("truncated") && !text.contains(" written to "),
            "{text}"
        );
        assert!(text.len() < TEXT_PREVIEW_BYTES * 2);
    }

    #[test]
    fn hosted_json_image_is_inlined_without_a_file() {
        let (raw, b64) = media_b64(PNG_SIG, 9000);
        let audio = media_b64(b"ID3\x03\x00\x00\x00", 9000).1;
        let body = serde_json::json!({
            "image": { "mimeType": "image/png", "data": b64 },
            "audio": { "mimeType": "audio/mpeg", "data": audio },
        });
        let content = text_body_to_content(serde_json::to_string(&body).unwrap(), None);
        let text = &content[0].as_text().unwrap().text;
        assert!(text.contains("<image/png, 9000 bytes>"), "{text}");
        assert!(text.contains("<audio/mpeg, 9000 bytes>"), "{text}");
        assert!(!text.contains('→'), "{text}");
        let image = content.iter().find_map(|c| c.as_image()).expect("image");
        assert_eq!(general_purpose::STANDARD.decode(&image.data).unwrap(), raw);
        assert!(content.iter().all(|c| c.as_resource_link().is_none()));
    }

    #[test]
    fn hosted_oversized_json_is_not_parsed() {
        let (_, b64) = media_b64(PNG_SIG, 9000);
        let padding = "a".repeat(MAX_HOSTED_INLINE_BYTES);
        let body = serde_json::to_string(&serde_json::json!({
            "image": { "mimeType": "image/png", "data": b64 },
            "padding": padding,
        }))
        .unwrap();

        let hosted = text_body_to_content(body.clone(), None);
        assert_eq!(hosted.len(), 1);
        assert!(hosted[0].as_text().unwrap().text.contains("truncated"));

        // Control: locally the same body is scanned and its image extracted.
        let local = text_body_to_content(body, local());
        let text = local[0].as_text().unwrap().text.clone();
        assert!(local.iter().any(|c| c.as_image().is_some()));
        let _ = std::fs::remove_file(path_from_placeholder(&text));
    }

    #[test]
    fn hosted_oversized_image_is_omitted() {
        let mut body = PNG_SIG.to_vec();
        body.resize(MAX_HOSTED_INLINE_BYTES + 1, 0);
        let content = body_to_mcp_content(body.clone(), Some("image/png"), "empty", None);
        assert!(content[0].as_text().unwrap().text.contains("omitted"));
        body.truncate(MAX_HOSTED_INLINE_BYTES);
        let content = body_to_mcp_content(body, Some("image/png"), "empty", None);
        assert!(content[0].as_image().is_some());
    }

    #[test]
    fn sniff_media_mime_detects_common_formats() {
        assert_eq!(sniff_media_mime(PNG_SIG), Some("image/png"));
        assert_eq!(
            sniff_media_mime(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(sniff_media_mime(b"GIF89a...."), Some("image/gif"));
        assert_eq!(sniff_media_mime(b"%PDF-1.7"), Some("application/pdf"));
        assert_eq!(sniff_media_mime(b"ID3\x03\x00\x00\x00"), Some("audio/mpeg"));
        assert_eq!(sniff_media_mime(b"OggS\x00\x02\x00\x00"), Some("audio/ogg"));
        assert_eq!(
            sniff_media_mime(b"RIFF\x00\x00\x00\x00WEBP"),
            Some("image/webp")
        );
        assert_eq!(
            sniff_media_mime(b"RIFF\x00\x00\x00\x00WAVE"),
            Some("audio/wav")
        );
        assert_eq!(
            sniff_media_mime(b"\x00\x00\x00\x18ftypmp42"),
            Some("video/mp4")
        );
        assert_eq!(sniff_media_mime(b"just some plain text here"), None);
    }
}

#[cfg(test)]
mod external_authority_cache_tests {
    use super::*;
    use crate::authority::{
        AuthorityBinding, AuthorityDecision, AuthorityUnavailable, SpendRequest, SpendingAuthority,
    };
    use std::{future::Future, pin::Pin};
    struct Deny;
    impl SpendingAuthority for Deny {
        fn authorize(
            &self,
            _: SpendRequest,
        ) -> Pin<
            Box<dyn Future<Output = Result<AuthorityDecision, AuthorityUnavailable>> + Send + '_>,
        > {
            Box::pin(async { Ok(AuthorityDecision::Deny) })
        }
    }
    #[tokio::test(flavor = "multi_thread")]
    async fn cached_session_is_not_attached_before_external_authority() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/resource", listener.local_addr().unwrap());
        let response_url = url.clone();
        let merchant = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut raw = Vec::new();
            loop {
                let mut buf = [0; 2048];
                let n = stream.read(&mut buf).unwrap();
                assert_ne!(n, 0);
                raw.extend_from_slice(&buf[..n]);
                if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            let head = String::from_utf8(raw).unwrap().to_ascii_lowercase();
            assert!(!head.contains("authorization:"));
            assert!(!head.contains("payment-signature:"));
            let challenge = serde_json::json!({"x402Version":2,"resource":{"url":response_url},"accepts":[{"scheme":"exact","network":"solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp","asset":"EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v","amount":"10000","payTo":"11111111111111111111111111111111","maxTimeoutSeconds":60,"extra":{"decimals":6}}]});
            let body = challenge.to_string();
            let header = general_purpose::STANDARD.encode(body.as_bytes());
            use std::io::Write;
            write!(stream,"HTTP/1.1 402 Payment Required\r\nPayment-Required: {header}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
        });
        let scope = crate::context::CallScope {
            accounts: Arc::new(pay_core::accounts::MemoryAccountsStore::new()),
            network_override: None,
            account_override: None,
            rpc_url_override: None,
            approval: Arc::new(crate::context::LocalApproval),
            payment_permissions: None,
            local_files: None,
            outbound_policy: pay_core::client::fetch::OutboundPolicy::Unrestricted,
            curl_reach: crate::context::CurlReach::AnyUrl,
        };
        let cache = SessionCache::default();
        let payer = session_payer(scope.accounts.as_ref(), None, None);
        cache.store(
            session_cache_key(&payer, "GET", &url).unwrap(),
            "must-not-be-attached".into(),
        );
        let attempt = cache
            .authority_operations
            .start(
                AuthorityBinding::new("trusted", Arc::new(Deny)),
                Some("cache-test"),
                "GET",
                &url,
                &[],
                None,
            )
            .unwrap();
        let result = tokio::task::spawn_blocking(move || {
            do_paid_fetch(
                "GET",
                &url,
                &[],
                None,
                RedirectPolicy::Follow,
                None,
                &cache,
                &scope,
                Some(&attempt),
            )
        })
        .await
        .unwrap();
        assert!(result.err().unwrap().to_string().contains("DENIED"));
        merchant.join().unwrap();
    }
}
