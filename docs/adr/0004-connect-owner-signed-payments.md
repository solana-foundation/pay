# ADR 0004: Hosted wallets are signed for by their owner

Status: accepted · Living design
Updated: 2026-12-18

## Scope and concepts

pay-connect hosts a wallet for each user of the MCP connector and of a linked
`pay` CLI. This theme covers who can sign for such a wallet, and how a payment
gets signed. State and revocation are [ADR 0003](0003-connect-durable-state-and-revocation.md).

| Term | Meaning |
| --- | --- |
| Hosted wallet | A user's Privy embedded Solana wallet, created in their browser on connect.pay.sh. pay-connect knows its address. |
| Owner | The user. The only signer on the wallet. |
| Approval | One payment waiting for the owner's signature: the transaction, the wallet, the app that asked, an expiry. |
| Inspection | Reading a transaction's bytes and refusing anything that is not a plain payment. |

## Current design and rationale

**pay-connect holds nothing that can sign.** Until 2026-12-15 it created each
wallet with its own key quorum as an additional signer and kept that quorum's
authorization key, so it could sign under a $1 a call, $10 a day policy.
Whoever obtained that key and the app secret could call Privy directly and
sign for every hosted wallet, past pay-connect's policy. That path is removed:
there is no authorization key, no signer id, and pay-connect makes no write
to Privy. The app secret is used to read a user and their wallet.

**Every payment is signed by its owner, on connect.pay.sh.** A tool call or a
CLI command that needs to pay does not get a signature from pay-connect. It
gets an approval, and waits.

**A wallet with any other signer is not hosted.** `Privy::solana_wallet`
reports whether the wallet lists a signer besides its owner
(`owner_is_sole_signer`). If it does, sign-in answers
`signer_must_be_removed` and the page removes it with the owner's consent.
A user with no wallet is answered `wallet_required`; pay-connect creates none.

**Only plain payments can be approved** (`approval/inspect.rs`). A transaction
is stored for approval only if it is legacy or version 0 with no address
table, the wallet is a read-only required signer and not the fee payer, no
other signer has signed yet, and every instruction is one of:

- a compute-unit limit or price, once each;
- one memo naming no account;
- creation of an associated token account that the wallet does not fund;
- `TransferChecked` (Token or Token-2022), four accounts, authorized by the
  wallet, out of the wallet's own associated token account.

Anything else refuses the whole transaction: an unknown program, a System
transfer, `Approve`, `SetAuthority`, `CloseAccount`, a transfer hook, a
multisig. The page on connect.pay.sh decodes the same bytes with its own
decoder (`pay-web-ui`, `apps/connect/src/lib/transaction.ts`) and shows what
it found; where the two differ, this one is the stricter.

**The owner signs the transaction exactly as it was built.** Nothing in the
message changes after inspection, the recent blockhash included. A payee can
pin the blockhash: an MPP charge challenge carries `recentBlockhash`, and
pay-kit's verifier refuses a transaction over any other
(`mpp/server/charge.rs`, "Transaction does not use the challenged
blockhash"). An approval therefore lives 50 seconds (`APPROVAL_TTL`): a
blockhash is accepted for about 60, and the signed payment still has to
reach its payee and land. An earlier design put a fresh blockhash in when
the page was about to sign, to give the owner five minutes; every charge
with a pinned blockhash was then refused by its payee.

**A signature is checked where it is accepted and again where it is used.**
`Approvals::sign` accepts it only if it verifies over the stored
transaction's message under the wallet's key. `apply_signature`, the last
step before a payment leaves, inspects the transaction again, requires the
signed message to be that transaction's own, byte for byte, and verifies
the signature once more. The CLI repeats that check on what pay-connect returns
(`pay-core`, `remote/payconnect.rs`), so pay-connect cannot hand it a
signature over another payment.

**What is refused on a hosted wallet.** Raw message signatures (sign-in
proofs, session vouchers), recurring authorities, sessions and subscriptions:
none is a single transaction the owner can read. Version 1 transactions, and
any payment where the wallet would pay the network fee.

## End-to-end flow

Through the MCP connector:

1. A tool call reaches `CloudContext::scope`, which builds one
   `OwnerSigner` for the call and registers it as the signer of the tenant's
   account (`pay-core`, the `delegated` backend). For a Claude connection
   the scope also limits `curl` to APIs in Pay's catalog
   ([ADR 0005](0005-connector-distribution.md)); any other URL is refused
   before a payment is built.
2. pay builds the payment. Its approval gate (`OwnerApproval`) accepts a
   single payment and records what it is for; everything else is refused
   before anything is built.
3. `OwnerSigner::sign_transaction` stores the approval
   (`Approvals::create`, after inspection) and, when the client supports MCP
   URL elicitation, sends `https://connect.pay.sh/a/<id>`. A client that
   declines the link has refused the payment. A client without URL
   elicitation (Grok Bot, observed 2026-12-16) gets the link in the tool's
   answer instead: the `curl` handler runs the call in a task and races it
   against `ApprovalPolicy::early_answer`; when the signer announces the
   approval it answers at once with a Markdown link and the approval id,
   and the task keeps waiting (`pay_mcp::detached`). The agent then calls
   `get_payment_result` with the id, which waits up to 55 seconds for the
   decision and returns the original request's response to the same
   wallet only. The owner can also find the payment on connect.pay.sh's
   home page.
4. The page (signed-in owner, `/api/approvals/*`) fetches the transaction
   (`POST …/prepare`), decodes, shows, signs with the wallet, and posts the
   signature.
5. The waiting call, which polls the store, applies the signature and
   continues the payment. After 50 seconds without a decision it fails
   and names the link.
6. The accepted signature also files the payment in the wallet's activity
   (`approval::history`): the app, pay's summary and the transfers read from
   the transaction, kept 29 days (so data received from an agent is kept
   under 30), at most 200 per wallet, the oldest dropped first. `GET
   /api/payments` lists them for the signed-in owner. Every start runs
   `history::apply_retention` in the background, which re-files each record
   under the current retention and deletes those past it, so a shorter
   retention also applies to records written before it. A record means the
   owner approved; settlement happens at the payee afterwards and is not
   tracked here. Failing to file it never fails the signature.

Through the CLI: `POST /v1/wallets/{wallet}/sign-transaction` answers `202`
with the approval's id and page. The CLI prints the link and polls
`GET /v1/wallets/{wallet}/approvals/{id}` until it returns the signed
transaction.

## Dependencies and extension boundaries

- Privy for identity and custody. Whether Privy enforces a passkey on every
  wallet signature server-side, and whether the app secret alone can reach
  a wallet with no additional signer, are not verified; see Trade-offs.
- The page on connect.pay.sh, in `pay-web-ui`.
- Adding an instruction to the allowlist means adding it in two places: the
  inspector here and the decoder in the page.

## Implementation map

| Piece | Where |
| --- | --- |
| Inspection | `rust/crates/connect/src/approval/inspect.rs` |
| Approval store, `apply_signature` | `rust/crates/connect/src/approval/mod.rs` |
| Signer and gate for a tool call | `rust/crates/connect/src/approval/signer.rs` |
| Approval API for the page | `rust/crates/connect/src/approval/routes.rs` |
| Approved-payment activity | `rust/crates/connect/src/approval/history.rs` |
| CLI signing endpoints | `rust/crates/connect/src/wallet_api.rs` |
| Wallet lookup, sole-signer check | `rust/crates/connect/src/privy.rs`, `oauth.rs` (`approve_with_privy`) |
| Signer supplied by the host process | `rust/crates/core/src/remote/delegated.rs` |
| CLI client and its own check | `rust/crates/core/src/remote/payconnect.rs` |

## Verification

- `cargo test -p pay-connect --all-features`: inspection (a plain payment
  read exactly; each drain attempt refused, several for their exact
  reason), the approval store (only the transaction's own message signs,
  not the same payment over another blockhash; a wrong key, another wallet,
  an expired or decided approval are refused; a decision stands when the
  pending index cannot be tidied, and a failed write gives its slot back),
  `apply_signature` against a different payment, a forged signature and an
  unparseable message, the signer end to end with a stand-in for the
  owner's browser, the CLI endpoints, and the Privy lookup that never
  creates a wallet.
- `cargo test -p pay-core --lib remote::`: the `delegated` backend and the
  CLI's check of what pay-connect returns.
- Not covered by an automated test: the MCP URL elicitation call itself,
  any real MCP host, a real Privy app, and an on-chain payment signed this
  way.

## Trade-offs and gaps

- **Agents cannot pay unattended.** Every payment waits for a person.
- **Privy's guarantees are assumed, not verified.** If passkey verification
  is cached or enforced only in the page, script on connect.pay.sh in a
  signed-in session could sign. If the app secret alone can add a signer or
  act for a user, pay-connect's Privy credentials still matter. Both need a
  spike against a real Privy app before this is relied on.
- **Hosts without URL elicitation** depend on the agent showing the link
  from the tool's answer and coming back for the result. A detached call
  lives in the process that ran it (at most 256 at once, results kept 10
  minutes), so it does not survive a restart or a second instance; past
  the cap a call waits in place as before.
- **The owner has under a minute.** That is the life of a blockhash, and
  enough for a signed-in owner with the link in front of them; an owner who
  has to sign in first will usually miss it and need the app to ask again.
  A longer window needs a payment that does not expire with a blockhash (a
  durable nonce, or a payee that re-issues its challenge after approval),
  and both need the payee's cooperation.
- **A timed-out approval is lost.** Asking again builds a new payment and a
  new approval; the result of an approved payment is not replayed to a
  retry.
- **The spend policy and ledger remain in the code** (`tenants.rs`:
  `SpendPolicy`, `reserve_cli_transaction`, the seeded daily spend) but no
  longer gate anything on this path. They should be removed or given a new
  purpose.
- **Wallets created before this change** list pay's signer and cannot
  connect until their owner removes it on connect.pay.sh.
