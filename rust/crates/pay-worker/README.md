# pay-worker

Operator maintenance jobs for pay-kit payment-channel deployments.

The crate ships two binaries:

- **`close-channels`** handles explicit maintenance and scheduled rent reclaim.
- **`settle-sessions`** reconciles both durable MPP-session and x402
  batch-settlement channels. Sessions push watermarks and close on idle;
  batch channels claim, pay out, finalize forced closes, and reclaim rent.

`close-channels` closes a list of on-chain payment channels (the MPP payment-channels program,
`CHNLxYvVA28MJP9PrFuDXccuoGXAx7jBacfLEkahyGsX`) by driving each through the
program's adaptive state machine, signing with a GCP-KMS-backed fee payer.

It reuses `pay-api-core` (RPC client, on-chain `Channel` decode, ATA
derivation) and pay-kit's generated instruction builders, so there is no
hand-copied program logic or account layout.

## Safety

- **`DRY_RUN` defaults to `true`.** With dry-run on (the default), the job does
  everything EXCEPT sign and broadcast: it fetches + decodes each channel,
  plans the instruction(s), derives all accounts, and logs the expected effect.
- A transaction is only signed and sent when **`DRY_RUN=false`** is explicitly
  set. Any other value (unset, `true`, `1`, garbage) keeps dry-run on.
- Always run a dry-run first and read the plan before setting `DRY_RUN=false`.
- The V1 `close-channels` path requires an existing, unbound session record before
  it settles, seals or distributes a channel when Redis is configured. Missing,
  malformed, or deployment-bound ownership is not permission to adopt a channel
  discovered on-chain. Live runs require Redis; a dry-run without Redis cannot
  establish ownership.
- Rent has one narrow exception: an already-`Distributed` channel whose
  immutable rent payer is the configured fee-payer signer is reclaimed without a
  session record. This covers V1 channels on every network, including the one
  channel x402 `upto` settles per request and bound session channels, and
  atomic V2 charges on `devnet` or `localnet`. `reclaim` is permissionless,
  allowed only after `open_slot + 1500`, and pays only the recorded rent payer,
  so this path moves no stablecoins; it cannot seal, distribute, fund, or settle
  a channel.

## Environment variables

| Var | Required | Default | Purpose |
| --- | --- | --- | --- |
| `CHANNEL_ADDRESSES` | no | empty | Comma-separated base58 channel pubkeys. Empty scans the fee payer's on-chain `Distributed` channels for rent reclaim. |
| `NETWORK` | no | `mainnet` | Selects the RPC + treasury. `mainnet` and `sandbox` have defaults; `devnet` or `localnet` require `RPC_URL` or a `JOBS_NETWORKS__*__RPC_URL` override and enable V2 rent recovery. |
| `RPC_URL` | no | per-network YAML | Overrides the RPC URL for the active network (Helius, etc.). |
| `DRY_RUN` | no | `true` | `false` to actually sign + broadcast. Anything else = dry-run. |
| `PAY_API_SEND__FEE_PAYER__KEY_NAME` | prod | — | GCP KMS key resource name of the fee payer. |
| `PAY_API_SEND__FEE_PAYER__PUBKEY` | prod | — | Base58 pubkey of that KMS key. |
| `LOCAL_FEE_PAYER_PRIVATE_KEY` | local | — | Escape hatch: base58 secret key or `[1,2,…]` keypair JSON. Signs in-process, bypassing KMS. |
| `RUST_LOG` | no | `info` | `tracing` env-filter (e.g. `pay_worker=debug`). |
| `PAY_MPP_REDIS_URL` | one settlement store | — | MPP Redis URL shared with the gateway. At least this or `PAY_X402_REDIS_URL` is required. |
| `PAY_MPP_REDIS_PREFIX` | no | `pay:session:v1:` | MPP session channel key namespace. |
| `PAY_MPP_FINALIZED_RETENTION_SECONDS` | no | `604800` (7 days) | Retain a fully finalized MPP session record for reconciliation/debugging before Redis expires it. |
| `PAY_SESSION_REDIS_URL` | no | — | Legacy fallback for `PAY_MPP_REDIS_URL`. |
| `PAY_SESSION_REDIS_PREFIX` | no | — | Legacy fallback for `PAY_MPP_REDIS_PREFIX`. |
| `PAY_SESSION_FINALIZED_RETENTION_SECONDS` | no | — | Legacy fallback for `PAY_MPP_FINALIZED_RETENTION_SECONDS`. |
| `PAY_X402_REDIS_URL` | no | MPP Redis URL | x402 Redis URL shared with the gateway. |
| `PAY_X402_REDIS_PREFIX` | no | `pay:batch:v1:` on mainnet, `pay:batch:v1:<network>:` otherwise (`sandbox` uses `localnet`) | x402 batch channel key namespace; must match the gateway, which namespaces batch channels per network. |
| `PAY_X402_SETTLE_ACTIVE_CHANNELS` | no | `false` | Include active channels with positive off-chain watermarks in every worker run. Keep false for idle-only production reconciliation; enable it for an explicitly scheduled full-fleet sweep. |
| `PAY_X402_DISTRIBUTION_THRESHOLD_BASE_UNITS` | no | unset | Per-channel claimed-but-undistributed token balance that triggers distribution from an open channel. Must be greater than zero. Unset keeps intermediate claims in escrow; closing and sealed channels are still finalized regardless. |
| `PAY_X402_SETTLEMENT_MAX_IDLE_SECONDS` | no | `300` | Settle a positive residual after the channel has remained untouched for this long. Closing and sealed channels are never deferred. |
| `PAY_X402_SNAPSHOT_MAX_AGE_SECS` | no | `30` | Maximum age of the cached on-chain state before the worker refreshes it, including fully settled channels that may have been closed directly on-chain. Must be greater than zero. |
| `PAY_X402_RECONCILIATION_CONCURRENCY` | no | `64` | Maximum concurrent x402 on-chain reconciliation plans. Work is streamed through this bound rather than spawned all at once. |
| `SETTLEMENT_LOCK_TTL_SECONDS` | no | `300` | TTL for each scheme's independent reconciliation lease. |
| `RUN_ONCE` | no | `true` | Keep one-shot behavior for manual Cloud Run Job executions. Set to `false` for the continuous worker. |
| `SETTLEMENT_INTERVAL_SECONDS` | no | `10` | Delay between complete MPP and x402 reconciliation sweeps when `RUN_ONCE=false`. Set this to `240` for a four-minute x402 settlement clock. |
| `PAY_RESOURCE_CLEANUP_DRIVERS` | yes | — | Comma-separated cleanup drivers for every resource-backed service: `google-cloud-functions`, `gcp-firestore`, `google-cloud-scheduler`, or exactly `none` when no service leases resources to channels. Unset, empty, unknown or duplicate entries fail startup instead of silently leaking resources. |
| `PAY_RESOURCE_CLEANUP_INTERVAL_SECONDS` | no | `60` | Minimum delay between provider cleanup scans for one channel. |
| `PAY_RESOURCE_CLEANUP_QUIET_SECONDS` | no | `7200` | Repeated-empty-scan window before the Redis retry anchor may be removed. |

The fee-payer keys intentionally share pay-api's `send.fee_payer.*` env names so
a single Doppler config drives both. Job-specific overrides use the `JOBS_`
prefix (e.g. `JOBS_TREASURY_OWNER`, `JOBS_NETWORKS__SANDBOX__RPC_URL`), applied
on top of `config/default.yaml`.

The treasury owner defaults to pay-kit's deployed-program value for the active
cluster; devnet and mainnet intentionally differ. Set `JOBS_TREASURY_OWNER`
only for a custom payment-channels deployment.

`me` below = the fee-payer / KMS signer pubkey.

## Adaptive close logic

For each channel address the job fetches + borsh-decodes the on-chain `Channel`.
If the account isn't a live channel (wrong owner, not a decodable `Channel`,
e.g. a tombstone / `ClosedChannel`), it logs and skips. Otherwise:

- **OPEN**
  - `me == payee` → `settle_and_seal` (`has_voucher = 0`, no voucher), then
    treat as sealed and `distribute` (separate tx).
  - `me == payer` → `request_close` (starts the grace window only; a later run
    seals after the grace period elapses).
  - otherwise → log "cannot advance (not payer/payee)" and skip.
- **CLOSING**
  - deadline = `closure_started_at + grace_period`. If `now >= deadline` →
    `seal` (permissionless), then `distribute`.
  - else → log "grace not elapsed, retry after `<deadline>`" and skip.
- **SEALED** → `distribute` (permissionless; refunds payer, pays recipients,
  and either deallocates the channel or leaves it `Distributed` until its slot
  reclaim gate).
- **DISTRIBUTED** → once `current_slot > open_slot + 1500`, permissionlessly
  `reclaim` the PDA rent to its channel-bound rent payer.

With `CHANNEL_ADDRESSES` empty, the job uses a filtered `getProgramAccounts`
scan to discover only `Distributed` channels. It plans every unlocked reclaim
before broadcasting, then packs them using reclaim's operation-specific cap
and the serialized 1,232-byte transaction limit. Channels sharing the KMS rent
payer can fit up to 28 reclaim instructions in one legacy transaction; batches
with different rent payers are automatically smaller when their additional
account keys consume the available bytes. The deployer schedules the active
sweep on a cadence longer than the expected job runtime to avoid overlapping
executions. The Redis lease also rejects an overlapping run, so reclaim work
survives proxy restarts and does not depend on an in-process timer.

### Distributed channel rent

Scheduled rent recovery runs when `CHANNEL_ADDRESSES` is empty. It finds the
fee payer's `Distributed` V1 channels on every network, and on `devnet` or
`localnet` its atomic V2 charges too; configure `RPC_URL` and the same
fee-payer signer that sponsored the channels. Start with `DRY_RUN=true`. Live runs still
require `PAY_MPP_REDIS_URL` (or `PAY_SESSION_REDIS_URL`) for reclaim leases.
Explicit address maintenance remains V1-only.

The job scans the V1 program `CHNLxYvVA28MJP9PrFuDXccuoGXAx7jBacfLEkahyGsX` and,
where enabled, the canonical V2 program
`CHNLxBtXw7VPqd5GMcbtVoEbn4ehyaSoiHj56Ao5sWkJ`, with RPC account-size and
configured rent-payer filters. The shared RPC wrapper supports one memcmp filter,
so the worker checks `Distributed` status locally. It verifies owner, layout, version,
callback guard, status, rent payer, and `current_slot > open_slot + 1500` on a
fresh account fetch under the lease and again before each reclaim batch.
Closed accounts are skipped. Reclaim uses the existing native instruction,
invokes no hooks, and shares the existing transaction-size bounds and dry-run
behavior. No V2 discovery runs on `mainnet`, `sandbox`, or other network labels.

Non-reclaim state-machine steps remain separate transactions because later
steps depend on state produced by earlier ones. Each transaction uses the KMS
pubkey as fee payer, a freshly fetched blockhash, and the async KMS
`SolanaSigner`, then is sent and polled to `confirmed`. Planning errors remain
isolated per channel; a failed atomic reclaim transaction marks every channel
in that batch as failed and the job continues with later batches. When not in
dry-run, any hard failure makes the process exit non-zero.

## Durable channel settlement

`settle-sessions` takes a separate Redis lease per scheme so a rolling
deployment or manual execution cannot duplicate work while unrelated session
and batch namespaces can progress independently.

For legacy MPP sessions it cursor-scans the session namespace, skips sealed and
pull-mode records, and fetches every candidate channel from Solana. If a
push-channel account is absent, the worker deletes its Redis record only once a
finalized read past `open_slot + OPEN_SLOT_WINDOW` (or the program's closed
tombstone) proves it gone, and after resource cleanup completes. For active
channels it submits a voucher only when the stored cumulative amount is
strictly greater than the on-chain watermark. For idle channels it atomically
claims the still-due Redis deadline, settles the latest voucher, seals, and
distributes the channel.

The same sweep garbage-collects provider resources leased to an MPP channel
once it is terminal: sealed or distributed on-chain, sealed in Redis after a
confirmed close, or proven absent. A close request alone never triggers
cleanup, since its transaction can still fail. Compute functions,
schedule triggers, and managed document stores carry a one-way hash of the
verified channel ID. Cleanup is provider-driver based and retry-safe. The
store-backed close deadline prevents cleanup racing a top-up. The
worker retains the Redis record as its retry anchor and requires a configurable
quiet window of repeated empty scans before declaring cleanup complete; this
prevents an accepted asynchronous deployment from appearing after one empty
scan and escaping collection.

For x402 batch settlement it uses the same one-fetch/one-candidate pipeline:
claim every newer stored voucher and distribute the delta committed by the
channel's on-chain distribution hash, finalize payer-forced closes after their
grace period, then reclaim eligible channel rent. No duplicate payout setting
is needed in the worker—the opening transaction is recovered and checked
against that hash before a distribution is built. `DRY_RUN=true` builds and
reports these candidates without submitting them.

Deployed as one continuously-running instance reconciling on an interval (see
`RUN_ONCE` / `SETTLEMENT_INTERVAL_SECONDS`); a one-shot invocation is also
available for manual diagnostics. Proxy instances persist request-start
activity and vouchers; they do not own a lifecycle clock when configured with
the durable Redis store.

### Deployment-bound sessions (rollout guarded)

The workspace pins the coordinated pay-kit binding/recovery APIs at
`4c29fba423d94dbb088147ba47533d54034812bb`, the merged pay-kit `main` commit.
Locked tests use that revision without local overrides. Production enablement
remains guarded; local tests are not evidence of deployed settlement.

The worker restores `SessionConfigSnapshot` from each durable binding and
checks its ordered payout against the immutable deployment policy. It does
not resolve the current policy or require the deployment to still exist.
Changes to price, recipients, or deployment availability cannot rewrite an
already-funded channel's terms. The stored program owner, mint, payee,
authorized signer, open slot, and distribution hash must match chain state.
Malformed or unsupported bindings stop that channel's reconciliation.

Pending opens are selected from the raw store scan and passed to pay-kit's
`resume_pending_open` before the active binding guard. No client retry or
current-policy lookup triggers this recovery. Dry-run leaves pending opens
unchanged. Uncertain or failed recovery retains the record; the worker does
not infer that a missing account proves an opening transaction cannot land.
Attempts retired by finalized expiry reconciliation retain a terminal tombstone
and are skipped before restoration or chain operations.

Unbound pending opens carry no session configuration, so the worker cannot
build a `SessionServer` to resume them, and it never broadcasts them. It calls
pay-kit's `retire_unfunded_open` instead, which proves the open dead from the
stored intent alone: a version-2 intent with a recorded `finalized_valid_at`
and signature, a later finalized bank that reports the blockhash invalid, and,
at that bank, no channel account and no successful signature. A proven open
gets pay-kit's terminal tombstone; the worker then starts the finalized-record
TTL so Redis drops it, and retries that on a later scan if it fails. Every
other pending open is left unchanged and counted in
`pay_jobs_settle_sessions_pending_opens`, not in `failures`; retirements are
counted in `pay_jobs_settle_sessions_opens_retired`. A dry run retires
nothing, because pay-kit's proof ends in its own guarded write. A pending open
never reaches the idle-close claim: it has nothing on-chain to close, and its
reservation never expires, so the claim would always be refused.

Bound closes use the same atomic `claim_close` transition as request capacity
reservations. An active reservation or another worker's live close lease
prevents closure. Close ownership renews every one-third of
`SETTLEMENT_LOCK_TTL_SECONDS` and is checked again before submission.
Expired ownership can be reclaimed after a crash; beginning closure
permanently blocks new request reservations.
Verified on-chain Closing/Sealed state requests reconciliation independently of
the idle deadline. The guarded direct submission path rechecks ownership and
the current payout instructions before each send, including retries. It cannot
recall an already submitted transaction or provide atomic Redis/on-chain fencing.

Bound records never enter fleet resource cleanup, static batch settlement, or
`close-channels` settlement. Once a bound channel is `Distributed`, only its
rent is reclaimed, by the reclaim-only path above. Their final ownership
records are retained without the legacy finalized-record TTL. This prevents
later chain discovery from treating an expired bound row as legacy, but means
durable storage grows with channel count; a tombstone-retention policy for
those records is still required.

If an ownership row is missing, restore the original validated record from a
trusted durable backup, including binding, snapshot, pending intent, and
accounting watermarks. Then run `settle-sessions` with dry-run enabled and
review the result. Do not fabricate a legacy row, remove binding metadata, or
copy today's policy onto an old channel to bypass the guard. Chain-only legacy
orphan reclamation is deliberately blocked when ownership cannot be proven.

The optional Redis CAS test uses a disposable server supplied through
`PAY_WORKER_TEST_REDIS_URL`. From `rust/`, with the coordinated dependency
available:

```sh
cargo test -p pay-worker --bin settle-sessions \
  redis_cas_reservation_close_and_external_job_retries -- --ignored
```

It exercises concurrent request reservation and close claims, lease renewal,
external-job contention, and takeover after expiry against Redis's real CAS.

### Provider metadata reconciliation

`reconcile-resources` is a separate one-shot command. It constructs only the
selected provider drivers; it does not initialize Redis, chain RPC, a signer,
wallet resolution, or the financial settlement runtime.

For Google policy cleanup, configure:

| Environment | Requirement |
| --- | --- |
| `PAY_RESOURCE_CLEANUP_DRIVERS` | `google-cloud-functions` |
| `COMPUTE_GOOGLE_PROJECT` | Project containing the managed functions |
| `COMPUTE_GOOGLE_REGION` | Policy region; must match the compute service |
| `COMPUTE_GATEWAY_DOMAIN` | Gateway domain; must match the stored policy identities |
| `COMPUTE_PAYMENT_POLICY_DATABASE` | Explicit named Firestore database, never `(default)` |
| `DRY_RUN` | Defaults to `true`; only exact `false` enables mutation |

The driver's ordinary deletion path retires policies before requesting provider
deletion. The orphan hook handles out-of-band deletion and interrupted cleanup.
It retains tombstones for seven days after verified absence or replacement,
then rechecks provider state and uses Firestore CAS for physical reclamation.
Provider errors are not absence evidence. Existing bound Redis records remain
under the financial retention rules above.

The bounded sweep stores progress in `pay_compute_policy_reconciliation`, separate
from `pay_compute_payment_policies`. Dry runs write neither collection. Failed
records are logged and produce a failed job for retry, while progress through
other records is preserved.

The gateway infrastructure provides an independently enabled ten-minute schedule
with a dedicated service account. Manual executions remain dry-run by default.
Only provider lookup and named-database credentials are needed; do not supply
wallet proofs, Redis URLs, KMS keys, or chain RPC secrets to this job.

### Distribution preimage recovery

`distribute` needs the full distribution plan (`count || entries`), but only its
`sha256` hash is stored on-chain. The job recovers the preimage from the
channel's **open** (creation) transaction:

1. `getSignaturesForAddress(channel)`, paginated, keeping only successful
   transactions in the slots an open can land in
   (`open_slot ..= open_slot + OPEN_SLOT_WINDOW`). Anyone can mention the PDA
   before it exists, so the oldest mention is not assumed to be the open.
2. Oldest first, `getTransaction(sig, base64)` is decoded and accepted only if
   an instruction is the payment-channels `open` that names this channel and
   whose own accounts and arguments derive its PDA
   (`payment_channels::decode_open_for_channel`). Anything else is skipped;
   exhausting the candidates is `OpenTxNotFound`.
3. The preimage is the borsh encoding of the open's `recipients`
   (`count || entries`, each entry `recipient(32) || bps(2 LE)`), exactly the
   `DistributeArgs.recipients` vector.
4. The recipient-ATA remaining-accounts tail = `ATA(recipient, mint, token_program)`
   per entry, in order.
5. Sanity check: `sha256(preimage) == channel.distribution_hash` before sending.
   On mismatch (or if the open tx can't be found/decoded) the `distribute` step
   is skipped with a clear error rather than broadcasting a doomed tx.

The empty-plan case works naturally: `count = 0` → preimage = the 4 bytes
`00 00 00 00`, no recipient ATAs, hash = `sha256([0,0,0,0])`.

### Derived accounts

- escrow ATA = `ATA(channel, mint, token_program)`
- payer ATA = `ATA(payer, mint, token_program)`
- payee ATA = `ATA(payee, mint, token_program)`
- treasury ATA = `ATA(treasury_owner, mint, token_program)` — `treasury_owner`
  defaults to `Cs2zdfUNonRdRGsiZUQQLdTxzxVvJZmgiX2mpLYKuEqP` (mainnet), config
  overridable via `JOBS_TREASURY_OWNER`.
- token program resolved from the mint account's owner (SPL Token vs Token-2022).
- `event_authority` = PDA(`["event_authority"]`, program); `self_program` = the
  payment-channels program id.

## Example invocations

Dry-run first (SAFE — nothing is signed or sent):

```bash
cd rust/crates/pay-worker
CHANNEL_ADDRESSES="Chan1...,Chan2..." \
NETWORK=mainnet \
  cargo run --release --bin close-channels
# or, from rust/: just close-channels
```

With a specific RPC and verbose logs (still dry-run):

```bash
RPC_URL="https://mainnet.helius-rpc.com/?api-key=..." \
RUST_LOG="pay_worker=debug,info" \
CHANNEL_ADDRESSES="Chan1..." \
  cargo run --release --bin close-channels
```

Real run (BROADCASTS — only after reviewing the dry-run plan). Prefer Doppler so
the KMS fee-payer config is injected:

```bash
DRY_RUN=false \
CHANNEL_ADDRESSES="Chan1...,Chan2..." \
  doppler run -- cargo run --release --bin close-channels
```

Local signing (sandbox / surfnet, no GCP):

```bash
NETWORK=sandbox \
DRY_RUN=false \
LOCAL_FEE_PAYER_PRIVATE_KEY="[12,34,...]" \
CHANNEL_ADDRESSES="Chan1..." \
  cargo run --release --bin close-channels
```

## Deploy

This crate produces the `close-channels` and `settle-sessions` binaries; its
`Dockerfile` here builds the image (context is `rust/`, since pay-worker is a
workspace member):

```bash
cd rust
just docker-build-pay-worker
```

Actual deployment (Cloud Run Job/service, scheduling, Redis, runtime service
account) is managed by the operator's Terraform stack, which pulls this image
from Artifact Registry. Refer to the deployment repository's runbook for the
deploy flow, including how to trigger `close-channels` via `gcloud run jobs
execute`.

## Limitations / TODOs

- Every action's transaction must be signable by the fee payer alone: the job
  builds the tx with the KMS pubkey in signature slot 0 and refuses to broadcast
  any tx that requires more than one signature. `distribute`, `seal`, and
  `settle_and_seal` (with the operator as payee) fit this; `request_close`
  and `withdraw_payer` require the *payer's* signature, so those paths only
  advance when the operator KMS key IS the payer. A future improvement could
  add partial-signing / multi-signer support.
- `distribute` is skipped (never sent) if the open tx can't be located/decoded
  or the recovered preimage's hash doesn't match `distribution_hash`.
- No compute-budget / priority-fee instructions are added; add them if channels
  need higher landing priority under congestion.
