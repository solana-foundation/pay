# ADR 0003: pay-connect durable state and revocation

Status: accepted · Living design
Updated: 2026-12-15

## Scope and concepts

pay-connect (`rust/crates/connect`) is the hosted wallet behind `mcp.pay.sh`:
the OAuth 2.1 server and `/connect` endpoint MCP hosts connect to, the CLI link
flow, and the Privy-backed tenant bindings. This theme covers where its state
lives, how a connection is revoked, and the connections API a user manages
them with. Deployment is in `agent-gateway` (`docs/pay-connect-infra.md`).
It answered on `connect.pay.sh/mcp` until that origin went to the connect web
app, the only origin where passkeys work.

| Concept | Meaning |
| --- | --- |
| Subject | Who a credential acts for: `sub_…` (a Privy user), `guest_…`, or `tok_…` (a static token). |
| Grant | One connection the user approved: an MCP host's OAuth *family* (every access and refresh token rotated from one code) or one CLI token. |
| Epoch | A random value per subject, recorded in each credential. Replacing it ends every grant of the subject. |
| Tombstone | A record that a family or a login session is revoked, checked on every use. |
| Binding | A subject's wallet: provider, wallet id, address, spending policy. |

## Current design and rationale

**One durable store, Redis.** Every table that used to live in process
memory — OAuth clients, pending authorizations, codes, tokens; CLI links,
codes, tokens; tenant bindings; guest link tickets; sign-outs — lives in a
dedicated Memorystore instance (`store::redis::RedisBackend`). A deploy no
longer disconnects every host, and the browser cookie key and subject
bindings survive restarts. `PAY_CONNECT_STORE_URL` has no default: production
names Redis, local runs ask for `memory://` explicitly.

The previous design (hosted-connector.md, decision 11) kept this state in
bounded in-process maps on the grounds that it was short-lived. In practice
refresh tokens live 30 days and CLI tokens 90, so every deploy logged every
user out, and Privy sign-outs were forgotten on restart (compensated by
refusing every token older than the process).

**Two layers.** `store::Backend` is a handful of atomic primitives over bytes
(get, set with absolute expiry, set-if-absent, get-and-delete, delete, a
capped scored set, a fixed-window counter). `store::Kv` stores typed records
through it. The memory backend implements the same primitives with the same
expiry rules on an injectable clock, and `store/conformance.rs` runs one
suite against both, so unit tests exercise the production logic.

**Sealed records.** `Kv` encrypts every value with AES-256-GCM (`ring`) under
a key derived by HKDF from `PAY_CONNECT_SECRET`, with the storage key name as
associated data: a record cannot be read, forged, or moved to another key.
Token and code keys are SHA-256 hashes of the secret value. A rotation keeps
the old secret in `PAY_CONNECT_SECRET_PREVIOUS` for 90 days; records and
cookies are written with the new key and read with either.

**Bindings never store signing credentials.** A `TenantRecord` carries the
Privy app secret and authorization key, identical for every tenant. The
stored form (`StoredTenant`) omits them; `TenantRegistry::get` attaches the
operator credentials from this process's configuration. The store never
holds the key that signs for every wallet.

**Revocation is checked at use, not enforced by deletion.** Each credential
records its subject, epoch, family and login session.
`grants::Grants::is_live` reads the subject's epoch, the family tombstone,
the session tombstone and the guest's adopted session in one batched read.
A revocation writes a tombstone or replaces the epoch; deletes afterwards are
garbage collection. A token minted concurrently with a revocation is minted
dead, so there is no window to close with locks.

| Action | Effect |
| --- | --- |
| Revoke one connection (`revoke_family`) | Family tombstone (90 days). |
| Revoke a subject (`revoke_subject`) | New epoch: every grant and pending code of the subject ends. Used when a wallet changes owner and for revoke-all. |
| Sign out a Privy session | Session tombstone: refuses the session's cookie approvals, Privy tokens, codes and tokens, in every process. |
| Sign out everywhere | Per-subject floor: every login session proven before it is refused. |
| `/oauth/revoke` (RFC 7009) | Family tombstone; answers 503 when the store cannot record it, so the client retries. |

**Browser cookies are continuations, not logins.** pay-connect's cookies
(`__Host-pay_subject`, `__Host-pay_guest`, `__Host-pay_link` over HTTPS; bare
names only on plain-HTTP local runs) are signed and HttpOnly, and the
`__Host-` prefix stops any sibling `*.pay.sh` host from setting or widening
them. A cookie-only approve finishes only the request a signed-in approval
parked for funding, in the same login session, within that request's
lifetime (`require_continuation`); every other approve needs the Privy
bearer. The pages' `/api/*` routes are merged after the CORS layer, so only
the pages app's server-side proxy can call them.

**Connections API** (`connections.rs`), behind a verified Privy bearer (a
cookie alone is not enough): `GET /api/connections` lists the live grants of
every subject on the caller's wallet; `POST /api/connections/{id}/revoke`
ends one; `POST /api/connections/revoke-all` ends all and signs out every
browser. A listed `id` is a hash of the family, because the family id is part
of every refresh token. The connect web app serves the page at `connect.pay.sh/connections`.

## End-to-end flow

1. A host authorizes: `/oauth/authorize` writes a pending request (30 min,
   rate-capped globally and per IP at the load balancer).
2. The user approves on pay.sh: the code (10 min) records the subject's
   current epoch and the Privy session.
3. `/oauth/token` takes the code (get-and-delete, so it is single-use), checks
   it is live, and issues a pair into a new family indexed under the subject
   (at most 32; the oldest is revoked to make room).
4. Each `/connect` request authenticates the access token, checks liveness, and
   loads the binding, seeding today's spend for the wallet in this process
   before any tool can pay.
5. Refresh takes the refresh token and issues a new pair into the same
   family; a rotated-out token presented again revokes the family.

## Dependencies and extension boundaries

- `redis` 0.32 with rustls; Memorystore's per-instance CA is pinned
  (`PAY_CONNECT_STORE_CA_PEM`). The instance must use `noeviction`: pay-connect
  checks it where `CONFIG` is allowed, Terraform pins it on Memorystore.
- `ring` for AES-GCM and HKDF (already in the tree through rustls).
- Privy for identity; `Privy::authenticate` takes the `Grants` it checks
  sessions against, so no caller can skip the sign-out check.

## Implementation map

| Concern | Path |
| --- | --- |
| Backends, sealing, configuration | `rust/crates/connect/src/store/` |
| Liveness, revocation, grant index | `rust/crates/connect/src/grants.rs` |
| OAuth store and handlers | `rust/crates/connect/src/oauth.rs` |
| CLI links and tokens | `rust/crates/connect/src/cli.rs` |
| Bindings, link tickets, MCP tenant resolution | `rust/crates/connect/src/tenants.rs` |
| Connections API | `rust/crates/connect/src/connections.rs` |
| Bearer middleware | `rust/crates/connect/src/mcp.rs` |

## Verification

- `cargo test -p pay-connect`: the conformance suite runs against a
  throwaway `redis-server` when installed (CI installs it), and every OAuth,
  CLI, tenant and Privy test runs on the memory backend.
- Restart: a second `AppState` over the same store keeps tokens and the
  browser cookie valid.

## Trade-offs and gaps

- **Single instance still.** MCP sessions live in the process that opened
  them (rmcp's in-memory session manager), and the daily spend cap is an
  in-process ledger seeded from the chain once per process. Two instances
  would each allow a full day. Moving the ledger into the store and the MCP
  sessions to a shared manager (or stateless mode) is what lifts the limit.
- **Write access to Redis can un-revoke.** Sealing stops forgery, not
  deletion of a tombstone. The instance is private, authenticated and
  TLS-only for that reason.
- **Restoring a snapshot revives revocations made after it.** The runbook in
  agent-gateway rotates `PAY_CONNECT_SECRET` without the previous value after
  any restore.
- **First rollout** refuses Privy tokens issued before it (sign-outs made
  before then were never stored), and disconnects hosts one last time.
- **No user-set limits yet.** The connections page revokes; changing the
  $1/$10 default policy or approving recipients is still to do.
