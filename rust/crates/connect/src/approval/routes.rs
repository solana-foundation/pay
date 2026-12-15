//! The approval API connect.pay.sh calls for a signed-in wallet owner.
//!
//! - `GET /api/approvals` lists the payments waiting on the caller's wallet;
//! - `GET /api/approvals/{id}` shows one, whatever became of it;
//! - `POST /api/approvals/{id}/prepare` returns the transaction to sign,
//!   with a recent blockhash;
//! - `POST /api/approvals/{id}/sign` takes the wallet's signature over it;
//! - `POST /api/approvals/{id}/deny` refuses it.
//!
//! Every route needs the caller's live Privy sign-in, and only ever touches
//! approvals of the wallet bound to that user. An approval of another
//! wallet answers exactly as one that does not exist.

use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use solana_hash::Hash;
use solana_signature::Signature;

use super::{App, Approval, Status, StepError};
use crate::AppState;
use crate::protocol::{ApiError, MAX_DECISION_BODY_BYTES, is_base64url_alphabet, json_body};

/// Longest approval id accepted in a path: ids are 43 characters.
const ID_CHARS_MAX: usize = 128;
/// An RPC node answers `getLatestBlockhash` in tens of milliseconds; past
/// this the owner is told to try again rather than left on a spinner.
const BLOCKHASH_TIMEOUT: Duration = Duration::from_secs(5);

/// Where a recent blockhash comes from.
#[async_trait::async_trait]
pub trait BlockhashSource: Send + Sync {
    async fn latest(&self) -> Result<Hash, String>;
}

/// The mainnet RPC's latest confirmed blockhash.
pub struct RpcBlockhashes;

#[async_trait::async_trait]
impl BlockhashSource for RpcBlockhashes {
    async fn latest(&self) -> Result<Hash, String> {
        #[derive(Deserialize)]
        struct Reply {
            result: ReplyResult,
        }
        #[derive(Deserialize)]
        struct ReplyResult {
            value: ReplyValue,
        }
        #[derive(Deserialize)]
        struct ReplyValue {
            blockhash: String,
        }
        let client = reqwest::Client::builder()
            .use_rustls_tls()
            .timeout(BLOCKHASH_TIMEOUT)
            .build()
            .map_err(|error| error.to_string())?;
        let reply: Reply = client
            .post(pay_core::client::balance::mainnet_rpc_url())
            .json(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "getLatestBlockhash",
                "params": [{ "commitment": "confirmed" }],
            }))
            .send()
            .await
            .map_err(|error| error.to_string())?
            .error_for_status()
            .map_err(|error| error.to_string())?
            .json()
            .await
            .map_err(|error| error.to_string())?;
        reply
            .result
            .value
            .blockhash
            .parse::<Hash>()
            .map_err(|error| format!("the RPC returned an invalid blockhash: {error}"))
    }
}

/// An approval as the page sees it.
#[derive(Debug, Serialize)]
pub struct ApprovalView {
    id: String,
    status: ViewStatus,
    app: App,
    wallet: String,
    summary: String,
    amount_usd_minor: Option<u64>,
    payments: Vec<PaymentView>,
    /// Unix seconds.
    created_at: u64,
    expires_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ViewStatus {
    Pending,
    Signed,
    Denied,
    Expired,
}

#[derive(Debug, Serialize)]
struct PaymentView {
    mint: String,
    source: String,
    destination: String,
    /// Raw token units, as a decimal string: a `u64` does not survive a
    /// JSON number in JavaScript.
    amount: String,
    decimals: u8,
}

impl ApprovalView {
    fn of(approval: Approval, now_ms: u64) -> Self {
        let status = match &approval.status {
            Status::Signed { .. } => ViewStatus::Signed,
            Status::Denied => ViewStatus::Denied,
            Status::Pending if approval.is_expired(now_ms) => ViewStatus::Expired,
            Status::Pending => ViewStatus::Pending,
        };
        Self {
            status,
            payments: approval
                .payments
                .iter()
                .map(|payment| PaymentView {
                    mint: payment.mint.clone(),
                    source: payment.source.clone(),
                    destination: payment.destination.clone(),
                    amount: payment.amount.to_string(),
                    decimals: payment.decimals,
                })
                .collect(),
            id: approval.id,
            app: approval.app,
            wallet: approval.wallet,
            summary: approval.summary,
            amount_usd_minor: approval.amount_usd_minor,
            created_at: approval.created_at_ms / 1_000,
            expires_at: approval.expires_at_ms / 1_000,
        }
    }
}

#[derive(Serialize)]
struct ApprovalsView {
    approvals: Vec<ApprovalView>,
}

#[derive(Serialize)]
struct PreparedView {
    /// The unsigned transaction, base64 of its wire bytes.
    transaction: String,
    /// Unix seconds: when the approval stops being signable.
    expires_at: u64,
}

#[derive(Deserialize)]
struct SignBody {
    /// The wallet's signature over the prepared message, base58.
    signature: String,
}

/// `GET /api/approvals`
pub async fn list(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    let wallet = caller_wallet(&state, &headers).await?;
    let now = state.kv().now();
    let mut approvals = state.approvals().pending(&wallet).await?;
    approvals.sort_by_key(|approval| std::cmp::Reverse(approval.created_at_ms));
    Ok(private(Json(ApprovalsView {
        approvals: approvals
            .into_iter()
            .map(|approval| ApprovalView::of(approval, now))
            .collect(),
    })))
}

/// `GET /api/approvals/{id}`
pub async fn show(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let wallet = caller_wallet(&state, &headers).await?;
    let id = checked_id(&id)?;
    let approval = state
        .approvals()
        .get(id, &wallet)
        .await?
        .ok_or_else(unknown)?;
    Ok(private(Json(ApprovalView::of(approval, state.kv().now()))))
}

/// `POST /api/approvals/{id}/prepare`
pub async fn prepare(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let wallet = caller_wallet(&state, &headers).await?;
    let id = checked_id(&id)?;
    // Before the RPC round trip: an approval that cannot be signed needs none.
    let approval = state
        .approvals()
        .get(id, &wallet)
        .await?
        .ok_or_else(unknown)?;
    let blockhash = state.blockhashes().latest().await.map_err(|error| {
        tracing::error!(%error, "no recent blockhash for an approval");
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "pay.sh could not reach the Solana network. Try again in a moment.",
        )
    })?;
    let transaction = state
        .approvals()
        .prepare(id, &wallet, blockhash)
        .await
        .map_err(step_refused)?;
    Ok(private(Json(PreparedView {
        transaction: STANDARD.encode(transaction),
        expires_at: approval.expires_at_ms / 1_000,
    })))
}

/// `POST /api/approvals/{id}/sign`
pub async fn sign(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let wallet = caller_wallet(&state, &headers).await?;
    let id = checked_id(&id)?;
    let body: SignBody = json_body(&body, MAX_DECISION_BODY_BYTES).map_err(|error| {
        ApiError::bad_request("invalid_request", format!("invalid body: {error}"))
    })?;
    let signature = body
        .signature
        .parse::<Signature>()
        .map_err(|_| step_refused(StepError::InvalidSignature))?;
    state
        .approvals()
        .sign(id, &wallet, signature)
        .await
        .map_err(step_refused)?;
    tracing::info!(%wallet, "payment approved by its owner");
    Ok(private(StatusCode::NO_CONTENT))
}

/// `POST /api/approvals/{id}/deny`
pub async fn deny(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let wallet = caller_wallet(&state, &headers).await?;
    let id = checked_id(&id)?;
    state
        .approvals()
        .deny(id, &wallet)
        .await
        .map_err(step_refused)?;
    tracing::info!(%wallet, "payment denied by its owner");
    Ok(private(StatusCode::NO_CONTENT))
}

/// The wallet bound to the signed-in caller. A user with no wallet has no
/// approvals: every id is unknown to them.
async fn caller_wallet(state: &AppState, headers: &HeaderMap) -> Result<String, ApiError> {
    let owner = crate::connections::signed_in(state, headers).await?;
    let record = state.tenants().get(&owner).await?.ok_or_else(unknown)?;
    Ok(record.pubkey.clone())
}

fn checked_id(id: &str) -> Result<&str, ApiError> {
    if id.is_empty() || id.len() > ID_CHARS_MAX || !is_base64url_alphabet(id) {
        return Err(unknown());
    }
    Ok(id)
}

fn unknown() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "unknown_approval",
        "That payment is not waiting on your wallet.",
    )
}

fn step_refused(error: StepError) -> ApiError {
    match error {
        StepError::Unknown => unknown(),
        StepError::NotPending => ApiError::new(
            StatusCode::CONFLICT,
            "not_pending",
            "This payment is no longer waiting for approval.",
        ),
        StepError::NotPrepared => ApiError::new(
            StatusCode::CONFLICT,
            "not_prepared",
            "This payment has not been prepared for signing.",
        ),
        StepError::InvalidSignature => ApiError::bad_request(
            "invalid_signature",
            "That is not your wallet's signature of this payment.",
        ),
        StepError::Store(error) => error.into(),
    }
}

fn private(body: impl IntoResponse) -> Response {
    let mut response = body.into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}
