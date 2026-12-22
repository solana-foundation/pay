# ADR 0002: Index legacy redemptions before readiness

Status: proposed

## Context

Production has 57 legacy history pages. Request-scoped scans with an eight-page
budget could not complete. Per-code progress still required repeated activation
attempts and disappeared on restart. A health response did not establish that
activation was usable.

## Decision

We build one shared Redis index for the configured active codes before the
server opens its listener. Verified pages checkpoint atomically under a lease.
Requests read the completed index and retain the existing payout claim protocol.

This supersedes the request-scoped history strategy in
[ADR 0001](0001-bound-redemption-history-work.md).
[Design](../DESIGN.md#redemption-work-limits) specifies limits and recovery.

## Consequences

The first deployment pays the scan cost. Other replicas reuse its durable result.
A cold index delays readiness instead of returning scan errors to users.
Changing the indexed configuration creates a new index.
Redis loss requires rebuilding; incomplete state never proves a code unused.

A separate indexer job could isolate readiness from the initial scan. Startup
indexing uses the existing deployment and credentials without introducing a
second production workload.
