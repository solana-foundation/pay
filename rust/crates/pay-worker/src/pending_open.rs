//! Retire unbound MPP session opens that provably never landed.
//!
//! A gateway persists a channel record with a pending open
//! (`pending_setup.opens_channel`) before it broadcasts the open, and gives
//! that reservation no expiry: funding may land just before the process loses
//! the response, so only reconciliation may end it. Bound sessions reach that
//! reconciliation through pay-kit's `SessionServer::resume_pending_open`.
//! Unbound records carry no session configuration to rebuild a server from,
//! so the worker calls pay-kit's `retire_unfunded_open`, which applies the
//! same retirement proof from the stored intent alone and never broadcasts.
//! The proof lives only in pay-kit; this module decides what the worker does
//! with each outcome and starts the retention of what it retires.

use pay_kit::core::store::{ChannelState, ChannelStore};
use pay_kit::core::tx_pipeline::TxPipeline;
use pay_kit::mpp::server::session::{
    OpenRetirement, channel_binding, retire_unfunded_open, session_open_is_terminal,
};

use crate::error::JobError;

/// Durable open intent written by pay-kit's session server.
pub const OPEN_INTENT_KEY: &str = "mppSessionOpenIntent";

/// What reconciliation decided for one pending open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingOpenOutcome {
    /// Proven dead, tombstoned, and handed to the finalized retention.
    Retired,
    /// A dry run never retires: pay-kit's proof ends in its own fenced write,
    /// so it cannot be evaluated without mutating the record.
    DryRunSkipped,
    /// The open blockhash is still valid on the finalized bank: the open may
    /// yet land.
    StillLandable,
    /// The record cannot prove the open dead (legacy intent, no finalized
    /// observation, an existing account or an observed signature). Never
    /// retired automatically.
    Unprovable,
    /// The record changed since the scan and no longer holds a pending open.
    NoLongerPending,
}

/// The pay-kit retirement call, behind a seam so worker tests can choose its
/// outcome without a fake RPC node. `TxPipeline` is the production retirer.
pub trait OpenRetirer {
    fn retire_unfunded_open(
        &self,
        store: &dyn ChannelStore,
        channel_id: &str,
    ) -> impl Future<Output = Result<OpenRetirement, JobError>> + Send;
}

impl OpenRetirer for TxPipeline {
    async fn retire_unfunded_open(
        &self,
        store: &dyn ChannelStore,
        channel_id: &str,
    ) -> Result<OpenRetirement, JobError> {
        retire_unfunded_open(store, self, channel_id)
            .await
            .map_err(|error| JobError::Config(format!("retire pending open: {error}")))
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
pub async fn reconcile_unbound_pending_open<R, S>(
    retirer: &R,
    store: &S,
    state: &ChannelState,
    dry_run: bool,
) -> Result<PendingOpenOutcome, JobError>
where
    R: OpenRetirer,
    S: ChannelStore,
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
    if dry_run {
        return Ok(PendingOpenOutcome::DryRunSkipped);
    }
    match retirer
        .retire_unfunded_open(store, &state.channel_id)
        .await?
    {
        OpenRetirement::Retired => {
            // The account is absent on-chain, which `mark_finalized`
            // requires; it starts the finalized retention so Redis drops the
            // tombstone later. If this fails, the next scan finds the
            // tombstone through `needs_retention` and retries.
            store
                .mark_finalized(&state.channel_id)
                .await
                .map_err(|error| JobError::Config(format!("retain retired open: {error}")))?;
            Ok(PendingOpenOutcome::Retired)
        }
        OpenRetirement::StillLandable => Ok(PendingOpenOutcome::StillLandable),
        OpenRetirement::Unprovable => Ok(PendingOpenOutcome::Unprovable),
        OpenRetirement::NotPending => Ok(PendingOpenOutcome::NoLongerPending),
    }
}

/// Start the retention clock on a retired unbound open whose tombstone was
/// written but whose retention was not, so the row cannot linger forever.
pub fn needs_retention(state: &ChannelState) -> bool {
    session_open_is_terminal(state) && !state.sealed && matches!(channel_binding(state), Ok(None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pay_kit::core::store::{MemoryChannelStore, PendingSetup};
    use solana_pubkey::Pubkey;
    use std::sync::Mutex;

    /// Tombstone key pay-kit writes on retirement. pay-kit keeps it private;
    /// tests need it only to build a retired record, and
    /// `test_tombstone_is_terminal_to_pay_kit` pins this copy to the kit.
    const OPEN_TERMINAL_KEY: &str = "mppSessionOpenTerminal";

    /// A retirer that answers `outcome` and counts its calls. On `Retired` it
    /// writes the tombstone as pay-kit does, so retention sees a real one.
    struct FakeRetirer {
        outcome: OpenRetirement,
        calls: Mutex<u32>,
    }

    impl FakeRetirer {
        fn answering(outcome: OpenRetirement) -> Self {
            Self {
                outcome,
                calls: Mutex::new(0),
            }
        }

        fn calls(&self) -> u32 {
            *self.calls.lock().unwrap()
        }
    }

    impl OpenRetirer for FakeRetirer {
        async fn retire_unfunded_open(
            &self,
            store: &dyn ChannelStore,
            channel_id: &str,
        ) -> Result<OpenRetirement, JobError> {
            *self.calls.lock().unwrap() += 1;
            if self.outcome == OpenRetirement::Retired {
                store
                    .update_channel(
                        channel_id,
                        Box::new(|current| {
                            let mut state = current.expect("retired channel exists");
                            state.extra.insert(
                                OPEN_TERMINAL_KEY.into(),
                                serde_json::json!({ "version": 1 }),
                            );
                            state.pending_setup = None;
                            state.lifecycle = None;
                            Ok(state)
                        }),
                    )
                    .await
                    .unwrap();
            }
            Ok(self.outcome)
        }
    }

    /// The shape production holds: a never-expiring open reservation past
    /// its idle deadline.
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
    async fn retired_open_is_tombstoned_and_retained() {
        let state = pending_open();
        let store = stored(&state).await;
        let retirer = FakeRetirer::answering(OpenRetirement::Retired);

        let outcome = reconcile_unbound_pending_open(&retirer, &store, &state, false)
            .await
            .unwrap();

        assert_eq!(outcome, PendingOpenOutcome::Retired);
        let retired = store.get_channel(&state.channel_id).await.unwrap().unwrap();
        assert!(session_open_is_terminal(&retired));
        assert!(!is_pending_open(&retired));
    }

    #[tokio::test]
    async fn dry_run_never_calls_the_retirer() {
        let state = pending_open();
        let store = stored(&state).await;
        let retirer = FakeRetirer::answering(OpenRetirement::Retired);

        let outcome = reconcile_unbound_pending_open(&retirer, &store, &state, true)
            .await
            .unwrap();

        assert_eq!(outcome, PendingOpenOutcome::DryRunSkipped);
        assert_eq!(retirer.calls(), 0);
        let unchanged = store.get_channel(&state.channel_id).await.unwrap().unwrap();
        assert!(is_pending_open(&unchanged));
    }

    #[tokio::test]
    async fn opens_the_kit_cannot_prove_dead_are_left_untouched() {
        for (kit, worker) in [
            (
                OpenRetirement::StillLandable,
                PendingOpenOutcome::StillLandable,
            ),
            (OpenRetirement::Unprovable, PendingOpenOutcome::Unprovable),
            (
                OpenRetirement::NotPending,
                PendingOpenOutcome::NoLongerPending,
            ),
        ] {
            let state = pending_open();
            let store = stored(&state).await;
            let retirer = FakeRetirer::answering(kit);

            let outcome = reconcile_unbound_pending_open(&retirer, &store, &state, false)
                .await
                .unwrap();

            assert_eq!(outcome, worker);
            let unchanged = store.get_channel(&state.channel_id).await.unwrap().unwrap();
            assert!(
                is_pending_open(&unchanged),
                "{kit:?} must not change the row"
            );
        }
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

        let outcome = reconcile_unbound_pending_open(
            &FakeRetirer::answering(OpenRetirement::Retired),
            &store,
            &state,
            false,
        )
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
    fn test_tombstone_is_terminal_to_pay_kit() {
        let mut state = pending_open();
        assert!(!session_open_is_terminal(&state));
        state.extra.insert(
            OPEN_TERMINAL_KEY.into(),
            serde_json::json!({ "version": 1 }),
        );
        assert!(session_open_is_terminal(&state));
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
