//! The connections page's API: see and revoke what can pay from your wallet.
//!
//! - `GET /api/connections` lists every live connection of the signed-in
//!   user: MCP hosts (one per OAuth grant) and linked `pay` CLIs, across the
//!   user's own subject and every guest connection they linked to the same
//!   wallet.
//! - `POST /api/connections/{id}/revoke` ends one of them.
//! - `POST /api/connections/revoke-all` ends all of them and signs the user
//!   out of every browser ("sign out everywhere").
//!
//! Every call needs `Authorization: Bearer <Privy access token>`, verified
//! with its signature, expiry and live session; a browser cookie alone is
//! not enough to see or change connections. A revocation is a tombstone or
//! an epoch change in the durable store ([`crate::grants`]), so it takes
//! effect on each connection's next request, in every process.
//!
//! A listed connection's `id` is a hash of its grant family: the family id
//! itself appears inside refresh tokens and never leaves the server.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use crate::AppState;
use crate::grants::{GrantKind, GrantRecord, SignOutRequest};
use crate::protocol::{ApiError, sha256_hex};

/// Longest connection id accepted: a hex SHA-256 prefix of this length.
const CONNECTION_ID_LEN: usize = 32;

/// One connection as the page shows it.
#[derive(Debug, Serialize)]
pub struct ConnectionView {
    pub id: String,
    pub kind: GrantKind,
    /// What the host called itself, or the known host's name.
    pub name: String,
    /// Known host id (`claude`, `chatgpt`, …), `generic`, or `cli`.
    pub host: String,
    /// Unix seconds.
    pub connected_at: u64,
    /// Unix seconds: the connection ends then unless it is used again.
    pub expires_at: u64,
    /// A guest connection later linked to this wallet.
    pub linked_guest: bool,
}

#[derive(Debug, Serialize)]
pub struct ConnectionsView {
    pub connections: Vec<ConnectionView>,
}

/// `GET /api/connections`
pub async fn list(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    let owner = signed_in(&state, &headers).await?;
    let grants = owned_grants(&state, &owner).await?;
    let connections = grants
        .iter()
        .map(|grant| ConnectionView {
            id: public_id(&grant.family),
            kind: grant.kind,
            name: display_name(grant),
            host: grant.host.clone(),
            connected_at: grant.created_at_ms / 1_000,
            expires_at: grant.expires_at_ms / 1_000,
            linked_guest: crate::tenants::is_guest(&grant.subject),
        })
        .collect();
    Ok(private(Json(ConnectionsView { connections })))
}

/// `POST /api/connections/{id}/revoke`
pub async fn revoke(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let owner = signed_in(&state, &headers).await?;
    if id.len() != CONNECTION_ID_LEN || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(not_found());
    }
    // Only the caller's own grants are searched: an id belonging to someone
    // else is indistinguishable from one that does not exist.
    let grant = owned_grants(&state, &owner)
        .await?
        .into_iter()
        .find(|grant| public_id(&grant.family) == id)
        .ok_or_else(not_found)?;
    state.grants().revoke_family(&grant.family).await?;
    tracing::info!(
        owner = %owner,
        kind = ?grant.kind,
        host = %grant.host,
        "connection revoked by its owner"
    );
    Ok(private(StatusCode::NO_CONTENT))
}

/// `POST /api/connections/revoke-all`: end every connection of every
/// subject on the caller's wallet, and refuse every browser sign-in of the
/// caller made before now, this one included.
pub async fn revoke_all(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let (privy, token) = bearer(&state, &headers)?;
    let (identity, request) = privy
        .authenticate_to_sign_out_everywhere(token, state.grants())
        .await
        .map_err(refused)?;
    let owner = crate::privy::subject_for_user(&identity.user_id);
    let subjects = state.tenants().wallet_subjects(&owner).await?;
    // The floor first, then the epochs: an approval reads its epoch before
    // it checks its session (`Grants::live_session`). One that read an
    // epoch replaced below is minted dead; one that reads the new epoch
    // checks its session after this floor is stored, and is refused.
    //
    // If an epoch write below fails, the floor already refuses this
    // caller's sign-in while its connections are still live. The request
    // answers 503 and can be made again with the same bearer, as a
    // `Retry`: every step is idempotent.
    match request {
        SignOutRequest::Fresh => {
            // A second later than any token issued so far: issued-at is
            // whole seconds, and a sign-in in this same second must be
            // refused too.
            let floor = unix_now().saturating_add(1);
            state.grants().sign_out_everywhere(&owner, floor).await?;
        }
        // The floor that refused this caller is already stored. Leaving it
        // where it is keeps sign-ins made since then, and keeps the retry
        // deadline where the first request put it.
        SignOutRequest::Retry => {}
        SignOutRequest::Refused => unreachable!("a refused bearer is not authenticated"),
    }
    for subject in &subjects {
        state.grants().revoke_subject(subject).await?;
    }
    tracing::warn!(
        owner = %owner,
        subjects = subjects.len(),
        retry = request == SignOutRequest::Retry,
        "every connection revoked and every browser signed out by the owner"
    );
    let mut response = private(StatusCode::NO_CONTENT);
    response
        .headers_mut()
        .insert(header::SET_COOKIE, state.tenants().clear_subject_cookie());
    Ok(response)
}

/// The Privy user a live sign-in's bearer proves, as a tenant subject.
pub(crate) async fn signed_in(state: &AppState, headers: &HeaderMap) -> Result<String, ApiError> {
    let (privy, token) = bearer(state, headers)?;
    let identity = privy
        .authenticate(token, state.grants())
        .await
        .map_err(refused)?;
    Ok(crate::privy::subject_for_user(&identity.user_id))
}

/// The server's Privy verifier and the request's bearer token.
fn bearer<'a>(
    state: &'a AppState,
    headers: &'a HeaderMap,
) -> Result<(&'a crate::privy::Privy, &'a str), ApiError> {
    let privy = state.privy().ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "login_unavailable",
            "This server does not offer sign-in.",
        )
    })?;
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(login_required)?;
    Ok((privy, token))
}

fn refused(why: String) -> ApiError {
    tracing::info!(%why, "connections request refused");
    login_required()
}

/// Every live grant of every subject on `owner`'s wallet.
async fn owned_grants(state: &AppState, owner: &str) -> Result<Vec<GrantRecord>, ApiError> {
    let mut grants = Vec::new();
    for subject in state.tenants().wallet_subjects(owner).await? {
        grants.extend(state.grants().list(&subject).await?);
    }
    grants.sort_by_key(|grant| std::cmp::Reverse(grant.created_at_ms));
    Ok(grants)
}

fn public_id(family: &str) -> String {
    sha256_hex(&format!("connection:{family}"))[..CONNECTION_ID_LEN].to_string()
}

/// The name the owner is shown for `grant`'s app: never one an unverified
/// client chose to pass for a known host.
pub(crate) fn display_name(grant: &GrantRecord) -> String {
    if grant.kind == GrantKind::Cli {
        return "pay CLI".to_string();
    }
    let host = crate::hosts::by_id(&grant.host);
    if host.id != crate::hosts::GENERIC.id {
        return host.display_name.to_string();
    }
    // An unverified client may call itself anything; a name claiming a
    // known host is not shown, as on the consent page.
    grant
        .client_name
        .clone()
        .filter(|name| !crate::hosts::names_known_host(name))
        .unwrap_or_else(|| "MCP client".to_string())
}

fn private(body: impl IntoResponse) -> Response {
    let mut response = body.into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

fn login_required() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "login_required",
        "Sign in to manage your connections.",
    )
}

fn not_found() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "unknown_connection",
        "That connection is not one of yours, or it has already ended.",
    )
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}
