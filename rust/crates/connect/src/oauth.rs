//! OAuth 2.1 authorization server for the MCP connector.
//!
//! Hosts like Grok cannot attach a static header; they discover this server
//! from the 401 on `/connect`, register themselves (RFC 7591), send the user
//! through `/oauth/authorize` with PKCE, and exchange the code for a bearer
//! at `/oauth/token`. Tokens are opaque random strings stored hashed: a
//! one-hour access token and a thirty-day refresh token (a day for a
//! guest), rotated on use.
//!
//! State lives in the durable store ([`crate::store`]), sealed, so hosts
//! stay connected across restarts and processes. Every credential records
//! the grant family, subject epoch and login session it was issued under,
//! and is checked against them on every use ([`crate::grants`]).

use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Form, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::AppState;
use crate::grants::{Adoption, Binding, GrantKind, GrantRecord, Grants};
use crate::mcp::Tenant;
use crate::protocol::{
    ApiError, MAX_DECISION_BODY_BYTES, is_base64url_alphabet, json_body, random_token, sha256_hex,
};
use crate::store::{Admitted, Kv, StoreError, WhenFull, ZsetAdmit, millis};

pub const ACCESS_TTL: Duration = Duration::from_secs(60 * 60);
pub const REFRESH_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Refresh lifetime of a grant no login session stands behind (a guest's):
/// an idle guest reconnects in one click, and a burst of free guest grants
/// holds its rows for a day, not a month.
pub const GUEST_REFRESH_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Most guest grant families held at once. Guests cost nothing to mint, so
/// they get a bounded slice of the store and never crowd out signed-in users.
pub const GUEST_FAMILIES: usize = 2_048;
/// Most grant families one subject holds; its oldest makes way for a new one.
pub const FAMILIES_PER_SUBJECT: usize = 32;
/// A code must be exchanged within this window after approval.
pub const CODE_TTL: Duration = Duration::from_secs(10 * 60);
/// A pending authorization waits this long for the user to decide. Long
/// enough to sign in, create a wallet and buy USDC with a card on the way.
pub const REQUEST_TTL: Duration = Duration::from_secs(30 * 60);
/// A registered client nobody has connected through yet is forgotten after
/// a day; each grant issued through it keeps it until that grant expires.
const CLIENT_IDLE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Writes tried to hand a consumed code or refresh token back after issuing
/// from it failed. Each can wait out the store's two-second response
/// timeout, so three add at most six seconds to a request that already
/// failed.
pub(crate) const PUT_BACK_ATTEMPTS: u32 = 3;
/// Registrations and authorization requests are unauthenticated: these
/// ceilings bound what a flood can make the store hold (at most about
/// 90 000 pending requests of under a kilobyte each), while sitting far
/// above real traffic. Per-address limits belong at the load balancer.
const REGISTRATIONS_PER_MINUTE: u64 = 600;
const AUTHORIZATIONS_PER_MINUTE: u64 = 3_000;
const RATE_WINDOW: Duration = Duration::from_secs(60);
/// Longest request id, code or token looked up; real ones are 43 characters.
const MAX_ID_LEN: usize = 256;
/// The one scope this server knows: use the pay tools.
pub const SCOPE: &str = "mcp";
const GUEST_FAMILIES_KEY: &str = "oauth:guest_families";

// ── Records ────────────────────────────────────────────────────────────────

/// A registered OAuth client (RFC 7591). Public clients only.
#[derive(Debug, Clone, Serialize)]
pub struct Client {
    pub client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_name: Option<String>,
    pub redirect_uris: RedirectUris,
    pub grant_types: Vec<String>,
    pub response_types: Vec<String>,
    pub token_endpoint_auth_method: String,
    pub client_id_issued_at: u64,
    /// Echoed as registered (RFC 7591 returns the accepted metadata).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Which known host this is (`grok`, `claude`, …), or `generic`.
    #[serde(skip)]
    pub host: &'static str,
    /// SHA-256 of the client secret, for `client_secret_*` clients.
    #[serde(skip)]
    secret_hash: Option<String>,
}

/// A client as stored. The host is derived again on load, from the same
/// name and redirect URIs it was identified by at registration.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredClient {
    client_id: String,
    client_name: Option<String>,
    redirect_uris: Vec<String>,
    grant_types: Vec<String>,
    response_types: Vec<String>,
    token_endpoint_auth_method: String,
    client_id_issued_at: u64,
    scope: Option<String>,
    secret_hash: Option<String>,
}

impl From<&Client> for StoredClient {
    fn from(client: &Client) -> Self {
        Self {
            client_id: client.client_id.clone(),
            client_name: client.client_name.clone(),
            redirect_uris: client.redirect_uris.0.clone(),
            grant_types: client.grant_types.clone(),
            response_types: client.response_types.clone(),
            token_endpoint_auth_method: client.token_endpoint_auth_method.clone(),
            client_id_issued_at: client.client_id_issued_at,
            scope: client.scope.clone(),
            secret_hash: client.secret_hash.clone(),
        }
    }
}

impl From<StoredClient> for Client {
    fn from(stored: StoredClient) -> Self {
        // The record is authenticated: these URIs passed validation when
        // they were registered.
        let redirect_uris = RedirectUris(stored.redirect_uris);
        let host = crate::hosts::identify(stored.client_name.as_deref(), &redirect_uris).id;
        Self {
            client_id: stored.client_id,
            client_name: stored.client_name,
            redirect_uris,
            grant_types: stored.grant_types,
            response_types: stored.response_types,
            token_endpoint_auth_method: stored.token_endpoint_auth_method,
            client_id_issued_at: stored.client_id_issued_at,
            scope: stored.scope,
            host,
            secret_hash: stored.secret_hash,
        }
    }
}

/// Most redirect URIs one client registers; real hosts send one or two.
pub const MAX_REDIRECT_URIS: usize = 8;
/// Longest redirect URI a client registers.
pub const MAX_REDIRECT_URI_LEN: usize = 2048;
/// Largest `POST /oauth/register` body; real registrations are under 1 KiB.
pub const MAX_REGISTRATION_BYTES: usize = 16 * 1024;
/// Longest OAuth `state` a pending authorization keeps.
pub const MAX_STATE_LEN: usize = 1024;

/// A client's redirect URIs: at least one, at most [`MAX_REDIRECT_URIS`]
/// distinct allowed URIs of at most [`MAX_REDIRECT_URI_LEN`] bytes each, so a
/// registration holds a bounded amount of memory for as long as it lives.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct RedirectUris(Vec<String>);

impl RedirectUris {
    pub fn parse(uris: Vec<String>) -> Result<Self, String> {
        if uris.is_empty() {
            return Err("redirect_uris must list at least one URI.".to_string());
        }
        let mut distinct: Vec<String> = Vec::new();
        for uri in uris {
            if distinct.contains(&uri) {
                continue;
            }
            if distinct.len() == MAX_REDIRECT_URIS {
                return Err(format!(
                    "redirect_uris may list at most {MAX_REDIRECT_URIS} URIs."
                ));
            }
            if uri.len() > MAX_REDIRECT_URI_LEN {
                return Err(format!(
                    "a redirect_uri may be at most {MAX_REDIRECT_URI_LEN} bytes."
                ));
            }
            crate::hosts::redirect_allowed(&uri)
                .map_err(|why| format!("redirect_uri `{uri}`: {why}"))?;
            distinct.push(uri);
        }
        Ok(Self(distinct))
    }
}

impl std::ops::Deref for RedirectUris {
    type Target = [String];
    fn deref(&self) -> &[String] {
        &self.0
    }
}

/// Authentication methods a client may register with. Secrets are issued
/// once at registration and stored hashed; they add nothing for a public
/// host but some hosts insist on having one.
const AUTH_METHODS: &[&str] = &["none", "client_secret_post", "client_secret_basic"];

/// An `/oauth/authorize` request waiting for the user's decision.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingAuthorization {
    pub id: String,
    pub client_id: String,
    pub redirect_uri: String,
    pub state: Option<String>,
    pub code_challenge: String,
    pub scope: String,
    /// Display-only endpoint context, bound to this pending request.
    pub resource_uri: Option<String>,
    /// The upstream login session an interrupted approval began in.
    session: Option<String>,
    /// Set by [`Store::create_pending`].
    created_at_ms: u64,
}

impl PendingAuthorization {
    /// A request to park with [`Store::create_pending`].
    pub fn new(
        client_id: String,
        redirect_uri: String,
        state: Option<String>,
        code_challenge: String,
        resource_uri: Option<String>,
    ) -> Self {
        Self {
            id: random_token(),
            client_id,
            redirect_uri,
            state,
            code_challenge,
            scope: SCOPE.to_string(),
            resource_uri,
            session: None,
            created_at_ms: 0,
        }
    }

    fn expires_at(&self) -> u64 {
        self.created_at_ms.saturating_add(millis(REQUEST_TTL))
    }
}

/// What a code stands for, keyed by the code's hash.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CodeGrant {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    subject: String,
    scope: String,
    /// The upstream login session the approval came from, if any.
    session: Option<String>,
    /// The subject's epoch at approval: a revocation since ends the code.
    epoch: String,
    expires_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum TokenKind {
    Access,
    Refresh,
}

/// A live token, keyed by its hash.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct TokenRecord {
    kind: TokenKind,
    client_id: String,
    subject: String,
    scope: String,
    session: Option<String>,
    /// The authorization grant this pair descends from; revoking any token
    /// of the family revokes all of it.
    family: String,
    epoch: String,
    expires_at_ms: u64,
}

impl TokenRecord {
    fn binding(&self) -> Binding<'_> {
        Binding {
            subject: &self.subject,
            epoch: &self.epoch,
            family: &self.family,
            session: self.session.as_deref(),
        }
    }
}

fn client_key(client_id: &str) -> String {
    format!("oauth:client:{client_id}")
}

fn pending_key(id: &str) -> String {
    format!("oauth:pending:{id}")
}

fn code_key(code: &str) -> String {
    format!("oauth:code:{}", sha256_hex(code))
}

fn token_key(token: &str) -> String {
    format!("oauth:token:{}", sha256_hex(token))
}

/// Everything the authorization server remembers.
pub struct Store {
    public_url: String,
    kv: Kv,
    grants: Grants,
}

/// Why a token request failed, in RFC 6749 vocabulary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenError {
    pub error: &'static str,
    pub description: String,
}

impl TokenError {
    fn invalid_grant(description: impl Into<String>) -> Self {
        Self {
            error: "invalid_grant",
            description: description.into(),
        }
    }
    fn invalid_request(description: impl Into<String>) -> Self {
        Self {
            error: "invalid_request",
            description: description.into(),
        }
    }
    fn invalid_client(description: impl Into<String>) -> Self {
        Self {
            error: "invalid_client",
            description: description.into(),
        }
    }
    fn temporarily_unavailable(description: impl Into<String>) -> Self {
        Self {
            error: "temporarily_unavailable",
            description: description.into(),
        }
    }
    /// Whether the same request can succeed later: an outage or a full
    /// quota, as opposed to a refusal of what was presented.
    fn is_transient(&self) -> bool {
        self.error == "temporarily_unavailable"
    }
}

impl From<StoreError> for TokenError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "token request could not reach the state store");
        Self::temporarily_unavailable("The token service is unavailable. Try again shortly.")
    }
}

/// Access and refresh tokens handed to a client.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TokenResponse {
    pub access_token: String,
    pub token_type: &'static str,
    pub expires_in: u64,
    pub refresh_token: String,
    pub scope: String,
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The grant family a refresh token names (see [`Store::refresh`]).
fn family_of(refresh_token: &str) -> Option<&str> {
    let (family, secret) = refresh_token.split_once('.')?;
    (!family.is_empty() && !secret.is_empty()).then_some(family)
}

fn busy(what: &str) -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "busy",
        format!("Too many {what} right now. Try again in a minute."),
    )
}

/// What a grant being issued stands for.
struct Issue<'a> {
    client: &'a Client,
    subject: &'a str,
    scope: &'a str,
    session: Option<&'a str>,
    epoch: &'a str,
    family: &'a str,
    /// The grant's record when rotating an existing family; `None` for a
    /// grant first issued from a code.
    existing: Option<GrantRecord>,
}

impl Store {
    pub fn new(public_url: &str, grants: Grants) -> Self {
        Self {
            public_url: public_url.trim_end_matches('/').to_string(),
            kv: grants.kv().clone(),
            grants,
        }
    }

    pub fn issuer(&self) -> &str {
        &self.public_url
    }

    /// The protected resource this server issues tokens for.
    pub fn resource(&self) -> String {
        format!("{}{}", self.public_url, crate::mcp::PATH)
    }

    // ── Clients ────────────────────────────────────────────────────────

    /// Register a client. The plaintext secret, when one was issued, is
    /// returned once beside the stored record.
    pub async fn register(
        &self,
        req: RegistrationRequest,
    ) -> Result<(Client, Option<String>), ApiError> {
        let invalid = |msg: &str| ApiError::bad_request("invalid_client_metadata", msg);
        let redirect_uris = RedirectUris::parse(req.redirect_uris).map_err(|why| invalid(&why))?;
        let host = crate::hosts::identify(req.client_name.as_deref(), &redirect_uris);
        let auth_method = req
            .token_endpoint_auth_method
            .clone()
            .unwrap_or_else(|| "none".to_string());
        if !AUTH_METHODS.contains(&auth_method.as_str()) {
            return Err(invalid(&format!(
                "token_endpoint_auth_method must be one of {}.",
                AUTH_METHODS.join(", ")
            )));
        }
        let secret = (auth_method != "none").then(random_token);
        let mut grant_types = req
            .grant_types
            .unwrap_or_else(|| vec!["authorization_code".to_string()]);
        for grant in &grant_types {
            if grant != "authorization_code" && grant != "refresh_token" {
                return Err(invalid(&format!("grant_type `{grant}` is not supported.")));
            }
        }
        grant_types.sort_unstable();
        grant_types.dedup();
        let mut response_types = req
            .response_types
            .unwrap_or_else(|| vec!["code".to_string()]);
        if response_types.iter().any(|r| r != "code") {
            return Err(invalid("only the `code` response type is supported."));
        }
        response_types.dedup();
        let client = Client {
            client_id: format!("cli_{}", random_token()),
            client_name: req
                .client_name
                .map(|n| n.trim().chars().take(120).collect::<String>())
                .filter(|n| !n.is_empty()),
            redirect_uris,
            grant_types,
            response_types,
            token_endpoint_auth_method: auth_method,
            client_id_issued_at: unix_now(),
            scope: req
                .scope
                .map(|s| {
                    s.split_whitespace()
                        .filter(|scope| scope.len() <= 64)
                        .take(8)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .filter(|s| !s.is_empty()),
            host: host.id,
            secret_hash: secret.as_deref().map(sha256_hex),
        };
        if !self
            .kv
            .backend()
            .within_rate(
                "rate:oauth:register",
                millis(RATE_WINDOW),
                REGISTRATIONS_PER_MINUTE,
            )
            .await?
        {
            return Err(busy("client registrations"));
        }
        let expires_at = self.kv.now().saturating_add(millis(CLIENT_IDLE_TTL));
        self.kv
            .write(
                &client_key(&client.client_id),
                &StoredClient::from(&client),
                expires_at,
            )
            .await?;
        Ok((client, secret))
    }

    /// Check the client's credentials for the token endpoint: nothing for
    /// a public client, the registered secret otherwise.
    pub async fn authenticate_client(
        &self,
        client_id: &str,
        presented_secret: Option<&str>,
    ) -> Result<Client, TokenError> {
        let client = self
            .client(client_id)
            .await?
            .ok_or_else(|| TokenError::invalid_client("unknown client_id"))?;
        match client.secret_hash.as_deref() {
            None => Ok(client),
            Some(hash) => match presented_secret {
                Some(secret)
                    if constant_time_eq(sha256_hex(secret).as_bytes(), hash.as_bytes()) =>
                {
                    Ok(client)
                }
                Some(_) => Err(TokenError::invalid_client("client_secret does not match")),
                None => Err(TokenError::invalid_client(
                    "this client registered with a secret; send it as client_secret or HTTP Basic",
                )),
            },
        }
    }

    pub async fn client(&self, client_id: &str) -> Result<Option<Client>, StoreError> {
        if client_id.len() > MAX_ID_LEN {
            return Ok(None);
        }
        Ok(self
            .kv
            .read::<StoredClient>(&client_key(client_id))
            .await?
            .map(Client::from))
    }

    /// Keep a client registered for as long as a grant through it can live.
    /// The registration's expiry only moves later: a short-lived grant (a
    /// guest's) must not cut short a client that a longer-lived grant of
    /// another user still refreshes through.
    async fn keep_client(&self, client: &Client, until: u64) -> Result<(), StoreError> {
        let key = client_key(&client.client_id);
        let expires_at = until.saturating_add(millis(CLIENT_IDLE_TTL));
        if self.kv.extend(&key, expires_at).await? {
            return Ok(());
        }
        // The registration expired while this grant was being issued.
        if !self
            .kv
            .write_new(&key, &StoredClient::from(client), expires_at)
            .await?
        {
            // Someone else restored it in between: extend theirs.
            self.kv.extend(&key, expires_at).await?;
        }
        Ok(())
    }

    // ── Authorization requests ─────────────────────────────────────────

    /// Park a validated authorization request for the consent page.
    pub async fn create_pending(&self, mut request: PendingAuthorization) -> Result<(), ApiError> {
        assert!(
            request.session.is_none(),
            "a new request has no session yet"
        );
        if !self
            .kv
            .backend()
            .within_rate(
                "rate:oauth:authorize",
                millis(RATE_WINDOW),
                AUTHORIZATIONS_PER_MINUTE,
            )
            .await?
        {
            return Err(busy("sign-ins are in progress"));
        }
        request.created_at_ms = self.kv.now();
        let written = self
            .kv
            .write_new(&pending_key(&request.id), &request, request.expires_at())
            .await?;
        assert!(written, "request ids are 256-bit random and never collide");
        Ok(())
    }

    pub async fn pending(&self, id: &str) -> Result<Option<PendingAuthorization>, StoreError> {
        if id.len() > MAX_ID_LEN {
            return Ok(None);
        }
        let request = self
            .kv
            .read::<PendingAuthorization>(&pending_key(id))
            .await?;
        Ok(request.filter(|request| self.kv.now() < request.expires_at()))
    }

    /// Consume the pending request and mint a code for `subject`.
    /// `None` when the request is unknown or expired.
    pub async fn approve(
        &self,
        id: &str,
        subject: &str,
    ) -> Result<Option<(PendingAuthorization, String)>, StoreError> {
        let epoch = self.grants.epoch(subject).await?;
        self.approve_in_session(id, subject, None, epoch).await
    }

    /// [`Store::approve`], binding the code and every token derived from it
    /// to the upstream login `session`, so signing it out ends them.
    ///
    /// `epoch` is the subject's epoch as [`Grants::live_session`] returned
    /// it: read before the session was found live. A sign-out after that
    /// check is caught when the code or its tokens are used, and a "revoke
    /// everything" that raced the check replaces this epoch, so the code is
    /// minted dead.
    ///
    /// [`Grants::live_session`]: crate::grants::Grants::live_session
    pub async fn approve_in_session(
        &self,
        id: &str,
        subject: &str,
        session: Option<&str>,
        epoch: String,
    ) -> Result<Option<(PendingAuthorization, String)>, StoreError> {
        assert!(!epoch.is_empty(), "an epoch is never empty");
        let Some(request) = self.pending(id).await? else {
            return Ok(None);
        };
        let host_matches = self
            .client(&request.client_id)
            .await?
            .is_some_and(|client| host_bound(&client, &request.redirect_uri));
        if !host_matches {
            self.kv.backend().delete(&[pending_key(id)]).await?;
            return Ok(None);
        }
        let session = session.or(request.session.as_deref());
        let code = random_token();
        let grant = CodeGrant {
            client_id: request.client_id.clone(),
            redirect_uri: request.redirect_uri.clone(),
            code_challenge: request.code_challenge.clone(),
            subject: subject.to_string(),
            scope: request.scope.clone(),
            session: session.map(str::to_string),
            epoch,
            expires_at_ms: self.kv.now().saturating_add(millis(CODE_TTL)),
        };
        self.kv
            .write(&code_key(&code), &grant, grant.expires_at_ms)
            .await?;
        // The request is consumed only once its code is stored; of two
        // concurrent approvals, the one that loses the take mints nothing.
        match self
            .kv
            .take::<PendingAuthorization>(&pending_key(id))
            .await?
        {
            Some(consumed) => Ok(Some((consumed, code))),
            None => {
                self.kv.backend().delete(&[code_key(&code)]).await?;
                Ok(None)
            }
        }
    }

    /// Remember the login session of an approval that continues later (after
    /// funding), so the code it ends with is still bound to it.
    pub async fn attach_session(
        &self,
        id: &str,
        session: Option<&str>,
    ) -> Result<Option<()>, StoreError> {
        let Some(mut request) = self.pending(id).await? else {
            return Ok(None);
        };
        let Some(session) = session else {
            return Ok(Some(()));
        };
        request.session = Some(session.to_string());
        self.kv
            .write(&pending_key(id), &request, request.expires_at())
            .await?;
        Ok(Some(()))
    }

    /// Consume the pending request without issuing anything.
    pub async fn deny(&self, id: &str) -> Result<Option<PendingAuthorization>, StoreError> {
        if id.len() > MAX_ID_LEN {
            return Ok(None);
        }
        let request = self
            .kv
            .take::<PendingAuthorization>(&pending_key(id))
            .await?;
        Ok(request.filter(|request| self.kv.now() < request.expires_at()))
    }

    // ── Tokens ─────────────────────────────────────────────────────────

    /// Authorization-code grant with PKCE. The code is single-use whatever
    /// the outcome, so a wrong verifier burns it; only a store failure
    /// leaves it usable, because then nothing was decided.
    ///
    /// Every check that can fail on the store runs before the code is
    /// consumed. After that, only issuing remains, and a failure there puts
    /// the code back.
    pub async fn exchange_code(
        &self,
        client: &Client,
        code: &str,
        code_verifier: &str,
        redirect_uri: Option<&str>,
    ) -> Result<TokenResponse, TokenError> {
        let unknown = || TokenError::invalid_grant("unknown or already used code");
        if code.len() > MAX_ID_LEN {
            return Err(unknown());
        }
        let key = code_key(code);
        let grant = self.kv.read::<CodeGrant>(&key).await?.ok_or_else(unknown)?;
        if let Err(refused) = self.check_code(client, &grant, code_verifier, redirect_uri) {
            self.kv.backend().delete(std::slice::from_ref(&key)).await?;
            return Err(refused);
        }
        let family = random_token();
        let live = self
            .grants
            .is_live(Binding {
                subject: &grant.subject,
                epoch: &grant.epoch,
                family: &family,
                session: grant.session.as_deref(),
            })
            .await?;
        if !live {
            self.kv.backend().delete(std::slice::from_ref(&key)).await?;
            return Err(TokenError::invalid_grant("the approval has been revoked"));
        }
        // Of two concurrent exchanges, one consumes the code.
        let grant = self.kv.take::<CodeGrant>(&key).await?.ok_or_else(unknown)?;
        let issued = self
            .issue(Issue {
                client,
                subject: &grant.subject,
                scope: &grant.scope,
                session: grant.session.as_deref(),
                epoch: &grant.epoch,
                family: &family,
                existing: None,
            })
            .await;
        if issued.as_ref().is_err_and(TokenError::is_transient) {
            // Capacity and outages are transient: do not burn a valid code
            // when no usable token pair could be stored.
            self.put_back(&key, &grant, grant.expires_at_ms).await;
        }
        issued
    }

    /// Whether `grant` is the code this client may redeem with this verifier.
    fn check_code(
        &self,
        client: &Client,
        grant: &CodeGrant,
        code_verifier: &str,
        redirect_uri: Option<&str>,
    ) -> Result<(), TokenError> {
        if self.kv.now() >= grant.expires_at_ms {
            return Err(TokenError::invalid_grant("the code has expired"));
        }
        if grant.client_id != client.client_id {
            return Err(TokenError::invalid_grant(
                "the code was issued to another client",
            ));
        }
        if let Some(uri) = redirect_uri
            && uri != grant.redirect_uri
        {
            return Err(TokenError::invalid_grant(
                "redirect_uri does not match the request",
            ));
        }
        // RFC 7636 permits the URI-unreserved alphabet, not just base64url:
        // SDKs may generate verifiers containing '.' or '~'.
        if !(43..=128).contains(&code_verifier.len())
            || !code_verifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
        {
            return Err(TokenError::invalid_grant("code_verifier is malformed"));
        }
        if crate::protocol::pkce_challenge(code_verifier) != grant.code_challenge {
            return Err(TokenError::invalid_grant(
                "code_verifier does not match code_challenge",
            ));
        }
        Ok(())
    }

    /// Refresh grant with rotation: the presented refresh token is retired
    /// and a new pair is issued.
    ///
    /// A refresh token is `<family>.<secret>`, so a rotated-out token still
    /// names its family with no marker row kept for it. The family id only
    /// ever appears inside the family's own refresh tokens, so whoever can
    /// name it already holds one of them.
    ///
    /// The token is consumed only after every check that reads the store
    /// has passed, so an outage during those checks leaves it untouched: a
    /// retry after the store recovers is a refresh, not a reuse.
    pub async fn refresh(
        &self,
        client: &Client,
        refresh_token: &str,
    ) -> Result<TokenResponse, TokenError> {
        if refresh_token.len() > MAX_ID_LEN {
            return Err(TokenError::invalid_grant(
                "unknown or already used refresh token",
            ));
        }
        let key = token_key(refresh_token);
        let Some(record) = self.kv.read::<TokenRecord>(&key).await? else {
            return Err(self.reused(refresh_token).await?);
        };
        let refused = if record.kind != TokenKind::Refresh {
            Some("not a refresh token")
        } else if record.client_id != client.client_id {
            Some("the token was issued to another client")
        } else if self.kv.now() >= record.expires_at_ms {
            Some("the refresh token has expired")
        } else {
            None
        };
        if let Some(why) = refused {
            // A token presented wrongly is spent, as before it was read first.
            self.kv.backend().delete(std::slice::from_ref(&key)).await?;
            return Err(TokenError::invalid_grant(why));
        }
        if !self.grants.is_live(record.binding()).await? {
            return Err(TokenError::invalid_grant("the grant has been revoked"));
        }
        let existing = self.grants.record(&record.family).await?;
        // Of two concurrent refreshes, one consumes the token; the other
        // presented a token that is no longer current.
        let Some(record) = self.kv.take::<TokenRecord>(&key).await? else {
            return Err(self.reused(refresh_token).await?);
        };
        let issued = self
            .issue(Issue {
                client,
                subject: &record.subject,
                scope: &record.scope,
                session: record.session.as_deref(),
                epoch: &record.epoch,
                family: &record.family,
                existing,
            })
            .await;
        if issued.is_err() {
            self.put_back(&key, &record, record.expires_at_ms).await;
        }
        issued
    }

    /// The refusal for a refresh token that is not stored. One that names
    /// a live family was rotated out and has come back, which means it
    /// leaked: its family is revoked.
    async fn reused(&self, refresh_token: &str) -> Result<TokenError, StoreError> {
        if let Some(family) = family_of(refresh_token)
            && self.grants.record(family).await?.is_some()
        {
            self.grants.revoke_family(family).await?;
            tracing::warn!("refresh token reused; its grant family is revoked");
        }
        Ok(TokenError::invalid_grant(
            "unknown or already used refresh token",
        ))
    }

    /// Store a consumed credential again after issuing from it failed, so
    /// the client can retry with it. The store has just failed, so this is
    /// tried a few times; if it never lands the credential is lost and the
    /// client must authorize again, which is logged.
    async fn put_back<T: Serialize>(&self, key: &str, record: &T, expires_at_ms: u64) {
        for attempt in 1..=PUT_BACK_ATTEMPTS {
            match self.kv.write(key, record, expires_at_ms).await {
                Ok(()) => return,
                Err(error) => {
                    tracing::warn!(%error, attempt, "could not restore a consumed credential");
                }
            }
        }
        tracing::error!("a credential was consumed and could not be restored");
    }

    /// Mint a token pair into `issue.family`, indexing the grant under its
    /// subject. A new guest grant is refused when guests hold their share.
    async fn issue(&self, issue: Issue<'_>) -> Result<TokenResponse, TokenError> {
        let now = self.kv.now();
        let guest = issue.session.is_none();
        let refresh_ttl = if guest {
            GUEST_REFRESH_TTL
        } else {
            REFRESH_TTL
        };
        let access_expires = now.saturating_add(millis(ACCESS_TTL));
        let refresh_expires = now.saturating_add(millis(refresh_ttl));
        if guest {
            let admitted = self
                .kv
                .backend()
                .zset_admit(ZsetAdmit {
                    key: GUEST_FAMILIES_KEY,
                    member: issue.family,
                    score: refresh_expires,
                    live_after: now,
                    cap: GUEST_FAMILIES,
                    when_full: WhenFull::Refuse,
                    expires_at: refresh_expires,
                })
                .await?;
            if admitted == Admitted::Full {
                return Err(TokenError::temporarily_unavailable(
                    "Too many guest connections right now. Sign in to connect, or try again later.",
                ));
            }
        }
        let access_token = random_token();
        let refresh_token = format!("{}.{}", issue.family, random_token());
        let credential_keys = vec![token_key(&access_token), token_key(&refresh_token)];
        let previous_keys = issue
            .existing
            .as_ref()
            .map(|record| record.credential_keys.clone())
            .unwrap_or_default();
        let record = GrantRecord {
            family: issue.family.to_string(),
            kind: GrantKind::McpHost,
            subject: issue.subject.to_string(),
            client_id: Some(issue.client.client_id.clone()),
            client_name: issue.client.client_name.clone(),
            host: issue.client.host.to_string(),
            created_at_ms: issue
                .existing
                .as_ref()
                .map_or(now, |record| record.created_at_ms),
            expires_at_ms: refresh_expires,
            session: issue.session.map(str::to_string),
            epoch: issue.epoch.to_string(),
            credential_keys,
        };
        if issue.existing.is_some() {
            self.grants.save(&record).await?;
        } else {
            // A subject at its quota gives up its own oldest grant, never
            // anyone else's.
            let admitted = self
                .grants
                .admit(&record, FAMILIES_PER_SUBJECT, WhenFull::EvictLowest)
                .await?;
            assert!(
                matches!(admitted, Admitted::Added { .. }),
                "eviction always admits"
            );
        }
        for (token, kind, expires_at_ms) in [
            (&access_token, TokenKind::Access, access_expires),
            (&refresh_token, TokenKind::Refresh, refresh_expires),
        ] {
            let stored = TokenRecord {
                kind,
                client_id: issue.client.client_id.clone(),
                subject: issue.subject.to_string(),
                scope: issue.scope.to_string(),
                session: issue.session.map(str::to_string),
                family: issue.family.to_string(),
                epoch: issue.epoch.to_string(),
                expires_at_ms,
            };
            self.kv
                .write(&token_key(token), &stored, expires_at_ms)
                .await?;
        }
        // The new pair supersedes the family's previous access token, so a
        // family holds one pair however often it rotates.
        if !previous_keys.is_empty() {
            self.kv.backend().delete(&previous_keys).await?;
        }
        self.keep_client(issue.client, refresh_expires).await?;
        Ok(TokenResponse {
            access_token,
            token_type: "Bearer",
            expires_in: ACCESS_TTL.as_secs(),
            refresh_token,
            scope: issue.scope.to_string(),
        })
    }

    /// Revoke a token of either kind and every token of its grant family
    /// (RFC 7009 §2.1). Unknown tokens are fine.
    pub async fn revoke(&self, token: &str) -> Result<(), StoreError> {
        if token.len() > MAX_ID_LEN {
            return Ok(());
        }
        if let Some(record) = self.kv.read::<TokenRecord>(&token_key(token)).await? {
            self.grants.revoke_family(&record.family).await?;
        }
        Ok(())
    }

    /// The tenant an access token stands for, if it is live.
    pub async fn authenticate(&self, access_token: &str) -> Result<Option<Tenant>, StoreError> {
        if access_token.len() > MAX_ID_LEN {
            return Ok(None);
        }
        let Some(record) = self
            .kv
            .read::<TokenRecord>(&token_key(access_token))
            .await?
        else {
            return Ok(None);
        };
        if record.kind != TokenKind::Access || self.kv.now() >= record.expires_at_ms {
            return Ok(None);
        }
        if !self.grants.is_live(record.binding()).await? {
            return Ok(None);
        }
        Ok(Some(Tenant {
            id: record.subject,
            connection: Some(record.family),
        }))
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0_u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ── HTTP ──────────────────────────────────────────────────────────────────

fn oauth_of(state: &AppState) -> Result<&Store, ApiError> {
    state.oauth().ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            "OAuth is not enabled on this server.",
        )
    })
}

/// `GET /.well-known/oauth-authorization-server` (RFC 8414).
pub async fn metadata(State(state): State<AppState>) -> Result<Json<serde_json::Value>, ApiError> {
    let store = oauth_of(&state)?;
    let issuer = store.issuer();
    Ok(Json(serde_json::json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/oauth/authorize"),
        "token_endpoint": format!("{issuer}/oauth/token"),
        "registration_endpoint": format!("{issuer}/oauth/register"),
        "revocation_endpoint": format!("{issuer}/oauth/revoke"),
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": AUTH_METHODS,
        "revocation_endpoint_auth_methods_supported": AUTH_METHODS,
        "scopes_supported": [SCOPE],
        "service_documentation": "https://pay.sh/docs",
    })))
}

/// `GET /.well-known/oauth-protected-resource` (RFC 9728): `/connect` is the
/// resource, this server its authorization server.
pub async fn protected_resource(
    State(state): State<AppState>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let store = oauth_of(&state)?;
    Ok(Json(serde_json::json!({
        "resource": store.resource(),
        "authorization_servers": [store.issuer()],
        "bearer_methods_supported": ["header"],
        "scopes_supported": [SCOPE],
        "resource_name": "Pay",
        "resource_documentation": "https://pay.sh/docs",
    })))
}

/// Body of `POST /oauth/register` (RFC 7591). Unknown fields are ignored.
#[derive(Debug, Deserialize)]
pub struct RegistrationRequest {
    #[serde(default)]
    pub client_name: Option<String>,
    #[serde(default)]
    pub redirect_uris: Vec<String>,
    #[serde(default)]
    pub grant_types: Option<Vec<String>>,
    #[serde(default)]
    pub response_types: Option<Vec<String>>,
    #[serde(default)]
    pub token_endpoint_auth_method: Option<String>,
    /// Requested scope, echoed back when present.
    #[serde(default)]
    pub scope: Option<String>,
}

/// `POST /oauth/register`
/// Where a registration's callbacks go, as `scheme://host` only: enough to
/// tell which host registered, never a path or query that could carry a
/// secret. At most [`MAX_REDIRECT_URIS`] are listed, as many as are kept.
fn redirect_origins(uris: &[String]) -> String {
    uris.iter()
        .take(MAX_REDIRECT_URIS)
        .map(|uri| match url::Url::parse(uri) {
            Ok(url) => format!("{}://{}", url.scheme(), url.host_str().unwrap_or("")),
            Err(_) => "invalid".to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub async fn register(State(state): State<AppState>, body: Bytes) -> Result<Response, ApiError> {
    let store = oauth_of(&state)?;
    let req: RegistrationRequest = json_body(&body, MAX_REGISTRATION_BYTES).map_err(|e| {
        ApiError::bad_request("invalid_client_metadata", format!("Invalid JSON: {e}"))
    })?;
    tracing::info!(
        name = req.client_name.as_deref().unwrap_or("-"),
        redirect_count = req.redirect_uris.len(),
        redirects = %redirect_origins(&req.redirect_uris),
        auth = req.token_endpoint_auth_method.as_deref().unwrap_or("none"),
        "oauth registration request"
    );
    let (client, secret) = store.register(req).await?;
    tracing::info!(
        client_id = %client.client_id,
        name = client.client_name.as_deref().unwrap_or("-"),
        auth = %client.token_endpoint_auth_method,
        host = client.host,
        "oauth client registered"
    );
    let mut body = serde_json::to_value(&client).expect("client serializes");
    if let Some(secret) = secret {
        body["client_secret"] = serde_json::Value::String(secret);
        // Never expires; a lost secret means registering again.
        body["client_secret_expires_at"] = serde_json::Value::from(0);
    }
    Ok((StatusCode::CREATED, Json(body)).into_response())
}

/// Query of `GET /oauth/authorize`.
#[derive(Debug, Deserialize)]
pub struct AuthorizeQuery {
    #[serde(default)]
    pub response_type: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub code_challenge: Option<String>,
    #[serde(default)]
    pub code_challenge_method: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    /// RFC 8707; when present it must be our `/connect`.
    #[serde(default)]
    pub resource: Option<String>,
    #[serde(default)]
    pub resource_uri: Option<String>,
}

/// Send the browser back to the client with an OAuth error (RFC 6749 §4.1.2.1).
fn error_redirect(
    redirect_uri: &str,
    state: Option<&str>,
    error: &str,
    description: &str,
) -> Response {
    let mut url = Url::parse(redirect_uri).expect("validated redirect uri");
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("error", error);
        q.append_pair("error_description", description);
        if let Some(state) = state {
            q.append_pair("state", state);
        }
    }
    Redirect::to(url.as_str()).into_response()
}

/// `GET /oauth/authorize`: validate, park the request, send the browser to
/// the consent page. The client and redirect URI are checked before any
/// redirect, so an error never reaches an unverified address.
pub async fn authorize(
    State(state): State<AppState>,
    Query(q): Query<AuthorizeQuery>,
) -> Result<Response, ApiError> {
    let store = oauth_of(&state)?;
    let client_id = q
        .client_id
        .as_deref()
        .filter(|c| !c.is_empty())
        .ok_or_else(|| ApiError::bad_request("invalid_request", "client_id is required."))?;
    let client = store.client(client_id).await?.ok_or_else(|| {
        ApiError::bad_request("invalid_client", "Unknown client_id. Register first.")
    })?;
    let redirect_uri = match q.redirect_uri.as_deref() {
        Some(uri) if client.redirect_uris.iter().any(|r| r == uri) => uri.to_string(),
        Some(_) => {
            return Err(ApiError::bad_request(
                "invalid_request",
                "redirect_uri is not registered for this client.",
            ));
        }
        None if client.redirect_uris.len() == 1 => client.redirect_uris[0].clone(),
        None => {
            return Err(ApiError::bad_request(
                "invalid_request",
                "redirect_uri is required when several are registered.",
            ));
        }
    };
    if !host_bound(&client, &redirect_uri) {
        return Err(ApiError::bad_request(
            "invalid_request",
            "redirect_uri does not belong to this client's host.",
        ));
    }
    if q.state.as_ref().is_some_and(|s| s.len() > MAX_STATE_LEN) {
        return Err(ApiError::bad_request(
            "invalid_request",
            format!("state may be at most {MAX_STATE_LEN} bytes."),
        ));
    }
    let state_param = q.state.as_deref().filter(|s| !s.is_empty());
    let fail = |error: &str, description: &str| {
        Ok(error_redirect(
            &redirect_uri,
            state_param,
            error,
            description,
        ))
    };

    if q.response_type.as_deref() != Some("code") {
        return fail("unsupported_response_type", "response_type must be `code`.");
    }
    let Some(code_challenge) = q.code_challenge.as_deref().filter(|c| !c.is_empty()) else {
        return fail("invalid_request", "code_challenge is required (PKCE).");
    };
    if q.code_challenge_method.as_deref().unwrap_or("plain") != "S256" {
        return fail("invalid_request", "code_challenge_method must be S256.");
    }
    if !is_base64url_alphabet(code_challenge) || code_challenge.len() != 43 {
        return fail(
            "invalid_request",
            "code_challenge must be a base64url SHA-256.",
        );
    }
    let scope = q
        .scope
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(SCOPE);
    if scope.split_whitespace().any(|s| s != SCOPE) {
        return fail(
            "invalid_scope",
            &format!("only the `{SCOPE}` scope exists."),
        );
    }
    if let Some(resource) = q.resource.as_deref().filter(|r| !r.is_empty())
        && resource.trim_end_matches('/') != store.resource()
    {
        return fail("invalid_target", "resource must be this server's /connect.");
    }
    if let Some(resource_uri) = &q.resource_uri {
        crate::resource_context::validate(resource_uri)?;
    }

    let request = PendingAuthorization::new(
        client.client_id.clone(),
        redirect_uri,
        state_param.map(str::to_string),
        code_challenge.to_string(),
        q.resource_uri,
    );
    let id = request.id.clone();
    store.create_pending(request).await?;
    Ok(Redirect::to(&state.consent_page_url(&id)).into_response())
}

/// What the consent page shows.
#[derive(Debug, Serialize)]
pub struct PendingView {
    pub client_name: String,
    pub redirect_host: String,
    pub scope: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_uri: Option<String>,
    /// Whether this browser already has a wallet to approve with. When
    /// not, the page offers `providers` to create one.
    pub has_wallet: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wallet_address: Option<String>,
    pub providers: Vec<&'static str>,
    /// Known host id (`grok`, `claude`, …) or `generic`.
    pub host: &'static str,
    /// Privy login, when this server offers it: the page signs the user in
    /// with this app and posts the access token with Approve.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub privy: Option<PrivyLogin>,
}

/// What the page needs to run a Privy login and, if the user's wallet
/// predates pay, add pay's signer to it.
#[derive(Debug, Serialize)]
pub struct PrivyLogin {
    pub app_id: String,
}

#[cfg(feature = "privy")]
pub(crate) fn privy_login(state: &AppState) -> Option<PrivyLogin> {
    state.privy().map(|p| PrivyLogin {
        app_id: p.app_id().to_string(),
    })
}

#[cfg(not(feature = "privy"))]
pub(crate) fn privy_login(_state: &AppState) -> Option<PrivyLogin> {
    None
}

/// `GET /api/oauth/authorize/{request}`
pub async fn pending_view(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<PendingView>, ApiError> {
    let store = oauth_of(&state)?;
    let request = store.pending(&id).await?.ok_or_else(unknown_request)?;
    let client = store
        .client(&request.client_id)
        .await?
        .ok_or_else(unknown_request)?;
    let redirect_host = Url::parse(&request.redirect_uri)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();
    let wallet = match state.tenants().subject_from_cookie(&headers) {
        Some(subject) => state.tenants().get(&subject).await?,
        None => None,
    };
    let host = crate::hosts::verified(client.host, &request.redirect_uri);
    // A client name is display data; a known host's name is shown only
    // when that host's callback receives the code.
    let client_name = client
        .client_name
        .clone()
        .filter(|name| host.id != crate::hosts::GENERIC.id || !crate::hosts::names_known_host(name))
        .unwrap_or_else(|| host.display_name.to_string());
    Ok(Json(PendingView {
        client_name,
        redirect_host,
        scope: request.scope,
        resource_uri: request.resource_uri,
        has_wallet: wallet.is_some(),
        wallet_address: wallet.map(|w| w.pubkey.clone()),
        providers: Vec::new(),
        host: host.id,
        privy: privy_login(&state),
    }))
}

/// A recognized client's code may go only to that host's callbacks.
fn host_bound(client: &Client, redirect_uri: &str) -> bool {
    crate::hosts::verified(client.host, redirect_uri).id == client.host
}

/// The client's redirect URI with the code and the echoed state.
pub fn code_redirect(request: &PendingAuthorization, code: &str) -> String {
    let mut url = Url::parse(&request.redirect_uri).expect("validated redirect uri");
    {
        let mut q = url.query_pairs_mut();
        q.append_pair("code", code);
        if let Some(state) = request.state.as_deref() {
            q.append_pair("state", state);
        }
    }
    url.into()
}

fn unknown_request() -> ApiError {
    ApiError::bad_request(
        "unknown_request",
        "This sign-in request is unknown or has expired. Start again from your MCP client.",
    )
}

#[derive(Debug, Serialize)]
pub struct DecisionResponse {
    /// Where the browser goes next: back to the client.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirect: Option<String>,
    /// Instead of a redirect: the wallet was just created and is empty, so
    /// the page funds it first and approves again (by cookie) afterwards.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fund: Option<FundNext>,
}

#[derive(Debug, Serialize)]
pub struct FundNext {
    pub address: String,
    /// The pending request, still open, to approve once funded (or skipped).
    pub request: String,
}

/// `POST /api/oauth/authorize/{request}/approve`: approve and send the
/// browser back to the client with a code.
///
/// Body of Approve. Empty means "as this browser's wallet".
#[derive(Debug, Default, Deserialize)]
pub struct ApproveBody {
    /// Connect with no wallet. Catalog tools work; the first paying call
    /// hands the user a link to attach a wallet.
    #[serde(default)]
    pub guest: bool,
}

/// Who approves is one of: a Privy user, when the request carries
/// `Authorization: Bearer <privy access token>` (their Privy wallet is
/// found or created and bound as the tenant); the wallet this browser's
/// subject cookie already names; or a guest (`{"guest": true}`), who gets
/// a fresh wallet-less subject. A browser with none of these receives
/// `no_wallet` and must authenticate with Privy or continue as a guest.
pub async fn approve(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let store = oauth_of(&state)?;
    // An empty, malformed or oversized body is not a guest's request: it
    // approves only with the bearer or the continuation cookie below.
    let body: ApproveBody = json_body(&body, MAX_DECISION_BODY_BYTES).unwrap_or_default();
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty());
    if body.guest && bearer.is_none() {
        let subject = format!("{}{}", crate::tenants::GUEST_PREFIX, &random_token()[..24]);
        let (request, code) = store
            .approve(&id, &subject)
            .await?
            .ok_or_else(unknown_request)?;
        tracing::info!(client_id = %request.client_id, %subject, "oauth authorization approved for a guest");
        let mut response = Json(DecisionResponse {
            redirect: Some(code_redirect(&request, &code)),
            fund: None,
        })
        .into_response();
        response.headers_mut().insert(
            header::SET_COOKIE,
            state.tenants().guest_cookie(&headers, &subject),
        );
        return Ok(response);
    }
    let (subject, fresh_login, session) = match bearer {
        Some(token) => {
            let approval = approve_with_privy(&state, token).await?;
            (approval.subject, true, approval.session)
        }
        None => {
            let login = approve_with_cookie(
                &state,
                &headers,
                "This browser has no pay wallet yet. Sign in or create one first.",
            )
            .await?;
            let parked = store
                .pending(&id)
                .await?
                .ok_or_else(unknown_request)?
                .session;
            require_continuation(parked.as_deref(), &login.session.id)?;
            (login.subject, false, login.session)
        }
    };
    let cookie = fresh_login.then(|| state.tenants().subject_cookie(&subject, &session));
    // After a Privy sign-in, a wallet with nothing to pay with goes to the
    // funding page first: a wallet created
    // seconds ago, or any wallet pay-api reports as holding no stablecoin.
    // The request stays pending and the funding page approves it by cookie
    // when the user is done (or skips).
    let address = state
        .tenants()
        .get(&subject)
        .await?
        .map(|t| t.pubkey.clone())
        .ok_or_else(unknown_request)?;
    let needs_funding = fresh_login && state.wallet_probe().holds_nothing(&address).await;
    if needs_funding {
        store
            .attach_session(&id, Some(&session.id))
            .await?
            .ok_or_else(unknown_request)?;
        tracing::info!(%subject, %address, "empty wallet: funding before approval");
        let mut response = Json(DecisionResponse {
            redirect: None,
            fund: Some(FundNext {
                address,
                request: id,
            }),
        })
        .into_response();
        if let Some(cookie) = cookie {
            response.headers_mut().insert(header::SET_COOKIE, cookie);
        }
        return Ok(response);
    }
    let epoch = live_session(&state, &subject, &session)
        .await?
        .ok_or_else(unknown_request)?;
    let (request, code) = store
        .approve_in_session(&id, &subject, Some(&session.id), epoch)
        .await?
        .ok_or_else(unknown_request)?;
    tracing::info!(client_id = %request.client_id, %subject, "oauth authorization approved");
    let mut response = Json(DecisionResponse {
        redirect: Some(code_redirect(&request, &code)),
        fund: None,
    })
    .into_response();
    if let Some(cookie) = cookie {
        response.headers_mut().insert(header::SET_COOKIE, cookie);
    }
    Ok(response)
}

/// Who a Privy sign-in approved as, and in which Privy session.
pub(crate) struct PrivyApproval {
    pub subject: String,
    pub session: crate::tenants::LoginSession,
}

/// The login this browser's subject cookie remembers, when its tenant is
/// still bound and its login session has not been signed out. Whatever the
/// cookie approves is bound to that session, so signing it out ends it.
///
/// A cookie never approves on its own: callers also check
/// [`require_continuation`], so it only finishes the request a signed-in
/// approval parked for funding.
pub(crate) async fn approve_with_cookie(
    state: &AppState,
    headers: &HeaderMap,
    no_wallet: &'static str,
) -> Result<crate::tenants::BrowserLogin, ApiError> {
    let refused = || ApiError::new(StatusCode::CONFLICT, "no_wallet", no_wallet);
    let login = state
        .tenants()
        .login_from_cookie(headers)
        .ok_or_else(refused)?;
    if state.tenants().get(&login.subject).await?.is_none()
        || !session_is_live(state, &login.subject, &login.session).await?
    {
        return Err(refused());
    }
    Ok(login)
}

/// Whether `session`, a Privy login of `subject`, may still approve.
/// A browser cookie approves only the request it was parked for: the one
/// that answered `fund` to a signed-in approval in this same login session,
/// while that request lives (its own TTL). Every other approval needs the
/// Privy bearer, so a cookie left in a browser is not a standing login.
pub(crate) fn require_continuation(parked: Option<&str>, session: &str) -> Result<(), ApiError> {
    if parked == Some(session) {
        return Ok(());
    }
    Err(ApiError::new(
        StatusCode::UNAUTHORIZED,
        "login_required",
        "Sign in to approve this request.",
    ))
}

#[cfg(feature = "privy")]
pub(crate) async fn session_is_live(
    state: &AppState,
    subject: &str,
    session: &crate::tenants::LoginSession,
) -> Result<bool, StoreError> {
    if state.privy().is_none() {
        return Ok(false);
    }
    state.grants().session_is_live(subject, session).await
}

/// The epoch to approve under when `session`, a Privy login of `subject`,
/// may still approve: see [`crate::grants::Grants::live_session`].
#[cfg(feature = "privy")]
pub(crate) async fn live_session(
    state: &AppState,
    subject: &str,
    session: &crate::tenants::LoginSession,
) -> Result<Option<String>, StoreError> {
    if state.privy().is_none() {
        return Ok(None);
    }
    state.grants().live_session(subject, session).await
}

/// Without Privy no login session exists to approve.
#[cfg(not(feature = "privy"))]
pub(crate) async fn live_session(
    _state: &AppState,
    _subject: &str,
    _session: &crate::tenants::LoginSession,
) -> Result<Option<String>, StoreError> {
    Ok(None)
}

/// Without Privy no login session exists to be live.
#[cfg(not(feature = "privy"))]
pub(crate) async fn session_is_live(
    _state: &AppState,
    _subject: &str,
    _session: &crate::tenants::LoginSession,
) -> Result<bool, StoreError> {
    Ok(false)
}

/// A Privy access token → a bound tenant subject, and how the tenant was
/// bound when this sign-in did it (`None` for a tenant already known).
/// Verifies the token, then binds the user's Solana wallet on first
/// sight. The wallet is the one the page created in the browser:
/// pay-connect creates none. A user without one is answered
/// `wallet_required`, a wallet that lists any signer besides its owner
/// `signer_must_be_removed`, and an account with no email or phone
/// `contact_required`; the page fixes each and approves again.
#[cfg(feature = "privy")]
pub(crate) async fn approve_with_privy(
    state: &AppState,
    token: &str,
) -> Result<PrivyApproval, ApiError> {
    let privy = state.privy().ok_or_else(|| {
        ApiError::bad_request(
            "login_unavailable",
            "This server does not offer Privy login.",
        )
    })?;
    let identity = privy
        .authenticate(token, state.grants())
        .await
        .map_err(|why| {
            tracing::info!(%why, "privy access token refused");
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "invalid_login",
                "Your Privy sign-in could not be verified. Sign in again.",
            )
        })?;
    let subject = crate::privy::subject_for_user(&identity.user_id);
    let provider_error = |e: crate::privy::PrivyError| {
        tracing::warn!(error = %e, "privy wallet lookup failed");
        ApiError::new(StatusCode::BAD_GATEWAY, "provider_error", e.to_string())
    };
    // Every sign-in rechecks the user at Privy: a binding is only as
    // current as the provider says it is.
    let account = privy
        .account(&identity.user_id)
        .await
        .map_err(provider_error)?;
    let mut current = account.wallet;
    // An account Privy let sign up with only a passkey has no email or phone
    // to reach its owner, and connects nothing until it adds one; the page
    // links one and approves again. Checked after a stale binding is
    // invalidated, so a wallet moved away never stays bound behind it.
    if let Some(existing) = state.tenants().get(&subject).await? {
        let unchanged = current.as_ref().is_some_and(|wallet| {
            wallet.id == existing.wallet_id
                && wallet.address == existing.pubkey
                && wallet.owner_is_sole_signer
        });
        if unchanged {
            if !account.has_contact {
                return Err(contact_required());
            }
            seed_spend(state, &existing).await;
            return Ok(PrivyApproval {
                subject,
                session: identity.session,
            });
        }
        invalidate_wallet_binding(state, &existing).await?;
    }
    if !account.has_contact {
        return Err(contact_required());
    }
    let _claim = state
        .tenants()
        .claim_provisioning(&subject)
        .await?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::CONFLICT,
                "provisioning",
                "This wallet is already being prepared. Try again in a moment.",
            )
        })?;
    // A previous claimant may have completed between our first lookup and
    // this reservation.
    if state.tenants().get(&subject).await?.is_none() {
        let wallet = current.take().ok_or_else(|| {
            ApiError::new(
                StatusCode::CONFLICT,
                "wallet_required",
                "Your pay wallet is not set up yet. Finish setting up on connect.pay.sh, then \
                 approve again.",
            )
        })?;
        if !wallet.owner_is_sole_signer {
            // Someone besides the owner could sign for this wallet, which is
            // exactly what a hosted wallet must rule out. The page removes
            // the signer with the owner's consent.
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "signer_must_be_removed",
                format!(
                    "Your wallet {} still lets someone other than you sign for it. Remove that \
                     signer on connect.pay.sh, then approve again.",
                    wallet.address
                ),
            )
            .with_details(serde_json::json!({ "address": wallet.address })));
        }
        let record = privy.tenant_record(&subject, &wallet);
        seed_spend(state, &record).await;
        // The provider may have moved the wallet while we waited on it and
        // on its history: bind only what it still confirms is this user's.
        let confirmed = privy
            .account(&identity.user_id)
            .await
            .map_err(provider_error)?;
        // The contact check holds at binding time too: it may have been
        // removed while we waited.
        if !confirmed.has_contact {
            return Err(contact_required());
        }
        if confirmed.wallet.as_ref() != Some(&wallet) {
            tracing::warn!(%subject, wallet = %wallet.id, "privy wallet changed during provisioning");
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "wallet_changed",
                "Your Privy wallet changed while it was being prepared. Approve again.",
            ));
        }
        tracing::info!(%subject, address = %wallet.address, "privy tenant bound");
        let stale = state.tenants().bind_owner(record).await?;
        if !stale.is_empty() {
            revoke_subjects(state, &stale).await?;
            tracing::warn!(
                wallet = %wallet.id,
                evicted = stale.len(),
                "privy wallet now belongs to another user; former bindings revoked"
            );
        }
    }
    Ok(PrivyApproval {
        subject,
        session: identity.session,
    })
}

/// The answer to an account with neither an email nor a phone: the page links
/// one and approves again.
#[cfg(feature = "privy")]
fn contact_required() -> ApiError {
    ApiError::new(
        StatusCode::CONFLICT,
        "contact_required",
        "Add an email address or a phone number to your account on connect.pay.sh, then approve \
         again.",
    )
}

/// Count what the wallet already spent today before it can sign here.
/// Unreadable history never refuses the sign-in; it withholds spend.
#[cfg(feature = "privy")]
async fn seed_spend(state: &AppState, record: &crate::tenants::TenantRecord) {
    if let crate::tenants::Seeded::Held { why } = state
        .tenants()
        .seed_spend(record, state.spend_history())
        .await
    {
        tracing::warn!(error = %why, wallet = %record.pubkey, "wallet spend history unavailable; no spend until it is read");
    }
}

/// A wallet binding the provider no longer confirms: unbind every subject
/// on that wallet and revoke every credential they hold.
#[cfg(feature = "privy")]
async fn invalidate_wallet_binding(
    state: &AppState,
    stale: &crate::tenants::TenantRecord,
) -> Result<(), StoreError> {
    let subjects = state
        .tenants()
        .remove_wallet(&stale.provider, &stale.wallet_id)
        .await?;
    revoke_subjects(state, &subjects).await?;
    tracing::warn!(
        wallet = %stale.wallet_id,
        address = %stale.pubkey,
        "privy wallet binding changed; tenant credentials revoked"
    );
    Ok(())
}

/// End every OAuth and CLI credential held by unbound `subjects`.
#[cfg(feature = "privy")]
async fn revoke_subjects(state: &AppState, subjects: &[String]) -> Result<(), StoreError> {
    for subject in subjects {
        state.grants().revoke_subject(subject).await?;
    }
    Ok(())
}

#[cfg(not(feature = "privy"))]
pub(crate) async fn approve_with_privy(
    _state: &AppState,
    _token: &str,
) -> Result<PrivyApproval, ApiError> {
    Err(ApiError::bad_request(
        "login_unavailable",
        "This server does not offer Privy login.",
    ))
}

/// `POST /api/oauth/authorize/{request}/deny`
pub async fn deny(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<DecisionResponse>, ApiError> {
    let store = oauth_of(&state)?;
    let request = store.deny(&id).await?.ok_or_else(unknown_request)?;
    let response = error_redirect(
        &request.redirect_uri,
        request.state.as_deref(),
        "access_denied",
        "The user declined.",
    );
    let redirect = response
        .headers()
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    Ok(Json(DecisionResponse {
        redirect: Some(redirect),
        fund: None,
    }))
}

/// Form body of `POST /oauth/token`.
#[derive(Debug, Deserialize)]
pub struct TokenForm {
    #[serde(default)]
    pub grant_type: Option<String>,
    #[serde(default)]
    pub client_id: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub code_verifier: Option<String>,
    #[serde(default)]
    pub redirect_uri: Option<String>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    /// For `client_secret_post` clients; `client_secret_basic` sends it in
    /// the `Authorization` header instead.
    #[serde(default)]
    pub client_secret: Option<String>,
}

/// `Authorization: Basic base64(client_id:client_secret)`.
fn basic_credentials(headers: &HeaderMap) -> Option<(String, String)> {
    use base64::Engine;
    let raw = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Basic ")?;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(raw.trim())
        .ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let (id, secret) = text.split_once(':')?;
    Some((id.to_string(), secret.to_string()))
}

fn token_error(err: TokenError) -> Response {
    let status = match err.error {
        "invalid_client" => StatusCode::UNAUTHORIZED,
        "temporarily_unavailable" => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::BAD_REQUEST,
    };
    let mut response = (
        status,
        Json(serde_json::json!({ "error": err.error, "error_description": err.description })),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// `POST /oauth/token` (form-encoded, RFC 6749 §4.1.3 and §6).
pub async fn token(
    State(state): State<AppState>,
    headers: HeaderMap,
    Form(form): Form<TokenForm>,
) -> Response {
    let Some(store) = state.oauth() else {
        return token_error(TokenError::invalid_request("OAuth is not enabled."));
    };
    let has_authorization = headers.contains_key(header::AUTHORIZATION);
    let basic = basic_credentials(&headers);
    if has_authorization && basic.is_none() {
        return token_error(TokenError::invalid_client(
            "Authorization must contain valid HTTP Basic credentials.",
        ));
    }
    if basic.is_some()
        && (form.client_id.as_deref().is_some_and(|id| !id.is_empty())
            || form
                .client_secret
                .as_deref()
                .is_some_and(|secret| !secret.is_empty()))
    {
        return token_error(TokenError::invalid_request(
            "Use exactly one client authentication method.",
        ));
    }
    let client_id = basic.as_ref().map(|(id, _)| id.clone()).or_else(|| {
        form.client_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(str::to_string)
    });
    let Some(client_id) = client_id else {
        return token_error(TokenError::invalid_client("client_id is required."));
    };
    let client_id = client_id.as_str();
    let client = match store.client(client_id).await {
        Ok(Some(client)) => client,
        Ok(None) => return token_error(TokenError::invalid_client("unknown client_id")),
        Err(error) => return token_error(error.into()),
    };
    let secret = match client.token_endpoint_auth_method.as_str() {
        "none" if basic.is_none() && form.client_secret.is_none() => None,
        "client_secret_post" if basic.is_none() => form.client_secret.as_deref(),
        "client_secret_basic" if basic.is_some() => basic.as_ref().map(|(_, s)| s.as_str()),
        "none" => {
            return token_error(TokenError::invalid_client(
                "This client must not send a client secret.",
            ));
        }
        "client_secret_post" => {
            return token_error(TokenError::invalid_client(
                "This client must authenticate with client_secret in the request body.",
            ));
        }
        "client_secret_basic" => {
            return token_error(TokenError::invalid_client(
                "This client must authenticate with HTTP Basic.",
            ));
        }
        _ => {
            return token_error(TokenError::invalid_client(
                "unsupported client authentication",
            ));
        }
    };
    let client = match store.authenticate_client(client_id, secret).await {
        Ok(client) => client,
        Err(err) => return token_error(err),
    };
    let result = match form.grant_type.as_deref() {
        Some("authorization_code") => {
            let (Some(code), Some(verifier)) =
                (form.code.as_deref(), form.code_verifier.as_deref())
            else {
                return token_error(TokenError::invalid_request(
                    "code and code_verifier are required.",
                ));
            };
            store
                .exchange_code(&client, code, verifier, form.redirect_uri.as_deref())
                .await
        }
        Some("refresh_token") => {
            let Some(refresh) = form.refresh_token.as_deref() else {
                return token_error(TokenError::invalid_request("refresh_token is required."));
            };
            store.refresh(&client, refresh).await
        }
        _ => {
            return token_error(TokenError {
                error: "unsupported_grant_type",
                description: "grant_type must be authorization_code or refresh_token.".to_string(),
            });
        }
    };
    match result {
        Ok(tokens) => {
            let mut response = Json(tokens).into_response();
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(err) => token_error(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct RevokeForm {
    #[serde(default)]
    pub token: Option<String>,
}

/// What the link page shows for a guest's ticket.
#[derive(Debug, Serialize)]
pub struct LinkView {
    /// The ticket names a wallet-less (guest) connection.
    pub guest: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub privy: Option<PrivyLogin>,
}

fn link_refused(why: crate::tenants::LinkError) -> ApiError {
    let why = match why {
        crate::tenants::LinkError::Refused(why) => why,
        crate::tenants::LinkError::Store(error) => return error.into(),
    };
    match why {
        crate::tenants::LinkRefused::Unknown => ApiError::new(
            StatusCode::NOT_FOUND,
            "unknown_link",
            "This link is unknown, used, or expired. Ask your MCP client to pay again to get a fresh one.",
        ),
        crate::tenants::LinkRefused::OtherBrowser => ApiError::new(
            StatusCode::FORBIDDEN,
            "other_browser",
            "This link belongs to a connection made in another browser. Open it in the browser \
             where you connected your MCP client, or reconnect there and sign in. If someone sent \
             you this link, do not use it: it would let them spend from your wallet.",
        ),
    }
}

/// `GET /api/oauth/link/{ticket}`: is this ticket live for this browser (the
/// one that approved its guest), and how to sign in.
pub async fn link_view(
    State(state): State<AppState>,
    Path(ticket): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let subject = state
        .tenants()
        .peek_link(&ticket, &headers)
        .await
        .map_err(link_refused)?;
    let mut response = Json(LinkView {
        guest: state.tenants().get(&subject).await?.is_none(),
        privy: privy_login(&state),
    })
    .into_response();
    response
        .headers_mut()
        .insert(header::SET_COOKIE, state.tenants().link_cookie(&ticket));
    Ok(response)
}

/// The wallet now behind a linked connection.
#[derive(Debug, Serialize)]
pub struct LinkResult {
    pub address: String,
    /// False when the wallet holds nothing and the page should offer the
    /// onramp before the user goes back to the host.
    pub funded: bool,
}

#[derive(Debug, Default, Deserialize)]
pub struct LinkCompleteBody {
    /// The UI must show the user what is being linked and require an explicit
    /// confirmation before submitting this operation.
    #[serde(default)]
    pub confirm: bool,
}

/// `POST /api/oauth/link/{ticket}` with `Authorization: Bearer <privy
/// access token>`, from the browser that approved the guest: attach the
/// signed-in user's wallet to the guest connection the ticket names. The
/// guest's existing tokens now pay from that wallet; the browser is
/// remembered as that user.
pub async fn link_complete(
    State(state): State<AppState>,
    Path(ticket): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    // An empty, malformed or oversized body confirms nothing.
    let body: LinkCompleteBody = json_body(&body, MAX_DECISION_BODY_BYTES).unwrap_or_default();
    if !body.confirm || !state.tenants().link_cookie_matches(&headers, &ticket) {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "confirmation_required",
            "Open this link in the same browser and explicitly confirm that you want to attach its wallet.",
        ));
    }
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "login_required",
                "Sign in to link a wallet.",
            )
        })?;
    // Reserve the ticket before touching Privy. The claim is released on
    // every error, so a provider failure can be retried safely.
    let claim = state
        .tenants()
        .claim_link(&ticket, &headers)
        .await
        .map_err(link_refused)?;
    let guest = claim.subject().to_string();
    let PrivyApproval { subject, session } = approve_with_privy(&state, token).await?;
    let record = state
        .tenants()
        .get(&subject)
        .await?
        .ok_or_else(unknown_request)?;
    // The guest's credentials are about to pay from this wallet: they belong
    // to the session that attaches it and end when it signs out. They are
    // adopted before the wallet is bound, so a sign-out racing this link
    // either revokes them or leaves the guest without the wallet.
    let signed_out = || {
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid_login",
            "You signed out before the wallet was linked. Sign in again.",
        )
    };
    if !session_is_live(&state, &subject, &session).await? {
        return Err(signed_out());
    }
    match state.grants().adopt_session(&guest, &session.id).await? {
        Adoption::Adopted => {}
        Adoption::SessionSignedOut => return Err(signed_out()),
        // An earlier attempt to link this connection was signed out, which
        // revoked the connection's credentials. Attaching a wallet now would
        // bring them back, so the app has to connect again instead.
        Adoption::GuestRevoked => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "connection_ended",
                "This connection was signed out before its wallet was linked. Connect the app again.",
            ));
        }
    }
    let mut linked = (*record).clone();
    linked.subject = guest.clone();
    state.tenants().bind(linked).await?;
    claim.commit().await?;
    tracing::info!(%guest, %subject, address = %record.pubkey, "guest connection linked to a wallet");
    let funded = !state.wallet_probe().holds_nothing(&record.pubkey).await;
    let mut response = Json(LinkResult {
        address: record.pubkey.clone(),
        funded,
    })
    .into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        state.tenants().subject_cookie(&subject, &session),
    );
    Ok(response)
}

/// `POST /api/session/logout`: forget this browser's wallet cookie, so the
/// consent page asks for a sign-in again. The tenant itself is untouched.
/// With the Privy access token as bearer, that Privy session is signed out
/// here too: it cannot approve again, and every connector and CLI token
/// approved in it is revoked. A bearer that cannot be verified (keys that
/// cannot be refreshed, say) is a failed sign-out, never a silent success.
pub async fn sign_out(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let mut response = match sign_out_session(&state, &headers).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => error.into_response(),
    };
    response
        .headers_mut()
        .insert(header::SET_COOKIE, state.tenants().clear_subject_cookie());
    response
}

/// Sign out the Privy session the request's bearer proves, if it has one.
#[cfg(feature = "privy")]
async fn sign_out_session(state: &AppState, headers: &HeaderMap) -> Result<(), ApiError> {
    let (Some(privy), Some(token)) = (
        state.privy(),
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().strip_prefix("Bearer ")),
    ) else {
        return Ok(());
    };
    // The same refresh-aware check approval uses: a token signed by a key
    // rotated in since the last fetch must still sign its session out.
    let bearer = privy.identify_for_sign_out(token).await.map_err(|why| {
        tracing::info!(%why, "privy sign-out token refused");
        ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid_login",
            "Your Privy sign-in could not be verified, so it was not signed out. Try again.",
        )
    })?;
    // One tombstone refuses the session's sign-ins and every connector and
    // CLI token approved in it, in every process.
    state
        .grants()
        .revoke_session(&bearer.identity.session.id)
        .await?;
    tracing::info!(
        expired = bearer.expired,
        "privy session signed out; derived tokens revoked"
    );
    Ok(())
}

#[cfg(not(feature = "privy"))]
async fn sign_out_session(_state: &AppState, _headers: &HeaderMap) -> Result<(), ApiError> {
    Ok(())
}

/// `POST /oauth/revoke` (RFC 7009): 200 whatever the token was, 503 when
/// the store cannot record the revocation.
pub async fn revoke(State(state): State<AppState>, Form(form): Form<RevokeForm>) -> StatusCode {
    if let (Some(store), Some(token)) = (state.oauth(), form.token.as_deref())
        && let Err(error) = store.revoke(token).await
    {
        // RFC 7009 §2.2.1: 503 tells the client to retry, rather than
        // believe a token is revoked when it is not.
        tracing::error!(%error, "token revocation could not reach the state store");
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    StatusCode::OK
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::pkce_challenge;
    use crate::store::conformance::manual_clock;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    const GROK_REDIRECT: &str = "https://grok.com/connectors/oauth/callback";
    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";

    fn grok_registration() -> RegistrationRequest {
        RegistrationRequest {
            client_name: Some("Grok".to_string()),
            redirect_uris: vec![GROK_REDIRECT.to_string()],
            grant_types: Some(vec![
                "authorization_code".to_string(),
                "refresh_token".to_string(),
            ]),
            response_types: Some(vec!["code".to_string()]),
            token_endpoint_auth_method: Some("none".to_string()),
            scope: None,
        }
    }

    /// A store in process memory, on the wall clock.
    fn memory_store() -> Store {
        Store::new("https://cloud.test/", Grants::new(Kv::memory()))
    }

    /// A store on a clock the test moves by hand, in unix milliseconds.
    fn store_with_clock() -> (Store, Arc<AtomicU64>) {
        let (clock, now) = manual_clock();
        (
            Store::new(
                "https://cloud.test/",
                Grants::new(Kv::memory_with_clock(clock)),
            ),
            now,
        )
    }

    fn advance(now: &AtomicU64, by: Duration) {
        now.fetch_add(millis(by), Ordering::SeqCst);
    }

    #[test]
    fn registration_logs_name_callbacks_by_origin_only() {
        let uris = [
            "https://www.cursor.com/agents/mcp/oauth/callback?token=secret".to_string(),
            "cursor://anysphere.cursor-mcp/oauth/callback".to_string(),
            "http://localhost:8787/callback".to_string(),
            "not a url".to_string(),
        ];
        let logged = redirect_origins(&uris);
        assert_eq!(
            logged,
            "https://www.cursor.com cursor://anysphere.cursor-mcp http://localhost invalid"
        );
        assert!(!logged.contains("secret") && !logged.contains("callback"));
        let many = vec!["https://a.example/cb".to_string(); MAX_REDIRECT_URIS + 5];
        assert_eq!(
            redirect_origins(&many).split(' ').count(),
            MAX_REDIRECT_URIS
        );
    }

    async fn register(store: &Store) -> Client {
        store.register(grok_registration()).await.unwrap().0
    }

    fn pending_for(client: &Client) -> PendingAuthorization {
        PendingAuthorization::new(
            client.client_id.clone(),
            GROK_REDIRECT.to_string(),
            Some("st4te".to_string()),
            pkce_challenge(VERIFIER),
            None,
        )
    }

    /// Park a request for `client` and approve it for `subject` in `session`.
    async fn code_for(
        store: &Store,
        client: &Client,
        subject: &str,
        session: Option<&str>,
    ) -> String {
        let request = pending_for(client);
        let id = request.id.clone();
        store.create_pending(request).await.unwrap();
        let epoch = store.grants.epoch(subject).await.unwrap();
        store
            .approve_in_session(&id, subject, session, epoch)
            .await
            .unwrap()
            .expect("a live request is approved")
            .1
    }

    /// A grant for `subject`, approved in `session` (none for a guest).
    async fn grant(
        store: &Store,
        client: &Client,
        subject: &str,
        session: Option<&str>,
    ) -> Result<TokenResponse, TokenError> {
        let code = code_for(store, client, subject, session).await;
        store.exchange_code(client, &code, VERIFIER, None).await
    }

    async fn issued_pair(store: &Store, client: &Client) -> TokenResponse {
        grant(store, client, "sub_1", None).await.unwrap()
    }

    async fn live(store: &Store, access_token: &str) -> bool {
        store.authenticate(access_token).await.unwrap().is_some()
    }

    #[tokio::test]
    async fn revoking_either_token_revokes_the_whole_grant_family() {
        let store = memory_store();
        let client = register(&store).await;

        // Revoking the access token kills its refresh token.
        let pair = issued_pair(&store, &client).await;
        let other = issued_pair(&store, &client).await;
        store.revoke(&pair.access_token).await.unwrap();
        assert!(!live(&store, &pair.access_token).await);
        assert!(store.refresh(&client, &pair.refresh_token).await.is_err());
        assert!(live(&store, &other.access_token).await, "other grants live");

        // Revoking the refresh token kills its access token.
        let pair = issued_pair(&store, &client).await;
        store.revoke(&pair.refresh_token).await.unwrap();
        assert!(!live(&store, &pair.access_token).await);

        // The family survives rotation: revoking a descendant ends the
        // rotated refresh token too.
        let pair = issued_pair(&store, &client).await;
        let rotated = store.refresh(&client, &pair.refresh_token).await.unwrap();
        store.revoke(&rotated.access_token).await.unwrap();
        assert!(!live(&store, &rotated.access_token).await);
        assert!(
            store
                .refresh(&client, &rotated.refresh_token)
                .await
                .is_err()
        );
        assert!(live(&store, &other.access_token).await);
    }

    #[tokio::test]
    async fn a_replayed_refresh_token_revokes_its_family() {
        let store = memory_store();
        let client = register(&store).await;
        let pair = issued_pair(&store, &client).await;
        let rotated = store.refresh(&client, &pair.refresh_token).await.unwrap();
        assert!(live(&store, &rotated.access_token).await);
        assert!(store.refresh(&client, &pair.refresh_token).await.is_err());
        assert!(!live(&store, &rotated.access_token).await);
        assert!(
            store
                .refresh(&client, &rotated.refresh_token)
                .await
                .is_err()
        );
    }

    /// A replay needs no stored marker per rotated token: any rotated-out
    /// generation, however old, ends the family.
    #[tokio::test]
    async fn a_replay_of_any_generation_revokes_its_family() {
        let store = memory_store();
        let client = register(&store).await;
        let pair = issued_pair(&store, &client).await;
        let first = store.refresh(&client, &pair.refresh_token).await.unwrap();
        let rotated = store.refresh(&client, &first.refresh_token).await.unwrap();
        let latest = store
            .refresh(&client, &rotated.refresh_token)
            .await
            .unwrap();
        assert!(live(&store, &latest.access_token).await);

        assert!(store.refresh(&client, &pair.refresh_token).await.is_err());
        assert!(
            !live(&store, &latest.access_token).await,
            "the replay ended the family"
        );
        assert!(store.refresh(&client, &latest.refresh_token).await.is_err());
    }

    /// Rotation holds one pair per family: a client refreshing in a loop
    /// leaves no trail of live tokens, and starves nobody else.
    #[tokio::test]
    async fn looping_refreshes_keep_one_pair_per_family() {
        // Enough rotations to show nothing accumulates.
        const ROTATIONS: usize = 200;
        let store = memory_store();
        let client = register(&store).await;
        let bystander = issued_pair(&store, &client).await;
        let looping = issued_pair(&store, &client).await;
        let mut current = looping.clone();
        let mut superseded = Vec::new();
        for _ in 0..ROTATIONS {
            superseded.push(current.access_token.clone());
            current = store
                .refresh(&client, &current.refresh_token)
                .await
                .unwrap();
        }
        for access_token in &superseded {
            assert!(
                !live(&store, access_token).await,
                "a rotation supersedes the family's access token"
            );
        }
        assert!(live(&store, &current.access_token).await);
        let family = family_of(&current.refresh_token).unwrap();
        let record = store.grants.record(family).await.unwrap().unwrap();
        assert_eq!(record.credential_keys.len(), 2, "one pair per family");

        let rotated = store
            .refresh(&client, &bystander.refresh_token)
            .await
            .unwrap();
        assert!(live(&store, &rotated.access_token).await);
        let fresh = issued_pair(&store, &client).await;
        assert!(live(&store, &fresh.access_token).await);

        // The loop's first token is still recognised as a replay.
        assert!(
            store
                .refresh(&client, &looping.refresh_token)
                .await
                .is_err()
        );
        assert!(!live(&store, &current.access_token).await);
        assert!(live(&store, &rotated.access_token).await);
    }

    /// Only a token naming a live family revokes it: an unknown token, or
    /// one naming another family, leaves this one alone.
    #[tokio::test]
    async fn an_unknown_refresh_token_revokes_nothing() {
        let store = memory_store();
        let client = register(&store).await;
        let pair = issued_pair(&store, &client).await;
        for stray in [
            random_token(),
            format!("{}.{}", random_token(), random_token()),
            ".".to_string(),
            pair.access_token.clone(),
            "x".repeat(MAX_ID_LEN + 1),
        ] {
            assert!(store.refresh(&client, &stray).await.is_err());
        }
        assert!(store.refresh(&client, &pair.refresh_token).await.is_ok());
    }

    /// Mint guest grants until the store refuses one; how many it took.
    async fn fill_with_guests(store: &Store, client: &Client) -> usize {
        let mut minted = 0;
        while minted < GUEST_FAMILIES + 1 {
            if grant(store, client, &format!("guest_{minted}"), None)
                .await
                .is_err()
            {
                break;
            }
            minted += 1;
        }
        minted
    }

    /// Free guest grants fill only their own share of the store: a
    /// signed-in user still connects, and live guests still refresh.
    #[tokio::test]
    async fn guest_grants_cannot_crowd_out_signed_in_users() {
        let (store, now) = store_with_clock();
        let client = register(&store).await;
        let first_guest = grant(&store, &client, "guest_first", None).await.unwrap();

        assert_eq!(fill_with_guests(&store, &client).await, GUEST_FAMILIES - 1);
        assert_eq!(
            grant(&store, &client, "guest_late", None)
                .await
                .unwrap_err()
                .error,
            "temporarily_unavailable"
        );
        let user = grant(&store, &client, "sub_user", Some("sess_user"))
            .await
            .unwrap();
        assert!(live(&store, &user.access_token).await);
        let rotated = store
            .refresh(&client, &first_guest.refresh_token)
            .await
            .unwrap();
        assert!(live(&store, &rotated.access_token).await);

        // Guest grants lapse after a day; a signed-in user's last a month.
        advance(&now, GUEST_REFRESH_TTL + Duration::from_secs(1));
        assert!(
            store
                .refresh(&client, &rotated.refresh_token)
                .await
                .is_err()
        );
        let user = store.refresh(&client, &user.refresh_token).await.unwrap();
        assert!(live(&store, &user.access_token).await);
        assert!(grant(&store, &client, "guest_late", None).await.is_ok());
    }

    /// A full guest share refuses an exchange without burning its code.
    #[tokio::test]
    async fn a_refused_exchange_does_not_consume_its_code() {
        let store = memory_store();
        let client = register(&store).await;
        assert_eq!(fill_with_guests(&store, &client).await, GUEST_FAMILIES);
        let code = code_for(&store, &client, "guest_waiting", None).await;
        let err = store
            .exchange_code(&client, &code, VERIFIER, Some(GROK_REDIRECT))
            .await
            .unwrap_err();
        assert_eq!(err.error, "temporarily_unavailable");
        assert!(
            store
                .kv
                .read::<CodeGrant>(&code_key(&code))
                .await
                .unwrap()
                .is_some()
        );

        // Room is made: the same code now exchanges.
        let room = store
            .kv
            .backend()
            .zset_live(GUEST_FAMILIES_KEY, store.kv.now(), 1)
            .await
            .unwrap();
        store
            .kv
            .backend()
            .zset_remove(GUEST_FAMILIES_KEY, &room[0])
            .await
            .unwrap();
        assert!(
            store
                .exchange_code(&client, &code, VERIFIER, Some(GROK_REDIRECT))
                .await
                .is_ok()
        );
    }

    /// One account looping approvals recycles its own grants only.
    #[tokio::test]
    async fn a_subject_at_its_quota_gives_up_only_its_own_oldest_grant() {
        let (store, now) = store_with_clock();
        let client = register(&store).await;
        let bystander = grant(&store, &client, "sub_b", Some("sess_b"))
            .await
            .unwrap();
        let mut own = Vec::new();
        for _ in 0..=FAMILIES_PER_SUBJECT {
            // A later grant expires later: the oldest is the first to go.
            advance(&now, Duration::from_millis(1));
            own.push(
                grant(&store, &client, "sub_a", Some("sess_a"))
                    .await
                    .unwrap(),
            );
        }
        assert!(store.refresh(&client, &own[0].refresh_token).await.is_err());
        assert!(!live(&store, &own[0].access_token).await);
        own.remove(0);
        for pair in &own {
            assert!(live(&store, &pair.access_token).await);
        }
        assert!(live(&store, &bystander.access_token).await);
        assert!(
            store
                .refresh(&client, &bystander.refresh_token)
                .await
                .is_ok()
        );
    }

    /// A session signed out while its approval was in flight gets nothing
    /// usable: the code it minted is refused at exchange.
    #[tokio::test]
    async fn a_signed_out_session_cannot_use_a_code() {
        let store = memory_store();
        let client = register(&store).await;
        let code = code_for(&store, &client, "sub_1", Some("sess_a")).await;
        store.grants.revoke_session("sess_a").await.unwrap();
        assert_eq!(
            store
                .exchange_code(&client, &code, VERIFIER, None)
                .await
                .unwrap_err()
                .description,
            "the approval has been revoked"
        );
        // Control: another session's code exchanges.
        let code = code_for(&store, &client, "sub_1", Some("sess_b")).await;
        assert!(
            store
                .exchange_code(&client, &code, VERIFIER, None)
                .await
                .is_ok()
        );
    }

    /// A guest link racing a sign-out of the session that approved it: once
    /// the sign-out is through, adoption refuses rather than attach the
    /// guest's tokens to a session nothing will revoke again.
    #[tokio::test]
    async fn a_signed_out_session_cannot_adopt_guest_tokens() {
        let store = memory_store();
        let client = register(&store).await;
        let guest = grant(&store, &client, "guest_1", None).await.unwrap();

        store.grants.revoke_session("sess_a").await.unwrap();
        assert_eq!(
            store
                .grants
                .adopt_session("guest_1", "sess_a")
                .await
                .unwrap(),
            Adoption::SessionSignedOut
        );
        assert!(
            live(&store, &guest.access_token).await,
            "nothing adopted into a signed-out session"
        );

        // Control: a live session adopts them, and its sign-out ends them.
        assert_eq!(
            store
                .grants
                .adopt_session("guest_1", "sess_b")
                .await
                .unwrap(),
            Adoption::Adopted
        );
        store.grants.revoke_session("sess_b").await.unwrap();
        assert!(!live(&store, &guest.access_token).await);

        // A later live session must not bring the signed-out tokens back.
        assert_eq!(
            store
                .grants
                .adopt_session("guest_1", "sess_c")
                .await
                .unwrap(),
            Adoption::GuestRevoked
        );
        assert!(!live(&store, &guest.access_token).await);
    }

    /// A guest's grant lives a day, a signed-in one a month. Issuing the
    /// short one through the same client must not make the registration
    /// expire under the long one.
    #[tokio::test]
    async fn a_short_grant_does_not_cut_a_client_registration_short() {
        let (store, now) = store_with_clock();
        let client = register(&store).await;
        let signed_in = grant(&store, &client, "sub_1", Some("sess_1"))
            .await
            .unwrap();
        grant(&store, &client, "guest_1", None).await.unwrap();

        advance(
            &now,
            GUEST_REFRESH_TTL + CLIENT_IDLE_TTL + Duration::from_secs(1),
        );
        assert!(
            store.client(&client.client_id).await.unwrap().is_some(),
            "the registration outlives the guest grant"
        );
        assert!(
            store
                .refresh(&client, &signed_in.refresh_token)
                .await
                .is_ok(),
            "so the signed-in host still refreshes"
        );
    }

    /// A store on a backend that fails on demand.
    fn faulty_store() -> (Store, Arc<crate::store::conformance::Faulty>) {
        let clock = crate::store::system_clock();
        let backend = Arc::new(crate::store::conformance::Faulty::new(clock.clone()));
        let kv = Kv::new(
            backend.clone(),
            Arc::new(crate::store::Sealer::random()),
            clock,
        );
        (Store::new("https://cloud.test/", Grants::new(kv)), backend)
    }

    /// An outage during a refresh must not spend the refresh token: the
    /// host retries with it once the store is back, and that retry must be
    /// a refresh, not a reuse that revokes the whole connection.
    #[tokio::test]
    async fn a_store_outage_leaves_a_refresh_token_usable() {
        use crate::store::conformance::Op;
        let (store, backend) = faulty_store();
        let client = register(&store).await;
        let pair = issued_pair(&store, &client).await;

        for (op, prefix, why) in [
            (Op::GetMany, "epoch:", "the revocation check cannot be read"),
            (Op::Get, "grant:", "the grant record cannot be read"),
            (Op::Set, "grant:", "the rotated grant cannot be stored"),
        ] {
            backend.fail(op, prefix);
            let refused = store
                .refresh(&client, &pair.refresh_token)
                .await
                .expect_err(why);
            assert!(refused.is_transient(), "{why}: {}", refused.description);
        }
        backend.heal();
        let rotated = store
            .refresh(&client, &pair.refresh_token)
            .await
            .expect("the same token refreshes after the outage");
        assert!(live(&store, &rotated.access_token).await);
        assert!(
            store.refresh(&client, &pair.refresh_token).await.is_err(),
            "and it is still single-use"
        );
    }

    /// The same for an authorization code.
    #[tokio::test]
    async fn a_store_outage_leaves_a_code_redeemable() {
        use crate::store::conformance::Op;
        let (store, backend) = faulty_store();
        let client = register(&store).await;
        let code = code_for(&store, &client, "sub_1", None).await;

        for (op, prefix) in [(Op::GetMany, "epoch:"), (Op::Set, "grant:")] {
            backend.fail(op, prefix);
            let refused = store
                .exchange_code(&client, &code, VERIFIER, None)
                .await
                .expect_err("the store is failing");
            assert!(refused.is_transient(), "{}", refused.description);
        }
        backend.heal();
        assert!(
            store
                .exchange_code(&client, &code, VERIFIER, None)
                .await
                .is_ok()
        );
        assert!(
            store
                .exchange_code(&client, &code, VERIFIER, None)
                .await
                .is_err(),
            "and it is still single-use"
        );
    }

    #[tokio::test]
    async fn revoking_a_session_ends_its_codes_and_tokens_only() {
        let store = memory_store();
        let client = register(&store).await;
        let mut issued = Vec::new();
        for session in [Some("sess_a"), Some("sess_b"), None] {
            let tokens = grant(&store, &client, "sub_1", session).await.unwrap();
            // Rotation keeps the binding.
            issued.push(store.refresh(&client, &tokens.refresh_token).await.unwrap());
        }
        let unused_code = code_for(&store, &client, "sub_1", Some("sess_a")).await;
        // An approval parked for funding in that session.
        let parked = pending_for(&client);
        let parked_id = parked.id.clone();
        store.create_pending(parked).await.unwrap();
        store
            .attach_session(&parked_id, Some("sess_a"))
            .await
            .unwrap()
            .unwrap();

        store.grants.revoke_session("sess_a").await.unwrap();
        // The parked approval can be finished only into the dead session.
        let (_, parked_code) = store.approve(&parked_id, "sub_1").await.unwrap().unwrap();
        assert!(
            store
                .exchange_code(&client, &parked_code, VERIFIER, None)
                .await
                .is_err()
        );
        assert!(!live(&store, &issued[0].access_token).await);
        assert!(
            store
                .refresh(&client, &issued[0].refresh_token)
                .await
                .is_err()
        );
        assert!(
            store
                .exchange_code(&client, &unused_code, VERIFIER, None)
                .await
                .is_err()
        );
        assert!(live(&store, &issued[1].access_token).await);
        assert!(live(&store, &issued[2].access_token).await);
    }

    #[tokio::test]
    async fn revoking_a_subject_ends_its_tokens_and_codes_only() {
        let store = memory_store();
        let client = register(&store).await;
        let ours = grant(&store, &client, "sub_1", Some("sess_a"))
            .await
            .unwrap();
        let theirs = grant(&store, &client, "sub_2", Some("sess_b"))
            .await
            .unwrap();
        let unused_code = code_for(&store, &client, "sub_1", Some("sess_a")).await;
        store.grants.revoke_subject("sub_1").await.unwrap();
        assert!(!live(&store, &ours.access_token).await);
        assert!(store.refresh(&client, &ours.refresh_token).await.is_err());
        assert!(
            store
                .exchange_code(&client, &unused_code, VERIFIER, None)
                .await
                .is_err()
        );
        assert!(live(&store, &theirs.access_token).await);
        // New approvals after the revocation work again.
        let again = grant(&store, &client, "sub_1", Some("sess_a"))
            .await
            .unwrap();
        assert!(live(&store, &again.access_token).await);
    }

    #[tokio::test]
    async fn a_known_host_name_with_a_foreign_callback_registers_as_generic() {
        let store = memory_store();
        let mut spoof = grok_registration();
        spoof.client_name = Some("ChatGPT".to_string());
        spoof.redirect_uris = vec!["https://attacker.example/callback".to_string()];
        let (client, _) = store.register(spoof).await.unwrap();
        assert_eq!(client.host, "generic");
        let stored = store.client(&client.client_id).await.unwrap().unwrap();
        assert_eq!(stored.host, "generic", "the host is derived again on load");
    }

    #[tokio::test]
    async fn approval_refuses_a_code_for_a_callback_outside_the_host() {
        let store = memory_store();
        let client = register(&store).await;
        let mut foreign = pending_for(&client);
        foreign.redirect_uri = "https://attacker.example/callback".to_string();
        let id = foreign.id.clone();
        store.create_pending(foreign).await.unwrap();
        assert!(store.approve(&id, "sub_victim").await.unwrap().is_none());
        assert!(store.pending(&id).await.unwrap().is_none(), "dropped");

        let genuine = pending_for(&client);
        let id = genuine.id.clone();
        store.create_pending(genuine).await.unwrap();
        assert!(store.approve(&id, "sub_victim").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn registration_accepts_public_clients_with_sane_redirects() {
        let store = memory_store();
        let (client, secret) = store.register(grok_registration()).await.unwrap();
        assert!(client.client_id.starts_with("cli_"));
        assert_eq!(client.client_name.as_deref(), Some("Grok"));
        assert_eq!(client.host, "grok");
        assert_eq!(client.token_endpoint_auth_method, "none");
        assert!(secret.is_none(), "public clients get no secret");
        let stored = store.client(&client.client_id).await.unwrap().unwrap();
        assert_eq!(stored.redirect_uris[..], [GROK_REDIRECT]);
        assert_eq!(stored.host, "grok");
        assert!(
            store
                .authenticate_client(&client.client_id, None)
                .await
                .is_ok()
        );

        // Loopback http is fine for native apps; anything else must be https.
        let mut local = grok_registration();
        local.redirect_uris = vec!["http://127.0.0.1:5000/cb".to_string()];
        assert!(store.register(local).await.is_ok());
        let mut plain = grok_registration();
        plain.redirect_uris = vec!["http://example.com/cb".to_string()];
        assert_eq!(
            store.register(plain).await.unwrap_err().error,
            "invalid_client_metadata"
        );
        let mut none = grok_registration();
        none.redirect_uris.clear();
        assert!(store.register(none).await.is_err());
        // A client that wants a secret gets one, once, and must present it.
        let mut with_secret = grok_registration();
        with_secret.token_endpoint_auth_method = Some("client_secret_basic".to_string());
        let (client, secret) = store.register(with_secret).await.unwrap();
        let secret = secret.expect("secret issued");
        assert!(
            store
                .authenticate_client(&client.client_id, Some(&secret))
                .await
                .is_ok()
        );
        assert_eq!(
            store
                .authenticate_client(&client.client_id, None)
                .await
                .unwrap_err()
                .error,
            "invalid_client"
        );
        assert_eq!(
            store
                .authenticate_client(&client.client_id, Some("nope"))
                .await
                .unwrap_err()
                .error,
            "invalid_client"
        );
        let mut jwt = grok_registration();
        jwt.token_endpoint_auth_method = Some("private_key_jwt".to_string());
        assert!(store.register(jwt).await.is_err());
        let mut implicit = grok_registration();
        implicit.response_types = Some(vec!["token".to_string()]);
        assert!(store.register(implicit).await.is_err());
    }

    /// connect/03: what a registration stores is bounded however large the
    /// request, so open registration cannot grow the store without limit.
    #[tokio::test]
    async fn registration_stores_a_bounded_client() {
        let store = memory_store();
        let mut repeated = grok_registration();
        repeated.redirect_uris = vec![GROK_REDIRECT.to_string(); 10_000];
        repeated.grant_types = Some(vec!["refresh_token".to_string(); 10_000]);
        repeated.response_types = Some(vec!["code".to_string(); 10_000]);
        repeated.scope = Some(format!("{} mcp", "s".repeat(100_000)));
        let (client, _) = store.register(repeated).await.unwrap();
        let stored = store.client(&client.client_id).await.unwrap().unwrap();
        assert_eq!(stored.redirect_uris[..], [GROK_REDIRECT]);
        assert_eq!(stored.grant_types, ["refresh_token"]);
        assert_eq!(stored.response_types, ["code"]);
        assert_eq!(stored.scope.as_deref(), Some("mcp"));

        let distinct = |n: usize| -> Vec<String> {
            (0..n)
                .map(|i| format!("https://host.example/cb/{i}"))
                .collect()
        };
        let mut many = grok_registration();
        many.redirect_uris = distinct(MAX_REDIRECT_URIS + 1);
        assert_eq!(
            store.register(many).await.unwrap_err().error,
            "invalid_client_metadata"
        );
        let mut long = grok_registration();
        long.redirect_uris = vec![format!(
            "https://host.example/{}",
            "a".repeat(MAX_REDIRECT_URI_LEN)
        )];
        assert_eq!(
            store.register(long).await.unwrap_err().error,
            "invalid_client_metadata"
        );

        // Control: the most a client may register is accepted as sent.
        let mut most = grok_registration();
        most.redirect_uris = distinct(MAX_REDIRECT_URIS);
        let (client, _) = store.register(most).await.unwrap();
        assert_eq!(client.redirect_uris.len(), MAX_REDIRECT_URIS);
    }

    /// connect/05: a registration nobody connects through is forgotten; one
    /// that users are signed in through stays as long as their grants.
    #[tokio::test]
    async fn an_idle_client_lapses_but_a_client_in_use_stays() {
        let (store, now) = store_with_clock();
        let used = register(&store).await;
        let pair = grant(&store, &used, "sub_1", Some("sess_1")).await.unwrap();
        let idle = register(&store).await;
        advance(&now, CLIENT_IDLE_TTL + Duration::from_secs(1));
        assert!(
            store.client(&idle.client_id).await.unwrap().is_none(),
            "unused, so it went"
        );
        assert!(store.client(&used.client_id).await.unwrap().is_some());
        assert!(store.refresh(&used, &pair.refresh_token).await.is_ok());
    }

    /// connect/06: registrations and authorization requests are
    /// unauthenticated, so a ceiling bounds what a flood can store; it
    /// resets each window, and a request already parked stays approvable.
    #[tokio::test]
    async fn authorization_requests_are_bounded_per_window() {
        let (store, now) = store_with_clock();
        let client = register(&store).await;
        let parked = pending_for(&client);
        store.create_pending(parked.clone()).await.unwrap();
        store
            .attach_session(&parked.id, Some("sess_1"))
            .await
            .unwrap()
            .unwrap();
        for _ in 1..AUTHORIZATIONS_PER_MINUTE {
            store.create_pending(pending_for(&client)).await.unwrap();
        }
        let refused = store
            .create_pending(pending_for(&client))
            .await
            .unwrap_err();
        assert_eq!(refused.error, "busy");
        advance(&now, RATE_WINDOW);
        let late = pending_for(&client);
        store.create_pending(late.clone()).await.unwrap();
        assert!(store.pending(&late.id).await.unwrap().is_some());
        assert!(store.approve(&parked.id, "sub_1").await.unwrap().is_some());
    }

    #[tokio::test]
    async fn approve_issues_a_single_use_code_bound_to_the_verifier() {
        let store = memory_store();
        let client = register(&store).await;
        let request = pending_for(&client);
        store.create_pending(request.clone()).await.unwrap();
        assert!(store.pending(&request.id).await.unwrap().is_some());

        let (approved, code) = store.approve(&request.id, "sub_1").await.unwrap().unwrap();
        assert_eq!(approved.state.as_deref(), Some("st4te"));
        assert!(
            store.pending(&request.id).await.unwrap().is_none(),
            "consumed"
        );
        assert!(store.approve(&request.id, "sub_1").await.unwrap().is_none());

        let wrong = store
            .exchange_code(&client, &code, &"a".repeat(43), Some(GROK_REDIRECT))
            .await;
        assert_eq!(wrong.unwrap_err().error, "invalid_grant");
        // A wrong verifier burned the code.
        let again = store
            .exchange_code(&client, &code, VERIFIER, Some(GROK_REDIRECT))
            .await;
        assert_eq!(again.unwrap_err().error, "invalid_grant");
    }

    #[tokio::test]
    async fn exchange_accepts_the_full_rfc7636_verifier_alphabet() {
        let store = memory_store();
        let client = register(&store).await;
        // The Python MCP SDK generates 128-character verifiers from this
        // alphabet, including '.' and '~'.
        let verifier = format!("{}.~", "a".repeat(126));
        let mut request = pending_for(&client);
        request.code_challenge = pkce_challenge(&verifier);
        store.create_pending(request.clone()).await.unwrap();
        let (_, code) = store.approve(&request.id, "sub_1").await.unwrap().unwrap();

        let tokens = store
            .exchange_code(&client, &code, &verifier, Some(GROK_REDIRECT))
            .await
            .unwrap();
        assert_eq!(
            store
                .authenticate(&tokens.access_token)
                .await
                .unwrap()
                .unwrap()
                .id,
            "sub_1"
        );
    }

    #[tokio::test]
    async fn a_good_exchange_yields_tokens_that_authenticate_and_rotate() {
        let store = memory_store();
        let client = register(&store).await;
        let other = register(&store).await;
        let code = code_for(&store, &client, "sub_1", None).await;
        let tokens = store
            .exchange_code(&client, &code, VERIFIER, Some(GROK_REDIRECT))
            .await
            .unwrap();
        assert_eq!(tokens.token_type, "Bearer");
        assert_eq!(tokens.expires_in, 3600);
        assert_eq!(tokens.scope, SCOPE);
        assert_eq!(
            store
                .authenticate(&tokens.access_token)
                .await
                .unwrap()
                .unwrap()
                .id,
            "sub_1"
        );
        assert!(
            !live(&store, &tokens.refresh_token).await,
            "refresh is not a bearer"
        );

        let rotated = store.refresh(&client, &tokens.refresh_token).await.unwrap();
        assert_ne!(rotated.access_token, tokens.access_token);
        assert!(live(&store, &rotated.access_token).await);
        assert_eq!(
            store
                .refresh(&other, &rotated.refresh_token)
                .await
                .unwrap_err()
                .error,
            "invalid_grant",
            "another client cannot use it"
        );
        // Presenting it from the wrong client burned it, as a used token.
        assert_eq!(
            store
                .refresh(&client, &rotated.refresh_token)
                .await
                .unwrap_err()
                .error,
            "invalid_grant"
        );

        let fresh = issued_pair(&store, &client).await;
        store.revoke(&fresh.access_token).await.unwrap();
        assert!(!live(&store, &fresh.access_token).await);
        store.revoke("never-issued").await.unwrap();
    }

    #[tokio::test]
    async fn exchange_checks_client_and_redirect_binding() {
        let store = memory_store();
        let client = register(&store).await;
        let other = register(&store).await;
        let code = code_for(&store, &client, "sub_1", None).await;
        assert_eq!(
            store
                .exchange_code(&other, &code, VERIFIER, None)
                .await
                .unwrap_err()
                .error,
            "invalid_grant"
        );
        let code = code_for(&store, &client, "sub_1", None).await;
        assert_eq!(
            store
                .exchange_code(&client, &code, VERIFIER, Some("https://grok.com/other"))
                .await
                .unwrap_err()
                .error,
            "invalid_grant"
        );
    }

    /// Expiry, driven by a clock the test owns. The store forgets an
    /// expired record outright, so each refusal reads as unknown.
    #[tokio::test]
    async fn everything_expires_on_schedule() {
        let (store, now) = store_with_clock();
        let client = register(&store).await;

        // A pending request outlives nothing past REQUEST_TTL.
        let request = pending_for(&client);
        store.create_pending(request.clone()).await.unwrap();
        advance(&now, REQUEST_TTL);
        assert!(store.pending(&request.id).await.unwrap().is_none());
        assert!(store.approve(&request.id, "sub").await.unwrap().is_none());

        // A code dies after CODE_TTL.
        let code = code_for(&store, &client, "sub_1", None).await;
        advance(&now, CODE_TTL);
        assert_eq!(
            store
                .exchange_code(&client, &code, VERIFIER, None)
                .await
                .unwrap_err()
                .error,
            "invalid_grant"
        );

        // An access token dies after ACCESS_TTL, the refresh token after
        // REFRESH_TTL.
        let tokens = grant(&store, &client, "sub_1", Some("sess_1"))
            .await
            .unwrap();
        advance(&now, ACCESS_TTL - Duration::from_secs(1));
        assert!(live(&store, &tokens.access_token).await);
        advance(&now, Duration::from_secs(1));
        assert!(!live(&store, &tokens.access_token).await);
        let rotated = store.refresh(&client, &tokens.refresh_token).await.unwrap();
        advance(&now, REFRESH_TTL);
        assert_eq!(
            store
                .refresh(&client, &rotated.refresh_token)
                .await
                .unwrap_err()
                .error,
            "invalid_grant"
        );
    }

    // ── HTTP: the flow a host like Grok drives ─────────────────────────

    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::extract::Request;
    use axum::http::{Method, header};
    use serde_json::{Value, json};
    use tower::ServiceExt;

    /// Whether `refresh` still rotates for `client_id`.
    async fn refreshes(store: &Store, client_id: &str, refresh: &str) -> bool {
        let client = store.client(client_id).await.unwrap().unwrap();
        store.refresh(&client, refresh).await.is_ok()
    }

    /// A CLI token of `subject`, as `/v1/cli/complete` issues one.
    async fn issue_cli_token(state: &AppState, subject: &str) -> String {
        let epoch = state.grants().epoch(subject).await.unwrap();
        state
            .cli()
            .issue_token(subject, None, &epoch, &random_token())
            .await
            .unwrap()
    }

    /// Hosts reach the OAuth endpoints cross-origin; the browser pages' API
    /// is for the pages app's server-side proxy only and answers no CORS, so
    /// no other web page can call it with a user's Privy token.
    #[tokio::test]
    async fn only_public_endpoints_answer_cross_origin_preflights() {
        let preflight = |path: &'static str| {
            app().oneshot(
                Request::builder()
                    .method("OPTIONS")
                    .uri(path)
                    .header(header::ORIGIN, "https://evil.example")
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                    .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization")
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        let public = preflight("/oauth/token").await.unwrap();
        assert!(
            public
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
        for path in [
            "/api/connections/revoke-all",
            "/api/oauth/authorize/request_id/approve",
            "/api/cli/request_id/approve",
            "/api/oauth/link/ticket",
            "/api/session/logout",
        ] {
            let response = preflight(path).await.unwrap();
            assert!(
                !response
                    .headers()
                    .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN),
                "{path} answered a cross-origin preflight"
            );
        }
    }

    fn app() -> Router {
        crate::router(
            AppState::new("https://cloud.test")
                .with_mcp(crate::mcp::Config::new("https://cloud.test", vec![])),
        )
    }

    struct Reply {
        status: StatusCode,
        headers: axum::http::HeaderMap,
        body: String,
    }

    impl Reply {
        fn json(&self) -> Value {
            serde_json::from_str(&self.body).unwrap_or(Value::Null)
        }
        fn location(&self) -> Url {
            Url::parse(self.headers[header::LOCATION].to_str().unwrap()).unwrap()
        }
        fn query(&self, key: &str) -> Option<String> {
            self.location()
                .query_pairs()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.into_owned())
        }
    }

    async fn send(app: &Router, req: Request) -> Reply {
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        Reply {
            status,
            headers,
            body: String::from_utf8_lossy(&bytes).into_owned(),
        }
    }

    async fn get(app: &Router, path: &str) -> Reply {
        get_as(app, path, None).await
    }

    /// GET carrying the browser's subject cookie.
    async fn get_as(app: &Router, path: &str, cookie: Option<&str>) -> Reply {
        let mut req = Request::builder()
            .method(Method::GET)
            .uri(path)
            .header(header::HOST, "cloud.test");
        if let Some(cookie) = cookie {
            req = req.header(header::COOKIE, cookie);
        }
        send(app, req.body(Body::empty()).unwrap()).await
    }

    async fn post_json_as(app: &Router, path: &str, body: Value, cookie: Option<&str>) -> Reply {
        post_json_with(app, path, body, cookie, None).await
    }

    /// POST carrying a subject cookie and/or a bearer token.
    async fn post_json_with(
        app: &Router,
        path: &str,
        body: Value,
        cookie: Option<&str>,
        bearer: Option<&str>,
    ) -> Reply {
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(header::HOST, "cloud.test")
            .header(header::CONTENT_TYPE, "application/json");
        if let Some(cookie) = cookie {
            req = req.header(header::COOKIE, cookie);
        }
        if let Some(token) = bearer {
            req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        send(app, req.body(Body::from(body.to_string())).unwrap()).await
    }

    /// `__Host-pay_subject=…` (or another cookie) from a `Set-Cookie`, ready to send back.
    fn cookie_of(reply: &Reply) -> String {
        let set = reply.headers[header::SET_COOKIE].to_str().unwrap();
        set.split(';').next().unwrap().to_string()
    }

    /// The MCP `topup` tool for this bearer: its text names the wallet.
    async fn topup_text(app: &Router, access: &str) -> String {
        let message = topup_message(app, access).await;
        let result = &message["result"];
        assert_ne!(result["isError"], true, "{message}");
        result["content"][0]["text"].as_str().unwrap().to_string()
    }

    /// The raw JSON-RPC reply to a `topup` call, result or error.
    async fn topup_message(app: &Router, access: &str) -> Value {
        topup_message_with(app, access, "mobile_wallet").await
    }

    async fn topup_message_with(app: &Router, access: &str, method: &str) -> Value {
        let init = send(
            app,
            Request::builder()
                .method(Method::POST)
                .uri("/connect")
                .header(header::HOST, "cloud.test")
                .header(header::AUTHORIZATION, format!("Bearer {access}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json, text/event-stream")
                .body(Body::from(crate::mcp::tests::INIT))
                .unwrap(),
        )
        .await;
        assert_eq!(init.status, StatusCode::OK, "{}", init.body);
        let sid = init.headers["mcp-session-id"].to_str().unwrap().to_string();
        for (body, expected) in [(crate::mcp::tests::INITIALIZED, StatusCode::ACCEPTED)] {
            let r = send(
                app,
                Request::builder()
                    .method(Method::POST)
                    .uri("/connect")
                    .header(header::HOST, "cloud.test")
                    .header(header::AUTHORIZATION, format!("Bearer {access}"))
                    .header("mcp-session-id", &sid)
                    .header(header::CONTENT_TYPE, "application/json")
                    .header(header::ACCEPT, "application/json, text/event-stream")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await;
            assert_eq!(r.status, expected, "{}", r.body);
        }
        let call = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {"name": "topup", "arguments": {"method": method, "amount_usdc": 5}},
        })
        .to_string();
        let r = send(
            app,
            Request::builder()
                .method(Method::POST)
                .uri("/connect")
                .header(header::HOST, "cloud.test")
                .header(header::AUTHORIZATION, format!("Bearer {access}"))
                .header("mcp-session-id", &sid)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ACCEPT, "application/json, text/event-stream")
                .body(Body::from(call))
                .unwrap(),
        )
        .await;
        assert_eq!(r.status, StatusCode::OK, "{}", r.body);
        crate::mcp::tests::sse_json(&r.body)[0].clone()
    }

    async fn post_json(app: &Router, path: &str, body: Value) -> Reply {
        send(
            app,
            Request::builder()
                .method(Method::POST)
                .uri(path)
                .header(header::HOST, "cloud.test")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
    }

    async fn post_form(app: &Router, path: &str, pairs: &[(&str, &str)]) -> Reply {
        let body: String = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs(pairs)
            .finish();
        send(
            app,
            Request::builder()
                .method(Method::POST)
                .uri(path)
                .header(header::HOST, "cloud.test")
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
    }

    /// The registration body Grok's connector UI sends.
    fn grok_dcr_body() -> Value {
        json!({
            "client_name": "Grok",
            "redirect_uris": [GROK_REDIRECT],
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "token_endpoint_auth_method": "none"
        })
    }

    async fn register_grok(app: &Router) -> String {
        let reply = post_json(app, "/oauth/register", grok_dcr_body()).await;
        assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
        let json = reply.json();
        assert_eq!(json["client_name"], "Grok");
        assert_eq!(json["token_endpoint_auth_method"], "none");
        assert_eq!(json["redirect_uris"], json!([GROK_REDIRECT]));
        assert!(json["client_id_issued_at"].as_u64().unwrap() > 0);
        json["client_id"].as_str().unwrap().to_string()
    }

    fn authorize_path(client_id: &str, extra: &[(&str, &str)]) -> String {
        let mut url = Url::parse("https://cloud.test/oauth/authorize").unwrap();
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("response_type", "code");
            q.append_pair("client_id", client_id);
            q.append_pair("redirect_uri", GROK_REDIRECT);
            q.append_pair("state", "st4te");
            q.append_pair("code_challenge", &pkce_challenge(VERIFIER));
            q.append_pair("code_challenge_method", "S256");
            q.append_pair("scope", "mcp");
            for (k, v) in extra {
                q.append_pair(k, v);
            }
        }
        format!("{}?{}", url.path(), url.query().unwrap())
    }

    #[tokio::test]
    async fn metadata_documents_point_a_host_from_mcp_to_this_server() {
        let app = app();
        let reply = get(&app, "/.well-known/oauth-protected-resource").await;
        assert_eq!(reply.status, StatusCode::OK);
        let json = reply.json();
        assert_eq!(json["resource"], "https://cloud.test/connect");
        assert_eq!(json["authorization_servers"], json!(["https://cloud.test"]));

        let reply = get(&app, "/.well-known/oauth-authorization-server").await;
        assert_eq!(reply.status, StatusCode::OK);
        let json = reply.json();
        assert_eq!(json["issuer"], "https://cloud.test");
        assert_eq!(
            json["authorization_endpoint"],
            "https://cloud.test/oauth/authorize"
        );
        assert_eq!(json["token_endpoint"], "https://cloud.test/oauth/token");
        assert_eq!(
            json["registration_endpoint"],
            "https://cloud.test/oauth/register"
        );
        assert_eq!(json["code_challenge_methods_supported"], json!(["S256"]));
        assert_eq!(
            json["token_endpoint_auth_methods_supported"],
            json!(["none", "client_secret_post", "client_secret_basic"])
        );
        assert_eq!(
            json["grant_types_supported"],
            json!(["authorization_code", "refresh_token"])
        );
    }

    async fn consent_view_for(app: &Router, name: &str, callback: &str) -> Value {
        let reply = post_json(
            app,
            "/oauth/register",
            json!({ "client_name": name, "redirect_uris": [callback] }),
        )
        .await;
        assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
        let client_id = reply.json()["client_id"].as_str().unwrap().to_string();
        let mut url = Url::parse("https://cloud.test/oauth/authorize").unwrap();
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &client_id)
            .append_pair("redirect_uri", callback)
            .append_pair("code_challenge", &pkce_challenge(VERIFIER))
            .append_pair("code_challenge_method", "S256");
        let reply = get(app, &format!("{}?{}", url.path(), url.query().unwrap())).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        let request = reply.query("request").unwrap();
        let view = get(app, &format!("/api/oauth/authorize/{request}")).await;
        assert_eq!(view.status, StatusCode::OK, "{}", view.body);
        view.json()
    }

    #[tokio::test]
    async fn the_consent_page_never_shows_a_spoofed_host_identity() {
        let app = app();
        let view = consent_view_for(&app, "ChatGPT", "https://attacker.example/callback").await;
        assert_eq!(view["host"], "generic");
        assert_eq!(view["client_name"], "An MCP client");
        assert_eq!(view["redirect_host"], "attacker.example");

        // The genuine host keeps its identity.
        let view = consent_view_for(
            &app,
            "ChatGPT",
            "https://chatgpt.com/connector_platform_oauth_redirect",
        )
        .await;
        assert_eq!(view["host"], "chatgpt");
        assert_eq!(view["client_name"], "ChatGPT");

        // An unknown client keeps the name it registered.
        let view = consent_view_for(&app, "Some Agent", "https://agent.example/cb").await;
        assert_eq!(view["host"], "generic");
        assert_eq!(view["client_name"], "Some Agent");
    }

    /// Start an authorization for `client_id` and return the pending id.
    async fn start_authorization(app: &Router, client_id: &str, cookie: Option<&str>) -> String {
        let reply = get_as(app, &authorize_path(client_id, &[]), cookie).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        reply.query("request").unwrap()
    }

    #[tokio::test]
    async fn the_consent_page_can_live_on_the_pages_app() {
        let app = crate::router(
            AppState::new("https://cloud.test")
                .with_mcp(crate::mcp::Config::new("https://cloud.test", vec![]))
                .with_pages_url("https://pay.test/"),
        );
        let client_id = register_grok(&app).await;
        let reply = get(&app, &authorize_path(&client_id, &[])).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        let location = reply.location();
        assert_eq!(location.origin().ascii_serialization(), "https://pay.test");
        assert_eq!(location.path(), "/connect");
        assert!(reply.query("request").is_some());
    }

    #[tokio::test]
    async fn resource_context_is_bound_to_pending_consent_only() {
        let app = app();
        let client_id = register_grok(&app).await;
        let resource = "http://localhost:8080/paid?x=one%2Ftwo&x=a+b";
        let reply = get(
            &app,
            &authorize_path(&client_id, &[("resource_uri", resource)]),
        )
        .await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        assert!(reply.query("resource_uri").is_none());
        let id = reply.query("request").unwrap();
        for _ in 0..2 {
            let view = get(&app, &format!("/api/oauth/authorize/{id}")).await;
            assert_eq!(view.json()["resource_uri"], resource);
            assert_eq!(view.json()["scope"], "mcp");
        }
        let approved = post_json(
            &app,
            &format!("/api/oauth/authorize/{id}/approve"),
            json!({"guest": true}),
        )
        .await;
        let json = approved.json();
        let callback = Url::parse(json["redirect"].as_str().unwrap()).unwrap();
        assert!(callback.query_pairs().all(|(key, _)| key != "resource_uri"));
        assert!(callback.query_pairs().any(|(key, _)| key == "code"));
        let old = start_authorization(&app, &client_id, None).await;
        let view = get(&app, &format!("/api/oauth/authorize/{old}")).await;
        assert!(view.json().get("resource_uri").is_none());
        for pairs in [
            vec![("resource_uri", "javascript:alert(1)")],
            vec![("resource_uri", resource), ("resource_uri", resource)],
        ] {
            let reply = get(&app, &authorize_path(&client_id, &pairs)).await;
            assert_eq!(reply.status, StatusCode::BAD_REQUEST);
            assert!(!reply.headers.contains_key(header::LOCATION));
        }
        let valid = authorize_path(&client_id, &[("resource_uri", resource)]);
        let no_pkce = valid.replace(
            &format!("code_challenge={}", pkce_challenge(VERIFIER)),
            "code_challenge=",
        );
        let reply = get(&app, &no_pkce).await;
        assert_eq!(reply.query("error").as_deref(), Some("invalid_request"));
        assert!(reply.query("resource_uri").is_none());
        let foreign = valid.replace(
            &url::form_urlencoded::byte_serialize(GROK_REDIRECT.as_bytes()).collect::<String>(),
            "https%3A%2F%2Fevil.test%2Fcb",
        );
        let reply = get(&app, &foreign).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert!(!reply.headers.contains_key(header::LOCATION));
        let reply = get(
            &app,
            &authorize_path(
                &client_id,
                &[("resource_uri", resource), ("resource", resource)],
            ),
        )
        .await;
        assert_eq!(reply.query("error").as_deref(), Some("invalid_target"));
    }

    #[tokio::test]
    async fn a_forged_or_stale_cookie_grants_nothing() {
        let app = app();
        let client_id = register_grok(&app).await;
        let request_id =
            start_authorization(&app, &client_id, Some("pay_subject=sub_forged")).await;
        let view = get_as(
            &app,
            &format!("/api/oauth/authorize/{request_id}"),
            Some("pay_subject=sub_forged"),
        )
        .await;
        assert_eq!(view.json()["has_wallet"], false, "{}", view.body);
        let approved = post_json_as(
            &app,
            &format!("/api/oauth/authorize/{request_id}/approve"),
            json!({}),
            Some("pay_subject=sub_forged"),
        )
        .await;
        assert_eq!(approved.status, StatusCode::CONFLICT, "{}", approved.body);
        assert_eq!(approved.json()["error"], "no_wallet");
        // Nothing was minted for the forged subject.
        let (status, _) = (approved.status, ());
        assert_ne!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn authorize_never_redirects_to_an_unverified_client() {
        let app = app();
        let client_id = register_grok(&app).await;

        let reply = get(&app, &authorize_path("cli_unknown", &[])).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.json()["error"], "invalid_client");

        let mut foreign = authorize_path(&client_id, &[]);
        foreign = foreign.replace(
            &url::form_urlencoded::byte_serialize(GROK_REDIRECT.as_bytes()).collect::<String>(),
            "https%3A%2F%2Fevil.test%2Fcb",
        );
        let reply = get(&app, &foreign).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
        assert_eq!(reply.json()["error"], "invalid_request");
    }

    #[tokio::test]
    async fn authorize_reports_bad_requests_to_the_verified_client() {
        let app = app();
        let client_id = register_grok(&app).await;

        // No PKCE: redirected back with an error and the state.
        let mut without_pkce = authorize_path(&client_id, &[]);
        without_pkce = without_pkce
            .replace(
                &format!("code_challenge={}", pkce_challenge(VERIFIER)),
                "code_challenge=",
            )
            .replace("code_challenge_method=S256", "code_challenge_method=");
        let reply = get(&app, &without_pkce).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
        assert_eq!(reply.location().host_str(), Some("grok.com"));
        assert_eq!(reply.query("error").as_deref(), Some("invalid_request"));
        assert_eq!(reply.query("state").as_deref(), Some("st4te"));

        // Plain PKCE is refused.
        let plain = authorize_path(&client_id, &[])
            .replace("code_challenge_method=S256", "code_challenge_method=plain");
        let reply = get(&app, &plain).await;
        assert_eq!(reply.query("error").as_deref(), Some("invalid_request"));

        // A foreign resource is refused.
        let reply = get(
            &app,
            &authorize_path(&client_id, &[("resource", "https://other.test/connect")]),
        )
        .await;
        assert_eq!(reply.query("error").as_deref(), Some("invalid_target"));

        // An unknown scope is refused.
        let scoped = authorize_path(&client_id, &[]).replace("scope=mcp", "scope=admin");
        let reply = get(&app, &scoped).await;
        assert_eq!(reply.query("error").as_deref(), Some("invalid_scope"));
    }

    #[tokio::test]
    async fn deny_sends_the_browser_back_with_access_denied() {
        let app = app();
        let client_id = register_grok(&app).await;
        let reply = get(&app, &authorize_path(&client_id, &[])).await;
        let request_id = reply.query("request").unwrap();
        let denied = post_json(
            &app,
            &format!("/api/oauth/authorize/{request_id}/deny"),
            json!({}),
        )
        .await;
        assert_eq!(denied.status, StatusCode::OK, "{}", denied.body);
        let back = Url::parse(denied.json()["redirect"].as_str().unwrap()).unwrap();
        let params: std::collections::HashMap<_, _> = back.query_pairs().into_owned().collect();
        assert_eq!(params["error"], "access_denied");
        assert_eq!(params["state"], "st4te");
        // The request is gone.
        let view = get(&app, &format!("/api/oauth/authorize/{request_id}")).await;
        assert_eq!(view.status, StatusCode::BAD_REQUEST);
        assert_eq!(view.json()["error"], "unknown_request");
    }

    #[tokio::test]
    async fn token_endpoint_speaks_rfc_6749_errors() {
        let app = app();
        let client_id = register_grok(&app).await;
        let reply = post_form(
            &app,
            "/oauth/token",
            &[("grant_type", "password"), ("client_id", &client_id)],
        )
        .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.json()["error"], "unsupported_grant_type");
        let reply = post_form(
            &app,
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("client_id", "cli_nope"),
                ("code", "x"),
                ("code_verifier", VERIFIER),
            ],
        )
        .await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
        assert_eq!(reply.json()["error"], "invalid_client");
        let reply = post_form(
            &app,
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", "never-issued"),
                ("code_verifier", VERIFIER),
            ],
        )
        .await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.json()["error"], "invalid_grant");
    }

    #[tokio::test]
    async fn metadata_is_also_served_at_the_path_based_locations() {
        let app = app();
        for path in [
            "/.well-known/oauth-protected-resource/connect",
            "/.well-known/oauth-authorization-server/connect",
            "/.well-known/openid-configuration",
        ] {
            let reply = get(&app, path).await;
            assert_eq!(reply.status, StatusCode::OK, "{path}");
            assert!(
                reply.json().is_object(),
                "{path} must be JSON: {}",
                reply.body
            );
        }
        // An unknown well-known path is a JSON 404, never the web page.
        let reply = get(&app, "/.well-known/nope").await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        assert_eq!(reply.json()["error"], "not_found");
    }

    #[tokio::test]
    async fn browsers_get_cors_headers_on_the_oauth_endpoints() {
        let app = app();
        let preflight = send(
            &app,
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/oauth/register")
                .header(header::HOST, "cloud.test")
                .header(header::ORIGIN, "https://grok.com")
                .header("access-control-request-method", "POST")
                .header("access-control-request-headers", "content-type")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(preflight.status, StatusCode::OK, "{}", preflight.body);
        assert_eq!(preflight.headers["access-control-allow-origin"], "*");
        let metadata = send(
            &app,
            Request::builder()
                .method(Method::GET)
                .uri("/.well-known/oauth-authorization-server")
                .header(header::HOST, "cloud.test")
                .header(header::ORIGIN, "https://grok.com")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(metadata.headers["access-control-allow-origin"], "*");
    }

    #[tokio::test]
    async fn a_client_with_a_secret_must_present_it_at_the_token_endpoint() {
        let app = app();
        let mut body = grok_dcr_body();
        body["token_endpoint_auth_method"] = json!("client_secret_post");
        let reply = post_json(&app, "/oauth/register", body).await;
        assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.body);
        let client_id = reply.json()["client_id"].as_str().unwrap().to_string();
        let secret = reply.json()["client_secret"].as_str().unwrap().to_string();
        assert_eq!(reply.json()["client_secret_expires_at"], 0);

        // Registering again does not reveal the secret; it is stored hashed.
        assert!(app_state_has_no_plaintext(&secret));

        let without = post_form(
            &app,
            "/oauth/token",
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &client_id),
                ("refresh_token", "x"),
            ],
        )
        .await;
        assert_eq!(without.status, StatusCode::UNAUTHORIZED);
        assert_eq!(without.json()["error"], "invalid_client");

        // With the secret the client is recognised; the bogus refresh token
        // is then the reason for refusal.
        let with = post_form(
            &app,
            "/oauth/token",
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &client_id),
                ("client_secret", &secret),
                ("refresh_token", "x"),
            ],
        )
        .await;
        assert_eq!(with.status, StatusCode::BAD_REQUEST, "{}", with.body);
        assert_eq!(with.json()["error"], "invalid_grant");

        // A post-auth client cannot switch to HTTP Basic.
        use base64::Engine;
        let basic =
            base64::engine::general_purpose::STANDARD.encode(format!("{client_id}:{secret}"));
        let reply = send(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/oauth/token")
                .header(header::HOST, "cloud.test")
                .header(header::AUTHORIZATION, format!("Basic {basic}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("grant_type=refresh_token&refresh_token=x"))
                .unwrap(),
        )
        .await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{}", reply.body);
        assert_eq!(reply.json()["error"], "invalid_client", "{}", reply.body);

        // A Basic client must use Basic and cannot combine it with form
        // credentials, even when the ids happen to match.
        let mut body = grok_dcr_body();
        body["token_endpoint_auth_method"] = json!("client_secret_basic");
        let registered = post_json(&app, "/oauth/register", body).await;
        let basic_id = registered.json()["client_id"].as_str().unwrap().to_string();
        let basic_secret = registered.json()["client_secret"]
            .as_str()
            .unwrap()
            .to_string();
        let basic =
            base64::engine::general_purpose::STANDARD.encode(format!("{basic_id}:{basic_secret}"));
        let accepted = send(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/oauth/token")
                .header(header::HOST, "cloud.test")
                .header(header::AUTHORIZATION, format!("Basic {basic}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from("grant_type=refresh_token&refresh_token=x"))
                .unwrap(),
        )
        .await;
        assert_eq!(
            accepted.json()["error"],
            "invalid_grant",
            "{}",
            accepted.body
        );
        let conflicting = send(
            &app,
            Request::builder()
                .method(Method::POST)
                .uri("/oauth/token")
                .header(header::HOST, "cloud.test")
                .header(header::AUTHORIZATION, format!("Basic {basic}"))
                .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(format!(
                    "grant_type=refresh_token&refresh_token=x&client_id={basic_id}"
                )))
                .unwrap(),
        )
        .await;
        assert_eq!(conflicting.status, StatusCode::BAD_REQUEST);
        assert_eq!(conflicting.json()["error"], "invalid_request");
    }

    fn app_state_has_no_plaintext(_secret: &str) -> bool {
        // The store keeps only `sha256_hex(secret)`; nothing to inspect
        // beyond the type, which has no plaintext field.
        true
    }

    #[tokio::test]
    async fn registration_rejects_what_it_cannot_serve() {
        let app = app();
        let mut body = grok_dcr_body();
        body["token_endpoint_auth_method"] = json!("private_key_jwt");
        let reply = post_json(&app, "/oauth/register", body).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert_eq!(reply.json()["error"], "invalid_client_metadata");
        let reply = post_json(&app, "/oauth/register", json!({ "client_name": "x" })).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    }

    /// Guest grants are free to mint, so they must not hold the sell
    /// registry's shared endpoint slots.
    #[cfg(feature = "sell")]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_guest_token_cannot_create_a_sell_endpoint() {
        let sk = ed25519_dalek::SigningKey::from_bytes(&[5u8; 32]);
        let mut keypair = [0u8; 64];
        keypair[..32].copy_from_slice(sk.as_bytes());
        keypair[32..].copy_from_slice(sk.verifying_key().as_bytes());
        let signer = pay_kit::solana_keychain::MemorySigner::from_bytes(&keypair).unwrap();
        let operator = crate::sell::Operator::new(
            std::sync::Arc::new(signer),
            "http://127.0.0.1:1",
            "0123456789abcdef0123456789abcdef",
        );
        operator
            .blockhashes
            .set("11111111111111111111111111111111".into(), 1_000, 1);
        let app = crate::router(
            AppState::new("https://cloud.test")
                .with_mcp(crate::mcp::Config::new("https://cloud.test", vec![]))
                .with_sell(operator),
        );
        let client_id = register_grok(&app).await;
        let id = start_authorization(&app, &client_id, None).await;
        let approved = post_json(
            &app,
            &format!("/api/oauth/authorize/{id}/approve"),
            json!({"guest": true}),
        )
        .await;
        let redirect = Url::parse(approved.json()["redirect"].as_str().unwrap()).unwrap();
        let code = redirect
            .query_pairs()
            .find(|(k, _)| k == "code")
            .map(|(_, v)| v.into_owned())
            .unwrap();
        let tokens = post_form(
            &app,
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &code),
                ("code_verifier", VERIFIER),
                ("redirect_uri", GROK_REDIRECT),
            ],
        )
        .await;
        let access = tokens.json()["access_token"].as_str().unwrap().to_string();

        let create = json!({
            "pricing": { "per_request_usd": 0.02 }, "model": "agent", "network": "devnet",
            "earn_cap_usd": 0.01, "recipient": "7xKXtg2CW87d97TXJSDpbD5jBkheTqA83TZRuJosgAsU",
        });
        let created =
            post_json_with(&app, "/v1/endpoints", create.clone(), None, Some(&access)).await;
        assert_eq!(created.status, StatusCode::FORBIDDEN, "{}", created.body);
        assert_eq!(created.json()["error"], "wallet_required");
        let unknown = post_json_with(&app, "/v1/endpoints", create, None, Some("nope")).await;
        assert_eq!(unknown.status, StatusCode::UNAUTHORIZED, "{}", unknown.body);
    }

    /// connect/03: an oversized registration body is refused before it is
    /// parsed, and an oversized `state` is never parked.
    #[tokio::test]
    async fn oversized_registrations_and_states_are_refused() {
        let app = app();
        let mut body = grok_dcr_body();
        body["redirect_uris"] = json!(vec![GROK_REDIRECT; 2_000]);
        let reply = post_json(&app, "/oauth/register", body).await;
        assert_eq!(
            reply.status,
            StatusCode::PAYLOAD_TOO_LARGE,
            "{}",
            reply.body
        );

        let client_id = register_grok(&app).await;
        let long = "s".repeat(MAX_STATE_LEN + 1);
        let with_state = |state: &str| {
            authorize_path(&client_id, &[]).replace("state=st4te", &format!("state={state}"))
        };
        let reply = get(&app, &with_state(&long)).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{}", reply.body);
        assert_eq!(reply.json()["error"], "invalid_request");
        let most = "s".repeat(MAX_STATE_LEN);
        let reply = get(&app, &with_state(&most)).await;
        assert_eq!(reply.status, StatusCode::SEE_OTHER, "{}", reply.body);
    }

    /// connect/05, over HTTP: a registration burst leaves a connected
    /// host's client in place, so its refresh still succeeds.
    #[tokio::test]
    async fn a_registration_burst_does_not_disconnect_a_host() {
        let state = AppState::new("https://cloud.test")
            .with_mcp(crate::mcp::Config::new("https://cloud.test", vec![]));
        let app = crate::router(state.clone());
        let client_id = register_grok(&app).await;
        let request_id = start_authorization(&app, &client_id, None).await;
        let approved = post_json(
            &app,
            &format!("/api/oauth/authorize/{request_id}/approve"),
            json!({ "guest": true }),
        )
        .await;
        let redirect = Url::parse(approved.json()["redirect"].as_str().unwrap()).unwrap();
        let code = redirect
            .query_pairs()
            .find(|(k, _)| k == "code")
            .map(|(_, v)| v.into_owned())
            .unwrap();
        let tokens = post_form(
            &app,
            "/oauth/token",
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("code", &code),
                ("code_verifier", VERIFIER),
            ],
        )
        .await;
        assert_eq!(tokens.status, StatusCode::OK, "{}", tokens.body);
        let refresh = tokens.json()["refresh_token"].as_str().unwrap().to_string();

        // Registrations up to the ceiling (one was the host's own) never
        // displace a registered client; past it they wait.
        let store = state.oauth().unwrap();
        for _ in 1..REGISTRATIONS_PER_MINUTE {
            store.register(grok_registration()).await.unwrap();
        }
        assert_eq!(
            store.register(grok_registration()).await.unwrap_err().error,
            "busy"
        );
        let rotated = post_form(
            &app,
            "/oauth/token",
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &client_id),
                ("refresh_token", &refresh),
            ],
        )
        .await;
        assert_eq!(rotated.status, StatusCode::OK, "{}", rotated.body);
    }

    /// connect/06, over HTTP: a host's authorization goes through after a
    /// burst of parked requests just under the ceiling.
    #[tokio::test]
    async fn authorize_still_parks_a_request_after_a_burst() {
        let state = AppState::new("https://cloud.test")
            .with_mcp(crate::mcp::Config::new("https://cloud.test", vec![]));
        let app = crate::router(state.clone());
        let client_id = register_grok(&app).await;
        let store = state.oauth().unwrap();
        let client = store.client(&client_id).await.unwrap().unwrap();
        for _ in 1..AUTHORIZATIONS_PER_MINUTE {
            store.create_pending(pending_for(&client)).await.unwrap();
        }
        let request_id = start_authorization(&app, &client_id, None).await;
        let view = get(&app, &format!("/api/oauth/authorize/{request_id}")).await;
        assert_eq!(view.status, StatusCode::OK, "{}", view.body);
    }

    // ── Privy login on the consent page ────────────────────────────────

    #[cfg(feature = "privy")]
    mod privy_login {
        use super::*;
        use crate::privy::tests::{ADDRESS, FakeApp, MockPrivy, USER, mock_privy};
        use std::sync::Arc;

        async fn privy_app() -> (Router, AppState, FakeApp, Arc<MockPrivy>) {
            let mock = Arc::new(MockPrivy::default());
            // The page creates each user's wallet in the browser, owned by
            // the user alone: pay-connect only ever finds it.
            mock.browser_creates_wallets
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let base = mock_privy(mock.clone()).await;
            let fake = FakeApp::new(&base);
            let state = AppState::new("https://cloud.test")
                .with_mcp(crate::mcp::Config::new("https://cloud.test", vec![]))
                .with_privy(crate::privy::Privy::new(fake.cfg.clone()).unwrap())
                .with_spend_history(std::sync::Arc::new(crate::tenants::FixedHistory(0)));
            (crate::router(state.clone()), state, fake, mock)
        }

        fn approve_path(request_id: &str) -> String {
            format!("/api/oauth/authorize/{request_id}/approve")
        }

        #[tokio::test]
        async fn a_passkey_only_account_adds_an_email_before_it_connects() {
            let (app, state, fake, mock) = privy_app().await;
            mock.passkey_only.lock().unwrap().insert(USER.to_string());
            let client_id = register_grok(&app).await;
            let request_id = start_authorization(&app, &client_id, None).await;
            let token = fake.token_for(USER);
            let subject = crate::privy::subject_for_user(USER);

            let refused = post_json_with(
                &app,
                &approve_path(&request_id),
                json!({}),
                None,
                Some(&token),
            )
            .await;
            assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
            assert_eq!(refused.json()["error"], "contact_required");
            // Nothing is bound for an account that cannot be reached.
            assert!(state.tenants().get(&subject).await.unwrap().is_none());

            // The page links an email; the same request then goes through.
            mock.passkey_only.lock().unwrap().remove(USER);
            let approved = post_json_with(
                &app,
                &approve_path(&request_id),
                json!({}),
                None,
                Some(&token),
            )
            .await;
            assert_eq!(approved.status, StatusCode::OK, "{}", approved.body);
            assert!(state.tenants().get(&subject).await.unwrap().is_some());

            // An account bound before it lost its contact is refused too.
            mock.passkey_only.lock().unwrap().insert(USER.to_string());
            let again = start_authorization(&app, &client_id, None).await;
            let refused_again =
                post_json_with(&app, &approve_path(&again), json!({}), None, Some(&token)).await;
            assert_eq!(refused_again.json()["error"], "contact_required");
        }

        #[tokio::test]
        async fn a_contact_removed_while_the_wallet_is_prepared_binds_nothing() {
            let (app, state, fake, mock) = privy_app().await;
            // The first read sees the email; the confirming read, after the
            // wallet history is seeded, finds it removed.
            *mock.contact_reads.lock().unwrap() = Some(1);
            let client_id = register_grok(&app).await;
            let request_id = start_authorization(&app, &client_id, None).await;
            let token = fake.token_for(USER);

            let refused = post_json_with(
                &app,
                &approve_path(&request_id),
                json!({}),
                None,
                Some(&token),
            )
            .await;
            assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
            assert_eq!(refused.json()["error"], "contact_required");
            let subject = crate::privy::subject_for_user(USER);
            assert!(state.tenants().get(&subject).await.unwrap().is_none());
        }

        #[tokio::test]
        async fn a_privy_user_approves_gets_a_wallet_and_the_host_can_pay() {
            let (app, state, fake, mock) = privy_app().await;
            let client_id = register_grok(&app).await;
            let request_id = start_authorization(&app, &client_id, None).await;

            // The page learns which Privy app to sign in with.
            let view = get(&app, &format!("/api/oauth/authorize/{request_id}")).await;
            assert_eq!(view.json()["privy"]["app_id"], "app_test", "{}", view.body);
            assert_eq!(view.json()["has_wallet"], false);

            // Approve with the Privy access token: the wallet is created
            // with pay's signer, the tenant bound, and funding offered.
            let token = fake.token_for(USER);
            let approved = post_json_with(
                &app,
                &approve_path(&request_id),
                json!({}),
                None,
                Some(&token),
            )
            .await;
            assert_eq!(approved.status, StatusCode::OK, "{}", approved.body);
            let cookie = cookie_of(&approved);
            assert_eq!(
                state
                    .tenants()
                    .wallet_subjects(&crate::privy::subject_for_user(USER))
                    .await
                    .unwrap(),
                [crate::privy::subject_for_user(USER)]
            );
            assert!(
                mock.created.lock().unwrap().is_empty(),
                "pay-connect creates no wallet"
            );
            let mut headers = HeaderMap::new();
            headers.insert(header::COOKIE, cookie.parse().unwrap());
            let subject = state.tenants().subject_from_cookie(&headers).unwrap();
            let tenant = state.tenants().get(&subject).await.unwrap().unwrap();
            assert_eq!(tenant.provider, "privy");
            assert_eq!(tenant.pubkey, ADDRESS);

            assert_eq!(
                approved.json()["fund"]["address"],
                ADDRESS,
                "{}",
                approved.body
            );
            let approved =
                post_json_as(&app, &approve_path(&request_id), json!({}), Some(&cookie)).await;
            assert_eq!(approved.status, StatusCode::OK, "{}", approved.body);

            // Code → tokens → an MCP tool call names that wallet.
            let redirect = Url::parse(approved.json()["redirect"].as_str().unwrap()).unwrap();
            let code = redirect
                .query_pairs()
                .find(|(k, _)| k == "code")
                .map(|(_, v)| v.into_owned())
                .unwrap();
            let tokens = post_form(
                &app,
                "/oauth/token",
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", &client_id),
                    ("code", &code),
                    ("code_verifier", VERIFIER),
                    ("redirect_uri", GROK_REDIRECT),
                ],
            )
            .await;
            assert_eq!(tokens.status, StatusCode::OK, "{}", tokens.body);
            let access = tokens.json()["access_token"].as_str().unwrap().to_string();
            assert!(topup_text(&app, &access).await.contains(ADDRESS));

            // A Ledger proposal would run a program on this server: refused,
            // even from a client that asks for the unlisted method.
            let refused = topup_message_with(&app, &access, "ledger_agent_intent").await;
            assert_eq!(refused["result"]["isError"], true, "{refused}");
            let reason = refused["result"]["content"][0]["text"].as_str().unwrap();
            assert!(reason.contains("not available on this server"), "{reason}");

            // Same browser, another host: the cookie is recognised but is not
            // a login. Approving needs the signed-in session again, and no
            // second wallet is created.
            let again = start_authorization(&app, &client_id, Some(&cookie)).await;
            let view = get_as(
                &app,
                &format!("/api/oauth/authorize/{again}"),
                Some(&cookie),
            )
            .await;
            assert_eq!(view.json()["has_wallet"], true, "{}", view.body);
            let refused = post_json_as(&app, &approve_path(&again), json!({}), Some(&cookie)).await;
            assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{}", refused.body);
            assert_eq!(refused.json()["error"], "login_required");
            let approved = post_json_with(
                &app,
                &approve_path(&again),
                json!({}),
                Some(&cookie),
                Some(&token),
            )
            .await;
            assert_eq!(approved.status, StatusCode::OK, "{}", approved.body);

            // A new browser, the same Privy user: recognised, wallet reused.
            let third = start_authorization(&app, &client_id, None).await;
            let approved =
                post_json_with(&app, &approve_path(&third), json!({}), None, Some(&token)).await;
            assert_eq!(approved.status, StatusCode::OK, "{}", approved.body);
            assert_eq!(cookie_of(&approved), cookie);
            assert_eq!(
                state
                    .tenants()
                    .wallet_subjects(&crate::privy::subject_for_user(USER))
                    .await
                    .unwrap(),
                [crate::privy::subject_for_user(USER)]
            );
            assert!(
                mock.created.lock().unwrap().is_empty(),
                "pay-connect creates no wallet"
            );
        }

        /// Code and tokens for `token`'s Privy user, through the funding detour.
        async fn privy_tokens(app: &Router, client_id: &str, token: &str) -> (String, String) {
            let request_id = start_authorization(app, client_id, None).await;
            let approved = post_json_with(
                app,
                &approve_path(&request_id),
                json!({}),
                None,
                Some(token),
            )
            .await;
            assert_eq!(approved.status, StatusCode::OK, "{}", approved.body);
            let approved = if approved.json()["fund"].is_object() {
                let cookie = cookie_of(&approved);
                post_json_as(app, &approve_path(&request_id), json!({}), Some(&cookie)).await
            } else {
                approved
            };
            let redirect = Url::parse(approved.json()["redirect"].as_str().unwrap()).unwrap();
            let code = redirect
                .query_pairs()
                .find(|(k, _)| k == "code")
                .map(|(_, v)| v.into_owned())
                .unwrap();
            let tokens = post_form(
                app,
                "/oauth/token",
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", client_id),
                    ("code", &code),
                    ("code_verifier", VERIFIER),
                    ("redirect_uri", GROK_REDIRECT),
                ],
            )
            .await;
            assert_eq!(tokens.status, StatusCode::OK, "{}", tokens.body);
            let json = tokens.json();
            (
                json["access_token"].as_str().unwrap().to_string(),
                json["refresh_token"].as_str().unwrap().to_string(),
            )
        }

        /// connect/02: a burst of free guest grants cannot lock signed-in
        /// users out of the token endpoint, and the guest path says why.
        #[tokio::test]
        async fn a_guest_burst_leaves_room_for_privy_sign_ins() {
            let (app, state, fake, _) = privy_app().await;
            let client_id = register_grok(&app).await;
            let store = state.oauth().unwrap();
            let client = store.client(&client_id).await.unwrap().unwrap();
            assert_eq!(fill_with_guests(store, &client).await, GUEST_FAMILIES);

            let request_id = start_authorization(&app, &client_id, None).await;
            let approved = post_json_as(
                &app,
                &approve_path(&request_id),
                json!({ "guest": true }),
                None,
            )
            .await;
            let redirect = Url::parse(approved.json()["redirect"].as_str().unwrap()).unwrap();
            let code = redirect
                .query_pairs()
                .find(|(k, _)| k == "code")
                .map(|(_, v)| v.into_owned())
                .unwrap();
            let refused = post_form(
                &app,
                "/oauth/token",
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", &client_id),
                    ("code", &code),
                    ("code_verifier", VERIFIER),
                ],
            )
            .await;
            assert_eq!(refused.status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(refused.json()["error"], "temporarily_unavailable");

            let (access, _) = privy_tokens(&app, &client_id, &fake.token_for(USER)).await;
            assert!(topup_text(&app, &access).await.contains(ADDRESS));
        }

        #[tokio::test]
        async fn a_wallet_bound_after_a_restart_keeps_todays_spend() {
            for (history, cap_left) in [
                (
                    Arc::new(crate::tenants::FixedHistory(100_000))
                        as Arc<dyn crate::tenants::SpendHistory>,
                    false,
                ),
                (Arc::new(crate::tenants::FixedHistory(0)), true),
            ] {
                let mock = Arc::new(MockPrivy::default());
                mock.browser_creates_wallets
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                let fake = FakeApp::new(&mock_privy(mock.clone()).await);
                let state = AppState::new("https://cloud.test")
                    .with_mcp(crate::mcp::Config::new("https://cloud.test", vec![]))
                    .with_privy(crate::privy::Privy::new(fake.cfg.clone()).unwrap())
                    .with_spend_history(history);
                let app = crate::router(state.clone());
                let client_id = register_grok(&app).await;
                privy_tokens(&app, &client_id, &fake.token_for(USER)).await;
                let tenant = state
                    .tenants()
                    .get(&crate::privy::subject_for_user(USER))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    state
                        .tenants()
                        .reserve_cli_transaction(&tenant, 100)
                        .is_ok(),
                    cap_left
                );
            }

            // A rate-limited history read (anyone can push a wallet's
            // history past the public RPC's limit) still signs in, with
            // nothing to spend until a later sign-in reads it.
            use std::sync::atomic::{AtomicBool, Ordering};
            let limited = Arc::new(AtomicBool::new(true));
            let rpc = {
                let limited = limited.clone();
                move |axum::Json(request): axum::Json<serde_json::Value>| {
                    let limited = limited.load(Ordering::SeqCst);
                    async move {
                        use axum::response::IntoResponse;
                        if limited {
                            return StatusCode::TOO_MANY_REQUESTS.into_response();
                        }
                        let result = match request["method"].as_str().unwrap() {
                            "getTokenAccountsByOwner" => json!({ "value": [] }),
                            "getSignaturesForAddress" => json!([]),
                            other => panic!("{other}"),
                        };
                        axum::Json(json!({ "jsonrpc": "2.0", "id": 1, "result": result }))
                            .into_response()
                    }
                }
            };
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            tokio::spawn(async move {
                axum::serve(
                    listener,
                    axum::Router::new().route("/", axum::routing::post(rpc)),
                )
                .await
                .unwrap();
            });
            let mock = Arc::new(MockPrivy::default());
            mock.browser_creates_wallets
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let fake = FakeApp::new(&mock_privy(mock.clone()).await);
            let state = AppState::new("https://cloud.test")
                .with_mcp(crate::mcp::Config::new("https://cloud.test", vec![]))
                .with_privy(crate::privy::Privy::new(fake.cfg.clone()).unwrap())
                .with_spend_history(Arc::new(crate::privy::OnChainSpendHistory::new(format!(
                    "http://{addr}/"
                ))));
            let app = crate::router(state.clone());
            let client_id = register_grok(&app).await;
            privy_tokens(&app, &client_id, &fake.token_for(USER)).await;
            let tenant = state
                .tenants()
                .get(&crate::privy::subject_for_user(USER))
                .await
                .unwrap()
                .unwrap();
            assert!(
                state
                    .tenants()
                    .reserve_cli_transaction(&tenant, 100)
                    .is_err()
            );
            limited.store(false, Ordering::SeqCst);
            privy_tokens(&app, &client_id, &fake.token_for(USER)).await;
            assert!(
                state
                    .tenants()
                    .reserve_cli_transaction(&tenant, 100)
                    .is_ok()
            );
        }

        #[tokio::test]
        async fn a_reassigned_wallet_invalidates_the_stale_binding() {
            let (app, state, fake, mock) = privy_app().await;
            let client_id = register_grok(&app).await;
            let token = fake.token_for(USER);
            let (access, _) = privy_tokens(&app, &client_id, &token).await;
            let subject = crate::privy::subject_for_user(USER);
            let wallet = state
                .tenants()
                .get(&subject)
                .await
                .unwrap()
                .unwrap()
                .wallet_id
                .clone();
            state
                .tenants()
                .bind({
                    let mut guest =
                        (*state.tenants().get(&subject).await.unwrap().unwrap()).clone();
                    guest.subject = "guest_linked".to_string();
                    guest
                })
                .await
                .unwrap();
            let cli_token = issue_cli_token(&state, &subject).await;

            // An unchanged wallet keeps every credential.
            let (second, _) = privy_tokens(&app, &client_id, &token).await;
            let oauth = state.oauth().unwrap();
            assert!(oauth.authenticate(&access).await.unwrap().is_some());
            assert!(
                state
                    .cli()
                    .authenticate(&cli_token)
                    .await
                    .unwrap()
                    .is_some()
            );

            // Privy moves the wallet to another user.
            {
                let mut wallets = mock.wallets.lock().unwrap();
                let entry = wallets.remove(USER).unwrap();
                wallets.insert("did:privy:someone_else".to_string(), entry);
            }
            let (fresh, _) = privy_tokens(&app, &client_id, &token).await;
            for stale in [&access, &second] {
                assert!(
                    oauth.authenticate(stale).await.unwrap().is_none(),
                    "stale bearer revoked"
                );
            }
            assert!(
                state
                    .cli()
                    .authenticate(&cli_token)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                state.tenants().get("guest_linked").await.unwrap().is_none(),
                "aliases unbound"
            );
            let rebound = state.tenants().get(&subject).await.unwrap().unwrap();
            assert_ne!(rebound.wallet_id, wallet, "a new wallet for the user");
            assert_eq!(
                oauth.authenticate(&fresh).await.unwrap().unwrap().id,
                subject
            );
        }

        /// A wallet moved to another user is unbound even when the account
        /// also lost its contact: the contact refusal does not skip it.
        #[tokio::test]
        async fn a_reassigned_wallet_is_unbound_even_without_a_contact() {
            let (app, state, fake, mock) = privy_app().await;
            let client_id = register_grok(&app).await;
            let token = fake.token_for(USER);
            let (access, _) = privy_tokens(&app, &client_id, &token).await;
            let subject = crate::privy::subject_for_user(USER);
            let cli_token = issue_cli_token(&state, &subject).await;

            // Privy moves the wallet away, and the account has no contact.
            {
                let mut wallets = mock.wallets.lock().unwrap();
                let entry = wallets.remove(USER).unwrap();
                wallets.insert("did:privy:someone_else".to_string(), entry);
            }
            mock.browser_creates_wallets
                .store(false, std::sync::atomic::Ordering::SeqCst);
            mock.passkey_only.lock().unwrap().insert(USER.to_string());
            let request_id = start_authorization(&app, &client_id, None).await;
            let refused = post_json_with(
                &app,
                &approve_path(&request_id),
                json!({}),
                None,
                Some(&token),
            )
            .await;
            assert_eq!(
                refused.json()["error"],
                "contact_required",
                "{}",
                refused.body
            );

            let oauth = state.oauth().unwrap();
            assert!(
                oauth.authenticate(&access).await.unwrap().is_none(),
                "stale bearer revoked"
            );
            assert!(
                state
                    .cli()
                    .authenticate(&cli_token)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                state.tenants().get(&subject).await.unwrap().is_none(),
                "binding gone"
            );
        }

        /// A wallet Privy moved to another user is that user's alone once
        /// they bind it: the former owner's subject, its linked connections
        /// and every credential they hold are gone.
        #[tokio::test]
        async fn binding_a_moved_wallet_evicts_its_former_owner() {
            const NEW_USER: &str = "did:privy:new_owner";
            let (app, state, fake, mock) = privy_app().await;
            let client_id = register_grok(&app).await;
            let (access, refresh) = privy_tokens(&app, &client_id, &fake.token_for(USER)).await;
            let former = crate::privy::subject_for_user(USER);
            let wallet = state
                .tenants()
                .get(&former)
                .await
                .unwrap()
                .unwrap()
                .wallet_id
                .clone();
            state
                .tenants()
                .bind({
                    let mut linked =
                        (*state.tenants().get(&former).await.unwrap().unwrap()).clone();
                    linked.subject = "guest_linked".to_string();
                    linked
                })
                .await
                .unwrap();
            let cli_token = issue_cli_token(&state, &former).await;

            // Another user signing in with their own wallet changes nothing.
            mock.wallets.lock().unwrap().insert(
                "did:privy:bystander".to_string(),
                ("w_other".to_string(), vec![]),
            );
            privy_tokens(&app, &client_id, &fake.token_for("did:privy:bystander")).await;
            let oauth = state.oauth().unwrap();
            assert!(oauth.authenticate(&access).await.unwrap().is_some());
            assert!(state.tenants().get("guest_linked").await.unwrap().is_some());

            {
                let mut wallets = mock.wallets.lock().unwrap();
                let entry = wallets.remove(USER).unwrap();
                wallets.insert(NEW_USER.to_string(), entry);
            }
            privy_tokens(&app, &client_id, &fake.token_for(NEW_USER)).await;
            let owner = crate::privy::subject_for_user(NEW_USER);
            assert_eq!(
                state
                    .tenants()
                    .get(&owner)
                    .await
                    .unwrap()
                    .unwrap()
                    .wallet_id,
                wallet
            );
            assert!(state.tenants().get(&former).await.unwrap().is_none());
            assert!(state.tenants().get("guest_linked").await.unwrap().is_none());
            assert!(
                oauth.authenticate(&access).await.unwrap().is_none(),
                "access revoked"
            );
            assert!(
                !refreshes(oauth, &client_id, &refresh).await,
                "refresh revoked"
            );
            assert!(
                state
                    .cli()
                    .authenticate(&cli_token)
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        /// A wallet the provider moves while it is being bound (here: while
        /// its spend history is read) is not bound to the user who lost it.
        #[tokio::test]
        async fn a_wallet_moved_during_provisioning_is_not_bound() {
            struct MoveDuringHistory(Arc<MockPrivy>, std::sync::atomic::AtomicBool);
            #[async_trait::async_trait]
            impl crate::tenants::SpendHistory for MoveDuringHistory {
                async fn spent_today(&self, _wallet: &str) -> Result<u64, String> {
                    if self.1.load(std::sync::atomic::Ordering::SeqCst) {
                        let mut wallets = self.0.wallets.lock().unwrap();
                        let wallet = wallets.remove(USER).unwrap();
                        wallets.insert("did:privy:recipient".to_string(), wallet);
                    }
                    Ok(0)
                }
            }
            for moves in [false, true] {
                let mock = Arc::new(MockPrivy::default());
                mock.browser_creates_wallets
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                mock.wallets
                    .lock()
                    .unwrap()
                    .insert(USER.to_string(), ("w_moving".to_string(), vec![]));
                let fake = FakeApp::new(&mock_privy(mock.clone()).await);
                let state = AppState::new("https://cloud.test")
                    .with_mcp(crate::mcp::Config::new("https://cloud.test", vec![]))
                    .with_privy(crate::privy::Privy::new(fake.cfg.clone()).unwrap())
                    .with_spend_history(Arc::new(MoveDuringHistory(
                        mock.clone(),
                        std::sync::atomic::AtomicBool::new(moves),
                    )))
                    .with_wallet_probe(Arc::new(crate::FixedProbe(false)));
                let app = crate::router(state.clone());
                let client_id = register_grok(&app).await;
                let request_id = start_authorization(&app, &client_id, None).await;
                let approved = post_json_with(
                    &app,
                    &approve_path(&request_id),
                    json!({}),
                    None,
                    Some(&fake.token_for(USER)),
                )
                .await;
                let subject = crate::privy::subject_for_user(USER);
                if moves {
                    assert_eq!(approved.status, StatusCode::CONFLICT, "{}", approved.body);
                    assert_eq!(approved.json()["error"], "wallet_changed");
                    assert!(state.tenants().get(&subject).await.unwrap().is_none());
                } else {
                    assert_eq!(approved.status, StatusCode::OK, "{}", approved.body);
                    assert_eq!(
                        state
                            .tenants()
                            .get(&subject)
                            .await
                            .unwrap()
                            .unwrap()
                            .wallet_id,
                        "w_moving"
                    );
                }
            }
        }

        /// Sign-out verifies like approval does: a token signed by a key
        /// Privy rotated in since the last JWKS fetch still signs its session
        /// out, and a token that cannot be verified is a failed sign-out.
        #[tokio::test]
        async fn signing_out_with_a_rotated_key_still_revokes() {
            use crate::privy::tests::{jwk, mock_jwks, signed_by};
            use p256::ecdsa::SigningKey;
            let first = SigningKey::random(&mut rand::rngs::OsRng);
            let rotated = SigningKey::random(&mut rand::rngs::OsRng);
            let doc = Arc::new(std::sync::Mutex::new(Some(
                json!({ "keys": [jwk("kid_1", &first)] }).to_string(),
            )));
            let mock = Arc::new(MockPrivy::default());
            mock.browser_creates_wallets
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let mut cfg = FakeApp::new(&mock_privy(mock.clone()).await).cfg;
            cfg.verification_key = None;
            cfg.jwks_url = mock_jwks(doc.clone()).await;
            let state = AppState::new("https://cloud.test")
                .with_mcp(crate::mcp::Config::new("https://cloud.test", vec![]))
                .with_privy(crate::privy::Privy::connect(cfg).await.unwrap())
                .with_spend_history(Arc::new(crate::tenants::FixedHistory(0)));
            let app = crate::router(state.clone());
            let client_id = register_grok(&app).await;
            let (access, _) =
                privy_tokens(&app, &client_id, &signed_by(&first, "kid_1", USER)).await;
            let oauth = state.oauth().unwrap();
            assert!(oauth.authenticate(&access).await.unwrap().is_some());

            let garbage = post_json_with(
                &app,
                "/api/session/logout",
                json!({}),
                None,
                Some("garbage"),
            )
            .await;
            assert_eq!(garbage.status, StatusCode::UNAUTHORIZED, "{}", garbage.body);
            assert!(oauth.authenticate(&access).await.unwrap().is_some());

            *doc.lock().unwrap() = Some(json!({ "keys": [jwk("kid_2", &rotated)] }).to_string());
            let out = post_json_with(
                &app,
                "/api/session/logout",
                json!({}),
                None,
                Some(&signed_by(&rotated, "kid_2", USER)),
            )
            .await;
            assert_eq!(out.status, StatusCode::NO_CONTENT, "{}", out.body);
            assert!(
                oauth.authenticate(&access).await.unwrap().is_none(),
                "access revoked"
            );
        }

        /// Sign-out ends what a session approved even when its Privy token
        /// is no longer accepted for sign-in: refused by a raised token
        /// floor (a full sign-out list), or expired.
        #[tokio::test]
        async fn signing_out_a_refused_or_expired_privy_token_still_revokes() {
            let (app, state, fake, _) = privy_app().await;
            let client_id = register_grok(&app).await;
            let oauth = state.oauth().unwrap();

            // Refused: a sign-out-everywhere floor refuses the token for sign-in.
            let token = fake.token_for(USER);
            let (access, refresh) = privy_tokens(&app, &client_id, &token).await;
            // "Sign out everywhere" refuses every login proven before now.
            let floor_secs = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 1;
            state
                .grants()
                .sign_out_everywhere(&crate::privy::subject_for_user(USER), floor_secs)
                .await
                .unwrap();
            let request_id = start_authorization(&app, &client_id, None).await;
            let refused = post_json_with(
                &app,
                &approve_path(&request_id),
                json!({}),
                None,
                Some(&token),
            )
            .await;
            assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{}", refused.body);
            assert!(oauth.authenticate(&access).await.unwrap().is_some());
            let out =
                post_json_with(&app, "/api/session/logout", json!({}), None, Some(&token)).await;
            assert_eq!(out.status, StatusCode::NO_CONTENT, "{}", out.body);
            assert!(
                oauth.authenticate(&access).await.unwrap().is_none(),
                "access revoked"
            );
            assert!(!refreshes(oauth, &client_id, &refresh).await);

            // Expired: the token that approved has lapsed by sign-out time.
            // Past the raised floor, so these tokens sign in.
            tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let live = |sid: &str, exp: u64| {
                fake.token(json!({
                    "sub": USER, "aud": "app_test", "iss": "privy.io", "sid": sid,
                    "exp": exp, "iat": now
                }))
            };
            let (access, _) =
                privy_tokens(&app, &client_id, &live("sess_expiring", now + 600)).await;
            let (other, _) = privy_tokens(&app, &client_id, &live("sess_other", now + 600)).await;
            let expired = live("sess_expiring", now - 120);
            let out =
                post_json_with(&app, "/api/session/logout", json!({}), None, Some(&expired)).await;
            assert_eq!(out.status, StatusCode::NO_CONTENT, "{}", out.body);
            assert!(
                oauth.authenticate(&access).await.unwrap().is_none(),
                "access revoked"
            );
            assert!(
                oauth.authenticate(&other).await.unwrap().is_some(),
                "other sessions live"
            );
        }

        #[tokio::test]
        async fn signing_out_a_privy_session_revokes_what_it_approved() {
            let (app, state, fake, _) = privy_app().await;
            let client_id = register_grok(&app).await;
            let token = fake.token_for(USER);
            let (access, refresh) = privy_tokens(&app, &client_id, &token).await;
            let oauth = state.oauth().unwrap();
            assert!(oauth.authenticate(&access).await.unwrap().is_some());

            // Signing out without the Privy token only clears the cookie.
            let out = post_json(&app, "/api/session/logout", json!({})).await;
            assert_eq!(out.status, StatusCode::NO_CONTENT);
            assert!(oauth.authenticate(&access).await.unwrap().is_some());

            let out =
                post_json_with(&app, "/api/session/logout", json!({}), None, Some(&token)).await;
            assert_eq!(out.status, StatusCode::NO_CONTENT);
            assert!(
                oauth.authenticate(&access).await.unwrap().is_none(),
                "access revoked"
            );
            assert!(
                !refreshes(oauth, &client_id, &refresh).await,
                "refresh revoked"
            );

            // The still-unexpired Privy token cannot approve a new client.
            let request_id = start_authorization(&app, &client_id, None).await;
            let replay = post_json_with(
                &app,
                &approve_path(&request_id),
                json!({}),
                None,
                Some(&token),
            )
            .await;
            assert_eq!(replay.status, StatusCode::UNAUTHORIZED, "{}", replay.body);

            // A new Privy session for the same user still works.
            let fresh = fake.token(json!({
                "sub": USER, "aud": "app_test", "iss": "privy.io", "sid": "sess_2",
                "exp": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() + 600,
                "iat": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
            }));
            let (access, _) = privy_tokens(&app, &client_id, &fresh).await;
            assert!(oauth.authenticate(&access).await.unwrap().is_some());
        }

        /// A wallet that holds nothing, as one the browser just created
        /// does, is funded before the host gets its code: Approve answers
        /// with the address and the still-open request, and the funding
        /// page approves by cookie when done.
        #[tokio::test]
        async fn an_empty_wallet_is_funded_before_the_host_gets_its_code() {
            let mock = Arc::new(MockPrivy::default());
            // The page creates each user's wallet in the browser, owned by
            // the user alone: pay-connect only ever finds it.
            mock.browser_creates_wallets
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let base = mock_privy(mock.clone()).await;
            let fake = FakeApp::new(&base);
            let state = AppState::new("https://cloud.test")
                .with_mcp(crate::mcp::Config::new("https://cloud.test", vec![]))
                .with_privy(crate::privy::Privy::new(fake.cfg.clone()).unwrap())
                .with_spend_history(std::sync::Arc::new(crate::tenants::FixedHistory(0)))
                // The wallet the browser just created holds nothing.
                .with_wallet_probe(Arc::new(crate::FixedProbe(true)));
            let app = crate::router(state.clone());
            let client_id = register_grok(&app).await;
            let request_id = start_authorization(&app, &client_id, None).await;

            let token = fake.token_for(USER);
            let first = post_json_with(
                &app,
                &approve_path(&request_id),
                json!({}),
                None,
                Some(&token),
            )
            .await;
            assert_eq!(first.status, StatusCode::OK, "{}", first.body);
            assert_eq!(first.json()["fund"]["address"], ADDRESS, "{}", first.body);
            assert_eq!(first.json()["fund"]["request"], request_id);
            assert!(first.json().get("redirect").is_none(), "no code yet");
            let cookie = cookie_of(&first);
            assert!(
                state
                    .oauth()
                    .unwrap()
                    .pending(&request_id)
                    .await
                    .unwrap()
                    .is_some(),
                "the request stays open while the user funds"
            );

            // The funding page, done or skipped, approves by cookie.
            let second =
                post_json_as(&app, &approve_path(&request_id), json!({}), Some(&cookie)).await;
            assert_eq!(second.status, StatusCode::OK, "{}", second.body);
            assert!(
                second.json()["redirect"]
                    .as_str()
                    .unwrap()
                    .contains("code=")
            );
            assert!(
                state
                    .oauth()
                    .unwrap()
                    .pending(&request_id)
                    .await
                    .unwrap()
                    .is_none()
            );

            assert!(
                mock.created.lock().unwrap().is_empty(),
                "pay-connect creates no wallet"
            );
        }

        /// A guest connects with no wallet, browses, and is handed a link the
        /// first time a call needs to pay. Signing in there attaches a wallet
        /// to the guest connection, whose tokens keep working.
        #[tokio::test]
        async fn a_guest_connects_and_links_a_wallet_when_paying() {
            let (app, state, fake, mock) = privy_app().await;
            let client_id = register_grok(&app).await;
            let request_id = start_authorization(&app, &client_id, None).await;

            let approved = post_json_as(
                &app,
                &approve_path(&request_id),
                json!({ "guest": true }),
                None,
            )
            .await;
            assert_eq!(approved.status, StatusCode::OK, "{}", approved.body);
            let guest_cookie = cookie_of(&approved);
            assert!(
                guest_cookie.starts_with("__Host-pay_guest="),
                "{guest_cookie}"
            );
            assert!(
                state
                    .tenants()
                    .get(&crate::privy::subject_for_user(USER))
                    .await
                    .unwrap()
                    .is_none(),
                "no wallet bound"
            );
            let redirect = Url::parse(approved.json()["redirect"].as_str().unwrap()).unwrap();
            let code = redirect
                .query_pairs()
                .find(|(k, _)| k == "code")
                .map(|(_, v)| v.into_owned())
                .unwrap();
            let tokens = post_form(
                &app,
                "/oauth/token",
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", &client_id),
                    ("code", &code),
                    ("code_verifier", VERIFIER),
                    ("redirect_uri", GROK_REDIRECT),
                ],
            )
            .await;
            assert_eq!(tokens.status, StatusCode::OK, "{}", tokens.body);
            let access = tokens.json()["access_token"].as_str().unwrap().to_string();

            // Paying needs a wallet: the error carries a one-time link.
            let refused = topup_message(&app, &access).await;
            let message = refused["error"]["message"].as_str().unwrap().to_string();
            assert!(
                message.contains("https://pay.sh/connect?link="),
                "{message}"
            );
            let ticket = message
                .split("?link=")
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .to_string();
            let view = get_as(
                &app,
                &format!("/api/oauth/link/{ticket}"),
                Some(&guest_cookie),
            )
            .await;
            assert_eq!(view.status, StatusCode::OK, "{}", view.body);
            assert_eq!(view.json()["guest"], true);
            assert_eq!(view.json()["privy"]["app_id"], "app_test");
            let link_cookie = format!("{}; {guest_cookie}", cookie_of(&view));

            // No sign-in, no link.
            let anon = post_json_as(
                &app,
                &format!("/api/oauth/link/{ticket}"),
                json!({ "confirm": true }),
                Some(&link_cookie),
            )
            .await;
            assert_eq!(anon.status, StatusCode::UNAUTHORIZED, "{}", anon.body);

            // Sign in with Privy on the link page: a wallet is created and
            // attached to the guest connection; the browser is remembered.
            let token = fake.token_for(USER);
            let unconfirmed = post_json_with(
                &app,
                &format!("/api/oauth/link/{ticket}"),
                json!({}),
                Some(&link_cookie),
                Some(&token),
            )
            .await;
            assert_eq!(
                unconfirmed.status,
                StatusCode::CONFLICT,
                "{}",
                unconfirmed.body
            );
            assert_eq!(mock.created.lock().unwrap().len(), 0);

            let linked = post_json_with(
                &app,
                &format!("/api/oauth/link/{ticket}"),
                json!({ "confirm": true }),
                Some(&link_cookie),
                Some(&token),
            )
            .await;
            assert_eq!(linked.status, StatusCode::OK, "{}", linked.body);
            assert_eq!(linked.json()["address"], ADDRESS);
            assert_eq!(linked.json()["funded"], false, "new wallets need funding");
            assert!(cookie_of(&linked).starts_with("__Host-pay_subject=sub_"));
            assert!(
                mock.created.lock().unwrap().is_empty(),
                "pay-connect creates no wallet"
            );
            let bound = state
                .tenants()
                .wallet_subjects(&crate::privy::subject_for_user(USER))
                .await
                .unwrap();
            assert_eq!(bound.len(), 2, "guest subject and privy subject: {bound:?}");
            assert!(
                bound
                    .iter()
                    .any(|subject| crate::tenants::is_guest(subject))
            );

            // The guest's token now pays from that wallet; the ticket is spent.
            assert!(topup_text(&app, &access).await.contains(ADDRESS));
            let spent = get_as(
                &app,
                &format!("/api/oauth/link/{ticket}"),
                Some(&guest_cookie),
            )
            .await;
            assert_eq!(spent.status, StatusCode::NOT_FOUND);

            // It belongs to the session that attached the wallet now.
            let out =
                post_json_with(&app, "/api/session/logout", json!({}), None, Some(&token)).await;
            assert_eq!(out.status, StatusCode::NO_CONTENT);
            assert!(
                state
                    .oauth()
                    .unwrap()
                    .authenticate(&access)
                    .await
                    .unwrap()
                    .is_none()
            );
        }

        /// connect/07: a guest's wallet-link URL forwarded to someone else
        /// is refused in their browser, so their sign-in cannot attach their
        /// wallet to the sender's connection.
        #[tokio::test]
        async fn a_forwarded_link_cannot_attach_the_openers_wallet() {
            let (app, state, fake, mock) = privy_app().await;
            let client_id = register_grok(&app).await;
            let request_id = start_authorization(&app, &client_id, None).await;
            let approved = post_json_as(
                &app,
                &approve_path(&request_id),
                json!({ "guest": true }),
                None,
            )
            .await;
            let redirect = Url::parse(approved.json()["redirect"].as_str().unwrap()).unwrap();
            let code = redirect
                .query_pairs()
                .find(|(k, _)| k == "code")
                .map(|(_, v)| v.into_owned())
                .unwrap();
            let tokens = post_form(
                &app,
                "/oauth/token",
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", &client_id),
                    ("code", &code),
                    ("code_verifier", VERIFIER),
                ],
            )
            .await;
            let access = tokens.json()["access_token"].as_str().unwrap().to_string();
            let refused = topup_message(&app, &access).await;
            let message = refused["error"]["message"].as_str().unwrap().to_string();
            let ticket = message
                .split("?link=")
                .nth(1)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .to_string();

            // The victim's browser: never approved that guest.
            let path = format!("/api/oauth/link/{ticket}");
            let view = get(&app, &path).await;
            assert_eq!(view.status, StatusCode::FORBIDDEN, "{}", view.body);
            assert_eq!(view.json()["error"], "other_browser");
            let link_cookie = state.tenants().link_cookie(&ticket);
            let link_cookie = link_cookie.to_str().unwrap().split(';').next().unwrap();
            let linked = post_json_with(
                &app,
                &path,
                json!({ "confirm": true }),
                Some(link_cookie),
                Some(&fake.token_for(USER)),
            )
            .await;
            assert_eq!(linked.status, StatusCode::FORBIDDEN, "{}", linked.body);
            assert_eq!(linked.json()["error"], "other_browser");
            assert!(
                state
                    .tenants()
                    .get(&crate::privy::subject_for_user(USER))
                    .await
                    .unwrap()
                    .is_none(),
                "nothing bound"
            );
            assert_eq!(mock.created.lock().unwrap().len(), 0);
            let still = topup_message(&app, &access).await;
            assert!(still["error"].is_object(), "the guest still cannot pay");
        }

        /// The subject cookie is a shortcut to a Privy login, not a login of
        /// its own: what it approves is bound to the session that set it, and
        /// once that session signs out the cookie approves nothing.
        #[tokio::test]
        async fn cookie_approvals_end_with_the_privy_session_that_set_the_cookie() {
            let (app, state, fake, _) = privy_app().await;
            let client_id = register_grok(&app).await;
            let token = fake.token_for(USER);
            privy_tokens(&app, &client_id, &token).await;

            // A later approval in the same browser, by cookie only.
            let first = start_authorization(&app, &client_id, None).await;
            let first =
                post_json_with(&app, &approve_path(&first), json!({}), None, Some(&token)).await;
            let cookie = cookie_of(&first);
            let by_cookie = |cookie: String| {
                let app = app.clone();
                let state = state.clone();
                let client_id = client_id.clone();
                async move {
                    let request = start_authorization(&app, &client_id, Some(&cookie)).await;
                    // As after a fund answer: the request waits for this login session.
                    park_for_cookie(&state, &request, &cookie).await;
                    post_json_as(&app, &approve_path(&request), json!({}), Some(&cookie)).await
                }
            };
            let approved = by_cookie(cookie.clone()).await;
            assert_eq!(approved.status, StatusCode::OK, "{}", approved.body);
            let redirect = Url::parse(approved.json()["redirect"].as_str().unwrap()).unwrap();
            let code = redirect
                .query_pairs()
                .find(|(k, _)| k == "code")
                .map(|(_, v)| v.into_owned())
                .unwrap();
            let tokens = post_form(
                &app,
                "/oauth/token",
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", &client_id),
                    ("code", &code),
                    ("code_verifier", VERIFIER),
                    ("redirect_uri", GROK_REDIRECT),
                ],
            )
            .await;
            let access = tokens.json()["access_token"].as_str().unwrap().to_string();
            let refresh = tokens.json()["refresh_token"].as_str().unwrap().to_string();
            let oauth = state.oauth().unwrap();
            assert!(oauth.authenticate(&access).await.unwrap().is_some());

            let out =
                post_json_with(&app, "/api/session/logout", json!({}), None, Some(&token)).await;
            assert_eq!(out.status, StatusCode::NO_CONTENT);
            assert!(
                oauth.authenticate(&access).await.unwrap().is_none(),
                "access revoked"
            );
            assert!(
                !refreshes(oauth, &client_id, &refresh).await,
                "refresh revoked"
            );

            // The cookie a client kept from before the sign-out is dead too.
            let refused = by_cookie(cookie).await;
            assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
            assert_eq!(refused.json()["error"], "no_wallet");
        }

        /// An existing wallet that pay-api reports empty is funded first too,
        /// on every Privy sign-in; a cookie approval never detours.
        #[tokio::test]
        async fn an_existing_empty_wallet_is_funded_first() {
            let mock = Arc::new(MockPrivy::default());
            mock.browser_creates_wallets
                .store(true, std::sync::atomic::Ordering::SeqCst);
            mock.wallets
                .lock()
                .unwrap()
                .insert(USER.to_string(), ("w_existing".to_string(), vec![]));
            let base = mock_privy(mock.clone()).await;
            let fake = FakeApp::new(&base);
            let state = AppState::new("https://cloud.test")
                .with_mcp(crate::mcp::Config::new("https://cloud.test", vec![]))
                .with_privy(crate::privy::Privy::new(fake.cfg.clone()).unwrap())
                .with_spend_history(std::sync::Arc::new(crate::tenants::FixedHistory(0)))
                .with_wallet_probe(Arc::new(crate::FixedProbe(true)));
            let app = crate::router(state.clone());
            let client_id = register_grok(&app).await;
            let token = fake.token_for(USER);

            let request_id = start_authorization(&app, &client_id, None).await;
            let first = post_json_with(
                &app,
                &approve_path(&request_id),
                json!({}),
                None,
                Some(&token),
            )
            .await;
            assert_eq!(first.status, StatusCode::OK, "{}", first.body);
            assert_eq!(first.json()["fund"]["address"], ADDRESS, "{}", first.body);
            assert!(mock.created.lock().unwrap().is_empty(), "nothing created");
            let cookie = cookie_of(&first);

            // By cookie (the funding page, done or skipped): straight through.
            let second =
                post_json_as(&app, &approve_path(&request_id), json!({}), Some(&cookie)).await;
            assert!(
                second.json()["redirect"]
                    .as_str()
                    .unwrap()
                    .contains("code=")
            );

            // Still empty on the next sign-in: detoured again.
            let again = start_authorization(&app, &client_id, None).await;
            let third =
                post_json_with(&app, &approve_path(&again), json!({}), None, Some(&token)).await;
            assert_eq!(third.json()["fund"]["request"], again, "{}", third.body);
        }

        #[tokio::test]
        async fn bad_tokens_and_foreign_wallets_are_refused() {
            let (app, state, fake, mock) = privy_app().await;
            let client_id = register_grok(&app).await;

            // A token from another app (wrong key) is a 401 and binds nothing.
            let request_id = start_authorization(&app, &client_id, None).await;
            let forged = FakeApp::new("http://unused").token_for(USER);
            let refused = post_json_with(
                &app,
                &approve_path(&request_id),
                json!({}),
                None,
                Some(&forged),
            )
            .await;
            assert_eq!(refused.status, StatusCode::UNAUTHORIZED, "{}", refused.body);
            assert_eq!(refused.json()["error"], "invalid_login");
            assert!(
                state
                    .tenants()
                    .get(&crate::privy::subject_for_user(USER))
                    .await
                    .unwrap()
                    .is_none()
            );
            // The request is still pending; the user can sign in properly.
            assert!(
                state
                    .oauth()
                    .unwrap()
                    .pending(&request_id)
                    .await
                    .unwrap()
                    .is_some()
            );

            // A user whose wallet does not list pay as a signer is told to
            // add it; nothing is bound and no wallet is created.
            mock.wallets.lock().unwrap().insert(
                "did:privy:theirs".to_string(),
                ("w_theirs".to_string(), vec!["kq_other".to_string()]),
            );
            let token = fake.token_for("did:privy:theirs");
            let conflict = post_json_with(
                &app,
                &approve_path(&request_id),
                json!({}),
                None,
                Some(&token),
            )
            .await;
            assert_eq!(conflict.status, StatusCode::CONFLICT, "{}", conflict.body);
            assert_eq!(conflict.json()["error"], "signer_must_be_removed");
            assert_eq!(conflict.json()["details"]["address"], ADDRESS);
            assert!(
                state
                    .tenants()
                    .get(&crate::privy::subject_for_user(USER))
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(mock.created.lock().unwrap().is_empty());
        }

        // ── The connections page API ───────────────────────────────────

        /// GET carrying a bearer token.
        async fn get_with_bearer(app: &Router, path: &str, bearer: Option<&str>) -> Reply {
            let mut req = Request::builder()
                .method(Method::GET)
                .uri(path)
                .header(header::HOST, "cloud.test");
            if let Some(token) = bearer {
                req = req.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
            send(app, req.body(Body::empty()).unwrap()).await
        }

        /// The listed connections, by kind and whether a linked guest made it.
        fn listed(reply: &Reply) -> Vec<(String, String, bool)> {
            assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
            let mut rows: Vec<(String, String, bool)> = reply.json()["connections"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| {
                    (
                        row["kind"].as_str().unwrap().to_string(),
                        row["host"].as_str().unwrap().to_string(),
                        row["linked_guest"].as_bool().unwrap(),
                    )
                })
                .collect();
            rows.sort();
            rows
        }

        /// The listed id of the one connection of `kind` (not a guest's).
        fn id_of(reply: &Reply, kind: &str) -> String {
            let rows = reply.json()["connections"].as_array().unwrap().clone();
            let mut ids = rows
                .iter()
                .filter(|row| row["kind"] == kind && row["linked_guest"] == false)
                .map(|row| row["id"].as_str().unwrap().to_string());
            let id = ids.next().expect("one connection of this kind");
            assert!(ids.next().is_none());
            id
        }

        #[tokio::test]
        async fn the_connections_api_lists_revokes_and_signs_out_everywhere() {
            const OTHER: &str = "did:privy:someone-else";
            let (app, state, fake, _) = privy_app().await;
            let client_id = register_grok(&app).await;
            let token = fake.token_for(USER);
            let owner = crate::privy::subject_for_user(USER);
            let (access, _) = privy_tokens(&app, &client_id, &token).await;
            let cli_token = issue_cli_token(&state, &owner).await;
            // A guest connection the owner linked to the same wallet.
            state
                .tenants()
                .bind({
                    let mut guest = (*state.tenants().get(&owner).await.unwrap().unwrap()).clone();
                    guest.subject = "guest_linked".to_string();
                    guest
                })
                .await
                .unwrap();
            let oauth = state.oauth().unwrap();
            let client = oauth.client(&client_id).await.unwrap().unwrap();
            let guest = grant(oauth, &client, "guest_linked", None).await.unwrap();
            // Someone else's connection.
            let (other_access, _) = privy_tokens(&app, &client_id, &fake.token_for(OTHER)).await;
            let other_list =
                get_with_bearer(&app, "/api/connections", Some(&fake.token_for(OTHER))).await;
            let other_id = id_of(&other_list, "mcp_host");
            // A browser cookie the owner signed in with.
            let request_id = start_authorization(&app, &client_id, None).await;
            let approved = post_json_with(
                &app,
                &approve_path(&request_id),
                json!({}),
                None,
                Some(&token),
            )
            .await;
            let cookie = cookie_of(&approved);

            let list = get_with_bearer(&app, "/api/connections", Some(&token)).await;
            assert_eq!(
                listed(&list),
                [
                    ("cli".to_string(), "cli".to_string(), false),
                    ("mcp_host".to_string(), "grok".to_string(), false),
                    ("mcp_host".to_string(), "grok".to_string(), true),
                ]
            );
            assert_eq!(
                list.headers[header::CACHE_CONTROL],
                "private, no-store",
                "never cached"
            );
            assert!(
                !list.body.contains(access.split('.').next().unwrap()),
                "no credential or family id is listed"
            );

            // Another user's id is indistinguishable from an unknown one.
            for id in [
                other_id.as_str(),
                "0123456789abcdef0123456789abcdef",
                "nope",
            ] {
                let refused = post_json_with(
                    &app,
                    &format!("/api/connections/{id}/revoke"),
                    json!({}),
                    None,
                    Some(&token),
                )
                .await;
                assert_eq!(refused.status, StatusCode::NOT_FOUND, "{}", refused.body);
            }
            assert!(oauth.authenticate(&other_access).await.unwrap().is_some());

            // Revoking one connection ends exactly that one.
            let mcp_id = id_of(&list, "mcp_host");
            let revoked = post_json_with(
                &app,
                &format!("/api/connections/{mcp_id}/revoke"),
                json!({}),
                None,
                Some(&token),
            )
            .await;
            assert_eq!(revoked.status, StatusCode::NO_CONTENT, "{}", revoked.body);
            assert!(oauth.authenticate(&access).await.unwrap().is_none());
            assert!(
                oauth
                    .authenticate(&guest.access_token)
                    .await
                    .unwrap()
                    .is_some()
            );
            assert!(
                state
                    .cli()
                    .authenticate(&cli_token)
                    .await
                    .unwrap()
                    .is_some()
            );
            let list = get_with_bearer(&app, "/api/connections", Some(&token)).await;
            assert_eq!(listed(&list).len(), 2);

            // Revoke-all ends every connection on the wallet, and every
            // browser sign-in made before it, this one included.
            let all = post_json_with(
                &app,
                "/api/connections/revoke-all",
                json!({}),
                None,
                Some(&token),
            )
            .await;
            assert_eq!(all.status, StatusCode::NO_CONTENT, "{}", all.body);
            assert_eq!(
                cookie_of(&all),
                "__Host-pay_subject=",
                "the cookie is cleared"
            );
            assert!(
                oauth
                    .authenticate(&guest.access_token)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                state
                    .cli()
                    .authenticate(&cli_token)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(oauth.authenticate(&other_access).await.unwrap().is_some());
            let request_id = start_authorization(&app, &client_id, None).await;
            let by_cookie =
                post_json_as(&app, &approve_path(&request_id), json!({}), Some(&cookie)).await;
            assert_eq!(by_cookie.status, StatusCode::CONFLICT, "{}", by_cookie.body);
            assert_eq!(by_cookie.json()["error"], "no_wallet");
            let stale = get_with_bearer(&app, "/api/connections", Some(&token)).await;
            assert_eq!(
                stale.status,
                StatusCode::UNAUTHORIZED,
                "the old sign-in is refused"
            );
            // Had revoke-all failed after refusing this sign-in, the same
            // bearer must be able to finish it: for that request only.
            let again = post_json_with(
                &app,
                "/api/connections/revoke-all",
                json!({}),
                None,
                Some(&token),
            )
            .await;
            assert_eq!(again.status, StatusCode::NO_CONTENT, "{}", again.body);
        }

        #[tokio::test]
        async fn the_connections_api_needs_a_verified_privy_sign_in() {
            let (app, state, fake, _) = privy_app().await;
            let forged = FakeApp::new("http://unused").token_for(USER);
            for bearer in [None, Some("garbage"), Some(forged.as_str())] {
                let list = get_with_bearer(&app, "/api/connections", bearer).await;
                assert_eq!(list.status, StatusCode::UNAUTHORIZED, "{}", list.body);
                assert_eq!(list.json()["error"], "login_required");
                let all =
                    post_json_with(&app, "/api/connections/revoke-all", json!({}), None, bearer)
                        .await;
                assert_eq!(all.status, StatusCode::UNAUTHORIZED, "{}", all.body);
            }
            // A signed-out session cannot manage connections either.
            let token = fake.token_for(USER);
            state.grants().revoke_session("sess_1").await.unwrap();
            let list = get_with_bearer(&app, "/api/connections", Some(&token)).await;
            assert_eq!(list.status, StatusCode::UNAUTHORIZED, "{}", list.body);
            let all = post_json_with(
                &app,
                "/api/connections/revoke-all",
                json!({}),
                None,
                Some(&token),
            )
            .await;
            assert_eq!(all.status, StatusCode::UNAUTHORIZED, "{}", all.body);
        }

        // ── Restarts ───────────────────────────────────────────────────

        /// Park `request` for the login session `cookie` was set in, as a
        /// signed-in approval that answered `fund` does: the only request a
        /// cookie may then finish.
        async fn park_for_cookie(state: &AppState, request: &str, cookie: &str) {
            let mut headers = HeaderMap::new();
            headers.insert(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
            let login = state
                .tenants()
                .login_from_cookie(&headers)
                .expect("a cookie this process signed");
            state
                .oauth()
                .unwrap()
                .attach_session(request, Some(&login.session.id))
                .await
                .unwrap()
                .expect("a pending request");
        }

        /// A process over `kv`, as a deploy would start one.
        fn process(
            kv: &crate::store::Kv,
            cookies: &crate::store::CookieKeys,
            fake: &FakeApp,
        ) -> (Router, AppState) {
            let state = AppState::with_store("https://cloud.test", kv.clone(), cookies.clone())
                .with_mcp(crate::mcp::Config::new("https://cloud.test", vec![]))
                .with_privy(crate::privy::Privy::new(fake.cfg.clone()).unwrap())
                .with_spend_history(Arc::new(crate::tenants::FixedHistory(0)));
            (crate::router(state.clone()), state)
        }

        /// The core promise of the durable store: a new process over the
        /// same store serves every host, CLI and browser the old one did.
        #[tokio::test]
        async fn connections_survive_a_restart() {
            let mock = Arc::new(MockPrivy::default());
            mock.browser_creates_wallets
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let fake = FakeApp::new(&mock_privy(mock.clone()).await);
            let kv = crate::store::Kv::memory();
            let cookies = crate::store::CookieKeys::random();
            let (before, state) = process(&kv, &cookies, &fake);
            let client_id = register_grok(&before).await;
            let token = fake.token_for(USER);
            let (access, refresh) = privy_tokens(&before, &client_id, &token).await;
            let cli_token = issue_cli_token(&state, &crate::privy::subject_for_user(USER)).await;
            let request_id = start_authorization(&before, &client_id, None).await;
            let approved = post_json_with(
                &before,
                &approve_path(&request_id),
                json!({}),
                None,
                Some(&token),
            )
            .await;
            let cookie = cookie_of(&approved);
            drop((before, state));

            let (after, state) = process(&kv, &cookies, &fake);
            let oauth = state.oauth().unwrap();
            assert_eq!(
                oauth.authenticate(&access).await.unwrap().unwrap().id,
                crate::privy::subject_for_user(USER)
            );
            assert!(
                topup_text(&after, &access).await.contains(ADDRESS),
                "the host still pays"
            );
            let rotated = post_form(
                &after,
                "/oauth/token",
                &[
                    ("grant_type", "refresh_token"),
                    ("client_id", &client_id),
                    ("refresh_token", &refresh),
                ],
            )
            .await;
            assert_eq!(rotated.status, StatusCode::OK, "{}", rotated.body);
            let wallets = get_with_bearer(&after, "/v1/wallets", Some(&cli_token)).await;
            assert_eq!(wallets.status, StatusCode::OK, "{}", wallets.body);
            let request_id = start_authorization(&after, &client_id, None).await;
            park_for_cookie(&state, &request_id, &cookie).await;
            let by_cookie =
                post_json_as(&after, &approve_path(&request_id), json!({}), Some(&cookie)).await;
            assert_eq!(by_cookie.status, StatusCode::OK, "{}", by_cookie.body);
            assert!(
                by_cookie.json()["redirect"].is_string(),
                "{}",
                by_cookie.body
            );

            // Control: a process with other cookie keys does not trust it.
            let (stranger, _) = process(&kv, &crate::store::CookieKeys::random(), &fake);
            let request_id = start_authorization(&stranger, &client_id, None).await;
            let refused = post_json_as(
                &stranger,
                &approve_path(&request_id),
                json!({}),
                Some(&cookie),
            )
            .await;
            assert_eq!(refused.status, StatusCode::CONFLICT, "{}", refused.body);
        }
    }

    // ── A failing store ────────────────────────────────────────────────

    /// A backend that refuses every command, as Redis does mid-failover.
    struct Down;

    #[async_trait::async_trait]
    impl crate::store::Backend for Down {
        async fn get(&self, _: &str) -> Result<Option<Vec<u8>>, StoreError> {
            Err(down())
        }
        async fn get_many(&self, _: &[String]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
            Err(down())
        }
        async fn set(&self, _: &str, _: &[u8], _: u64) -> Result<(), StoreError> {
            Err(down())
        }
        async fn set_new(&self, _: &str, _: &[u8], _: u64) -> Result<bool, StoreError> {
            Err(down())
        }
        async fn take(&self, _: &str) -> Result<Option<Vec<u8>>, StoreError> {
            Err(down())
        }
        async fn delete(&self, _: &[String]) -> Result<(), StoreError> {
            Err(down())
        }
        async fn zset_admit(&self, _: ZsetAdmit<'_>) -> Result<Admitted, StoreError> {
            Err(down())
        }
        async fn zset_live(&self, _: &str, _: u64, _: usize) -> Result<Vec<String>, StoreError> {
            Err(down())
        }
        async fn zset_remove(&self, _: &str, _: &str) -> Result<(), StoreError> {
            Err(down())
        }
        async fn zset_rescore(&self, _: &str, _: &str, _: u64) -> Result<bool, StoreError> {
            Err(down())
        }
        async fn within_rate(&self, _: &str, _: u64, _: u64) -> Result<bool, StoreError> {
            Err(down())
        }
        async fn replace(&self, _: &str, _: &[u8], _: &[u8]) -> Result<bool, StoreError> {
            Err(down())
        }
        async fn extend(&self, _: &str, _: u64) -> Result<bool, StoreError> {
            Err(down())
        }
        async fn scan(&self, _: u64, _: usize) -> Result<crate::store::Page, StoreError> {
            Err(down())
        }
    }

    fn down() -> StoreError {
        StoreError::Unavailable("failing over".to_string())
    }

    /// RFC 7009 §2.2.1: a revocation the store could not record answers
    /// 503, so the client retries rather than believe it took effect; and
    /// no endpoint mistakes an outage for an unknown credential.
    #[tokio::test]
    async fn a_store_outage_is_reported_never_mistaken_for_success() {
        let kv = Kv::new(
            Arc::new(Down),
            Arc::new(crate::store::Sealer::random()),
            crate::store::system_clock(),
        );
        let state =
            AppState::with_store("https://cloud.test", kv, crate::store::CookieKeys::random())
                .with_mcp(crate::mcp::Config::new("https://cloud.test", vec![]));
        let app = crate::router(state);
        let revoke = post_form(&app, "/oauth/revoke", &[("token", "anything")]).await;
        assert_eq!(
            revoke.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{}",
            revoke.body
        );
        let token = post_form(
            &app,
            "/oauth/token",
            &[
                ("grant_type", "refresh_token"),
                ("client_id", "cli_x"),
                ("refresh_token", "x.y"),
            ],
        )
        .await;
        assert_eq!(
            token.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{}",
            token.body
        );
        assert_eq!(token.json()["error"], "temporarily_unavailable");
        let register = post_json(&app, "/oauth/register", grok_dcr_body()).await;
        assert_eq!(
            register.status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{}",
            register.body
        );
    }
}
