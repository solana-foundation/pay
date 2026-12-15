use std::io::Write;

use base64::{Engine as _, engine::general_purpose};
use flate2::{Compression, write::ZlibEncoder};
use qrcode::{Color as QrColor, QrCode};
use rmcp::model::CallToolResult;
use rmcp::schemars;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::wallet_cli::{LedgerTopup, Profile, ProposedTransfer, TransferProposal};

const USDC_MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
const DEFAULT_AMOUNT_USDC: f64 = 5.0;
const DEFAULT_PIXELS_PER_MODULE: u32 = 8;
const QUIET_ZONE_MODULES: u32 = 4;

const LEDGER_UNAVAILABLE: &str = "Ledger top-ups need `wallet-cli` with an enrolled Agent Intent \
     profile on the machine running `pay mcp`. Use `mobile_wallet` or `onramp` instead.";
const LEDGER_INSTRUCTIONS: &str = "Send the user target_url to approve the transfer on their Ledger; \
     when they reply, call get_balance before retrying the paid call. If they rejected it, do not \
     propose another unless they ask.";
/// What `get_balance` and a failed paid `curl` tell the agent when `wallet-cli`
/// is installed but has no enrolled profile.
pub(crate) const LEDGER_ENROLL_HINT: &str = "Ledger top-ups are one step away: `wallet-cli` is \
     installed but has no enrolled Agent Intent profile. When the balance cannot cover the whole \
     task or the next paid call and the user has a Ledger, suggest enrolling once with \
     `wallet-cli agent-intent enroll` (see its `--help`; approved on the device), then \
     `wallet-cli agent-intent sync --profile <profile>`; `topup` with `method: \"ledger\"` then \
     works without restarting.";
/// The same, when Ledger top-ups are set up.
pub(crate) const LEDGER_TOPUP_HINT: &str = "Ledger top-ups are set up: when the balance cannot \
     cover the whole task (price × every call it needs, counting calls for input still to come) \
     or the next paid call, call `topup` with `method: \"ledger\"` before that call (5 USDC, or \
     the shortfall if larger) and send the user `target_url`, unless they rejected one in this \
     conversation or one still awaits their approval; nothing moves until they approve it on \
     their Ledger.";
/// The same, when this machine has no `wallet-cli`.
pub(crate) const LEDGER_INSTALL_HINT: &str = "Ledger top-ups need Ledger's `wallet-cli`, which \
     is not installed here. When the balance cannot cover the whole task or the next paid call \
     and the user has a Ledger, offer to set it up, and run each step only after they agree: \
     `npm i -g @ledgerhq/wallet-cli`, then `wallet-cli agent-intent enroll` (see its `--help`; the \
     user approves it once on their Ledger), then `wallet-cli agent-intent sync --profile \
     <profile>`. Guide: https://developers.ledger.com/docs/ai-tools/agent-intent. `topup` with \
     `method: \"ledger\"` then works without restarting.";
const LEDGER_DESCRIPTION: &str = "Top up Pay";

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TopupMethod {
    MobileWallet,
    Onramp,
    Ledger,
}

impl TopupMethod {
    fn as_str(self) -> &'static str {
        match self {
            Self::MobileWallet => "mobile_wallet",
            Self::Onramp => "onramp",
            Self::Ledger => "ledger",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OnrampProvider {
    Coinbase,
    Paypal,
    Venmo,
}

impl OnrampProvider {
    fn as_str(self) -> &'static str {
        match self {
            Self::Coinbase => "coinbase",
            Self::Paypal => "paypal",
            Self::Venmo => "venmo",
        }
    }

    fn url(self) -> &'static str {
        match self {
            Self::Coinbase => "https://www.coinbase.com/",
            Self::Paypal => "https://www.paypal.com/",
            Self::Venmo => "https://venmo.com/",
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct Params {
    /// Top-up flow. Use mobile_wallet for a Solana Pay USDC request, onramp for a provider URL,
    /// or ledger to propose a USDC transfer the user approves on their Ledger.
    pub method: TopupMethod,
    /// Required when method is onramp. Supported values: coinbase, paypal, venmo.
    #[serde(default)]
    pub onramp: Option<OnrampProvider>,
    /// Account name or Solana address to fund. Defaults to the active/default mainnet Pay account.
    /// With ledger, only a mainnet Pay account configured on this machine.
    #[serde(default)]
    pub account: Option<String>,
    /// USDC amount for mobile_wallet and ledger. Defaults to 5. Use 0 to omit the amount
    /// (mobile_wallet only).
    #[serde(default)]
    pub amount_usdc: Option<f64>,
    /// Ledger only: Agent Intent profile id. Optional when only one is enrolled.
    #[serde(default)]
    pub ledger_profile: Option<String>,
    /// Ledger only: sending Solana account on the user's Ledger, as a wallet-cli label such as
    /// solana-1. Defaults to `PAY_LEDGER_ACCOUNT`, else the only Solana account; with several,
    /// the tool lists them.
    #[serde(default)]
    pub ledger_account: Option<String>,
    /// QR PNG scale. Defaults to 8 pixels per QR module; valid range is 1..=32.
    #[serde(default)]
    pub pixels_per_module: Option<u32>,
}

#[derive(Debug, Serialize)]
struct TopupResponse {
    method: &'static str,
    provider: Option<&'static str>,
    account: String,
    funding_address: String,
    target_url: String,
    /// Absent on a hosted server, which keeps no files.
    #[serde(skip_serializing_if = "Option::is_none")]
    png_path: Option<String>,
    mime_type: &'static str,
    amount_usdc: Option<f64>,
    instructions: &'static str,
    /// Ledger only: the Agent Intent proposal, when the service returned its id.
    #[serde(skip_serializing_if = "Option::is_none")]
    intent_id: Option<String>,
    /// Ledger only: the address on the user's Ledger that sends the funds.
    #[serde(skip_serializing_if = "Option::is_none")]
    sender: Option<String>,
}

struct ResolvedAccount {
    label: String,
    address: String,
}

pub async fn run(
    params: Params,
    scope: &crate::context::CallScope,
    ledger: Option<&LedgerTopup>,
    is_cancelled: impl Fn() -> bool + Send + 'static,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let accounts = match scope.accounts.load() {
        Ok(accounts) => accounts,
        Err(err) => {
            return Ok(super::tool_error(format!(
                "Failed to load Pay accounts: {err}"
            )));
        }
    };
    let requested = params
        .account
        .as_deref()
        .or(scope.account_override.as_deref());
    let account = match resolve_account(requested, &accounts) {
        Ok(account) => account,
        Err(message) => return Ok(super::tool_error(message)),
    };
    let pixels_per_module = params
        .pixels_per_module
        .unwrap_or(DEFAULT_PIXELS_PER_MODULE);
    if !(1..=32).contains(&pixels_per_module) {
        return Ok(super::tool_error(
            "`pixels_per_module` must be between 1 and 32",
        ));
    }

    let amount_usdc = match validate_amount(params.amount_usdc) {
        Ok(amount_usdc) => amount_usdc,
        Err(message) => return Ok(super::tool_error(message)),
    };
    let mut intent_id = None;
    let mut sender = None;
    let (provider, target_url, response_amount, instructions) = match params.method {
        TopupMethod::MobileWallet => (
            None,
            solana_pay_url(&account.address, amount_usdc),
            (amount_usdc > 0.0).then_some(amount_usdc),
            "Scan with a Solana mobile wallet and send USDC to this Pay account.",
        ),
        TopupMethod::Onramp => {
            let Some(provider) = params.onramp else {
                return Ok(super::tool_error(
                    "`onramp` is required when `method` is `onramp`",
                ));
            };
            (
                Some(provider),
                provider.url().to_string(),
                None,
                "Open the onramp provider, buy USDC or another supported stablecoin, then withdraw/send to the funding address.",
            )
        }
        TopupMethod::Ledger => {
            let proposed = match propose_ledger_topup(
                &params,
                scope,
                ledger,
                &accounts,
                &account,
                amount_usdc,
                is_cancelled,
            )
            .await
            {
                Ok(proposed) => proposed,
                Err(message) => return Ok(super::tool_error(message)),
            };
            intent_id = proposed.intent_id;
            sender = proposed.sender;
            (
                None,
                proposed
                    .deeplink
                    .unwrap_or_else(|| crate::wallet_cli::REVIEW_APP_URL.to_string()),
                Some(amount_usdc),
                LEDGER_INSTRUCTIONS,
            )
        }
    };

    let png = match encode_qr_png(&target_url, pixels_per_module) {
        Ok(png) => png,
        Err(err) => return Ok(super::tool_error(format!("Failed to encode QR PNG: {err}"))),
    };
    let png_path = match scope.local_files.as_ref() {
        Some(files) => match png_path_or_error(
            write_qr_png(files, params.method, &account.address, &png),
            params.method,
        ) {
            Ok(path) => path,
            Err(message) => return Ok(super::tool_error(message)),
        },
        None => None,
    };

    let response = TopupResponse {
        method: params.method.as_str(),
        provider: provider.map(OnrampProvider::as_str),
        account: account.label,
        funding_address: account.address,
        target_url,
        png_path,
        mime_type: "image/png",
        amount_usdc: response_amount,
        instructions,
        intent_id,
        sender,
    };
    let json = match serde_json::to_string_pretty(&response) {
        Ok(json) => json,
        Err(err) => {
            return Ok(super::tool_error(format!(
                "Failed to serialize response: {err}"
            )));
        }
    };
    let image = general_purpose::STANDARD.encode(&png);

    Ok(CallToolResult::success(vec![
        rmcp::model::ContentBlock::text(json),
        rmcp::model::ContentBlock::image(image, "image/png"),
    ]))
}

/// Propose a USDC transfer from the user's Ledger to `account`. The recipient
/// is always a Pay account configured on this machine, never an address the
/// agent supplied.
async fn propose_ledger_topup(
    params: &Params,
    scope: &crate::context::CallScope,
    ledger: Option<&LedgerTopup>,
    accounts: &pay_core::accounts::AccountsFile,
    account: &ResolvedAccount,
    amount_usdc: f64,
    is_cancelled: impl Fn() -> bool + Send + 'static,
) -> Result<ProposedTransfer, String> {
    let wallet_cli = match ledger {
        Some(LedgerTopup::Ready(wallet_cli) | LedgerTopup::NeedsEnrollment(wallet_cli)) => {
            wallet_cli.clone()
        }
        Some(LedgerTopup::Missing) => {
            return Err(format!(
                "{LEDGER_INSTALL_HINT} Until then, use `mobile_wallet` or `onramp`."
            ));
        }
        None => return Err(LEDGER_UNAVAILABLE.to_string()),
    };
    let mainnet = pay_core::accounts::MAINNET_NETWORK;
    if let Some(network) = scope.network_override.as_deref().filter(|n| *n != mainnet) {
        return Err(format!(
            "Ledger top-ups fund mainnet Pay accounts only; this server enforces {network}."
        ));
    }
    if !is_configured_mainnet_address(&account.address, accounts) {
        return Err(format!(
            "Ledger top-ups fund Pay accounts configured on this machine only; `{}` is not one. \
             Run `pay account list` to see them.",
            account.label
        ));
    }
    let amount = format_usdc_amount(amount_usdc);
    if amount == "0" {
        return Err("`amount_usdc` must be at least 0.000001 for `ledger`".to_string());
    }

    let profile = (params.ledger_profile.as_deref())
        .or(wallet_cli.default_profile())
        .map(str::to_string);
    let sender = (params.ledger_account.as_deref())
        .or(wallet_cli.default_account())
        .map(str::to_string);
    let recipient = account.address.clone();
    tokio::task::spawn_blocking(move || {
        let profile = choose_profile(profile, wallet_cli.enrolled_profiles()?)?;
        let sender = match sender {
            Some(sender) => sender,
            None => only_solana_account(wallet_cli.solana_accounts()?, &profile)?,
        };
        // rmcp drops the response of a cancelled call without stopping this
        // task, and a proposal nobody receives the link for invites a duplicate.
        if is_cancelled() {
            return Err("The call was cancelled; nothing was proposed.".to_string());
        }
        let proposed = wallet_cli.propose(&TransferProposal {
            profile: &profile,
            account: &sender,
            recipient: &recipient,
            amount: &amount,
            ticker: "USDC",
            mint: USDC_MINT,
            description: LEDGER_DESCRIPTION,
        });
        // Cancelled mid-send: an intent may exist that nobody will see.
        if is_cancelled() {
            tracing::warn!(
                %profile,
                outcome = ?proposed.as_ref().map(|proposed| &proposed.intent_id),
                "Ledger top-up proposed for a cancelled call; reject it in the Agent Intent \
                 app or with `wallet-cli agent-intent cancel`"
            );
        }
        proposed
    })
    .await
    .map_err(|err| format!("Ledger top-up failed: {err}"))?
}

fn is_configured_mainnet_address(
    address: &str,
    accounts: &pay_core::accounts::AccountsFile,
) -> bool {
    accounts
        .accounts
        .get(pay_core::accounts::MAINNET_NETWORK)
        .is_some_and(|named| {
            named
                .values()
                .any(|account| account.pubkey.as_deref() == Some(address))
        })
}

/// The requested profile when it is enrolled, or the only enrolled one.
fn choose_profile(requested: Option<String>, enrolled: Vec<Profile>) -> Result<String, String> {
    if enrolled.is_empty() {
        return Err(
            "No Agent Intent profile is enrolled in `wallet-cli`. The user can enroll once with \
             `wallet-cli agent-intent enroll` (see its `--help`; approved on their Ledger) and \
             call `topup` again, or use `mobile_wallet` or `onramp`."
                .to_string(),
        );
    }
    let choices = describe_profiles(&enrolled);
    match requested {
        Some(profile) if enrolled.iter().any(|p| p.id == profile) => Ok(profile),
        None if enrolled.len() == 1 => Ok(enrolled
            .into_iter()
            .next()
            .map(|p| p.id)
            .unwrap_or_default()),
        Some(profile) => Err(format!(
            "`{profile}` is not an enrolled Agent Intent profile. Ask the user which one to use: \
             {choices}. Pass its id as `ledger_profile`, or set `PAY_LEDGER_PROFILE` for `pay mcp`."
        )),
        None => Err(format!(
            "Several Agent Intent profiles are enrolled. Ask the user which one to use: \
             {choices}. Pass its id as `ledger_profile`, or set `PAY_LEDGER_PROFILE` for `pay mcp`."
        )),
    }
}

/// `id (name, source, date)` for each profile, as `wallet-cli` lists them.
fn describe_profiles(profiles: &[Profile]) -> String {
    let described: Vec<String> = profiles
        .iter()
        .map(|profile| {
            let date = profile
                .created_at
                .as_deref()
                .map(|at| at.get(..10).unwrap_or(at));
            let details: Vec<&str> = [
                profile.display_name.as_deref(),
                profile.source.as_deref(),
                date,
            ]
            .into_iter()
            .flatten()
            .filter(|detail| !detail.is_empty())
            .collect();
            if details.is_empty() {
                profile.id.clone()
            } else {
                format!("{} ({})", profile.id, details.join(", "))
            }
        })
        .collect();
    described.join("; ")
}

/// The only Solana account in the `wallet-cli` session.
fn only_solana_account(mut accounts: Vec<String>, profile: &str) -> Result<String, String> {
    match accounts.len() {
        1 => Ok(accounts.remove(0)),
        0 => Err(format!(
            "No Solana account is in the `wallet-cli` session. Run `wallet-cli agent-intent sync \
             --profile {profile}`, then call `topup` again."
        )),
        _ => Err(format!(
            "Ask the user which Ledger account sends the USDC: {}. Pass it as `ledger_account` \
             with `ledger_profile` `{profile}`, or set `PAY_LEDGER_ACCOUNT` for `pay mcp`.",
            accounts.join(", ")
        )),
    }
}

/// The Ledger hint for a balance or payment on `network`. Ledger top-ups fund
/// mainnet only.
pub(crate) fn ledger_topup_hint(
    ledger: Option<&LedgerTopup>,
    network: &str,
) -> Option<&'static str> {
    if network != pay_core::accounts::MAINNET_NETWORK {
        return None;
    }
    match ledger? {
        LedgerTopup::Ready(_) => Some(LEDGER_TOPUP_HINT),
        LedgerTopup::NeedsEnrollment(_) => Some(LEDGER_ENROLL_HINT),
        LedgerTopup::Missing => Some(LEDGER_INSTALL_HINT),
    }
}

fn resolve_account(
    account: Option<&str>,
    accounts: &pay_core::accounts::AccountsFile,
) -> Result<ResolvedAccount, String> {
    let mainnet = pay_core::accounts::MAINNET_NETWORK;

    if let Some(account) = account.map(str::trim).filter(|account| !account.is_empty()) {
        if let Some(network_accounts) = accounts.accounts.get(mainnet)
            && let Some(named) = network_accounts.get(account)
        {
            let address = named.pubkey.clone().ok_or_else(|| {
                format!("Account `{account}` has no pubkey. Run `pay setup` again.")
            })?;
            return Ok(ResolvedAccount {
                label: account.to_string(),
                address,
            });
        }

        return Ok(ResolvedAccount {
            label: account.to_string(),
            address: account.to_string(),
        });
    }

    let (name, account) = accounts
        .account_for_network(mainnet)
        .ok_or_else(|| "No mainnet account found. Run `pay setup` first.".to_string())?;
    let address = account
        .pubkey
        .clone()
        .ok_or_else(|| format!("Account `{name}` has no pubkey. Run `pay setup` again."))?;

    Ok(ResolvedAccount {
        label: name.to_string(),
        address,
    })
}

fn validate_amount(amount: Option<f64>) -> Result<f64, String> {
    let amount = amount.unwrap_or(DEFAULT_AMOUNT_USDC);
    if !amount.is_finite() || amount < 0.0 {
        return Err("`amount_usdc` must be a finite non-negative number".to_string());
    }
    Ok(amount)
}

fn solana_pay_url(pubkey: &str, amount_usdc: f64) -> String {
    if amount_usdc > 0.0 {
        let amount = format_usdc_amount(amount_usdc);
        format!("solana:{pubkey}?amount={amount}&spl-token={USDC_MINT}")
    } else {
        format!("solana:{pubkey}?spl-token={USDC_MINT}")
    }
}

fn format_usdc_amount(amount: f64) -> String {
    let formatted = format!("{amount:.6}");
    formatted
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}

/// The saved QR PNG's path. A Ledger proposal already exists by then, so a
/// failed save must not hide its review link.
fn png_path_or_error(
    saved: std::io::Result<std::path::PathBuf>,
    method: TopupMethod,
) -> Result<Option<String>, String> {
    match saved {
        Ok(path) => Ok(Some(path.to_string_lossy().to_string())),
        Err(error) if matches!(method, TopupMethod::Ledger) => {
            tracing::warn!(%error, "Failed to write the Ledger top-up QR PNG");
            Ok(None)
        }
        Err(error) => Err(format!("Failed to write QR PNG: {error}")),
    }
}

fn write_qr_png(
    files: &crate::context::LocalFiles,
    method: TopupMethod,
    account: &str,
    png: &[u8],
) -> Result<std::path::PathBuf, std::io::Error> {
    let prefix: String = account
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(12)
        .collect();
    files.write_temp(
        &format!("pay-topup-{}-{prefix}", method.as_str()),
        ".png",
        png,
    )
}

fn encode_qr_png(data: &str, pixels_per_module: u32) -> Result<Vec<u8>, String> {
    let code = QrCode::with_error_correction_level(data.as_bytes(), qrcode::EcLevel::L)
        .map_err(|e| e.to_string())?;
    let modules = code.width() as u32;
    let size = (modules + QUIET_ZONE_MODULES * 2) * pixels_per_module;
    let raw = qr_scanlines(&code, size, pixels_per_module);

    let mut zlib = ZlibEncoder::new(Vec::new(), Compression::default());
    zlib.write_all(&raw).map_err(|e| e.to_string())?;
    let compressed = zlib.finish().map_err(|e| e.to_string())?;

    let mut out = Vec::new();
    out.extend_from_slice(b"\x89PNG\r\n\x1a\n");

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&size.to_be_bytes());
    ihdr.extend_from_slice(&size.to_be_bytes());
    ihdr.extend_from_slice(&[8, 0, 0, 0, 0]); // 8-bit grayscale, deflate, no filter, no interlace.
    write_png_chunk(&mut out, b"IHDR", &ihdr);
    write_png_chunk(&mut out, b"IDAT", &compressed);
    write_png_chunk(&mut out, b"IEND", &[]);

    Ok(out)
}

fn qr_scanlines(code: &QrCode, size: u32, pixels_per_module: u32) -> Vec<u8> {
    let modules = code.width() as i32;
    let quiet = QUIET_ZONE_MODULES as i32;
    let mut raw = Vec::with_capacity(((size + 1) * size) as usize);

    for y in 0..size {
        raw.push(0); // PNG filter type: none.
        let module_y = (y / pixels_per_module) as i32 - quiet;
        for x in 0..size {
            let module_x = (x / pixels_per_module) as i32 - quiet;
            let dark = module_x >= 0
                && module_x < modules
                && module_y >= 0
                && module_y < modules
                && code[(module_x as usize, module_y as usize)] != QrColor::Light;
            raw.push(if dark { 0 } else { 255 });
        }
    }

    raw
}

fn write_png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);

    let mut hasher = crc32fast::Hasher::new();
    hasher.update(kind);
    hasher.update(data);
    out.extend_from_slice(&hasher.finalize().to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wallet_cli::WalletCli;

    fn scope(local_files: Option<crate::context::LocalFiles>) -> crate::context::CallScope {
        crate::context::CallScope {
            accounts: std::sync::Arc::new(pay_core::accounts::MemoryAccountsStore::new()),
            network_override: None,
            account_override: None,
            rpc_url_override: None,
            approval: std::sync::Arc::new(crate::context::LocalApproval),
            payment_permissions: None,
            local_files,
            outbound_policy: pay_core::client::fetch::OutboundPolicy::PublicInternetOnly,
        }
    }

    async fn topup_json(scope: &crate::context::CallScope) -> serde_json::Value {
        let params = Params {
            method: TopupMethod::MobileWallet,
            onramp: None,
            account: Some("11111111111111111111111111111111".to_string()),
            amount_usdc: None,
            ledger_profile: None,
            ledger_account: None,
            pixels_per_module: None,
        };
        let result = run(params, scope, None, || false).await.unwrap();
        assert_ne!(result.is_error, Some(true));
        assert!(result.content[1].as_image().is_some());
        serde_json::from_str(&result.content[0].as_text().unwrap().text).unwrap()
    }

    #[cfg(unix)]
    mod ledger {
        use super::*;

        const PAY_ADDRESS: &str = "So11111111111111111111111111111111111111112";
        const FOREIGN_ADDRESS: &str = "11111111111111111111111111111111";
        const ONE_PROFILE: &str = r#"{"status":"success","profiles":[
            {"profileId":"p1","profileStatus":"enrolled","environment":"production"},
            {"profileId":"old","profileStatus":"expired","environment":"production"}]}"#;
        const TWO_PROFILES: &str = r#"{"status":"success","profiles":[
            {"profileId":"p1","displayName":"Laptop agent","source":"claude-code",
             "createdAt":"2026-10-26T09:00:00Z","profileStatus":"enrolled","environment":"production"},
            {"profileId":"p2","displayName":"VPS agent","source":"openclaw",
             "createdAt":"2026-11-26T09:00:00Z","profileStatus":"enrolled","environment":"production"}]}"#;
        const ONE_SOLANA_ACCOUNT: &str = r#"{"status":"success","accounts":[
            {"label":"ethereum-1","descriptor":"account:2:address:ethereum:0xabc:m/44h/60h/0h/0/0"},
            {"label":"solana-1","descriptor":"account:2:address:solana:Sender1:m/44h/501h/0h/0h"}]}"#;
        const SESSION: &str = r#"{"status":"success","accounts":[
            {"label":"ethereum-1","descriptor":"account:2:address:ethereum:0xabc:m/44h/60h/0h/0/0"},
            {"label":"solana-1","descriptor":"account:2:address:solana:Sender1:m/44h/501h/0h/0h"},
            {"label":"solana-2","descriptor":"account:2:address:solana:Sender2:m/44h/501h/1h/0h"}]}"#;

        /// A fake `wallet-cli` answering `list`, `session view` and `send`,
        /// recording every call's arguments.
        struct FakeWalletCli {
            dir: tempfile::TempDir,
        }

        impl FakeWalletCli {
            fn new(profiles: &str, send: &str, send_exit: i32) -> Self {
                Self::with_session(profiles, SESSION, send, send_exit)
            }

            fn with_session(profiles: &str, session: &str, send: &str, send_exit: i32) -> Self {
                let dir = tempfile::tempdir().unwrap();
                let calls = dir.path().join("calls");
                let script = format!(
                    "#!/bin/sh\necho \"$*\" >> '{calls}'\ncase \"$1 $2\" in\n\
                     'agent-intent list') cat <<'JSON'\n{profiles}\nJSON\n;;\n\
                     'session view') cat <<'JSON'\n{session}\nJSON\n;;\n\
                     'agent-intent send') cat <<'JSON'\n{send}\nJSON\nexit {send_exit};;\n\
                     esac\n",
                    calls = calls.display()
                );
                crate::wallet_cli::install_fake_program(&dir.path().join("wallet-cli"), &script);
                Self { dir }
            }

            fn proposing(send: &str) -> Self {
                Self::new(ONE_PROFILE, send, 0)
            }

            fn cli(&self) -> WalletCli {
                WalletCli::at(self.dir.path().join("wallet-cli"))
            }

            fn calls(&self) -> Vec<String> {
                std::fs::read_to_string(self.dir.path().join("calls"))
                    .unwrap_or_default()
                    .lines()
                    .map(str::to_string)
                    .collect()
            }

            fn sends(&self) -> Vec<String> {
                self.calls()
                    .into_iter()
                    .filter(|call| call.starts_with("agent-intent send"))
                    .collect()
            }
        }

        fn proposed(intent_id: &str, deeplink: &str) -> String {
            format!(
                r#"{{"status":"success","intentId":{intent_id},"deeplink":{deeplink},
                "sender":"Sender1","recipient":"{PAY_ADDRESS}","displayAmount":"5","submitted":true}}"#
            )
        }

        fn pay_scope() -> crate::context::CallScope {
            let mut file = pay_core::accounts::AccountsFile::default();
            file.upsert(
                pay_core::accounts::MAINNET_NETWORK,
                "default",
                pay_core::accounts::Account {
                    backend: pay_core::accounts::BackendKind::AppleKeychain,
                    provider: None,
                    active: true,
                    auth_required: None,
                    pubkey: Some(PAY_ADDRESS.to_string()),
                    vault: None,
                    path: None,
                    account: None,
                    secret_key_b58: None,
                    created_at: None,
                    subscriptions: Default::default(),
                },
            );
            crate::context::CallScope {
                accounts: std::sync::Arc::new(pay_core::accounts::MemoryAccountsStore::with_file(
                    file,
                )),
                ..scope(None)
            }
        }

        fn params() -> Params {
            Params {
                method: TopupMethod::Ledger,
                onramp: None,
                account: None,
                amount_usdc: None,
                ledger_profile: None,
                ledger_account: Some("solana-1".to_string()),
                pixels_per_module: None,
            }
        }

        async fn call(
            params: Params,
            scope: &crate::context::CallScope,
            cli: Option<&WalletCli>,
        ) -> Result<serde_json::Value, String> {
            call_cancellable(params, scope, cli, || false).await
        }

        async fn call_cancellable(
            params: Params,
            scope: &crate::context::CallScope,
            cli: Option<&WalletCli>,
            is_cancelled: impl Fn() -> bool + Send + 'static,
        ) -> Result<serde_json::Value, String> {
            let ledger = cli.cloned().map(LedgerTopup::Ready);
            let result = run(params, scope, ledger.as_ref(), is_cancelled)
                .await
                .unwrap();
            let text = result.content[0].as_text().unwrap().text.clone();
            if result.is_error == Some(true) {
                return Err(text);
            }
            assert!(result.content[1].as_image().is_some());
            Ok(serde_json::from_str(&text).unwrap())
        }

        #[tokio::test]
        async fn proposes_a_transfer_to_the_pay_account() {
            let fake = FakeWalletCli::proposing(&proposed(
                r#""int-1""#,
                r#""https://app.agents.ledger.com/i/int-1""#,
            ));
            let json = call(params(), &pay_scope(), Some(&fake.cli()))
                .await
                .unwrap();

            assert_eq!(json["method"], "ledger");
            assert_eq!(json["account"], "default");
            assert_eq!(json["funding_address"], PAY_ADDRESS);
            assert_eq!(json["target_url"], "https://app.agents.ledger.com/i/int-1");
            assert_eq!(json["intent_id"], "int-1");
            assert_eq!(json["sender"], "Sender1");
            assert_eq!(json["amount_usdc"], 5.0);
            let instructions = json["instructions"].as_str().unwrap();
            assert!(instructions.contains("get_balance"));
            assert!(
                instructions.contains("If they rejected it, do not propose another"),
                "{instructions}"
            );
            assert_eq!(
                fake.sends(),
                [format!(
                    "agent-intent send --profile=p1 --account=solana-1 --to={PAY_ADDRESS} \
                     --amount=5 USDC --token={USDC_MINT} --description={LEDGER_DESCRIPTION} \
                     --output=json"
                )]
            );
        }

        #[tokio::test]
        async fn falls_back_to_the_review_app_without_id_or_link() {
            let fake = FakeWalletCli::proposing(&proposed("null", "null"));
            let json = call(params(), &pay_scope(), Some(&fake.cli()))
                .await
                .unwrap();

            assert_eq!(json["target_url"], crate::wallet_cli::REVIEW_APP_URL);
            assert!(json.get("intent_id").is_none(), "{json}");
        }

        #[tokio::test]
        async fn points_to_enrollment_until_a_profile_is_enrolled() {
            const NONE_ENROLLED: &str = r#"{"status":"success","profiles":[
                {"profileId":"old","profileStatus":"expired","environment":"production"}]}"#;
            let fake =
                FakeWalletCli::new(NONE_ENROLLED, &proposed(r#""int-1""#, r#""https://x""#), 0);
            let err = call(params(), &pay_scope(), Some(&fake.cli()))
                .await
                .unwrap_err();
            assert!(err.contains("`wallet-cli agent-intent enroll`"), "{err}");
            assert!(err.contains("`mobile_wallet` or `onramp`"), "{err}");
            assert!(fake.sends().is_empty());

            // Control: once enrolled, the same server proposes without a restart.
            let enrolled = FakeWalletCli::proposing(&proposed(r#""int-1""#, r#""https://x""#));
            call(params(), &pay_scope(), Some(&enrolled.cli()))
                .await
                .unwrap();
            assert_eq!(enrolled.sends().len(), 1);
        }

        #[tokio::test]
        async fn without_wallet_cli_points_to_the_other_methods() {
            let err = call(params(), &pay_scope(), None).await.unwrap_err();
            assert!(err.contains("`mobile_wallet` or `onramp`"), "{err}");
            assert!(!err.contains("npm"), "hosted: nothing to install");
        }

        #[tokio::test]
        async fn without_wallet_cli_on_this_machine_gives_the_install_steps() {
            let result = run(params(), &pay_scope(), Some(&LedgerTopup::Missing), || {
                false
            })
            .await
            .unwrap();
            let text = &result.content[0].as_text().unwrap().text;
            assert_eq!(result.is_error, Some(true));
            assert!(text.contains("npm i -g @ledgerhq/wallet-cli"), "{text}");
            assert!(text.contains("`mobile_wallet` or `onramp`"), "{text}");
        }

        #[tokio::test]
        async fn funds_only_a_configured_pay_account() {
            let fake = FakeWalletCli::proposing(&proposed(r#""int-1""#, r#""https://x""#));
            let foreign = Params {
                account: Some(FOREIGN_ADDRESS.to_string()),
                ..params()
            };
            let err = call(foreign, &pay_scope(), Some(&fake.cli()))
                .await
                .unwrap_err();
            assert!(err.contains("configured on this machine only"), "{err}");
            assert!(fake.calls().is_empty(), "wallet-cli must not run");

            // Control: the configured account's own address is accepted.
            let own = Params {
                account: Some(PAY_ADDRESS.to_string()),
                ..params()
            };
            call(own, &pay_scope(), Some(&fake.cli())).await.unwrap();
            assert_eq!(fake.sends().len(), 1);
        }

        #[tokio::test]
        async fn needs_an_amount_of_at_least_one_millionth() {
            let fake = FakeWalletCli::proposing(&proposed(r#""int-1""#, r#""https://x""#));
            for amount in [0.0, 0.0000004] {
                let tiny = Params {
                    amount_usdc: Some(amount),
                    ..params()
                };
                let err = call(tiny, &pay_scope(), Some(&fake.cli()))
                    .await
                    .unwrap_err();
                assert!(err.contains("at least 0.000001"), "{amount}: {err}");
            }
            assert!(fake.calls().is_empty());

            // Control: the smallest amount wallet-cli can express is proposed.
            let smallest = Params {
                amount_usdc: Some(0.000001),
                ..params()
            };
            call(smallest, &pay_scope(), Some(&fake.cli()))
                .await
                .unwrap();
            assert!(fake.sends()[0].contains("--amount=0.000001 USDC"));
        }

        #[tokio::test]
        async fn is_mainnet_only() {
            let fake = FakeWalletCli::proposing(&proposed(r#""int-1""#, r#""https://x""#));
            let localnet = crate::context::CallScope {
                network_override: Some("localnet".to_string()),
                ..pay_scope()
            };
            let err = call(params(), &localnet, Some(&fake.cli()))
                .await
                .unwrap_err();
            assert!(err.contains("mainnet Pay accounts only"), "{err}");
            assert!(fake.calls().is_empty());
        }

        #[tokio::test]
        async fn asks_for_a_profile_when_several_are_enrolled() {
            let fake = FakeWalletCli::new(TWO_PROFILES, "{}", 0);
            let err = call(params(), &pay_scope(), Some(&fake.cli()))
                .await
                .unwrap_err();
            assert!(
                err.contains(
                    "p2 (VPS agent, openclaw, 2026-11-26); p1 (Laptop agent, claude-code, \
                     2026-10-26)"
                ) && err.contains("`ledger_profile`")
                    && err.contains("PAY_LEDGER_PROFILE"),
                "{err}"
            );
            assert!(fake.sends().is_empty());

            // Control: naming an enrolled one proposes with it.
            let fake = FakeWalletCli::new(TWO_PROFILES, &proposed("null", "null"), 0);
            let chosen = Params {
                ledger_profile: Some("p2".to_string()),
                ..params()
            };
            call(chosen, &pay_scope(), Some(&fake.cli())).await.unwrap();
            assert!(fake.sends()[0].contains("--profile=p2"));
        }

        #[tokio::test]
        async fn refuses_a_profile_that_is_not_enrolled() {
            let fake = FakeWalletCli::proposing(&proposed(r#""int-1""#, r#""https://x""#));
            let expired = Params {
                ledger_profile: Some("old".to_string()),
                ..params()
            };
            let err = call(expired, &pay_scope(), Some(&fake.cli()))
                .await
                .unwrap_err();
            assert!(err.contains("`old` is not an enrolled"), "{err}");
            assert!(fake.sends().is_empty());
        }

        #[tokio::test]
        async fn asks_for_the_sender_account() {
            let fake = FakeWalletCli::proposing(&proposed(r#""int-1""#, r#""https://x""#));
            let no_sender = Params {
                ledger_account: None,
                ..params()
            };
            let err = call(no_sender, &pay_scope(), Some(&fake.cli()))
                .await
                .unwrap_err();
            assert!(
                err.contains(": solana-1, solana-2.") && err.contains("`ledger_account`"),
                "{err}"
            );
            assert!(!err.contains("ethereum-1"), "{err}");
            assert!(fake.sends().is_empty());
        }

        #[tokio::test]
        async fn proposes_nothing_once_the_call_is_cancelled() {
            let fake = FakeWalletCli::proposing(&proposed(r#""int-1""#, r#""https://x""#));
            let err = call_cancellable(params(), &pay_scope(), Some(&fake.cli()), || true)
                .await
                .unwrap_err();
            assert!(err.contains("nothing was proposed"), "{err}");
            // The check runs after listing profiles, right before `send`.
            assert!(
                fake.calls()
                    .iter()
                    .any(|call| call.starts_with("agent-intent list")),
                "{:?}",
                fake.calls()
            );
            assert!(fake.sends().is_empty(), "{:?}", fake.calls());
        }

        #[tokio::test]
        async fn sends_from_the_only_solana_account() {
            let fake = FakeWalletCli::with_session(
                ONE_PROFILE,
                ONE_SOLANA_ACCOUNT,
                &proposed(r#""int-1""#, r#""https://x""#),
                0,
            );
            let unnamed = Params {
                ledger_account: None,
                ..params()
            };
            call(unnamed, &pay_scope(), Some(&fake.cli()))
                .await
                .unwrap();
            assert!(
                fake.sends()[0].contains("--account=solana-1"),
                "{:?}",
                fake.sends()
            );
        }

        #[tokio::test]
        async fn uses_the_pay_ledger_defaults_unless_the_call_names_others() {
            let fake =
                FakeWalletCli::new(TWO_PROFILES, &proposed(r#""int-1""#, r#""https://x""#), 0);
            let cli = fake
                .cli()
                .with_defaults(Some("p2".to_string()), Some("solana-2".to_string()));
            let unnamed = Params {
                ledger_account: None,
                ..params()
            };
            call(unnamed, &pay_scope(), Some(&cli)).await.unwrap();
            assert!(
                fake.sends()[0].contains("--profile=p2 --account=solana-2"),
                "{:?}",
                fake.sends()
            );

            // Control: the call's own choice wins over the defaults.
            let named = Params {
                ledger_profile: Some("p1".to_string()),
                ledger_account: Some("solana-1".to_string()),
                ..params()
            };
            call(named, &pay_scope(), Some(&cli)).await.unwrap();
            assert!(
                fake.sends()[1].contains("--profile=p1 --account=solana-1"),
                "{:?}",
                fake.sends()
            );
        }

        #[tokio::test]
        async fn reports_a_wallet_cli_failure() {
            let fake = FakeWalletCli::new(
                ONE_PROFILE,
                r#"{"ok":false,"error":{"message":"No account labeled \"solana-1\" in session."}}"#,
                1,
            );
            let err = call(params(), &pay_scope(), Some(&fake.cli()))
                .await
                .unwrap_err();
            assert!(err.contains("No account labeled"), "{err}");
        }

        /// Through the real `wallet-cli` with `send --dry-run`, so nothing is
        /// submitted. Set `PAY_LEDGER_E2E_PROFILE` and `PAY_LEDGER_E2E_ACCOUNT`.
        #[tokio::test]
        #[ignore = "requires a local wallet-cli with an enrolled Agent Intent profile"]
        async fn real_wallet_cli_dry_run() {
            let Some(LedgerTopup::Ready(cli)) = crate::wallet_cli::detect() else {
                panic!("needs wallet-cli with an enrolled profile on PATH");
            };
            let cli = cli.with_dry_run();
            let real = Params {
                amount_usdc: Some(1.0),
                ledger_profile: std::env::var("PAY_LEDGER_E2E_PROFILE").ok(),
                ledger_account: std::env::var("PAY_LEDGER_E2E_ACCOUNT").ok(),
                ..params()
            };
            let json = call(real, &pay_scope(), Some(&cli)).await.unwrap();
            println!("{}", serde_json::to_string_pretty(&json).unwrap());
            assert_eq!(json["method"], "ledger");
            assert_eq!(json["funding_address"], PAY_ADDRESS);
        }
    }

    #[test]
    fn ledger_topup_hint_is_for_mainnet_when_set_up() {
        let cli = || WalletCli::at("/usr/local/bin/wallet-cli");
        let ready = LedgerTopup::Ready(cli());
        let enrollable = LedgerTopup::NeedsEnrollment(cli());
        let missing = LedgerTopup::Missing;
        assert_eq!(
            ledger_topup_hint(Some(&ready), "mainnet"),
            Some(LEDGER_TOPUP_HINT)
        );
        assert!(LEDGER_TOPUP_HINT.contains("every call it needs"));
        assert!(LEDGER_TOPUP_HINT.contains("unless they rejected one"));
        assert!(LEDGER_TOPUP_HINT.contains("still awaits their approval"));
        assert_eq!(
            ledger_topup_hint(Some(&enrollable), "mainnet"),
            Some(LEDGER_ENROLL_HINT)
        );
        assert!(LEDGER_ENROLL_HINT.contains(
            "wallet-cli agent-intent \
     enroll"
        ));
        assert!(LEDGER_ENROLL_HINT.contains("agent-intent sync"));
        assert_eq!(
            ledger_topup_hint(Some(&missing), "mainnet"),
            Some(LEDGER_INSTALL_HINT)
        );
        for step in [
            "npm i -g @ledgerhq/wallet-cli",
            "agent-intent enroll",
            "agent-intent sync",
            "only after they agree",
            "https://developers.ledger.com/docs/ai-tools/agent-intent",
        ] {
            assert!(LEDGER_INSTALL_HINT.contains(step), "{step}");
        }
        assert_eq!(ledger_topup_hint(None, "mainnet"), None);
        for network in ["localnet", "devnet"] {
            assert_eq!(ledger_topup_hint(Some(&ready), network), None, "{network}");
            assert_eq!(
                ledger_topup_hint(Some(&missing), network),
                None,
                "{network}"
            );
            assert_eq!(
                ledger_topup_hint(Some(&enrollable), network),
                None,
                "{network}"
            );
        }
    }

    #[tokio::test]
    async fn hosted_topup_writes_no_png_file() {
        let json = topup_json(&scope(None)).await;
        assert!(json.get("png_path").is_none(), "{json}");

        // Control: locally the PNG is also saved for the user to open.
        let json = topup_json(&scope(Some(crate::context::LocalFiles::on_user_machine()))).await;
        let path = json["png_path"].as_str().expect("png_path");
        assert!(std::fs::read(path).unwrap().starts_with(b"\x89PNG"));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn mobile_wallet_url_matches_tui_topup_shape() {
        let url = solana_pay_url("11111111111111111111111111111111", 5.0);

        assert_eq!(
            url,
            "solana:11111111111111111111111111111111?amount=5&spl-token=EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"
        );
    }

    #[test]
    fn mobile_wallet_url_can_omit_amount() {
        let url = solana_pay_url("11111111111111111111111111111111", 0.0);

        assert_eq!(
            url,
            "solana:11111111111111111111111111111111?spl-token=EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"
        );
    }

    #[test]
    fn ledger_keeps_its_review_link_when_the_qr_png_cannot_be_saved() {
        let failed = || Err(std::io::Error::other("disk full"));
        assert_eq!(png_path_or_error(failed(), TopupMethod::Ledger), Ok(None));

        // Control: other methods still report the failure.
        let err = png_path_or_error(failed(), TopupMethod::MobileWallet).unwrap_err();
        assert_eq!(err, "Failed to write QR PNG: disk full");
    }

    #[test]
    fn qr_png_has_png_signature_and_chunks() {
        let png = encode_qr_png("https://www.coinbase.com/", 4).expect("encode qr png");

        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(png.windows(4).any(|window| window == b"IHDR"));
        assert!(png.windows(4).any(|window| window == b"IDAT"));
        assert!(png.windows(4).any(|window| window == b"IEND"));
    }

    #[test]
    fn default_qr_png_stays_host_friendly_size() {
        let png = encode_qr_png(
            "solana:11111111111111111111111111111111?amount=5&spl-token=EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
            DEFAULT_PIXELS_PER_MODULE,
        )
        .expect("encode qr png");
        let width = u32::from_be_bytes(png[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(png[20..24].try_into().unwrap());

        assert_eq!(width, height);
        assert!(width <= 512, "default QR width {width}px is too large");
    }

    #[test]
    fn standard_image_content_shape_stays_host_compatible() {
        let content = rmcp::model::ContentBlock::image("abc123", "image/png");
        let value = serde_json::to_value(&content).expect("serialize content");

        assert_eq!(value["type"], "image");
        assert_eq!(value["data"], "abc123");
        assert_eq!(value["mimeType"], "image/png");
        assert!(value.get("_meta").is_none());
    }
}
