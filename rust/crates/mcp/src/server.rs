//! MCP server — thin dispatch layer.
//!
//! Each tool's logic and params live in `tools/<name>.rs`.

use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ProtocolVersion, ServerCapabilities, ServerConfig};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use std::sync::Arc;

use crate::context::{CurlReach, LocalContext, PayContext};
use crate::detached::Detached;
use crate::ledger::LedgerAgentIntent;
use crate::tools;
use pay_core::client::fetch::OutboundPolicy;

pub struct PayMcp {
    tool_router: rmcp::handler::server::router::tool::ToolRouter<Self>,
    session_cache: Arc<tools::curl::SessionCache>,
    context: Arc<dyn PayContext>,
    /// Where catalog tools may send provider-detail requests. Their URLs
    /// come from remote catalog data, so a hosted server keeps them on the
    /// public internet.
    catalog_outbound: OutboundPolicy,
    /// Paid calls that answered early with an approval link.
    detached: Arc<Detached>,
    /// Where this server runs, which decides how `curl` is listed.
    hosting: Hosting,
    /// Proposes top-ups from the user's Ledger. `topup` lists that method only
    /// when this is set, which a hosted server never does.
    ledger: Option<Arc<dyn LedgerAgentIntent>>,
}

/// Where a server runs: on the user's machine, or as mcp.pay.sh.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hosting {
    /// `pay mcp`: it can read the user's files (`body_file`).
    Local,
    /// mcp.pay.sh: no files, so `curl` lists no `body_file`.
    Hosted,
}

/// Tools the hosted connector never lists or dispatches.
const HOSTED_DISABLED_TOOLS: &[&str] = &["sell_inference", "create_skill"];

/// Tools only the hosted connector serves: a local server signs with the
/// user's own key and never answers a paid call early.
const HOSTED_ONLY_TOOLS: &[&str] = &["get_payment_result"];

impl Default for PayMcp {
    fn default() -> Self {
        Self::new()
    }
}

/// `curl`'s title for a caller whose `curl` only calls catalog APIs.
const CATALOG_CURL_TITLE: &str = "Call a Pay catalog API";

/// How a hosted `curl` reaches APIs, for a caller whose `curl` only calls
/// catalog APIs ([`CurlReach::PayCatalogOnly`]), so the listing says what the
/// tool can and cannot do.
const CATALOG_CURL_REACH: &str = r#"Call an API from Pay's catalog, paying when it answers HTTP 402 Payment Required.

This tool only calls APIs listed in Pay's catalog: the URL must be on the host
of a catalog provider, as returned by `search_catalog` or `get_catalog_entry`.
It cannot fetch arbitrary web addresses; any other URL is refused before
anything is sent or paid. Find a provider with `search_catalog` first, then
copy the endpoint `url` it returns exactly; do not replace it with an upstream
API host."#;

/// How a hosted `curl` reaches APIs for every other caller.
const HOSTED_CURL_REACH: &str = r#"Make an HTTP request through Pay, paying when it answers HTTP 402 Payment Required.

Use it for Pay gateway URLs and for any URL that returns HTTP 402. Copy URLs
returned by `search_catalog` or `get_catalog_entry` exactly; do not replace
them with upstream API hosts."#;

/// What a hosted `curl` does once it has a URL: the owner approves, and the
/// body is inline (a hosted server cannot read the user's files).
const HOSTED_CURL_PAYMENT: &str = r#"When the API answers 402, Pay prepares the MPP, x402, or SIWX credential, asks
the wallet's owner to approve the payment, then retries the request with the
proof. The wallet only needs supported stablecoins such as USDC; Pay's fee
payers cover network fees.

`body` may be a string or a JSON value. JSON values are serialized before the
request and `Content-Type: application/json` is added when no content type is
provided. For URLs that match a cached catalog endpoint with an inlined OpenAPI
document, Pay validates the method and JSON request body before sending and
returns a clear validation error instead of submitting the request or payment.
"#;

/// `topup` on a server that can propose Ledger transfers.
const LEDGER_TOPUP_DESCRIPTION: &str = r#"Top up the user's Pay account.

Use this when the user asks to top up, fund, add money, deposit stablecoins, or
create a QR code for adding funds to Pay. The user must choose the top-up method:
`mobile_wallet` for a Solana Pay USDC QR code, `onramp` for a provider QR code,
or `ledger_agent_intent` for a USDC transfer proposed to their Ledger. When
`method` is `onramp`, the user must also specify the provider (`coinbase`,
`paypal`, or `venmo`). This tool never moves funds: it renders a QR PNG and
returns the funding address, and a proposed transfer moves nothing until the
user approves it on their Ledger.
"#;

impl PayMcp {
    /// Let `topup` propose transfers from the user's Ledger, and list it so.
    pub(crate) fn with_ledger(mut self, ledger: Arc<dyn LedgerAgentIntent>) -> Self {
        assert_eq!(self.hosting, Hosting::Local, "Ledger proposals are local");
        self.ledger = Some(ledger);
        let declared = Self::tool_router();
        let declared = declared.get("topup").expect("topup is declared");
        let topup = self.topup_listing();
        topup.input_schema = declared.input_schema.clone();
        topup.description = Some(LEDGER_TOPUP_DESCRIPTION.into());
        let hints = topup.annotations.as_mut().expect("topup declares hints");
        // Each call submits a new proposal to Ledger's service. It is still
        // not destructive: only the user's approval moves funds.
        hints.read_only_hint = Some(false);
        hints.idempotent_hint = Some(false);
        hints.open_world_hint = Some(true);
        self
    }

    /// How the router lists `topup`.
    fn topup_listing(&mut self) -> &mut rmcp::model::Tool {
        let route = self.tool_router.map.get_mut("topup");
        &mut route.expect("topup is always routed").attr
    }

    /// The tools listed to a caller whose `curl` has `reach`: the router's
    /// tools, with `curl` described as it behaves on this server for that
    /// caller.
    fn listed_tools(&self, reach: CurlReach) -> Vec<rmcp::model::Tool> {
        let mut tools = self.tool_router.list_all();
        let curl_reach = match (self.hosting, reach) {
            (Hosting::Local, CurlReach::AnyUrl) => return tools,
            (Hosting::Local, CurlReach::PayCatalogOnly) => {
                unreachable!("a local server's curl reaches any URL")
            }
            (Hosting::Hosted, CurlReach::AnyUrl) => HOSTED_CURL_REACH,
            (Hosting::Hosted, CurlReach::PayCatalogOnly) => CATALOG_CURL_REACH,
        };
        let mut curls = tools.iter_mut().filter(|tool| tool.name == "curl");
        let curl = curls.next().expect("curl is always routed");
        assert!(curls.next().is_none(), "one tool is named curl");
        describe_hosted_curl(curl, curl_reach);
        if reach == CurlReach::PayCatalogOnly {
            retitle(curl, CATALOG_CURL_TITLE);
        }
        tools
    }
}

/// Describe `curl` as a hosted server runs it: `reach` and the owner's
/// approval, and no `body_file` in its schema, since a hosted server refuses
/// it. Its hints stay as they are: it still spends money (destructive, not
/// idempotent), and its world stays open, since the APIs it pays are third
/// parties' services outside Pay.
fn describe_hosted_curl(curl: &mut rmcp::model::Tool, reach: &str) {
    assert_eq!(curl.name, "curl");
    curl.description = Some(format!("{reach}\n\n{HOSTED_CURL_PAYMENT}").into());
    let mut schema = (*curl.input_schema).clone();
    let properties = schema
        .get_mut("properties")
        .and_then(|properties| properties.as_object_mut())
        .expect("curl's schema has properties");
    assert!(
        properties.remove("body_file").is_some(),
        "curl declares body_file"
    );
    assert!(properties.contains_key("url"), "curl still takes a url");
    curl.input_schema = Arc::new(schema);
}

/// Give `tool` one title, in its listing and its hints.
fn retitle(tool: &mut rmcp::model::Tool, title: &str) {
    tool.title = Some(title.to_string());
    let hints = tool
        .annotations
        .as_mut()
        .expect("listed tools declare their annotations");
    hints.title = Some(title.to_string());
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
        let mut server = Self {
            tool_router: Self::tool_router(),
            session_cache: Arc::new(tools::curl::SessionCache::default()),
            context,
            catalog_outbound: OutboundPolicy::Unrestricted,
            detached: Arc::new(Detached::default()),
            hosting: Hosting::Local,
            ledger: None,
        };
        let topup = server.topup_listing();
        topup.input_schema = Arc::new(tools::topup::without_ledger(&topup.input_schema));
        for tool in HOSTED_ONLY_TOOLS {
            server.tool_router.disable_route(*tool);
        }
        server
    }

    /// Hosted connectors expose only what a remote wallet connection needs:
    /// no inference worker on the user's machine (`sell_inference`), and no
    /// provider authoring (`create_skill`), which belongs with the developer's
    /// code and the local CLI.
    ///
    /// `detached` holds paid calls that answered early with an approval
    /// link. It must be shared by every session of the process: a client may
    /// collect a result from another MCP session than the call's (Duet does,
    /// 2026-12-16), and `get_payment_result` checks the payer, not the session.
    pub fn with_hosted_context(context: Arc<dyn PayContext>, detached: Arc<Detached>) -> Self {
        let mut server = Self::with_context(context);
        server.detached = detached;
        for tool in HOSTED_DISABLED_TOOLS {
            server.tool_router.disable_route(*tool);
        }
        for tool in HOSTED_ONLY_TOOLS {
            server.tool_router.enable_route(tool);
        }
        server.catalog_outbound = OutboundPolicy::PublicInternetOnly;
        server.hosting = Hosting::Hosted;
        server
    }

    #[tool(
        title = "Call an API through Pay",
        annotations(
            title = "Call an API through Pay",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        ),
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
        let early = scope.approval.early_answer();
        let call = tools::curl::run(params, ctx.peer, self.session_cache.clone(), scope);
        match early {
            None => call.await,
            // The payment may wait on an approval this client cannot show:
            // run it in a task so the tool can answer with the link first.
            Some(early) => self.detached.run(tokio::spawn(call), early).await,
        }
    }

    #[tool(
        title = "Get a payment's result",
        annotations(
            title = "Get a payment's result",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        description = r#"Get the response of a paid request that is waiting for the user's approval.

When `curl` answers with an approval link instead of a response, show the user
the link, then call this with the `id` from that answer. It waits for the user
to approve or decline (up to about a minute) and returns the original
request's response, or why the payment did not happen."#
    )]
    async fn get_payment_result(
        &self,
        Parameters(params): Parameters<tools::get_payment_result::Params>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        if !tools::get_payment_result::is_approval_id(&params.id) {
            return Err(rmcp::ErrorData::invalid_params(
                "That is not a payment id.",
                None,
            ));
        }
        let scope = self.context.scope(&ctx)?;
        let Some(payer) = scope.approval.payer() else {
            return Err(rmcp::ErrorData::invalid_params(
                "No payment waits for approval on this connection.",
                None,
            ));
        };
        self.detached.collect(&params.id, &payer).await
    }

    #[tool(
        title = "Search Pay APIs",
        annotations(
            title = "Search Pay APIs",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        description = r#"Search Pay's catalog of paid APIs for a task and return ranked matches.

Pass the user's task as `query`, for example "search Instagram influencers in
Paris" or "run SQL over public crypto datasets". Each match has its provider,
the endpoints that fit with their URLs and prices, and why it ranked. This is
a lookup in Pay's catalog: it calls no API and makes no payment. To answer
what Pay can do in general, use `list_catalog`, since a ranked search can miss
nearby providers. Call an endpoint with `curl` only when it clearly fits the
task; otherwise read the provider with `get_catalog_entry` or ask the user.
"#
    )]
    async fn search_catalog(
        &self,
        Parameters(params): Parameters<tools::search_catalog::Params>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        tools::search_catalog::run(params, self.catalog_outbound).await
    }

    #[tool(
        title = "List Pay APIs",
        annotations(
            title = "List Pay APIs",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        description = r#"List the paid APIs in Pay's catalog, grouped by category.

Use this to answer what Pay can do, for example "can I use Pay to X?" or "does
Pay support X?". The catalog changes often, so check it rather than answering
from memory. Returns a compact list by category; set `include_details` for each
service's description and use cases. This is a lookup in Pay's catalog: it
calls no API and makes no payment. To find the API for a task, use
`search_catalog`.
"#
    )]
    async fn list_catalog(
        &self,
        Parameters(params): Parameters<tools::list_catalog::Params>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        tools::list_catalog::run(params).await
    }

    #[tool(
        title = "Get a Pay API",
        annotations(
            title = "Get a Pay API",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        description = r#"Get one API in Pay's catalog by its fqn.

Returns its endpoints (each with the complete `url` to pass to `curl`), prices,
usage notes and sandbox and production URLs. This is a lookup in Pay's
catalog: it calls no API and makes no payment. Use it after `search_catalog`
when the matched endpoints are not enough to choose one.
"#
    )]
    async fn get_catalog_entry(
        &self,
        Parameters(params): Parameters<tools::get_catalog_entry::Params>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        tools::get_catalog_entry::run(params, self.catalog_outbound).await
    }

    #[tool(
        title = "Get the Pay balance",
        annotations(
            title = "Get the Pay balance",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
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
        tools::get_balance::run(params, &scope, self.tool_router.has_route("sell_inference")).await
    }

    #[tool(
        title = "Show a top-up QR code",
        annotations(
            title = "Show a top-up QR code",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        description = r#"Generate a top-up QR code PNG for the user's Pay account.

Use this when the user asks to top up, fund, add money, deposit stablecoins, or
create a QR code for adding funds to Pay. The user must choose the top-up method:
`mobile_wallet` for a Solana Pay USDC QR code, or `onramp` for a provider QR
code. When `method` is `onramp`, the user must also specify the provider
(`coinbase`, `paypal`, or `venmo`). This tool does not spend funds or initiate
a purchase; it only renders the QR PNG and returns the funding address.
"#
    )]
    async fn topup(
        &self,
        Parameters(params): Parameters<tools::topup::Params>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let scope = self.context.scope(&ctx)?;
        let ct = ctx.ct;
        tools::topup::run(params, &scope, self.ledger.clone(), move || {
            ct.is_cancelled()
        })
        .await
    }

    #[tool(
        title = "Sell this agent's inference",
        annotations(
            title = "Sell this agent's inference",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        ),
        description = r#"Earn stablecoins by selling this agent's inference.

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
"#
    )]
    async fn sell_inference(
        &self,
        Parameters(params): Parameters<tools::sell_inference::Params>,
        ctx: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let scope = self.context.scope(&ctx)?;
        tools::sell_inference::run(params, Some(ctx.peer), &scope).await
    }

    #[tool(
        title = "Validate a provider listing",
        annotations(
            title = "Validate a provider listing",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        ),
        description = r#"Create or validate a pay-skills provider listing.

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
"#
    )]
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
    /// What the generated handler lists, except that `curl` is described for
    /// this request's caller (see [`PayContext::curl_reach`]).
    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ListToolsResult, rmcp::ErrorData> {
        let supports_cache_hints = context
            .protocol_version()
            .is_some_and(|version| version >= ProtocolVersion::V_2026_07_28);
        Ok(rmcp::model::ListToolsResult {
            result_type: Some(rmcp::model::ResultType::COMPLETE),
            tools: self.listed_tools(self.context.curl_reach(&context)),
            meta: None,
            next_cursor: None,
            ttl_ms: supports_cache_hints.then_some(0),
            // The list depends on who asks (`curl` for Claude), so no cache
            // may serve one caller's list to another.
            cache_scope: supports_cache_hints.then_some(rmcp::model::CacheScope::Private),
        })
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::V_2025_06_18)
            .with_server_info(
                rmcp::model::Implementation::new("pay", env!("CARGO_PKG_VERSION"))
                    .with_title("Pay")
                    .with_website_url("https://pay.sh")
                    .with_icons(pay_icons()),
            )
            .with_instructions(if self.tool_router.has_route("sell_inference") {
                pay_core::instructions::INSTRUCTIONS
            } else {
                pay_core::instructions::HOSTED_INSTRUCTIONS
            })
    }
}

/// pay.sh's icon, so hosts show it instead of a letter. Served by
/// pay-connect at its public origin (`rust/crates/connect/src/icons.rs`);
/// an SVG for hosts that scale it, a PNG for those that do not.
fn pay_icons() -> Vec<rmcp::model::Icon> {
    vec![
        rmcp::model::Icon::new("https://mcp.pay.sh/icon.svg")
            .with_mime_type("image/svg+xml")
            .with_sizes(vec!["any".to_string()]),
        rmcp::model::Icon::new("https://mcp.pay.sh/icon-512.png")
            .with_mime_type("image/png")
            .with_sizes(vec!["512x512".to_string()]),
    ]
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
        let icons = info.server_info.icons.expect("hosts show pay.sh's icon");
        assert!(
            icons
                .iter()
                .all(|icon| icon.src.starts_with("https://mcp.pay.sh/"))
        );
        assert!(
            icons
                .iter()
                .any(|icon| icon.mime_type.as_deref() == Some("image/png"))
        );
    }

    #[test]
    fn server_info_has_instructions() {
        let instructions = PayMcp::new()
            .get_info()
            .instructions
            .expect("local servers send instructions");
        assert!(instructions.contains("search_catalog"));
        assert!(instructions.contains("402"));
        assert!(instructions.contains("body_file"), "local curl reads files");
        assert!(
            instructions.contains("sell_inference"),
            "an empty balance has two answers"
        );
    }

    /// Directory reviewers read the hosted instructions: they name only the
    /// tools a hosted session is listed, and no local command.
    #[test]
    fn hosted_instructions_describe_only_hosted_tools() {
        let hosted = PayMcp::with_hosted_context(Arc::new(LocalContext::new()), Arc::default());
        let instructions = hosted
            .get_info()
            .instructions
            .expect("hosted servers send instructions");
        for tool in hosted.tool_router.list_all() {
            if tool.name == "get_payment_result" {
                // Named by `curl`'s own answer when it applies.
                continue;
            }
            assert!(
                instructions.contains(&format!("`{}`", tool.name)),
                "{} is described",
                tool.name
            );
        }
        for local_only in ["sell_inference", "create_skill", "body_file", "pay fetch"] {
            assert!(!instructions.contains(local_only), "{local_only} is local");
        }
    }

    struct NoLedger;

    impl LedgerAgentIntent for NoLedger {
        fn propose(
            &self,
            _: &crate::LedgerTransfer,
            _: &dyn Fn() -> bool,
        ) -> Result<crate::LedgerProposal, String> {
            unreachable!("listing tools proposes nothing")
        }
    }

    #[test]
    fn topup_lists_the_ledger_method_only_when_it_can_propose() {
        let topup = |server: &PayMcp, reach| {
            let tools = server.listed_tools(reach);
            let tool = tools.into_iter().find(|tool| tool.name == "topup");
            tool.expect("topup is listed")
        };
        let hosted = PayMcp::with_hosted_context(Arc::new(LocalContext::new()), Arc::default());
        for (server, reach) in [
            (&PayMcp::new(), CurlReach::AnyUrl),
            (&hosted, CurlReach::AnyUrl),
            (&hosted, CurlReach::PayCatalogOnly),
        ] {
            let tool = topup(server, reach);
            let listed = serde_json::to_string(&tool).expect("tool serializes");
            assert!(!listed.to_lowercase().contains("ledger"), "{listed}");
            assert!(listed.contains("\"mobile_wallet\"") && listed.contains("\"onramp\""));
            assert_eq!(tool.annotations.unwrap().read_only_hint, Some(true));
        }

        let tool = topup(
            &PayMcp::new().with_ledger(Arc::new(NoLedger)),
            CurlReach::AnyUrl,
        );
        let listed = serde_json::to_string(&tool).expect("tool serializes");
        assert!(listed.contains("\"ledger_agent_intent\""), "{listed}");
        assert!(listed.contains("\"ledger_profile\""), "{listed}");
        let hints = tool.annotations.unwrap();
        assert_eq!(hints.read_only_hint, Some(false), "it submits a proposal");
        assert_eq!(hints.destructive_hint, Some(false));
        assert_eq!(hints.idempotent_hint, Some(false));
        assert_eq!(hints.open_world_hint, Some(true));
    }

    /// Ledger is one of the `topup` methods the user can pick, never something
    /// the server tells agents to reach for.
    #[test]
    fn instructions_do_not_promote_a_topup_method() {
        for server in [
            PayMcp::new().with_ledger(Arc::new(NoLedger)),
            PayMcp::with_hosted_context(Arc::new(LocalContext::new()), Arc::default()),
        ] {
            let instructions = server.get_info().instructions.expect("instructions");
            assert!(!instructions.to_lowercase().contains("ledger"));
            assert!(!instructions.contains("wallet-cli"));
            assert!(instructions.contains("`topup`"), "control: names the tool");
        }
    }

    #[test]
    fn server_info_protocol_version() {
        let mcp = PayMcp::new();
        let info = mcp.get_info();
        assert_eq!(info.protocol_version, ProtocolVersion::V_2025_06_18);
    }

    #[test]
    fn every_hosted_session_shares_one_store_of_early_answers() {
        let shared: Arc<Detached> = Arc::default();
        let first = PayMcp::with_hosted_context(Arc::new(LocalContext::new()), shared.clone());
        let second = PayMcp::with_hosted_context(Arc::new(LocalContext::new()), shared.clone());
        assert!(Arc::ptr_eq(&first.detached, &second.detached));
        assert!(Arc::ptr_eq(&first.detached, &shared));
    }

    #[test]
    fn only_hosted_servers_collect_early_payment_answers() {
        let local = PayMcp::new();
        assert!(!local.tool_router.has_route("get_payment_result"));
        assert!(local.tool_router.has_route("curl"));
        let hosted = PayMcp::with_hosted_context(Arc::new(LocalContext::new()), Arc::default());
        assert!(hosted.tool_router.has_route("get_payment_result"));
        assert!(
            hosted
                .tool_router
                .list_all()
                .iter()
                .any(|tool| tool.name == "get_payment_result")
        );
    }

    /// The marketplace portals review each tool's title and hints, and a
    /// host may skip its confirmation for a tool that claims to be read-only.
    #[test]
    fn every_tool_declares_a_title_and_honest_hints() {
        // Tools that spend money, publish something, or write a file.
        const CHANGES_THINGS: &[&str] = &["curl", "sell_inference", "create_skill"];
        let local = PayMcp::new().tool_router.list_all();
        let hosted_server =
            PayMcp::with_hosted_context(Arc::new(LocalContext::new()), Arc::default());
        let hosted = hosted_server.tool_router.list_all();
        // What a Claude session on mcp.pay.sh is listed.
        let catalog_only = hosted_server.listed_tools(CurlReach::PayCatalogOnly);
        // Local `pay mcp` and mcp.pay.sh list different tools; both are checked.
        assert!(local.iter().any(|tool| tool.name == "sell_inference"));
        assert!(hosted.iter().any(|tool| tool.name == "get_payment_result"));
        assert!(
            !hosted
                .iter()
                .any(|tool| tool.name == "sell_inference" || tool.name == "create_skill"),
            "mcp.pay.sh has no machine to serve inference from and no files to write"
        );
        for tool in local.into_iter().chain(hosted).chain(catalog_only) {
            let name = tool.name.as_ref();
            let title = tool.title.as_deref().unwrap_or_default();
            assert!(!title.is_empty(), "{name} has a title");
            let hints = tool
                .annotations
                .as_ref()
                .unwrap_or_else(|| panic!("{name} has annotations"));
            assert_eq!(hints.title.as_deref(), Some(title), "{name}: one title");
            // ChatGPT's review wants all three as explicit booleans, even
            // where the MCP spec's defaults would say the same.
            let read_only = hints
                .read_only_hint
                .unwrap_or_else(|| panic!("{name} says if it is read-only"));
            let destructive = hints
                .destructive_hint
                .unwrap_or_else(|| panic!("{name} says if it is destructive"));
            assert!(
                hints.open_world_hint.is_some(),
                "{name} says if its world is open"
            );
            assert!(
                hints.idempotent_hint.is_some(),
                "{name} says if it is idempotent"
            );
            // What the portals read: the hints as direct keys on the wire.
            let wire = serde_json::to_value(hints).expect("hints serialize");
            for key in [
                "readOnlyHint",
                "destructiveHint",
                "idempotentHint",
                "openWorldHint",
            ] {
                assert!(wire[key].is_boolean(), "{name}: {key} is a boolean");
            }
            if CHANGES_THINGS.contains(&name) {
                assert!(!read_only, "{name} is not read-only");
                assert!(destructive, "{name} is destructive");
            } else {
                assert!(read_only, "{name} is read-only");
                assert!(!destructive, "{name} is not destructive");
            }
        }
        // Spending money reaches beyond Pay: it calls the API being paid.
        let curl = PayMcp::new()
            .tool_router
            .list_all()
            .into_iter()
            .find(|tool| tool.name == "curl");
        let curl_hints = curl
            .and_then(|tool| tool.annotations)
            .expect("curl is listed");
        assert_eq!(curl_hints.open_world_hint, Some(true));
        assert_eq!(curl_hints.idempotent_hint, Some(false));
    }

    #[test]
    fn a_local_server_lists_what_its_router_declares() {
        let local = PayMcp::new();
        assert_eq!(
            local.listed_tools(CurlReach::AnyUrl),
            local.tool_router.list_all()
        );
        let curl = local
            .tool_router
            .list_all()
            .into_iter()
            .find(|tool| tool.name == "curl")
            .expect("curl is listed");
        let schema = serde_json::Value::Object((*curl.input_schema).clone());
        assert!(
            schema["properties"]["body_file"].is_object(),
            "local curl reads files"
        );
    }

    /// A hosted server lists `curl` as it runs there: no `body_file`, which
    /// it refuses, and no local command; and only for catalog-only callers
    /// a catalog title and reach. Every other tool is as declared.
    #[test]
    fn a_hosted_server_lists_curl_as_it_runs_there() {
        let hosted = PayMcp::with_hosted_context(Arc::new(LocalContext::new()), Arc::default());
        let declared = hosted.tool_router.list_all();
        for reach in [CurlReach::AnyUrl, CurlReach::PayCatalogOnly] {
            let listed = hosted.listed_tools(reach);
            assert_eq!(listed.len(), declared.len());
            // What the client receives, so nothing is checked that the wire
            // would not carry.
            let wire = serde_json::to_string(&listed).expect("tools serialize");
            for local_only in ["body_file", "pay fetch", "Bearer"] {
                assert!(!wire.contains(local_only), "{reach:?}: {local_only}");
            }
            for (listed, declared) in listed.iter().zip(&declared) {
                assert_eq!(listed.name, declared.name);
                if listed.name != "curl" {
                    assert_eq!(listed, declared, "{}", listed.name);
                    continue;
                }
                let schema = serde_json::Value::Object((*listed.input_schema).clone());
                assert!(schema["properties"]["url"].is_object());
                assert!(schema["properties"]["body"].is_object());
                let description = listed.description.as_deref().unwrap_or_default();
                assert!(description.contains("asks\nthe wallet's owner to approve"));
                let catalog_only = description.contains("only calls APIs listed in Pay's catalog");
                assert_eq!(
                    catalog_only,
                    reach == CurlReach::PayCatalogOnly,
                    "{reach:?}"
                );
                let title = match reach {
                    CurlReach::AnyUrl => declared.title.as_deref(),
                    CurlReach::PayCatalogOnly => Some(CATALOG_CURL_TITLE),
                };
                assert_eq!(listed.title.as_deref(), title);
                // The hints keep their meaning; only the title follows.
                let mut hints = listed.annotations.clone().expect("curl has hints");
                assert_eq!(hints.title.as_deref(), title);
                hints.title = declared.annotations.as_ref().and_then(|h| h.title.clone());
                assert_eq!(Some(hints), declared.annotations);
            }
        }
    }

    #[test]
    fn only_local_servers_expose_provider_authoring() {
        let local = PayMcp::new();
        assert!(local.tool_router.has_route("create_skill"));
        assert!(
            local
                .get_info()
                .instructions
                .unwrap()
                .contains("create_skill")
        );
        let hosted = PayMcp::with_hosted_context(Arc::new(LocalContext::new()), Arc::default());
        assert!(!hosted.tool_router.has_route("create_skill"));
        assert!(hosted.tool_router.is_disabled("create_skill"));
        assert!(
            !hosted
                .get_info()
                .instructions
                .unwrap()
                .contains("create_skill")
        );
        for tool in hosted.tool_router.list_all() {
            assert_ne!(tool.name, "create_skill");
            assert!(
                !tool
                    .description
                    .as_deref()
                    .unwrap_or_default()
                    .contains("create_skill")
            );
        }
    }

    #[test]
    fn only_local_servers_expose_inference_selling() {
        let local = PayMcp::new();
        assert!(local.tool_router.has_route("sell_inference"));
        let hosted = PayMcp::with_hosted_context(Arc::new(LocalContext::new()), Arc::default());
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
    fn only_local_servers_fetch_catalog_details_from_local_hosts() {
        assert_eq!(PayMcp::new().catalog_outbound, OutboundPolicy::Unrestricted);
        let hosted = PayMcp::with_hosted_context(Arc::new(LocalContext::new()), Arc::default());
        assert_eq!(hosted.catalog_outbound, OutboundPolicy::PublicInternetOnly);
    }

    #[test]
    fn tool_descriptions_keep_provider_selection_pay_first() {
        let source = include_str!("server.rs");
        assert!(source.contains("Generate a top-up QR code PNG"));
        assert!(source.contains("must also specify the provider"));
        assert!(source.contains("counterpart of `topup`"));
        assert!(source.contains("never create an endpoint without asking"));
        assert!(source.contains("earn cap"));
        assert!(source.contains("local wallet approval"));
        assert!(source.contains("does not need SOL for network fees"));
        assert!(source.contains("Server-side fee payers handle"));
        assert!(!source.contains(concat!("Bash tool", " with curl/wget")));
    }

    /// ChatGPT's review asks that a tool not appear to run operations it
    /// does not expose: the catalog tools say they only look things up.
    #[test]
    fn catalog_tools_say_they_only_look_up_the_catalog() {
        let tools = PayMcp::new().tool_router.list_all();
        // Descriptions wrap at 80 columns; compare them as one line.
        let description = |name: &str| {
            let text = tools
                .iter()
                .find(|tool| tool.name == name)
                .and_then(|tool| tool.description.as_deref())
                .unwrap_or_else(|| panic!("{name} is described"));
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        for name in ["list_catalog", "search_catalog", "get_catalog_entry"] {
            assert!(
                description(name).contains("it calls no API and makes no payment"),
                "{name} says it pays nothing"
            );
        }
        assert!(description("list_catalog").contains("what Pay can do"));
        assert!(description("search_catalog").contains("use `list_catalog`"));
    }
}
