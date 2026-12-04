# Design

## Redemption work limits

Each replica admits four redemption requests at once. We reject invalid codes
and destinations before initializing a signer. Excess requests receive HTTP 503
with Retry-After: 30.

Before opening the HTTP listener, pay-api initializes a durable legacy index in
Redis. It walks history strictly before the configured Redis rollout signature.
All active codes are indexed in one traversal. Each candidate memo must pass the
existing trusted-RPC payout verification.

The index namespace binds the wallet, network, mint, token program, rollout
signature and sorted active code set. Codes appear only as hashes in Redis.
Changing those inputs builds a new index. A completed index has no expiry.

A thirty-second Redis lease admits one page writer across replicas. Each page
has a twenty-second deadline and a four-MiB response limit. Each verified transaction and its cursor commit atomically while the writer
still owns the lease. Only the end of a fully checked final page publishes the
completion marker. A page deadline retains its verified transaction checkpoints,
so dense pages resume rather than restart after interruption.
Initialization is bounded to 180 seconds and 4096 iterations, including lease
waits. A failed startup resumes its checkpoint on the next attempt.

Requests perform a bounded Redis lookup. They do not call the history provider.
Only a completed index proves a code absent. Missing index state or Redis failure
fails closed. The existing atomic payout claim and reconciliation still run
after the legacy lookup, so the index cannot authorize duplicate new payouts.

Deployment must allow at least 180 seconds for startup plus application setup.
Cloud Run keeps traffic on the previous revision until the new one is ready.
If Redis loses index state, restart replicas to rebuild it before serving
activation again. Edge rate limits and replica limits remain necessary.

See [ADR 0002](adr/0002-index-legacy-redemptions-before-readiness.md).

## Prompt cache billing

`pay_core::token_usage::TokenCounts` normalizes provider usage before pricing.
The prompt total includes cache reads and writes. Anthropic reports these beside
`input_tokens`; OpenAI and Gemini include them in their prompt totals. Gemini
tool prompt tokens count as input and thinking tokens count as output.

Paywall token dimensions may price `cache_read`, `cache_write`, and
`cache_write_1h` separately. Unpriced cache buckets remain charged at the input
rate. One-hour writes use `cache_write` when that is the only write dimension.
Every prompt token belongs to exactly one billable bucket. Context-length tiers
still use the whole prompt. Invalid cache dimensions, including custom usage
meters that cannot preserve this partition, fail configuration validation.

CLI and Connect token rates accept optional `cache_read` and `cache_write`
prices per million tokens. Existing `in` and `out` configurations remain valid.
The inline form is `model=in/out[/cache_read[/cache_write]]`.
Buffered settlement, streaming observation, and Connect earnings share the
normalizer. Estimated output counts remain telemetry and are not treated as
provider-reported usage for final settlement.
