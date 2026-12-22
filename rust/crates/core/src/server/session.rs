//! Server-side session intent — channel lifecycle and voucher verification.
//!
//! Wraps [`pay_kit::mpp::server::session::SessionServer`] with an in-memory
//! channel store and provides challenge issuance + action dispatch that fits
//! the pay-core middleware pattern.
//!
//! # Pull-mode session flow
//!
//! ```text
//! Client sends `open` with deterministic payment-channel fields
//!   │
//!   ▼
//! Server validates the fields against the challenge and opens the channel
//!   │
//!   ▼
//! Server records channel state; the client signs vouchers for that channel
//! ```
//!
use pay_kit::core::payment_channel::payer_refund::{
    DistributeClearance, ObservedAccount, PayerRefund,
};
use pay_kit::core::tx_pipeline::{TxPipeline, TxPipelineError};
use pay_kit::mpp::blockhash::BlockhashCache;
use pay_kit::mpp::program::payment_channels::generated::generated::types::ChannelStatus;
use pay_kit::mpp::server::session::{SealParams, SessionConfig, SessionOpenContext, SessionServer};
use pay_kit::mpp::settlement::worker::{RpcBroadcaster, SettlementConfig, SettlementHandle, spawn};
use pay_kit::mpp::solana_keychain::TransactionSigner;
use pay_kit::mpp::store::{
    ChannelLifecycle, ChannelState, ChannelStore, MemoryChannelStore, StoreError,
};
use pay_kit::mpp::{
    Base64UrlJson, ChallengeEcho, PaymentChallenge, SessionAction, SessionRequest,
    SessionVoucherSigner, UsePayload, parse_authorization,
};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Duration, Instant};

use crate::server::telemetry;
use crate::{Error, Result};

const INTENT: &str = "session";
const METHOD: &str = "solana";
const DEFAULT_REALM: &str = "MPP Session";

const VERIFIED_CHALLENGE_CACHE_ENTRIES: usize = 1_024;

thread_local! {
    /// Challenge echoes rotate slowly compared with voucher traffic. Keep a
    /// tiny worker-local cache so a valid echo is HMAC-checked and its embedded
    /// session request decoded once per worker, rather than once per voucher.
    /// Every echoed field and the binding secret are compared on a hit; an id
    /// collision or altered echo therefore still takes the fail-closed path.
    static VERIFIED_CHALLENGES: RefCell<VerifiedChallengeCache> =
        RefCell::new(VerifiedChallengeCache::default());
}

#[derive(Default)]
struct VerifiedChallengeCache {
    entries: HashMap<String, VerifiedChallenge>,
    insertion_order: VecDeque<String>,
}

impl VerifiedChallengeCache {
    fn get(&self, binding_secret: &str, echo: &ChallengeEcho) -> Option<SessionRequest> {
        self.entries
            .get(&echo.id)
            .filter(|cached| cached.matches(binding_secret, echo))
            .map(|cached| cached.decoded.clone())
    }

    fn insert(&mut self, binding_secret: &str, echo: &ChallengeEcho, decoded: SessionRequest) {
        if self.entries.contains_key(&echo.id) {
            self.entries.insert(
                echo.id.clone(),
                VerifiedChallenge::new(binding_secret, echo, decoded),
            );
            return;
        }
        while self.entries.len() >= VERIFIED_CHALLENGE_CACHE_ENTRIES {
            let Some(oldest) = self.insertion_order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.insertion_order.push_back(echo.id.clone());
        self.entries.insert(
            echo.id.clone(),
            VerifiedChallenge::new(binding_secret, echo, decoded),
        );
    }
}

#[derive(Clone)]
struct VerifiedChallenge {
    binding_secret: String,
    id: String,
    realm: String,
    method: String,
    intent: String,
    request: String,
    expires: Option<String>,
    digest: Option<String>,
    opaque: Option<String>,
    decoded: SessionRequest,
}

impl VerifiedChallenge {
    fn matches(&self, binding_secret: &str, echo: &ChallengeEcho) -> bool {
        self.binding_secret == binding_secret
            && self.id == echo.id
            && self.realm == echo.realm
            && self.method == echo.method.as_str()
            && self.intent == echo.intent.as_str()
            && self.request == echo.request.raw()
            && self.expires == echo.expires
            && self.digest == echo.digest
            && self.opaque.as_deref() == echo.opaque.as_ref().map(Base64UrlJson::raw)
    }

    fn new(binding_secret: &str, echo: &ChallengeEcho, decoded: SessionRequest) -> Self {
        Self {
            binding_secret: binding_secret.to_string(),
            id: echo.id.clone(),
            realm: echo.realm.clone(),
            method: echo.method.as_str().to_string(),
            intent: echo.intent.as_str().to_string(),
            request: echo.request.raw().to_string(),
            expires: echo.expires.clone(),
            digest: echo.digest.clone(),
            opaque: echo.opaque.as_ref().map(|value| value.raw().to_string()),
            decoded,
        }
    }
}

/// Rejection message fragments for session errors that will never clear on
/// retry: the channel, credential, or proof they name cannot become valid
/// again without a fresh session. A payer proxy caching a `use` credential
/// must treat any of these as proof the cached session is dead, not a
/// transient store hiccup — pinned here so the two sides can't drift apart.
pub mod terminal_errors {
    /// The channel a cached credential names no longer exists in the store.
    pub const UNKNOWN_CHANNEL: &str = "unknown session channel";
    /// The credential's challenge echo does not verify against this server's
    /// challenge-binding secret (forged, replayed, or for a different server).
    pub const CHALLENGE_ECHO_MISMATCH: &str =
        "session credential echoes a challenge this server did not issue";
    /// A `use` action against a channel that isn't operator-signed.
    pub const OPERATOR_ONLY: &str = "use is only valid for operator-signed sessions";
    /// The channel predates reusable-proof binding; only re-opening fixes it.
    pub const PREDATES_PROOF_BINDING: &str = "predates proof binding";
    /// The bearer proof presented doesn't match what was bound at open.
    pub const PROOF_MISMATCH: &str = "does not match the proof bound at open";
    /// The channel was closed, sealed or distributed on-chain.
    pub const CLOSED_ONCHAIN: &str = "payment channel is no longer open on-chain";
}
fn session_close_already_finalized(message: &str) -> bool {
    message.contains("already finalized")
}

fn session_close_needs_reconciliation(message: &str) -> bool {
    message.contains("Close already requested") || message.contains("Channel is already sealed")
}

/// Challenge-binding secret for one endpoint of an operator serving several
/// from one root secret, so a challenge minted for one endpoint (and the
/// session opened from it) never verifies at another.
pub fn endpoint_challenge_binding_secret(secret: &str, endpoint_id: &str) -> String {
    use base64::Engine as _;
    use hmac::{Hmac, Mac};
    let mut mac = <Hmac<sha2::Sha256> as Mac>::new_from_slice(secret.as_bytes())
        .expect("HMAC accepts any key length");
    mac.update(b"pay-session-endpoint\0");
    mac.update(endpoint_id.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

/// Keep a simulation refusal distinguishable from a transient failure: the
/// first means this open can never land, the second may clear on retry. A
/// simulation can itself fail transiently (an RPC node behind the client's
/// blockhash, a full block), so only the other simulation errors are
/// reported as a refusal.
fn session_open_error(error: pay_kit::mpp::Error) -> Error {
    match error {
        pay_kit::mpp::Error::SimulationFailed(ref message)
            if !simulation_error_is_transient(message) =>
        {
            Error::SessionOpenRejected(error.to_string())
        }
        other => Error::Mpp(format!("Session open failed: {other}")),
    }
}

/// Solana `TransactionError` variants a simulation can report while the same
/// signed transaction may still land: the RPC node has not seen the
/// blockhash yet, an account is locked by another transaction in flight, or
/// the block or the cluster has no room right now. Every other error (an
/// instruction failing, as for insufficient funds) repeats on retry.
const TRANSIENT_SIMULATION_ERRORS: &[&str] = &[
    "BlockhashNotFound",
    "AccountInUse",
    "ClusterMaintenance",
    "WouldExceedMaxBlockCostLimit",
    "WouldExceedMaxAccountCostLimit",
    "WouldExceedAccountDataBlockLimit",
    "WouldExceedAccountDataTotalLimit",
];

/// Whether pay-kit's simulation failure `message` names a transient
/// `TransactionError`. pay-kit formats it as `... failed simulation: <err>`,
/// with the RPC's error JSON: a string for a unit variant
/// (`"BlockhashNotFound"`), an object for one with data
/// (`{"InstructionError":[0,{"Custom":1}]}`). An unparseable message is
/// treated as a refusal, which is what it was before this distinction.
fn simulation_error_is_transient(message: &str) -> bool {
    let Some((_, reason)) = message.rsplit_once("failed simulation: ") else {
        return false;
    };
    let name = match serde_json::from_str::<serde_json::Value>(reason.trim()) {
        Ok(serde_json::Value::String(name)) => name,
        Ok(serde_json::Value::Object(map)) if map.len() == 1 => map
            .into_iter()
            .next()
            .map(|(name, _)| name)
            .unwrap_or_default(),
        _ => return false,
    };
    TRANSIENT_SIMULATION_ERRORS.contains(&name.as_str())
}

/// The per-request price a voucher must pay: the authenticated challenge
/// amount, never the static session config amount.
fn voucher_request_amount(request: &SessionRequest) -> Result<u64> {
    match request.amount.parse::<u64>() {
        Ok(amount) if amount > 0 => Ok(amount),
        _ => Err(Error::PaymentRejected(format!(
            "session challenge amount `{}` is not a positive base-unit amount",
            request.amount
        ))),
    }
}

// ── Session outcome ────────────────────────────────────────────────────────

/// The result of processing a session action.
#[derive(Debug)]
pub enum SessionOutcome {
    /// `open` or `topup` — channel state after the action and the on-chain
    /// transaction signature that authorized it.
    Active {
        /// Boxed: this is by far the largest payload in the enum, and every
        /// other variant would otherwise be moved around at its size.
        state: Box<ChannelState>,
        signature: Option<String>,
        /// The request's authentication under an operator-signed session: a
        /// `use` proof, or the proof an `open` bound. `None` for a client-signed
        /// session and for a `topUp`, which authenticates no request. Only a
        /// request carrying one can be charged.
        delegated: Option<Arc<DelegatedUse>>,
    },
    /// `voucher` accepted — channel id + new settled cumulative (base units).
    Voucher {
        channel_id: String,
        cumulative: u64,
        verified_payer: Option<String>,
    },
    /// `close` accepted — `SealParams` carries what's needed to submit the
    /// on-chain settle+seal + distribute transactions.
    Closed {
        /// Boxed for the same reason as `Active`'s state: it is large enough
        /// that carrying it inline would size the whole enum by it.
        params: Box<SealParams>,
        signature: Option<String>,
    },
}

/// State needed to emit a canonical receipt after delegated usage is accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DelegatedUsageAuthorization {
    pub cumulative: u64,
    pub idle_timeout_seconds: u32,
}

/// A request authenticated under an operator-signed session, the only thing
/// a delegated charge takes (draft-solana-session-00 §Debit Processing: the
/// request is authenticated before it is charged).
///
/// [`SessionMpp`] creates one only after PayKit accepted the request's proof
/// (`authenticate_use`). The request is one record in PayKit under its own
/// idempotency key, charged up to its running total: each charge asks for
/// what the request has been charged so far plus the new usage, so a retry
/// of a charge after an ambiguous store result replays instead of charging
/// twice, and a stream of charges stays one record rather than one per
/// chunk. A request's charges run one at a time. The key is generated per
/// admitted request, never taken from the client: a client retry is a new
/// request and is served (and charged) again.
pub struct DelegatedUse {
    payload: UsePayload,
    challenge_id: String,
    request_key: String,
    /// What PayKit has charged this request so far.
    charged: std::sync::atomic::AtomicU64,
}

impl DelegatedUse {
    /// The authenticated channel.
    pub fn channel_id(&self) -> &str {
        &self.payload.channel_id
    }

    /// The request's total once `amount` more is charged.
    fn total_with(&self, amount: u64) -> Result<u64> {
        self.charged
            .load(Ordering::SeqCst)
            .checked_add(amount)
            .ok_or_else(|| Error::Mpp("delegated request total overflow".to_string()))
    }
}

#[cfg(test)]
impl DelegatedUse {
    /// Test support: bind `channel_id`'s stored record to a fixed test
    /// payer's proof (deterministic, so binding twice keeps the first proof)
    /// and return an authenticated request for it. The charge still runs
    /// PayKit's `authenticate_use` against the stored binding.
    pub(crate) async fn for_test(session: &SessionMpp, channel_id: &str) -> Arc<Self> {
        let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let store = &session.operator_runtime.channel_store;
        let state = store
            .get_channel(channel_id)
            .await
            .unwrap()
            .expect("seed the channel before authenticating a request on it");
        let opening = if state.opening_challenge_id.is_empty() {
            "test-opening".to_string()
        } else {
            state.opening_challenge_id.clone()
        };
        let proof =
            pay_kit::mpp::SessionAuthentication::sign(opening.clone(), channel_id, &key).unwrap();
        let bound = serde_json::to_string(&proof).unwrap();
        let payer = proof.payer.clone();
        store
            .update_channel(
                channel_id,
                Box::new(move |state| {
                    let mut state = state.expect("seeded channel");
                    state.payer = payer;
                    state.authentication = Some(bound);
                    state.opening_challenge_id = opening;
                    Ok(state)
                }),
            )
            .await
            .unwrap();
        Arc::new(Self {
            payload: UsePayload {
                channel_id: channel_id.to_string(),
                authentication: proof,
            },
            challenge_id: "test-request".to_string(),
            request_key: format!("test-{}", uuid::Uuid::new_v4().simple()),
            charged: std::sync::atomic::AtomicU64::new(0),
        })
    }
}

impl std::fmt::Debug for DelegatedUse {
    // The proof is a bearer credential: never format it.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DelegatedUse")
            .field("channel_id", &self.payload.channel_id)
            .field("request_key", &self.request_key)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
struct SessionOperatorRuntime {
    server: Arc<SessionServer<Arc<dyn ChannelStore>>>,
    config: SessionConfig,
    channel_store: Arc<dyn ChannelStore>,
    rpc_url: Option<String>,
    network: String,
    token_program: String,
    payment_channel_signer: Arc<Mutex<Option<Arc<dyn TransactionSigner>>>>,
    committed_watermarks: Arc<dashmap::DashMap<String, u64>>,
    reserved_capacity: Arc<Mutex<HashMap<String, u64>>>,
    delegated_voucher_lock: Arc<tokio::sync::Mutex<()>>,
    /// Channel id → on-chain settlement signature, recorded when the channel
    /// finalizes. Surfaced via the `/sessions/receipt/:channelId` poll so the
    /// playground can show the settle receipt URL (sessions settle out-of-band
    /// at idle-close, so there's no per-request settlement header like x402).
    settlement_signatures: Arc<Mutex<HashMap<String, String>>>,
    /// Batched settlement worker, spawned lazily on first close (the signer is
    /// set after construction). Concurrent closes pack into shared txs.
    settlement_worker: Arc<tokio::sync::OnceCell<SettlementHandle>>,
    /// Wakes the lifecycle runloop when a close defers its payout, so the
    /// retry runs even with automatic close disabled.
    payout_deferred: Arc<tokio::sync::Notify>,
}

impl SessionOperatorRuntime {
    async fn transaction_pipeline(&self) -> Result<TxPipeline> {
        self.server
            .transaction_pipeline()
            .await
            .map_err(|error| Error::Mpp(format!("payment-channel RPC pipeline: {error}")))
    }

    fn reserve_capacity(&self, channel_id: &str, amount: u64) -> bool {
        let Ok(mut reservations) = self.reserved_capacity.lock() else {
            return false;
        };
        if reservations.contains_key(channel_id) {
            return false;
        }
        reservations.insert(channel_id.to_string(), amount);
        true
    }
    fn release_capacity(&self, channel_id: &str) {
        if let Ok(mut reservations) = self.reserved_capacity.lock() {
            reservations.remove(channel_id);
        }
    }
    fn record_committed_watermark(&self, session_id: impl Into<String>, cumulative: u64) {
        self.committed_watermarks
            .entry(session_id.into())
            .and_modify(|current| *current = (*current).max(cumulative))
            .or_insert(cumulative);
    }

    fn record_settlement_signature(&self, channel_id: impl Into<String>, signature: String) {
        if let Ok(mut sigs) = self.settlement_signatures.lock() {
            sigs.insert(channel_id.into(), signature);
        }
    }

    fn settlement_signature(&self, channel_id: &str) -> Option<String> {
        self.settlement_signatures
            .lock()
            .ok()
            .and_then(|sigs| sigs.get(channel_id).cloned())
    }

    fn payment_channel_signer(&self) -> Option<Arc<dyn TransactionSigner>> {
        self.payment_channel_signer
            .lock()
            .ok()
            .and_then(|signer| signer.clone())
    }

    /// Push the latest accepted cumulative voucher on-chain without sealing
    /// the channel. The on-chain watermark is read first, so retries are
    /// idempotent and a successfully landed watermark is not re-broadcast on
    /// every lifecycle tick.
    async fn operator_push_watermark(
        &self,
        channel_id: &str,
        min_delta: MinSettleDelta,
    ) -> Result<bool> {
        let Some(signer) = self.payment_channel_signer() else {
            // Verification-only servers have no authority to settle. Idle
            // close retains its existing no-op behavior for these instances.
            return Ok(false);
        };
        if self.rpc_url.is_none() {
            return Ok(false);
        }
        let tx_pipeline = self.transaction_pipeline().await?;
        let params = self
            .server
            .seal_params(channel_id)
            .await
            .map_err(|e| Error::Mpp(format!("Failed to get watermark params: {e}")))?;
        if params.settled == 0 {
            return Ok(false);
        }

        let channel = self.fetch_payment_channel(channel_id).await?;
        let Some(channel) = channel else {
            // A missing/deallocated channel has nothing left to settle.
            return Ok(false);
        };
        // Only OPEN channels accept an intermediate settle. CLOSING/SEALED/
        // DISTRIBUTED channels are already advancing through the close path.
        // The operator pays every settle, so an advance below `min_delta`
        // waits for more usage or the close.
        if channel.status != 0 || !min_delta.covers(channel.settlement.settled, params.settled) {
            return Ok(false);
        }

        let authorized_signer = params.authorized_signer.ok_or_else(|| {
            Error::Mpp("payment-channel watermark missing authorized signer".to_string())
        })?;
        let voucher_signature = params.voucher_signature.as_deref().ok_or_else(|| {
            Error::Mpp("payment-channel watermark missing voucher signature".to_string())
        })?;
        let signature = decode_voucher_signature(voucher_signature)?;
        let expires_at = params.voucher_expires_at.ok_or_else(|| {
            Error::Mpp("payment-channel watermark missing voucher expiry".to_string())
        })?;
        let instructions = pay_kit::mpp::program::payment_channels::build_settle_instructions(
            &params.channel_id,
            &authorized_signer,
            &signature,
            params.settled,
            expires_at,
            &params.program_id,
        )
        .map_err(|e| Error::Mpp(format!("failed to build watermark instruction: {e}")))?;

        let operator = signer.pubkey();
        let handle = self
            .settlement_worker
            .get_or_init(|| {
                let signer = Arc::clone(&signer);
                let tx_pipeline = tx_pipeline.clone();
                let rpc_url = self.rpc_url.clone();
                async move {
                    let tx_version = settlement_tx_version(rpc_url).await;
                    spawn(
                        SettlementConfig::new(operator, signer).with_tx_version(tx_version),
                        Arc::new(RpcBroadcaster::with_pipeline(tx_pipeline)),
                    )
                }
            })
            .await;
        let signature = handle
            .settle(params.channel_id.to_string(), instructions)
            .await
            .map_err(|e| Error::Mpp(format!("payment-channel watermark settlement: {e}")))?;
        tracing::debug!(
            channel_id,
            cumulative = params.settled,
            %signature,
            "payment-channel watermark broadcast"
        );
        Ok(true)
    }

    /// Record a server-initiated close request on the channel state.
    ///
    /// The wire `close` action authenticates the caller (client voucher or
    /// operator-bound payer proof), so idle close cannot go through
    /// [`SessionServer::process_close`] — the server closes on its own
    /// authority and seals at the highest accepted watermark.
    ///
    /// `observed` is the idle lifecycle a due scan saw: the claim only lands
    /// if the record still carries it, so a voucher that re-armed the
    /// deadline after the scan keeps the channel open.
    async fn request_server_close(
        &self,
        channel_id: &str,
        observed: Option<ChannelLifecycle>,
    ) -> Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let server = Arc::clone(&self.server);
        self.channel_store
            .update_channel(
                channel_id,
                Box::new(move |state| {
                    let mut state = state
                        .ok_or_else(|| StoreError::Internal("Channel not found".to_string()))?;
                    server
                        .require_channel_binding(&state)
                        .map_err(|error| StoreError::Internal(error.to_string()))?;
                    if state.sealed {
                        return Err(StoreError::Internal(
                            "Channel is already sealed".to_string(),
                        ));
                    }
                    if state.close_requested_at.is_some() {
                        return Err(StoreError::Internal("Close already requested".to_string()));
                    }
                    if observed.is_some() && state.lifecycle != observed {
                        return Err(StoreError::Internal(
                            IDLE_CLOSE_LIFECYCLE_CHANGED.to_string(),
                        ));
                    }
                    state.close_requested_at = Some(now);
                    Ok(state)
                }),
            )
            .await
            .map_err(|error| Error::Mpp(format!("Session auto-close failed: {error}")))?;
        Ok(())
    }

    async fn operator_close_channel(
        &self,
        channel_id: &str,
        observed: Option<ChannelLifecycle>,
    ) -> Result<SessionCloseResult> {
        if self.channel_is_tombstoned_on_chain(channel_id).await {
            self.server
                .mark_sealed(channel_id)
                .await
                .map_err(|e| Error::Mpp(format!("Failed to mark session sealed: {e}")))?;
            return Ok(SessionCloseResult::AlreadyFinalized);
        }

        match self.request_server_close(channel_id, observed).await {
            Ok(()) => {}
            Err(error) if error.to_string().contains(IDLE_CLOSE_LIFECYCLE_CHANGED) => {
                return Ok(SessionCloseResult::Rearmed);
            }
            Err(error) if session_close_already_finalized(&error.to_string()) => {
                return Ok(SessionCloseResult::AlreadyFinalized);
            }
            Err(error) if session_close_needs_reconciliation(&error.to_string()) => {}
            Err(error) => return Err(error),
        }
        let params = self
            .server
            .seal_params(channel_id)
            .await
            .map_err(|e| Error::Mpp(format!("Failed to get seal params: {e}")))?;

        self.record_committed_watermark(params.channel_id.to_string(), params.settled);
        let settlement = self.submit_payment_channel_settlement(&params).await;
        let signature = match settlement {
            Ok(signature) => signature,
            Err(_error) if self.channel_is_tombstoned_on_chain(channel_id).await => {
                self.server
                    .mark_sealed(channel_id)
                    .await
                    .map_err(|e| Error::Mpp(format!("Failed to mark session sealed: {e}")))?;
                return Ok(SessionCloseResult::AlreadyFinalized);
            }
            Err(error) => return Err(error),
        };
        if let Some(settlement) = signature {
            self.finish_close(&params.channel_id.to_string(), &settlement)
                .await?;
            // Retain the settle signature so `/sessions/receipt/:channelId` can
            // surface the on-chain receipt URL (sessions settle out-of-band).
            self.record_settlement_signature(
                params.channel_id.to_string(),
                settlement.signature.clone(),
            );
            telemetry::record_payment_channel_closed(
                &settlement.signature,
                &params.channel_id.to_string(),
            );
        }

        Ok(SessionCloseResult::Closed {
            settled: params.settled,
        })
    }

    async fn channel_is_tombstoned_on_chain(&self, channel_id: &str) -> bool {
        if self.rpc_url.is_none() {
            return false;
        }
        let Ok(channel) = solana_pubkey::Pubkey::from_str(channel_id) else {
            return false;
        };
        let Ok(pipeline) = self.transaction_pipeline().await else {
            return false;
        };
        let Ok(deployment) = self.config.channel_deployment() else {
            return false;
        };
        pipeline
            .read_owned_account_data(channel, None, deployment.program_id)
            .await
            .map(|account| account.is_some_and(|data| data.as_slice() == [2]))
            .unwrap_or(false)
    }

    async fn fetch_payment_channel(
        &self,
        channel_id: &str,
    ) -> Result<
        Option<pay_kit::mpp::program::payment_channels::generated::generated::accounts::Channel>,
    > {
        self.fetch_payment_channel_account(channel_id)
            .await?
            .map(|data| self.decode_payment_channel(&data))
            .transpose()
    }

    /// The raw payment-channel account, `None` without an RPC or when absent.
    async fn fetch_payment_channel_account(&self, channel_id: &str) -> Result<Option<Vec<u8>>> {
        if self.rpc_url.is_none() {
            return Ok(None);
        }
        let channel = solana_pubkey::Pubkey::from_str(channel_id)
            .map_err(|e| Error::Mpp(format!("invalid payment channel: {e}")))?;
        let deployment = self
            .config
            .channel_deployment()
            .map_err(|error| Error::Mpp(format!("invalid channel deployment: {error}")))?;
        let pipeline = self.transaction_pipeline().await?;
        pipeline
            .read_owned_account_data(channel, None, deployment.program_id)
            .await
            .map_err(|error| Error::Mpp(format!("failed to fetch payment channel: {error}")))
    }

    fn decode_payment_channel(
        &self,
        data: &[u8],
    ) -> Result<pay_kit::mpp::program::payment_channels::generated::generated::accounts::Channel>
    {
        self.config
            .channel_deployment()
            .map_err(|error| Error::Mpp(format!("invalid channel deployment: {error}")))?
            .decode_channel(data)
            .map(|state| state.channel)
            .map_err(|e| Error::Mpp(format!("failed to decode payment channel: {e}")))
    }

    /// Whether this close may also `distribute`. The program forfeits a due
    /// refund to the treasury when the payer's token account cannot take it,
    /// so the kit clears the distribute only once that account is payable, or
    /// once the channel has been sealed for its grace period. A deferred
    /// close lands only the settle-and-seal; the settlement worker
    /// distributes the sealed channel on a later pass.
    async fn distribute_clearance(
        &self,
        pipeline: &TxPipeline,
        params: &SealParams,
        channel_account: &[u8],
        token_program: &solana_pubkey::Pubkey,
    ) -> Result<Option<DistributeClearance>> {
        let refund_account = params
            .payer_refund_account(token_program)
            .map_err(|error| Error::Mpp(format!("payer refund account: {error}")))?;
        let refund_data = match pipeline
            .read_owned_account_data(refund_account, None, *token_program)
            .await
        {
            Ok(data) => Some(data),
            // Held by another program: the kit reports it unpayable.
            Err(TxPipelineError::AccountOwnerMismatch { .. }) => None,
            Err(error) => {
                return Err(Error::Mpp(format!(
                    "failed to fetch payer refund account: {error}"
                )));
            }
        };
        let foreign_owner = solana_pubkey::Pubkey::default();
        let observed = match &refund_data {
            Some(Some(data)) => Some(ObservedAccount {
                owner: *token_program,
                data,
            }),
            Some(None) => None,
            None => Some(ObservedAccount {
                owner: foreign_owner,
                data: &[],
            }),
        };
        let channel_id = params.channel_id.to_string();
        let stored = self
            .channel_store
            .get_channel(&channel_id)
            .await
            .map_err(|error| Error::Mpp(format!("failed to read seal time: {error}")))?;
        let sealed_at = match stored.as_ref().and_then(distribution_deferred_at) {
            Some(deferred_at) => Some(deferred_at),
            None => self
                .server
                .sealed_at(&channel_id)
                .await
                .map_err(|error| Error::Mpp(format!("failed to read seal time: {error}")))?,
        };
        let now = i64::try_from(unix_millis() / 1_000).unwrap_or(i64::MAX);
        let decision = params
            .payer_refund(channel_account, token_program, observed, sealed_at, now)
            .map_err(|error| Error::Mpp(format!("payer refund check: {error}")))?;
        Ok(match decision {
            PayerRefund::Clear(clearance) => Some(clearance),
            PayerRefund::Forfeit {
                clearance,
                refund,
                payer_token_account,
                reason,
            } => {
                tracing::warn!(
                    channel_id,
                    refund,
                    %payer_token_account,
                    reason,
                    "payer refund account stayed unpayable past the grace period; distributing anyway"
                );
                Some(clearance)
            }
            PayerRefund::Deferred {
                refund,
                payer_token_account,
                reason,
                until,
            } => {
                tracing::warn!(
                    channel_id,
                    refund,
                    %payer_token_account,
                    reason,
                    until,
                    "payer refund account cannot take the refund; sealing without distributing"
                );
                None
            }
        })
    }

    async fn submit_payment_channel_settlement(
        &self,
        params: &SealParams,
    ) -> Result<Option<CloseSettlement>> {
        // `settle_and_finalize` requires the **merchant** (recipient) to sign,
        // and for client-voucher pull the recipient is pinned to the settlement
        // signer — so the worker must sign with that. The channel's `rent_payer`
        // is a *non-signer* account on `distribute` that must equal the one
        // recorded at open (else 0xA InvalidChannelRentPayer); it is read from
        // stored and on-chain state, never inferred from a signer.
        let Some(signer) = self.payment_channel_signer() else {
            return Ok(None);
        };
        let tx_pipeline = self.transaction_pipeline().await?;
        let authorized_signer = params.authorized_signer.ok_or_else(|| {
            Error::Mpp("payment-channel settlement missing authorized signer".to_string())
        })?;
        let token_program =
            solana_pubkey::Pubkey::from_str(&self.token_program).map_err(|error| {
                Error::Mpp(format!(
                    "invalid payment-channel token program {}: {error}",
                    self.token_program
                ))
            })?;
        let treasury = payment_channel_treasury_owner(&self.network)?;

        // A periodic watermark push may have landed immediately before this
        // close. Reusing that same cumulative voucher in `settle_and_seal`
        // fails with VoucherWatermarkNotMonotonic (0xEA). When chain already
        // has the latest accepted watermark, seal it without another voucher.
        let channel_id = params.channel_id.to_string();
        let channel_account = self.fetch_payment_channel_account(&channel_id).await?;
        let onchain = channel_account
            .as_deref()
            .map(|data| self.decode_payment_channel(data))
            .transpose()?;
        let onchain_settled = onchain
            .as_ref()
            .map(|channel| channel.settlement.settled)
            .unwrap_or_default();
        let rent_payer = close_rent_payer(
            params.rent_payer,
            onchain
                .as_ref()
                .map(|channel| solana_pubkey::Pubkey::from(channel.rent_payer.to_bytes())),
        )?;
        let voucher_required = close_voucher_required(onchain_settled, params.settled);
        let signature = match (voucher_required, params.voucher_signature.as_deref()) {
            (false, _) => None,
            (true, Some(signature)) => Some(decode_voucher_signature(signature)?),
            (true, None) if params.settled == 0 => None,
            (true, None) => {
                return Err(Error::Mpp(
                    "payment-channel settlement missing highest voucher signature".to_string(),
                ));
            }
        };
        let channel_account = channel_account
            .ok_or_else(|| Error::Mpp(format!("payment channel {channel_id} is not on chain")))?;
        // A distribute inside the open-slot window leaves the PDA rent behind;
        // seal now and let the payout retry distribute once the window passes.
        let clearance = match &onchain {
            Some(channel)
                if !self
                    .past_open_slot_window(&tx_pipeline, channel.open_slot)
                    .await? =>
            {
                None
            }
            _ => {
                self.distribute_clearance(&tx_pipeline, params, &channel_account, &token_program)
                    .await?
            }
        };
        let instructions = close_instructions(
            params,
            &authorized_signer,
            signature.as_ref(),
            rent_payer,
            &treasury,
            &token_program,
            clearance.as_ref(),
        )?;
        let signature = self
            .settle_and_confirm(signer, tx_pipeline, channel_id, instructions)
            .await?;
        Ok(Some(CloseSettlement {
            signature,
            distributed: clearance.is_some(),
        }))
    }

    /// Land `instructions` through the shared batched settlement worker and
    /// wait for confirmation: concurrent closes pack into shared
    /// transactions, signed once by the operator and broadcast.
    async fn settle_and_confirm(
        &self,
        signer: Arc<dyn TransactionSigner>,
        tx_pipeline: TxPipeline,
        channel_id: String,
        instructions: Vec<solana_instruction::Instruction>,
    ) -> Result<String> {
        let operator = signer.pubkey();
        let handle = self
            .settlement_worker
            .get_or_init(|| {
                let signer = Arc::clone(&signer);
                let tx_pipeline = tx_pipeline.clone();
                let rpc_url = self.rpc_url.clone();
                async move {
                    let tx_version = settlement_tx_version(rpc_url).await;
                    spawn(
                        SettlementConfig::new(operator, signer).with_tx_version(tx_version),
                        Arc::new(RpcBroadcaster::with_pipeline(tx_pipeline)),
                    )
                }
            })
            .await;
        let signature = handle
            .settle(channel_id, instructions)
            .await
            .map_err(|e| Error::Mpp(format!("payment-channel settlement: {e}")))?;
        let parsed_signature = solana_signature::Signature::from_str(&signature)
            .map_err(|error| Error::Mpp(format!("invalid settlement signature: {error}")))?;
        match tx_pipeline.confirm(parsed_signature).await {
            Ok(_) => {}
            Err(TxPipelineError::TransactionFailed { reason, .. }) => {
                return Err(Error::Mpp(format!(
                    "payment-channel settlement transaction failed: {reason}"
                )));
            }
            Err(error) => {
                return Err(Error::Mpp(format!(
                    "payment-channel settlement was not confirmed: {error}"
                )));
            }
        }
        Ok(signature)
    }

    /// Record a confirmed close. A close that also distributed finishes the
    /// channel. One whose distribute was deferred leaves the record open to
    /// the lifecycle, which retries the payout (see
    /// [`Self::distribute_deferred`]): marking it sealed would drop it from
    /// every later pass, and a durable store expires sealed records.
    async fn finish_close(&self, channel_id: &str, settlement: &CloseSettlement) -> Result<()> {
        if settlement.distributed {
            return self
                .server
                .mark_sealed(channel_id)
                .await
                .map_err(|e| Error::Mpp(format!("Failed to mark session sealed: {e}")));
        }
        let sealed_at = unix_millis() / 1_000;
        self.channel_store
            .update_channel(
                channel_id,
                Box::new(move |state| {
                    let mut state = state
                        .ok_or_else(|| StoreError::Internal("Channel not found".to_string()))?;
                    state
                        .extra
                        .entry(DISTRIBUTION_DEFERRED_AT_KEY.to_string())
                        .or_insert_with(|| sealed_at.into());
                    Ok(state)
                }),
            )
            .await
            .map_err(|e| Error::Mpp(format!("Failed to record the deferred payout: {e}")))?;
        self.payout_deferred.notify_one();
        Ok(())
    }

    /// Retry the payout of a channel a close sealed without distributing.
    /// Returns whether the channel is finished: distributed now, already
    /// distributed or reclaimed onchain. A refund account that still cannot
    /// take the refund keeps it pending until the kit's deadline, after which
    /// the distribute runs anyway.
    async fn distribute_deferred(&self, channel_id: &str) -> Result<bool> {
        let Some(signer) = self.payment_channel_signer() else {
            return Ok(false);
        };
        let finished = match self.fetch_payment_channel_account(channel_id).await? {
            // Reclaimed or tombstoned: nothing is left to pay out.
            None => true,
            Some(data) if data.as_slice() == [2] => true,
            Some(data) => {
                let channel = self.decode_payment_channel(&data)?;
                if channel.status == ChannelStatus::Distributed as u8 {
                    self.reclaim_distributed(channel_id, &channel, signer)
                        .await?
                } else if channel.status != ChannelStatus::Sealed as u8 {
                    return Ok(false);
                } else {
                    let tx_pipeline = self.transaction_pipeline().await?;
                    if !self
                        .past_open_slot_window(&tx_pipeline, channel.open_slot)
                        .await?
                    {
                        return Ok(false);
                    }
                    let params = self
                        .server
                        .seal_params(channel_id)
                        .await
                        .map_err(|e| Error::Mpp(format!("Failed to get seal params: {e}")))?;
                    let token_program = solana_pubkey::Pubkey::from_str(&self.token_program)
                        .map_err(|error| {
                            Error::Mpp(format!(
                                "invalid payment-channel token program {}: {error}",
                                self.token_program
                            ))
                        })?;
                    let Some(clearance) = self
                        .distribute_clearance(&tx_pipeline, &params, &data, &token_program)
                        .await?
                    else {
                        return Ok(false);
                    };
                    let rent_payer = close_rent_payer(
                        params.rent_payer,
                        Some(solana_pubkey::Pubkey::from(channel.rent_payer.to_bytes())),
                    )?;
                    let treasury = payment_channel_treasury_owner(&self.network)?;
                    let distribute = SealParams {
                        rent_payer: Some(rent_payer),
                        ..params
                    }
                    .distribute_instruction(&treasury, &token_program, &clearance)
                    .map_err(|error| {
                        Error::Mpp(format!("failed to build distribution: {error}"))
                    })?;
                    let signature = self
                        .settle_and_confirm(
                            signer,
                            tx_pipeline,
                            channel_id.to_string(),
                            vec![distribute],
                        )
                        .await?;
                    self.record_settlement_signature(channel_id.to_string(), signature);
                    true
                }
            }
        };
        if finished {
            self.server
                .mark_sealed(channel_id)
                .await
                .map_err(|e| Error::Mpp(format!("Failed to mark session sealed: {e}")))?;
        }
        Ok(finished)
    }

    async fn past_open_slot_window(&self, pipeline: &TxPipeline, open_slot: u64) -> Result<bool> {
        let slot = pipeline
            .current_slot()
            .await
            .map_err(|error| Error::Mpp(format!("failed to read the current slot: {error}")))?;
        Ok(open_slot_window_passed(open_slot, slot))
    }

    /// Return the PDA rent a `distribute` inside the open-slot window left
    /// behind: ours waits past it, but `distribute` is permissionless.
    /// Returns whether nothing is left to do for this channel.
    async fn reclaim_distributed(
        &self,
        channel_id: &str,
        channel: &pay_kit::mpp::program::payment_channels::generated::generated::accounts::Channel,
        signer: Arc<dyn TransactionSigner>,
    ) -> Result<bool> {
        let rent_payer = solana_pubkey::Pubkey::from(channel.rent_payer.to_bytes());
        if rent_payer != signer.pubkey() {
            // Someone else's rent: not ours to spend fees on.
            return Ok(true);
        }
        let tx_pipeline = self.transaction_pipeline().await?;
        if !self
            .past_open_slot_window(&tx_pipeline, channel.open_slot)
            .await?
        {
            return Ok(false);
        }
        let program_id = self
            .config
            .channel_deployment()
            .map_err(|error| Error::Mpp(format!("invalid channel deployment: {error}")))?
            .program_id;
        let channel_key = solana_pubkey::Pubkey::from_str(channel_id)
            .map_err(|e| Error::Mpp(format!("invalid payment channel: {e}")))?;
        let reclaim = pay_kit::mpp::program::payment_channels::build_reclaim_instruction(
            &channel_key,
            &rent_payer,
            &program_id,
        );
        let signature = self
            .settle_and_confirm(signer, tx_pipeline, channel_id.to_string(), vec![reclaim])
            .await?;
        tracing::info!(channel_id, %signature, "reclaimed payment-channel rent");
        Ok(true)
    }
}

/// Whether a `distribute` at `slot` frees the channel PDA. The program
/// deallocates it only past `open_slot + OPEN_SLOT_WINDOW`; earlier it stays
/// `Distributed` until a `reclaim`, allowed only past the same window.
fn open_slot_window_passed(open_slot: u64, slot: u64) -> bool {
    slot > open_slot.saturating_add(pay_kit::mpp::program::payment_channels::OPEN_SLOT_WINDOW)
}

/// A confirmed close: its transaction, and whether it also distributed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloseSettlement {
    pub signature: String,
    pub distributed: bool,
}

/// Where a record keeps when its close sealed the channel without paying it
/// out (unix seconds), inside [`ChannelState::extra`]. Its presence is what
/// the lifecycle retries the distribute for.
const DISTRIBUTION_DEFERRED_AT_KEY: &str = "payDistributionDeferredAt";

fn distribution_deferred_at(state: &ChannelState) -> Option<i64> {
    state.extra.get(DISTRIBUTION_DEFERRED_AT_KEY)?.as_i64()
}

/// Message version for operator settlement transactions, from the same
/// cluster gate that decides what sessions accept: version 1 when active, so
/// a close that only fits version 1 (hooks, many splits) can still settle.
async fn settlement_tx_version(rpc_url: Option<String>) -> pay_kit::core::tx::TxVersion {
    let Some(url) = rpc_url else {
        return pay_kit::core::tx::TxVersion::V0;
    };
    tokio::task::spawn_blocking(move || {
        pay_kit::core::tx::highest(
            &pay_kit::core::tx::TxV1Mode::Auto
                .resolve(&pay_kit::mpp::solana_rpc_client::rpc_client::RpcClient::new(url)),
        )
    })
    .await
    .unwrap_or(pay_kit::core::tx::TxVersion::V0)
}

/// Most distribution recipients a channel may commit to: the most pay-worker's
/// close can distribute in one transaction.
pub const MAX_DISTRIBUTION_RECIPIENTS: usize = 50;

/// Refuse to issue sessions whose distribution could never be paid out.
fn ensure_distributable(recipients: usize) -> Result<()> {
    if recipients > MAX_DISTRIBUTION_RECIPIENTS {
        return Err(Error::Config(format!(
            "session distribution has {recipients} recipients; at most \
             {MAX_DISTRIBUTION_RECIPIENTS} can be distributed"
        )));
    }
    Ok(())
}

/// Reusable session authorization needs the channel open on-chain: a payer
/// may already have closed, sealed or distributed it. Without an RPC there is
/// no chain to consult.
fn require_open_onchain(rpc_configured: bool, status: Option<u8>) -> Result<()> {
    const OPEN: u8 = 0;
    match status {
        Some(OPEN) => Ok(()),
        None if !rpc_configured => Ok(()),
        _ => Err(Error::PaymentRejected(format!(
            "{}; open a new session",
            terminal_errors::CLOSED_ONCHAIN
        ))),
    }
}

/// The atomic settle-and-seal closing a channel, plus its distribute when
/// `clearance` allows it ([`SessionOperatorRuntime::distribute_clearance`]).
fn close_instructions(
    params: &SealParams,
    authorized_signer: &solana_pubkey::Pubkey,
    signature: Option<&[u8; 64]>,
    rent_payer: solana_pubkey::Pubkey,
    treasury: &solana_pubkey::Pubkey,
    token_program: &solana_pubkey::Pubkey,
    clearance: Option<&DistributeClearance>,
) -> Result<Vec<solana_instruction::Instruction>> {
    let mut instructions =
        pay_kit::mpp::program::payment_channels::build_settle_and_seal_instructions(
            &params.recipient,
            &params.channel_id,
            authorized_signer,
            signature,
            params.settled,
            params.voucher_expires_at.unwrap_or(0),
            &params.program_id,
        )
        .map_err(|e| Error::Mpp(format!("failed to build settlement instruction: {e}")))?;
    let Some(clearance) = clearance else {
        return Ok(instructions);
    };
    let distribution = SealParams {
        rent_payer: Some(rent_payer),
        ..params.clone()
    };
    instructions.push(
        distribution
            .distribute_instruction(treasury, token_program, clearance)
            .map_err(|error| Error::Mpp(format!("failed to build distribution: {error}")))?,
    );
    Ok(instructions)
}

/// The rent payer a close must name: the one recorded at open, cross-checked
/// against a fresh channel read when there is one.
fn close_rent_payer(
    stored: Option<solana_pubkey::Pubkey>,
    onchain: Option<solana_pubkey::Pubkey>,
) -> Result<solana_pubkey::Pubkey> {
    match (stored, onchain) {
        (Some(stored), Some(onchain)) if stored != onchain => Err(Error::Mpp(format!(
            "payment-channel rent payer {stored} recorded at open does not match on-chain {onchain}"
        ))),
        (Some(rent_payer), _) | (None, Some(rent_payer)) => Ok(rent_payer),
        (None, None) => Err(Error::Mpp(
            "payment-channel settlement has no recorded rent payer".to_string(),
        )),
    }
}

fn close_voucher_required(onchain_settled: u64, latest_accepted: u64) -> bool {
    onchain_settled < latest_accepted
}

/// Exclusive claim on a delegated session's remaining capacity.
///
/// The claim is released on drop so adapter errors, cancelled requests, and
/// settlement failures cannot strand a channel in the reserved state.
pub struct DelegatedCapacityLease {
    runtime: SessionOperatorRuntime,
    channel_id: String,
    cancel: watch::Sender<bool>,
    heartbeat: tokio::task::JoinHandle<()>,
    durable_id: Option<String>,
    deadline: tokio::time::Instant,
    initial_cumulative: Option<u64>,
}

impl Drop for DelegatedCapacityLease {
    fn drop(&mut self) {
        let _ = self.cancel.send(true);
        self.heartbeat.abort();
        if let Some(id) = self.durable_id.take() {
            let store = Arc::clone(&self.runtime.channel_store);
            let channel = self.channel_id.clone();
            tokio::spawn(async move {
                let result = store
                    .update_channel(
                        &channel,
                        Box::new(move |state| {
                            let mut state = state
                                .ok_or_else(|| StoreError::Internal("Channel not found".into()))?;
                            pay_types::deployment_policy::release(&mut state, &id)
                                .map_err(|error| StoreError::Internal(error.to_string()))?;
                            Ok(state)
                        }),
                    )
                    .await;
                if let Err(error) = result {
                    tracing::warn!(%error, "failed to release deployment reservation; lease will expire");
                }
            });
            return;
        }
        self.runtime.release_capacity(&self.channel_id);
    }
}

impl DelegatedCapacityLease {
    pub fn deadline(&self) -> Option<tokio::time::Instant> {
        self.durable_id.as_ref().map(|_| self.deadline)
    }

    pub async fn require_active(&self, amount: u64) -> Result<()> {
        let Some(id) = self.durable_id.clone() else {
            return Ok(());
        };
        if tokio::time::Instant::now() >= self.deadline {
            return Err(Error::PaymentRejected(
                "deployment request lifetime exceeded".into(),
            ));
        }
        let server = Arc::clone(&self.runtime.server);
        self.runtime
            .channel_store
            .update_channel(
                &self.channel_id,
                Box::new(move |state| {
                    let state =
                        state.ok_or_else(|| StoreError::Internal("Channel not found".into()))?;
                    server
                        .require_channel_binding(&state)
                        .map_err(|error| StoreError::Internal(error.to_string()))?;
                    pay_types::deployment_policy::require_reservation(
                        &state,
                        &id,
                        amount,
                        unix_millis(),
                    )
                    .map_err(|error| StoreError::Internal(error.to_string()))?;
                    Ok(state)
                }),
            )
            .await
            .map_err(|error| Error::PaymentRejected(error.to_string()))?;
        Ok(())
    }
}

#[derive(Clone)]
struct SessionLifecycleHandle {
    tx: mpsc::UnboundedSender<SessionLifecycleCommand>,
    touches_enabled: Arc<AtomicBool>,
}

impl SessionLifecycleHandle {
    fn send(&self, command: SessionLifecycleCommand) {
        if self.tx.send(command).is_err() {
            tracing::debug!("session lifecycle runloop is not accepting events");
        }
    }

    async fn touch(&self, channel_id: String, touched_at_ms: u64) -> Result<Option<ChannelState>> {
        if !self.touches_enabled.load(Ordering::Acquire) {
            return Ok(None);
        }
        self.touch_with_cancellation(channel_id, touched_at_ms, None)
            .await
    }

    async fn touch_with_cancellation(
        &self,
        channel_id: String,
        touched_at_ms: u64,
        cancellation: Option<watch::Receiver<bool>>,
    ) -> Result<Option<ChannelState>> {
        let (response_tx, response_rx) = oneshot::channel();
        self.tx
            .send(SessionLifecycleCommand::Touch {
                channel_id,
                touched_at_ms,
                cancellation,
                response: response_tx,
            })
            .map_err(|_| Error::Mpp("session lifecycle runloop is unavailable".to_string()))?;
        response_rx
            .await
            .map_err(|_| Error::Mpp("session lifecycle touch was cancelled".to_string()))?
            .map_err(Error::Mpp)
    }

    fn touch_unconfirmed(&self, channel_id: String, touched_at_ms: u64) {
        if !self.touches_enabled.load(Ordering::Acquire) {
            return;
        }
        let (response, _discarded) = oneshot::channel();
        self.send(SessionLifecycleCommand::Touch {
            channel_id,
            touched_at_ms,
            cancellation: None,
            response,
        });
    }
}

#[derive(Debug)]
enum SessionLifecycleCommand {
    Configure {
        close_delay: Option<Duration>,
        close_batch_interval: Duration,
        settlement: WatermarkSettlement,
        reconciliation: SessionLifecycleReconciliation,
    },
    Touch {
        channel_id: String,
        touched_at_ms: u64,
        cancellation: Option<watch::Receiver<bool>>,
        response: oneshot::Sender<std::result::Result<Option<ChannelState>, String>>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLifecycleReconciliation {
    /// This process owns the lifecycle clock and closes due channels.
    Embedded,
    /// This process only persists touches; an external worker owns the clock.
    External,
}

/// Least unsettled amount, in base units, worth an operator-paid settle
/// between closes. Smaller advances wait for the next push or the close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MinSettleDelta(std::num::NonZeroU64);

impl MinSettleDelta {
    /// Push any advance: for operators who set the prices themselves.
    pub const ANY: Self = Self(std::num::NonZeroU64::MIN);

    pub const fn new(base_units: std::num::NonZeroU64) -> Self {
        Self(base_units)
    }

    pub const fn get(self) -> u64 {
        self.0.get()
    }

    /// Whether moving the on-chain watermark to `accepted` is worth a settle.
    fn covers(self, onchain_settled: u64, accepted: u64) -> bool {
        accepted.saturating_sub(onchain_settled) >= self.get()
    }
}

/// When the embedded lifecycle pushes accepted watermarks on-chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatermarkSettlement(Option<(Duration, MinSettleDelta)>);

impl WatermarkSettlement {
    /// Watermarks land only when channels close.
    pub const DISABLED: Self = Self(None);

    /// Every `interval`, for channels whose unsettled amount reaches
    /// `min_delta`. A zero interval disables pushes.
    pub fn every(interval: Duration, min_delta: MinSettleDelta) -> Self {
        Self((!interval.is_zero()).then_some((interval, min_delta)))
    }

    pub fn interval(self) -> Option<Duration> {
        self.0.map(|(interval, _)| interval)
    }

    pub fn min_delta(self) -> Option<MinSettleDelta> {
        self.0.map(|(_, min_delta)| min_delta)
    }
}

const LIFECYCLE_OWNER_LEASE_PREFIX: &str = "embedded-v1:";
const MIN_LIFECYCLE_OWNER_LEASE: Duration = Duration::from_secs(30);
#[cfg(not(test))]
const CLOSE_RETRY_BACKOFF: Duration = Duration::from_secs(60);
#[cfg(test)]
const CLOSE_RETRY_BACKOFF: Duration = Duration::from_millis(10);
#[cfg(not(test))]
const MAX_CLOSE_RETRY_BACKOFF: Duration = Duration::from_secs(3_600);
#[cfg(test)]
const MAX_CLOSE_RETRY_BACKOFF: Duration = Duration::from_millis(40);
#[cfg(not(test))]
const DELEGATED_ACTIVITY_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);
#[cfg(test)]
const DELEGATED_ACTIVITY_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(10);

async fn run_while_lease_active<T>(
    mut cancellation: watch::Receiver<bool>,
    operation: impl std::future::Future<Output = T>,
) -> Option<T> {
    if *cancellation.borrow() {
        return None;
    }
    tokio::select! {
        biased;
        _ = cancellation.changed() => None,
        result = operation => Some(result),
    }
}

fn parse_lifecycle_owner_lease(owner: &str) -> Option<(&str, u64)> {
    let owner = owner.strip_prefix(LIFECYCLE_OWNER_LEASE_PREFIX)?;
    let (owner_id, expires_at_ms) = owner.rsplit_once(':')?;
    Some((owner_id, expires_at_ms.parse().ok()?))
}

struct SessionLifecycleRunloop {
    runtime: SessionOperatorRuntime,
    owner: String,
    close_delay: Option<Duration>,
    close_batch_interval: Duration,
    settlement: WatermarkSettlement,
    next_settlement: Option<Instant>,
    reconciliation: SessionLifecycleReconciliation,
    rx: mpsc::UnboundedReceiver<SessionLifecycleCommand>,
    /// Rotating offset into the active-channel set for the per-cycle settlement
    /// cap, so successive cycles cover different channels (bounded settle age).
    settlement_cursor: usize,
    /// Whether a deferred payout may still be waiting for its retry.
    deferred_payouts_pending: bool,
    /// Claimed closes that failed: when each is next retried, and the backoff
    /// that doubles per failure.
    close_retries: HashMap<String, CloseRetry>,
}

#[derive(Debug, Clone, Copy)]
struct CloseRetry {
    next_at_ms: u64,
    backoff: Duration,
}

impl SessionLifecycleRunloop {
    fn new(
        runtime: SessionOperatorRuntime,
        rx: mpsc::UnboundedReceiver<SessionLifecycleCommand>,
    ) -> Self {
        Self {
            runtime,
            owner: uuid::Uuid::new_v4().to_string(),
            close_delay: None,
            close_batch_interval: Duration::from_secs(60),
            settlement: WatermarkSettlement::DISABLED,
            next_settlement: None,
            reconciliation: SessionLifecycleReconciliation::Embedded,
            rx,
            settlement_cursor: 0,
            deferred_payouts_pending: false,
            close_retries: HashMap::new(),
        }
    }

    async fn run(mut self) {
        let mut accepting_commands = true;
        loop {
            if let Some((delay, close_due)) = self.next_wakeup() {
                if accepting_commands {
                    let payout_deferred = Arc::clone(&self.runtime.payout_deferred);
                    tokio::select! {
                        command = self.rx.recv() => {
                            if command.is_some() {
                                self.handle_command(command).await;
                            } else {
                                accepting_commands = false;
                                if !self.has_unfinished_channels().await {
                                    break;
                                }
                            }
                        }
                        _ = payout_deferred.notified() => {
                            self.deferred_payouts_pending = true;
                        }
                        _ = tokio::time::sleep(delay) => {
                            self.run_due_work(close_due).await;
                        }
                    }
                } else {
                    tokio::time::sleep(delay).await;
                    self.run_due_work(close_due).await;
                    if !self.has_unfinished_channels().await {
                        break;
                    }
                }
            } else if accepting_commands {
                let payout_deferred = Arc::clone(&self.runtime.payout_deferred);
                tokio::select! {
                    command = self.rx.recv() => {
                        if command.is_some() {
                            self.handle_command(command).await;
                        } else {
                            break;
                        }
                    }
                    _ = payout_deferred.notified() => {
                        self.deferred_payouts_pending = true;
                    }
                }
            } else {
                break;
            }
        }
    }

    async fn run_due_work(&mut self, close_due: bool) {
        if close_due && self.reconciliation == SessionLifecycleReconciliation::Embedded {
            self.reconcile_persisted_ownership().await;
            if self.deferred_payouts_pending {
                self.retry_deferred_payouts().await;
            }
            self.close_due_channels().await;
        }
        self.push_due_watermarks().await;
    }

    async fn has_unfinished_channels(&self) -> bool {
        match self.runtime.channel_store.list_channels().await {
            Ok(states) => states.into_iter().any(|state| !state.sealed),
            Err(error) => {
                tracing::warn!(%error, "failed to inspect detached payment-channel lifecycle");
                true
            }
        }
    }

    async fn handle_command(&mut self, command: Option<SessionLifecycleCommand>) {
        match command {
            Some(SessionLifecycleCommand::Configure {
                close_delay,
                close_batch_interval,
                settlement,
                reconciliation,
            }) => {
                self.close_delay = close_delay;
                self.close_batch_interval = close_batch_interval;
                self.settlement = settlement;
                self.next_settlement = settlement
                    .interval()
                    .map(|interval| Instant::now() + interval);
                self.reconciliation = reconciliation;
                if reconciliation == SessionLifecycleReconciliation::Embedded {
                    self.reconcile_persisted_ownership().await;
                    // A persistent store may hold payouts deferred before a
                    // restart; the first pass looks for them.
                    self.deferred_payouts_pending = true;
                }
            }
            Some(SessionLifecycleCommand::Touch {
                channel_id,
                touched_at_ms,
                cancellation,
                response,
            }) => {
                let result = match cancellation {
                    Some(cancellation) => {
                        let Some(result) = run_while_lease_active(
                            cancellation,
                            self.persist_touch(&channel_id, touched_at_ms),
                        )
                        .await
                        else {
                            return;
                        };
                        result
                    }
                    None => self.persist_touch(&channel_id, touched_at_ms).await,
                }
                .map_err(|error| error.to_string());
                if let Err(error) = &result {
                    tracing::warn!(
                        channel_id,
                        error,
                        "failed to persist payment-channel lifecycle touch"
                    );
                }
                let _ = response.send(result);
            }
            None => {}
        }
    }

    async fn persist_touch(
        &self,
        channel_id: &str,
        touched_at_ms: u64,
    ) -> Result<Option<ChannelState>> {
        let Some(close_delay) = self.close_delay else {
            return Ok(None);
        };
        let mut effective_delay_ms = duration_millis(close_delay);
        let negotiated_idle_timeout_seconds = self
            .runtime
            .channel_store
            .get_channel(channel_id)
            .await
            .map_err(|error| {
                Error::Mpp(format!(
                    "failed to load channel {channel_id} for lifecycle touch: {error}"
                ))
            })?
            .and_then(|state| state.idle_timeout_seconds);
        if let Some(idle_timeout_seconds) = negotiated_idle_timeout_seconds {
            effective_delay_ms =
                effective_delay_ms.min(u64::from(idle_timeout_seconds).saturating_mul(1_000));
        }
        let idle_deadline = touched_at_ms.saturating_add(effective_delay_ms);
        let close_after =
            round_up_timestamp(idle_deadline, duration_millis(self.close_batch_interval));
        let owner = if self.reconciliation == SessionLifecycleReconciliation::Embedded {
            self.leased_owner(unix_millis())
        } else {
            self.owner.clone()
        };
        let state = self
            .runtime
            .channel_store
            .touch_channel_lifecycle(channel_id, ChannelLifecycle { owner, close_after })
            .await
            .map_err(|error| {
                Error::Mpp(format!(
                    "failed to persist lifecycle deadline for {channel_id}: {error}"
                ))
            })?;
        Ok(Some(state))
    }

    fn lifecycle_owner_lease_duration(&self) -> Duration {
        let close_lease = self
            .close_batch_interval
            .saturating_mul(3)
            .max(MIN_LIFECYCLE_OWNER_LEASE);
        let settlement_lease = self
            .settlement
            .interval()
            .map(|interval| interval.saturating_mul(3))
            .unwrap_or_default();
        close_lease.max(settlement_lease)
    }

    fn leased_owner(&self, now_ms: u64) -> String {
        let expires_at_ms =
            now_ms.saturating_add(duration_millis(self.lifecycle_owner_lease_duration()));
        format!(
            "{LIFECYCLE_OWNER_LEASE_PREFIX}{}:{expires_at_ms}",
            self.owner
        )
    }

    fn owns_lifecycle(&self, lifecycle: &ChannelLifecycle) -> bool {
        parse_lifecycle_owner_lease(&lifecycle.owner)
            .map(|(owner, _)| owner == self.owner)
            .unwrap_or_else(|| lifecycle.owner == self.owner)
    }

    /// Renew this runloop's leases and atomically claim legacy or expired
    /// records. Active leases owned by another gateway are left untouched.
    async fn reconcile_persisted_ownership(&self) {
        let states = match self.runtime.channel_store.list_channels().await {
            Ok(states) => states,
            Err(error) => {
                tracing::warn!(
                    %error,
                    "failed to enumerate payment channels for lifecycle ownership reconciliation"
                );
                return;
            }
        };
        let now_ms = unix_millis();
        let leased_owner = self.leased_owner(now_ms);
        for state in states {
            if state.sealed
                || state.close_requested_at.is_some()
                || self.runtime.server.require_channel_binding(&state).is_err()
            {
                continue;
            }
            let locally_active_for_settlement = self.settlement.interval().is_some()
                && self
                    .runtime
                    .committed_watermarks
                    .contains_key(&state.channel_id);
            if state.lifecycle.is_none() && !locally_active_for_settlement {
                continue;
            }
            let owner_id = self.owner.clone();
            let replacement_owner = leased_owner.clone();
            if let Err(error) = self
                .runtime
                .channel_store
                .update_channel(
                    &state.channel_id,
                    Box::new(move |current| {
                        let mut current = current
                            .ok_or_else(|| StoreError::Internal("Channel not found".to_string()))?;
                        if current.sealed || current.close_requested_at.is_some() {
                            return Ok(current);
                        }
                        if let Some(lifecycle) = current.lifecycle.as_mut() {
                            let claimable = parse_lifecycle_owner_lease(&lifecycle.owner)
                                .is_none_or(|(current_owner, expires_at_ms)| {
                                    current_owner == owner_id || expires_at_ms <= now_ms
                                });
                            if claimable {
                                lifecycle.owner = replacement_owner;
                            }
                        } else if locally_active_for_settlement {
                            current.lifecycle = Some(ChannelLifecycle {
                                owner: replacement_owner,
                                // Automatic close is disabled, so this field
                                // is ownership metadata only. A later finite
                                // close touch advances it monotonically.
                                close_after: now_ms,
                            });
                        }
                        Ok(current)
                    }),
                )
                .await
            {
                // Redis reports a compare-and-set miss when another gateway
                // changed the record after this scan. The next scan reconciles
                // the new state, so this is expected contention rather than a
                // lifecycle failure.
                tracing::debug!(
                    channel_id = state.channel_id,
                    %error,
                    "payment-channel lifecycle ownership changed during reconciliation"
                );
            }
        }
    }

    fn next_wakeup(&self) -> Option<(Duration, bool)> {
        let close = if self.reconciliation == SessionLifecycleReconciliation::Embedded
            && (self.close_delay.is_some() || self.deferred_payouts_pending)
        {
            Some(duration_until_next_boundary(self.close_batch_interval))
        } else {
            None
        };
        let settlement = self
            .next_settlement
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        next_lifecycle_wakeup(close, settlement)
    }

    /// Retry the payouts closes deferred because the payer's refund account
    /// could not take the refund. Nothing else distributes them in embedded
    /// mode (an in-memory store has no external worker), so every pass tries
    /// again until they land, whether or not automatic close is enabled.
    async fn retry_deferred_payouts(&mut self) {
        let states = match self.runtime.channel_store.list_channels().await {
            Ok(states) => states,
            Err(error) => {
                tracing::warn!(%error, "failed to enumerate deferred payment-channel payouts");
                return;
            }
        };
        let deferred = states
            .into_iter()
            .filter(|state| !state.sealed && distribution_deferred_at(state).is_some())
            .map(|state| state.channel_id)
            .collect::<Vec<_>>();
        if deferred.is_empty() {
            self.deferred_payouts_pending = false;
            return;
        }
        let mut claimed = Vec::with_capacity(deferred.len());
        for channel_id in deferred {
            if self.claim_deferred_payout(&channel_id).await {
                claimed.push(channel_id);
            }
        }
        self.distribute_deferred_channels(claimed).await;
    }

    /// Lease a deferred payout to this runloop, so one replica retries it.
    /// A record without a lifecycle (automatic close disabled) or with an
    /// expired lease is taken over; an active lease of another gateway is not.
    async fn claim_deferred_payout(&self, channel_id: &str) -> bool {
        let now_ms = unix_millis();
        let owner_id = self.owner.clone();
        let leased_owner = self.leased_owner(now_ms);
        let claimed = Arc::new(AtomicBool::new(false));
        let claim = Arc::clone(&claimed);
        let result = self
            .runtime
            .channel_store
            .update_channel(
                channel_id,
                Box::new(move |current| {
                    let mut current =
                        current.ok_or_else(|| StoreError::Internal("Channel not found".into()))?;
                    claim.store(false, Ordering::Release);
                    if current.sealed || distribution_deferred_at(&current).is_none() {
                        return Ok(current);
                    }
                    let claimable = current.lifecycle.as_ref().is_none_or(|lifecycle| {
                        parse_lifecycle_owner_lease(&lifecycle.owner).is_none_or(
                            |(current_owner, expires_at_ms)| {
                                current_owner == owner_id || expires_at_ms <= now_ms
                            },
                        )
                    });
                    if claimable {
                        let close_after = current
                            .lifecycle
                            .as_ref()
                            .map_or(now_ms, |lifecycle| lifecycle.close_after);
                        current.lifecycle = Some(ChannelLifecycle {
                            owner: leased_owner,
                            close_after,
                        });
                        claim.store(true, Ordering::Release);
                    }
                    Ok(current)
                }),
            )
            .await;
        match result {
            Ok(_) => claimed.load(Ordering::Acquire),
            Err(error) => {
                tracing::debug!(channel_id, %error, "deferred payout lease changed; retrying next pass");
                false
            }
        }
    }

    async fn distribute_deferred_channels(&self, channel_ids: Vec<String>) {
        let retries = channel_ids.into_iter().map(|channel_id| {
            let runtime = self.runtime.clone();
            async move {
                let result = runtime.distribute_deferred(&channel_id).await;
                (channel_id, result)
            }
        });
        for (channel_id, result) in futures_util::future::join_all(retries).await {
            match result {
                Ok(true) => {
                    tracing::info!(channel_id, "distributed a deferred payment-channel payout")
                }
                Ok(false) => tracing::debug!(channel_id, "payment-channel payout still deferred"),
                Err(error) => tracing::warn!(
                    channel_id,
                    error = %error,
                    "deferred payment-channel payout failed; retrying next pass"
                ),
            }
        }
    }

    async fn close_due_channels(&mut self) {
        if self.close_delay.is_none() {
            return;
        }
        let now_ms = unix_millis();
        let states = match self.runtime.channel_store.list_channels().await {
            Ok(states) => states,
            Err(error) => {
                tracing::warn!(%error, "failed to enumerate payment-channel lifecycle state");
                return;
            }
        };
        let states = states
            .into_iter()
            // Already sealed onchain; the payout retry finishes these.
            .filter(|state| distribution_deferred_at(state).is_none())
            .filter(|state| !state.sealed)
            .collect::<Vec<_>>();
        self.close_retries.retain(|channel_id, _| {
            states
                .iter()
                .any(|state| &state.channel_id == channel_id && state.close_requested_at.is_some())
        });
        let due = states
            .into_iter()
            .filter_map(|state| {
                let owned = state
                    .lifecycle
                    .as_ref()
                    .is_some_and(|lifecycle| self.owns_lifecycle(lifecycle));
                let close_after = state
                    .lifecycle
                    .as_ref()
                    .map(|lifecycle| lifecycle.close_after);
                tracing::debug!(
                    channel_id = %state.channel_id,
                    owned,
                    close_after,
                    now_ms,
                    "payment-channel idle-close check"
                );
                let due = match state.close_requested_at {
                    // Claimed but never sealed: the close failed, or is still
                    // in flight and holds the capacity slot below. Retry.
                    Some(requested_at) => match self.close_retries.get(&state.channel_id) {
                        Some(retry) => retry.next_at_ms <= now_ms,
                        None => close_retry_due(requested_at, now_ms),
                    },
                    None => close_after.is_some_and(|close_after| close_after <= now_ms),
                };
                (owned && due).then_some((state.channel_id, state.lifecycle))
            })
            .collect::<Vec<_>>();

        let mut closing = Vec::with_capacity(due.len());
        for (channel_id, observed) in due {
            // Closing and serving both claim the same channel slot. This makes
            // the reservation check atomic with the start of close: a request
            // already in flight defers close, while a close already in progress
            // prevents a new request from reserving stale capacity.
            if !self.runtime.reserve_capacity(&channel_id, 0) {
                if let Err(error) = self.persist_touch(&channel_id, now_ms).await {
                    tracing::warn!(channel_id, %error, "failed to defer busy channel close");
                }
                continue;
            }
            let runtime = self.runtime.clone();
            closing.push(async move {
                let result = runtime.operator_close_channel(&channel_id, observed).await;
                (channel_id, result)
            });
        }

        for (channel_id, close_result) in futures_util::future::join_all(closing).await {
            self.runtime.release_capacity(&channel_id);
            if close_result.is_ok() {
                self.close_retries.remove(&channel_id);
            }
            match close_result {
                Ok(SessionCloseResult::Closed { settled }) => {
                    tracing::info!(channel_id, settled, "operator auto-closed payment channel");
                }
                Ok(SessionCloseResult::AlreadyFinalized) => {
                    tracing::debug!(channel_id, "payment channel already finalized");
                }
                Ok(SessionCloseResult::Rearmed) => {
                    tracing::debug!(channel_id, "payment channel re-armed since the idle scan");
                }
                Err(error) => {
                    let backoff = self
                        .close_retries
                        .get(&channel_id)
                        .map_or(CLOSE_RETRY_BACKOFF, |retry| {
                            retry.backoff.saturating_mul(2).min(MAX_CLOSE_RETRY_BACKOFF)
                        });
                    tracing::warn!(
                        channel_id,
                        error = %error,
                        retry_in_ms = duration_millis(backoff),
                        "operator auto-close failed; retrying after delay"
                    );
                    self.close_retries.insert(
                        channel_id.clone(),
                        CloseRetry {
                            next_at_ms: unix_millis().saturating_add(duration_millis(backoff)),
                            backoff,
                        },
                    );
                    if let Err(touch_error) = self.persist_touch(&channel_id, unix_millis()).await {
                        tracing::warn!(
                            channel_id,
                            error = %touch_error,
                            "failed to reschedule payment-channel close"
                        );
                    }
                }
            }
        }
    }

    async fn push_due_watermarks(&mut self) {
        let (Some(interval), Some(min_delta)) =
            (self.settlement.interval(), self.settlement.min_delta())
        else {
            self.next_settlement = None;
            return;
        };
        let now = Instant::now();
        if self.next_settlement.is_some_and(|deadline| deadline > now) {
            return;
        }

        // Candidates are the channels this process has accepted vouchers for,
        // read directly from `committed_watermarks` (a DashMap updated on the
        // voucher hot path). Deriving candidacy here — rather than from the
        // lifecycle-ownership reconcile — decouples settlement from the
        // request-path lifecycle touch, which starves under high request load
        // and left busy channels unsettled until they went idle.
        // `operator_push_watermark` still reads each channel's stored voucher to
        // build the settle and skips any sealed/closing or already-settled.
        let mut all: Vec<String> = self
            .runtime
            .committed_watermarks
            .iter()
            .map(|entry| entry.key().clone())
            .collect();
        let active_count = all.len();
        // Optional per-cycle cap (PAY_SETTLEMENT_MAX_PER_CYCLE): settle at most
        // this many channels per cycle, rotating a cursor through the fleet so
        // every active channel settles within ceil(active / cap) cycles. Bounds
        // both the on-chain settle rate and the worst-case settle age. Unset =
        // settle every active channel every cycle (prior behavior).
        let channels = match settlement_max_per_cycle() {
            Some(cap) if all.len() > cap => {
                all.sort_unstable();
                let start = self.settlement_cursor % all.len();
                let slice: Vec<String> =
                    all.iter().cycle().skip(start).take(cap).cloned().collect();
                self.settlement_cursor = (start + cap) % all.len();
                slice
            }
            _ => all,
        };
        let candidate_count = channels.len();
        let cycle_started = Instant::now();
        let mut settlements = Vec::with_capacity(channels.len());
        for channel_id in channels {
            if !self.runtime.reserve_capacity(&channel_id, 0) {
                continue;
            }
            let runtime = self.runtime.clone();
            settlements.push(async move {
                let result = runtime
                    .operator_push_watermark(&channel_id, min_delta)
                    .await;
                (channel_id, result)
            });
        }
        let mut broadcast_count = 0usize;
        let mut failure_count = 0usize;
        // Each settlement does an on-chain getAccountInfo read. Draining the
        // whole set with an unbounded join_all bursts the RPC with tens of
        // thousands of concurrent reads (429s/timeouts) and backpressures the
        // request path. Bound in-flight reads so the burst is smoothed while the
        // cycle still completes well within the settlement interval.
        const SETTLEMENT_READ_CONCURRENCY: usize = 256;
        use futures_util::stream::StreamExt as _;
        let results: Vec<_> = futures_util::stream::iter(settlements)
            .buffer_unordered(SETTLEMENT_READ_CONCURRENCY)
            .collect()
            .await;
        for (channel_id, result) in results {
            self.runtime.release_capacity(&channel_id);
            match result {
                Ok(true) => broadcast_count += 1,
                Ok(false) => {}
                Err(error) => {
                    failure_count += 1;
                    tracing::warn!(
                        channel_id,
                        error = %error,
                        "operator watermark push failed; retrying next interval"
                    );
                }
            }
        }
        tracing::info!(
            active = active_count,
            candidates = candidate_count,
            broadcast = broadcast_count,
            skipped = candidate_count.saturating_sub(broadcast_count + failure_count),
            failed = failure_count,
            elapsed_ms = cycle_started.elapsed().as_millis(),
            "operator watermark cycle completed"
        );

        self.next_settlement = Some(now + interval);
    }
}

/// Whether a close claimed at `requested_at_secs` that has not sealed is
/// retried at `now_ms`.
fn close_retry_due(requested_at_secs: u64, now_ms: u64) -> bool {
    requested_at_secs
        .saturating_mul(1_000)
        .saturating_add(duration_millis(CLOSE_RETRY_BACKOFF))
        <= now_ms
}

fn duration_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Per-cycle cap on how many active channels the settlement runloop pushes
/// on-chain, from `PAY_SETTLEMENT_MAX_PER_CYCLE`. `None`/unset/0 = no cap
/// (settle every active channel each cycle). Cached on first read. A cap bounds
/// the on-chain settle rate (RPC load) while the runloop rotates through the
/// fleet, so every active channel settles within ceil(active / cap) cycles.
fn settlement_max_per_cycle() -> Option<usize> {
    static CAP: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var("PAY_SETTLEMENT_MAX_PER_CYCLE")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
    })
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(duration_millis)
        .unwrap_or_default()
}

fn round_up_timestamp(timestamp_ms: u64, interval_ms: u64) -> u64 {
    if interval_ms == 0 {
        return timestamp_ms;
    }
    let remainder = timestamp_ms % interval_ms;
    if remainder == 0 {
        timestamp_ms
    } else {
        timestamp_ms.saturating_add(interval_ms - remainder)
    }
}

fn duration_until_next_boundary(interval: Duration) -> Duration {
    let now = unix_millis();
    let next = round_up_timestamp(now.saturating_add(1), duration_millis(interval));
    Duration::from_millis(next.saturating_sub(now))
}

fn next_lifecycle_wakeup(
    close: Option<Duration>,
    settlement: Option<Duration>,
) -> Option<(Duration, bool)> {
    match (close, settlement) {
        (Some(close), Some(settlement)) if close <= settlement => Some((close, true)),
        (Some(_), Some(settlement)) => Some((settlement, false)),
        (Some(close), None) => Some((close, true)),
        (None, Some(settlement)) => Some((settlement, false)),
        (None, None) => None,
    }
}

enum SessionCloseResult {
    Closed {
        settled: u64,
    },
    AlreadyFinalized,
    /// Activity re-armed the idle deadline after the due scan; not closed.
    Rearmed,
}

const IDLE_CLOSE_LIFECYCLE_CHANGED: &str = "channel lifecycle changed since the idle scan";

// ── Session manager ────────────────────────────────────────────────────────

/// Server-side session manager.
///
/// Static sessions may use any [`ChannelStore`]. Deployment policy sessions
/// require [`DeploymentSessionStore`] and [`Self::new_for_deployment`].
///
/// Payment-channel sessions submit a client-signed open transaction that
/// PayKit verifies against the challenge, broadcasts, and confirms.
pub struct SessionMpp {
    server: Arc<SessionServer<Arc<dyn ChannelStore>>>,
    session_config: SessionConfig,
    challenge_binding_secret: String,
    realm: String,
    payment_channel_signer: Arc<Mutex<Option<Arc<dyn TransactionSigner>>>>,
    payment_channel_payer_signer: Arc<Mutex<Option<Arc<dyn TransactionSigner>>>>,
    committed_watermarks: Arc<dashmap::DashMap<String, u64>>,
    lifecycle: SessionLifecycleHandle,
    operator_runtime: SessionOperatorRuntime,
    /// When true, a client voucher for a channel this process never opened
    /// lazily loads the channel from chain (resuming from its on-chain settled
    /// watermark) instead of rejecting it. Enables reusing channels opened by a
    /// prior run across a gateway restart (`session.reuse_from_chain` in yml).
    reuse_from_chain: bool,
    channel_binding: Option<serde_json::Value>,
    blockhash_cache: Option<BlockhashCache>,
    deployment_blockhash_source: Option<Arc<DeploymentBlockhashSource>>,
    external_reconciliation: Arc<AtomicBool>,
    deployment_store: DeploymentStoreAuthority,
    policy_backends: Mutex<VecDeque<(String, Arc<SessionMpp>)>>,
}

#[derive(Clone, Copy)]
enum DeploymentStoreAuthority {
    Static,
    #[cfg(feature = "redis-session-store")]
    Redis,
    #[cfg(test)]
    Test,
}

/// One lazy, finalized-only source per deployment template, shared by all its
/// policy backends. No per-policy refresher task survives cache eviction.
struct DeploymentBlockhashSource {
    rpc_url: String,
    cache: BlockhashCache,
    refresh: tokio::sync::Mutex<()>,
}

impl DeploymentBlockhashSource {
    fn new(rpc_url: String) -> Self {
        Self {
            rpc_url,
            cache: BlockhashCache::new(),
            refresh: tokio::sync::Mutex::new(()),
        }
    }

    async fn refresh_if_stale(&self) -> Result<()> {
        let _guard = self.refresh.lock().await;
        if self.cache.get().is_some() {
            return Ok(());
        }
        let rpc_url = self.rpc_url.clone();
        let entry = tokio::task::spawn_blocking(move || {
            let commitment = solana_commitment_config::CommitmentConfig::finalized();
            let rpc = pay_kit::mpp::solana_rpc_client::rpc_client::RpcClient::new_with_timeout_and_commitment(
                rpc_url,
                Duration::from_secs(5),
                commitment,
            );
            pay_kit::mpp::blockhash::fetch_blockhash_with_slot(&rpc, commitment)
                .map_err(|_| Error::Mpp("deployment finalized blockhash is unavailable".into()))
        })
        .await
        .map_err(|_| Error::Mpp("deployment finalized blockhash refresh failed".into()))??;
        self.cache
            .set(entry.blockhash, entry.last_valid_block_height, entry.slot);
        Ok(())
    }
}

/// Connected Redis infrastructure for deployment-owned sessions.
///
/// This type cannot be created from an arbitrary `ChannelStore` or a claimed
/// durability flag. Construction fails closed when Redis is absent, invalid,
/// unreachable, or not compiled in. Operators must separately configure Redis
/// persistence/HA and the external worker to use the same namespace.
pub struct DeploymentSessionStore {
    store: Arc<dyn ChannelStore>,
}

impl DeploymentSessionStore {
    /// Connect explicitly configured deployment storage; never fall back to memory.
    /// `redis_url` is optional so missing configuration is an error rather than
    /// a reason to select the static-session store.
    pub async fn connect(redis_url: Option<&str>, prefix: &str) -> Result<Self> {
        let redis_url = redis_url
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .ok_or_else(|| Error::Config("deployment sessions require a Redis URL".into()))?;
        if prefix.trim().is_empty() {
            return Err(Error::Config(
                "deployment sessions require a nonempty Redis namespace".into(),
            ));
        }
        #[cfg(feature = "redis-session-store")]
        {
            let store = pay_kit::mpp::store::RedisChannelStore::connect(redis_url, prefix)
                .await
                // Redis URLs may contain credentials; do not echo provider errors.
                .map_err(|_| {
                    Error::Config("failed to connect deployment session Redis store".into())
                })?;
            Ok(Self {
                store: Arc::new(store),
            })
        }
        #[cfg(not(feature = "redis-session-store"))]
        {
            let _ = redis_url;
            Err(Error::Config(
                "deployment sessions require the redis-session-store feature".into(),
            ))
        }
    }
}

impl SessionMpp {
    /// Network slug (for explorer/receipt URLs).
    pub fn network(&self) -> &str {
        &self.session_config.network
    }

    /// Currency identifier advertised by this session backend.
    pub fn currency(&self) -> &str {
        &self.session_config.currency
    }

    /// Whether a challenge currency identifies this session backend's mint.
    pub fn accepts_currency(&self, currency: &str) -> bool {
        crate::server::payment::same_currency(self.currency(), currency, self.network())
    }

    /// Create from a [`SessionConfig`] and an HMAC secret key.
    pub fn new(config: SessionConfig, challenge_binding_secret: impl Into<String>) -> Self {
        Self::new_with_channel_store(
            config,
            challenge_binding_secret,
            Arc::new(MemoryChannelStore::new()),
        )
    }

    /// Create a static-session backend with a caller-provided store.
    ///
    /// This does not establish deployment durability, even if the caller supplies
    /// Redis. Use [`Self::new_for_deployment`] for policy-scoped sessions.
    pub fn new_with_channel_store(
        config: SessionConfig,
        challenge_binding_secret: impl Into<String>,
        channel_store: Arc<dyn ChannelStore>,
    ) -> Self {
        let session_config = config.clone();
        let server = Arc::new(
            SessionServer::new(config, Arc::clone(&channel_store))
                .with_tx_v1(pay_kit::core::tx::TxV1Mode::Auto),
        );
        let payment_channel_signer = Arc::new(Mutex::new(None));
        let payment_channel_payer_signer = Arc::new(Mutex::new(None));
        let committed_watermarks = Arc::new(dashmap::DashMap::new());
        let reserved_capacity = Arc::new(Mutex::new(HashMap::new()));
        let delegated_voucher_lock = Arc::new(tokio::sync::Mutex::new(()));
        let settlement_signatures = Arc::new(Mutex::new(HashMap::new()));
        let operator_runtime = SessionOperatorRuntime {
            server: Arc::clone(&server),
            config: session_config.clone(),
            channel_store,
            rpc_url: session_config.rpc_url.clone(),
            network: session_config.network.clone(),
            token_program: session_config
                .token_program
                .map(|address| address.to_string())
                .unwrap_or_else(|| {
                    pay_kit::mpp::protocol::solana::default_token_program_for_currency(
                        &session_config.currency,
                        Some(&session_config.network),
                    )
                    .to_string()
                }),
            payment_channel_signer: Arc::clone(&payment_channel_signer),
            committed_watermarks: Arc::clone(&committed_watermarks),
            reserved_capacity: Arc::clone(&reserved_capacity),
            delegated_voucher_lock,
            settlement_signatures: Arc::clone(&settlement_signatures),
            settlement_worker: Arc::new(tokio::sync::OnceCell::new()),
            payout_deferred: Arc::new(tokio::sync::Notify::new()),
        };
        let (tx, rx) = mpsc::unbounded_channel();
        let runloop = SessionLifecycleRunloop::new(operator_runtime.clone(), rx);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(runloop.run());
        } else {
            tracing::debug!("session lifecycle runloop not started; no tokio runtime is active");
        }

        Self {
            server,
            session_config,
            challenge_binding_secret: challenge_binding_secret.into(),
            realm: DEFAULT_REALM.to_string(),
            payment_channel_signer,
            payment_channel_payer_signer,
            committed_watermarks,
            lifecycle: SessionLifecycleHandle {
                tx,
                touches_enabled: Arc::new(AtomicBool::new(false)),
            },
            operator_runtime,
            reuse_from_chain: false,
            channel_binding: None,
            blockhash_cache: None,
            deployment_blockhash_source: None,
            external_reconciliation: Arc::new(AtomicBool::new(false)),
            deployment_store: DeploymentStoreAuthority::Static,
            policy_backends: Mutex::new(VecDeque::new()),
        }
    }

    /// Create a deployment-capable template using explicitly connected Redis.
    ///
    /// Hosts expose this template through `PaymentState::session_mpp_handles`.
    /// External lifecycle reconciliation, operator vouchers, and disabled chain
    /// adoption remain mandatory when deriving a policy backend.
    pub fn new_for_deployment(
        config: SessionConfig,
        challenge_binding_secret: impl Into<String>,
        store: &DeploymentSessionStore,
    ) -> Result<Self> {
        let rpc_url = config
            .rpc_url
            .as_deref()
            .filter(|url| !url.trim().is_empty())
            .ok_or_else(|| Error::Config("deployment sessions require an RPC URL".into()))?
            .to_string();
        let mut session = Self::new_with_channel_store(
            config,
            challenge_binding_secret,
            Arc::clone(&store.store),
        );
        #[cfg(feature = "redis-session-store")]
        {
            session.deployment_store = DeploymentStoreAuthority::Redis;
        }
        session.deployment_blockhash_source =
            Some(Arc::new(DeploymentBlockhashSource::new(rpc_url)));
        Ok(session)
    }

    /// Build a request-only deployment backend without spawning another lifecycle
    /// owner. The resolver must validate the policy before calling this method.
    /// Eviction drops only cached request configuration; reservations, signers,
    /// lifecycle touches, and durable channel state remain shared.
    pub fn for_deployment_policy(
        &self,
        policy: pay_types::deployment_policy::DeploymentSessionBinding,
    ) -> Result<Arc<Self>> {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;

        const MAX_POLICY_BACKENDS: usize = 128;
        self.validate_deployment_template()?;
        let payout = policy
            .effective_payout(&self.session_config.operator)
            .map_err(|error| Error::Config(error.to_string()))?;
        let binding = policy
            .to_value()
            .map_err(|error| Error::Config(error.to_string()))?;
        let key = serde_json::to_string(&binding)
            .map_err(|error| Error::Config(format!("invalid policy binding: {error}")))?;
        let mut backends = self
            .policy_backends
            .lock()
            .map_err(|_| Error::Config("deployment backend cache is unavailable".into()))?;
        if let Some(index) = backends.iter().position(|(existing, _)| existing == &key) {
            let entry = backends.remove(index).expect("located policy backend");
            let backend = Arc::clone(&entry.1);
            backends.push_back(entry);
            return Ok(backend);
        }
        let mut config = self.session_config.clone();
        config.recipient = payout.recipient;
        config.splits = payout
            .splits
            .into_iter()
            .map(|split| {
                Ok(pay_kit::mpp::server::session::Split {
                    recipient: solana_pubkey::Pubkey::from_str(&split.recipient)
                        .map_err(|error| Error::Config(error.to_string()))?,
                    bps: split.bps,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        config.amount = policy.policy.price_micro_usd;
        let mut server = SessionServer::new(
            config.clone(),
            Arc::clone(&self.operator_runtime.channel_store),
        )
        .with_tx_v1(pay_kit::core::tx::TxV1Mode::Auto)
        .with_channel_binding(binding.clone());
        if let Some(source) = &self.deployment_blockhash_source {
            server = server.with_blockhash_cache(source.cache.clone());
        }
        let server = Arc::new(server);
        let mut operator_runtime = self.operator_runtime.clone();
        operator_runtime.server = Arc::clone(&server);
        operator_runtime.config = config.clone();
        let mut mac = Hmac::<Sha256>::new_from_slice(self.challenge_binding_secret.as_bytes())
            .map_err(|_| Error::Config("invalid challenge binding key".into()))?;
        mac.update(b"pay-deployment-session-v1\0");
        mac.update(key.as_bytes());
        let challenge_binding_secret = bs58::encode(mac.finalize().into_bytes()).into_string();
        let backend = Arc::new(Self {
            server,
            session_config: config,
            challenge_binding_secret,
            realm: self.realm.clone(),
            payment_channel_signer: Arc::clone(&self.payment_channel_signer),
            payment_channel_payer_signer: Arc::clone(&self.payment_channel_payer_signer),
            committed_watermarks: Arc::clone(&self.committed_watermarks),
            lifecycle: self.lifecycle.clone(),
            operator_runtime,
            reuse_from_chain: false,
            channel_binding: Some(binding),
            blockhash_cache: None,
            deployment_blockhash_source: self.deployment_blockhash_source.clone(),
            external_reconciliation: Arc::clone(&self.external_reconciliation),
            deployment_store: self.deployment_store,
            policy_backends: Mutex::new(VecDeque::new()),
        });
        while backends.len() >= MAX_POLICY_BACKENDS {
            backends.pop_front();
        }
        backends.push_back((key, Arc::clone(&backend)));
        Ok(backend)
    }

    pub fn with_realm(mut self, realm: impl Into<String>) -> Self {
        self.realm = realm.into();
        self
    }

    /// Enable lazy loading of prior-run channels from chain on an unknown-channel
    /// client voucher (see [`SessionMpp::reuse_from_chain`]).
    pub fn with_reuse_from_chain(mut self, enabled: bool) -> Self {
        self.reuse_from_chain = enabled;
        self
    }

    /// Share the server's recent-blockhash cache with session challenge
    /// issuance so `recentBlockhash` and `recentSlot` come from the same
    /// `getLatestBlockhash` observation instead of a per-challenge RPC call.
    ///
    /// Rebuilds the inner [`SessionServer`] with the cache attached. The
    /// lifecycle runloop keeps its handle to the original server; both wrap
    /// the same channel store and config, and the cache only affects
    /// challenge issuance, which always goes through `self.server`.
    pub fn with_blockhash_cache(mut self, cache: BlockhashCache) -> Self {
        // A generic cache has no commitment provenance and must never replace
        // the private finalized source of a policy-bound backend.
        if self.channel_binding.is_some() {
            return self;
        }
        let mut server = SessionServer::new(
            self.session_config.clone(),
            Arc::clone(&self.operator_runtime.channel_store),
        )
        .with_tx_v1(pay_kit::core::tx::TxV1Mode::Auto)
        .with_blockhash_cache(cache.clone());
        if let Some(binding) = self.channel_binding.clone() {
            server = server.with_channel_binding(binding);
        }
        let server = Arc::new(server);
        self.blockhash_cache = Some(cache);
        self.server = Arc::clone(&server);
        self.operator_runtime.server = server;
        self
    }

    /// Configure the operator signer used to co-sign client-provided
    /// payment-channel open transactions and to submit close settlement txs.
    pub fn with_payment_channel_signer(self, signer: Arc<dyn TransactionSigner>) -> Self {
        if let Ok(mut payment_channel_signer) = self.payment_channel_signer.lock() {
            *payment_channel_signer = Some(signer);
        }
        self
    }

    /// Configure the signer that funds server-opened payment channels.
    ///
    /// When omitted, the settlement signer is reused for backwards
    /// compatibility. Server-opened client-voucher sessions normally set this
    /// to a distinct funded payer because the payment-channel program rejects
    /// `payer == payee`.
    pub fn with_payment_channel_payer_signer(self, signer: Arc<dyn TransactionSigner>) -> Self {
        if let Ok(mut payment_channel_payer_signer) = self.payment_channel_payer_signer.lock() {
            *payment_channel_payer_signer = Some(signer);
        }
        self
    }

    /// Start the single operator-side lifecycle runloop for delayed channel close.
    ///
    /// The runloop is intentionally centralized: request handlers only record
    /// activity, while this task owns the close/settle/distribute sequence.
    pub fn start_lifecycle_runloop(&self, close_delay: Duration) {
        self.start_lifecycle_runloop_with_settlement_and_batching(
            close_delay,
            close_delay,
            WatermarkSettlement::DISABLED,
            SessionLifecycleReconciliation::Embedded,
        );
    }

    /// Configure the lifecycle runloop to reconcile active channels' latest
    /// cumulative voucher on-chain and to settle+seal channels after an idle
    /// period. A zero `close_delay` disables idle close.
    pub fn start_lifecycle_runloop_with_settlement(
        &self,
        close_delay: Duration,
        settlement: WatermarkSettlement,
    ) {
        self.start_lifecycle_runloop_with_settlement_and_batching(
            close_delay,
            close_delay,
            settlement,
            SessionLifecycleReconciliation::Embedded,
        );
    }

    /// Configure store-backed lifecycle scheduling.
    ///
    /// Every request persists its rounded idle deadline through
    /// [`ChannelStore`]. In external mode this process does not own the clock;
    /// a durable reconciliation worker closes due channels.
    pub fn start_lifecycle_runloop_with_settlement_and_batching(
        &self,
        close_delay: Duration,
        close_batch_interval: Duration,
        settlement: WatermarkSettlement,
        reconciliation: SessionLifecycleReconciliation,
    ) {
        self.external_reconciliation.store(
            reconciliation == SessionLifecycleReconciliation::External,
            Ordering::Release,
        );
        let close_delay = (!close_delay.is_zero()).then_some(close_delay);
        let close_batch_interval = if close_batch_interval.is_zero() {
            Duration::from_secs(60)
        } else {
            close_batch_interval
        };
        let settlement = if reconciliation == SessionLifecycleReconciliation::Embedded {
            settlement
        } else {
            WatermarkSettlement::DISABLED
        };
        self.lifecycle
            .touches_enabled
            .store(close_delay.is_some(), Ordering::Release);
        self.lifecycle.send(SessionLifecycleCommand::Configure {
            close_delay,
            close_batch_interval,
            settlement,
            reconciliation,
        });
        tracing::info!(
            close_delay_ms = close_delay.map(|delay| delay.as_millis()),
            close_batch_interval_ms = close_batch_interval.as_millis(),
            settlement_interval_ms = settlement.interval().map(|interval| interval.as_millis()),
            settlement_min_delta = settlement.min_delta().map(MinSettleDelta::get),
            reconciliation = ?reconciliation,
            "started session lifecycle runloop"
        );
    }

    /// Token decimals for base-unit settlement amounts.
    pub fn decimals(&self) -> u8 {
        self.session_config.decimals
    }

    /// Validate a deployment template before opening the public listener.
    /// Rechecked by `for_deployment_policy` so runtime changes cannot fall back.
    pub fn validate_deployment_template(&self) -> Result<()> {
        self.session_config
            .channel_deployment()
            .map_err(|error| Error::Config(format!("invalid MPP channel deployment: {error}")))?;
        if matches!(self.deployment_store, DeploymentStoreAuthority::Static) {
            return Err(Error::Config(
                "deployment sessions require a template constructed with DeploymentSessionStore"
                    .into(),
            ));
        }
        if !self.external_reconciliation.load(Ordering::Acquire)
            || self.voucher_signer() != SessionVoucherSigner::Operator
            || self.reuse_from_chain
            || self.channel_binding.is_some()
            || self.deployment_blockhash_source.is_none()
        {
            return Err(Error::Config(
                "deployment sessions require an external lifecycle worker, operator vouchers, \
                 and disabled chain adoption"
                    .into(),
            ));
        }
        #[cfg(test)]
        if matches!(self.deployment_store, DeploymentStoreAuthority::Test)
            && self.network() == "localnet"
        {
            return Ok(());
        }
        #[cfg(feature = "test-support")]
        if self.network() == "localnet" && self.decimals() == 6 {
            return Ok(());
        }
        if !matches!(self.network(), "mainnet" | "devnet")
            || self.decimals() != 6
            || !self.accepts_currency(pay_types::Stablecoin::Usdc.mint(Some(self.network())))
        {
            return Err(Error::Config(
                "deployment sessions require network-matched USDC with six decimals".into(),
            ));
        }
        let signer = self.operator_runtime.payment_channel_signer();
        if signer.as_ref().map(|signer| signer.pubkey().to_string())
            != Some(self.session_config.operator.clone())
        {
            return Err(Error::Config(
                "deployment session signer must match the configured operator".into(),
            ));
        }
        Ok(())
    }

    /// Minimum accepted voucher increment in base units.
    pub fn min_voucher_delta(&self) -> u64 {
        self.session_config.min_voucher_delta
    }

    /// Who is authorized to sign cumulative settlement vouchers.
    pub fn voucher_signer(&self) -> SessionVoucherSigner {
        self.session_config.voucher_signer
    }

    /// Meter a successful response and persist an operator-signed cumulative
    /// voucher before releasing that response to the client.
    pub async fn authorize_delegated_usage(
        &self,
        delegated: &DelegatedUse,
        amount: u64,
    ) -> Result<DelegatedUsageAuthorization> {
        self.authorize_reserved_usage(delegated, amount, None).await
    }

    pub async fn authorize_reserved_usage(
        &self,
        delegated: &DelegatedUse,
        amount: u64,
        lease: Option<&DelegatedCapacityLease>,
    ) -> Result<DelegatedUsageAuthorization> {
        let accepted = self.commit_reserved_usage(delegated, amount, lease).await?;
        self.touch_after_delegated_usage(delegated.channel_id())
            .await?;
        Ok(accepted)
    }

    /// The durable half of [`Self::authorize_delegated_usage`]: persist the
    /// voucher for `amount` and return its cumulative, without the lifecycle
    /// touch that follows ([`Self::touch_after_delegated_usage`]). A caller
    /// that must learn whether a charge landed even when the touch fails, or
    /// is cancelled, uses the two halves.
    pub async fn commit_delegated_usage(
        &self,
        delegated: &DelegatedUse,
        amount: u64,
    ) -> Result<DelegatedUsageAuthorization> {
        self.commit_reserved_usage(delegated, amount, None).await
    }

    /// Extend the channel lifecycle after a committed delegated charge.
    pub async fn touch_after_delegated_usage(&self, channel_id: &str) -> Result<()> {
        // Bound voucher acceptance updates lifecycle in the same durable CAS.
        // A second fallible write here could report a failed response after debit.
        if self.channel_binding.is_none() {
            self.touch_channel(channel_id.to_string()).await?;
        }
        Ok(())
    }

    async fn commit_reserved_usage(
        &self,
        delegated: &DelegatedUse,
        amount: u64,
        lease: Option<&DelegatedCapacityLease>,
    ) -> Result<DelegatedUsageAuthorization> {
        let channel_id = delegated.channel_id();
        let lease_id = lease.and_then(|lease| lease.durable_id.clone());
        if self.channel_binding.is_some() && lease_id.is_none() {
            return Err(Error::PaymentRejected(
                "deployment charge requires a durable reservation".into(),
            ));
        }
        if let Some(lease) = lease {
            if lease.channel_id != channel_id {
                return Err(Error::PaymentRejected(
                    "reservation belongs to another channel".into(),
                ));
            }
            lease.require_active(amount).await?;
        }
        if self.channel_binding.is_some() && amount != self.session_config.amount {
            return Err(Error::PaymentRejected(
                "deployment charge differs from policy price".into(),
            ));
        }
        let deadline = lease.and_then(DelegatedCapacityLease::deadline);
        let initial_cumulative = lease.and_then(|lease| lease.initial_cumulative);
        if self.voucher_signer() != SessionVoucherSigner::Operator {
            return Err(Error::Mpp(
                "session does not delegate voucher authority to the operator".to_string(),
            ));
        }
        // Serialize charges on this replica so concurrent responses rarely
        // race; PayKit fences each commit on the watermark it signed from and
        // retries a lost race, which is what keeps other replicas correct.
        let _guard = self.operator_runtime.delegated_voucher_lock.lock().await;

        // The durable store is authoritative. Reading it on every delegated
        // authorization also lets a restarted or different gateway replica
        // continue from a watermark advanced by another process.
        let state = self
            .operator_runtime
            .channel_store
            .get_channel(channel_id)
            .await
            .map_err(|error| {
                Error::Mpp(format!(
                    "failed to restore delegated session channel {channel_id}: {error}"
                ))
            })?
            .ok_or_else(|| {
                Error::Mpp(format!("unknown delegated session channel: {channel_id}"))
            })?;
        self.server
            .require_channel_binding(&state)
            .map_err(|error| Error::PaymentRejected(error.to_string()))?;
        let idle_timeout_seconds = state.idle_timeout_seconds.ok_or_else(|| {
            Error::Mpp(format!(
                "delegated session channel {channel_id} is missing its negotiated idle timeout"
            ))
        })?;
        self.record_committed_watermark(channel_id.to_string(), state.cumulative);
        if amount == 0 {
            // Nothing delivered is nothing charged: unused reserved capacity
            // MUST NOT advance the voucher.
            return Ok(DelegatedUsageAuthorization {
                cumulative: state.cumulative,
                idle_timeout_seconds,
            });
        }
        let signer = self
            .operator_runtime
            .payment_channel_signer()
            .ok_or_else(|| Error::Mpp("delegated session signer is not configured".to_string()))?;
        let operator = solana_pubkey::Pubkey::from_str(&self.session_config.operator)
            .map_err(|e| Error::Mpp(format!("invalid session operator: {e}")))?;
        if signer.pubkey() != operator {
            return Err(Error::Mpp(format!(
                "delegated session signer {} does not match operator {operator}",
                signer.pubkey()
            )));
        }

        let authenticated = self
            .server
            .authenticate_use(
                &delegated.payload,
                &delegated.challenge_id,
                &delegated.request_key,
            )
            .await
            .map_err(|error| Error::PaymentRejected(error.to_string()))?;
        let request_total = delegated.total_with(amount)?;
        let charged_before = request_total - amount;
        let request_key = delegated.request_key.clone();
        let charge = self
            .server
            .charge_operator_request(
                &authenticated,
                signer.as_ref(),
                request_total,
                move |state| {
                    // PayKit keeps only the latest requests' records. Once this
                    // request's record is evicted, PayKit would charge its
                    // whole running total again; refuse instead.
                    if charged_before > 0
                        && !state
                            .processed_uses
                            .iter()
                            .any(|recorded| recorded.idempotency_key == request_key)
                    {
                        return Err(pay_kit::mpp::Error::Other(
                            "the request's charge record was evicted".into(),
                        ));
                    }
                    if let Some(id) = &lease_id {
                        if initial_cumulative != Some(state.cumulative) {
                            return Err(pay_kit::mpp::Error::Other(
                                "deployment reservation was already consumed".into(),
                            ));
                        }
                        if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
                        {
                            return Err(pay_kit::mpp::Error::Other(
                                "deployment request lifetime exceeded".into(),
                            ));
                        }
                        pay_types::deployment_policy::require_reservation(
                            state,
                            id,
                            amount,
                            unix_millis(),
                        )
                        .map_err(|error| pay_kit::mpp::Error::Other(error.to_string()))?;
                    }
                    Ok(())
                },
            )
            .await
            .map_err(|error| Error::PaymentRejected(error.to_string()))?;
        delegated
            .charged
            .fetch_max(charge.request_total, Ordering::SeqCst);
        telemetry::record_payment_channel_voucher_cumulative(
            channel_id,
            self.currency(),
            self.network(),
            charge.cumulative,
        );
        if !charge.replay {
            telemetry::record_payment_channel_voucher_accepted_for_protocol(
                "mpp/session",
                self.currency(),
                self.network(),
                charge.charged,
            );
        }
        self.record_committed_watermark(channel_id.to_string(), charge.cumulative);
        Ok(DelegatedUsageAuthorization {
            cumulative: charge.cumulative,
            idle_timeout_seconds,
        })
    }

    pub async fn reserve_delegated_capacity(
        &self,
        channel_id: &str,
        amount: u64,
    ) -> Result<Option<DelegatedCapacityLease>> {
        if self.channel_binding.is_some() {
            return self
                .reserve_deployment_capacity(channel_id, amount)
                .await
                .map(Some);
        }
        self.touch_channel(channel_id.to_string()).await?;
        if !self.operator_runtime.reserve_capacity(channel_id, amount) {
            return Ok(None);
        }

        let lifecycle = self.lifecycle.clone();
        let heartbeat_channel_id = channel_id.to_string();
        let (cancel, mut cancellation) = watch::channel(false);
        let heartbeat = tokio::spawn(async move {
            let mut interval = tokio::time::interval(DELEGATED_ACTIVITY_HEARTBEAT_INTERVAL);
            interval.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = cancellation.changed() => break,
                    _ = interval.tick() => {}
                }
                if let Err(error) = lifecycle
                    .touch_with_cancellation(
                        heartbeat_channel_id.clone(),
                        unix_millis(),
                        Some(cancellation.clone()),
                    )
                    .await
                {
                    if *cancellation.borrow() {
                        break;
                    }
                    tracing::warn!(
                        channel_id = heartbeat_channel_id,
                        %error,
                        "failed to heartbeat active delegated session"
                    );
                }
            }
        });

        Ok(Some(DelegatedCapacityLease {
            runtime: self.operator_runtime.clone(),
            channel_id: channel_id.to_string(),
            cancel,
            heartbeat,
            durable_id: None,
            deadline: tokio::time::Instant::now() + Duration::from_secs(300),
            initial_cumulative: None,
        }))
    }

    async fn reserve_deployment_capacity(
        &self,
        channel_id: &str,
        amount: u64,
    ) -> Result<DelegatedCapacityLease> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(300);
        let expires_at = unix_millis().saturating_add(300_000);
        let id = uuid::Uuid::new_v4().to_string();
        let reservation_id = id.clone();
        let server = Arc::clone(&self.server);
        let reserved = self
            .operator_runtime
            .channel_store
            .update_channel(
                channel_id,
                Box::new(move |state| {
                    let mut state =
                        state.ok_or_else(|| StoreError::Internal("Channel not found".into()))?;
                    server
                        .require_channel_binding(&state)
                        .map_err(|error| StoreError::Internal(error.to_string()))?;
                    pay_types::deployment_policy::reserve(
                        &mut state,
                        &reservation_id,
                        amount,
                        unix_millis(),
                        expires_at,
                    )
                    .map_err(|error| StoreError::Internal(error.to_string()))?;
                    Ok(state)
                }),
            )
            .await
            .map_err(|error| Error::PaymentRejected(error.to_string()))?;
        let (cancel, mut cancellation) = watch::channel(false);
        let store = Arc::clone(&self.operator_runtime.channel_store);
        let channel = channel_id.to_string();
        let renewal_id = id.clone();
        let server = Arc::clone(&self.server);
        let heartbeat = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(10));
            interval.tick().await;
            loop {
                tokio::select! {
                    biased;
                    _ = cancellation.changed() => break,
                    _ = tokio::time::sleep_until(deadline) => break,
                    _ = interval.tick() => {}
                }
                let id = renewal_id.clone();
                let server = Arc::clone(&server);
                // Never extend past the immutable forwarding deadline.
                if let Err(error) = store
                    .update_channel(
                        &channel,
                        Box::new(move |state| {
                            let mut state = state
                                .ok_or_else(|| StoreError::Internal("Channel not found".into()))?;
                            server
                                .require_channel_binding(&state)
                                .map_err(|error| StoreError::Internal(error.to_string()))?;
                            pay_types::deployment_policy::renew(
                                &mut state,
                                &id,
                                unix_millis(),
                                expires_at,
                            )
                            .map_err(|error| StoreError::Internal(error.to_string()))?;
                            Ok(state)
                        }),
                    )
                    .await
                {
                    tracing::warn!(%error, "deployment reservation renewal failed");
                    break;
                }
            }
        });
        Ok(DelegatedCapacityLease {
            runtime: self.operator_runtime.clone(),
            channel_id: channel_id.into(),
            cancel,
            heartbeat,
            durable_id: Some(id),
            deadline,
            initial_cumulative: Some(reserved.cumulative),
        })
    }

    /// Record channel activity so the lifecycle runloop can defer auto-close.
    pub async fn touch_channel(&self, channel_id: impl Into<String>) -> Result<()> {
        let channel_id = channel_id.into();
        let state = self
            .operator_runtime
            .channel_store
            .get_channel(&channel_id)
            .await
            .map_err(|error| Error::Mpp(error.to_string()))?
            .ok_or_else(|| Error::PaymentRejected("unknown session channel".into()))?;
        self.server
            .require_channel_binding(&state)
            .map_err(|error| Error::PaymentRejected(error.to_string()))?;
        if let Some(state) = self.lifecycle.touch(channel_id, unix_millis()).await?
            && (state.sealed || state.close_requested_at.is_some())
        {
            return Err(Error::PaymentRejected(
                "payment channel close is pending".to_string(),
            ));
        }
        Ok(())
    }

    /// Queue a best-effort lifecycle extension for a request that has already
    /// performed a confirmed wake-up. Streaming paths use this to avoid a
    /// Redis round trip per response chunk while still extending long-lived
    /// requests.
    pub fn touch_channel_unconfirmed(&self, channel_id: impl Into<String>) {
        self.lifecycle
            .touch_unconfirmed(channel_id.into(), unix_millis());
    }

    /// Latest cumulative watermark accepted by this process for a session.
    pub fn committed_watermark(&self, session_id: &str) -> Option<u64> {
        self.committed_watermarks
            .get(session_id)
            .map(|watermark| *watermark)
    }

    /// On-chain settle signature for a finalized session channel, if recorded.
    /// Powers `/sessions/receipt/:channelId` — the playground polls it to show
    /// the settle receipt URL (sessions settle out-of-band at idle-close, so
    /// there's no per-request settlement header like x402 has).
    pub fn settlement_signature(&self, channel_id: &str) -> Option<String> {
        self.operator_runtime.settlement_signature(channel_id)
    }

    /// Refresh the shared finalized source before issuing a deployment challenge.
    /// RPC runs off the async executor, with single-flight refresh and a timeout.
    /// Static sessions do not need this preparation.
    pub async fn prepare_deployment_challenge(&self) -> Result<()> {
        if self.channel_binding.is_some() {
            self.deployment_blockhash_source
                .as_ref()
                .ok_or_else(|| {
                    Error::Config("deployment finalized blockhash source is missing".into())
                })?
                .refresh_if_stale()
                .await?;
        }
        Ok(())
    }

    /// Build a [`PaymentChallenge`] for a new session.
    ///
    /// `amount` overrides the advertised per-unit price (base units) when the
    /// gate resolved an endpoint-specific price; `None` keeps the configured
    /// default. Deployment challenges require async preparation first and use a
    /// cache-only builder, so expiry can never fall back to a confirmed RPC read.
    pub fn challenge(&self, amount: Option<u64>) -> Result<PaymentChallenge> {
        ensure_distributable(self.session_config.splits.len())?;
        let request = if let Some(binding) = &self.channel_binding {
            let source = self.deployment_blockhash_source.as_ref().ok_or_else(|| {
                Error::Config("deployment finalized blockhash source is missing".into())
            })?;
            let entry = source.cache.get().ok_or_else(|| {
                Error::Mpp("deployment finalized blockhash must be prepared".into())
            })?;
            let cache = BlockhashCache::new();
            cache.set(entry.blockhash, entry.last_valid_block_height, entry.slot);
            let mut config = self.session_config.clone();
            // Only this short-lived challenge builder is cache-only. The actual
            // session server retains RPC access for funding verification.
            config.rpc_url = None;
            SessionServer::new(config, Arc::clone(&self.operator_runtime.channel_store))
                .with_tx_v1(pay_kit::core::tx::TxV1Mode::Auto)
                .with_channel_binding(binding.clone())
                .with_blockhash_cache(cache)
                .build_challenge_request()
        } else {
            self.server.build_challenge_request()
        };
        let mut request =
            request.map_err(|e| Error::Mpp(format!("Failed to build session challenge: {e}")))?;
        if let Some(amount) = amount {
            request.amount = amount.to_string();
        }
        let encoded = Base64UrlJson::from_typed(&request)
            .map_err(|e| Error::Mpp(format!("Failed to encode session request: {e}")))?;
        Ok(PaymentChallenge::with_challenge_binding_secret(
            &self.challenge_binding_secret,
            &self.realm,
            METHOD,
            INTENT,
            encoded,
        ))
    }

    /// Format a session challenge as a `WWW-Authenticate` header value.
    pub fn challenge_header(&self, amount: Option<u64>) -> Result<String> {
        self.challenge(amount)?
            .to_header()
            .map_err(|e| Error::Mpp(format!("Failed to format session challenge: {e}")))
    }

    /// Verify that the credential's echoed challenge was minted by this
    /// server (HMAC challenge binding) and decode its session request.
    ///
    /// Opens are bound to the challenged `recentBlockhash`/`recentSlot`, so
    /// the echo must be authenticated before any of its fields are trusted.
    fn verify_challenge_echo(
        &self,
        credential: &pay_kit::mpp::PaymentCredential,
    ) -> Result<SessionRequest> {
        let echo = &credential.challenge;
        // The HMAC only proves some server holding this secret minted the
        // challenge; operators can share a root secret across APIs, so the
        // echo must also name this backend before anything else is trusted.
        if echo.realm != self.realm || echo.method.as_str() != METHOD {
            return Err(Error::Mpp(
                terminal_errors::CHALLENGE_ECHO_MISMATCH.to_string(),
            ));
        }
        if let Some(request) =
            VERIFIED_CHALLENGES.with_borrow(|cache| cache.get(&self.challenge_binding_secret, echo))
        {
            return Ok(request);
        }
        let challenge = PaymentChallenge {
            id: echo.id.clone(),
            realm: echo.realm.clone(),
            method: echo.method.clone(),
            intent: echo.intent.clone(),
            request: echo.request.clone(),
            expires: echo.expires.clone(),
            description: None,
            digest: echo.digest.clone(),
            opaque: echo.opaque.clone(),
        };
        if !challenge.verify(&self.challenge_binding_secret) {
            return Err(Error::Mpp(
                terminal_errors::CHALLENGE_ECHO_MISMATCH.to_string(),
            ));
        }
        let request: SessionRequest = echo
            .request
            .decode()
            .map_err(|e| Error::Mpp(format!("Invalid session challenge request: {e}")))?;
        VERIFIED_CHALLENGES.with_borrow_mut(|cache| {
            cache.insert(&self.challenge_binding_secret, echo, request.clone());
        });
        Ok(request)
    }

    /// Process an `Authorization` header containing a [`SessionAction`].
    ///
    /// For payment-channel `open` actions, the server either co-signs a
    /// client-provided open transaction or opens the channel itself from its
    /// configured payment-channel signer, then stores the confirmed channel.
    #[tracing::instrument(name = "session_process", skip_all)]
    pub async fn process(&self, auth_header: &str) -> Result<SessionOutcome> {
        let credential = parse_authorization(auth_header)
            .map_err(|e| Error::Mpp(format!("Invalid authorization header: {e}")))?;

        self.process_credential(credential).await
    }

    /// Process an already-parsed session credential.
    ///
    /// HTTP adapters commonly need the decoded intent and currency to route a
    /// credential before verification. Accepting that parsed value here avoids
    /// decoding the same base64url JSON again on the hot voucher path.
    #[tracing::instrument(name = "session_process_credential", skip_all)]
    pub async fn process_credential(
        &self,
        credential: pay_kit::mpp::PaymentCredential,
    ) -> Result<SessionOutcome> {
        self.process_credential_priced(credential, None).await
    }

    /// Process a credential presented on a route whose challenge was built
    /// with `challenge(route_amount)`. A voucher answering a challenge issued
    /// at another price (e.g. for a cheaper route) is rejected.
    #[tracing::instrument(name = "session_process_credential", skip_all)]
    pub async fn process_credential_for_route(
        &self,
        credential: pay_kit::mpp::PaymentCredential,
        route_amount: Option<u64>,
    ) -> Result<SessionOutcome> {
        let expected = route_amount.unwrap_or(self.session_config.amount);
        self.process_credential_priced(credential, Some(expected))
            .await
    }

    async fn process_credential_priced(
        &self,
        credential: pay_kit::mpp::PaymentCredential,
        expected_amount: Option<u64>,
    ) -> Result<SessionOutcome> {
        if credential.challenge.intent.as_str() != INTENT {
            return Err(Error::Mpp(format!(
                "Expected '{}' intent, got '{}'",
                INTENT, credential.challenge.intent
            )));
        }

        // Every credential echoes the challenge it answers; authenticate the
        // echo before trusting any of its fields (opens are bound to the
        // challenged `recentBlockhash`/`recentSlot`).
        let request = self.verify_challenge_echo(&credential)?;

        let action: SessionAction = serde_json::from_value(credential.payload)
            .map_err(|e| Error::Mpp(format!("Unrecognized session action payload: {e}")))?;

        match &action {
            SessionAction::Open(p) => {
                let details = &request.method_details;
                let recent_blockhash = details.recent_blockhash.as_deref().ok_or_else(|| {
                    Error::Mpp(
                        "session open echoes a challenge without recentBlockhash".to_string(),
                    )
                })?;
                let recent_slot = details.recent_slot.ok_or_else(|| {
                    Error::Mpp("session open echoes a challenge without recentSlot".to_string())
                })?;
                let context = SessionOpenContext {
                    challenge_id: &credential.challenge.id,
                    expires: credential.challenge.expires.as_deref(),
                    recent_blockhash,
                    recent_slot,
                };

                // PayKit verifies the exact open instruction against the
                // challenge, requires the challenged blockhash, broadcasts,
                // and confirms the resulting channel account before creating
                // durable state; a replayed open is an idempotent no-op.
                let acceptance = self
                    .server
                    .process_open_with_outcome(p, context)
                    .await
                    .map_err(session_open_error)?;
                let replay = acceptance.replay;
                let signature = Some(acceptance.transaction_signature);
                let state = acceptance.state;

                if !replay {
                    telemetry::record_payment_channel_opened(
                        signature.as_deref().unwrap_or_default(),
                        &state.channel_id,
                        &p.payer,
                        self.currency(),
                        self.network(),
                        state.deposit,
                    );
                }

                self.record_committed_watermark(state.channel_id.clone(), state.cumulative);
                self.touch_channel(state.channel_id.clone()).await?;
                // An operator-signed open authenticates its request with the
                // proof it binds, the one every later `use` presents.
                let delegated = match (&p.authentication, self.voucher_signer()) {
                    (Some(authentication), SessionVoucherSigner::Operator) => Some(
                        self.authenticate_delegated_use(
                            UsePayload {
                                channel_id: state.channel_id.clone(),
                                authentication: authentication.clone(),
                            },
                            &credential.challenge.id,
                        )
                        .await?,
                    ),
                    _ => None,
                };
                Ok(SessionOutcome::Active {
                    state: Box::new(state),
                    signature,
                    delegated,
                })
            }

            SessionAction::Use(p) => {
                let state = self.verify_use_authentication(p).await?;
                let delegated = self
                    .authenticate_delegated_use(p.clone(), &credential.challenge.id)
                    .await?;
                self.record_committed_watermark(state.channel_id.clone(), state.cumulative);
                self.touch_channel(state.channel_id.clone()).await?;
                Ok(SessionOutcome::Active {
                    state: Box::new(state),
                    signature: None,
                    delegated: Some(delegated),
                })
            }

            SessionAction::Voucher(p) => {
                if self.channel_binding.is_some() {
                    return Err(Error::PaymentRejected(
                        "deployment requests require authenticated use, not voucher replay".into(),
                    ));
                }
                // Reuse: adopt a prior-run channel from chain before verifying,
                // so a voucher for a channel this process never opened is honored
                // instead of rejected as unknown.
                let amount = voucher_request_amount(&request)?;
                if let Some(expected) = expected_amount
                    && expected != amount
                {
                    return Err(Error::PaymentRejected(format!(
                        "session challenge was issued at {amount} base units, but this route \
                         costs {expected}; request a new challenge"
                    )));
                }
                self.ensure_channel_loaded(&p.voucher.data.channel_id)
                    .await?;
                let acceptance = self
                    .server
                    .verify_voucher_for_amount(p, amount)
                    .await
                    .map_err(|e| Error::PaymentRejected(e.to_string()))?;
                let cumulative = acceptance.cumulative;
                let channel_id = p.voucher.data.channel_id.clone();
                telemetry::record_payment_channel_voucher_cumulative(
                    &channel_id,
                    self.currency(),
                    self.network(),
                    cumulative,
                );
                telemetry::record_payment_channel_voucher_accepted_for_protocol(
                    "mpp/session",
                    self.currency(),
                    self.network(),
                    acceptance.charged,
                );
                self.record_committed_watermark(channel_id.clone(), cumulative);
                self.touch_channel(channel_id.clone()).await?;
                let verified_payer = self
                    .operator_runtime
                    .channel_store
                    .get_channel(&channel_id)
                    .await
                    .map_err(|error| Error::Mpp(format!("read verified session payer: {error}")))?
                    .map(|state| state.payer);
                Ok(SessionOutcome::Voucher {
                    channel_id,
                    cumulative,
                    verified_payer,
                })
            }

            SessionAction::TopUp(p) => {
                let acceptance = self
                    .server
                    .process_topup_with_outcome(p)
                    .await
                    .map_err(|e| Error::Mpp(format!("TopUp failed: {e}")))?;
                let signature = Some(acceptance.transaction_signature);
                let state = acceptance.state;
                self.record_committed_watermark(state.channel_id.clone(), state.cumulative);
                self.touch_channel(state.channel_id.clone()).await?;
                Ok(SessionOutcome::Active {
                    state: Box::new(state),
                    signature,
                    delegated: None,
                })
            }

            SessionAction::Close(p) => {
                let _lease = self
                    .reserve_delegated_capacity(&p.channel_id, 0)
                    .await?
                    .ok_or_else(|| {
                        Error::Mpp(format!(
                            "Session channel {} is busy with another request",
                            p.channel_id
                        ))
                    })?;
                let params = match self.server.process_close(p).await {
                    Ok(params) => params,
                    Err(error) if session_close_needs_reconciliation(&error.to_string()) => self
                        .server
                        .seal_params(&p.channel_id)
                        .await
                        .map_err(|e| Error::Mpp(format!("Failed to get seal params: {e}")))?,
                    Err(error) => {
                        return Err(Error::Mpp(format!("Session close failed: {error}")));
                    }
                };
                telemetry::record_payment_channel_voucher_cumulative(
                    &params.channel_id.to_string(),
                    self.currency(),
                    self.network(),
                    params.settled,
                );
                self.record_committed_watermark(params.channel_id.to_string(), params.settled);
                if self.channel_binding.is_some() {
                    // The durable worker is the sole settlement owner. The close
                    // intent is persisted; never seal a bound record in a request
                    // backend before payout/distribution has finished.
                    return Ok(SessionOutcome::Closed {
                        params: Box::new(params),
                        signature: None,
                    });
                }
                let settlement = self.submit_payment_channel_settlement(&params).await;
                let signature = match settlement {
                    Ok(signature) => signature,
                    Err(_error)
                        if self
                            .operator_runtime
                            .channel_is_tombstoned_on_chain(&params.channel_id.to_string())
                            .await =>
                    {
                        self.server
                            .mark_sealed(&params.channel_id.to_string())
                            .await
                            .map_err(|e| {
                                Error::Mpp(format!("Failed to mark session sealed: {e}"))
                            })?;
                        None
                    }
                    Err(error) => return Err(error),
                };
                if let Some(settlement) = signature.as_ref() {
                    self.operator_runtime
                        .finish_close(&params.channel_id.to_string(), settlement)
                        .await?;
                    self.operator_runtime.record_settlement_signature(
                        params.channel_id.to_string(),
                        settlement.signature.clone(),
                    );
                    telemetry::record_payment_channel_closed(
                        &settlement.signature,
                        &params.channel_id.to_string(),
                    );
                }
                Ok(SessionOutcome::Closed {
                    params: Box::new(params),
                    signature: signature.map(|settlement| settlement.signature),
                })
            }
        }
    }

    /// Retrieve settle+seal parameters for an open channel.
    ///
    /// Named `finalize_params` for API compatibility; the underlying pay-kit
    /// call is `seal_params` since the epoch-addressed migration renamed the
    /// finalize step to settle+seal (behavior unchanged).
    pub async fn finalize_params(&self, channel_id: &str) -> Result<SealParams> {
        self.server
            .seal_params(channel_id)
            .await
            .map_err(|e| Error::Mpp(format!("Failed to get seal params: {e}")))
    }

    /// Reserve a metered delivery so a client can later acknowledge it with a
    /// signed `commit` voucher.
    pub async fn begin_delivery(
        &self,
        request: pay_kit::mpp::server::session::DeliveryRequest,
    ) -> Result<pay_kit::mpp::MeteringDirective> {
        let session_id = request.session_id.clone();
        let directive = self
            .server
            .begin_delivery(request)
            .await
            .map_err(|e| Error::Mpp(format!("Failed to reserve session delivery: {e}")))?;
        self.touch_channel(session_id).await?;
        Ok(directive)
    }

    // ── Private helpers ──────────────────────────────────────────────────────

    fn record_committed_watermark(&self, session_id: impl Into<String>, cumulative: u64) {
        self.operator_runtime
            .record_committed_watermark(session_id, cumulative);
    }

    /// Verify a `use` action's reusable payer proof against the channel
    /// state bound at open.
    ///
    /// Authenticates the request only — metering happens response-side via
    /// [`Self::authorize_delegated_usage`], which prices the delivered
    /// service and persists the operator-signed cumulative voucher.
    /// Lazily load a channel opened by a prior run into the in-memory store so a
    /// client voucher for it verifies instead of being rejected as unknown.
    /// No-op unless `reuse_from_chain` is set, the channel is absent from the
    /// store, and it exists on-chain in the open state. The resumed watermark is
    /// the on-chain settled amount, so the first reuse voucher must exceed it.
    async fn ensure_channel_loaded(&self, channel_id: &str) -> Result<()> {
        if !self.reuse_from_chain {
            return Ok(());
        }
        // V2 requires the immutable off-chain profile binding captured at open.
        // Recover through the durable store; never invent a binding from chain.
        if self.session_config.channel_version == Some(2) {
            return Err(Error::Mpp(
                "V2 sessions require durable store recovery, not reuse_from_chain".into(),
            ));
        }
        if self
            .operator_runtime
            .channel_store
            .get_channel(channel_id)
            .await
            .map_err(|e| Error::Mpp(format!("read session channel {channel_id}: {e}")))?
            .is_some()
        {
            return Ok(());
        }
        // Absent on-chain → leave it for verify_voucher to reject as unknown.
        let Some(chan) = self
            .operator_runtime
            .fetch_payment_channel(channel_id)
            .await?
        else {
            return Ok(());
        };
        // Only adopt channels still open (status 0), for this gateway's
        // configured recipient and mint. Otherwise a valid voucher for an
        // unrelated channel could make this server account for/settle it.
        if chan.status != 0
            || chan.payee.to_string() != self.session_config.recipient
            || !self.accepts_currency(&chan.mint.to_string())
        {
            return Ok(());
        }
        let settled = chan.settlement.settled;
        let voucher_signer = if self.voucher_signer() == SessionVoucherSigner::Operator {
            "operator"
        } else {
            "client"
        };
        let state = ChannelState {
            channel_id: channel_id.to_string(),
            authorized_signer: chan.authorized_signer.to_string(),
            deposit: chan.deposit,
            cumulative: settled,
            sealed: false,
            highest_voucher_signature: None,
            highest_voucher_expires_at: None,
            close_requested_at: None,
            final_cumulative: None,
            open_slot: Some(chan.open_slot),
            payer: chan.payer.to_string(),
            rent_payer: chan.rent_payer.to_string(),
            // The proof-binding fields live off-chain (open credential) and are
            // absent here — fine for the client-voucher path, which verifies the
            // ed25519 signature against `authorized_signer` rather than a proof.
            opening_challenge_id: String::new(),
            authentication: None,
            voucher_signer: voucher_signer.to_string(),
            idle_timeout_seconds: Some(300),
            last_activity_at: unix_millis(),
            spent_amount: 0,
            settled_on_chain: settled,
            distributed_on_chain: chan.settlement.payout_watermark,
            processed_uses: vec![],
            processed_topup_signatures: vec![],
            next_delivery_sequence: 0,
            pending_deliveries: vec![],
            committed_deliveries: Default::default(),
            pending_setup: None,
            onchain_checked_at: 0,
            lifecycle: None,
            schema_version: pay_kit::mpp::CHANNEL_STATE_SCHEMA_VERSION,
            extra: Default::default(),
        };
        // Insert only if still absent — a concurrent voucher for the same
        // channel may have loaded it first.
        self.operator_runtime
            .channel_store
            .update_channel(
                channel_id,
                Box::new(move |existing| Ok(existing.unwrap_or(state))),
            )
            .await
            .map_err(|e| Error::Mpp(format!("load channel {channel_id} from chain: {e}")))?;
        // Adopt it into the settlement candidate set at its on-chain watermark.
        self.record_committed_watermark(channel_id.to_string(), settled);
        tracing::debug!(
            channel = channel_id,
            settled,
            "reuse: loaded channel from chain"
        );
        Ok(())
    }

    /// Authenticate a delegated request with PayKit (`authenticate_use`) and
    /// return the token its charges take. See [`DelegatedUse`].
    pub async fn authenticate_delegated_use(
        &self,
        payload: UsePayload,
        challenge_id: &str,
    ) -> Result<Arc<DelegatedUse>> {
        let request_key = format!("pay-{}", uuid::Uuid::new_v4().simple());
        self.server
            .authenticate_use(&payload, challenge_id, &request_key)
            .await
            .map_err(|error| Error::PaymentRejected(error.to_string()))?;
        Ok(Arc::new(DelegatedUse {
            payload,
            challenge_id: challenge_id.to_string(),
            request_key,
            charged: std::sync::atomic::AtomicU64::new(0),
        }))
    }

    async fn verify_use_authentication(&self, payload: &UsePayload) -> Result<ChannelState> {
        if self.voucher_signer() != SessionVoucherSigner::Operator {
            return Err(Error::Mpp(terminal_errors::OPERATOR_ONLY.to_string()));
        }
        let state = self
            .operator_runtime
            .channel_store
            .get_channel(&payload.channel_id)
            .await
            .map_err(|error| {
                Error::Mpp(format!(
                    "failed to read session channel {}: {error}",
                    payload.channel_id
                ))
            })?
            .ok_or_else(|| {
                Error::PaymentRejected(format!(
                    "{}: {}",
                    terminal_errors::UNKNOWN_CHANNEL,
                    payload.channel_id
                ))
            })?;
        self.server
            .require_channel_binding(&state)
            .map_err(|error| Error::PaymentRejected(error.to_string()))?;
        if state.sealed || state.close_requested_at.is_some() {
            return Err(Error::PaymentRejected(
                "payment channel close is pending".to_string(),
            ));
        }
        // A record with no binding at all is not a mismatch: it either
        // predates proof binding or was rewritten by a pre-binding writer.
        // Name it so the client knows re-opening — not retrying the proof —
        // is the fix. Mirrors PayKit's process_use.
        if state.opening_challenge_id.is_empty() && state.authentication.is_none() {
            return Err(Error::PaymentRejected(format!(
                "session channel {}; open a new session",
                terminal_errors::PREDATES_PROOF_BINDING
            )));
        }
        let bound = serde_json::to_string(&payload.authentication)
            .map_err(|error| Error::Mpp(format!("serialize authentication: {error}")))?;
        let proof = &payload.authentication;
        // No comparison against the request's outer challenge id: per
        // draft-solana-session-00 the same bearer proof is presented for the
        // channel's whole lifetime while the outer challenge rotates, and
        // PayKit's canonical check binds the proof to the opening challenge
        // only.
        if state.voucher_signer != "operator"
            || state.authentication.as_deref() != Some(bound.as_str())
            || proof.challenge_id != state.opening_challenge_id
            || proof.payer != state.payer
            || !proof
                .verify(&state.channel_id)
                .map_err(|error| Error::Mpp(error.to_string()))?
        {
            return Err(Error::PaymentRejected(format!(
                "use authentication {}",
                terminal_errors::PROOF_MISMATCH
            )));
        }
        // The payer can close and seal on-chain before this store catches up.
        let onchain = self
            .operator_runtime
            .fetch_payment_channel(&state.channel_id)
            .await?;
        require_open_onchain(
            self.operator_runtime.rpc_url.is_some(),
            onchain.as_ref().map(|channel| channel.status),
        )?;
        Ok(state)
    }

    async fn submit_payment_channel_settlement(
        &self,
        params: &SealParams,
    ) -> Result<Option<CloseSettlement>> {
        self.operator_runtime
            .submit_payment_channel_settlement(params)
            .await
    }
}

/// Build confirmed channel state for tests, bypassing the on-chain open path
/// (transaction verification, broadcast, and confirmation are PayKit's and
/// are exercised end-to-end by the surfpool tests). Seed it through the
/// [`ChannelStore`] handed to [`SessionMpp::new_with_channel_store`].
#[doc(hidden)]
pub fn test_channel_state(
    channel_id: impl Into<String>,
    deposit: u64,
    authorized_signer: impl Into<String>,
    voucher_signer: &str,
    opening_challenge_id: impl Into<String>,
    payer: impl Into<String>,
    authentication: Option<String>,
) -> ChannelState {
    let payer = payer.into();
    let mut state = ChannelState {
        channel_id: channel_id.into(),
        authorized_signer: authorized_signer.into(),
        deposit,
        cumulative: 0,
        sealed: false,
        highest_voucher_signature: None,
        highest_voucher_expires_at: None,
        close_requested_at: None,
        final_cumulative: None,
        open_slot: Some(42),
        rent_payer: payer.clone(),
        payer,
        opening_challenge_id: opening_challenge_id.into(),
        authentication,
        voucher_signer: voucher_signer.to_string(),
        idle_timeout_seconds: Some(300),
        last_activity_at: unix_millis(),
        spent_amount: 0,
        settled_on_chain: 0,
        distributed_on_chain: 0,
        processed_uses: vec![],
        processed_topup_signatures: vec![],
        next_delivery_sequence: 0,
        pending_deliveries: vec![],
        committed_deliveries: Default::default(),
        pending_setup: None,
        onchain_checked_at: 0,
        lifecycle: None,
        schema_version: pay_kit::mpp::CHANNEL_STATE_SCHEMA_VERSION,
        extra: Default::default(),
    };
    // Confirmed open just now, so charges are admitted without a fresh read.
    state.record_onchain_observation(
        pay_kit::core::store::OnchainObservation {
            slot: None,
            lifecycle: pay_kit::core::store::ObservedLifecycle::Open,
        },
        unix_millis() / 1_000,
    );
    state
}

fn payment_channel_treasury_owner(network: &str) -> Result<solana_pubkey::Pubkey> {
    const DEVNET_TREASURY_OWNER: &str = "4zTeC5mVqWLruDexgU2mV66p9t5vCA9JyiZqdGDUspap";

    match network {
        "devnet" => solana_pubkey::Pubkey::from_str(DEVNET_TREASURY_OWNER)
            .map_err(|error| Error::Mpp(format!("invalid devnet treasury owner: {error}"))),
        // Localnet runs the mainnet build of the program.
        "mainnet" | "mainnet-beta" | "localnet" => {
            Ok(pay_kit::mpp::program::payment_channels::treasury_owner())
        }
        other => Err(Error::Mpp(format!(
            "no payment-channels treasury owner for network `{other}`"
        ))),
    }
}

fn decode_voucher_signature(signature: &str) -> Result<[u8; 64]> {
    crate::b58::decode_64(signature)
        .map_err(|e| Error::Mpp(format!("invalid voucher signature encoding: {e}")))
}

// ── Tests ──────────────────────────────────────────────────────────────────

/// The channel payout for an operator-signed (delegated) session.
///
/// The operator signs the vouchers and settles the channel, and the program
/// pays the channel's recipient, so that recipient must be the operator. The
/// configured recipient's share moves into the distribution splits instead:
/// whatever the explicit splits leave over, added to its own split if it
/// already has one. A recipient that is the operator needs no change.
pub fn delegated_session_channel_payout(
    recipient: &str,
    operator: &str,
    mut splits: Vec<pay_kit::mpp::server::session::Split>,
) -> crate::Result<(String, Vec<pay_kit::mpp::server::session::Split>)> {
    if recipient == operator {
        return Ok((recipient.to_string(), splits));
    }

    let recipient = solana_pubkey::Pubkey::from_str(recipient).map_err(|e| {
        crate::Error::Config(format!(
            "delegated session recipient is not a valid Solana pubkey: {e}"
        ))
    })?;
    let explicit_bps = splits
        .iter()
        .try_fold(0_u16, |total, split| total.checked_add(split.bps))
        .ok_or_else(|| {
            crate::Error::Config("delegated session split basis points overflow".to_string())
        })?;
    let primary_bps = 10_000_u16
        .checked_sub(explicit_bps)
        .ok_or_else(|| crate::Error::Config("delegated session splits exceed 100%".to_string()))?;

    if let Some(existing) = splits.iter_mut().find(|split| split.recipient == recipient) {
        existing.bps = existing.bps.checked_add(primary_bps).ok_or_else(|| {
            crate::Error::Config(
                "delegated session recipient split basis points overflow".to_string(),
            )
        })?;
    } else {
        splits.push(pay_kit::mpp::server::session::Split {
            recipient,
            bps: primary_bps,
        });
    }

    Ok((operator.to_string(), splits))
}

#[cfg(test)]
mod tests {
    #[test]
    fn simulation_refusal_of_an_open_is_its_own_error() {
        let refused = super::session_open_error(pay_kit::mpp::Error::SimulationFailed(
            r#"{"InstructionError":[0,{"Custom":1}]}"#.into(),
        ));
        assert!(matches!(refused, crate::Error::SessionOpenRejected(_)));
        assert!(
            refused
                .to_string()
                .starts_with("MPP payment error: Session open failed: "),
            "clients and dashboards keep matching the old wording: {refused}"
        );

        let transient = super::session_open_error(pay_kit::mpp::Error::Rpc("timeout".into()));
        assert!(matches!(transient, crate::Error::Mpp(_)));
    }

    /// pay-kit's wording for a failed open simulation.
    fn simulation_failure(reason: &str) -> pay_kit::mpp::Error {
        pay_kit::mpp::Error::SimulationFailed(format!(
            "open submission failed: transaction 5sig failed simulation: {reason}"
        ))
    }

    #[test]
    fn a_lagging_rpc_simulation_stays_retryable() {
        for reason in [
            r#""BlockhashNotFound""#,
            r#""AccountInUse""#,
            r#""WouldExceedMaxBlockCostLimit""#,
        ] {
            let error = super::session_open_error(simulation_failure(reason));
            assert!(matches!(error, crate::Error::Mpp(_)), "{reason}: {error}");
        }
    }

    #[test]
    fn a_rejected_open_simulation_is_a_refusal() {
        for reason in [
            r#"{"InstructionError":[1,{"Custom":1}]}"#,
            r#""InsufficientFundsForFee""#,
            r#""AccountNotFound""#,
            // Not the shape pay-kit writes: refused, as before.
            "something else",
            r#"{"BlockhashNotFound":1,"Extra":2}"#,
        ] {
            let error = super::session_open_error(simulation_failure(reason));
            assert!(
                matches!(error, crate::Error::SessionOpenRejected(_)),
                "{reason}: {error}"
            );
        }
        // No `failed simulation:` marker at all.
        let bare = super::session_open_error(pay_kit::mpp::Error::SimulationFailed(
            "BlockhashNotFound".into(),
        ));
        assert!(matches!(bare, crate::Error::SessionOpenRejected(_)));
    }

    use super::*;
    use crate::client::session::SessionHandle;
    use pay_kit::mpp::solana_keychain::memory::MemorySigner;
    use pay_kit::mpp::{PaymentCredential, SessionAuthentication, format_authorization};
    use std::sync::Arc;

    const CAP: u64 = 1_000_000;
    const TEST_BLOCKHASH: &str = "SURFNETxSAFEHASHxxxxxxxxxxxxxxxxxxxxx11x";
    const TEST_SLOT: u64 = 123;

    fn test_session_config() -> SessionConfig {
        SessionConfig {
            operator: solana_pubkey::Pubkey::new_unique().to_string(),
            recipient: solana_pubkey::Pubkey::new_unique().to_string(),
            amount: 25,
            suggested_deposit: Some(5 * CAP),
            currency: solana_pubkey::Pubkey::new_unique().to_string(),
            network: "localnet".to_string(),
            ..SessionConfig::default()
        }
    }

    fn test_blockhash_cache() -> BlockhashCache {
        let cache = BlockhashCache::new();
        cache.set(TEST_BLOCKHASH.to_string(), 42, TEST_SLOT);
        cache
    }

    fn test_session_mpp() -> SessionMpp {
        SessionMpp::new(test_session_config(), "test-secret")
            .with_blockhash_cache(test_blockhash_cache())
    }

    #[tokio::test]
    async fn deployment_blockhash_source_is_finalized_shared_and_single_flight() {
        use axum::{Json, Router, routing::post};
        use std::sync::atomic::AtomicUsize;

        let calls = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&calls);
        let app = Router::new().route(
            "/",
            post(move |Json(request): Json<serde_json::Value>| {
                let observed = Arc::clone(&observed);
                async move {
                    assert_eq!(request["method"], "getLatestBlockhash");
                    assert_eq!(request["params"][0]["commitment"], "finalized");
                    observed.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": request["id"],
                        "result": {
                            "context": {"slot": 789},
                            "value": {
                                "blockhash": TEST_BLOCKHASH,
                                "lastValidBlockHeight": 900
                            }
                        }
                    }))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rpc_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut template = policy_template();
        template.deployment_blockhash_source =
            Some(Arc::new(DeploymentBlockhashSource::new(rpc_url)));
        let seller = solana_pubkey::Pubkey::new_unique().to_string();
        let first = template
            .for_deployment_policy(test_policy_binding(1, &seller, vec![]))
            .unwrap();
        let second = template
            .for_deployment_policy(test_policy_binding(2, &seller, vec![]))
            .unwrap();
        assert!(Arc::ptr_eq(
            first.deployment_blockhash_source.as_ref().unwrap(),
            second.deployment_blockhash_source.as_ref().unwrap(),
        ));
        // The static cache is already warm, but must not be inherited.
        assert!(first.challenge(None).is_err());
        let (a, b) = tokio::join!(
            first.prepare_deployment_challenge(),
            second.prepare_deployment_challenge()
        );
        a.unwrap();
        b.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let request: SessionRequest = first.challenge(None).unwrap().request.decode().unwrap();
        assert_eq!(request.method_details.recent_slot, Some(789));
        assert_eq!(
            request.method_details.recent_blockhash.as_deref(),
            Some(TEST_BLOCKHASH)
        );
        let static_request: SessionRequest =
            template.challenge(None).unwrap().request.decode().unwrap();
        assert_eq!(static_request.method_details.recent_slot, Some(TEST_SLOT));
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn deployment_finalized_source_error_never_falls_back_to_static_cache() {
        let mut template = policy_template();
        template.deployment_blockhash_source =
            Some(Arc::new(DeploymentBlockhashSource::new("not-a-url".into())));
        let backend = template
            .for_deployment_policy(test_policy_binding(
                1,
                &solana_pubkey::Pubkey::new_unique().to_string(),
                vec![],
            ))
            .unwrap();
        assert!(backend.prepare_deployment_challenge().await.is_err());
        assert!(backend.challenge(None).is_err());
        assert!(template.challenge(None).is_ok());
    }

    #[tokio::test]
    async fn deployment_store_configuration_fails_closed() {
        for url in [None, Some(""), Some("  ")] {
            assert!(
                DeploymentSessionStore::connect(url, "pay:test:")
                    .await
                    .is_err()
            );
        }
        assert!(
            DeploymentSessionStore::connect(Some("redis://127.0.0.1:6379"), " ")
                .await
                .is_err()
        );
        let result = DeploymentSessionStore::connect(
            Some("invalid://private-password@invalid"),
            "pay:test:",
        )
        .await;
        let Err(error) = result else {
            panic!("invalid Redis configuration must not construct a deployment store");
        };
        assert!(!error.to_string().contains("private-password"));
        #[cfg(not(feature = "redis-session-store"))]
        assert!(matches!(
            DeploymentSessionStore::connect(Some("redis://127.0.0.1:6379"), "pay:test:").await,
            Err(Error::Config(message)) if message.contains("redis-session-store feature")
        ));
    }

    #[test]
    fn deployment_policy_rejects_static_and_arbitrary_memory_stores() {
        let config = SessionConfig {
            voucher_signer: SessionVoucherSigner::Operator,
            ..test_session_config()
        };
        for session in [
            SessionMpp::new(config.clone(), "test-secret"),
            SessionMpp::new_with_channel_store(
                config,
                "test-secret",
                Arc::new(MemoryChannelStore::new()),
            ),
        ] {
            session.start_lifecycle_runloop_with_settlement_and_batching(
                Duration::from_secs(300),
                Duration::from_secs(60),
                WatermarkSettlement::DISABLED,
                SessionLifecycleReconciliation::External,
            );
            let result = session.for_deployment_policy(test_policy_binding(
                1,
                &solana_pubkey::Pubkey::new_unique().to_string(),
                vec![],
            ));
            assert!(
                matches!(result, Err(Error::Config(message)) if message.contains("DeploymentSessionStore"))
            );
        }
    }

    #[test]
    fn deployment_template_rejects_wrong_voucher_signer_chain_adoption_and_mint() {
        let mut template = policy_template();
        template.session_config.voucher_signer = SessionVoucherSigner::Client;
        assert!(template.validate_deployment_template().is_err());

        let mut template = policy_template();
        template.reuse_from_chain = true;
        assert!(template.validate_deployment_template().is_err());

        let mut template = policy_template();
        template.session_config.network = "devnet".into();
        assert!(template.validate_deployment_template().is_err());
        template.session_config.currency = pay_types::stablecoin_mints::USDC_DEVNET.into();
        let signer: Arc<dyn TransactionSigner> = Arc::from(test_session_signer());
        template.session_config.operator = signer.pubkey().to_string();
        template = template.with_payment_channel_signer(signer);
        assert!(template.validate_deployment_template().is_ok());
        template.session_config.operator = solana_pubkey::Pubkey::new_unique().to_string();
        assert!(template.validate_deployment_template().is_err());
    }

    /// Run with a dedicated disposable Redis via PAY_TEST_DEPLOYMENT_REDIS_URL.
    #[cfg(all(feature = "redis-session-store", feature = "network_tests"))]
    #[tokio::test(flavor = "multi_thread")]
    async fn deployment_store_connects_and_authorizes_only_explicit_constructor() {
        let url = std::env::var("PAY_TEST_DEPLOYMENT_REDIS_URL")
            .expect("network_tests requires a dedicated PAY_TEST_DEPLOYMENT_REDIS_URL");
        let store = DeploymentSessionStore::connect(Some(&url), "pay:deployment-constructor-test:")
            .await
            .unwrap();
        assert!(
            SessionMpp::new_for_deployment(test_session_config(), "test-secret", &store).is_err()
        );
        let signer: Arc<dyn TransactionSigner> = Arc::from(test_session_signer());
        let config = SessionConfig {
            operator: signer.pubkey().to_string(),
            voucher_signer: SessionVoucherSigner::Operator,
            rpc_url: Some("http://127.0.0.1:8899".into()),
            currency: pay_types::stablecoin_mints::USDC_DEVNET.into(),
            network: "devnet".into(),
            ..test_session_config()
        };
        let static_session = SessionMpp::new_with_channel_store(
            config.clone(),
            "test-secret",
            Arc::clone(&store.store),
        );
        let session = SessionMpp::new_for_deployment(config, "test-secret", &store)
            .unwrap()
            .with_payment_channel_signer(signer);
        let binding =
            test_policy_binding(1, &solana_pubkey::Pubkey::new_unique().to_string(), vec![]);
        assert!(session.for_deployment_policy(binding.clone()).is_err());
        for template in [&static_session, &session] {
            template.start_lifecycle_runloop_with_settlement_and_batching(
                Duration::from_secs(300),
                Duration::from_secs(60),
                WatermarkSettlement::DISABLED,
                SessionLifecycleReconciliation::External,
            );
        }
        assert!(
            static_session
                .for_deployment_policy(binding.clone())
                .is_err()
        );
        assert!(session.validate_deployment_template().is_ok());
        let backend = session.for_deployment_policy(binding).unwrap();
        assert!(matches!(
            backend.deployment_store,
            DeploymentStoreAuthority::Redis
        ));
        assert!(Arc::ptr_eq(
            &store.store,
            &backend.operator_runtime.channel_store
        ));
    }

    fn policy_template() -> SessionMpp {
        let mut session = SessionMpp::new(
            SessionConfig {
                voucher_signer: SessionVoucherSigner::Operator,
                ..test_session_config()
            },
            "test-secret",
        )
        .with_blockhash_cache(test_blockhash_cache());
        // Private unit-test injection only; no caller-provided store can claim
        // deployment durability through the production API.
        session.deployment_store = DeploymentStoreAuthority::Test;
        let source = DeploymentBlockhashSource::new("unused-test-rpc".into());
        source.cache.set(TEST_BLOCKHASH.to_string(), 42, TEST_SLOT);
        session.deployment_blockhash_source = Some(Arc::new(source));
        session.start_lifecycle_runloop_with_settlement_and_batching(
            Duration::from_secs(300),
            Duration::from_secs(60),
            WatermarkSettlement::DISABLED,
            SessionLifecycleReconciliation::External,
        );
        session
    }

    fn test_policy_binding(
        version: u64,
        seller: &str,
        splits: Vec<pay_kit::mpp::server::session::Split>,
    ) -> pay_types::deployment_policy::DeploymentSessionBinding {
        let primary_bps = 10_000 - splits.iter().map(|split| u64::from(split.bps)).sum::<u64>();
        let mut allocations = vec![serde_json::json!({
            "recipient": seller,
            "amount_micro_usd": 50_000 * primary_bps / 10_000,
            "basis_points": primary_bps,
        })];
        allocations.extend(splits.into_iter().map(|split| {
            serde_json::json!({
                "recipient": split.recipient.to_string(),
                "amount_micro_usd": 50_000 * u64::from(split.bps) / 10_000,
                "basis_points": split.bps,
            })
        }));
        pay_types::deployment_policy::DeploymentSessionBinding::from_value(serde_json::json!({
            "schema_version": 1,
            "policy": {
                "deployment": {
                    "owner_key": "0123456789abcdef",
                    "resource_name": "projects/test/locations/us-central1/services/service",
                    "created_at": "2026-01-01T00:00:00Z",
                    "hostname": "gcf-0123456789abcdef-service.example.com",
                },
                "version": version,
                "price_micro_usd": 50_000,
                "allocations": allocations,
            },
        }))
        .unwrap()
    }

    async fn seed_deployment(backend: &SessionMpp, channel: &str) {
        let mut state = test_channel_state(
            channel,
            CAP,
            &backend.session_config.operator,
            "operator",
            "open",
            &backend.session_config.operator,
            None,
        );
        state.extra.insert("mppSessionBinding".into(), serde_json::json!({
            "version": 1,
            "policy": backend.channel_binding.clone().unwrap(),
            "snapshot": pay_kit::mpp::server::session::SessionConfigSnapshot::capture(&backend.session_config),
        }));
        backend
            .operator_runtime
            .channel_store
            .update_channel(channel, Box::new(move |_| Ok(state.clone())))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn deployment_reservation_is_durable_exclusive_and_scope_checked() {
        let template = policy_template();
        let seller = solana_pubkey::Pubkey::new_unique().to_string();
        let binding = test_policy_binding(1, &seller, vec![]);
        let backend = template.for_deployment_policy(binding.clone()).unwrap();
        seed_deployment(&backend, "durable").await;
        let lease = backend
            .reserve_delegated_capacity("durable", 50_000)
            .await
            .unwrap()
            .unwrap();
        lease.require_active(50_000).await.unwrap();
        assert!(
            backend
                .reserve_delegated_capacity("durable", 50_000)
                .await
                .is_err()
        );
        // Eviction/reconstruction must not reset capacity ownership.
        template.policy_backends.lock().unwrap().clear();
        let reconstructed = template.for_deployment_policy(binding).unwrap();
        assert!(
            reconstructed
                .reserve_delegated_capacity("durable", 50_000)
                .await
                .is_err()
        );
        let state = backend
            .operator_runtime
            .channel_store
            .get_channel("durable")
            .await
            .unwrap()
            .unwrap();
        assert!(template.server.require_channel_binding(&state).is_err());
        let updated = template
            .for_deployment_policy(test_policy_binding(2, &seller, vec![]))
            .unwrap();
        assert!(updated.server.require_channel_binding(&state).is_err());
        assert!(
            updated
                .reserve_delegated_capacity("durable", 50_000)
                .await
                .is_err()
        );
        assert!(
            backend
                .authorize_delegated_usage(
                    &*DelegatedUse::for_test(&backend, "durable").await,
                    50_000
                )
                .await
                .is_err()
        );
        assert!(
            backend
                .authorize_reserved_usage(
                    &*DelegatedUse::for_test(&backend, "durable").await,
                    50_003,
                    Some(&lease)
                )
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn deployment_only_completed_responses_are_charged() {
        use crate::server::gate::{SessionForward, SessionSettlementPlan};
        use axum::{body::Body, response::Response};
        let signer: Arc<dyn TransactionSigner> = Arc::from(test_session_signer());
        let mut template = policy_template();
        template.session_config.operator = signer.pubkey().to_string();
        template = template.with_payment_channel_signer(signer);
        let backend = template
            .for_deployment_policy(test_policy_binding(
                1,
                &solana_pubkey::Pubkey::new_unique().to_string(),
                vec![],
            ))
            .unwrap();
        for (status, content_type, broken, expected_charge) in [
            (200, "application/json", false, 50_000),
            (500, "application/json", false, 0),
            // A redirect can follow a completed side effect.
            (302, "application/json", false, 50_000),
            (307, "application/json", false, 50_000),
            (308, "application/json", false, 50_000),
            (200, "text/event-stream", false, 0),
            (200, "application/json", true, 0),
        ] {
            let channel = solana_pubkey::Pubkey::new_unique().to_string();
            seed_deployment(&backend, &channel).await;
            let lease = backend
                .reserve_delegated_capacity(&channel, 50_000)
                .await
                .unwrap()
                .unwrap();
            let forward = SessionForward {
                handle: Arc::clone(&backend),
                channel_id: channel.clone(),
                committed_base_units: 0,
                settlement: Some(SessionSettlementPlan::Fixed { base_units: 50_000 }),
                available_base_units: 50_000,
                authorized_base_units: CAP,
                verified_payer: None,
                request_body_bytes: None,
                payment_policy: None,
                _reservation: Some(lease),
                delegated: Some(DelegatedUse::for_test(&backend, &channel).await),
            };
            let body = if broken {
                Body::from_stream(futures_util::stream::once(async {
                    Err::<bytes::Bytes, _>(std::io::Error::other("truncated upstream"))
                }))
            } else {
                Body::from("{}")
            };
            let response = Response::builder()
                .status(status)
                .header("content-type", content_type)
                .body(body)
                .unwrap();
            let _ = crate::server::payment::settle_axum_delegated_response(forward, response).await;
            let state = backend
                .operator_runtime
                .channel_store
                .get_channel(&channel)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(state.spent_amount, expected_charge);
            assert_eq!(state.cumulative, expected_charge);
        }
    }

    #[tokio::test]
    async fn deployment_exact_charge_and_expiry_close_are_serialized() {
        let signer: Arc<dyn TransactionSigner> = Arc::from(test_session_signer());
        let mut template = policy_template();
        template.session_config.operator = signer.pubkey().to_string();
        template = template.with_payment_channel_signer(signer);
        let backend = template
            .for_deployment_policy(test_policy_binding(
                1,
                &solana_pubkey::Pubkey::new_unique().to_string(),
                vec![],
            ))
            .unwrap();
        let channel = solana_pubkey::Pubkey::new_unique().to_string();
        seed_deployment(&backend, &channel).await;
        let lease = backend
            .reserve_delegated_capacity(&channel, 50_000)
            .await
            .unwrap()
            .unwrap();
        let accepted = backend
            .authorize_reserved_usage(
                &*DelegatedUse::for_test(&backend, &channel).await,
                50_000,
                Some(&lease),
            )
            .await
            .unwrap();
        assert_eq!(accepted.cumulative, 50_000);
        assert!(
            backend
                .authorize_reserved_usage(
                    &*DelegatedUse::for_test(&backend, &channel).await,
                    50_000,
                    Some(&lease)
                )
                .await
                .is_err()
        );
        let state = backend
            .operator_runtime
            .channel_store
            .get_channel(&channel)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.spent_amount, 50_000);
        assert_eq!(state.cumulative, 50_000);
        let id = lease.durable_id.clone().unwrap();
        backend
            .operator_runtime
            .channel_store
            .update_channel(
                &channel,
                Box::new(move |state| {
                    let mut state = state.unwrap();
                    state.lifecycle = Some(ChannelLifecycle {
                        owner: "test".into(),
                        close_after: 0,
                    });
                    assert!(
                        !pay_types::deployment_policy::claim_close(
                            &mut state,
                            "worker",
                            unix_millis(),
                            unix_millis() + 1000
                        )
                        .unwrap()
                    );
                    // Force expiry in the same authoritative record, not in a cache.
                    pay_types::deployment_policy::renew(&mut state, &id, 0, 1).unwrap();
                    assert!(
                        pay_types::deployment_policy::claim_close(
                            &mut state,
                            "worker",
                            unix_millis(),
                            unix_millis() + 1000
                        )
                        .unwrap()
                    );
                    Ok(state)
                }),
            )
            .await
            .unwrap();
        assert!(
            backend
                .authorize_reserved_usage(
                    &*DelegatedUse::for_test(&backend, &channel).await,
                    50_000,
                    Some(&lease)
                )
                .await
                .is_err()
        );
        assert!(
            backend
                .reserve_delegated_capacity(&channel, 50_000)
                .await
                .is_err()
        );
        let state = backend
            .operator_runtime
            .channel_store
            .get_channel(&channel)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.spent_amount, 50_000);
        assert_eq!(state.cumulative, 50_000);
    }

    #[tokio::test]
    async fn deployment_stale_lease_cannot_commit_or_release_replacement() {
        let template = policy_template();
        let backend = template
            .for_deployment_policy(test_policy_binding(
                1,
                &solana_pubkey::Pubkey::new_unique().to_string(),
                vec![],
            ))
            .unwrap();
        seed_deployment(&backend, "expiry").await;
        let lease = backend
            .reserve_delegated_capacity("expiry", 50_000)
            .await
            .unwrap()
            .unwrap();
        let id = lease.durable_id.clone().unwrap();
        let state = backend
            .operator_runtime
            .channel_store
            .update_channel(
                "expiry",
                Box::new(move |state| {
                    let mut state = state.unwrap();
                    pay_types::deployment_policy::release(&mut state, &id).unwrap();
                    pay_types::deployment_policy::reserve(
                        &mut state,
                        "replacement",
                        50_000,
                        unix_millis(),
                        unix_millis() + 300_000,
                    )
                    .unwrap();
                    Ok(state)
                }),
            )
            .await
            .unwrap();
        assert!(lease.require_active(50_000).await.is_err());
        assert!(
            backend
                .authorize_reserved_usage(
                    &*DelegatedUse::for_test(&backend, "expiry").await,
                    50_000,
                    Some(&lease)
                )
                .await
                .is_err()
        );
        drop(lease);
        tokio::task::yield_now().await;
        let state = backend
            .operator_runtime
            .channel_store
            .get_channel(&state.channel_id)
            .await
            .unwrap()
            .unwrap();
        pay_types::deployment_policy::require_reservation(
            &state,
            "replacement",
            50_000,
            unix_millis(),
        )
        .unwrap();
        assert_eq!(state.cumulative, 0);
        assert_eq!(state.spent_amount, 0);
    }

    #[tokio::test]
    async fn deployment_challenge_commits_exact_price_and_delegated_payout() {
        use pay_kit::mpp::server::session::Split;

        let template = policy_template();
        let infrastructure = solana_pubkey::Pubkey::new_unique();
        let tax = solana_pubkey::Pubkey::new_unique();
        let profit = solana_pubkey::Pubkey::new_unique();
        let backend = template
            .for_deployment_policy(test_policy_binding(
                1,
                &infrastructure.to_string(),
                vec![
                    Split {
                        recipient: tax,
                        bps: 3_000,
                    },
                    Split {
                        recipient: profit,
                        bps: 1_000,
                    },
                ],
            ))
            .unwrap();
        let challenge = backend.challenge(None).unwrap();
        let request: SessionRequest = challenge.request.decode().unwrap();
        assert_eq!(request.amount, "50000");
        assert_eq!(request.recipient, template.session_config.operator);
        let payouts = request.method_details.distribution_splits;
        assert_eq!(payouts.len(), 3);
        assert_eq!(payouts[0].recipient, tax.to_string());
        assert_eq!(payouts[0].share_bps, 3_000);
        assert_eq!(payouts[1].recipient, profit.to_string());
        assert_eq!(payouts[1].share_bps, 1_000);
        assert_eq!(payouts[2].recipient, infrastructure.to_string());
        assert_eq!(payouts[2].share_bps, 6_000);
        assert_eq!(
            payouts
                .iter()
                .map(|split| 50_000 * u64::from(split.share_bps) / 10_000)
                .collect::<Vec<_>>(),
            vec![15_000, 5_000, 30_000],
        );
        assert!(Arc::ptr_eq(
            &template.operator_runtime.reserved_capacity,
            &backend.operator_runtime.reserved_capacity,
        ));
        assert!(template.lifecycle.tx.same_channel(&backend.lifecycle.tx));
        assert!(!backend.reuse_from_chain);
    }

    #[tokio::test]
    async fn deployment_cache_is_bounded_and_challenge_scope_survives_eviction() {
        let template = policy_template();
        let seller = solana_pubkey::Pubkey::new_unique().to_string();
        let first = template
            .for_deployment_policy(test_policy_binding(1, &seller, vec![]))
            .unwrap();
        let challenge = first.challenge(None).unwrap();
        for version in 2..=140 {
            let other = template
                .for_deployment_policy(test_policy_binding(version, &seller, vec![]))
                .unwrap();
            assert!(!challenge.verify(&other.challenge_binding_secret));
            assert!(template.lifecycle.tx.same_channel(&other.lifecycle.tx));
        }
        assert_eq!(template.policy_backends.lock().unwrap().len(), 128);
        let restored = template
            .for_deployment_policy(test_policy_binding(1, &seller, vec![]))
            .unwrap();
        assert!(!Arc::ptr_eq(&first, &restored));
        assert!(challenge.verify(&restored.challenge_binding_secret));
        assert_eq!(first.channel_binding, restored.channel_binding);
        assert!(Arc::ptr_eq(
            &first.operator_runtime.reserved_capacity,
            &restored.operator_runtime.reserved_capacity,
        ));
    }

    #[test]
    fn usdtest_settlement_uses_token_2022() {
        use pay_kit::mpp::protocol::solana::programs;

        let session = SessionMpp::new(
            SessionConfig {
                currency: "USDtest".to_string(),
                network: "devnet".to_string(),
                token_program: None,
                ..test_session_config()
            },
            "test-secret",
        );
        assert_eq!(
            session.operator_runtime.token_program,
            programs::TOKEN_2022_PROGRAM
        );
        assert_eq!(
            payment_channel_treasury_owner(&session.operator_runtime.network)
                .unwrap()
                .to_string(),
            "4zTeC5mVqWLruDexgU2mV66p9t5vCA9JyiZqdGDUspap"
        );
    }

    #[test]
    fn payment_channel_treasury_owner_rejects_unknown_networks() {
        let mainnet = pay_kit::mpp::program::payment_channels::treasury_owner();
        for network in ["mainnet", "mainnet-beta", "localnet"] {
            assert_eq!(payment_channel_treasury_owner(network).unwrap(), mainnet);
        }
        for network in ["testnet", "devnet2", "", "solana:mainnet"] {
            assert!(
                payment_channel_treasury_owner(network).is_err(),
                "{network} must not fall back to the mainnet treasury"
            );
        }
    }

    #[test]
    fn session_currency_matches_its_advertised_mint() {
        let mut config = test_session_config();
        config.currency = "USDC".to_string();
        let session = SessionMpp::new(config, "test-secret");

        assert!(session.accepts_currency("USDC"));
        assert!(session.accepts_currency(pay_kit::mpp::mints::USDC_MAINNET));
        assert!(!session.accepts_currency(pay_kit::mpp::mints::USDG_MAINNET));
    }

    fn test_keypair() -> (ed25519_dalek::SigningKey, Box<dyn TransactionSigner>) {
        use ed25519_dalek::SigningKey;

        let sk = SigningKey::generate(&mut rand::thread_rng());
        let vk = sk.verifying_key();
        let mut kp = [0u8; 64];
        kp[..32].copy_from_slice(sk.as_bytes());
        kp[32..].copy_from_slice(vk.as_bytes());
        (sk, Box::new(MemorySigner::from_bytes(&kp).unwrap()))
    }

    fn test_session_signer() -> Box<dyn TransactionSigner> {
        test_keypair().1
    }

    #[tokio::test]
    async fn disabled_lifecycle_touch_bypasses_the_runloop() {
        let (tx, rx) = mpsc::unbounded_channel();
        drop(rx);
        let handle = SessionLifecycleHandle {
            tx,
            touches_enabled: Arc::new(AtomicBool::new(false)),
        };

        assert!(
            handle
                .touch("channel".to_string(), 1)
                .await
                .unwrap()
                .is_none()
        );
        handle.touch_unconfirmed("channel".to_string(), 1);
    }

    #[test]
    fn lifecycle_configuration_controls_the_touch_fast_path() {
        let session = test_session_mpp();
        assert!(!session.lifecycle.touches_enabled.load(Ordering::Acquire));

        session.start_lifecycle_runloop(Duration::from_secs(10));
        assert!(session.lifecycle.touches_enabled.load(Ordering::Acquire));

        session.start_lifecycle_runloop(Duration::ZERO);
        assert!(!session.lifecycle.touches_enabled.load(Ordering::Acquire));
    }

    #[test]
    fn session_backend_accepts_its_normalized_challenge_mint() {
        let mut config = test_session_config();
        config.currency = "USDC".to_string();
        let session =
            SessionMpp::new(config, "test-secret").with_blockhash_cache(test_blockhash_cache());
        let challenge = session.challenge(None).unwrap();
        let request: SessionRequest = challenge.request.decode().unwrap();

        assert_ne!(session.currency(), request.currency);
        assert!(session.accepts_currency(&request.currency));
    }

    /// Insert confirmed channel state directly — see [`test_channel_state`].
    #[allow(clippy::too_many_arguments)]
    async fn seed_channel(
        session: &SessionMpp,
        channel_id: &str,
        deposit: u64,
        authorized_signer: &str,
        voucher_signer: &str,
        opening_challenge_id: &str,
        payer: &str,
        authentication: Option<String>,
    ) {
        let state = test_channel_state(
            channel_id,
            deposit,
            authorized_signer,
            voucher_signer,
            opening_challenge_id,
            payer,
            authentication,
        );
        session
            .operator_runtime
            .channel_store
            .put_channel(channel_id, state)
            .await
            .unwrap();
        session.record_committed_watermark(channel_id.to_string(), 0);
    }

    #[test]
    fn with_realm_updates_challenge_realm() {
        let session = test_session_mpp().with_realm("Custom Realm");
        let challenge = session.challenge(None).unwrap();
        assert_eq!(challenge.realm, "Custom Realm");
    }

    #[test]
    fn challenge_without_blockhash_source_errors() {
        let session = SessionMpp::new(test_session_config(), "test-secret");
        let err = session.challenge(None).unwrap_err();
        assert!(
            err.to_string().contains("recentBlockhash"),
            "challenges must carry the open-transaction context: {err}"
        );
    }

    #[test]
    fn challenge_uses_cached_blockhash_and_recent_slot() {
        let session = test_session_mpp();
        let challenge = session.challenge(Some(77)).unwrap();
        let request: pay_kit::mpp::SessionRequest = challenge.request.decode().unwrap();

        assert_eq!(
            request.method_details.recent_blockhash.as_deref(),
            Some(TEST_BLOCKHASH)
        );
        assert_eq!(request.method_details.recent_slot, Some(TEST_SLOT));
        assert_eq!(request.amount, "77");
    }

    #[tokio::test]
    async fn process_rejects_non_session_intent() {
        let session = test_session_mpp();
        let challenge = PaymentChallenge::with_challenge_binding_secret(
            "test-secret",
            "test-realm",
            METHOD,
            "charge",
            Base64UrlJson::from_typed(&session.server.build_challenge_request().unwrap()).unwrap(),
        );
        let credential = PaymentCredential::new(
            challenge.to_echo(),
            serde_json::json!({ "action": "close" }),
        );
        let auth_header = format_authorization(&credential).unwrap();

        let err = session
            .process(&auth_header)
            .await
            .expect_err("non-session intent should error");
        assert!(
            err.to_string().contains("Expected 'session' intent"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn process_rejects_invalid_authorization_header() {
        let session = test_session_mpp();
        let err = session
            .process("Bearer definitely-not-mpp")
            .await
            .expect_err("invalid auth should error");
        assert!(
            err.to_string().contains("Invalid authorization header"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn process_rejects_forged_challenge_echo() {
        let session = test_session_mpp();
        // Same request bytes, but bound with a different secret: the echoed
        // challenge id no longer matches this server's HMAC.
        let forged = PaymentChallenge::with_challenge_binding_secret(
            "attacker-secret",
            DEFAULT_REALM,
            METHOD,
            INTENT,
            session.challenge(None).unwrap().request,
        );
        let credential =
            PaymentCredential::new(forged.to_echo(), serde_json::json!({ "action": "close" }));
        let auth_header = format_authorization(&credential).unwrap();

        let err = session
            .process(&auth_header)
            .await
            .expect_err("forged echo should error");
        assert!(err.to_string().contains("did not issue"), "got: {err}");
    }

    #[tokio::test]
    async fn verified_challenge_cache_compares_the_complete_echo() {
        let session = test_session_mpp();
        let challenge = session.challenge(None).unwrap();

        // Reach action decoding with a valid echo, which primes the cache.
        let valid = PaymentCredential::new(
            challenge.to_echo(),
            serde_json::json!({ "action": "mystery" }),
        );
        let _ = session.process_credential(valid).await.unwrap_err();

        // Reusing its valid id while altering any bound field must not hit the
        // cache or bypass the HMAC comparison.
        let mut altered_echo = challenge.to_echo();
        altered_echo.realm.push_str("-altered");
        let altered =
            PaymentCredential::new(altered_echo, serde_json::json!({ "action": "close" }));
        let err = session
            .process_credential(altered)
            .await
            .expect_err("altered cached echo should error");
        assert!(err.to_string().contains("did not issue"), "got: {err}");
    }

    #[test]
    fn verified_challenge_cache_is_bounded() {
        let session = test_session_mpp();
        let request = session.challenge(None).unwrap().request;
        let mut cache = VerifiedChallengeCache::default();
        let mut first = None;
        let mut last = None;

        for index in 0..=VERIFIED_CHALLENGE_CACHE_ENTRIES {
            let challenge = PaymentChallenge::with_challenge_binding_secret(
                "test-secret",
                format!("test-realm-{index}"),
                METHOD,
                INTENT,
                request.clone(),
            );
            let echo = challenge.to_echo();
            if index == 0 {
                first = Some(echo.clone());
            }
            if index == VERIFIED_CHALLENGE_CACHE_ENTRIES {
                last = Some(echo.clone());
            }
            cache.insert("test-secret", &echo, request.decode().unwrap());
        }

        assert_eq!(cache.entries.len(), VERIFIED_CHALLENGE_CACHE_ENTRIES);
        assert!(cache.get("test-secret", &first.unwrap()).is_none());
        assert!(cache.get("test-secret", &last.unwrap()).is_some());
    }

    #[tokio::test]
    async fn process_rejects_unknown_session_action_payload() {
        let session = test_session_mpp();
        let challenge = session.challenge(None).unwrap();
        let credential = PaymentCredential::new(
            challenge.to_echo(),
            serde_json::json!({ "action": "mystery" }),
        );
        let auth_header = format_authorization(&credential).unwrap();

        let err = session
            .process(&auth_header)
            .await
            .expect_err("unknown action should error");
        assert!(
            err.to_string()
                .contains("Unrecognized session action payload"),
            "got: {err}"
        );
    }

    fn signer_for(key: &ed25519_dalek::SigningKey) -> Box<dyn TransactionSigner> {
        let mut keypair = [0u8; 64];
        keypair[..32].copy_from_slice(key.as_bytes());
        keypair[32..].copy_from_slice(key.verifying_key().as_bytes());
        Box::new(MemorySigner::from_bytes(&keypair).unwrap())
    }

    /// A client channel seeded for `challenge`, plus a factory for fresh
    /// client handles that start signing from cumulative zero.
    async fn client_voucher_channel(
        session: &SessionMpp,
        challenge: &PaymentChallenge,
    ) -> (String, impl Fn() -> SessionHandle) {
        let channel = solana_pubkey::Pubkey::new_unique();
        let (voucher_key, signer) = test_keypair();
        seed_channel(
            session,
            &channel.to_string(),
            CAP,
            &signer.pubkey().to_string(),
            "client",
            &challenge.id,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            None,
        )
        .await;
        let challenge = challenge.clone();
        let handle = move || {
            SessionHandle::new(channel, signer_for(&voucher_key), challenge.clone())
                .with_voucher_key(voucher_key.clone())
        };
        (channel.to_string(), handle)
    }

    async fn stored_channel(session: &SessionMpp, channel_id: &str) -> ChannelState {
        session
            .operator_runtime
            .channel_store
            .get_channel(channel_id)
            .await
            .unwrap()
            .unwrap()
    }

    /// A JSON-RPC node whose v1 transaction feature gate is `activated`.
    async fn feature_gate_rpc(activated: bool) -> String {
        use axum::{Json, Router, routing::post};
        use base64::Engine as _;
        let app = Router::new().route(
            "/",
            post(move |Json(request): Json<serde_json::Value>| async move {
                assert_eq!(request["method"], "getAccountInfo");
                assert_eq!(
                    request["params"][0],
                    pay_kit::core::tx::TX_V1_FEATURE_GATE.to_string()
                );
                let value = activated.then(|| {
                    let mut data = vec![1u8];
                    data.extend_from_slice(&7u64.to_le_bytes());
                    serde_json::json!({
                        "data": [base64::engine::general_purpose::STANDARD.encode(&data), "base64"],
                        "executable": false,
                        "lamports": 1,
                        "owner": "Feature111111111111111111111111111111111111",
                        "rentEpoch": 0,
                        "space": data.len(),
                    })
                });
                Json(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": request["id"],
                    "result": {"context": {"slot": 1}, "value": value},
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    #[test]
    fn sessions_are_not_issued_with_undistributable_splits() {
        let session_with = |count: usize| {
            let mut config = test_session_config();
            config.splits = (0..count)
                .map(|_| pay_kit::mpp::server::session::Split {
                    recipient: solana_pubkey::Pubkey::new_unique(),
                    bps: 1,
                })
                .collect();
            SessionMpp::new(config, "test-secret").with_blockhash_cache(test_blockhash_cache())
        };
        session_with(MAX_DISTRIBUTION_RECIPIENTS)
            .challenge(None)
            .unwrap();
        let error = session_with(MAX_DISTRIBUTION_RECIPIENTS + 1)
            .challenge(None)
            .unwrap_err();
        assert!(error.to_string().contains("can be distributed"), "{error}");
    }

    #[test]
    fn reusable_use_requires_an_open_channel_on_chain() {
        use pay_kit::mpp::program::payment_channels::generated::generated::types::ChannelStatus;
        assert!(require_open_onchain(true, Some(ChannelStatus::Open as u8)).is_ok());
        for terminal in [
            ChannelStatus::Sealed,
            ChannelStatus::Closing,
            ChannelStatus::Distributed,
        ] {
            let error = require_open_onchain(true, Some(terminal as u8)).unwrap_err();
            // Payer proxies key cached-session eviction on this text.
            assert!(
                error.to_string().contains(terminal_errors::CLOSED_ONCHAIN),
                "{error}"
            );
        }
        // Gone from chain entirely: closed and reclaimed.
        assert!(require_open_onchain(true, None).is_err());
        assert!(require_open_onchain(false, None).is_ok());
    }

    /// The clearance for a channel whose deposit is fully settled: no refund
    /// is due, so its distribute is never deferred.
    fn fully_settled_clearance(params: &SealParams) -> DistributeClearance {
        use pay_kit::core::payment_channel::payer_refund::{
            RefundDeadline, SealedRefundTerms, payer_refund,
        };
        let terms = SealedRefundTerms {
            channel: params.channel_id,
            payer: params.payer.unwrap(),
            mint: params.mint.unwrap(),
            token_program: solana_pubkey::Pubkey::new_unique(),
            deposit: params.settled,
            settled: params.settled,
            payer_withdrawn_at: 0,
        };
        let deadline = RefundDeadline {
            sealed_at: 0,
            grace_period: 1,
        };
        payer_refund(&terms, None, deadline, 0).clearance().unwrap()
    }

    #[test]
    fn a_close_without_a_distribute_clearance_only_seals() {
        let pubkey = |byte: u8| solana_pubkey::Pubkey::new_from_array([byte; 32]);
        let operator = pubkey(0xAA);
        let params = SealParams {
            channel_id: pubkey(0x10),
            authorized_signer: Some(operator),
            payer: Some(pubkey(0x20)),
            rent_payer: Some(pubkey(0x20)),
            mint: Some(pubkey(0x21)),
            program_id: pay_kit::core::payment_channels::default_program_id(),
            channel_version: None,
            channel_hooks: None,
            settled: 1_000,
            voucher_signature: None,
            voucher_expires_at: None,
            recipient: operator,
            splits: Vec::new(),
            distribution_hash: [0; 32],
        };
        let close = |clearance: Option<&DistributeClearance>| {
            close_instructions(
                &params,
                &operator,
                Some(&[7; 64]),
                pubkey(0x20),
                &pubkey(0x22),
                &pubkey(0x23),
                clearance,
            )
            .unwrap()
        };
        let clearance = fully_settled_clearance(&params);
        let sealed_only = close(None);
        let distributed = close(Some(&clearance));
        assert_eq!(distributed.len(), sealed_only.len() + 1);
        assert_eq!(distributed[..sealed_only.len()], sealed_only[..]);
    }

    #[test]
    fn a_split_heavy_close_settles_only_on_version_one() {
        use pay_kit::core::tx::{TxVersion, build_unsigned_fitting};
        let pubkey = |byte: u8| solana_pubkey::Pubkey::new_from_array([byte; 32]);
        let operator = pubkey(0xAA);
        let params = SealParams {
            channel_id: pubkey(0x10),
            authorized_signer: Some(operator),
            payer: Some(pubkey(0x20)),
            rent_payer: Some(pubkey(0x20)),
            mint: Some(pubkey(0x21)),
            program_id: pay_kit::core::payment_channels::default_program_id(),
            channel_version: None,
            channel_hooks: None,
            settled: 1_000,
            voucher_signature: None,
            voucher_expires_at: None,
            recipient: operator,
            splits: (0..8u8)
                .map(|index| pay_kit::mpp::server::session::Split {
                    recipient: pubkey(0x40 + index),
                    bps: 1_250,
                })
                .collect(),
            distribution_hash: [0; 32],
        };
        let clearance = fully_settled_clearance(&params);
        let close = close_instructions(
            &params,
            &operator,
            Some(&[7; 64]),
            pubkey(0x20),
            &pubkey(0x22),
            &pubkey(0x23),
            Some(&clearance),
        )
        .unwrap();
        let blockhash = solana_hash::Hash::new_unique();
        // A V0-only cluster cannot carry it; the version the worker resolves
        // on a V1 cluster can.
        assert!(
            build_unsigned_fitting(&[TxVersion::V0], &operator, &close, blockhash, None).is_err()
        );
        let tx = build_unsigned_fitting(
            &[TxVersion::V0, TxVersion::V1],
            &operator,
            &close,
            blockhash,
            None,
        )
        .unwrap();
        assert!(matches!(
            tx.message,
            solana_message::VersionedMessage::V1(_)
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn settlement_uses_version_one_when_the_cluster_accepts_it() {
        use pay_kit::core::tx::TxVersion;
        let active = feature_gate_rpc(true).await;
        assert_eq!(settlement_tx_version(Some(active)).await, TxVersion::V1);
        let inactive = feature_gate_rpc(false).await;
        assert_eq!(settlement_tx_version(Some(inactive)).await, TxVersion::V0);
        assert_eq!(settlement_tx_version(None).await, TxVersion::V0);
    }

    #[tokio::test]
    async fn endpoint_secrets_keep_challenges_on_their_endpoint() {
        let root = "operator-root-secret";
        assert_eq!(
            endpoint_challenge_binding_secret(root, "e1"),
            endpoint_challenge_binding_secret(root, "e1")
        );
        assert_ne!(
            endpoint_challenge_binding_secret(root, "e1"),
            endpoint_challenge_binding_secret(root, "e2")
        );
        assert_ne!(endpoint_challenge_binding_secret(root, "e1"), root);
        let endpoint = |id: &str| {
            SessionMpp::new(
                test_session_config(),
                endpoint_challenge_binding_secret(root, id),
            )
            .with_realm("Same Title")
            .with_blockhash_cache(test_blockhash_cache())
        };
        let (target, clone) = (endpoint("e1"), endpoint("e2"));
        let credential = |session: &SessionMpp| {
            PaymentCredential::new(
                session.challenge(None).unwrap().to_echo(),
                serde_json::json!({ "action": "mystery" }),
            )
        };
        let error = target
            .process_credential(credential(&clone))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains(terminal_errors::CHALLENGE_ECHO_MISMATCH),
            "{error}"
        );
        // Its own challenge passes the echo check and reaches the payload.
        let error = target
            .process_credential(credential(&target))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("Unrecognized session action"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn shared_secret_challenges_stay_in_their_realm() {
        let backend = |realm: &str| {
            SessionMpp::new(test_session_config(), "shared-root-secret")
                .with_realm(realm)
                .with_blockhash_cache(test_blockhash_cache())
        };
        let (api_a, api_b) = (backend("API-A"), backend("API-B"));
        let credential = |challenge: PaymentChallenge| {
            PaymentCredential::new(
                challenge.to_echo(),
                serde_json::json!({ "action": "mystery" }),
            )
        };

        // A's challenge carries a valid HMAC under the shared secret, but
        // names another realm: B must treat it as foreign.
        let error = api_b
            .process_credential(credential(api_a.challenge(None).unwrap()))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains(terminal_errors::CHALLENGE_ECHO_MISMATCH),
            "{error}"
        );

        // A challenge bound under B's realm but another method is foreign too.
        let wrong_method = PaymentChallenge::with_challenge_binding_secret(
            "shared-root-secret",
            "API-B",
            "tempo",
            INTENT,
            api_b.challenge(None).unwrap().request,
        );
        let error = api_b
            .process_credential(credential(wrong_method))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains(terminal_errors::CHALLENGE_ECHO_MISMATCH),
            "{error}"
        );

        // B's own challenge passes the echo check and reaches the payload.
        let error = api_b
            .process_credential(credential(api_b.challenge(None).unwrap()))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("Unrecognized session action"),
            "{error}"
        );
    }

    #[test]
    fn close_names_the_rent_payer_recorded_at_open() {
        let operator = solana_pubkey::Pubkey::new_unique();
        let client_payer = solana_pubkey::Pubkey::new_unique();
        // A client-funded channel distributes rent back to the client.
        assert_eq!(
            close_rent_payer(Some(client_payer), Some(client_payer)).unwrap(),
            client_payer
        );
        assert_eq!(
            close_rent_payer(Some(client_payer), None).unwrap(),
            client_payer
        );
        assert_eq!(
            close_rent_payer(None, Some(client_payer)).unwrap(),
            client_payer
        );
        // Stored and on-chain state disagreeing, or neither known, is refused
        // rather than guessed from the operator signer.
        assert!(close_rent_payer(Some(operator), Some(client_payer)).is_err());
        assert!(close_rent_payer(None, None).is_err());
    }

    #[tokio::test]
    async fn idle_close_skips_a_channel_rearmed_after_the_scan() {
        let session = test_session_mpp();
        session.start_lifecycle_runloop(Duration::from_secs(3600));
        let challenge = session.challenge(None).unwrap();
        let (channel_id, handle) = client_voucher_channel(&session, &challenge).await;
        session.touch_channel(channel_id.clone()).await.unwrap();
        // Age the deadline so the channel is due, and take the scan's view.
        let store = &session.operator_runtime.channel_store;
        store
            .update_channel(
                &channel_id,
                Box::new(|state| {
                    let mut state = state.unwrap();
                    state.lifecycle.as_mut().unwrap().close_after = 0;
                    Ok(state)
                }),
            )
            .await
            .unwrap();
        let observed = stored_channel(&session, &channel_id).await.lifecycle;

        // A voucher lands between the scan and the close claim.
        let header = handle().voucher_header(25).await.unwrap();
        session.process(&header).await.unwrap();
        let error = session
            .operator_runtime
            .request_server_close(&channel_id, observed)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains(IDLE_CLOSE_LIFECYCLE_CHANGED),
            "{error}"
        );
        let state = stored_channel(&session, &channel_id).await;
        assert!(state.close_requested_at.is_none());
        // The request that paid is still served.
        session.touch_channel(channel_id.clone()).await.unwrap();

        // A channel still idle as scanned is claimed.
        let observed = stored_channel(&session, &channel_id).await.lifecycle;
        session
            .operator_runtime
            .request_server_close(&channel_id, observed)
            .await
            .unwrap();
        assert!(
            stored_channel(&session, &channel_id)
                .await
                .close_requested_at
                .is_some()
        );
    }

    #[tokio::test]
    async fn voucher_must_pay_the_challenged_request_amount() {
        // The static session amount is 25; this route was challenged at 100.
        let session = test_session_mpp();
        let challenge = session.challenge(Some(100)).unwrap();
        let (channel_id, handle) = client_voucher_channel(&session, &challenge).await;

        for under in [1, 25, 99] {
            let header = handle().voucher_header(under).await.unwrap();
            let error = session.process(&header).await.unwrap_err();
            assert!(
                matches!(error, Error::PaymentRejected(_)),
                "+{under} must not pay a 100 request: {error}"
            );
        }
        let state = stored_channel(&session, &channel_id).await;
        assert_eq!((state.cumulative, state.spent_amount), (0, 0));

        let header = handle().voucher_header(100).await.unwrap();
        let SessionOutcome::Voucher { cumulative, .. } = session.process(&header).await.unwrap()
        else {
            panic!("expected voucher outcome");
        };
        assert_eq!(cumulative, 100);
        let state = stored_channel(&session, &channel_id).await;
        assert_eq!((state.cumulative, state.spent_amount), (100, 100));
    }

    #[tokio::test]
    async fn voucher_rejects_a_zero_challenge_amount() {
        let session = test_session_mpp();
        let challenge = session.challenge(Some(0)).unwrap();
        let (channel_id, handle) = client_voucher_channel(&session, &challenge).await;

        let header = handle().voucher_header(25).await.unwrap();
        let error = session.process(&header).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("not a positive base-unit amount"),
            "{error}"
        );
        assert_eq!(stored_channel(&session, &channel_id).await.cumulative, 0);
    }

    #[tokio::test]
    async fn process_supports_voucher_and_close_on_open_channel() {
        let session = test_session_mpp();
        let challenge = session.challenge(None).unwrap();
        let channel = solana_pubkey::Pubkey::new_unique();
        let (voucher_key, signer) = test_keypair();
        let authorized_signer = signer.pubkey().to_string();
        let handle =
            SessionHandle::new(channel, signer, challenge.clone()).with_voucher_key(voucher_key);
        seed_channel(
            &session,
            &channel.to_string(),
            CAP,
            &authorized_signer,
            "client",
            &challenge.id,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            None,
        )
        .await;

        let voucher_header = handle.voucher_header(75).await.unwrap();
        let SessionOutcome::Voucher { cumulative, .. } =
            session.process(&voucher_header).await.unwrap()
        else {
            panic!("expected voucher outcome");
        };
        handle.record_voucher(&voucher_header).await.unwrap();
        assert_eq!(cumulative, 75);
        assert_eq!(session.committed_watermark(&channel.to_string()), Some(75));

        let close_header = handle.close_header(Some(25)).await.unwrap();
        let competing_lease = session
            .reserve_delegated_capacity(&channel.to_string(), 0)
            .await
            .unwrap()
            .expect("test should reserve the channel");
        let error = session.process(&close_header).await.unwrap_err();
        assert!(
            error.to_string().contains("busy with another request"),
            "client close must not race another channel owner: {error}"
        );
        drop(competing_lease);

        let SessionOutcome::Closed { params, signature } =
            session.process(&close_header).await.unwrap()
        else {
            panic!("expected close outcome");
        };
        assert_eq!(params.settled, 100);
        assert_eq!(signature, None);
        assert_eq!(session.committed_watermark(&channel.to_string()), Some(100));
    }

    #[tokio::test]
    async fn use_rejected_for_client_signed_sessions() {
        let session = test_session_mpp();
        let challenge = session.challenge(None).unwrap();
        let payer = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let channel = solana_pubkey::Pubkey::new_unique();
        let proof = SessionAuthentication::sign(challenge.id.clone(), &channel.to_string(), &payer)
            .unwrap();
        let handle = SessionHandle::new(channel, test_session_signer(), challenge)
            .with_authentication(proof);

        let err = session
            .process(&handle.use_header().await.unwrap())
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("only valid for operator-signed sessions"),
            "got: {err}"
        );
    }

    async fn operator_session_with_bound_channel() -> (
        SessionMpp,
        PaymentChallenge,
        solana_pubkey::Pubkey,
        SessionAuthentication,
        ed25519_dalek::SigningKey,
    ) {
        let mut config = test_session_config();
        config.voucher_signer = SessionVoucherSigner::Operator;
        let session =
            SessionMpp::new(config, "test-secret").with_blockhash_cache(test_blockhash_cache());
        let challenge = session.challenge(None).unwrap();
        let payer = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        let payer_address = bs58::encode(payer.verifying_key().as_bytes()).into_string();
        let channel = solana_pubkey::Pubkey::new_unique();
        let proof = SessionAuthentication::sign(challenge.id.clone(), &channel.to_string(), &payer)
            .unwrap();
        seed_channel(
            &session,
            &channel.to_string(),
            CAP,
            &session.session_config.operator.clone(),
            "operator",
            &challenge.id,
            &payer_address,
            Some(serde_json::to_string(&proof).unwrap()),
        )
        .await;
        (session, challenge, channel, proof, payer)
    }

    #[tokio::test]
    async fn signed_flat_request_rejects_insufficient_session_capacity_before_forwarding() {
        use crate::sell_inference::{SellInference, SellPricing};
        use crate::server::gate::{GateDecision, GateRequest, PaymentGate};

        #[derive(Clone)]
        struct State {
            apis: Vec<pay_types::metering::ApiSpec>,
            session: Arc<SessionMpp>,
        }
        impl crate::PaymentState for State {
            fn apis(&self) -> &[pay_types::metering::ApiSpec] {
                &self.apis
            }
            fn mpp(&self) -> Option<&pay_kit::mpp::server::Mpp> {
                None
            }
            fn session_mpp_handle(&self) -> Option<Arc<SessionMpp>> {
                Some(self.session.clone())
            }
        }

        let (session, challenge, channel, proof, _) = operator_session_with_bound_channel().await;
        let price_units = 750_000;
        let price_usd = price_units as f64 / 10_f64.powi(session.decimals() as i32);
        let sale = SellInference {
            endpoint_id: "flat-capacity".into(),
            recipient: session.session_config.recipient.clone(),
            network: "localnet".into(),
            currencies: vec!["USDC".into()],
            pricing: SellPricing::PerRequest { usd: price_usd },
            model: "test".into(),
            title: "test".into(),
            description: String::new(),
            upstream_url: "http://127.0.0.1:1".into(),
            session_cap_usd: 1.0,
            session_idle_close_secs: 600,
        };
        let path = sale.chat_path();
        let session = Arc::new(session);
        let state = State {
            apis: vec![sale.api_spec()],
            session: session.clone(),
        };
        let handle = SessionHandle::new(channel, test_session_signer(), challenge)
            .with_authentication(proof);
        let authorization = handle.use_header().await.unwrap();
        let request = GateRequest {
            method: &http::Method::POST,
            path: &path,
            host: None,
            accept: None,
            authorization: Some(&authorization),
            content_length: None,
            query: None,
            x402_payment: None,
        };
        let gate = PaymentGate::new(state);
        // A full request fits initially. Dropping the forward releases its lease.
        assert!(matches!(
            gate.evaluate(&request).await,
            GateDecision::Forward { .. }
        ));
        let store = &session.operator_runtime.channel_store;
        let mut saved = store
            .get_channel(&channel.to_string())
            .await
            .unwrap()
            .unwrap();
        saved.cumulative = price_units;
        store
            .update_channel(&channel.to_string(), Box::new(move |_| Ok(saved.clone())))
            .await
            .unwrap();
        let GateDecision::Respond(response) = gate.evaluate(&request).await else {
            panic!("flat request must not be forwarded with only 250,000 units left");
        };
        assert_eq!(response.status, http::StatusCode::PAYMENT_REQUIRED);
        assert!(String::from_utf8_lossy(&response.body).contains("session_cap_exhausted"));
        assert_eq!(
            store
                .get_channel(&channel.to_string())
                .await
                .unwrap()
                .unwrap()
                .cumulative,
            price_units
        );
    }

    #[tokio::test]
    async fn use_authenticates_the_proof_bound_at_open() {
        let (session, challenge, channel, proof, _payer) =
            operator_session_with_bound_channel().await;
        let handle = SessionHandle::new(channel, test_session_signer(), challenge)
            .with_authentication(proof);

        let SessionOutcome::Active {
            state, signature, ..
        } = session
            .process(&handle.use_header().await.unwrap())
            .await
            .unwrap()
        else {
            panic!("expected use to authenticate the channel");
        };
        assert_eq!(state.channel_id, channel.to_string());
        assert_eq!(signature, None);
    }

    #[tokio::test]
    async fn use_rejects_a_proof_for_another_challenge() {
        let (session, challenge, channel, _proof, payer) =
            operator_session_with_bound_channel().await;
        let forged =
            SessionAuthentication::sign("some-other-challenge", &channel.to_string(), &payer)
                .unwrap();
        let handle = SessionHandle::new(channel, test_session_signer(), challenge)
            .with_authentication(forged);

        let err = session
            .process(&handle.use_header().await.unwrap())
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("does not match the proof bound at open"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn use_names_a_record_that_predates_proof_binding() {
        // A record whose binding fields were stripped by a pre-binding
        // writer (or that predates proof binding) fails with its own error,
        // not the generic proof mismatch.
        let (session, challenge, _bound_channel, _proof, payer) =
            operator_session_with_bound_channel().await;
        let wiped = solana_pubkey::Pubkey::new_unique();
        let payer_address = bs58::encode(payer.verifying_key().as_bytes()).into_string();
        seed_channel(
            &session,
            &wiped.to_string(),
            CAP,
            &session.session_config.operator.clone(),
            "",
            "",
            &payer_address,
            None,
        )
        .await;
        let proof =
            SessionAuthentication::sign(challenge.id.clone(), &wiped.to_string(), &payer).unwrap();
        let handle =
            SessionHandle::new(wiped, test_session_signer(), challenge).with_authentication(proof);

        let err = session
            .process(&handle.use_header().await.unwrap())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("predates proof binding"),
            "got: {err}"
        );
    }

    #[tokio::test]
    async fn operator_close_uses_bound_proof() {
        let (session, challenge, channel, proof, _payer) =
            operator_session_with_bound_channel().await;
        let handle = SessionHandle::new(channel, test_session_signer(), challenge)
            .with_authentication(proof);

        let SessionOutcome::Closed { params, signature } = session
            .process(&handle.close_header(None).await.unwrap())
            .await
            .unwrap()
        else {
            panic!("expected close outcome");
        };
        assert_eq!(params.channel_id, channel);
        assert_eq!(signature, None);
    }

    #[tokio::test]
    async fn lifecycle_runloop_operator_closes_idle_channel() {
        let session = Arc::new(test_session_mpp());
        session.start_lifecycle_runloop(Duration::from_millis(10));
        let challenge = session.challenge(None).unwrap();
        let channel = solana_pubkey::Pubkey::new_unique();
        let (voucher_key, signer) = test_keypair();
        let authorized_signer = signer.pubkey().to_string();
        let handle =
            SessionHandle::new(channel, signer, challenge.clone()).with_voucher_key(voucher_key);
        seed_channel(
            &session,
            &channel.to_string(),
            CAP,
            &authorized_signer,
            "client",
            &challenge.id,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            None,
        )
        .await;
        session.touch_channel(channel.to_string()).await.unwrap();

        tokio::time::sleep(Duration::from_millis(60)).await;

        let voucher_header = handle.voucher_header(75).await.unwrap();
        let err = session.process(&voucher_header).await.unwrap_err();
        assert!(
            err.to_string().contains("close is pending"),
            "expected auto-close to reject later voucher, got: {err}"
        );
    }

    #[test]
    fn lifecycle_deadlines_round_up_to_batch_boundary() {
        assert_eq!(round_up_timestamp(120_000, 60_000), 120_000);
        assert_eq!(round_up_timestamp(120_001, 60_000), 180_000);
        assert_eq!(round_up_timestamp(u64::MAX - 10, 60_000), u64::MAX);
        assert_eq!(round_up_timestamp(123, 0), 123);
    }

    #[test]
    fn settlement_wakeup_does_not_run_close_reconciliation_early() {
        assert_eq!(
            next_lifecycle_wakeup(Some(Duration::from_secs(60)), Some(Duration::from_secs(5))),
            Some((Duration::from_secs(5), false))
        );
        assert_eq!(
            next_lifecycle_wakeup(Some(Duration::from_secs(5)), Some(Duration::from_secs(60))),
            Some((Duration::from_secs(5), true))
        );
        assert_eq!(
            next_lifecycle_wakeup(Some(Duration::from_secs(5)), Some(Duration::from_secs(5))),
            Some((Duration::from_secs(5), true))
        );
    }

    #[tokio::test]
    async fn settlement_only_claims_active_channels_without_enabling_hot_path_touches() {
        let session = Arc::new(test_session_mpp());
        session.start_lifecycle_runloop_with_settlement_and_batching(
            Duration::ZERO,
            Duration::from_millis(10),
            WatermarkSettlement::every(Duration::from_millis(10), MinSettleDelta::ANY),
            SessionLifecycleReconciliation::Embedded,
        );
        assert!(!session.lifecycle.touches_enabled.load(Ordering::Acquire));

        let challenge = session.challenge(None).unwrap();
        let channel = solana_pubkey::Pubkey::new_unique().to_string();
        seed_channel(
            &session,
            &channel,
            CAP,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            "client",
            &challenge.id,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            None,
        )
        .await;
        session.record_committed_watermark(channel.clone(), 75);

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let state = session
                    .operator_runtime
                    .channel_store
                    .get_channel(&channel)
                    .await
                    .unwrap()
                    .unwrap();
                if state.lifecycle.is_some() {
                    assert!(state.close_requested_at.is_none());
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("settlement boundary should claim the active channel");
    }

    #[tokio::test]
    async fn lease_cancellation_interrupts_in_flight_heartbeat() {
        let (cancel, cancellation) = watch::channel(false);
        let (started_tx, started_rx) = oneshot::channel();
        let heartbeat = tokio::spawn(run_while_lease_active(cancellation, async move {
            started_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        }));

        started_rx.await.unwrap();
        cancel.send(true).unwrap();

        assert!(
            tokio::time::timeout(Duration::from_millis(100), heartbeat)
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn queued_touch_is_discarded_after_lease_cancellation() {
        let session = Arc::new(test_session_mpp());
        session.start_lifecycle_runloop_with_settlement_and_batching(
            Duration::from_millis(30),
            Duration::from_millis(1),
            WatermarkSettlement::DISABLED,
            SessionLifecycleReconciliation::External,
        );
        let challenge = session.challenge(None).unwrap();
        let channel = solana_pubkey::Pubkey::new_unique().to_string();
        seed_channel(
            &session,
            &channel,
            CAP,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            "client",
            &challenge.id,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            None,
        )
        .await;

        session.touch_channel(channel.clone()).await.unwrap();
        let baseline = session
            .operator_runtime
            .channel_store
            .get_channel(&channel)
            .await
            .unwrap()
            .unwrap()
            .lifecycle
            .unwrap()
            .close_after;

        // The race from pay#416's review: a heartbeat `Touch` is dequeued
        // only after its lease has been released. Queue the command and flip
        // its cancellation before yielding to the runloop — exactly the state
        // `DelegatedCapacityLease::drop` leaves behind (cancel is signalled
        // before the heartbeat task is aborted). The far-future timestamp
        // makes any wrongly persisted deadline unmissable.
        let (cancel, cancellation) = watch::channel(false);
        let (response_tx, response_rx) = oneshot::channel();
        session.lifecycle.send(SessionLifecycleCommand::Touch {
            channel_id: channel.clone(),
            touched_at_ms: unix_millis() + 3_600_000,
            cancellation: Some(cancellation),
            response: response_tx,
        });
        cancel.send(true).unwrap();

        assert!(
            response_rx.await.is_err(),
            "a cancelled queued touch must be discarded, not persisted"
        );
        let after_discard = session
            .operator_runtime
            .channel_store
            .get_channel(&channel)
            .await
            .unwrap()
            .unwrap()
            .lifecycle
            .unwrap()
            .close_after;
        assert_eq!(
            after_discard, baseline,
            "a touch dequeued after lease release must not advance the idle deadline"
        );

        // The discard path must keep the runloop serving later commands.
        session.touch_channel(channel.clone()).await.unwrap();
    }

    #[tokio::test]
    async fn external_lifecycle_persists_deadline_without_closing_locally() {
        let session = Arc::new(test_session_mpp());
        session.start_lifecycle_runloop_with_settlement_and_batching(
            Duration::from_millis(10),
            Duration::from_millis(10),
            WatermarkSettlement::DISABLED,
            SessionLifecycleReconciliation::External,
        );
        let challenge = session.challenge(None).unwrap();
        let channel = solana_pubkey::Pubkey::new_unique().to_string();
        seed_channel(
            &session,
            &channel,
            CAP,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            "client",
            &challenge.id,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            None,
        )
        .await;
        session.touch_channel(channel.clone()).await.unwrap();

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let persisted = session
                    .operator_runtime
                    .channel_store
                    .get_channel(&channel)
                    .await
                    .unwrap()
                    .unwrap();
                if persisted.lifecycle.is_some() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("lifecycle touch should be persisted");

        tokio::time::sleep(Duration::from_millis(60)).await;

        let persisted = session
            .operator_runtime
            .channel_store
            .get_channel(&channel)
            .await
            .unwrap()
            .unwrap();
        assert!(persisted.lifecycle.is_some());
        assert!(
            persisted.close_requested_at.is_none(),
            "external mode must leave close ownership to the worker"
        );

        session
            .operator_runtime
            .channel_store
            .update_channel(
                &channel,
                Box::new(|state| {
                    let mut state = state.unwrap();
                    state.close_requested_at = Some(1);
                    Ok(state)
                }),
            )
            .await
            .unwrap();
        let error = session
            .touch_channel(channel)
            .await
            .expect_err("a worker-claimed close cannot be woken");
        assert!(error.to_string().contains("close is pending"));
    }

    #[tokio::test]
    async fn embedded_lifecycle_adopts_persisted_deadlines_after_restart() {
        let store: Arc<dyn ChannelStore> = Arc::new(MemoryChannelStore::new());
        let config = test_session_config();
        let first =
            SessionMpp::new_with_channel_store(config.clone(), "test-secret", Arc::clone(&store))
                .with_blockhash_cache(test_blockhash_cache());
        first.start_lifecycle_runloop_with_settlement_and_batching(
            Duration::from_secs(3600),
            Duration::from_secs(60),
            WatermarkSettlement::DISABLED,
            SessionLifecycleReconciliation::External,
        );
        let challenge = first.challenge(None).unwrap();
        let channel = solana_pubkey::Pubkey::new_unique().to_string();
        seed_channel(
            &first,
            &channel,
            CAP,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            "client",
            &challenge.id,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            None,
        )
        .await;
        first.touch_channel(channel.clone()).await.unwrap();

        let persisted = store.get_channel(&channel).await.unwrap().unwrap();
        let original = persisted.lifecycle.expect("deadline should be persisted");
        drop(first);

        let restarted =
            SessionMpp::new_with_channel_store(config, "test-secret", Arc::clone(&store));
        restarted.start_lifecycle_runloop_with_settlement_and_batching(
            Duration::from_secs(3600),
            Duration::from_secs(60),
            WatermarkSettlement::DISABLED,
            SessionLifecycleReconciliation::Embedded,
        );

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let persisted = store.get_channel(&channel).await.unwrap().unwrap();
                let lifecycle = persisted.lifecycle.unwrap();
                if lifecycle.owner != original.owner {
                    assert_eq!(lifecycle.close_after, original.close_after);
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("restarted embedded worker should adopt the persisted deadline");
    }

    #[tokio::test]
    async fn embedded_lifecycle_preserves_live_owner_then_reclaims_expired_lease() {
        let store: Arc<dyn ChannelStore> = Arc::new(MemoryChannelStore::new());
        let session = SessionMpp::new_with_channel_store(
            test_session_config(),
            "test-secret",
            Arc::clone(&store),
        )
        .with_blockhash_cache(test_blockhash_cache());
        session.start_lifecycle_runloop_with_settlement_and_batching(
            Duration::from_secs(3600),
            Duration::from_secs(60),
            WatermarkSettlement::DISABLED,
            SessionLifecycleReconciliation::External,
        );
        let challenge = session.challenge(None).unwrap();
        let channel = solana_pubkey::Pubkey::new_unique().to_string();
        seed_channel(
            &session,
            &channel,
            CAP,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            "client",
            &challenge.id,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            None,
        )
        .await;
        session.touch_channel(channel.clone()).await.unwrap();

        let live_owner = "other-live-gateway";
        let live_lease = format!(
            "{LIFECYCLE_OWNER_LEASE_PREFIX}{live_owner}:{}",
            unix_millis().saturating_add(60_000)
        );
        let original_deadline = store
            .update_channel(
                &channel,
                Box::new({
                    let live_lease = live_lease.clone();
                    move |state| {
                        let mut state = state.unwrap();
                        let lifecycle = state.lifecycle.as_mut().unwrap();
                        lifecycle.owner = live_lease;
                        Ok(state)
                    }
                }),
            )
            .await
            .unwrap()
            .lifecycle
            .unwrap()
            .close_after;

        let (_tx, rx) = mpsc::unbounded_channel();
        let contender = SessionLifecycleRunloop::new(session.operator_runtime.clone(), rx);
        contender.reconcile_persisted_ownership().await;

        let persisted = store
            .get_channel(&channel)
            .await
            .unwrap()
            .unwrap()
            .lifecycle
            .unwrap();
        assert_eq!(
            persisted.owner, live_lease,
            "a live gateway must retain lifecycle ownership"
        );
        assert_eq!(persisted.close_after, original_deadline);

        store
            .update_channel(
                &channel,
                Box::new(move |state| {
                    let mut state = state.unwrap();
                    state.lifecycle.as_mut().unwrap().owner =
                        format!("{LIFECYCLE_OWNER_LEASE_PREFIX}{live_owner}:0");
                    Ok(state)
                }),
            )
            .await
            .unwrap();
        contender.reconcile_persisted_ownership().await;

        let reclaimed = store
            .get_channel(&channel)
            .await
            .unwrap()
            .unwrap()
            .lifecycle
            .unwrap();
        let (reclaimed_owner, expires_at_ms) =
            parse_lifecycle_owner_lease(&reclaimed.owner).expect("owner should contain a lease");
        assert_eq!(reclaimed_owner, contender.owner);
        assert!(expires_at_ms > unix_millis());
        assert_eq!(
            reclaimed.close_after, original_deadline,
            "ownership transfer must preserve the existing close deadline"
        );
    }

    #[tokio::test]
    async fn delegated_capacity_lease_releases_on_drop() {
        let session = test_session_mpp();
        seed_channel(
            &session, "channel", CAP, "signer", "operator", "open", "payer", None,
        )
        .await;
        let first = session
            .reserve_delegated_capacity("channel", CAP)
            .await
            .unwrap()
            .expect("first reservation should succeed");
        assert!(
            session
                .reserve_delegated_capacity("channel", CAP)
                .await
                .unwrap()
                .is_none(),
            "a live lease must exclude concurrent reservations"
        );

        drop(first);

        assert!(
            session
                .reserve_delegated_capacity("channel", CAP)
                .await
                .unwrap()
                .is_some(),
            "dropping the lease must release capacity"
        );
    }

    #[tokio::test]
    async fn delegated_capacity_reservation_persists_idle_deadline_before_returning() {
        let session = Arc::new(test_session_mpp());
        let close_delay = Duration::from_secs(120);
        session.start_lifecycle_runloop_with_settlement_and_batching(
            close_delay,
            Duration::from_secs(60),
            WatermarkSettlement::DISABLED,
            SessionLifecycleReconciliation::External,
        );
        let challenge = session.challenge(None).unwrap();
        let channel = solana_pubkey::Pubkey::new_unique().to_string();
        seed_channel(
            &session,
            &channel,
            CAP,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            "client",
            &challenge.id,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            None,
        )
        .await;
        session
            .operator_runtime
            .channel_store
            .update_channel(
                &channel,
                Box::new(|state| {
                    let mut state = state.unwrap();
                    state.lifecycle = Some(ChannelLifecycle {
                        owner: "seed".to_string(),
                        close_after: 1,
                    });
                    Ok(state)
                }),
            )
            .await
            .unwrap();

        let touched_after = unix_millis();
        let _lease = session
            .reserve_delegated_capacity(&channel, CAP)
            .await
            .unwrap()
            .expect("request should reserve channel capacity");

        let persisted = session
            .operator_runtime
            .channel_store
            .get_channel(&channel)
            .await
            .unwrap()
            .unwrap();
        assert!(
            persisted.lifecycle.unwrap().close_after
                >= touched_after.saturating_add(duration_millis(close_delay)),
            "capacity reservation must persist the request-start deadline before forwarding"
        );
    }

    #[tokio::test]
    async fn touch_honors_negotiated_idle_timeout_shorter_than_close_delay() {
        let session = Arc::new(test_session_mpp());
        let close_delay = Duration::from_secs(120);
        let negotiated_idle_timeout_seconds = 5u32;
        session.start_lifecycle_runloop_with_settlement_and_batching(
            close_delay,
            Duration::from_secs(60),
            WatermarkSettlement::DISABLED,
            SessionLifecycleReconciliation::External,
        );
        let challenge = session.challenge(None).unwrap();
        let channel = solana_pubkey::Pubkey::new_unique().to_string();
        seed_channel(
            &session,
            &channel,
            CAP,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            "client",
            &challenge.id,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            None,
        )
        .await;
        session
            .operator_runtime
            .channel_store
            .update_channel(
                &channel,
                Box::new(move |state| {
                    let mut state = state.unwrap();
                    state.idle_timeout_seconds = Some(negotiated_idle_timeout_seconds);
                    Ok(state)
                }),
            )
            .await
            .unwrap();

        let touched_after = unix_millis();
        let _lease = session
            .reserve_delegated_capacity(&channel, CAP)
            .await
            .unwrap()
            .expect("request should reserve channel capacity");

        let persisted = session
            .operator_runtime
            .channel_store
            .get_channel(&channel)
            .await
            .unwrap()
            .unwrap();
        let close_after = persisted.lifecycle.unwrap().close_after;
        let negotiated_deadline_ms =
            u64::from(negotiated_idle_timeout_seconds).saturating_mul(1_000);
        assert!(
            close_after < touched_after.saturating_add(duration_millis(close_delay)),
            "touch must not fall back to the un-negotiated close_delay when the channel \
             selected a shorter idle_timeout_seconds"
        );
        assert!(
            close_after <= touched_after.saturating_add(negotiated_deadline_ms) + 60_000,
            "persisted deadline must be bounded by the negotiated idle timeout \
             (plus one close-batch-interval of rounding), got {close_after}"
        );
    }

    #[tokio::test]
    async fn delegated_capacity_lease_heartbeats_external_idle_deadline() {
        let session = Arc::new(test_session_mpp());
        session.start_lifecycle_runloop_with_settlement_and_batching(
            Duration::from_millis(30),
            Duration::from_millis(1),
            WatermarkSettlement::DISABLED,
            SessionLifecycleReconciliation::External,
        );
        let challenge = session.challenge(None).unwrap();
        let channel = solana_pubkey::Pubkey::new_unique().to_string();
        seed_channel(
            &session,
            &channel,
            CAP,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            "client",
            &challenge.id,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            None,
        )
        .await;
        let lease = session
            .reserve_delegated_capacity(&channel, CAP)
            .await
            .unwrap()
            .expect("request should reserve channel capacity");
        let initial_deadline = session
            .operator_runtime
            .channel_store
            .get_channel(&channel)
            .await
            .unwrap()
            .unwrap()
            .lifecycle
            .unwrap()
            .close_after;

        let heartbeat_deadline = tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                let deadline = session
                    .operator_runtime
                    .channel_store
                    .get_channel(&channel)
                    .await
                    .unwrap()
                    .unwrap()
                    .lifecycle
                    .unwrap()
                    .close_after;
                if deadline > initial_deadline {
                    break deadline;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("an in-flight request must renew the external worker's idle deadline");

        drop(lease);
        tokio::time::sleep(Duration::from_millis(25)).await;
        let released_deadline = session
            .operator_runtime
            .channel_store
            .get_channel(&channel)
            .await
            .unwrap()
            .unwrap()
            .lifecycle
            .unwrap()
            .close_after;
        assert_eq!(
            released_deadline, heartbeat_deadline,
            "dropping the request lease must stop lifecycle heartbeats"
        );
    }

    #[tokio::test]
    async fn delegated_capacity_lease_defers_idle_close() {
        let session = Arc::new(test_session_mpp());
        session.start_lifecycle_runloop(Duration::from_millis(10));
        let challenge = session.challenge(None).unwrap();
        let channel = solana_pubkey::Pubkey::new_unique();
        let (voucher_key, signer) = test_keypair();
        let authorized_signer = signer.pubkey().to_string();
        let handle =
            SessionHandle::new(channel, signer, challenge.clone()).with_voucher_key(voucher_key);
        seed_channel(
            &session,
            &channel.to_string(),
            CAP,
            &authorized_signer,
            "client",
            &challenge.id,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            None,
        )
        .await;
        // The kit re-arms `lifecycle.close_after` from the channel's
        // negotiated `idle_timeout_seconds` on every accepted session action.
        // Production derives that negotiation from `close_delay_ms` with a
        // one-second floor; mirror the same relationship here so the kit's
        // re-arm and this test's 10ms runloop clock stay on one schedule.
        session
            .operator_runtime
            .channel_store
            .update_channel(
                &channel.to_string(),
                Box::new(|state| {
                    let mut state = state.unwrap();
                    state.idle_timeout_seconds = Some(1);
                    Ok(state)
                }),
            )
            .await
            .unwrap();
        let lease = session
            .reserve_delegated_capacity(&channel.to_string(), CAP)
            .await
            .unwrap()
            .expect("request should reserve channel capacity");

        tokio::time::sleep(Duration::from_millis(60)).await;

        let voucher_header = handle.voucher_header(75).await.unwrap();
        assert!(
            session.process(&voucher_header).await.is_ok(),
            "idle-close must not start while a request owns the lease"
        );
        handle.record_voucher(&voucher_header).await.unwrap();

        drop(lease);
        // Wait out the kit's one-second re-arm window plus a margin so the
        // embedded runloop observes the lapsed deadline and closes.
        tokio::time::sleep(Duration::from_millis(1_300)).await;

        let voucher_header = handle.voucher_header(75).await.unwrap();
        let error = session.process(&voucher_header).await.unwrap_err();
        assert!(
            error.to_string().contains("close is pending"),
            "expected idle-close after lease release, got: {error}"
        );
    }

    #[tokio::test]
    async fn delegated_usage_signs_and_persists_cumulative_voucher() {
        let signer: Arc<dyn TransactionSigner> = Arc::from(test_session_signer());
        let operator = signer.pubkey();
        let mut config = test_session_config();
        config.operator = operator.to_string();
        config.voucher_signer = SessionVoucherSigner::Operator;
        let session = SessionMpp::new(config, "test-secret")
            .with_blockhash_cache(test_blockhash_cache())
            .with_payment_channel_signer(Arc::clone(&signer));
        let challenge = session.challenge(None).unwrap();
        let channel = solana_pubkey::Pubkey::new_unique().to_string();
        seed_channel(
            &session,
            &channel,
            CAP,
            &operator.to_string(),
            "operator",
            &challenge.id,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            None,
        )
        .await;

        let delegated = DelegatedUse::for_test(&session, &channel).await;
        let first = tokio::time::timeout(
            Duration::from_secs(2),
            session.authorize_delegated_usage(&delegated, 75),
        )
        .await
        .expect("first delegated voucher timed out")
        .unwrap();
        assert_eq!(first.cumulative, 75);
        assert_eq!(first.idle_timeout_seconds, 300);
        session.committed_watermarks.clear();
        assert_eq!(
            tokio::time::timeout(
                Duration::from_secs(2),
                session.authorize_delegated_usage(&delegated, 25),
            )
            .await
            .expect("second delegated voucher timed out")
            .unwrap()
            .cumulative,
            100
        );

        // Server-initiated close (idle path) seals at the accepted watermark.
        session
            .operator_runtime
            .request_server_close(&channel, None)
            .await
            .unwrap();
        let params = session.server.seal_params(&channel).await.unwrap();
        assert_eq!(params.settled, 100);
        assert_eq!(session.committed_watermark(&channel), Some(100));
    }

    /// PayKit keeps only the latest requests' charge records. A stream whose
    /// record another replica's requests evicted must not be charged its
    /// whole running total again when it resumes.
    #[tokio::test]
    async fn a_delegated_request_whose_record_was_evicted_is_not_charged_again() {
        use pay_kit::mpp::server::session::MAX_PROCESSED_USES;

        let signer: Arc<dyn TransactionSigner> = Arc::from(test_session_signer());
        let operator = signer.pubkey();
        let mut config = test_session_config();
        config.operator = operator.to_string();
        config.voucher_signer = SessionVoucherSigner::Operator;
        let session = SessionMpp::new(config, "test-secret")
            .with_blockhash_cache(test_blockhash_cache())
            .with_payment_channel_signer(Arc::clone(&signer));
        let challenge = session.challenge(None).unwrap();
        let channel = solana_pubkey::Pubkey::new_unique().to_string();
        seed_channel(
            &session,
            &channel,
            CAP,
            &operator.to_string(),
            "operator",
            &challenge.id,
            &solana_pubkey::Pubkey::new_unique().to_string(),
            None,
        )
        .await;

        let stream = DelegatedUse::for_test(&session, &channel).await;
        let streamed = session.authorize_delegated_usage(&stream, 100).await;
        assert_eq!(streamed.unwrap().cumulative, 100);
        // Positive control: while the record is kept the stream resumes.
        let resumed = session.authorize_delegated_usage(&stream, 1).await;
        assert_eq!(resumed.unwrap().cumulative, 101);

        for _ in 0..MAX_PROCESSED_USES {
            let other = DelegatedUse::for_test(&session, &channel).await;
            session.authorize_delegated_usage(&other, 1).await.unwrap();
        }
        let watermark = 101 + MAX_PROCESSED_USES as u64;
        assert_eq!(
            stored_channel(&session, &channel).await.cumulative,
            watermark
        );

        let error = session
            .authorize_delegated_usage(&stream, 50)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("charge record was evicted"),
            "got: {error}"
        );
        assert_eq!(
            stored_channel(&session, &channel).await.cumulative,
            watermark,
            "nothing is charged once the record is gone"
        );
    }

    #[tokio::test]
    async fn challenge_header_formats_session_challenge() {
        let header = test_session_mpp().challenge_header(None).unwrap();
        let challenge = pay_kit::mpp::parse_www_authenticate(&header).unwrap();
        assert_eq!(challenge.intent.as_str(), INTENT);
        assert_eq!(challenge.method.as_str(), METHOD);
    }

    #[tokio::test]
    async fn finalize_params_returns_error_for_unknown_channel() {
        let err = test_session_mpp()
            .finalize_params("missing-channel")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Failed to get seal params"));
    }

    /// A close sealed a channel whose payer refund account could not take the
    /// refund. The lifecycle keeps the record and retries the payout, which
    /// lands once the payer repairs the account; until then nothing is sent.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_deferred_payout_is_distributed_once_the_refund_account_is_repaired() {
        deferred_payout_retry(Duration::from_millis(10)).await;
    }

    /// Automatic close disabled: a client close can still defer the payout,
    /// and nothing but the lifecycle retries it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_deferred_payout_is_retried_with_automatic_close_disabled() {
        deferred_payout_retry(Duration::ZERO).await;
    }

    async fn deferred_payout_retry(close_delay: Duration) {
        use axum::{Json, Router, routing::post};
        use base64::Engine as _;
        use pay_kit::mpp::program::payment_channels::generated::generated::{
            accounts::Channel, types::SettlementWatermarks,
        };
        use std::sync::atomic::{AtomicBool, AtomicUsize};

        let signer: Arc<dyn TransactionSigner> = Arc::from(test_session_signer());
        let operator = signer.pubkey();
        let payer = solana_pubkey::Pubkey::new_unique();
        let mint = solana_pubkey::Pubkey::new_unique();
        let token_program =
            solana_pubkey::Pubkey::from_str("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA").unwrap();
        let program = pay_kit::core::payment_channels::default_program_id();
        let channel = solana_pubkey::Pubkey::new_unique();
        let refund_account = pay_kit::core::payment_channels::find_associated_token_address(
            &payer,
            &mint,
            &token_program,
        )
        .0;
        let sealed = borsh::to_vec(&Channel {
            discriminator: 1,
            version: 1,
            bump: 255,
            status: ChannelStatus::Sealed as u8,
            salt: 7,
            deposit: CAP,
            settlement: SettlementWatermarks {
                settled: 0,
                payout_watermark: 0,
            },
            closure_started_at: 0,
            payer_withdrawn_at: 0,
            grace_period: 900,
            distribution_hash: pay_kit::mpp::program::payment_channels::distribution_hash(&[]),
            payer: pay_kit::core::payment_channels::to_address(&payer),
            payee: pay_kit::core::payment_channels::to_address(&operator),
            authorized_signer: pay_kit::core::payment_channels::to_address(&operator),
            mint: pay_kit::core::payment_channels::to_address(&mint),
            rent_payer: pay_kit::core::payment_channels::to_address(&payer),
            open_slot: 42,
        })
        .unwrap();
        let mut token_account = vec![0u8; 165];
        token_account[..32].copy_from_slice(mint.as_ref());
        token_account[32..64].copy_from_slice(payer.as_ref());
        token_account[108] = 1;

        let blockhash = solana_hash::Hash::new_unique().to_string();
        let repaired = Arc::new(AtomicBool::new(false));
        let sent = Arc::new(AtomicUsize::new(0));
        let (rpc_repaired, rpc_sent) = (Arc::clone(&repaired), Arc::clone(&sent));
        let app = Router::new().route(
            "/",
            post(move |Json(call): Json<serde_json::Value>| {
                let (repaired, sent) = (Arc::clone(&rpc_repaired), Arc::clone(&rpc_sent));
                let (sealed, token_account) = (sealed.clone(), token_account.clone());
                let blockhash = blockhash.clone();
                async move {
                    let encode =
                        |data: &[u8]| base64::engine::general_purpose::STANDARD.encode(data);
                    let account = |owner: &solana_pubkey::Pubkey, data: &[u8]| {
                        serde_json::json!({
                            "data": [encode(data), "base64"], "executable": false,
                            "lamports": 1_000_000u64, "owner": owner.to_string(),
                            "rentEpoch": 0, "space": data.len()
                        })
                    };
                    let result = match call["method"].as_str().unwrap_or_default() {
                        "getMultipleAccounts" => {
                            let value = call["params"][0]
                                .as_array()
                                .unwrap()
                                .iter()
                                .map(|address| match address.as_str().unwrap() {
                                    a if a == channel.to_string() => account(&program, &sealed),
                                    a if a == refund_account.to_string()
                                        && repaired.load(Ordering::SeqCst) =>
                                    {
                                        account(&token_program, &token_account)
                                    }
                                    _ => serde_json::Value::Null,
                                })
                                .collect::<Vec<_>>();
                            serde_json::json!({"context": {"slot": 50}, "value": value})
                        }
                        "getLatestBlockhash" => serde_json::json!({
                            "context": {"slot": 50},
                            "value": {"blockhash": blockhash, "lastValidBlockHeight": 1_000}
                        }),
                        // Past the open-slot window, so the payout may distribute.
                        "getSlot" => serde_json::json!(2_000),
                        "getBlockHeight" => serde_json::json!(50),
                        "sendTransaction" => {
                            sent.fetch_add(1, Ordering::SeqCst);
                            serde_json::json!(
                                pay_kit::mpp::program::payment_channels::decode_transaction(
                                    call["params"][0].as_str().unwrap()
                                )
                                .unwrap()
                                .signatures[0]
                                    .to_string()
                            )
                        }
                        "getSignatureStatuses" => serde_json::json!({
                            "context": {"slot": 50},
                            "value": [{
                                "slot": 50, "confirmations": null, "err": null,
                                "confirmationStatus": "finalized", "status": {"Ok": null}
                            }]
                        }),
                        _ => {
                            return Json(serde_json::json!({
                                "jsonrpc": "2.0", "id": call["id"],
                                "error": {"code": -32601, "message": "not served"}
                            }));
                        }
                    };
                    Json(serde_json::json!({"jsonrpc": "2.0", "id": call["id"], "result": result}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rpc_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut config = test_session_config();
        config.operator = operator.to_string();
        config.recipient = operator.to_string();
        config.currency = mint.to_string();
        config.token_program = Some(token_program);
        config.voucher_signer = SessionVoucherSigner::Operator;
        config.rpc_url = Some(rpc_url);
        let session = Arc::new(
            SessionMpp::new(config, "test-secret")
                .with_blockhash_cache(test_blockhash_cache())
                .with_payment_channel_signer(Arc::clone(&signer)),
        );
        session.start_lifecycle_runloop_with_settlement_and_batching(
            close_delay,
            Duration::from_millis(10),
            WatermarkSettlement::DISABLED,
            SessionLifecycleReconciliation::Embedded,
        );
        let challenge = session.challenge(None).unwrap();
        let channel_id = channel.to_string();
        seed_channel(
            &session,
            &channel_id,
            CAP,
            &operator.to_string(),
            "operator",
            &challenge.id,
            &payer.to_string(),
            None,
        )
        .await;
        // With automatic close the embedded lifecycle owns the channel;
        // without it the touch is a no-op and the record has no lifecycle.
        session.touch_channel(channel_id.clone()).await.unwrap();
        assert_eq!(
            stored_channel(&session, &channel_id)
                .await
                .lifecycle
                .is_some(),
            !close_delay.is_zero()
        );
        let runtime = &session.operator_runtime;
        runtime
            .request_server_close(&channel_id, None)
            .await
            .unwrap();
        let deferred = CloseSettlement {
            signature: "seal".to_string(),
            distributed: false,
        };
        runtime.finish_close(&channel_id, &deferred).await.unwrap();
        let stored = stored_channel(&session, &channel_id).await;
        assert!(
            !stored.sealed,
            "a deferred payout keeps the record for the lifecycle"
        );
        assert!(distribution_deferred_at(&stored).is_some());

        // The refund account is still missing: lifecycle passes send nothing.
        assert!(!runtime.distribute_deferred(&channel_id).await.unwrap());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(sent.load(Ordering::SeqCst), 0);
        assert!(!stored_channel(&session, &channel_id).await.sealed);

        // Repaired: the lifecycle's next pass distributes and finishes it.
        repaired.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !stored_channel(&session, &channel_id).await.sealed {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the lifecycle distributes the deferred payout");
        assert_eq!(sent.load(Ordering::SeqCst), 1);
    }

    /// The operator pays every watermark settle. An advance below the
    /// configured minimum waits; one that reaches it lands.
    #[tokio::test(flavor = "multi_thread")]
    async fn watermark_advances_below_the_minimum_are_not_settled() {
        use axum::{Json, Router, routing::post};
        use base64::Engine as _;
        use pay_kit::mpp::program::payment_channels::generated::generated::{
            accounts::Channel, types::SettlementWatermarks,
        };
        use std::sync::atomic::AtomicUsize;

        let signer: Arc<dyn TransactionSigner> = Arc::from(test_session_signer());
        let operator = signer.pubkey();
        let payer = solana_pubkey::Pubkey::new_unique();
        let program = pay_kit::core::payment_channels::default_program_id();
        let channel = solana_pubkey::Pubkey::new_unique();
        let open = borsh::to_vec(&Channel {
            discriminator: 1,
            version: 1,
            bump: 255,
            status: ChannelStatus::Open as u8,
            salt: 7,
            deposit: CAP,
            settlement: SettlementWatermarks {
                settled: 0,
                payout_watermark: 0,
            },
            closure_started_at: 0,
            payer_withdrawn_at: 0,
            grace_period: 900,
            distribution_hash: pay_kit::mpp::program::payment_channels::distribution_hash(&[]),
            payer: pay_kit::core::payment_channels::to_address(&payer),
            payee: pay_kit::core::payment_channels::to_address(&operator),
            authorized_signer: pay_kit::core::payment_channels::to_address(&operator),
            mint: pay_kit::core::payment_channels::to_address(&operator),
            rent_payer: pay_kit::core::payment_channels::to_address(&operator),
            open_slot: 42,
        })
        .unwrap();
        let blockhash = solana_hash::Hash::new_unique().to_string();
        let sent = Arc::new(AtomicUsize::new(0));
        let rpc_sent = Arc::clone(&sent);
        let app = Router::new().route(
            "/",
            post(move |Json(call): Json<serde_json::Value>| {
                let (open, blockhash, sent) = (open.clone(), blockhash.clone(), rpc_sent.clone());
                async move {
                    let result = match call["method"].as_str().unwrap_or_default() {
                        "getMultipleAccounts" => serde_json::json!({
                            "context": {"slot": 50},
                            "value": [{
                                "data": [
                                    base64::engine::general_purpose::STANDARD.encode(&open),
                                    "base64"
                                ],
                                "executable": false, "lamports": 1_000_000u64,
                                "owner": program.to_string(), "rentEpoch": 0,
                                "space": open.len()
                            }]
                        }),
                        "getLatestBlockhash" => serde_json::json!({
                            "context": {"slot": 50},
                            "value": {"blockhash": blockhash, "lastValidBlockHeight": 1_000}
                        }),
                        "getSlot" | "getBlockHeight" => serde_json::json!(50),
                        "sendTransaction" => {
                            sent.fetch_add(1, Ordering::SeqCst);
                            serde_json::json!(
                                pay_kit::mpp::program::payment_channels::decode_transaction(
                                    call["params"][0].as_str().unwrap()
                                )
                                .unwrap()
                                .signatures[0]
                                    .to_string()
                            )
                        }
                        _ => {
                            return Json(serde_json::json!({
                                "jsonrpc": "2.0", "id": call["id"],
                                "error": {"code": -32601, "message": "not served"}
                            }));
                        }
                    };
                    Json(serde_json::json!({"jsonrpc": "2.0", "id": call["id"], "result": result}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let rpc_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut config = test_session_config();
        config.operator = operator.to_string();
        config.recipient = operator.to_string();
        config.voucher_signer = SessionVoucherSigner::Operator;
        config.rpc_url = Some(rpc_url);
        let session = Arc::new(
            SessionMpp::new(config, "test-secret")
                .with_blockhash_cache(test_blockhash_cache())
                .with_payment_channel_signer(Arc::clone(&signer)),
        );
        session.start_lifecycle_runloop_with_settlement_and_batching(
            Duration::ZERO,
            Duration::from_millis(10),
            WatermarkSettlement::every(
                Duration::from_millis(10),
                MinSettleDelta::new(std::num::NonZeroU64::new(100).unwrap()),
            ),
            SessionLifecycleReconciliation::Embedded,
        );
        let challenge = session.challenge(None).unwrap();
        let channel_id = channel.to_string();
        seed_channel(
            &session,
            &channel_id,
            CAP,
            &operator.to_string(),
            "operator",
            &challenge.id,
            &payer.to_string(),
            None,
        )
        .await;
        let delegated = DelegatedUse::for_test(&session, &channel_id).await;

        // Dust: settlement cycles and the worker's batching linger pass,
        // nothing is broadcast.
        let dust = session.authorize_delegated_usage(&delegated, 99).await;
        assert_eq!(dust.unwrap().cumulative, 99);
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert_eq!(sent.load(Ordering::SeqCst), 0, "a dust advance was settled");

        // Positive control: reaching the minimum settles.
        let due = session.authorize_delegated_usage(&delegated, 1).await;
        assert_eq!(due.unwrap().cumulative, 100);
        tokio::time::timeout(Duration::from_secs(5), async {
            while sent.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a watermark at the minimum is settled");
    }

    #[test]
    fn min_settle_delta_counts_only_the_unsettled_amount() {
        let min = MinSettleDelta::new(std::num::NonZeroU64::new(100).unwrap());
        assert!(!min.covers(0, 99));
        assert!(min.covers(0, 100));
        assert!(!min.covers(500, 599));
        assert!(min.covers(500, 600));
        assert!(!min.covers(600, 500));
        assert!(MinSettleDelta::ANY.covers(0, 1));
        assert!(!MinSettleDelta::ANY.covers(1, 1));
        assert_eq!(
            WatermarkSettlement::every(Duration::ZERO, MinSettleDelta::ANY),
            WatermarkSettlement::DISABLED
        );
    }

    type MockAccount = (solana_pubkey::Pubkey, Vec<u8>);

    /// A JSON-RPC node serving payment-channel accounts at a settable slot,
    /// recording every transaction sent.
    struct ChannelRpc {
        url: String,
        slot: Arc<std::sync::atomic::AtomicU64>,
        /// Address → (owner, data).
        accounts: Arc<Mutex<HashMap<String, MockAccount>>>,
        sent: Arc<Mutex<Vec<solana_transaction::versioned::VersionedTransaction>>>,
    }

    impl ChannelRpc {
        async fn start() -> Self {
            use axum::{Json, Router, routing::post};
            use base64::Engine as _;

            let rpc = ChannelRpc {
                url: String::new(),
                slot: Arc::new(std::sync::atomic::AtomicU64::new(50)),
                accounts: Arc::default(),
                sent: Arc::default(),
            };
            let (slot, accounts, sent) = (
                Arc::clone(&rpc.slot),
                Arc::clone(&rpc.accounts),
                Arc::clone(&rpc.sent),
            );
            let blockhash = solana_hash::Hash::new_unique().to_string();
            let app = Router::new().route(
                "/",
                post(move |Json(call): Json<serde_json::Value>| {
                    let (slot, accounts, sent) =
                        (slot.clone(), accounts.clone(), sent.clone());
                    let blockhash = blockhash.clone();
                    async move {
                        let slot = slot.load(Ordering::SeqCst);
                        let result = match call["method"].as_str().unwrap_or_default() {
                            "getMultipleAccounts" => {
                                let accounts = accounts.lock().unwrap();
                                let value = call["params"][0]
                                    .as_array()
                                    .unwrap()
                                    .iter()
                                    .map(|address| match accounts.get(address.as_str().unwrap()) {
                                        Some((owner, data)) => serde_json::json!({
                                            "data": [
                                                base64::engine::general_purpose::STANDARD
                                                    .encode(data),
                                                "base64"
                                            ],
                                            "executable": false, "lamports": 1_000_000u64,
                                            "owner": owner.to_string(), "rentEpoch": 0,
                                            "space": data.len()
                                        }),
                                        None => serde_json::Value::Null,
                                    })
                                    .collect::<Vec<_>>();
                                Some(serde_json::json!({"context": {"slot": slot}, "value": value}))
                            }
                            "getLatestBlockhash" => Some(serde_json::json!({
                                "context": {"slot": slot},
                                "value": {"blockhash": blockhash, "lastValidBlockHeight": 1_000}
                            })),
                            "getSlot" => Some(serde_json::json!(slot)),
                            "getBlockHeight" => Some(serde_json::json!(50)),
                            "sendTransaction" => {
                                let tx = pay_kit::mpp::program::payment_channels::decode_transaction(
                                    call["params"][0].as_str().unwrap(),
                                )
                                .unwrap();
                                let signature = tx.signatures[0].to_string();
                                sent.lock().unwrap().push(tx);
                                Some(serde_json::json!(signature))
                            }
                            "getSignatureStatuses" => Some(serde_json::json!({
                                "context": {"slot": slot},
                                "value": [{
                                    "slot": slot, "confirmations": null, "err": null,
                                    "confirmationStatus": "finalized", "status": {"Ok": null}
                                }]
                            })),
                            _ => None,
                        };
                        Json(match result {
                            Some(result) => {
                                serde_json::json!({"jsonrpc": "2.0", "id": call["id"], "result": result})
                            }
                            None => serde_json::json!({
                                "jsonrpc": "2.0", "id": call["id"],
                                "error": {"code": -32601, "message": "not served"}
                            }),
                        })
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            ChannelRpc { url, ..rpc }
        }

        fn put(
            &self,
            address: &solana_pubkey::Pubkey,
            owner: &solana_pubkey::Pubkey,
            data: Vec<u8>,
        ) {
            self.accounts
                .lock()
                .unwrap()
                .insert(address.to_string(), (*owner, data));
        }

        /// Move the cluster to `slot`, past the pipeline's slot cache.
        async fn set_slot(&self, slot: u64) {
            self.slot.store(slot, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(450)).await;
        }

        fn sent(&self) -> usize {
            self.sent.lock().unwrap().len()
        }

        /// Whether a sent transaction carries `instruction`.
        fn sent_instruction(&self, instruction: &solana_instruction::Instruction) -> bool {
            self.sent.lock().unwrap().iter().any(|tx| {
                let keys = tx.message.static_account_keys();
                tx.message.instructions().iter().any(|ix| {
                    ix.data == instruction.data
                        && keys.get(usize::from(ix.program_id_index))
                            == Some(&instruction.program_id)
                        && ix
                            .accounts
                            .iter()
                            .map(|index| keys.get(usize::from(*index)))
                            .eq(instruction.accounts.iter().map(|meta| Some(&meta.pubkey)))
                })
            })
        }
    }

    struct ChannelFixture {
        operator: solana_pubkey::Pubkey,
        payer: solana_pubkey::Pubkey,
        rent_payer: solana_pubkey::Pubkey,
        mint: solana_pubkey::Pubkey,
    }

    impl ChannelFixture {
        fn account(&self, status: ChannelStatus) -> Vec<u8> {
            use pay_kit::core::payment_channels::to_address;
            use pay_kit::mpp::program::payment_channels::generated::generated::{
                accounts::Channel, types::SettlementWatermarks,
            };
            borsh::to_vec(&Channel {
                discriminator: 1,
                version: 1,
                bump: 255,
                status: status as u8,
                salt: 7,
                deposit: CAP,
                settlement: SettlementWatermarks {
                    settled: 0,
                    payout_watermark: 0,
                },
                closure_started_at: 0,
                payer_withdrawn_at: 0,
                grace_period: 900,
                distribution_hash: pay_kit::mpp::program::payment_channels::distribution_hash(&[]),
                payer: to_address(&self.payer),
                payee: to_address(&self.operator),
                authorized_signer: to_address(&self.operator),
                mint: to_address(&self.mint),
                rent_payer: to_address(&self.rent_payer),
                open_slot: 42,
            })
            .unwrap()
        }
    }

    const TOKEN_PROGRAM: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";

    /// An operator-signed session on `rpc`, with its lifecycle not started.
    fn channel_rpc_session(
        rpc: &ChannelRpc,
        signer: &Arc<dyn TransactionSigner>,
        mint: &solana_pubkey::Pubkey,
    ) -> Arc<SessionMpp> {
        let mut config = test_session_config();
        config.operator = signer.pubkey().to_string();
        config.recipient = signer.pubkey().to_string();
        config.currency = mint.to_string();
        config.token_program = Some(solana_pubkey::Pubkey::from_str(TOKEN_PROGRAM).unwrap());
        config.voucher_signer = SessionVoucherSigner::Operator;
        config.rpc_url = Some(rpc.url.clone());
        Arc::new(
            SessionMpp::new(config, "test-secret")
                .with_blockhash_cache(test_blockhash_cache())
                .with_payment_channel_signer(Arc::clone(signer)),
        )
    }

    /// A close within the open-slot window would distribute while the program
    /// cannot yet free the channel PDA, stranding its rent. It seals only, and
    /// the payout retry distributes once the window has passed.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_early_close_distributes_only_after_the_open_slot_window() {
        let signer: Arc<dyn TransactionSigner> = Arc::from(test_session_signer());
        let rpc = ChannelRpc::start().await;
        let token_program = solana_pubkey::Pubkey::from_str(TOKEN_PROGRAM).unwrap();
        let program = pay_kit::core::payment_channels::default_program_id();
        let payer = solana_pubkey::Pubkey::new_unique();
        let fixture = ChannelFixture {
            operator: signer.pubkey(),
            payer,
            rent_payer: payer,
            mint: solana_pubkey::Pubkey::new_unique(),
        };
        let refund_account = pay_kit::core::payment_channels::find_associated_token_address(
            &fixture.payer,
            &fixture.mint,
            &token_program,
        )
        .0;
        let mut token_account = vec![0u8; 165];
        token_account[..32].copy_from_slice(fixture.mint.as_ref());
        token_account[32..64].copy_from_slice(fixture.payer.as_ref());
        token_account[108] = 1;
        rpc.put(&refund_account, &token_program, token_account);
        let session = channel_rpc_session(&rpc, &signer, &fixture.mint);
        let runtime = &session.operator_runtime;

        // Positive control first: past the window, the close distributes.
        for (slot, distributes_at_close) in [(2_000, true), (50, false)] {
            rpc.set_slot(slot).await;
            let channel = solana_pubkey::Pubkey::new_unique();
            let channel_id = channel.to_string();
            rpc.put(&channel, &program, fixture.account(ChannelStatus::Open));
            let challenge = session.challenge(None).unwrap();
            seed_channel(
                &session,
                &channel_id,
                CAP,
                &fixture.operator.to_string(),
                "operator",
                &challenge.id,
                &fixture.payer.to_string(),
                None,
            )
            .await;
            runtime
                .request_server_close(&channel_id, None)
                .await
                .unwrap();
            let params = session.server.seal_params(&channel_id).await.unwrap();
            let settlement = runtime
                .submit_payment_channel_settlement(&params)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(settlement.distributed, distributes_at_close, "slot {slot}");
            if distributes_at_close {
                continue;
            }

            runtime
                .finish_close(&channel_id, &settlement)
                .await
                .unwrap();
            rpc.put(&channel, &program, fixture.account(ChannelStatus::Sealed));
            let sent = rpc.sent();
            assert!(!runtime.distribute_deferred(&channel_id).await.unwrap());
            assert_eq!(rpc.sent(), sent, "nothing distributes inside the window");

            rpc.set_slot(2_000).await;
            assert!(runtime.distribute_deferred(&channel_id).await.unwrap());
            assert_eq!(rpc.sent(), sent + 1);
            assert!(stored_channel(&session, &channel_id).await.sealed);
        }
    }

    /// `distribute` is permissionless, so a channel can still end up
    /// `Distributed` inside the window. Its PDA rent is reclaimed once the
    /// window passes, and only when it is the operator's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_channel_distributed_inside_the_window_has_its_rent_reclaimed() {
        let signer: Arc<dyn TransactionSigner> = Arc::from(test_session_signer());
        let rpc = ChannelRpc::start().await;
        let program = pay_kit::core::payment_channels::default_program_id();
        let mint = solana_pubkey::Pubkey::new_unique();
        let session = channel_rpc_session(&rpc, &signer, &mint);
        let runtime = &session.operator_runtime;

        for (rent_payer, reclaimed) in [
            (signer.pubkey(), true),
            (solana_pubkey::Pubkey::new_unique(), false),
        ] {
            rpc.set_slot(50).await;
            let channel = solana_pubkey::Pubkey::new_unique();
            let channel_id = channel.to_string();
            let fixture = ChannelFixture {
                operator: signer.pubkey(),
                payer: solana_pubkey::Pubkey::new_unique(),
                rent_payer,
                mint,
            };
            rpc.put(
                &channel,
                &program,
                fixture.account(ChannelStatus::Distributed),
            );
            let challenge = session.challenge(None).unwrap();
            seed_channel(
                &session,
                &channel_id,
                CAP,
                &fixture.operator.to_string(),
                "operator",
                &challenge.id,
                &fixture.payer.to_string(),
                None,
            )
            .await;
            let reclaim = pay_kit::mpp::program::payment_channels::build_reclaim_instruction(
                &channel,
                &rent_payer,
                &program,
            );
            let sent = rpc.sent();

            if reclaimed {
                assert!(!runtime.distribute_deferred(&channel_id).await.unwrap());
                assert_eq!(rpc.sent(), sent, "reclaim fails inside the window");
                rpc.set_slot(2_000).await;
            }
            assert!(runtime.distribute_deferred(&channel_id).await.unwrap());
            assert_eq!(rpc.sent_instruction(&reclaim), reclaimed);
            assert_eq!(rpc.sent(), sent + usize::from(reclaimed));
        }
    }

    /// A close that fails after it was claimed is retried with backoff
    /// rather than left open, holding the operator's rent, forever.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_idle_close_is_retried() {
        let signer: Arc<dyn TransactionSigner> = Arc::from(test_session_signer());
        let rpc = ChannelRpc::start().await;
        let program = pay_kit::core::payment_channels::default_program_id();
        let mint = solana_pubkey::Pubkey::new_unique();
        let session = channel_rpc_session(&rpc, &signer, &mint);
        let channel = solana_pubkey::Pubkey::new_unique();
        let channel_id = channel.to_string();
        let payer = solana_pubkey::Pubkey::new_unique();
        let challenge = session.challenge(None).unwrap();
        seed_channel(
            &session,
            &channel_id,
            CAP,
            &signer.pubkey().to_string(),
            "operator",
            &challenge.id,
            &payer.to_string(),
            None,
        )
        .await;

        // The first close attempts fail: chain disagrees with the record.
        let fixture = ChannelFixture {
            operator: signer.pubkey(),
            payer,
            rent_payer: solana_pubkey::Pubkey::new_unique(),
            mint,
        };
        rpc.put(&channel, &program, fixture.account(ChannelStatus::Open));
        session.start_lifecycle_runloop_with_settlement_and_batching(
            Duration::from_millis(10),
            Duration::from_millis(10),
            WatermarkSettlement::DISABLED,
            SessionLifecycleReconciliation::Embedded,
        );
        session.touch_channel(channel_id.clone()).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while stored_channel(&session, &channel_id)
                .await
                .close_requested_at
                .is_none()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the idle close is claimed");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!stored_channel(&session, &channel_id).await.sealed);

        // The channel is closed on-chain since: the retry notices and
        // finishes the record.
        rpc.put(&channel, &program, vec![2]);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !stored_channel(&session, &channel_id).await.sealed {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the failed close is retried");
    }

    #[test]
    fn the_open_slot_window_and_close_retries_are_bounded() {
        let window = pay_kit::mpp::program::payment_channels::OPEN_SLOT_WINDOW;
        assert!(!open_slot_window_passed(42, 42 + window));
        assert!(open_slot_window_passed(42, 43 + window));
        assert!(!open_slot_window_passed(u64::MAX, u64::MAX));
        assert!(!close_retry_due(10, 10_000));
        assert!(close_retry_due(
            10,
            10_000 + duration_millis(CLOSE_RETRY_BACKOFF)
        ));
    }

    #[test]
    fn close_omits_voucher_when_watermark_already_landed() {
        assert!(close_voucher_required(4_330, 4_331));
        assert!(!close_voucher_required(4_331, 4_331));
        assert!(!close_voucher_required(4_332, 4_331));
    }

    #[test]
    fn close_reconciles_durable_state_after_failed_broadcast() {
        assert!(session_close_needs_reconciliation(
            "Close already requested"
        ));
        assert!(session_close_needs_reconciliation(
            "Channel is already sealed"
        ));
        assert!(!session_close_needs_reconciliation("Channel not found"));
    }
}
