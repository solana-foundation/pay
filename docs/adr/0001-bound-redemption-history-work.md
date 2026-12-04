# ADR 0001: Bound redemption history work per replica

Status: superseded by 0002

## Context

Repeated valid-code requests can each trigger multiple Helius pages and RPC
verification calls before claiming the code in Redis. A page-cap failure can
be retried indefinitely. Per-IP edge throttling alone does not bound this work
when callers use different source addresses.

## Decision

We cache complete frozen-history results and bound scan admission, duration
and retry frequency per replica. We also bound concurrent redemption handlers.
[Design](../DESIGN.md#redemption-work-limits) specifies the limits.

We preserve Redis as the authority for post-rollout payouts. We never interpret
a failed, incomplete or cancelled scan as proof that a code is unused.

## Consequences

Repeated requests for a checked code perform no legacy-history calls.
Different codes share one cold-scan budget. Cache memory is bounded by the
configured codes. Cache state is lost on restart, and fleet-wide work scales
with the replica count.

A durable offline legacy index could remove request-time scans entirely.
It requires a verified complete backfill and an operational migration.
This change bounds the existing path without introducing that migration.
