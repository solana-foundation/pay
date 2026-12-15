//! MCP server — thin dispatch layer.
//!
//! Each tool's logic and params live in `tools/<name>.rs`.

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ProtocolVersion, ServerCapabilities, ServerConfig};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use std::sync::Arc;

use crate::context::{LocalContext, PayContext};
use crate::tools;
use crate::wallet_cli::{LedgerState, LedgerTopup, WalletCli};
use pay_core::client::fetch::OutboundPolicy;

pub struct PayMcp {
    tool_router: rmcp::handler::server::router::tool::ToolRouter<Self>,
    session_cache: Arc<tools::curl::SessionCache>,
    context: Arc<dyn PayContext>,
    /// Where catalog tools may send provider-detail requests. Their URLs
    /// come from remote catalog data, so a hosted server keeps them on the
    /// public internet.
    catalog_outbound: OutboundPolicy,
    /// The user's `wallet-cli`, when it can propose Ledger top-ups now or
    /// after a one-time enrollment.
    ledger_topup: LedgerState,
}

impl Default for PayMcp {
    fn default() -> Self {
        Self::new()
    }
}

#[tool_router]
impl PayMcp {
    /// The server `pay mcp` runs: this machine's accounts and prompts.
    pub fn new() -> Self {
        Self::with_context(Arc::new(LocalContext::new()))
    }

    /// A server whose calls are resolved by `context`, with local tools enabled.
    /// Hosted deployments must use [`Self::with_hosted_context`].
    pub fn with_context(context: Arc<dyn PayContext>) -> Self {
        Self {
            tool_router: Self::tool_router(),
            session_cache: Arc::new(tools::curl::SessionCache::default()),
            context,
            catalog_outbound: OutboundPolicy::Unrestricted,
            ledger_topup: LedgerState::default(),
        }
    }

    /// Hosted connectors cannot launch an inference worker on the user's machine,
    /// nor run the user's `wallet-cli`.
    pub fn with_hosted_context(context: Arc<dyn PayContext>) -> Self {
        let mut server = Self::with_context(context);
        server.tool_router.disable_route("sell_inference");
        server.catalog_outbound = OutboundPolicy::PublicInternetOnly;
        server
    }

    /// Offer Ledger top-ups when this machine has `wallet-cli`, and suggest
    /// enrolling when it has no profile yet. Runs `wallet-cli`, so only
    /// `pay mcp` calls it.
    pub(crate) fn with_detected_ledger_topup(mut self) -> Self {
        self.ledger_topup = LedgerState::new(ledger_topup_for(
            crate::context::enforced_network().as_deref(),
            || {
                WalletCli::find_on_path()?
                    .with_defaults(
                        crate::context::env_non_empty("PAY_LEDGER_PROFILE"),
                        crate::context::env_non_empty("PAY_LEDGER_ACCOUNT"),
                    )
                    .setup()
            },
        ));
        self
    }

    fn instructions(&self) -> String {
        let base = if self.tool_router.has_route("sell_inference") {
            pay_core::instructions::INSTRUCTIONS
        } else {
            pay_core::instructions::HOSTED_INSTRUCTIONS
        };
        // In Tool Routing, so it stays inside the first 4096 characters, all
        // that clients such as Claude Code keep.
        match self.ledger_topup.snapshot() {
            Some(LedgerTopup::Ready(_)) => base.replacen(
                LEDGER_TOPUP_BEFORE,
                &format!(
                    "{}{LEDGER_TOPUP_BEFORE}",
                    pay_core::instructions::LEDGER_TOPUP_INSTRUCTIONS
                ),
                1,
            ),
            Some(LedgerTopup::NeedsEnrollment(_)) | None => base.to_string(),
        }
    }

    #[tool(
        description = r#"Make an HTTP request through Pay with 402 Payment Required handling.

Use this as the primary HTTP tool for Pay gateway URLs and for any URL that
returns HTTP 402. The tool prepares MPP, x402, or SIWX credentials, asks for
local wallet approval when payment is required, then retries the original
request with the proof. The active Pay account only needs supported
stablecoins such as USDC, USDT, PYUSD, CASH, or USDG; it does not need SOL for network fees.
Server-side fee payers handle transaction fees and setup costs. Copy URLs
returned by `search_catalog` or `get_catalog_entry` exactly; do not replace
them with upstream API hosts.

`body` may be a string or a JSON value. JSON values are serialized before the
request and `Content-Type: application/json` is added when no content type is
provided. For a local binary or large body, pass `body_file`. Its path must be
inside an MCP client-declared filesystem root; Pay asks the user to approve the
file, size, method, and destination before reading it. Pay snapshots the file
once, does not follow redirects, and reuses those exact bytes for a 402 retry.

For multipart local uploads, use one filesystem-authorized command:
`pay fetch <URL> --method <METHOD> --form NAME=VALUE --form-file NAME=PATH`.

For URLs that match a cached Pay catalog endpoint with an inlined OpenAPI
document, Pay validates the method and JSON request body locally before sending.
If required fields or types are wrong, the tool returns a clear validation error
and does not submit the request or payment.
"#
    )]
    async fn curl(
        &self,
        Parameters(params): Parameters<tools::curl::Params>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let scope = self.context.scope(&ctx)?;
        tools::curl::run(
            params,
            ctx.peer,
            self.session_cache.clone(),
            scope,
            &self.ledger_topup,
        )
        .await
    }

    #[tool(
        description = r#"Search paid API services for a user task and return ranked candidates with endpoint context.

Use this for actionable Pay-owned tasks after the user asks to do something,
such as "search Instagram influencers in Paris" or "run SQL over public crypto
datasets". Do not use this as the first tool for capability questions like
"can I use Pay to X?", "can I order X with Pay?", "does Pay support X?", or
"what can Pay do?". For those, call `list_catalog` first because search ranks a
task and can miss adjacent catalog providers. The response is ranked and
includes reasons, endpoint/pricing candidates, tie-breaker guidance, call-plan
fields, and the next provider-selection step. Select an endpoint only when it
clearly matches the task; otherwise inspect one likely provider with
`get_catalog_entry` or ask the user.
"#
    )]
    async fn search_catalog(
        &self,
        Parameters(params): Parameters<tools::search_catalog::Params>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        tools::search_catalog::run(params, self.catalog_outbound).await
    }

    #[tool(description = r#"List all available Pay APIs/skills.

Use this first for Pay capability and feasibility questions: "can I use Pay to
X?", "can I order X with Pay?", "does Pay support X?", "what can Pay do?", or
similar. Never answer "no" about Pay capabilities from memory or from a
`search_catalog` result alone; inspect the full catalog with this tool first.
Returns a compact category-grouped catalog by default to keep MCP hosts
responsive. Set `include_details` only when the user needs the expanded raw
service list with use cases. For actionable execution after capability is
established, call `search_catalog` with the user's task. When the user asks what
Pay can do, present the catalog grouped by category so they can scan available
APIs/skills.
"#)]
    async fn list_catalog(
        &self,
        Parameters(params): Parameters<tools::list_catalog::Params>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        tools::list_catalog::run(params).await
    }

    #[tool(
        description = r#"Get full details for a specific API service by its fqn.

Returns endpoints (each with a complete `url` for the `curl` tool),
usage notes, pricing info, sandbox/production URLs, and a next-step hint. Call
this after picking a service from `search_catalog` when endpoint candidates are
not enough to make a precise paid-call plan.
"#
    )]
    async fn get_catalog_entry(
        &self,
        Parameters(params): Parameters<tools::get_catalog_entry::Params>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        tools::get_catalog_entry::run(params, self.catalog_outbound).await
    }

    #[tool(
        description = r#"Get wallet and credit balances for the active pay account.

Returns wallet-owned stablecoins and program-backed USD credits for the
currently configured account. Paid API calls can spend supported balances; the
account does not need SOL for network fees because server-side fee payers handle
fees and setup costs. Use this to check available funds before making paid API calls.
"#
    )]
    async fn get_balance(
        &self,
        Parameters(params): Parameters<tools::get_balance::Params>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let scope = self.context.scope(&ctx)?;
        tools::get_balance::run(
            params,
            &scope,
            self.tool_router.has_route("sell_inference"),
            self.ledger_topup.current().await.as_ref(),
        )
        .await
    }

    #[tool(
        description = r#"Generate a top-up QR code PNG for the user's Pay account.

Use this when the user asks to top up, fund, add money, deposit stablecoins, or
create a QR code for adding funds to Pay. The user chooses the top-up method:
`mobile_wallet` for a Solana Pay USDC QR code, or `onramp` for a provider QR
code. When the server instructions say Ledger top-ups are set up and the
balance cannot cover the whole task or a paid call, propose `ledger` (a USDC
transfer from their Ledger) before that call without asking first, unless
they rejected one in this conversation or one awaits their approval. When
`method` is `onramp`, the user
must also specify the provider (`coinbase`, `paypal`, or `venmo`).
This tool never moves funds: it returns a QR PNG and the funding address, and
`ledger` only proposes a transfer the user approves on their Ledger.
"#
    )]
    async fn topup(
        &self,
        Parameters(params): Parameters<tools::topup::Params>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let scope = self.context.scope(&ctx)?;
        let ct = ctx.ct;
        let ledger = match params.method {
            tools::topup::TopupMethod::Ledger => self.ledger_topup.current().await,
            _ => self.ledger_topup.snapshot(),
        };
        let wallet_cli = ledger.as_ref().map(LedgerTopup::wallet_cli);
        tools::topup::run(params, &scope, wallet_cli, move || ct.is_cancelled()).await
    }

    #[tool(description = r#"Earn stablecoins by selling this agent's inference.

Creates a paid, OpenAI-compatible endpoint on pay-connect
(`/endpoints/<id>/v1/chat/completions`) and starts a worker on this machine
that answers each request with a local agent (claude, codex or goose) in the
chosen directory. Buyers pay per request or per token in USDC, and the money
lands in the active Pay account, so `get_balance` shows earnings as they
settle. The endpoint stays up while the worker runs; stop it with
`action: "stop"`.

This is the counterpart of `topup`. When `get_balance` shows an empty or
insufficient balance, present both options instead of assuming a deposit:
"top up now" (`topup`), or "serve inference for a while to earn it"
(`sell_inference`), typically priced below what the same model costs upstream
so buyers come. Let the user choose; never create an endpoint without asking,
since it publishes a URL and lets strangers run prompts through an agent on
this machine. Every endpoint has an earn cap (at most $2): selling stops and
the endpoint closes itself once that much has been earned. When the user has
not named an amount, leave `earn_cap_usd` unset and the tool asks them through
elicitation, which is also their consent to publish. The serving agent runs
in an empty directory with tools refused, so buyers cannot reach the seller's
files; `cwd` and `allow_tools` lift that and are spelled out in the
elicitation. Pick a flat
`price_per_request_usd` unless the user wants per-token pricing; a few cents
per request earns a small budget in a few dozen requests.

Actions: `create` (default), `status`, `reprice`, `stop`. Local `pay mcp`
only: a hosted session has no machine to serve from.
"#)]
    async fn sell_inference(
        &self,
        Parameters(params): Parameters<tools::sell_inference::Params>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let scope = self.context.scope(&ctx)?;
        tools::sell_inference::run(params, Some(ctx.peer), &scope).await
    }

    #[tool(description = r#"Create or validate a pay-skills provider listing.

Use this when a developer wants to publish a payment-gated API in
https://github.com/solana-foundation/pay-skills. Pass the complete provider
`PAY.md` file as `content`: YAML frontmatter between `---` delimiters followed
by optional execution notes. The tool validates required metadata, endpoint
shape, URL safety, pricing precision, and paid-endpoint expectations.

Before calling, inspect real code, OpenAPI specs, deployed routes, or
`pay gate api` YAML. Do not invent endpoints, prices, supported networks,
or payment protocols. If an OpenAPI document exists, commit a reviewed copy
beside `PAY.md` and use `openapi: { path: openapi.json }`; public registry
entries must not depend on a remote OpenAPI URL.

For detailed authoring guidance, use the Pay skill reference
`references/monetize-api.md`.
"#)]
    async fn create_skill(
        &self,
        Parameters(params): Parameters<tools::create_skill::Params>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        // Validation needs no identity; writing needs the caller's files.
        let files = self
            .context
            .scope(&ctx)
            .ok()
            .and_then(|scope| scope.local_files);
        tools::create_skill::run(params, files.as_ref()).await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for PayMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2025_06_18)
            .with_server_info(
                rmcp::model::Implementation::new("pay", env!("CARGO_PKG_VERSION"))
                    .with_title("Pay")
                    .with_website_url("https://pay.sh"),
            )
            .with_instructions(self.instructions())
    }
}

/// The Tool Routing line the Ledger top-up line goes before.
const LEDGER_TOPUP_BEFORE: &str = "- Balance empty or too low for the task:";

/// Ledger top-ups fund mainnet only: a session forced onto another network
/// neither offers them nor runs `wallet-cli`.
fn ledger_topup_for(
    enforced_network: Option<&str>,
    detect: impl FnOnce() -> Option<LedgerTopup>,
) -> Option<LedgerTopup> {
    match enforced_network {
        Some(network) if network != pay_core::accounts::MAINNET_NETWORK => {
            tracing::info!(%network, "Ledger top-ups off: they fund mainnet only");
            None
        }
        _ => detect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::ServerHandler;

    #[test]
    fn server_info_names_pay_not_the_sdk() {
        let info = PayMcp::new().get_info();
        assert_eq!(info.server_info.name, "pay");
        assert_eq!(info.server_info.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(info.server_info.title.as_deref(), Some("Pay"));
    }

    #[test]
    fn server_info_has_instructions() {
        let mcp = PayMcp::new();
        let info = mcp.get_info();
        assert!(info.instructions.is_some());
        let instructions = info.instructions.unwrap();
        assert!(instructions.contains("Tool Routing"));
        assert!(instructions.contains("search_catalog({query})"));
        assert!(instructions.contains("Provider Selection Rules"));
        assert!(instructions.contains("Failure Recipes"));
        assert!(instructions.contains("402"));
        assert!(instructions.contains("Never answer \"Can pay do X\" from memory"));
        assert!(
            instructions.contains("sell_inference"),
            "an empty balance has two answers"
        );
    }

    #[test]
    fn server_info_protocol_version() {
        let mcp = PayMcp::new();
        let info = mcp.get_info();
        assert_eq!(info.protocol_version, ProtocolVersion::V_2025_06_18);
    }

    #[test]
    fn only_local_servers_expose_inference_selling() {
        let local = PayMcp::new();
        assert!(local.tool_router.has_route("sell_inference"));
        let hosted = PayMcp::with_hosted_context(Arc::new(LocalContext::new()));
        assert!(!hosted.tool_router.has_route("sell_inference"));
        assert!(hosted.tool_router.is_disabled("sell_inference"));
        assert!(
            !hosted
                .get_info()
                .instructions
                .unwrap()
                .contains("sell_inference")
        );
        for tool in hosted.tool_router.list_all() {
            assert_ne!(tool.name, "sell_inference");
            assert!(
                !tool
                    .description
                    .as_deref()
                    .unwrap_or_default()
                    .contains("sell_inference")
            );
        }
    }

    #[test]
    fn ledger_topup_instructions_only_when_wallet_cli_was_detected() {
        let mention = |mcp: &PayMcp| {
            mcp.get_info()
                .instructions
                .unwrap()
                .to_lowercase()
                .contains("ledger")
        };
        let mut local = PayMcp::with_context(Arc::new(LocalContext::new()));
        assert!(!mention(&local));
        let hosted = PayMcp::with_hosted_context(Arc::new(LocalContext::new()));
        assert!(hosted.ledger_topup.snapshot().is_none());
        assert!(!mention(&hosted));

        // One enrollment away: no Ledger line yet, `get_balance` suggests enrolling.
        local.ledger_topup = LedgerState::new(Some(LedgerTopup::NeedsEnrollment(WalletCli::at(
            "/usr/local/bin/wallet-cli",
        ))));
        assert!(!mention(&local));

        local.ledger_topup = LedgerState::new(Some(LedgerTopup::Ready(WalletCli::at(
            "/usr/local/bin/wallet-cli",
        ))));
        let instructions = local.get_info().instructions.unwrap();
        // Claude Code keeps only the first 4096 characters.
        let kept: String = instructions.chars().take(4096).collect();
        assert!(
            kept.contains("with `method: \"ledger\"` right away"),
            "{kept}"
        );
        assert!(
            kept.contains("price the whole task (catalog price × every call it needs,\n  counting calls for input the user will send later) and call `get_balance()`."),
            "{kept}"
        );
        assert!(kept.contains("rejected one in this conversation"), "{kept}");
        assert!(instructions.contains("sell_inference"), "local text kept");
    }

    #[test]
    fn ledger_topup_line_has_its_place_in_both_instruction_sets() {
        for base in [
            pay_core::instructions::INSTRUCTIONS,
            pay_core::instructions::HOSTED_INSTRUCTIONS,
        ] {
            assert_eq!(base.matches(LEDGER_TOPUP_BEFORE).count(), 1);
        }
    }

    #[test]
    fn ledger_topup_is_off_when_another_network_is_enforced() {
        for network in ["localnet", "devnet"] {
            let detected = ledger_topup_for(Some(network), || {
                panic!("wallet-cli must not run when {network} is enforced")
            });
            assert!(detected.is_none());
        }

        // Control: mainnet, or no enforced network, still detects.
        let found = || {
            Some(LedgerTopup::Ready(WalletCli::at(
                "/usr/local/bin/wallet-cli",
            )))
        };
        assert!(ledger_topup_for(Some("mainnet"), found).is_some());
        assert!(ledger_topup_for(None, found).is_some());
    }

    #[test]
    fn only_local_servers_fetch_catalog_details_from_local_hosts() {
        assert_eq!(PayMcp::new().catalog_outbound, OutboundPolicy::Unrestricted);
        let hosted = PayMcp::with_hosted_context(Arc::new(LocalContext::new()));
        assert_eq!(hosted.catalog_outbound, OutboundPolicy::PublicInternetOnly);
    }

    #[test]
    fn tool_descriptions_keep_provider_selection_pay_first() {
        let source = include_str!("server.rs");
        assert!(source.contains("call `list_catalog` first"));
        assert!(source.contains("Use this first for Pay capability and feasibility questions"));
        assert!(source.contains("Never answer \"no\" about Pay capabilities"));
        assert!(source.contains("present the catalog grouped"));
        assert!(source.contains("Generate a top-up QR code PNG"));
        assert!(source.contains("must also specify the provider"));
        assert!(source.contains("counterpart of `topup`"));
        assert!(source.contains("never create an endpoint without asking"));
        assert!(source.contains("earn cap"));
        assert!(source.contains("tie-breaker guidance"));
        assert!(source.contains("local wallet approval"));
        assert!(source.contains("does not need SOL for network fees"));
        assert!(source.contains("Server-side fee payers handle"));
        assert!(!source.contains(concat!("Bash tool", " with curl/wget")));
    }
}
