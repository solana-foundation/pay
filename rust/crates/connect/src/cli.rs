//! Privy-backed browser linking for the `pay` CLI.
//!
//! `GET /v1/cli` validates the loopback callback and PKCE challenge, stores a
//! short-lived request, and sends the browser to the shared pay.sh connect
//! page. Approval binds the same Privy tenant used by MCP and returns a
//! one-time code to the loopback listener. `POST /v1/cli/complete` consumes
//! that code and returns only a tenant-scoped pay-connect token; Privy's app
//! credentials never leave this service.
//!
//! Each CLI token is a grant ([`crate::grants`]): listed on the connections
//! page, revocable there, and checked against its subject's epoch, its own
//! tombstone and its login session on every use.

use std::str::FromStr;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::{Deserialize, Serialize};
use solana_pubkey::Pubkey;

use crate::AppState;
#[cfg(test)]
use crate::grants::Adoption;
use crate::grants::{Binding, GrantKind, GrantRecord, Grants};
use crate::oauth::{
    FundNext, PrivyLogin, approve_with_cookie, approve_with_privy, privy_login,
    require_continuation,
};
use crate::protocol::{
    ApiError, MAX_DECISION_BODY_BYTES, json_body, pkce_challenge, random_token, redirect_url,
    sha256_hex, validate_callback, validate_code_challenge, validate_state,
};
use crate::store::{Kv, StoreError, WhenFull, millis};

const REQUEST_TTL: Duration = Duration::from_secs(10 * 60);
const CODE_TTL: Duration = Duration::from_secs(5 * 60);
const TOKEN_TTL: Duration = Duration::from_secs(90 * 24 * 60 * 60);
/// CLI tokens one subject holds; its oldest makes way for a new one.
const TOKENS_PER_SUBJECT: usize = 8;
/// `GET /v1/cli` and `GET /cli` are unauthenticated: this ceiling bounds
/// what a flood can make the store hold (12 000 requests of under a
/// kilobyte over a ten-minute lifetime), far above real use.
const STARTS_PER_MINUTE: u64 = 1_200;
const RATE_WINDOW: Duration = Duration::from_secs(60);
/// Longest request id, code or token looked up; real ones are under 50.
const MAX_ID_LEN: usize = 256;

#[derive(Clone, Serialize, Deserialize)]
struct Pending {
    callback: String,
    state: String,
    kind: PendingKind,
    /// The Privy session an approval interrupted by funding began in.
    session: Option<String>,
    expires_at_ms: u64,
}

#[derive(Clone, Serialize, Deserialize)]
enum PendingKind {
    Link {
        code_challenge: String,
    },
    Topup {
        address: String,
        payment_method: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
struct Grant {
    subject: String,
    code_challenge: String,
    /// The Privy session the link was approved in, if any.
    session: Option<String>,
    epoch: String,
    expires_at_ms: u64,
}

#[derive(Serialize, Deserialize)]
struct Token {
    subject: String,
    session: Option<String>,
    epoch: String,
    /// The token's grant id, as listed and revoked on the connections page.
    family: String,
    expires_at_ms: u64,
}

impl Token {
    fn binding(&self) -> Binding<'_> {
        Binding {
            subject: &self.subject,
            epoch: &self.epoch,
            family: &self.family,
            session: self.session.as_deref(),
        }
    }
}

fn pending_key(id: &str) -> String {
    format!("cli:pending:{id}")
}

fn code_key(code: &str) -> String {
    format!("cli:code:{}", sha256_hex(code))
}

fn token_key(token: &str) -> String {
    format!("cli:token:{}", sha256_hex(token))
}

/// Pending CLI links, link codes and CLI tokens, in the durable store.
/// Only hashes of codes and tokens are keys.
pub struct Store {
    kv: Kv,
    grants: Grants,
}

impl Store {
    pub fn new(grants: Grants) -> Self {
        Self {
            kv: grants.kv().clone(),
            grants,
        }
    }

    async fn insert_pending(
        &self,
        id: &str,
        callback: String,
        state: String,
        kind: PendingKind,
    ) -> Result<(), ApiError> {
        if !self
            .kv
            .backend()
            .within_rate("rate:cli:start", millis(RATE_WINDOW), STARTS_PER_MINUTE)
            .await?
        {
            return Err(ApiError::busy());
        }
        let pending = Pending {
            callback,
            state,
            kind,
            session: None,
            expires_at_ms: self.kv.now().saturating_add(millis(REQUEST_TTL)),
        };
        let written = self
            .kv
            .write_new(&pending_key(id), &pending, pending.expires_at_ms)
            .await?;
        assert!(written, "request ids are 256-bit random and never collide");
        Ok(())
    }

    async fn pending(&self, id: &str) -> Result<Option<Pending>, StoreError> {
        if id.len() > MAX_ID_LEN {
            return Ok(None);
        }
        let row = self.kv.read::<Pending>(&pending_key(id)).await?;
        Ok(row.filter(|row| self.kv.now() < row.expires_at_ms))
    }

    /// Park a pending link for funding in `session`, which now holds it.
    async fn attach_session(&self, id: &str, session: &str) -> Result<(), StoreError> {
        if let Some(mut row) = self.pending(id).await? {
            row.session = Some(session.to_string());
            self.kv
                .write(&pending_key(id), &row, row.expires_at_ms)
                .await?;
        }
        Ok(())
    }

    /// [`Store::approve_under`] with the subject's epoch as it is now, for
    /// tests that do not race a revocation.
    #[cfg(test)]
    async fn approve(
        &self,
        id: &str,
        subject: String,
        session: Option<String>,
    ) -> Result<Option<(Pending, String)>, StoreError> {
        let epoch = self.grants.epoch(&subject).await?;
        self.approve_under(id, subject, session, epoch).await
    }

    /// Mint a pending link's code, bound to `session`, and only then consume
    /// the link: of two concurrent approvals, the one that loses the take
    /// mints nothing.
    ///
    /// `epoch` is the subject's epoch as [`Grants::live_session`] returned
    /// it: read before the session was found live. A sign-out after that
    /// check is caught when the code or its token is used, and a "revoke
    /// everything" that raced the check replaces this epoch, so the code is
    /// minted dead.
    async fn approve_under(
        &self,
        id: &str,
        subject: String,
        session: Option<String>,
        epoch: String,
    ) -> Result<Option<(Pending, String)>, StoreError> {
        assert!(!epoch.is_empty(), "an epoch is never empty");
        let Some(pending) = self.pending(id).await? else {
            return Ok(None);
        };
        let PendingKind::Link { code_challenge } = &pending.kind else {
            return Ok(None);
        };
        let session = session.or_else(|| pending.session.clone());
        let code = random_token();
        let grant = Grant {
            epoch,
            subject,
            code_challenge: code_challenge.clone(),
            session,
            expires_at_ms: self.kv.now().saturating_add(millis(CODE_TTL)),
        };
        self.kv
            .write(&code_key(&code), &grant, grant.expires_at_ms)
            .await?;
        match self.kv.take::<Pending>(&pending_key(id)).await? {
            Some(consumed) => Ok(Some((consumed, code))),
            None => {
                self.kv.backend().delete(&[code_key(&code)]).await?;
                Ok(None)
            }
        }
    }

    async fn deny(&self, id: &str) -> Result<Option<Pending>, StoreError> {
        self.take_kind(id, |kind| matches!(kind, PendingKind::Link { .. }))
            .await
    }

    async fn complete_topup(&self, id: &str) -> Result<Option<Pending>, StoreError> {
        self.take_kind(id, |kind| matches!(kind, PendingKind::Topup { .. }))
            .await
    }

    /// Consume a live pending request of the kind `wanted` accepts.
    async fn take_kind(
        &self,
        id: &str,
        wanted: impl Fn(&PendingKind) -> bool,
    ) -> Result<Option<Pending>, StoreError> {
        let Some(row) = self.pending(id).await? else {
            return Ok(None);
        };
        if !wanted(&row.kind) {
            return Ok(None);
        }
        let taken = self.kv.take::<Pending>(&pending_key(id)).await?;
        Ok(taken.filter(|row| self.kv.now() < row.expires_at_ms))
    }

    async fn is_link_pending(&self, id: &str) -> Result<bool, StoreError> {
        Ok(self
            .pending(id)
            .await?
            .is_some_and(|pending| matches!(pending.kind, PendingKind::Link { .. })))
    }

    /// Redeem a link code for a CLI token of the subject it was approved
    /// for, while that subject still has a wallet. A code is single-use,
    /// except that a store failure leaves it usable: every check that reads
    /// the store runs before the code is consumed, and a failure to issue
    /// puts it back.
    async fn redeem(
        &self,
        code: &str,
        verifier: &str,
        tenants: &crate::tenants::TenantRegistry,
    ) -> Result<(String, String), ApiError> {
        if code.len() > MAX_ID_LEN {
            return Err(ApiError::invalid_grant());
        }
        let key = code_key(code);
        let grant = self
            .kv
            .read::<Grant>(&key)
            .await?
            .ok_or_else(ApiError::invalid_grant)?;
        let family = random_token();
        let presented_rightly =
            self.kv.now() < grant.expires_at_ms && pkce_challenge(verifier) == grant.code_challenge;
        let redeemable = presented_rightly
            && self
                .grants
                .is_live(Binding {
                    subject: &grant.subject,
                    epoch: &grant.epoch,
                    family: &family,
                    session: grant.session.as_deref(),
                })
                .await?
            && tenants.get(&grant.subject).await?.is_some();
        if !redeemable {
            // Refused for what it is, not for an outage: the code is spent.
            self.kv.backend().delete(std::slice::from_ref(&key)).await?;
            return Err(ApiError::invalid_grant());
        }
        // Of two concurrent redemptions, one consumes the code.
        let grant = self
            .kv
            .take::<Grant>(&key)
            .await?
            .ok_or_else(ApiError::invalid_grant)?;
        match self
            .issue_token(&grant.subject, grant.session.clone(), &grant.epoch, &family)
            .await
        {
            Ok(token) => Ok((grant.subject, token)),
            Err(error) => {
                self.put_back(&key, &grant).await;
                Err(error.into())
            }
        }
    }

    /// Store a consumed code again after issuing from it failed, so the
    /// CLI can retry with it. The store has just failed, so this is tried
    /// a few times; if it never lands the user runs `pay setup` again.
    async fn put_back(&self, key: &str, grant: &Grant) {
        for attempt in 1..=crate::oauth::PUT_BACK_ATTEMPTS {
            match self.kv.write(key, grant, grant.expires_at_ms).await {
                Ok(()) => return,
                Err(error) => {
                    tracing::warn!(%error, attempt, "could not restore a consumed link code");
                }
            }
        }
        tracing::error!("a link code was consumed and could not be restored");
    }

    /// Mint a CLI token as a new grant of `subject`.
    pub(crate) async fn issue_token(
        &self,
        subject: &str,
        session: Option<String>,
        epoch: &str,
        family: &str,
    ) -> Result<String, StoreError> {
        let token = format!("pct_{}", random_token());
        let now = self.kv.now();
        let expires_at_ms = now.saturating_add(millis(TOKEN_TTL));
        let record = GrantRecord {
            family: family.to_string(),
            kind: GrantKind::Cli,
            subject: subject.to_string(),
            client_id: None,
            client_name: Some("pay CLI".to_string()),
            host: "cli".to_string(),
            created_at_ms: now,
            expires_at_ms,
            session: session.clone(),
            epoch: epoch.to_string(),
            credential_keys: vec![token_key(&token)],
        };
        // A subject at its quota gives up its own oldest token.
        self.grants
            .admit(&record, TOKENS_PER_SUBJECT, WhenFull::EvictLowest)
            .await?;
        let row = Token {
            subject: subject.to_string(),
            session,
            epoch: epoch.to_string(),
            family: family.to_string(),
            expires_at_ms,
        };
        self.kv
            .write(&token_key(&token), &row, expires_at_ms)
            .await?;
        Ok(token)
    }

    /// The subject a live CLI token stands for.
    pub async fn authenticate(&self, token: &str) -> Result<Option<String>, StoreError> {
        if token.len() > MAX_ID_LEN {
            return Ok(None);
        }
        let Some(row) = self.kv.read::<Token>(&token_key(token)).await? else {
            return Ok(None);
        };
        if self.kv.now() >= row.expires_at_ms || !self.grants.is_live(row.binding()).await? {
            return Ok(None);
        }
        Ok(Some(row.subject))
    }

    /// End a CLI token's grant; false when the token is unknown.
    async fn revoke(&self, token: &str) -> Result<bool, StoreError> {
        if token.len() > MAX_ID_LEN {
            return Ok(false);
        }
        let Some(row) = self.kv.read::<Token>(&token_key(token)).await? else {
            return Ok(false);
        };
        self.grants.revoke_family(&row.family).await?;
        self.kv.backend().delete(&[token_key(token)]).await?;
        Ok(true)
    }
}

#[derive(Deserialize)]
pub struct StartQuery {
    callback: String,
    state: String,
    code_challenge: String,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    host: Option<String>,
    #[serde(default)]
    cli: Option<String>,
}

/// Validate and reserve a CLI link, then enter the existing `/connect` UI.
pub async fn start(
    State(state): State<AppState>,
    Query(query): Query<StartQuery>,
) -> Result<Redirect, ApiError> {
    validate_callback(&query.callback)?;
    validate_state(&query.state)?;
    validate_code_challenge(&query.code_challenge)?;
    let id = random_token();
    state
        .cli()
        .insert_pending(
            &id,
            query.callback,
            query.state,
            PendingKind::Link {
                code_challenge: query.code_challenge,
            },
        )
        .await?;
    tracing::info!(
        account = query.account.as_deref().unwrap_or("-"),
        host = query.host.as_deref().unwrap_or("-"),
        cli = query.cli.as_deref().unwrap_or("-"),
        "CLI wallet link started"
    );
    Ok(Redirect::to(&state.cli_page_url(&id)))
}

#[derive(Deserialize)]
pub struct TopupQuery {
    address: String,
    callback: String,
    state: String,
    #[serde(default)]
    account: Option<String>,
    #[serde(default)]
    cli: Option<String>,
    #[serde(default)]
    method: Option<String>,
}

/// Reserve a direct CLI top-up and enter `/connect` without wallet sign-in.
pub async fn start_topup(
    State(state): State<AppState>,
    Query(query): Query<TopupQuery>,
) -> Result<Redirect, ApiError> {
    validate_callback(&query.callback)?;
    validate_state(&query.state)?;
    let address = Pubkey::from_str(&query.address)
        .map_err(|_| {
            ApiError::bad_request(
                "invalid_address",
                "A valid Solana wallet address is required.",
            )
        })?
        .to_string();
    let payment_method = query
        .method
        .filter(|method| matches!(method.as_str(), "card" | "apple-pay" | "google-pay"));
    let id = random_token();
    state
        .cli()
        .insert_pending(
            &id,
            query.callback,
            query.state,
            PendingKind::Topup {
                address: address.clone(),
                payment_method,
            },
        )
        .await?;
    tracing::info!(
        account = query.account.as_deref().unwrap_or("-"),
        cli = query.cli.as_deref().unwrap_or("-"),
        %address,
        "CLI top-up started"
    );
    Ok(Redirect::to(&state.cli_page_url(&id)))
}

#[derive(Serialize)]
pub struct PendingView {
    pub client_name: &'static str,
    pub scope: &'static str,
    pub intent: &'static str,
    pub has_wallet: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wallet_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payment_method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub privy: Option<PrivyLogin>,
}

pub async fn pending_view(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<PendingView>, ApiError> {
    let pending = state
        .cli()
        .pending(&id)
        .await?
        .ok_or_else(unknown_request)?;
    if let PendingKind::Topup {
        address,
        payment_method,
    } = pending.kind
    {
        return Ok(Json(PendingView {
            client_name: "pay CLI",
            scope: "cli",
            intent: "topup",
            has_wallet: true,
            wallet_address: Some(address),
            payment_method,
            privy: None,
        }));
    }
    let wallet = match state.tenants().subject_from_cookie(&headers) {
        Some(subject) => state.tenants().get(&subject).await?,
        None => None,
    };
    Ok(Json(PendingView {
        client_name: "pay CLI",
        scope: "cli",
        intent: "link",
        has_wallet: wallet.is_some(),
        wallet_address: wallet.map(|wallet| wallet.pubkey.clone()),
        payment_method: None,
        privy: privy_login(&state),
    }))
}

#[derive(Serialize)]
pub struct Decision {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redirect: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fund: Option<FundNext>,
}

pub async fn approve(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    if !state.cli().is_link_pending(&id).await? {
        return Err(unknown_request());
    }
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let (subject, fresh_login, session) = match bearer {
        Some(token) => {
            let approval = approve_with_privy(&state, token).await?;
            (approval.subject, true, approval.session)
        }
        None => {
            let login = approve_with_cookie(
                &state,
                &headers,
                "This browser has no pay wallet yet. Sign in first.",
            )
            .await?;
            let parked = state
                .cli()
                .pending(&id)
                .await?
                .ok_or_else(unknown_request)?
                .session;
            require_continuation(parked.as_deref(), &login.session.id)?;
            (login.subject, false, login.session)
        }
    };
    if let Some(fund) = funding_next(&state, &id, &subject, fresh_login).await? {
        state.cli().attach_session(&id, &session.id).await?;
        tracing::info!(subject = %subject, address = %fund.address, "empty CLI wallet: funding before approval");
        let mut response = Json(Decision {
            redirect: None,
            fund: Some(fund),
        })
        .into_response();
        response.headers_mut().insert(
            header::SET_COOKIE,
            state.tenants().subject_cookie(&subject, &session),
        );
        return Ok(response);
    }
    let epoch = crate::oauth::live_session(&state, &subject, &session)
        .await?
        .ok_or_else(unknown_request)?;
    let (pending, code) = state
        .cli()
        .approve_under(&id, subject.clone(), Some(session.id.clone()), epoch)
        .await?
        .ok_or_else(unknown_request)?;
    let mut response = Json(Decision {
        redirect: Some(redirect_url(&pending.callback, &code, &pending.state)),
        fund: None,
    })
    .into_response();
    if fresh_login {
        response.headers_mut().insert(
            header::SET_COOKIE,
            state.tenants().subject_cookie(&subject, &session),
        );
    }
    Ok(response)
}

#[derive(Deserialize)]
pub struct TopupCompleteRequest {
    payment_id: String,
    #[serde(default)]
    signature: Option<String>,
}

/// Return a settled direct top-up to the CLI loopback listener.
pub async fn complete_topup(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Bytes,
) -> Result<Json<Decision>, ApiError> {
    let request: TopupCompleteRequest =
        json_body(&body, MAX_DECISION_BODY_BYTES).map_err(|error| {
            ApiError::bad_request("invalid_request", format!("invalid JSON body: {error}"))
        })?;
    if request.payment_id.trim().is_empty() {
        return Err(ApiError::bad_request(
            "invalid_request",
            "A valid payment ID is required.",
        ));
    }
    let pending = state
        .cli()
        .pending(&id)
        .await?
        .ok_or_else(unknown_request)?;
    let PendingKind::Topup { address, .. } = &pending.kind else {
        return Err(unknown_request());
    };
    if !state.wallet_probe().has_funds(address).await {
        return Err(ApiError::bad_request(
            "payment_pending",
            "Funding has not settled for this account yet.",
        ));
    }
    let pending = state
        .cli()
        .complete_topup(&id)
        .await?
        .ok_or_else(unknown_request)?;
    let mut callback = url::Url::parse(&pending.callback).expect("validated CLI callback");
    let mut query = callback.query_pairs_mut();
    query
        .append_pair("payment_id", request.payment_id.trim())
        .append_pair("state", &pending.state);
    if let Some(signature) = request
        .signature
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        query.append_pair("signature", signature);
    }
    drop(query);
    Ok(Json(Decision {
        redirect: Some(callback.into()),
        fund: None,
    }))
}

async fn funding_next(
    state: &AppState,
    id: &str,
    subject: &str,
    fresh_login: bool,
) -> Result<Option<FundNext>, ApiError> {
    if !fresh_login {
        return Ok(None);
    }
    let tenant = state
        .tenants()
        .get(subject)
        .await?
        .ok_or_else(unknown_request)?;
    if !state.wallet_probe().holds_nothing(&tenant.pubkey).await {
        return Ok(None);
    }
    if !state.cli().is_link_pending(id).await? {
        return Err(unknown_request());
    }
    Ok(Some(FundNext {
        address: tenant.pubkey.clone(),
        request: id.to_string(),
    }))
}

pub async fn deny(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Decision>, ApiError> {
    let pending = state.cli().deny(&id).await?.ok_or_else(unknown_request)?;
    let mut callback = url::Url::parse(&pending.callback).expect("validated CLI callback");
    callback
        .query_pairs_mut()
        .append_pair("error", "access_denied")
        .append_pair("state", &pending.state);
    Ok(Json(Decision {
        redirect: Some(callback.into()),
        fund: None,
    }))
}

#[derive(Deserialize)]
pub struct CompleteRequest {
    code: String,
    code_verifier: String,
}

#[derive(Serialize)]
pub struct CompleteResponse {
    provider: &'static str,
    status: &'static str,
    network: &'static str,
    wallet_id: String,
    pubkey: String,
    expires_in: u64,
    credentials: std::collections::BTreeMap<String, String>,
}

pub async fn complete(
    State(state): State<AppState>,
    body: Bytes,
) -> Result<Json<CompleteResponse>, ApiError> {
    let request: CompleteRequest = json_body(&body, MAX_DECISION_BODY_BYTES).map_err(|error| {
        ApiError::bad_request("invalid_request", format!("invalid JSON body: {error}"))
    })?;
    let (subject, token) = state
        .cli()
        .redeem(&request.code, &request.code_verifier, state.tenants())
        .await?;
    let tenant = state
        .tenants()
        .get(&subject)
        .await?
        .ok_or_else(ApiError::invalid_grant)?;
    Ok(Json(CompleteResponse {
        provider: "payconnect",
        status: "ready",
        network: "mainnet",
        wallet_id: tenant.wallet_id.clone(),
        pubkey: tenant.pubkey.clone(),
        expires_in: TOKEN_TTL.as_secs(),
        credentials: [("api_token".to_string(), token)].into_iter().collect(),
    }))
}

/// Revoke the caller's CLI token. Revocation is idempotent from the client's
/// perspective, but an absent or malformed credential is still unauthorized.
pub async fn revoke(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    let token = bearer_token(&headers).ok_or_else(invalid_token)?;
    if !state.cli().revoke(token).await? {
        return Err(invalid_token());
    }
    Ok(StatusCode::NO_CONTENT)
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn invalid_token() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "invalid_token",
        "A valid CLI token is required.",
    )
}

fn unknown_request() -> ApiError {
    ApiError::bad_request(
        "unknown_request",
        "This CLI link is unknown or expired. Run `pay setup` again.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::conformance::manual_clock;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, header};
    use pay_mcp::policy::SpendPolicy;
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;
    use tower::ServiceExt;

    const CALLBACK: &str = "http://127.0.0.1:53211/callback";
    const STATE: &str = "abcdefghijklmnopqrstuvwxyz012345";
    const VERIFIER: &str = "test-verifier-not-a-secret-00000000000000000000";
    const SUBJECT: &str = "sub_cli_test";
    const WALLET: &str = "wallet_cli_test";
    const ADDRESS: &str = "CcZFhGwFVkZevr555EZJpWbeq4irboT6zHfrSKWKCy3Z";

    /// The Privy app that signs the browser's session in; no provider API
    /// is reached by a cookie approval.
    fn privy() -> crate::privy::Privy {
        crate::privy::Privy::new(crate::privy::tests::FakeApp::new("http://unused").cfg).unwrap()
    }

    fn session() -> crate::tenants::LoginSession {
        crate::tenants::LoginSession {
            id: "sess_cli".to_string(),
            issued_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        }
    }

    async fn state() -> AppState {
        state_on(Kv::memory()).await
    }

    /// The test state over a given store, so a test can inject faults.
    async fn state_on(kv: Kv) -> AppState {
        let state = AppState::with_store(
            "https://connect.test",
            kv,
            crate::store::CookieKeys::random(),
        )
        .with_pages_url("https://pages.test")
        .with_privy(privy());
        let credentials = [
            (
                "app_id".to_string(),
                "test_app_id_not_a_real_credential".to_string(),
            ),
            (
                "app_secret".to_string(),
                "test_app_secret_not_a_real_credential".to_string(),
            ),
            (
                "authorization_key".to_string(),
                "test_authorization_key_not_a_real_credential".to_string(),
            ),
        ]
        .into_iter()
        .collect();
        state
            .tenants()
            .bind(crate::tenants::TenantRecord {
                subject: SUBJECT.to_string(),
                account_name: crate::tenants::CONNECTOR_ACCOUNT.to_string(),
                provider: "privy".to_string(),
                wallet_id: WALLET.to_string(),
                pubkey: ADDRESS.to_string(),
                credentials,
                policy: SpendPolicy::dollars(1.0, 10.0),
                recipients: crate::tenants::DEFAULT_RECIPIENTS,
            })
            .await
            .unwrap();
        state
    }

    /// A store on a clock the test moves by hand.
    fn store_with_clock() -> (Store, std::sync::Arc<std::sync::atomic::AtomicU64>) {
        let (clock, now) = manual_clock();
        (Store::new(Grants::new(Kv::memory_with_clock(clock))), now)
    }

    /// A CLI token of `subject`, as `/v1/cli/complete` issues one.
    async fn issue(store: &Store, subject: &str, session: Option<&str>) -> String {
        let epoch = store.grants.epoch(subject).await.unwrap();
        store
            .issue_token(
                subject,
                session.map(str::to_string),
                &epoch,
                &random_token(),
            )
            .await
            .unwrap()
    }

    async fn json(response: axum::response::Response) -> (StatusCode, Value) {
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn a_parked_link_finishes_by_cookie_and_issues_a_tenant_scoped_token() {
        let state = state().await;
        let app = crate::router(state.clone());
        let challenge = pkce_challenge(VERIFIER);
        let start_uri = format!(
            "/v1/cli?callback=http%3A%2F%2F127.0.0.1%3A53211%2Fcallback&state={STATE}&code_challenge={challenge}"
        );
        let start = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(start_uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::SEE_OTHER);
        let page = url::Url::parse(start.headers()[header::LOCATION].to_str().unwrap()).unwrap();
        assert_eq!(page.origin().ascii_serialization(), "https://pages.test");
        assert_eq!(page.path(), "/connect");
        let request_id = page
            .query_pairs()
            .find(|(key, _)| key == "cli")
            .map(|(_, value)| value.into_owned())
            .unwrap();

        let set_cookie = state.tenants().subject_cookie(SUBJECT, &session());
        let cookie = set_cookie.to_str().unwrap().split(';').next().unwrap();
        let view = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/cli/{request_id}"))
                    .header(header::COOKIE, cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, body) = json(view).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["client_name"], "pay CLI");
        assert_eq!(body["intent"], "link");
        assert_eq!(body["has_wallet"], true);
        assert_eq!(body["wallet_address"], ADDRESS);

        // A cookie alone is not a login: it approves nothing it was not parked for.
        let (status, body) = approve_by_cookie(&app, &request_id, cookie).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "login_required");
        // Parked for funding in the cookie's session, as a signed-in approval does.
        state
            .cli()
            .attach_session(&request_id, &session().id)
            .await
            .unwrap();
        let (status, body) = approve_by_cookie(&app, &request_id, cookie).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let callback = url::Url::parse(body["redirect"].as_str().unwrap()).unwrap();
        assert_eq!(callback.as_str().split('?').next(), Some(CALLBACK));
        let query: HashMap<_, _> = callback.query_pairs().into_owned().collect();
        assert_eq!(query["state"], STATE);
        let code = &query["code"];

        let complete = || {
            app.clone().oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/cli/complete")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "code": code,
                            "code_verifier": VERIFIER,
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
        };
        let complete = complete().await.unwrap();
        let (status, body) = json(complete).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["provider"], "payconnect");
        assert_eq!(body["wallet_id"], WALLET);
        assert_eq!(body["pubkey"], ADDRESS);
        let token = body["credentials"]["api_token"].as_str().unwrap();
        assert!(token.starts_with("pct_"));

        let wallets = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/wallets")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, body) = json(wallets).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!([{ "id": WALLET, "address": ADDRESS }]));

        let revoked = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("DELETE")
                    .uri("/v1/cli")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(revoked.status(), StatusCode::NO_CONTENT);

        let after_revoke = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/v1/wallets")
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(after_revoke.status(), StatusCode::UNAUTHORIZED);

        let replay = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/cli/complete")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({
                            "code": code,
                            "code_verifier": VERIFIER,
                        }))
                        .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, body) = json(replay).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "invalid_grant");
    }

    async fn pending_link(state: &AppState, id: &str) {
        state
            .cli()
            .insert_pending(
                id,
                CALLBACK.to_string(),
                STATE.to_string(),
                PendingKind::Link {
                    code_challenge: pkce_challenge(VERIFIER),
                },
            )
            .await
            .unwrap();
    }

    async fn approve_by_cookie(app: &axum::Router, id: &str, cookie: &str) -> (StatusCode, Value) {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/cli/{id}/approve"))
                    .header(header::COOKIE, cookie)
                    .body(Body::from("{}"))
                    .unwrap(),
            )
            .await
            .unwrap();
        json(response).await
    }

    /// A cookie finishes only a link parked in the Privy session that set
    /// the cookie: signing that session out ends the CLI token it produced,
    /// and the cookie approves nothing afterwards.
    #[tokio::test]
    async fn cookie_links_end_with_the_privy_session_that_set_the_cookie() {
        let state = state().await;
        let app = crate::router(state.clone());
        let set_cookie = state.tenants().subject_cookie(SUBJECT, &session());
        let cookie = set_cookie.to_str().unwrap().split(';').next().unwrap();

        pending_link(&state, "link-1").await;
        let (status, _) = approve_by_cookie(&app, "link-1", cookie).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "a cookie alone approves nothing"
        );
        state
            .cli()
            .attach_session("link-1", "sess_cli")
            .await
            .unwrap();
        let (status, body) = approve_by_cookie(&app, "link-1", cookie).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let callback = url::Url::parse(body["redirect"].as_str().unwrap()).unwrap();
        let code = callback
            .query_pairs()
            .find(|(key, _)| key == "code")
            .map(|(_, value)| value.into_owned())
            .unwrap();
        let (_, token) = state
            .cli()
            .redeem(&code, VERIFIER, state.tenants())
            .await
            .unwrap();
        let stored = state
            .cli()
            .kv
            .read::<Token>(&token_key(&token))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.session.as_deref(), Some("sess_cli"));
        assert!(state.cli().authenticate(&token).await.unwrap().is_some());

        // A link parked for funding in that session.
        pending_link(&state, "parked").await;
        state
            .cli()
            .attach_session("parked", "sess_cli")
            .await
            .unwrap();

        state.grants().revoke_session("sess_cli").await.unwrap();
        assert!(state.cli().authenticate(&token).await.unwrap().is_none());
        // The parked link cannot be finished in that session: the cookie
        // approves nothing, and a code minted in it redeems to nothing.
        let (status, _) = approve_by_cookie(&app, "parked", cookie).await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (_, late_code) = state
            .cli()
            .approve("parked", SUBJECT.to_string(), None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            state
                .cli()
                .redeem(&late_code, VERIFIER, state.tenants())
                .await
                .unwrap_err()
                .error,
            "invalid_grant"
        );
        pending_link(&state, "link-2").await;
        let (status, body) = approve_by_cookie(&app, "link-2", cookie).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "no_wallet");
    }

    #[tokio::test]
    async fn fresh_empty_wallet_keeps_cli_request_pending_for_funding() {
        let state = state()
            .await
            .with_wallet_probe(std::sync::Arc::new(crate::FixedProbe(true)));
        pending_link(&state, "request-to-fund").await;

        let fund = funding_next(&state, "request-to-fund", SUBJECT, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fund.address, ADDRESS);
        assert_eq!(fund.request, "request-to-fund");
        assert!(
            state
                .cli()
                .pending("request-to-fund")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            funding_next(&state, "request-to-fund", SUBJECT, false)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn unsettled_topup_cannot_be_completed_or_consumed() {
        let app = crate::router(
            state()
                .await
                .with_wallet_probe(std::sync::Arc::new(crate::FixedProbe(true))),
        );
        let start = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/cli?address={ADDRESS}&callback=http%3A%2F%2F127.0.0.1%3A53211%2Fcallback&state={STATE}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let page = url::Url::parse(start.headers()[header::LOCATION].to_str().unwrap()).unwrap();
        let request_id = page
            .query_pairs()
            .find(|(key, _)| key == "cli")
            .map(|(_, value)| value.into_owned())
            .unwrap();

        let completion = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/cli/{request_id}/topup"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(r#"{"payment_id":"forged"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, body) = json(completion).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "payment_pending");

        let still_pending = app
            .oneshot(
                Request::builder()
                    .uri(format!("/api/cli/{request_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(still_pending.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn direct_topup_bypasses_privy_and_returns_payment_to_cli() {
        let app = crate::router(
            state()
                .await
                .with_wallet_probe(std::sync::Arc::new(crate::FixedProbe(false))),
        );
        let start = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!(
                        "/cli?address={ADDRESS}&callback=http%3A%2F%2F127.0.0.1%3A53211%2Fcallback&state={STATE}&account=ludo&cli=0.29.0&method=google-pay"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(start.status(), StatusCode::SEE_OTHER);
        let page = url::Url::parse(start.headers()[header::LOCATION].to_str().unwrap()).unwrap();
        let request_id = page
            .query_pairs()
            .find(|(key, _)| key == "cli")
            .map(|(_, value)| value.into_owned())
            .unwrap();

        let view = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/cli/{request_id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, body) = json(view).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["intent"], "topup");
        assert_eq!(body["wallet_address"], ADDRESS);
        assert_eq!(body["payment_method"], "google-pay");
        assert!(body.get("privy").is_none());

        let complete = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/cli/{request_id}/topup"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        r#"{"payment_id":"payment_123","signature":"sig_123"}"#,
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let (status, body) = json(complete).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let callback = url::Url::parse(body["redirect"].as_str().unwrap()).unwrap();
        let query: HashMap<_, _> = callback.query_pairs().into_owned().collect();
        assert_eq!(query["payment_id"], "payment_123");
        assert_eq!(query["signature"], "sig_123");
        assert_eq!(query["state"], STATE);
    }

    #[tokio::test]
    async fn tokens_expire_with_their_lifetime() {
        let (store, now) = store_with_clock();
        let token = issue(&store, SUBJECT, None).await;
        now.fetch_add(millis(TOKEN_TTL) - 1, Ordering::SeqCst);
        assert_eq!(
            store.authenticate(&token).await.unwrap().as_deref(),
            Some(SUBJECT)
        );
        now.fetch_add(1, Ordering::SeqCst);
        assert_eq!(store.authenticate(&token).await.unwrap(), None);
        assert_eq!(store.authenticate("pct_unknown").await.unwrap(), None);
        assert_eq!(
            store
                .authenticate(&"x".repeat(MAX_ID_LEN + 1))
                .await
                .unwrap(),
            None
        );
    }

    /// connect/05: issuing a token never ends another subject's token.
    #[tokio::test]
    async fn issuing_never_evicts_another_subjects_token() {
        // Well past one subject's quota, spread over other subjects.
        const OTHER_SUBJECTS: usize = 4 * TOKENS_PER_SUBJECT;
        let (store, _) = store_with_clock();
        let mut others = Vec::new();
        for index in 0..OTHER_SUBJECTS {
            others.push((
                format!("sub_{index}"),
                issue(&store, &format!("sub_{index}"), None).await,
            ));
        }
        for _ in 0..=TOKENS_PER_SUBJECT {
            issue(&store, SUBJECT, None).await;
        }
        for (subject, token) in &others {
            assert_eq!(
                store.authenticate(token).await.unwrap().as_ref(),
                Some(subject)
            );
        }
    }

    /// connect/06: anonymous `GET /v1/cli` requests are bounded by a
    /// ceiling far above real use; past it they are refused, not stored.
    #[tokio::test]
    async fn cli_starts_are_bounded_by_a_ceiling() {
        let state = state().await;
        let app = crate::router(state.clone());
        for i in 1..STARTS_PER_MINUTE {
            pending_link(&state, &format!("burst-{i}")).await;
        }
        let challenge = pkce_challenge(VERIFIER);
        let start = || {
            app.clone().oneshot(
                Request::builder()
                    .uri(format!(
                        "/v1/cli?callback=http%3A%2F%2F127.0.0.1%3A53211%2Fcallback&state={STATE}&code_challenge={challenge}"
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
        };
        assert_eq!(start().await.unwrap().status(), StatusCode::SEE_OTHER);
        let (status, body) = json(start().await.unwrap()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"], "busy");
    }

    /// Of two concurrent approvals of one link, exactly one mints a code;
    /// the loser's code is never left redeemable.
    #[tokio::test]
    async fn a_pending_link_is_consumed_by_exactly_one_approval() {
        let state = state().await;
        let store = state.cli();
        pending_link(&state, "link-1").await;
        let (first, second) = tokio::join!(
            store.approve("link-1", SUBJECT.to_string(), Some("sess_cli".into())),
            store.approve("link-1", SUBJECT.to_string(), Some("sess_cli".into())),
        );
        let codes: Vec<String> = [first.unwrap(), second.unwrap()]
            .into_iter()
            .flatten()
            .map(|(_, code)| code)
            .collect();
        assert_eq!(codes.len(), 1, "one approval wins");
        assert!(!store.is_link_pending("link-1").await.unwrap());
        assert!(
            store
                .redeem(&codes[0], VERIFIER, state.tenants())
                .await
                .is_ok()
        );
    }

    /// An outage while a code is being redeemed must not spend it: the CLI
    /// retries with the same code once the store is back.
    #[tokio::test]
    async fn a_store_outage_leaves_a_link_code_redeemable() {
        use crate::store::conformance::{Faulty, Op};
        let clock = crate::store::system_clock();
        let backend = std::sync::Arc::new(Faulty::new(clock.clone()));
        let state = state_on(Kv::new(
            backend.clone(),
            std::sync::Arc::new(crate::store::Sealer::random()),
            clock,
        ))
        .await;
        let store = state.cli();
        pending_link(&state, "link-1").await;
        let (_, code) = store
            .approve("link-1", SUBJECT.to_string(), None)
            .await
            .unwrap()
            .expect("a pending link is approved");

        // The revocation check cannot be read: nothing is consumed.
        backend.fail(Op::GetMany, "epoch:");
        assert!(
            store
                .redeem(&code, VERIFIER, state.tenants())
                .await
                .is_err()
        );
        // The grant cannot be stored: the consumed code is put back.
        backend.fail(Op::Set, "grant:");
        assert!(
            store
                .redeem(&code, VERIFIER, state.tenants())
                .await
                .is_err()
        );
        backend.heal();
        assert!(store.redeem(&code, VERIFIER, state.tenants()).await.is_ok());
        assert!(
            store
                .redeem(&code, VERIFIER, state.tenants())
                .await
                .is_err(),
            "and it is still single-use"
        );
    }

    /// A top-up request is never approved as a link.
    #[tokio::test]
    async fn a_topup_request_cannot_be_approved_as_a_link() {
        let state = state().await;
        let store = state.cli();
        store
            .insert_pending(
                "topup-1",
                CALLBACK.to_string(),
                STATE.to_string(),
                PendingKind::Topup {
                    address: ADDRESS.to_string(),
                    payment_method: None,
                },
            )
            .await
            .unwrap();
        assert!(
            store
                .approve("topup-1", SUBJECT.to_string(), None)
                .await
                .unwrap()
                .is_none()
        );
        assert!(store.deny("topup-1").await.unwrap().is_none());
        assert!(
            store.pending("topup-1").await.unwrap().is_some(),
            "left untouched"
        );
    }

    /// One account looping links recycles its own oldest token only.
    #[tokio::test]
    async fn a_subject_at_its_quota_gives_up_only_its_own_oldest_token() {
        let (store, now) = store_with_clock();
        let bystander = issue(&store, "sub_other", None).await;
        let mut own = Vec::new();
        for _ in 0..=TOKENS_PER_SUBJECT {
            // A later token expires later: the oldest is the first to go.
            now.fetch_add(1, Ordering::SeqCst);
            own.push(issue(&store, SUBJECT, None).await);
        }
        assert!(store.authenticate(&own[0]).await.unwrap().is_none());
        for token in &own[1..] {
            assert_eq!(
                store.authenticate(token).await.unwrap().as_deref(),
                Some(SUBJECT)
            );
        }
        assert_eq!(
            store.authenticate(&bystander).await.unwrap().as_deref(),
            Some("sub_other")
        );
    }

    #[tokio::test]
    async fn a_signed_out_session_cannot_adopt_guest_tokens() {
        let (store, _) = store_with_clock();
        let guest = issue(&store, SUBJECT, None).await;
        // Sign-out finished first: the session is tombstoned.
        store.grants.revoke_session("sess_a").await.unwrap();
        assert_eq!(
            store.grants.adopt_session(SUBJECT, "sess_a").await.unwrap(),
            Adoption::SessionSignedOut
        );
        assert_eq!(
            store.authenticate(&guest).await.unwrap().as_deref(),
            Some(SUBJECT),
            "nothing adopted into a signed-out session"
        );
        // Control: a live session adopts them, and its sign-out ends them.
        assert_eq!(
            store.grants.adopt_session(SUBJECT, "sess_b").await.unwrap(),
            Adoption::Adopted
        );
        store.grants.revoke_session("sess_b").await.unwrap();
        assert!(store.authenticate(&guest).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn revoking_a_privy_session_ends_its_cli_tokens_only() {
        let (store, _) = store_with_clock();
        let ours = issue(&store, SUBJECT, Some("sess_a")).await;
        let other = issue(&store, SUBJECT, Some("sess_b")).await;
        let unbound = issue(&store, SUBJECT, None).await;
        store.grants.revoke_session("sess_a").await.unwrap();
        assert!(store.authenticate(&ours).await.unwrap().is_none());
        assert_eq!(
            store.authenticate(&other).await.unwrap().as_deref(),
            Some(SUBJECT)
        );
        assert_eq!(
            store.authenticate(&unbound).await.unwrap().as_deref(),
            Some(SUBJECT)
        );
    }

    #[tokio::test]
    async fn revoking_a_subject_ends_its_tokens_and_unredeemed_codes() {
        let state = state().await;
        let token = issue(state.cli(), SUBJECT, None).await;
        pending_link(&state, "link-1").await;
        let (_, code) = state
            .cli()
            .approve("link-1", SUBJECT.to_string(), None)
            .await
            .unwrap()
            .unwrap();
        state.grants().revoke_subject(SUBJECT).await.unwrap();
        assert!(state.cli().authenticate(&token).await.unwrap().is_none());
        assert!(
            state
                .cli()
                .redeem(&code, VERIFIER, state.tenants())
                .await
                .is_err()
        );
        let fresh = issue(state.cli(), SUBJECT, None).await;
        assert!(state.cli().authenticate(&fresh).await.unwrap().is_some());
    }
}
