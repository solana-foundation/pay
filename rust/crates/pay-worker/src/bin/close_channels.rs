//! `close-channels` — operator maintenance job.
//!
//! Given a list of payment-channel addresses, advance each toward closure via
//! the payment-channels program's adaptive state machine, signing with a
//! GCP-KMS-backed fee payer.
//!
//! SAFETY: `DRY_RUN` defaults to `true`. Nothing is signed or sent unless
//! `DRY_RUN=false` is explicitly set. See `README.md`.
//!
//! Env:
//!   CHANNEL_ADDRESSES   comma-separated base58 pubkeys (required)
//!   NETWORK             mainnet | sandbox (default: mainnet)
//!   RPC_URL             optional RPC override for the active network
//!   DRY_RUN             default true; set false to actually sign+send
//!   PAY_API_SEND__FEE_PAYER__KEY_NAME / __PUBKEY   GCP KMS fee payer
//!   LOCAL_FEE_PAYER_PRIVATE_KEY                    local signing escape hatch

use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pay_api_core::rpc::RpcClient;
use pay_kit::core::payment_channels;
use pay_kit::core::settlement::packing::{ChannelInstructionGroup, tx_size};
use pay_kit::core::store::{ChannelStore, DEFAULT_FINALIZED_CHANNEL_RETENTION, RedisChannelStore};
use pay_kit::core::tx::{TxV1Mode, TxVersion};
use pay_kit::mpp::solana_keychain::TransactionSigner;
use pay_worker::channel::{
    self, DecodedChannel, STATUS_CLOSING, STATUS_DISTRIBUTED, STATUS_OPEN, STATUS_SEALED,
};
use pay_worker::config::Config;
use pay_worker::error::JobError;
use pay_worker::rent_recovery;
use pay_worker::signer::build_fee_payer_signer;
use pay_worker::telemetry::{self, CloseChannelsMetrics, RunOutcome};
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

const RECLAIM_LEASE_TTL_SECONDS: u64 = 300;
const RECLAIM_LEASE_PREFIX: &str = "pay-worker:reclaim:";

struct LeaseHeartbeat {
    cancel: CancellationToken,
    handle: JoinHandle<()>,
}

impl LeaseHeartbeat {
    fn start(
        mut connection: redis::aio::ConnectionManager,
        key: String,
        owner: String,
        ttl_seconds: u64,
    ) -> Self {
        const RENEW: &str = r#"
if redis.call('GET', KEYS[1]) == ARGV[1] then
  return redis.call('EXPIRE', KEYS[1], ARGV[2])
end
return 0
"#;
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let renewal_interval = Duration::from_secs((ttl_seconds / 3).max(1));
        let handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(renewal_interval);
            loop {
                tokio::select! {
                    () = task_cancel.cancelled() => return,
                    _ = interval.tick() => {
                        match redis::Script::new(RENEW)
                            .key(&key)
                            .arg(&owner)
                            .arg(ttl_seconds)
                            .invoke_async::<i32>(&mut connection)
                            .await
                        {
                            Ok(1) => {}
                            Ok(_) => {
                                warn!(%key, "reclaim lease ownership was lost; stopping renewal");
                                return;
                            }
                            Err(error) => {
                                warn!(%error, %key, "failed to renew reclaim lease");
                            }
                        }
                    }
                }
            }
        });
        Self { cancel, handle }
    }

    async fn shutdown(self) {
        self.cancel.cancel();
        if let Err(error) = self.handle.await {
            warn!(%error, "reclaim lease heartbeat task failed");
        }
    }
}

struct ReclaimLease {
    connection: redis::aio::ConnectionManager,
    key: String,
    owner: String,
    heartbeat: LeaseHeartbeat,
}

impl ReclaimLease {
    async fn acquire(redis_url: &str, address: &Pubkey) -> Result<Option<Self>, JobError> {
        let client = redis::Client::open(redis_url)
            .map_err(|error| JobError::Config(format!("Redis client: {error}")))?;
        let mut connection = client
            .get_connection_manager()
            .await
            .map_err(|error| JobError::Config(format!("Redis connect: {error}")))?;
        let key = format!("{RECLAIM_LEASE_PREFIX}{address}");
        let owner = format!("{}-{}", std::process::id(), unix_nanos());
        let acquired: Option<String> = redis::cmd("SET")
            .arg(&key)
            .arg(&owner)
            .arg("NX")
            .arg("EX")
            .arg(RECLAIM_LEASE_TTL_SECONDS)
            .query_async(&mut connection)
            .await
            .map_err(|error| JobError::Config(format!("Redis reclaim lease: {error}")))?;
        Ok(acquired.map(|_| Self {
            heartbeat: LeaseHeartbeat::start(
                connection.clone(),
                key.clone(),
                owner.clone(),
                RECLAIM_LEASE_TTL_SECONDS,
            ),
            connection,
            key,
            owner,
        }))
    }

    async fn release(mut self) {
        self.heartbeat.shutdown().await;
        const RELEASE: &str = r#"
if redis.call('GET', KEYS[1]) == ARGV[1] then
  return redis.call('DEL', KEYS[1])
end
return 0
"#;
        if let Err(error) = redis::Script::new(RELEASE)
            .key(&self.key)
            .arg(&self.owner)
            .invoke_async::<i32>(&mut self.connection)
            .await
        {
            warn!(%error, key = %self.key, "failed to release reclaim lease; TTL will expire it");
        }
    }
}

/// A planned or executed on-chain step for one channel.
struct PlannedStep {
    kind: StepKind,
    instructions: Vec<Instruction>,
    /// Human-readable expected effect, for logs.
    effect: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StepKind {
    RequestClose,
    Seal,
    Distribute,
    Reclaim,
}

impl StepKind {
    const fn label(self) -> &'static str {
        match self {
            Self::RequestClose => "request_close",
            Self::Seal => "seal",
            Self::Distribute => "distribute",
            Self::Reclaim => "reclaim",
        }
    }
}

#[tokio::main]
async fn main() {
    let telemetry = telemetry::init("pay-jobs-close-channels");
    let started_at = Instant::now();

    let (code, metrics) = match run().await {
        Ok(metrics) if metrics.failures > 0 => {
            error!(
                hard_failures = metrics.failures,
                "close-channels finished with failures"
            );
            (1, metrics)
        }
        Ok(metrics) => {
            info!("close-channels finished");
            (0, metrics)
        }
        Err(err) => {
            error!(error = %err, "close-channels aborted");
            let aborted = CloseChannelsMetrics {
                outcome: RunOutcome::Aborted,
                failures: 1,
                ..CloseChannelsMetrics::default()
            };
            (1, aborted)
        }
    };
    telemetry::record_close_channels(&CloseChannelsMetrics {
        duration_seconds: started_at.elapsed().as_secs_f64(),
        ..metrics
    });
    // `process::exit` skips destructors; flush the metrics first.
    drop(telemetry);
    std::process::exit(code);
}

async fn run() -> Result<CloseChannelsMetrics, JobError> {
    let dry_run = parse_dry_run();
    let redis_url = std::env::var("PAY_MPP_REDIS_URL")
        .or_else(|_| std::env::var("PAY_SESSION_REDIS_URL"))
        .ok();
    if !dry_run && redis_url.is_none() {
        return Err(JobError::Config(
            "PAY_MPP_REDIS_URL or PAY_SESSION_REDIS_URL is required when DRY_RUN=false".into(),
        ));
    }
    let network = std::env::var("NETWORK")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "mainnet".to_string());

    let config = Config::load(&network)?;
    let rpc_url = config.rpc_url_for(&network)?.to_string();
    // Version 1 when the cluster gate is active: reclaim batches fit 62
    // channels instead of 28.
    let tx_version = pay_kit::core::tx::highest(
        &TxV1Mode::Auto
            .resolve(&pay_kit::mpp::solana_rpc_client::rpc_client::RpcClient::new(rpc_url.clone())),
    );
    info!(tx_version = %tx_version, "transaction version for operator transactions");
    let treasury_owner = if config.treasury_owner.trim().is_empty() {
        payment_channels::treasury_owner_for_cluster(&network)
    } else {
        Pubkey::from_str(config.treasury_owner.trim()).map_err(|_| {
            JobError::Config(format!("invalid treasury_owner: {}", config.treasury_owner))
        })?
    };

    let rpc = RpcClient::new(Duration::from_millis(config.rpc_timeout_ms))?;
    let current_slot = rpc.get_slot(&rpc_url).await?;
    let explicit_addresses = parse_channel_addresses()?;
    let automatic_discovery = explicit_addresses.is_none();
    let addresses = match explicit_addresses {
        Some(addresses) => addresses,
        None => channel::discover_distributed_channels(&rpc, &rpc_url).await?,
    };

    let signer = build_fee_payer_signer(&config.send.fee_payer).await?;
    let me = signer.pubkey();
    let v2_addresses = if automatic_discovery && rent_recovery::enabled(&network) {
        rent_recovery::discover(&rpc, &rpc_url, &me).await?
    } else {
        Vec::new()
    };

    warn!(
        dry_run,
        network = %network,
        rpc_url = %redact(&rpc_url),
        fee_payer = %me,
        channels = addresses.len(),
        current_slot,
        "close-channels starting (DRY_RUN default is true; set DRY_RUN=false to broadcast)"
    );

    let confirm_timeout = Duration::from_secs(config.confirm_timeout_seconds);
    let now = unix_now();

    let mut hard_failures = 0usize;
    let mut skipped = 0usize;
    let mut acted = 0usize;
    let mut reclaim_candidates = Vec::new();
    let mut reclaim_leases = Vec::new();
    let session_store = if let Some(url) = redis_url.as_deref() {
        let prefix = std::env::var("PAY_MPP_REDIS_PREFIX")
            .or_else(|_| std::env::var("PAY_SESSION_REDIS_PREFIX"))
            .unwrap_or_else(|_| "pay:session:v1:".into());
        Some(
            RedisChannelStore::connect_with_finalized_retention(
                url,
                prefix,
                DEFAULT_FINALIZED_CHANNEL_RETENTION,
            )
            .await
            .map_err(|error| JobError::Config(format!("session binding lookup: {error}")))?,
        )
    } else {
        None
    };

    // Channels no session snapshot covers can still return their rent: atomic
    // V2 charges, and V1 channels whose record is missing or bound (x402
    // `upto` settles one channel per request). Reclaim is permissionless and
    // pays only the on-chain rent payer, so it needs no ownership proof.
    let mut reclaim_only = v2_addresses.clone();
    let v1_reclaimable: std::collections::HashSet<Pubkey> = if automatic_discovery {
        rent_recovery::discover_v1(&rpc, &rpc_url, &me)
            .await?
            .into_iter()
            .collect()
    } else {
        // An operator who names channels asks for exactly those.
        addresses.iter().copied().collect()
    };
    let awaiting_reclaim = v1_reclaimable.len() + v2_addresses.len();
    for address in &addresses {
        if let Some(store) = &session_store {
            match store.get_channel(&address.to_string()).await {
                Ok(state) => match channel::is_recorded_legacy(state.as_ref()) {
                    Ok(true) => {}
                    Ok(false) => {
                        // Settlement needs ownership; reclaiming rent does not.
                        match reclaim_only_eligibility(
                            v1_reclaimable.contains(address),
                            state.as_ref().map(|state| state.sealed),
                        ) {
                            ReclaimOnly::Reclaim => reclaim_only.push(*address),
                            ReclaimOnly::AnotherOperatorsRent => {
                                skipped += 1;
                                info!(channel = %address, "unowned channel whose rent is another operator's; skipping");
                            }
                            ReclaimOnly::AwaitingSealedRecord => {
                                skipped += 1;
                                info!(channel = %address, "distributed before its session record is sealed; reclaiming after settle-sessions records the close");
                            }
                        }
                        continue;
                    }
                    Err(error) => {
                        skipped += 1;
                        warn!(channel = %address, %error, "malformed session ownership; no reclamation plan");
                        continue;
                    }
                },
                Err(error) => {
                    hard_failures += 1;
                    warn!(channel = %address, %error, "cannot establish channel ownership; skipping reclamation");
                    continue;
                }
            }
        }
        if session_store.is_none() {
            // Live runs refuse to start without Redis, so this is a dry run:
            // preview the reclaim-only plans, which need no session record.
            if v1_reclaimable.contains(address) {
                reclaim_only.push(*address);
            } else {
                skipped += 1;
                warn!(channel = %address, "ownership eligibility unverified without Redis; no reclamation plan");
            }
            continue;
        }
        let lease = if let Some(redis_url) = redis_url.as_deref().filter(|_| !dry_run) {
            match ReclaimLease::acquire(redis_url, address).await {
                Ok(Some(lease)) => Some(lease),
                Ok(None) => {
                    skipped += 1;
                    info!(channel = %address, "channel is already owned by another worker");
                    continue;
                }
                Err(err) => {
                    error!(channel = %address, error = %err, "failed to acquire channel lease");
                    hard_failures += 1;
                    continue;
                }
            }
        } else {
            None
        };
        match process_channel(
            &rpc,
            &rpc_url,
            &signer,
            me,
            tx_version,
            *address,
            &treasury_owner,
            now,
            current_slot,
            dry_run,
            confirm_timeout,
        )
        .await
        {
            Ok(ChannelOutcome::Acted { steps }) => {
                if let Some(lease) = lease {
                    lease.release().await;
                }
                acted += 1;
                info!(channel = %address, steps, "channel advanced");
            }
            Ok(ChannelOutcome::Skipped { reason }) => {
                if let Some(lease) = lease {
                    lease.release().await;
                }
                skipped += 1;
                info!(channel = %address, reason = %reason, "channel skipped");
            }
            Ok(ChannelOutcome::Reclaim { instructions }) => {
                if let Some(lease) = lease {
                    reclaim_leases.push(lease);
                }
                reclaim_candidates.push(ChannelInstructionGroup {
                    channel_id: address.to_string(),
                    instructions,
                });
            }
            Err(err) => {
                if let Some(lease) = lease {
                    lease.release().await;
                }
                // Per-channel errors don't abort the batch; only count as a
                // hard failure when we were actually trying to broadcast.
                if dry_run {
                    warn!(channel = %address, error = %err, "channel error (dry-run)");
                } else {
                    error!(channel = %address, error = %err, "channel error");
                    hard_failures += 1;
                }
            }
        }
    }

    for address in &reclaim_only {
        let lease = if let Some(url) = redis_url.as_deref().filter(|_| !dry_run) {
            match ReclaimLease::acquire(url, address).await {
                Ok(Some(lease)) => Some(lease),
                Ok(None) => {
                    skipped += 1;
                    continue;
                }
                Err(error) => {
                    warn!(channel = %address, %error, "reclaim lease failed");
                    hard_failures += 1;
                    continue;
                }
            }
        } else {
            None
        };
        match rent_recovery::fetch_plan(&rpc, &rpc_url, address, &me, current_slot).await {
            Ok(Some(instruction)) => {
                reclaim_candidates.push(ChannelInstructionGroup {
                    channel_id: address.to_string(),
                    instructions: vec![instruction],
                });
                if let Some(lease) = lease {
                    reclaim_leases.push(lease);
                }
            }
            outcome => {
                if let Some(lease) = lease {
                    lease.release().await;
                }
                skipped += 1;
                if let Err(error) = outcome {
                    warn!(channel = %address, %error, "rent recovery rejected");
                    if !dry_run {
                        hard_failures += 1;
                    }
                }
            }
        }
    }

    let reclaim_outcome = process_reclaim_batches(
        &rpc,
        &rpc_url,
        &signer,
        me,
        tx_version,
        reclaim_candidates,
        &reclaim_only.iter().map(Pubkey::to_string).collect(),
        dry_run,
        confirm_timeout,
    )
    .await;
    let reclaimed = reclaim_outcome.acted;
    acted += reclaim_outcome.acted;
    hard_failures += reclaim_outcome.failures;
    for lease in reclaim_leases {
        lease.release().await;
    }

    info!(
        acted,
        skipped,
        hard_failures,
        total = addresses.len() + v2_addresses.len(),
        reclaim_only = reclaim_only.len(),
        dry_run,
        "close-channels summary"
    );
    Ok(CloseChannelsMetrics {
        outcome: if dry_run {
            RunOutcome::DryRun
        } else {
            RunOutcome::from_failures(hard_failures)
        },
        // An operator's explicit list is maintenance, not a picture of the
        // fee payer's backlog.
        awaiting_reclaim: automatic_discovery.then_some(awaiting_reclaim),
        reclaimed,
        skipped,
        failures: hard_failures,
        duration_seconds: 0.0,
    })
}

/// Whether a closed channel the legacy path may not settle can have its
/// rent reclaimed without a session snapshot.
#[derive(Debug, PartialEq, Eq)]
enum ReclaimOnly {
    Reclaim,
    AnotherOperatorsRent,
    /// The session record is not yet sealed: reclaiming now would remove the
    /// account before settle-sessions records the close, leaving its row
    /// unsealed for good.
    AwaitingSealedRecord,
}

/// `record_sealed` is `None` when the channel has no session record, as for
/// x402 `upto`, whose rent can be reclaimed as soon as it is distributed.
fn reclaim_only_eligibility(rent_is_ours: bool, record_sealed: Option<bool>) -> ReclaimOnly {
    if !rent_is_ours {
        return ReclaimOnly::AnotherOperatorsRent;
    }
    match record_sealed {
        None | Some(true) => ReclaimOnly::Reclaim,
        Some(false) => ReclaimOnly::AwaitingSealedRecord,
    }
}

enum ChannelOutcome {
    Acted { steps: usize },
    Skipped { reason: String },
    Reclaim { instructions: Vec<Instruction> },
}

#[allow(clippy::too_many_arguments)]
async fn process_channel(
    rpc: &RpcClient,
    rpc_url: &str,
    signer: &Arc<dyn TransactionSigner>,
    me: Pubkey,
    tx_version: TxVersion,
    address: Pubkey,
    treasury_owner: &Pubkey,
    now: i64,
    current_slot: u64,
    dry_run: bool,
    confirm_timeout: Duration,
) -> Result<ChannelOutcome, JobError> {
    let Some(decoded) = channel::fetch_channel(rpc, rpc_url, &address).await? else {
        return Ok(ChannelOutcome::Skipped {
            reason: "not a live Channel account (wrong owner/discriminator/size, or tombstoned)"
                .into(),
        });
    };

    let status = decoded.channel.status;
    let payer = decoded.payer();
    let payee = decoded.payee();
    info!(
        channel = %address,
        status,
        payer = %payer,
        payee = %payee,
        mint = %decoded.mint(),
        deposit = decoded.channel.deposit,
        grace_period = decoded.channel.grace_period,
        closure_started_at = decoded.channel.closure_started_at,
        "decoded channel"
    );

    // Build the ordered list of steps to run this invocation.
    let steps = plan_steps(
        rpc,
        rpc_url,
        &decoded,
        me,
        treasury_owner,
        now,
        current_slot,
    )
    .await?;

    if steps.len() == 1 && steps[0].kind == StepKind::Reclaim {
        let step = steps
            .into_iter()
            .next()
            .expect("single reclaim step was checked");
        log_planned_step(&address, &step);
        return Ok(ChannelOutcome::Reclaim {
            instructions: step.instructions,
        });
    }

    let mut ran = 0usize;
    for step in &steps {
        log_planned_step(&address, step);
        if dry_run {
            continue;
        }
        let sig = build_sign_send(rpc, rpc_url, signer, me, tx_version, &step.instructions).await?;
        rpc.confirm_signature(rpc_url, &sig.to_string(), confirm_timeout)
            .await?;
        info!(
            channel = %address,
            step = step.kind.label(),
            signature = %sig,
            "step confirmed"
        );
        ran += 1;
    }

    if steps.is_empty() {
        Ok(ChannelOutcome::Skipped {
            reason: "no advancing action available this run".into(),
        })
    } else {
        Ok(ChannelOutcome::Acted {
            steps: if dry_run { steps.len() } else { ran },
        })
    }
}

/// Run the adaptive state machine and return the ordered instruction steps.
///
/// A "step" is one transaction. We keep `seal` + `distribute` as separate
/// transactions so the second only applies to state the first produced — and
/// so a dry-run can log each with its own derived accounts.
async fn plan_steps(
    rpc: &RpcClient,
    rpc_url: &str,
    decoded: &DecodedChannel,
    me: Pubkey,
    treasury_owner: &Pubkey,
    now: i64,
    current_slot: u64,
) -> Result<Vec<PlannedStep>, JobError> {
    let address = decoded.address;
    let payer = decoded.payer();
    let payee = decoded.payee();
    let mint = decoded.mint();
    let token_program = channel::resolve_token_program(rpc, rpc_url, &mint).await?;

    let mut steps = Vec::new();

    match decoded.channel.status {
        STATUS_OPEN => {
            if me == payee {
                warn!(
                    channel = %address,
                    "refusing to seal an open payee channel without Redis voucher state; use settle-sessions"
                );
            } else if me == payer {
                steps.push(PlannedStep {
                    kind: StepKind::RequestClose,
                    instructions: vec![channel::build_request_close_ix(&address, &payer)],
                    effect: "start the close grace window (a later run seals after grace)".into(),
                });
            } else {
                info!(channel = %address, "cannot advance (not payer/payee)");
            }
        }
        STATUS_CLOSING => {
            let deadline = decoded.close_deadline();
            if now >= deadline {
                steps.push(PlannedStep {
                    kind: StepKind::Seal,
                    instructions: vec![channel::build_seal_ix(&address)],
                    effect: "permissionlessly seal the channel (grace elapsed)".into(),
                });
                steps.extend(
                    build_distribute_step(
                        rpc,
                        rpc_url,
                        decoded,
                        &me,
                        treasury_owner,
                        &token_program,
                    )
                    .await?,
                );
            } else {
                info!(
                    channel = %address,
                    deadline,
                    now,
                    "grace not elapsed, retry after deadline"
                );
            }
        }
        STATUS_SEALED => {
            steps.extend(
                build_distribute_step(rpc, rpc_url, decoded, &me, treasury_owner, &token_program)
                    .await?,
            );
        }
        STATUS_DISTRIBUTED => {
            let reclaim_slot = decoded
                .open_slot()
                .saturating_add(pay_kit::core::payment_channels::OPEN_SLOT_WINDOW)
                .saturating_add(1);
            if current_slot >= reclaim_slot {
                steps.push(PlannedStep {
                    kind: StepKind::Reclaim,
                    instructions: vec![channel::build_reclaim_ix(&address, &decoded.rent_payer())],
                    effect: format!(
                        "deallocate the distributed channel PDA and return rent to {}",
                        decoded.rent_payer()
                    ),
                });
            } else {
                info!(
                    channel = %address,
                    current_slot,
                    reclaim_slot,
                    "channel rent reclaim is not unlocked yet"
                );
            }
        }
        other => {
            warn!(channel = %address, status = other, "unknown channel status; skipping");
        }
    }

    Ok(steps)
}

/// Build the `distribute` step, recovering + verifying the distribution
/// preimage from the channel's open transaction first. When a refund is due,
/// a missing payer refund account is recreated only when the payer itself
/// runs the job; any other operator would fund rent the payer reclaims by
/// closing it again, so the step waits for the payer instead. An account
/// that exists but cannot take the refund (frozen, reassigned, carrying an
/// extension) always waits: the program would forfeit the refund.
async fn build_distribute_step(
    rpc: &RpcClient,
    rpc_url: &str,
    decoded: &DecodedChannel,
    fee_payer: &Pubkey,
    treasury_owner: &Pubkey,
    token_program: &Pubkey,
) -> Result<Option<PlannedStep>, JobError> {
    let mut instructions = Vec::new();
    // Planned only for a channel sealed (now, or by the preceding step) at
    // its current settlement; one that refunds nothing never waits.
    let stage = channel::DistributeStage::Sealed {
        settled: decoded.channel.settlement.settled,
    };
    if let channel::RefundAccount::Unpayable { reason, missing } = channel::payer_refund_account(
        rpc,
        rpc_url,
        decoded,
        token_program,
        &pay_kit::core::payment_channels::default_program_id(),
        stage,
    )
    .await?
    {
        // Only a missing account can be repaired here, and only at the
        // payer's own expense.
        if !missing || *fee_payer != decoded.payer() {
            warn!(
                channel = %decoded.address,
                reason,
                "payer refund account cannot take the refund; distribution waits for the payer"
            );
            return Ok(None);
        }
        instructions.push(channel::payer_funded_refund_account_ix(
            decoded,
            token_program,
        ));
    }
    let preimage = channel::recover_distribution_preimage(rpc, rpc_url, decoded).await?;
    let recipients = preimage.recipients.len();
    let (ix, accounts) =
        channel::build_distribute_ix(decoded, treasury_owner, token_program, &preimage);
    info!(
        channel = %decoded.address,
        recipients,
        channel_ata = %accounts.channel_ata,
        payer_ata = %accounts.payer_ata,
        payee_ata = %accounts.payee_ata,
        treasury_ata = %accounts.treasury_ata,
        recipient_atas = ?accounts.recipient_atas,
        "distribute accounts derived"
    );
    instructions.push(ix);
    Ok(Some(PlannedStep {
        kind: StepKind::Distribute,
        instructions,
        effect: format!("refund payer + pay {recipients} recipient(s) + tombstone channel"),
    }))
}

#[derive(Default)]
struct ReclaimBatchOutcome {
    acted: usize,
    failures: usize,
}

fn pack_reclaim_candidates(
    version: TxVersion,
    candidates: Vec<ChannelInstructionGroup>,
    fee_payer: &Pubkey,
) -> Vec<Vec<ChannelInstructionGroup>> {
    let max_operations = pay_kit::core::payment_channels::max_reclaims_per_tx(version);
    let mut batches = Vec::new();
    let mut current = Vec::new();

    for candidate in candidates {
        let mut proposed: Vec<Instruction> = current
            .iter()
            .flat_map(|group: &ChannelInstructionGroup| group.instructions.iter().cloned())
            .collect();
        proposed.extend(candidate.instructions.iter().cloned());

        // `tx_size` alone is insufficient for V1: a transaction can fit in
        // 4 KiB while exceeding the format's 64-static-account ceiling.
        let fits = current.len() < max_operations
            && pay_kit::core::tx::build_unsigned(
                version,
                fee_payer,
                &proposed,
                solana_hash::Hash::default(),
                None,
            )
            .is_ok();
        if !fits && !current.is_empty() {
            batches.push(std::mem::take(&mut current));
        }
        current.push(candidate);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

#[allow(clippy::too_many_arguments)]
async fn process_reclaim_batches(
    rpc: &RpcClient,
    rpc_url: &str,
    signer: &Arc<dyn TransactionSigner>,
    fee_payer: Pubkey,
    tx_version: TxVersion,
    candidates: Vec<ChannelInstructionGroup>,
    reclaim_only: &std::collections::HashSet<String>,
    dry_run: bool,
    confirm_timeout: Duration,
) -> ReclaimBatchOutcome {
    let mut outcome = ReclaimBatchOutcome::default();

    for group in pack_reclaim_candidates(tx_version, candidates, &fee_payer) {
        let mut verified = Vec::new();
        for candidate in group {
            // Every reclaim-only plan is rebuilt from a fresh fetch right
            // before it is sent, whatever program it targets.
            if reclaim_only.contains(&candidate.channel_id)
                || candidate
                    .instructions
                    .iter()
                    .any(|ix| ix.program_id.to_bytes() == rent_recovery::PROGRAM_ID.to_bytes())
            {
                let fresh = async {
                    let address = candidate
                        .channel_id
                        .parse()
                        .map_err(|_| JobError::InvalidAddress(candidate.channel_id.clone()))?;
                    let slot = rpc.get_slot(rpc_url).await?;
                    rent_recovery::fetch_plan(rpc, rpc_url, &address, &fee_payer, slot).await
                }
                .await;
                match fresh {
                    Ok(Some(instruction)) => verified.push(ChannelInstructionGroup {
                        channel_id: candidate.channel_id,
                        instructions: vec![instruction],
                    }),
                    Ok(None) => {}
                    Err(error) => {
                        outcome.failures += 1;
                        warn!(channel = %candidate.channel_id, %error, "reclaim preflight rejected");
                    }
                }
            } else {
                verified.push(candidate);
            }
        }
        if verified.is_empty() {
            continue;
        }
        let group = verified;
        let channels: Vec<_> = group
            .iter()
            .map(|candidate| candidate.channel_id.clone())
            .collect();
        let channel_count = channels.len();
        let instructions: Vec<_> = group
            .into_iter()
            .flat_map(|candidate| candidate.instructions)
            .collect();
        let max_tx_bytes = tx_version.limits().max_bytes;
        let serialized_size =
            tx_size(tx_version, &instructions, &fee_payer, None).unwrap_or(usize::MAX);

        if serialized_size > max_tx_bytes {
            outcome.failures += channel_count;
            error!(
                channels = ?channels,
                channel_count,
                tx_bytes = serialized_size,
                max_tx_bytes,
                "reclaim batch exceeds Solana transaction size"
            );
            continue;
        }

        if dry_run {
            outcome.acted += channel_count;
            info!(
                channels = ?channels,
                channel_count,
                instructions = instructions.len(),
                tx_bytes = serialized_size,
                "planned reclaim batch"
            );
            continue;
        }

        let result = async {
            let signature =
                build_sign_send(rpc, rpc_url, signer, fee_payer, tx_version, &instructions).await?;
            rpc.confirm_signature(rpc_url, &signature.to_string(), confirm_timeout)
                .await?;
            Ok::<_, JobError>(signature)
        }
        .await;

        match result {
            Ok(signature) => {
                outcome.acted += channel_count;
                info!(
                    channels = ?channels,
                    channel_count,
                    instructions = instructions.len(),
                    tx_bytes = serialized_size,
                    %signature,
                    "reclaim batch confirmed"
                );
            }
            Err(error) => {
                outcome.failures += channel_count;
                error!(
                    channels = ?channels,
                    channel_count,
                    instructions = instructions.len(),
                    tx_bytes = serialized_size,
                    %error,
                    "reclaim batch failed"
                );
            }
        }
    }

    outcome
}

/// Build a FRESH transaction (fee payer = KMS pubkey), sign the message with
/// the async KMS signer, serialize, and broadcast. Mirrors pay-api's
/// `co_sign_and_broadcast` but constructs the tx from scratch.
async fn build_sign_send(
    rpc: &RpcClient,
    rpc_url: &str,
    signer: &Arc<dyn TransactionSigner>,
    fee_payer: Pubkey,
    tx_version: TxVersion,
    instructions: &[Instruction],
) -> Result<Signature, JobError> {
    let blockhash_b58 = rpc.get_latest_blockhash(rpc_url).await?;
    let mut blockhash_arr = [0u8; 32];
    five8::decode_32(&blockhash_b58, &mut blockhash_arr)
        .map_err(|e| JobError::TxBuild(format!("blockhash decode: {e}")))?;

    let mut tx = pay_kit::core::tx::build_unsigned(
        tx_version,
        &fee_payer,
        instructions,
        solana_message::Hash::from(blockhash_arr),
        None,
    )
    .map_err(|e| JobError::TxBuild(e.to_string()))?;

    // Fee payer occupies signature slot 0. There may be additional required
    // signers (payer/payee) — but for KMS-operator flows the fee payer is the
    // only signer we hold, so any other required signer means the step isn't
    // one we can complete. Guard against silently sending a half-signed tx.
    let required = tx.message.header().num_required_signatures as usize;
    if required != 1 {
        return Err(JobError::TxBuild(format!(
            "transaction requires {required} signatures but only the fee payer (KMS) is available"
        )));
    }

    pay_kit::core::signing::cosign_versioned_fee_payer(signer.as_ref(), &fee_payer, &mut tx)
        .await
        .map_err(|_| JobError::Signing)?;

    let tx_b64 = pay_kit::core::tx::encode(&tx).map_err(|e| JobError::TxBuild(e.to_string()))?;
    let sig_str = rpc.send_raw_transaction(rpc_url, &tx_b64).await?;
    Signature::from_str(&sig_str).map_err(|_| JobError::TxBuild("malformed signature".into()))
}

fn log_planned_step(address: &Pubkey, step: &PlannedStep) {
    let programs: Vec<String> = step
        .instructions
        .iter()
        .map(|ix| ix.program_id.to_string())
        .collect();
    let account_count: usize = step.instructions.iter().map(|ix| ix.accounts.len()).sum();
    info!(
        channel = %address,
        step = step.kind.label(),
        instructions = step.instructions.len(),
        accounts = account_count,
        programs = ?programs,
        effect = %step.effect,
        "planned step"
    );
}

fn parse_dry_run() -> bool {
    match std::env::var("DRY_RUN") {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            // Only an explicit falsey value disables dry-run.
            !matches!(v.as_str(), "false" | "0" | "no" | "off")
        }
        // Unset → dry-run.
        Err(_) => true,
    }
}

fn parse_channel_addresses() -> Result<Option<Vec<Pubkey>>, JobError> {
    let raw = std::env::var("CHANNEL_ADDRESSES").unwrap_or_default();
    let mut out = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let pk = Pubkey::from_str(part).map_err(|_| JobError::InvalidAddress(part.to_string()))?;
        out.push(pk);
    }
    if out.is_empty() {
        return Ok(None);
    }
    Ok(Some(out))
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

/// Redact any `api-key=` query param from an RPC URL before logging.
fn redact(url: &str) -> String {
    match url.split_once("api-key=") {
        Some((head, _)) => format!("{head}api-key=***"),
        None => url.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reclaim_waits_for_a_bound_session_to_record_its_close() {
        // x402 `upto` keeps no session record: reclaim once distributed.
        assert_eq!(reclaim_only_eligibility(true, None), ReclaimOnly::Reclaim);
        // A bound session already recorded as sealed is done.
        assert_eq!(
            reclaim_only_eligibility(true, Some(true)),
            ReclaimOnly::Reclaim
        );
        // Distributed on-chain but not yet sealed in Redis: settle-sessions
        // must record the close first, or the row stays unsealed for good.
        assert_eq!(
            reclaim_only_eligibility(true, Some(false)),
            ReclaimOnly::AwaitingSealedRecord
        );
        // Another operator's rent is never ours, whatever the record says.
        for record in [None, Some(true), Some(false)] {
            assert_eq!(
                reclaim_only_eligibility(false, record),
                ReclaimOnly::AnotherOperatorsRent
            );
        }
    }

    /// A sealed v1 channel with an empty distribution plan: `deposit` held,
    /// `settled` settled.
    fn sealed_channel(deposit: u64, settled: u64) -> DecodedChannel {
        use pay_kit::generated::payment_channels::generated::{
            accounts::Channel, types::SettlementWatermarks,
        };
        let address = |tag| payment_channels::to_address(&pubkey(tag, 0));
        DecodedChannel {
            address: pubkey(9, 0),
            channel: Channel {
                discriminator: 1,
                version: 1,
                bump: 1,
                status: STATUS_SEALED,
                salt: 0,
                deposit,
                settlement: SettlementWatermarks {
                    settled,
                    payout_watermark: 0,
                },
                closure_started_at: 1,
                payer_withdrawn_at: 0,
                grace_period: 0,
                distribution_hash: payment_channels::distribution_hash(&[]),
                payer: address(3),
                payee: address(4),
                authorized_signer: address(5),
                mint: address(6),
                rent_payer: address(4),
                open_slot: 1,
            },
        }
    }

    #[tokio::test]
    async fn a_distribute_that_refunds_nothing_skips_the_closed_refund_account() {
        use axum::{Json, Router, routing::post};
        // Every account read is null: the payer's refund account is closed.
        let app = Router::new().route(
            "/",
            post(|Json(request): Json<serde_json::Value>| async move {
                assert_eq!(request["method"], "getMultipleAccounts");
                Json(serde_json::json!({
                    "jsonrpc": "2.0", "id": request["id"],
                    "result": {"context": {"slot": 1}, "value": [null]}
                }))
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let rpc = RpcClient::new(Duration::from_secs(5)).unwrap();
        let operator = pubkey(4, 0);
        let token = pay_api_core::ata::SPL_TOKEN_PROGRAM_ID;
        let step = |channel: DecodedChannel| {
            let (rpc, url) = (&rpc, url.clone());
            async move {
                build_distribute_step(rpc, &url, &channel, &operator, &pubkey(7, 0), &token)
                    .await
                    .unwrap()
            }
        };

        // Fully spent: distribute refunds nothing and never reads the account.
        let planned = step(sealed_channel(300, 300))
            .await
            .expect("distribute step");
        assert!(planned.kind == StepKind::Distribute);
        assert_eq!(planned.instructions.len(), 1, "no account create");

        // Positive control: headroom is refunded, so the step waits.
        assert!(step(sealed_channel(1_000, 300)).await.is_none());
        server.abort();
    }

    fn pubkey(tag: u8, index: usize) -> Pubkey {
        let mut bytes = [0_u8; 32];
        bytes[0] = tag;
        bytes[1..9].copy_from_slice(&(index as u64).to_le_bytes());
        Pubkey::new_from_array(bytes)
    }

    fn reclaim_candidate(index: usize, rent_payer: &Pubkey) -> ChannelInstructionGroup {
        let channel_id = pubkey(1, index);
        ChannelInstructionGroup {
            channel_id: channel_id.to_string(),
            instructions: vec![channel::build_reclaim_ix(&channel_id, rent_payer)],
        }
    }

    #[test]
    fn two_reclaims_share_one_transaction() {
        let fee_payer = pubkey(2, 0);
        let candidates = (0..2)
            .map(|index| reclaim_candidate(index, &fee_payer))
            .collect();

        let groups = pack_reclaim_candidates(TxVersion::V0, candidates, &fee_payer);

        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].len(), 2);
    }

    #[test]
    fn reclaim_batches_use_the_operation_specific_cap() {
        let fee_payer = pubkey(2, 0);
        let candidates = (0..=pay_kit::core::payment_channels::MAX_RECLAIMS_PER_TX)
            .map(|index| reclaim_candidate(index, &fee_payer))
            .collect();

        let groups = pack_reclaim_candidates(TxVersion::V0, candidates, &fee_payer);
        let group_sizes: Vec<_> = groups.iter().map(Vec::len).collect();

        assert_eq!(
            group_sizes,
            vec![pay_kit::core::payment_channels::MAX_RECLAIMS_PER_TX, 1]
        );
        for group in groups {
            let instructions: Vec<_> = group
                .into_iter()
                .flat_map(|candidate| candidate.instructions)
                .collect();
            assert!(
                tx_size(TxVersion::V0, &instructions, &fee_payer, None).unwrap()
                    <= TxVersion::V0.limits().max_bytes
            );
        }
    }

    #[test]
    fn varying_rent_payers_are_still_byte_bounded() {
        let fee_payer = pubkey(2, 0);
        let candidates = (0..pay_kit::core::payment_channels::MAX_RECLAIMS_PER_TX)
            .map(|index| {
                let rent_payer = pubkey(3, index);
                reclaim_candidate(index, &rent_payer)
            })
            .collect();

        let groups = pack_reclaim_candidates(TxVersion::V0, candidates, &fee_payer);

        assert!(groups.len() > 1);
        for group in groups {
            let instructions: Vec<_> = group
                .into_iter()
                .flat_map(|candidate| candidate.instructions)
                .collect();
            assert!(
                tx_size(TxVersion::V0, &instructions, &fee_payer, None).unwrap()
                    <= TxVersion::V0.limits().max_bytes
            );
        }
    }

    #[test]
    fn v1_reclaims_with_distinct_rent_payers_respect_all_wire_limits() {
        let fee_payer = pubkey(2, 0);
        let candidates = (0..pay_kit::core::payment_channels::MAX_RECLAIMS_PER_TX_V1)
            .map(|index| reclaim_candidate(index, &pubkey(3, index)))
            .collect();

        let groups = pack_reclaim_candidates(TxVersion::V1, candidates, &fee_payer);

        assert!(groups.len() > 1);
        assert_eq!(groups.iter().map(Vec::len).sum::<usize>(), 62);
        for group in groups {
            let instructions: Vec<_> = group
                .into_iter()
                .flat_map(|candidate| candidate.instructions)
                .collect();
            pay_kit::core::tx::build_unsigned(
                TxVersion::V1,
                &fee_payer,
                &instructions,
                solana_hash::Hash::default(),
                None,
            )
            .unwrap();
        }
    }
}
