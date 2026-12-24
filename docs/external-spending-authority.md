# External spending authority for Pay MCP

Pay embedders can optionally consult a runtime spending policy after the SDK has
selected a real payment offer and before Pay starts its signing path. This is an
additive policy check. It does not replace wallet approval or YAML permissions,
and does not provide signature custody, settlement accounting or controlled egress.

## Configure from trusted host context

Override the default `PayContext::spending_authority` method and return an
`authority::AuthorityBinding` with a trusted caller ID and an implementation of
`SpendingAuthority`. The default returns `None`; existing contexts, `pay mcp`,
wallets and YAML permission files keep their current behavior. No external app,
service or additional wallet is required for existing users.

The first extension is programmatic. This PR adds no command runner, HTTP client,
CLI flag or new YAML field. A host can implement a provider using its existing
local IPC or authenticated policy client. Provider failures must remain errors;
an enabled host must not return `None` when its policy service is unavailable.
`None` means deliberately disabled, never unavailable.

```rust,ignore
use std::sync::Arc;
use pay_mcp::{CallScope, CurlReach, PayContext};
use pay_mcp::authority::{AuthorityBinding, SpendingAuthority};
use rmcp::service::{RequestContext, RoleServer};

struct ConnectionContext {
    existing: Arc<dyn PayContext>,
    // Set by the operator/authenticated host, not clientInfo or tool input.
    caller_id: String,
    authority: Arc<dyn SpendingAuthority>,
}
impl PayContext for ConnectionContext {
    fn scope(&self, call: &RequestContext<RoleServer>)
        -> Result<CallScope, rmcp::ErrorData> {
        self.existing.scope(call)
    }
    fn curl_reach(&self, call: &RequestContext<RoleServer>) -> CurlReach {
        self.existing.curl_reach(call)
    }
    fn spending_authority(&self, _: &RequestContext<RoleServer>)
        -> Result<Option<AuthorityBinding>, rmcp::ErrorData> {
        Ok(Some(AuthorityBinding::new(
            self.caller_id.clone(), self.authority.clone(),
        )))
    }
}
```

Use one fixed caller per authenticated connection, or derive it from the host's
existing authenticated request mapping. MCP `clientInfo.name` is not identity
proof. The provider and its endpoint are trusted configuration, never tool args.
This is application trust configuration, not protection against a hostile process
that controls Pay's code, environment or host configuration.

## Request and decision

When enabled, `curl` requires `operation_id` (1–128 ASCII letters/digits or `-_.:`).
It remains caller-supplied correlation input, not proof of approval. The trusted
caller ID scopes it; a random server-generated `attempt_id` distinguishes attempts
across connection/process lifetimes.

`SpendingAuthority::authorize(SpendRequest)` returns a nonblocking future resolving
to `AuthorityDecision::Allow`, `Deny`, `RejectBeforeExecution`, or opaque
`AuthorityUnavailable`. `RejectBeforeExecution` is an explicit provider guarantee
that rejection occurred before any durable/economic side effect (including purchase,
reservation, execution provenance, signing or transaction creation). Pay returns
`REJECTED_BEFORE_EXECUTION` without wallet approval or paid HTTP. Only this verdict
permits retrying the same caller/operation/immutable request with a new attempt ID.
Pay cannot prove the absence of provider side effects; an incorrect or dishonest
verdict is a provider contract violation. Generic `Deny` remains fenced.
The default deadline is five seconds, configurable to a nonzero duration <=60s.
Deny, provider error, deadline expiry and configuration failure never fall back to
wallet signing. The future must cooperate with cancellation and must not block
its executor thread. Cancellation cannot undo external provider side effects.

An external provider can return this verdict through a trusted adapter.
Enable the mapping only when the provider explicitly supports the guarantee
above. For example, an HTTP adapter could require both
`"decision": "reject_before_execution"` and `"unavailable": false` in an
authenticated, successful response. A missing or contradictory field, transport
error or timeout must leave the operation claimed. An ordinary rejection must
never turn into a safe retry. The Rust trait leaves the transport to the host.

## Mapping the selected offer

The provider receives the following fields.

- operation/attempt IDs and trusted caller ID;
- frozen method, URL, normalized headers and snapshotted body bytes;
- atomic amount as a decimal integer string, canonical asset/network/recipient;
- the effective Pay execution-network slug;
- the SDK's full canonical accepted offer (including relevant extra fields).

Read the requested URL from `request.url`. The SDK carries resource metadata
separately from `accepted`. For a selected v2 exact offer, the following pairs
must agree byte for byte.

| SpendRequest field | Selected offer field |
| --- | --- |
| `amount_atomic` | `accepted.amount` |
| `asset` | `accepted.asset` |
| `recipient` | `accepted.payTo` |
| `network` | `accepted.network` |

Keep the amount as a decimal string. Pay checks the unsigned 64-bit range
and preserves the original digits. Do not use floating point, fall back to
`maxAmountRequired`, or infer the unit from a display label. For split
payments, `recipient` names the primary payee and `amount_atomic` is the
total. A provider applying recipient policy must also check every split
in `accepted.extra.splits` or decline offers it cannot evaluate.

Compare network identifiers within the same representation. For example,
`network` can be `solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp` while
`execution_network` is `mainnet`. Use Pay's cluster resolution, including
its local sandbox detection. A conflicting cluster or host override stops
the request before provider consultation.

This is the same request and SDK-decoded offer subsequently used by the original
builder. The callback receives an owned snapshot and cannot rewrite them. It is
not the signed transaction, and does not cryptographically attest what the signer
ultimately signs. Policy implementations must evaluate all relevant facts, not
merchant-supplied description text. Snapshots can contain sensitive application
input: do not log them or forward them to untrusted endpoints.

## Ordering and supported path

`curl` input/body snapshot → connection replay guard → original unpaid fetch and
SDK challenge selection → existing YAML permissions → external authority → existing
hardware/account preparation and wallet-approval/sign/build → existing paid retry
and response interpretation.

The first wired path is Solana x402 V2 exact. Unpaid/free responses do not consult
spending policy. Other classified payment schemes, mixed MPP-preferred offers,
x402 V1 and SIWX signing fail closed when enabled. This PR does not add protocols.

Enabled requests cannot supply Authorization, Cookie, x402 payment or sign-in
headers; stored authenticate/session credentials are not pre-attached. Duplicate
case-insensitive header names are rejected. Neither the probe nor paid retry
follows redirects. An interactive wallet switch is refused instead of applying a
previous decision to a different account. These opt-in restrictions keep other
execution paths from bypassing the check. Disabled mode keeps the old behavior.

### YAML permissions remain independent

The current upstream base normalizes canonical Mainnet CAIP-2 quotes for the
existing YAML permission checks. Authority mode preserves that behavior: an
over-budget quote is rejected before consulting the provider, while an allowed
quote still requires an explicit external-authority allow. The integration tests
exercise both gates with canonical quotes, without adding a `cluster` alias or
rewriting merchant terms.

## Idempotency and recovery limits

A bounded, mutex-protected connection-local guard claims `(caller_id, operation_id)`
before any HTTP. The immutable request fingerprint remains bound for the entire
connection lifetime, including after `RejectBeforeExecution`. Changed request bytes
always return `OPERATION_CONFLICT` before another probe or authority call.

Each entry is either `Claimed(attempt_id)` or `Retryable`. First start atomically
claims a fresh attempt ID. Concurrent identical calls return
`OPERATION_ALREADY_STARTED`. Only the current attempt owner's explicit
`RejectBeforeExecution` transitions the entry to `Retryable`; the next identical
call atomically claims a new attempt ID. A stale attempt cannot release a newer
claim. No entry is removed. The 1,024-entry limit never evicts old fingerprints;
retrying an existing retryable operation does not consume another entry.

All other provider outcomes retain the claim: generic Deny, Allow (including later
execution failure), unavailable, timeout, malformed response and runtime errors.
Cancellation or a lost response does not itself make an operation retryable. If
Pay never receives a provider verdict (including transport failure, a lost provider
response, or cancellation before a verdict is obtained), the claim stays fenced.
An unpaid/free response or failure before consultation also retains its claim.

Only a `RejectBeforeExecution` actually received and processed by Pay releases the
current claim. An already-running blocking worker can still receive that verdict
after the outer MCP call is cancelled. Once Pay processes the explicit safe
rejection, cancellation of the MCP client or loss of the rejection response on its
way back to that client does not make the provider outcome unknown again: the
operation remains Retryable. Retryability depends on the provider verdict, not on
MCP response delivery.

This is a connection-local policy replay guard, not an economic ledger, cached-result
replay, durable purchase recovery, or exactly-once payment. It resets on restart.
Providers needing cross-process durability must implement their own durable
idempotency, atomically binding caller + operation to immutable request and offer
facts and fencing attempts. Only a prior explicit no-side-effect rejection may
permit a new attempt; uncertain or committed attempts require denial/reconciliation.
A retried probe can select a new offer, which the provider must evaluate again.
Changing operation IDs also requires the provider's own cumulative budget enforcement.

There is no result/receipt callback or original-payment query in this PR. An allow
is not proof of payment, settlement or delivery. A lost ACK, SDK error or timeout
after signing cannot justify a fresh purchase. Providers reserving budgets must
remain conservative until future authoritative outcome/reconciliation interfaces
can account for the original attempt.

## Controlled Execution remains separate

After allow, Pay still receives valid credentials and starts the paid HTTP request.
A later revocation/Pause cannot revoke that decision or those credentials here.
This PR does **not** implement a last-send gate, unique signer/gate ownership,
signed-evidence persistence, durable submission markers, crash-safe Unknown
reconciliation, or exactly-once accounting. These are blockers for a deployment
requiring strong Pause/custody guarantees, not guarantees provided by this hook.

A later Controlled Execution contract must retain effective credentials and final
HTTP start in a trusted boundary, re-check Pause/generation at that boundary, persist
original evidence/attempts before egress, expose non-consumable handles and safe
results, and reconcile the same transaction after crash/lost ACK. It must also
supply durable ownership/fencing and authoritative outcomes. It should reuse the
SDK and may build on a separate pay-kit unsigned-prepare proposal; this PR has no
such dependency and does not change pay-kit's pin or API.
