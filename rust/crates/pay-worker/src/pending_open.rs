//! Retire unbound MPP session opens that provably never landed.
//!
//! A gateway persists a channel record with a pending open
//! (`pending_setup.opens_channel`) before it broadcasts the open, and gives
//! that reservation no expiry: funding may land just before the process loses
//! the response, so only reconciliation may end it. Bound sessions reach that
//! reconciliation through pay-kit's `SessionServer::resume_pending_open`. The
//! worker cannot rebuild a `SessionServer` for an unbound channel, because the
//! record does not carry the gateway's session configuration, and resuming an
//! open that is still valid would broadcast it. So the worker applies the
//! retirement half of the kit's rules itself, never the broadcast half:
//!
//! 1. The stored intent is version 2 and recorded a positive finalized
//!    observation of its blockhash (`finalized_valid_at`) and its signature.
//! 2. A later finalized bank reports that blockhash invalid, so the
//!    transaction can no longer land.
//! 3. At that bank the channel account is absent and the signature is unseen
//!    or finalized as failed.
//!
//! Anything short of that proof leaves the record untouched, and the caller
//! skips it without attempting an idle close.

use pay_kit::core::store::{ChannelState, ChannelStore, StoreError};
use pay_kit::core::tx_pipeline::TxPipeline;
use pay_kit::mpp::server::session::{channel_binding, session_open_is_terminal};
use serde::Deserialize;
use solana_pubkey::Pubkey;
use solana_signature::Signature;

use crate::error::JobError;

/// Durable open intent written by pay-kit's session server.
pub const OPEN_INTENT_KEY: &str = "mppSessionOpenIntent";

/// Tombstone pay-kit's `session_open_is_terminal` recognises. pay-kit keeps
/// the constant private; `retired_open_is_terminal_to_pay_kit` below pins this
/// copy to the kit's reading of it.
const OPEN_TERMINAL_KEY: &str = "mppSessionOpenTerminal";

/// The only intent version that records `finalized_valid_at` before
/// broadcasting; pay-kit never retires older intents either.
const FINALIZED_INTENT_VERSION: u32 = 2;

/// What reconciliation decided for one pending open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingOpenOutcome {
    /// Proven dead and tombstoned; Redis drops the row after retention.
    Retired,
    /// Proven dead; a dry run leaves the row untouched.
    WouldRetire,
    /// The open blockhash is still valid on the finalized bank: the open may
    /// yet land.
    InFlight,
    /// The record cannot prove expiry (legacy intent, or no positive
    /// finalized observation), exactly the cases pay-kit never retires.
    Unprovable,
    /// The blockhash expired but the account exists or the signature was
    /// observed: funding may have landed and needs a human, not a tombstone.
    FundingObserved,
}

/// Finalized-chain observations the retirement proof needs. `TxPipeline`
/// answers them in production; tests supply a fake chain.
pub trait OpenExpiryProbe {
    /// `(valid, context_slot)` of `blockhash` on a finalized bank at or after
    /// `min_context_slot`.
    fn finalized_blockhash_validity(
        &self,
        blockhash: &str,
        min_context_slot: u64,
    ) -> impl Future<Output = Result<(bool, u64), JobError>> + Send;

    /// Whether, at a finalized bank at or after `min_context_slot`, `channel`
    /// is absent and `signature` is unseen or finalized as failed.
    fn finalized_unfunded(
        &self,
        channel: Pubkey,
        signature: Signature,
        min_context_slot: u64,
    ) -> impl Future<Output = Result<bool, JobError>> + Send;
}

impl OpenExpiryProbe for TxPipeline {
    async fn finalized_blockhash_validity(
        &self,
        blockhash: &str,
        min_context_slot: u64,
    ) -> Result<(bool, u64), JobError> {
        TxPipeline::finalized_blockhash_validity(self, blockhash, Some(min_context_slot))
            .await
            .map_err(|error| JobError::Config(format!("open expiry reconciliation: {error}")))
    }

    async fn finalized_unfunded(
        &self,
        channel: Pubkey,
        signature: Signature,
        min_context_slot: u64,
    ) -> Result<bool, JobError> {
        TxPipeline::finalized_unfunded(self, channel, signature, min_context_slot)
            .await
            .map_err(|error| JobError::Config(format!("open funding reconciliation: {error}")))
    }
}

/// Whether `state` still holds a reservation for its own opening transaction.
pub fn is_pending_open(state: &ChannelState) -> bool {
    state
        .pending_setup
        .as_ref()
        .is_some_and(|setup| setup.opens_channel)
}

/// Decide, and outside a dry run apply, retirement of one unbound pending
/// open. The caller must not attempt an idle close for any outcome: even a
/// retired open has nothing on-chain to close.
pub async fn reconcile_unbound_pending_open<P, S>(
    probe: &P,
    store: &S,
    state: &ChannelState,
    dry_run: bool,
) -> Result<PendingOpenOutcome, JobError>
where
    P: OpenExpiryProbe,
    S: ChannelStore + ?Sized,
{
    assert!(is_pending_open(state), "caller passes only pending opens");
    assert!(
        !session_open_is_terminal(state),
        "terminal opens are skipped earlier"
    );
    assert!(
        matches!(channel_binding(state), Ok(None)),
        "bound opens are recovered by pay-kit"
    );

    let Some(proof) = RetirementCandidate::from_state(state)? else {
        return Ok(PendingOpenOutcome::Unprovable);
    };
    let (valid, invalid_at) = probe
        .finalized_blockhash_validity(&proof.recent_blockhash, proof.finalized_valid_at)
        .await?;
    // Without a later finalized bank, "invalid" may only mean the RPC node
    // has not yet seen the blockhash.
    if valid || invalid_at <= proof.finalized_valid_at {
        return Ok(PendingOpenOutcome::InFlight);
    }
    if !probe
        .finalized_unfunded(proof.channel, proof.signature, invalid_at)
        .await?
    {
        return Ok(PendingOpenOutcome::FundingObserved);
    }
    if dry_run {
        return Ok(PendingOpenOutcome::WouldRetire);
    }
    retire(store, state, invalid_at).await?;
    Ok(PendingOpenOutcome::Retired)
}

/// Start the retention clock on a retired unbound open whose tombstone was
/// written but whose retention was not, so the row cannot linger forever.
pub fn needs_retention(state: &ChannelState) -> bool {
    session_open_is_terminal(state) && !state.sealed && matches!(channel_binding(state), Ok(None))
}

/// The fields of a stored open intent the retirement proof reads.
struct RetirementCandidate {
    channel: Pubkey,
    signature: Signature,
    recent_blockhash: String,
    finalized_valid_at: u64,
}

#[derive(Deserialize)]
struct StoredIntent {
    version: u32,
    payload: StoredIntentPayload,
    recent_blockhash: String,
    #[serde(default)]
    finalized_valid_at: Option<u64>,
    #[serde(default)]
    transaction_signature: Option<String>,
}

#[derive(Deserialize)]
struct StoredIntentPayload {
    #[serde(rename = "channelId")]
    channel_id: String,
}

impl RetirementCandidate {
    /// `None` when the record cannot prove expiry; an error when it is
    /// malformed, which is corruption rather than an expected state.
    fn from_state(state: &ChannelState) -> Result<Option<Self>, JobError> {
        let Some(value) = state.extra.get(OPEN_INTENT_KEY) else {
            return Ok(None);
        };
        let intent: StoredIntent = serde_json::from_value(value.clone()).map_err(|error| {
            JobError::Config(format!(
                "channel {} has an invalid open intent: {error}",
                state.channel_id
            ))
        })?;
        if intent.payload.channel_id != state.channel_id {
            return Err(JobError::Config(format!(
                "channel {} open intent names channel {}",
                state.channel_id, intent.payload.channel_id
            )));
        }
        if intent.version != FINALIZED_INTENT_VERSION {
            return Ok(None);
        }
        let (Some(finalized_valid_at), Some(signature)) =
            (intent.finalized_valid_at, intent.transaction_signature)
        else {
            return Ok(None);
        };
        let channel = state
            .channel_id
            .parse::<Pubkey>()
            .map_err(|_| JobError::InvalidAddress(state.channel_id.clone()))?;
        let signature = signature.parse::<Signature>().map_err(|error| {
            JobError::Config(format!(
                "channel {} open intent has an invalid signature: {error}",
                state.channel_id
            ))
        })?;
        Ok(Some(Self {
            channel,
            signature,
            recent_blockhash: intent.recent_blockhash,
            finalized_valid_at,
        }))
    }
}

/// Tombstone the open exactly as pay-kit does, fenced on the whole scanned
/// record, then hand the row to the store's finalized retention.
async fn retire<S>(store: &S, scanned: &ChannelState, invalid_at: u64) -> Result<(), JobError>
where
    S: ChannelStore + ?Sized,
{
    let expected = encode(scanned).map_err(store_error)?;
    let retired = store
        .update_channel(
            &scanned.channel_id,
            Box::new(move |current| {
                let mut current = current
                    .ok_or_else(|| StoreError::Internal("pending open disappeared".into()))?;
                // Any write since the scan (a late activation, a top-up)
                // invalidates the proof; the next pass re-proves from scratch.
                if encode(&current)? != expected {
                    return Err(StoreError::Internal(
                        "pending open changed before retirement".into(),
                    ));
                }
                current.extra.insert(
                    OPEN_TERMINAL_KEY.into(),
                    serde_json::json!({ "version": 1, "finalizedInvalidAt": invalid_at }),
                );
                current.pending_setup = None;
                current.lifecycle = None;
                Ok(current)
            }),
        )
        .await
        .map_err(store_error)?;
    assert!(
        session_open_is_terminal(&retired),
        "retirement writes a tombstone"
    );
    assert!(
        !is_pending_open(&retired),
        "retirement releases the reservation"
    );
    // The account is absent on-chain, which `mark_finalized` requires; it
    // starts the finalized retention so Redis drops the tombstone later.
    store
        .mark_finalized(&scanned.channel_id)
        .await
        .map_err(store_error)
}

fn encode(state: &ChannelState) -> Result<serde_json::Value, StoreError> {
    serde_json::to_value(state).map_err(|error| StoreError::Internal(error.to_string()))
}

fn store_error(error: StoreError) -> JobError {
    JobError::Config(format!("retire pending open: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pay_kit::core::store::{MemoryChannelStore, PendingSetup};
    use std::sync::Mutex;

    const VALID_AT: u64 = 100;

    /// A finalized chain with one blockhash and one channel account.
    struct FakeChain {
        blockhash_valid: bool,
        context_slot: u64,
        unfunded: bool,
        funding_reads: Mutex<u32>,
    }

    impl FakeChain {
        fn expired_unfunded() -> Self {
            Self {
                blockhash_valid: false,
                context_slot: VALID_AT + 200,
                unfunded: true,
                funding_reads: Mutex::new(0),
            }
        }

        fn funding_reads(&self) -> u32 {
            *self.funding_reads.lock().unwrap()
        }
    }

    impl OpenExpiryProbe for FakeChain {
        async fn finalized_blockhash_validity(
            &self,
            _blockhash: &str,
            min_context_slot: u64,
        ) -> Result<(bool, u64), JobError> {
            assert_eq!(min_context_slot, VALID_AT);
            Ok((self.blockhash_valid, self.context_slot))
        }

        async fn finalized_unfunded(
            &self,
            _channel: Pubkey,
            _signature: Signature,
            min_context_slot: u64,
        ) -> Result<bool, JobError> {
            assert_eq!(min_context_slot, self.context_slot);
            *self.funding_reads.lock().unwrap() += 1;
            Ok(self.unfunded)
        }
    }

    /// The shape production holds: a version-2 intent with a finalized
    /// observation, a never-expiring open reservation and an idle deadline.
    fn pending_open() -> ChannelState {
        let channel_id = Pubkey::new_unique().to_string();
        let mut state: ChannelState = serde_json::from_value(serde_json::json!({
            "channel_id": channel_id,
            "authorized_signer": Pubkey::new_unique().to_string(),
            "deposit": 0,
            "cumulative": 0,
            "sealed": false,
            "payer": Pubkey::new_unique().to_string(),
            "rent_payer": Pubkey::new_unique().to_string(),
            "voucher_signer": "operator",
            "last_activity_at": 1_000,
            "lifecycle": {"owner": Pubkey::new_unique().to_string(), "closeAfter": 2_000},
            "schema_version": pay_kit::mpp::CHANNEL_STATE_SCHEMA_VERSION,
        }))
        .unwrap();
        state.pending_setup = Some(PendingSetup {
            payer_signature: "payer-signature".into(),
            deposit: 250_000,
            opens_channel: true,
            expires_at: i64::MAX,
        });
        state.extra.insert(
            OPEN_INTENT_KEY.into(),
            serde_json::json!({
                "version": FINALIZED_INTENT_VERSION,
                "payload": {"channelId": channel_id},
                "challenge_id": "challenge",
                "recent_blockhash": "11111111111111111111111111111111",
                "recent_slot": 90,
                "finalized_valid_at": VALID_AT,
                "transaction_signature": Signature::default().to_string(),
            }),
        );
        state
    }

    async fn stored(state: &ChannelState) -> MemoryChannelStore {
        let store = MemoryChannelStore::new();
        store
            .put_channel(&state.channel_id, state.clone())
            .await
            .unwrap();
        store
    }

    #[tokio::test]
    async fn never_landed_expired_open_is_retired() {
        let state = pending_open();
        let store = stored(&state).await;
        let chain = FakeChain::expired_unfunded();

        let outcome = reconcile_unbound_pending_open(&chain, &store, &state, false)
            .await
            .unwrap();

        assert_eq!(outcome, PendingOpenOutcome::Retired);
        let retired = store.get_channel(&state.channel_id).await.unwrap().unwrap();
        assert!(session_open_is_terminal(&retired));
        assert!(retired.pending_setup.is_none());
        assert!(retired.lifecycle.is_none(), "no idle deadline remains");
        assert!(retired.sealed, "finalized retention was started");
        assert!(!needs_retention(&retired));
    }

    #[tokio::test]
    async fn retired_open_is_terminal_to_pay_kit() {
        let mut state = pending_open();
        state.extra.insert(
            OPEN_TERMINAL_KEY.into(),
            serde_json::json!({ "version": 1, "finalizedInvalidAt": 1 }),
        );
        assert!(session_open_is_terminal(&state));
    }

    #[tokio::test]
    async fn dry_run_proves_without_writing() {
        let state = pending_open();
        let store = stored(&state).await;

        let outcome =
            reconcile_unbound_pending_open(&FakeChain::expired_unfunded(), &store, &state, true)
                .await
                .unwrap();

        assert_eq!(outcome, PendingOpenOutcome::WouldRetire);
        let unchanged = store.get_channel(&state.channel_id).await.unwrap().unwrap();
        assert_eq!(encode(&unchanged).unwrap(), encode(&state).unwrap());
    }

    #[tokio::test]
    async fn open_with_valid_blockhash_is_in_flight() {
        let state = pending_open();
        let store = stored(&state).await;
        let chain = FakeChain {
            blockhash_valid: true,
            ..FakeChain::expired_unfunded()
        };

        let outcome = reconcile_unbound_pending_open(&chain, &store, &state, false)
            .await
            .unwrap();

        assert_eq!(outcome, PendingOpenOutcome::InFlight);
        assert_eq!(chain.funding_reads(), 0);
        let unchanged = store.get_channel(&state.channel_id).await.unwrap().unwrap();
        assert!(is_pending_open(&unchanged));
    }

    #[tokio::test]
    async fn invalid_reading_from_a_stale_bank_is_in_flight() {
        let state = pending_open();
        let store = stored(&state).await;
        let chain = FakeChain {
            context_slot: VALID_AT,
            ..FakeChain::expired_unfunded()
        };

        let outcome = reconcile_unbound_pending_open(&chain, &store, &state, false)
            .await
            .unwrap();

        assert_eq!(outcome, PendingOpenOutcome::InFlight);
        assert_eq!(chain.funding_reads(), 0);
    }

    #[tokio::test]
    async fn observed_funding_is_never_retired() {
        let state = pending_open();
        let store = stored(&state).await;
        let chain = FakeChain {
            unfunded: false,
            ..FakeChain::expired_unfunded()
        };

        let outcome = reconcile_unbound_pending_open(&chain, &store, &state, false)
            .await
            .unwrap();

        assert_eq!(outcome, PendingOpenOutcome::FundingObserved);
        let unchanged = store.get_channel(&state.channel_id).await.unwrap().unwrap();
        assert!(is_pending_open(&unchanged));
    }

    #[tokio::test]
    async fn intents_without_a_finalized_observation_are_unprovable() {
        let chain = FakeChain::expired_unfunded();
        for field in ["finalized_valid_at", "transaction_signature"] {
            let mut state = pending_open();
            state
                .extra
                .get_mut(OPEN_INTENT_KEY)
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove(field);
            let store = stored(&state).await;
            let outcome = reconcile_unbound_pending_open(&chain, &store, &state, false)
                .await
                .unwrap();
            assert_eq!(outcome, PendingOpenOutcome::Unprovable, "{field}");
        }
        let mut legacy = pending_open();
        legacy.extra.get_mut(OPEN_INTENT_KEY).unwrap()["version"] = 1.into();
        let store = stored(&legacy).await;
        let outcome = reconcile_unbound_pending_open(&chain, &store, &legacy, false)
            .await
            .unwrap();
        assert_eq!(outcome, PendingOpenOutcome::Unprovable);
        assert_eq!(chain.funding_reads(), 0);
    }

    #[tokio::test]
    async fn intent_for_another_channel_is_refused() {
        let mut state = pending_open();
        state.extra.get_mut(OPEN_INTENT_KEY).unwrap()["payload"]["channelId"] =
            Pubkey::new_unique().to_string().into();
        let store = stored(&state).await;

        let result =
            reconcile_unbound_pending_open(&FakeChain::expired_unfunded(), &store, &state, false)
                .await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn a_write_after_the_scan_fences_retirement() {
        let state = pending_open();
        let store = stored(&state).await;
        let touched = store
            .update_channel(
                &state.channel_id,
                Box::new(|current| {
                    let mut current = current.unwrap();
                    current.last_activity_at += 1;
                    Ok(current)
                }),
            )
            .await
            .unwrap();

        let result =
            reconcile_unbound_pending_open(&FakeChain::expired_unfunded(), &store, &state, false)
                .await;

        assert!(result.is_err());
        let unchanged = store.get_channel(&state.channel_id).await.unwrap().unwrap();
        assert_eq!(encode(&unchanged).unwrap(), encode(&touched).unwrap());
    }

    #[tokio::test]
    #[ignore = "requires disposable PAY_WORKER_TEST_REDIS_URL"]
    async fn redis_retirement_starts_finalized_retention() {
        use pay_kit::core::store::RedisChannelStore;
        let url = std::env::var("PAY_WORKER_TEST_REDIS_URL").unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let prefix = format!("pay-worker-pending-open:{nanos}:");
        let retention = std::time::Duration::from_secs(60);
        let store =
            RedisChannelStore::connect_with_finalized_retention(&url, prefix.clone(), retention)
                .await
                .unwrap();
        let state = pending_open();
        store
            .put_channel(&state.channel_id, state.clone())
            .await
            .unwrap();

        let outcome =
            reconcile_unbound_pending_open(&FakeChain::expired_unfunded(), &store, &state, false)
                .await
                .unwrap();

        assert_eq!(outcome, PendingOpenOutcome::Retired);
        let retired = store.get_channel(&state.channel_id).await.unwrap().unwrap();
        assert!(session_open_is_terminal(&retired));
        assert!(retired.sealed);
        let client = redis::Client::open(url).unwrap();
        let mut connection = client.get_multiplexed_async_connection().await.unwrap();
        let keys: Vec<String> = redis::cmd("KEYS")
            .arg(format!("*{prefix}*"))
            .query_async(&mut connection)
            .await
            .unwrap();
        assert_eq!(keys.len(), 1, "one channel row under the test prefix");
        let ttl: i64 = redis::cmd("TTL")
            .arg(&keys[0])
            .query_async(&mut connection)
            .await
            .unwrap();
        assert!(ttl > 0 && ttl <= 60, "retention applies, got {ttl}");
    }

    #[test]
    fn only_unsealed_unbound_tombstones_need_retention() {
        let mut state = pending_open();
        assert!(!needs_retention(&state), "a live open is not a tombstone");
        state.extra.insert(
            OPEN_TERMINAL_KEY.into(),
            serde_json::json!({ "version": 1 }),
        );
        assert!(needs_retention(&state));
        state.sealed = true;
        assert!(!needs_retention(&state));
    }
}
