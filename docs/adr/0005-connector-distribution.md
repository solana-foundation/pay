# ADR 0005: Distributing the hosted connector to AI hosts

Status: accepted · Living design
Updated: 2026-12-18

## Scope and concepts

How the hosted Pay MCP server, `https://mcp.pay.sh/connect` (pay-connect, with
its human steps on connect.pay.sh), reaches users of ChatGPT, Claude, Gemini,
Grok and Muse, and of the developer CLIs around them. The server and its OAuth
are [ADR 0003](0003-connect-durable-state-and-revocation.md) and
[ADR 0004](0004-connect-owner-signed-payments.md); the host registry of OAuth
callbacks is `rust/crates/connect/src/hosts.rs`.

| Term | Meaning |
| --- | --- |
| Custom connector | A user pastes the server URL into a host. Works without any listing. |
| Directory listing | The host's own catalog, reached through a reviewed submission. |
| Package | A file a host or portal ingests: a plugin ZIP, a manifest, a registry entry. |

## Current design and rationale

**One source, every format derived.** `agent-plugins/pay/plugin.json` and
`mcp.json` are an [Agent Plugins v1](https://agent-plugins.org/specification)
package, which is what Hermes installs, what Antigravity loads behind its
Agent Plugins flag, and what ChatGPT ingests apart from one block. ChatGPT's
listing copy and reviewer test cases live under `extensions["com.openai"]` in
`plugin.json`.

**The source `mcp.json` stays strictly Agent Plugins 1.0.0.** That schema
forbids any field on a server entry beyond `type`, `url` and `headers`, and
Hermes, which reads only 1.0.0, drops a server that carries one, which then
fails the whole plugin ("server declaration 'pay' has no matching mcp.json
server"). ChatGPT's OAuth block (`extensions["com.openai"].auth` on the
server, allowed from 1.1.0) is therefore added only to the ChatGPT ZIP, built
from the server's origin and pay-connect's `/oauth/*` routes; `build.mjs`
refuses a source `mcp.json` with extra fields, and the release checks the
ZIP's endpoints against the live authorization server metadata.
`agent-plugins/build.mjs` (no dependencies) derives everything else and
asserts the strictest field limits across portals, so a listing that one
portal would refuse fails the build instead:

| Output | Kept in | Consumed by |
| --- | --- | --- |
| `.claude-plugin/marketplace.json` and the Claude plugin folder `agent-plugins/claude/` (`.claude-plugin/plugin.json`, `.claude-plugin/icon.png`, `.mcp.json`, `README.md`, the skill without its CLI fallback or provider-selection reference) | git (checked for drift by `just lint` and CI) | Claude Code (`/plugin marketplace add solana-foundation/pay`, then `/plugin install pay-sh@pay`), Anthropic's plugin directory (plugin path `agent-plugins/claude`) |
| `agent-plugins/pay/mcp_config.json` | git, and in the agent-plugin ZIP | Antigravity without its Agent Plugins flag |
| `pay-agent-plugin-<v>.zip` | release asset | Antigravity, Hermes |
| `pay-chatgpt-<v>.zip` | release asset | ChatGPT upload |
| `pay-gemini-extension-<v>.zip` | release asset | Gemini CLI |
| `server.json` | release asset, published | MCP Registry as `io.github.solana-foundation/pay` |
| `SUBMISSIONS.md` | release asset | Claude directory, Google Connected Apps and Muse portals, filled by hand |

**Claude gets its own folder, with no warnings.** Claude's plugin directory
reads every manifest in the folder it is pointed at, and lints the listing
fields Claude Code itself ignores (`icon`, `documentationUrl`, `supportUrl`,
`privacyPolicyUrl`, `termsOfServiceUrl`) as unknown keys.
`agent-plugins/claude/` therefore holds only Claude's files, all generated:
a manifest with only the fields Claude Code reads; the icon at
`.claude-plugin/icon.png`, where the directory finds it without a field (a
square PNG of 512 to 2048 px, taken once at the first save); `.mcp.json`; a
README whose disclosure is the host-neutral part of
`agent-plugins/pay/README.md` and whose Links section gives the
documentation, support, privacy and terms URLs; and the skill, byte for byte
except two cuts. Its "CLI fallback" section goes: the plugin always brings
the MCP server, so the fallback never applies, and the directory's scan reads
its terminal commands as download-and-run. And the provider-selection
reference goes, with the paragraph pointing at it: for Claude, Pay is what
pays when an API answers 402, not where to start looking for a provider. The
cost plan before a paid call stays in `SKILL.md`. The drift check compares
bytes, and the build fails if either cut no longer matches the source.

**Claude has its own copy.** `extensions["com.anthropic"]` in
`plugin.json` holds Claude's description and README overview. They present
Pay as something Claude can now do, pay when an API answers HTTP 402, with
the catalog as a closing line. The shared description, which leads with the
catalog, still serves the other hosts. The build fails without the block.

ZIPs are reproducible: fixed entry order and timestamps, `SHA256SUMS` beside
them.

**Everything publishes from this public repository; nothing needs a secret.**
No host signs packages, so there are no certificates. The MCP Registry
authenticates the workflow with GitHub OIDC, which grants the
`io.github.solana-foundation/*` namespace to this organisation's repositories.
The Claude Code marketplace publishes by merging to `main`. The portals have no
upload API, so pay-web-ui gains nothing by hosting the pipeline.

## End-to-end flow

1. Edit `agent-plugins/pay/plugin.json` or `mcp.json`, bump `version`, run
   `just connectors sync`, commit.
2. CI (`.github/workflows/connectors.yml`) builds the artifacts, runs
   `claude plugin validate --strict --profile directory`, and uploads
   `pay-connectors-<v>` on every PR.
3. Push tag `connectors-v<version>` (or dispatch with `publish` from `main`).
   The workflow refuses a tag that differs from `plugin.json`'s version, then:
   - publishes `server.json` to the MCP Registry (an identical version is a
     no-op; changed content needs a new version);
   - checks no listing URL is missing or broken, then creates the GitHub release with
     the ZIPs, `server.json`, `SUBMISSIONS.md` and `SHA256SUMS`.
4. By hand, per portal, from the release (next section).

## Per host

Researched 2026-12-16 from each vendor's documentation; links are the sources.

### ChatGPT (OpenAI plugins, formerly apps)

- **Submit:** upload `pay-chatgpt-<v>.zip` at
  [platform.openai.com/plugins](https://developers.openai.com/plugins/deploy/submission).
  Needs an organisation owner (or the Apps Management Write role) and business
  verification of the Solana Foundation. No fee. No upload API: manual.
- **Package:** `plugin.json` and `mcp.json` at the ZIP root, at least one
  skill, a logo; 5 positive and 3 negative test cases; four HTTPS listing URLs
  (website, support, privacy, terms). A demo video URL and a reviewer account
  without MFA go in the dashboard, not the ZIP.
- **Server:** RFC 9728 and 8414 metadata, PKCE S256, `resource` honoured as the
  token audience, RFC 9207 `iss` in the authorization response, and a
  domain-verification token at `/.well-known/openai-apps-challenge` on the
  MCP host or a parent: pay.sh serves it (pay-web-ui, from the Vercel
  variable `OPENAI_APPS_CHALLENGE_TOKEN`), with the portal's challenge base
  URL set to `https://pay.sh`. Tool
  annotations (`readOnlyHint`, `destructiveHint`, `openWorldHint`) are scanned
  and checked by reviewers, and must be explicit booleans on every tool even
  where the MCP default says the same; every tool also states
  `idempotentHint`. Callbacks:
  `https://chatgpt.com/connector_platform_oauth_redirect` and
  `https://chatgpt.com/connector/oauth/{id}` (already in `hosts.rs`).
- **Plugin name:** the portal refused `pay` as too generic to distinguish,
  so the manifest `name` (kebab-case, shared by every host) is `pay-sh`;
  the display name stays "pay.sh". The Claude marketplace keeps its id
  `pay`, and its `renames` entry maps `pay` to `pay-sh`, so existing
  `pay@pay` installs move to the new name. The Hermes catalog still lists
  `pay` until its entry is updated.
- **Skill:** the ChatGPT package ships the same neutral copy of the skill
  as the Claude plugin (no Hermes notes, no CLI fallback, no
  provider-selection reference, no wording that steers the model to Pay
  over other tools, which the plugin guidelines §3.4 flag). `build.mjs
  check`, run in CI, builds the ChatGPT package and fails on that wording.
- **Exposed operations:** the 2026-12-18 reviews flagged `curl` and the
  catalog tools as executing "operations that are not individually
  exposed", even with `curl` limited to the catalog. ChatGPT sessions
  (`ToolScope::NamedApisOnly` in `hosts.rs`, `ToolSurface::NamedApis` in
  `context.rs`) are therefore listed one tool per curated paid API instead
  of `curl` and the catalog tools (`rust/crates/mcp/src/named_apis.rs`):
  `web_search` and `read_webpage` (Exa), `translate_text`, `find_places`,
  `read_image_text` and `validate_address` (Pay's Google gateways), plus
  `get_payment_result`, `get_balance` and `topup`. The catalog has 818
  endpoints across 76 providers, too many to list one by one, so the set is
  curated: synchronous APIs with documented request shapes. Each tool has a
  typed, bounded input schema and the hints of a paid call (destructive, not
  idempotent, open world), builds the request `curl` would send, and pays
  through `curl`'s own code with `CurlReach::PayCatalogOnly`, so its URL is
  still checked against the catalog. `call_tool` refuses every other tool
  for such a caller, and `initialize` sends it its own instructions
  (`instructions-named-apis.md`) naming only its tools. The ChatGPT package
  ships its own skill (`agent-plugins/pay/chatgpt/`), and `build.mjs check`
  fails if that skill or a review test case names a tool ChatGPT is not
  listed. Adding a tool means a `NamedApi` variant, a catalog endpoint that
  answers 402 to an unpaid probe, and an entry in `CHATGPT_TOOLS`.
- **Policy:** [plugin guidelines](https://developers.openai.com/plugins/plugin-guidelines)
  §5.1 allows commerce only for physical goods, and §5.2 prohibits "execution
  of money transfers, crypto transfers". As written, a pay-per-call plugin
  is refused without a written exception.

### Claude (Anthropic)

- **Connectors Directory:** web form at
  [claude.ai/directory/manage](https://claude.com/docs/connectors/building/submission),
  manual. Name, one-liner (200), description (2,000), categories, docs,
  privacy and support URLs, icon, slug. Every tool needs a `title` and
  `readOnlyHint` or `destructiveHint`
  ([review criteria](https://claude.com/docs/connectors/building/review-criteria)).
  OAuth with DCR works as is; callback `https://claude.ai/api/mcp/auth_callback`.
- **Plugin directory:** submitted in the same portal from this public repo;
  after the first submission, pushes to `main` are picked up and re-scanned
  automatically ([plugins](https://claude.com/docs/plugins/submit)).
- **Claude Code marketplace:** this repository, live on merge.
- **No general-purpose tool.** The plugin review refused one general tool in
  a scoped product (fetch any address, run any code), so for Claude
  sessions `curl` only calls APIs in Pay's catalog. The host profiles
  `claude` and `claude-code` (`hosts.rs`) carry `ToolScope::ProductOnly`;
  `CloudContext` turns that into `CurlReach::PayCatalogOnly`, and `curl`
  refuses, before reading a body, sending or paying, any URL whose origin
  (scheme, host, port, matched exactly, never by suffix) is not a catalog
  provider's `service_url` or `sandbox_service_url`; IP literals are refused,
  and a catalog that cannot be loaded admits nothing. Redirects need no
  check: hosted `curl` follows only same-origin ones. `tools/list` for those
  sessions retitles `curl` "Call a Pay catalog API" and says it cannot fetch
  arbitrary addresses; its hints stay (destructive, open world: catalog APIs
  are third parties). Every other host, and local `pay mcp`, is unchanged.
  The Claude overview in `plugin.json` says the same.
- **Desktop extensions (MCPB):** local servers only and no longer accepted in
  the directory; not used.
- **Policy:** the [directory policy](https://support.claude.com/en/articles/13145358-anthropic-software-directory-policy)
  excludes software that transfers money or crypto "unless otherwise expressly
  permitted by us in writing", for connectors and plugins alike. Needs a
  written exception (mcp-review@anthropic.com). The Claude Code marketplace is
  ours and not subject to it.

### Gemini (Google; "Duet" was Gemini for Workspace)

- **Gemini app, listed:** [Connected Apps](https://developers.google.com/connected-apps/mcp)
  through the Google Connected Console after an interest form. Streamable HTTP,
  DCR accepted, token at `/.well-known/google-connected-apps`, 512×512 icon,
  one sentence under 30 words, 3 capabilities, 3 prompts (two starting with
  `@Pay`), terms and privacy URLs, `destructiveHint` on anything that moves
  money, a seeded reviewer account. Manual.
- **Policy:** the [Connected Apps policy](https://developers.google.com/connected-apps/connected-apps-policy)
  prohibits apps that "wrap or repackage third-party APIs" the developer does
  not own and all agent-to-agent interaction. A catalog of third-party paid
  APIs is at risk; ask Google before applying.
- **Gemini app, custom:** personal US accounts can add the URL as a custom app.
- **Gemini Enterprise:** each customer's admin adds the server with a
  pre-registered OAuth client; Cloud Marketplace lists A2A agents only.
- **Workspace side panel:** named partners only; no public path.
- **Gemini CLI:** the extension ZIP installs from a directory. The gallery
  crawls repositories with `gemini-extension.json` at the root and the
  `gemini-cli-extension` topic, which this monorepo cannot offer. Gemini CLI
  stopped serving consumer accounts on 2026-06-18 in favour of Antigravity.
- **Antigravity:** installs the agent-plugin ZIP (`agy plugin install`); it
  reads `mcp.json` behind its `enable-agent-plugins-spec` flag and the derived
  `mcp_config.json` otherwise. `agy plugin validate` finds one server and one
  skill. Its marketplace is by interest form.

### Grok (xAI)

- Custom connector at grok.com → Connectors → Custom, also on mobile; Business
  teams need an admin to add it in console.x.ai first.
- No submission path to xAI's own catalog is documented; it reads as a
  partnership. Nothing to package.
- Grok registers with DCR and the callback
  `https://grok.com/connectors-oauth-exchange-code/` (in `hosts.rs`). As of
  2026-09-17 it stopped after registration with our server
  ([report](../grok-connector-report.md)); retest before promoting Grok.

### Muse (Meta)

- [Muse Connector Platform](https://platform.muse.ai/docs): a reviewed
  submission (risk assessment, tool review, end-to-end QA) asking for per-tool
  read/write documentation, OAuth client credentials, business verification,
  privacy and product terms, support and security contacts, and a test account
  with no email or SMS code. Manual; no manifest format.
- Meta AI Connectors (developer preview since 2026-09-24) takes applications
  in waves at [dev.meta.ai/products/connectors](http://dev.meta.ai/products/connectors).
- The portal verifies the MCP host itself (no parent domain) by fetching
  `https://mcp.pay.sh/.well-known/muse-challenge/<token>` and expecting
  `muse-challenge=<token>`. pay-connect serves configured files under
  `/.well-known/` from `PAY_CONNECT_WELL_KNOWN`, a JSON object of path to
  contents kept in Doppler (`gateway-402`, `prd`) and passed by `deploy.sh`;
  only configured paths answer, so no one else can verify the host for their
  own account, and the OAuth metadata paths are reserved. OAuth: Muse
  registers its own client (DCR) with the scope `mcp`.
- Without a listing, a Muse user asks Muse to build a custom connector from the
  URL; whether its OAuth completes is untested.

## Implementation map

- `agent-plugins/pay/plugin.json`, `mcp.json`, `skills/`, `assets/logo.png`:
  the source.
- `agent-plugins/build.mjs`: derivation, limits, artifacts.
- `rust/crates/connect/src/well_known.rs`: the directories' verification
  files served from `PAY_CONNECT_WELL_KNOWN`.
- `.github/workflows/connectors.yml`: build, validate, release, registry.
- `Justfile`: `just connectors sync|check|dist <dir>`; `just lint` runs `check`.
- `rust/crates/mcp/src/server.rs`: each tool's `title` and annotations, which
  the portals review. They ship with the server, not the packages: `curl`,
  `sell_inference` and `create_skill` are destructive (they spend, publish or
  write a file); every other tool, `topup` included, is read-only.
  `PayMcp::list_tools` rewords `curl` for a caller whose reach is Pay's
  catalog (`PayContext::curl_reach`); the router stays the one tool set.
- `rust/crates/mcp/src/catalog_reach.rs`: which URLs a catalog-only `curl`
  admits. `rust/crates/connect/src/hosts.rs` (`ToolScope`) and
  `tenants.rs` (`curl_reach_of`): which hosts are catalog-only.

## Verification

- `just connectors check` fails when a committed derived file is stale.
- `every_tool_declares_a_title_and_honest_hints` (pay-mcp) fails when a tool,
  local or hosted, lacks a title or hints, or claims to be read-only while it
  spends, publishes or writes; it also checks the catalog-only listing.
- `catalog_reach` tests (pay-mcp) pin the host matching: exact origins,
  look-alike suffixes, other ports and schemes, IP literals, an unloadable
  or empty catalog. `catalog_reach_e2e` lists and calls `curl` over MCP as a
  catalog-only caller: the scoped description, and a refusal with no
  connection made. `only_claude_calls_are_limited_to_the_catalog`
  (pay-connect) checks which hosts get the restriction.
- `just connectors dist /tmp/a && just connectors dist /tmp/b` gives identical
  `SHA256SUMS`.
- `claude plugin validate --strict --profile directory agent-plugins/claude` and
  `claude plugin validate --strict .` pass.
- Hermes's own loader (`hermes_cli/agent_plugins.py`, `load_agent_plugin`)
  loads `agent-plugins/pay` with the `pay` server, the `pay` skill and no
  diagnostics; `agy plugin validate agent-plugins/pay` reports one server and
  one skill.
- Not run here: an upload to any portal, or an MCP Registry publish; the first
  tagged release exercises the registry.

## Trade-offs and gaps

Before any directory submission is worth making:

- **Policy:** OpenAI, Anthropic and Google each exclude a server that moves
  money or crypto, or wraps third-party APIs, without an exception. The
  Solana Foundation is asking each for a written exception (from 2026-12-16);
  record any conditions attached to a grant here.
- **Listing URLs:** the listing names `https://pay.sh/privacy` and
  `https://pay.sh/terms`. pay.sh redirects both, temporarily, to the Solana
  Foundation's privacy policy and terms (`pay-web-ui`, `apps/web/next.config.ts`).
  By their own text those documents cover www.solana.com, not a payments
  service, so pay.sh-specific text from the Foundation's legal team should
  replace the redirects before a directory review relies on them. Until then
  the redirects end at solana.com, which answers scripts with Vercel's bot
  checkpoint (429), so the release job fails only on a missing or broken page
  (404, 410, 5xx, no answer) and warns otherwise.
  The portals' data-category answers must list what the hosted service
  actually handles, not only on-chain data: sign-in by Privy, which holds the
  email; in pay-connect, the Privy user id, the account-to-wallet binding
  (provider, Privy wallet id, address, spending policy), hashed OAuth tokens
  ([ADR 0003](0003-connect-durable-state-and-revocation.md)), and each
  wallet's approved payments for 29 days, with the app that asked
  ([ADR 0004](0004-connect-owner-signed-payments.md)); and the public wallet
  addresses and transactions on Solana.
- **OAuth details for ChatGPT:** the authorization server metadata does not
  advertise `authorization_response_iss_parameter_supported`, and RFC 9207
  `iss` is unverified.
- **Reviewer accounts:** ChatGPT, Google and Muse require a test account that
  signs in without an emailed code; the Privy email-code sign-in needs a
  reviewer path.
- **Gemini CLI gallery and `agy plugin install <repo>`** need the manifest at a
  repository root; serving them would take a separate mirror repository, which
  is not worth it while Gemini CLI is closed to consumers.
