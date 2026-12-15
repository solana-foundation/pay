//! Tenant-scoped wallet access for a linked CLI.
//!
//! The CLI on a user's computer builds a payment and asks its hosted wallet
//! to sign it. pay-connect cannot: the wallet's owner signs, on
//! connect.pay.sh. So a signing request becomes an approval
//! ([`crate::approval`]): the CLI is told where the owner approves it, and
//! polls until they have.
//!
//! - `GET /v1/wallets` names the wallet the CLI token stands for;
//! - `POST /v1/wallets/{wallet}/sign-transaction` stores the payment for
//!   approval and answers `202` with the approval's id and page;
//! - `GET /v1/wallets/{wallet}/approvals/{id}` says where it stands, and
//!   once the owner signed, returns the signed transaction;
//! - `POST /v1/wallets/{wallet}/sign-message` is always refused.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use solana_transaction::versioned::VersionedTransaction;

use crate::AppState;
use crate::approval::{App, Approval, CreateError, NewApproval, Status};
use crate::grants::GrantKind;
use crate::protocol::{ApiError, is_base64url_alphabet};
use crate::tenants::TenantRecord;

/// A serialized transaction is at most one packet (1232 bytes); this leaves
/// room for nothing else.
const MAX_TRANSACTION_BYTES: usize = 1_232;
/// Longest approval id accepted in a path: ids are 43 characters.
const ID_CHARS_MAX: usize = 128;
/// What the owner reads above the amounts the page decodes itself.
const CLI_SUMMARY: &str = "A payment prepared by the pay CLI on your computer";

#[derive(Serialize)]
pub struct WalletView {
    id: String,
    address: String,
}

pub async fn list(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<WalletView>>, ApiError> {
    let tenant = authenticate(&state, &headers).await?;
    Ok(Json(vec![WalletView {
        id: tenant.wallet_id.clone(),
        address: tenant.pubkey.clone(),
    }]))
}

#[derive(Deserialize)]
pub struct SignTransactionRequest {
    transaction_b64: String,
}

/// Where the owner approves a payment the CLI asked for.
#[derive(Debug, Serialize)]
pub struct ApprovalRequested {
    approval_id: String,
    /// The page on connect.pay.sh where the owner signs.
    approval_url: String,
    /// Unix seconds: when the approval stops being signable.
    expires_at: u64,
}

/// `POST /v1/wallets/{wallet}/sign-transaction`
pub async fn sign_transaction(
    State(state): State<AppState>,
    Path(wallet): Path<String>,
    headers: HeaderMap,
    Json(request): Json<SignTransactionRequest>,
) -> Result<Response, ApiError> {
    let tenant = authenticate_wallet(&state, &headers, &wallet).await?;
    let bytes = decode_bounded(&request.transaction_b64, MAX_TRANSACTION_BYTES)?;
    let transaction: VersionedTransaction = bincode::deserialize(&bytes).map_err(|_| {
        ApiError::bad_request(
            "invalid_transaction",
            "The transaction is not valid Solana wire data.",
        )
    })?;
    let requested = request_approval(&state, &tenant, &transaction).await?;
    Ok((StatusCode::ACCEPTED, Json(requested)).into_response())
}

/// Store `transaction` for the approval of `tenant`'s wallet owner.
async fn request_approval(
    state: &AppState,
    tenant: &TenantRecord,
    transaction: &VersionedTransaction,
) -> Result<ApprovalRequested, ApiError> {
    let wallet = crate::approval::inspect::parse_address(&tenant.pubkey)
        .ok_or_else(|| signing_denied("The hosted wallet address is invalid."))?;
    let approval = state
        .approvals()
        .create(NewApproval {
            wallet,
            app: App {
                name: "pay CLI".to_string(),
                host: "cli".to_string(),
                kind: GrantKind::Cli,
            },
            summary: CLI_SUMMARY,
            amount_usd_minor: None,
            transaction,
        })
        .await
        .map_err(|error| match error {
            CreateError::Refused(why) => signing_denied(format!(
                "This transaction cannot be approved from a pay.sh wallet: {why}."
            )),
            CreateError::TooManyPending => ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_pending",
                "Too many payments are waiting for approval. Approve or deny them on \
                 connect.pay.sh first.",
            ),
            CreateError::Store(error) => error.into(),
        })?;
    tracing::info!(wallet = %tenant.pubkey, "CLI payment waiting for its owner's approval");
    Ok(ApprovalRequested {
        approval_url: state.approval_page_url(&approval.id),
        expires_at: approval.expires_at_ms / 1_000,
        approval_id: approval.id,
    })
}

/// Where an approval the CLI asked for stands.
#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case", tag = "status")]
pub enum ApprovalState {
    Pending,
    /// The owner signed: the transaction, with the blockhash they signed
    /// over and their signature in place.
    Signed {
        transaction_b64: String,
        signature: String,
        /// Whether every required signature is now present.
        complete: bool,
    },
    Denied,
    Expired,
}

/// `GET /v1/wallets/{wallet}/approvals/{id}`
pub async fn approval(
    State(state): State<AppState>,
    Path((wallet, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Json<ApprovalState>, ApiError> {
    let tenant = authenticate_wallet(&state, &headers, &wallet).await?;
    if id.is_empty() || id.len() > ID_CHARS_MAX || !is_base64url_alphabet(&id) {
        return Err(unknown_approval());
    }
    let approval = state
        .approvals()
        .get(&id, &tenant.pubkey)
        .await?
        .ok_or_else(unknown_approval)?;
    Ok(Json(approval_state(&approval, state.kv().now())?))
}

fn approval_state(approval: &Approval, now_ms: u64) -> Result<ApprovalState, ApiError> {
    Ok(match &approval.status {
        Status::Denied => ApprovalState::Denied,
        Status::Pending if approval.is_expired(now_ms) => ApprovalState::Expired,
        Status::Pending => ApprovalState::Pending,
        Status::Signed { signature } => {
            // Rebuilt and checked here, as the hosted connector does before
            // it uses a signature: the CLI receives nothing unverified.
            let transaction = approval.signed_transaction().map_err(|why| {
                tracing::error!(why, "a signed approval does not match its payment");
                ApiError::new(
                    StatusCode::BAD_GATEWAY,
                    "approval_unusable",
                    "The approval could not be used. Ask for the payment again.",
                )
            })?;
            let complete = transaction
                .signatures
                .iter()
                .all(|s| *s != solana_signature::Signature::default());
            let wire = bincode::serialize(&transaction)
                .expect("an in-memory transaction always serializes");
            ApprovalState::Signed {
                transaction_b64: STANDARD.encode(wire),
                signature: signature.clone(),
                complete,
            }
        }
    })
}

/// `POST /v1/wallets/{wallet}/sign-message`: never signed. Bytes that are
/// not a transaction cannot be shown to the owner as what they are.
pub async fn sign_message(
    State(state): State<AppState>,
    Path(wallet): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    authenticate_wallet(&state, &headers, &wallet).await?;
    Err(ApiError::new(
        StatusCode::FORBIDDEN,
        "message_signing_not_allowed",
        "A pay.sh wallet signs payments only, each approved by its owner.",
    ))
}

fn signing_denied(message: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, "signing_denied", message)
}

fn unknown_approval() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "unknown_approval",
        "That payment is not waiting on this wallet.",
    )
}

/// The tenant a CLI token stands for.
async fn authenticate(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<std::sync::Arc<TenantRecord>, ApiError> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(unauthorized)?;
    let subject = state
        .cli()
        .authenticate(token)
        .await?
        .ok_or_else(unauthorized)?;
    state
        .tenants()
        .get(&subject)
        .await?
        .ok_or_else(unauthorized)
}

async fn authenticate_wallet(
    state: &AppState,
    headers: &HeaderMap,
    wallet: &str,
) -> Result<std::sync::Arc<TenantRecord>, ApiError> {
    let tenant = authenticate(state, headers).await?;
    if tenant.wallet_id != wallet {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "wallet_not_found",
            "That wallet does not belong to this CLI token.",
        ));
    }
    Ok(tenant)
}

fn decode_bounded(value: &str, limit: usize) -> Result<Vec<u8>, ApiError> {
    if value.len() > limit.saturating_mul(2) {
        return Err(ApiError::bad_request(
            "payload_too_large",
            "Signing payload is too large.",
        ));
    }
    let bytes = STANDARD
        .decode(value)
        .map_err(|_| ApiError::bad_request("invalid_payload", "Signing payload must be base64."))?;
    if bytes.len() > limit {
        return Err(ApiError::bad_request(
            "payload_too_large",
            "Signing payload is too large.",
        ));
    }
    Ok(bytes)
}

fn unauthorized() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "invalid_token",
        "A valid CLI token is required.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::inspect::tests::{transfer, unsigned};
    use ed25519_dalek::{Signer, SigningKey};
    use solana_hash::Hash;
    use solana_pubkey::Pubkey;
    use solana_signature::Signature;

    const TOKEN_PROGRAM: Pubkey =
        Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");

    fn owner() -> (SigningKey, TenantRecord) {
        let key = SigningKey::from_bytes(&[11; 32]);
        let pubkey = Pubkey::new_from_array(key.verifying_key().to_bytes()).to_string();
        let tenant = TenantRecord {
            subject: "sub_cli".to_string(),
            account_name: crate::tenants::CONNECTOR_ACCOUNT.to_string(),
            provider: "privy".to_string(),
            wallet_id: "wallet_1".to_string(),
            pubkey,
            policy: crate::tenants::DEFAULT_POLICY,
            recipients: crate::tenants::DEFAULT_RECIPIENTS,
        };
        (key, tenant)
    }

    fn payment(tenant: &TenantRecord) -> VersionedTransaction {
        let wallet: Pubkey = tenant.pubkey.parse().unwrap();
        let sponsor = Pubkey::new_from_array([201; 32]);
        let payee = Pubkey::new_from_array([202; 32]);
        unsigned(
            &sponsor,
            &[transfer(&wallet, &payee, 50_000, &TOKEN_PROGRAM)],
        )
    }

    async fn state_of(state: &AppState, tenant: &TenantRecord, id: &str) -> ApprovalState {
        let approval = state
            .approvals()
            .get(id, &tenant.pubkey)
            .await
            .unwrap()
            .expect("the approval exists");
        approval_state(&approval, state.kv().now()).unwrap()
    }

    /// The CLI asks, the owner signs on connect.pay.sh, and the CLI gets a
    /// transaction signed by the owner over the blockhash they saw.
    #[tokio::test]
    async fn a_cli_payment_is_signed_by_the_owner_not_by_pay_connect() {
        let state = AppState::new("https://mcp.test").with_pages_url("https://connect.test");
        let (key, tenant) = owner();
        let transaction = payment(&tenant);
        let requested = request_approval(&state, &tenant, &transaction)
            .await
            .unwrap();
        assert_eq!(
            requested.approval_url,
            format!("https://connect.test/a/{}", requested.approval_id)
        );
        assert_eq!(
            state_of(&state, &tenant, &requested.approval_id).await,
            ApprovalState::Pending
        );

        let blockhash = Hash::new_from_array([4; 32]);
        let wire = state
            .approvals()
            .prepare(&requested.approval_id, &tenant.pubkey, blockhash)
            .await
            .unwrap();
        let prepared: VersionedTransaction = bincode::deserialize(&wire).unwrap();
        let signature = Signature::from(key.sign(&prepared.message.serialize()).to_bytes());
        state
            .approvals()
            .sign(&requested.approval_id, &tenant.pubkey, signature)
            .await
            .unwrap();

        let ApprovalState::Signed {
            transaction_b64,
            signature: reported,
            complete,
        } = state_of(&state, &tenant, &requested.approval_id).await
        else {
            panic!("the owner signed");
        };
        assert_eq!(reported, signature.to_string());
        assert!(!complete, "the sponsor has not signed yet");
        let signed: VersionedTransaction =
            bincode::deserialize(&STANDARD.decode(transaction_b64).unwrap()).unwrap();
        assert_eq!(*signed.message.recent_blockhash(), blockhash);
        let mut expected = transaction.message.clone();
        expected.set_recent_blockhash(blockhash);
        assert_eq!(signed.message, expected, "only the blockhash changed");
        let wallet: Pubkey = tenant.pubkey.parse().unwrap();
        let index = signed
            .message
            .static_account_keys()
            .iter()
            .position(|key| *key == wallet)
            .unwrap();
        assert!(signed.signatures[index].verify(wallet.as_ref(), &signed.message.serialize()));
    }

    #[tokio::test]
    async fn a_denied_or_unknown_cli_payment_yields_no_signature() {
        let state = AppState::new("https://mcp.test");
        let (_, tenant) = owner();
        let requested = request_approval(&state, &tenant, &payment(&tenant))
            .await
            .unwrap();
        state
            .approvals()
            .deny(&requested.approval_id, &tenant.pubkey)
            .await
            .unwrap();
        assert_eq!(
            state_of(&state, &tenant, &requested.approval_id).await,
            ApprovalState::Denied
        );
        // Another wallet's token cannot read it.
        let other = Pubkey::new_from_array([9; 32]).to_string();
        assert!(
            state
                .approvals()
                .get(&requested.approval_id, &other)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn a_transaction_that_is_not_a_plain_payment_is_refused_outright() {
        let state = AppState::new("https://mcp.test");
        let (_, tenant) = owner();
        let wallet: Pubkey = tenant.pubkey.parse().unwrap();
        let payee = Pubkey::new_from_array([202; 32]);
        // The wallet pays the fee.
        let transaction = unsigned(&wallet, &[transfer(&wallet, &payee, 1, &TOKEN_PROGRAM)]);
        let refused = request_approval(&state, &tenant, &transaction)
            .await
            .unwrap_err();
        assert_eq!(refused.status, StatusCode::FORBIDDEN);
        assert!(
            state
                .approvals()
                .pending(&tenant.pubkey)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn an_oversized_or_malformed_payload_is_refused() {
        assert!(
            decode_bounded(
                &"A".repeat(MAX_TRANSACTION_BYTES * 2 + 4),
                MAX_TRANSACTION_BYTES
            )
            .is_err()
        );
        assert!(decode_bounded("not base64!", MAX_TRANSACTION_BYTES).is_err());
        assert!(decode_bounded(&STANDARD.encode([0_u8; 8]), MAX_TRANSACTION_BYTES).is_ok());
    }
}
