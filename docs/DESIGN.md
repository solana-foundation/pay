# Design

## Redemption work limits

`pay-api` validates the redemption code and destination before initializing
the fee-payer signer. Each replica admits four redemption requests at once.
Excess requests receive HTTP 503 with `Retry-After: 30`, without waiting.

Legacy deduplication scans only history before the configured Redis rollout
signature. Each replica caches complete results for configured codes, including
verified prior payouts and codes absent from that frozen history. The cache
cannot grow beyond the configured code set. A cached absence still requires the
existing atomic Redis claim before any payout.

A replica runs at most one legacy scan at once, with no waiting queue.
Cold scans start at most once per second and have a ten-second deadline.
Each code retains the cursor of its last fully verified legacy page. A later
attempt resumes there, so bounded scans can eventually cover large histories.
Cancellation during a page repeats that page. Cursors are bounded by the
configured code set and are cleared on restart with the result cache.
Failed scans back off for thirty seconds. Cancellation also leaves a cooldown.
Cached results remain usable during the cooldown. These limits are shared
across codes but are local to a replica. Restarts clear the cache.

Redis claims retain their existing reconciliation and payout-safety rules.
We do not cancel a payout workflow on the legacy scan deadline. That deadline
only covers the read-only history scan.

The fleet still requires edge rate limiting and a maximum replica count.
These application limits do not prevent distributed denial of service.
Exhausting the per-attempt page cap still fails closed; later attempts
continue scanning after the cooldown. See [ADR 0001](adr/0001-bound-redemption-history-work.md).
