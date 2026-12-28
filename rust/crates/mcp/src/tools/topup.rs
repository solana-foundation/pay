use std::io::Write;

use base64::{Engine as _, engine::general_purpose};
use flate2::{Compression, write::ZlibEncoder};
use qrcode::{Color as QrColor, QrCode};
use rmcp::model::CallToolResult;
use rmcp::schemars;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::topup::TopupFlows;
use pay_topup::{OnrampProvider, TopupEffect, TopupMethod, TopupRequest};

const DEFAULT_AMOUNT_USDC: f64 = 5.0;
const DEFAULT_PIXELS_PER_MODULE: u32 = 8;
const QUIET_ZONE_MODULES: u32 = 4;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct Params {
    /// Top-up flow the user chose; the tool description says what each does.
    pub method: TopupMethod,
    /// Required when method is onramp. Supported values: coinbase, paypal, venmo.
    #[serde(default)]
    pub onramp: Option<OnrampProvider>,
    /// Account name or Solana address to fund. Defaults to the active/default mainnet Pay account.
    #[serde(default)]
    pub account: Option<String>,
    /// USDC amount to request. Defaults to 5. Use 0 with mobile_wallet to omit the amount.
    #[serde(default)]
    pub amount_usdc: Option<f64>,
    /// ledger_agent_intent only: Agent Intent profile id. Defaults to
    /// `PAY_LEDGER_PROFILE`, else the only enrolled one; with several, the tool lists them.
    #[serde(default)]
    pub ledger_profile: Option<String>,
    /// ledger_agent_intent only: sending Solana account on the user's Ledger, as a wallet-cli
    /// label such as solana-1. Defaults to `PAY_LEDGER_ACCOUNT`, else the only Solana account; with several,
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
    /// ledger_agent_intent only: the Agent Intent proposal, when the service returned its id.
    #[serde(skip_serializing_if = "Option::is_none")]
    intent_id: Option<String>,
    /// ledger_agent_intent only: the address on the user's Ledger that sends the funds.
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
    flows: &TopupFlows,
    is_cancelled: impl Fn() -> bool + Send + 'static,
) -> Result<CallToolResult, rmcp::ErrorData> {
    let flow = match flows.get(params.method) {
        Ok(flow) => flow,
        Err(message) => return Ok(super::tool_error(message)),
    };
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
    let request = TopupRequest {
        address: account.address.clone(),
        amount_usdc,
        onramp: params.onramp,
        ledger_profile: params.ledger_profile,
        ledger_account: params.ledger_account,
    };
    let effect = flow.effect();
    if effect == TopupEffect::Proposal
        && let Err(message) = check_proposal(&request, &account.label, scope, &accounts)
    {
        return Ok(super::tool_error(message));
    }
    // rmcp drops the response of a cancelled call without stopping this task,
    // so a flow that submits something checks for itself.
    let started = tokio::task::spawn_blocking(move || flow.start(&request, &is_cancelled)).await;
    let link = match started {
        Ok(Ok(link)) => link,
        Ok(Err(message)) => return Ok(super::tool_error(message)),
        Err(err) => return Ok(super::tool_error(format!("Top-up failed: {err}"))),
    };

    let png = match encode_qr_png(&link.url, pixels_per_module) {
        Ok(png) => png,
        Err(err) => return Ok(super::tool_error(format!("Failed to encode QR PNG: {err}"))),
    };
    let png_path = match scope.local_files.as_ref() {
        Some(files) => match png_path_or_error(
            write_qr_png(files, params.method, &account.address, &png),
            effect,
        ) {
            Ok(path) => path,
            Err(message) => return Ok(super::tool_error(message)),
        },
        None => None,
    };

    let response = TopupResponse {
        method: params.method.as_str(),
        provider: link.provider,
        account: account.label,
        funding_address: account.address,
        target_url: link.url,
        png_path,
        mime_type: "image/png",
        amount_usdc: link.amount_usdc,
        instructions: link.instructions,
        intent_id: link.intent_id,
        sender: link.sender,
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

/// What must hold before a transfer is proposed. The recipient is always a Pay
/// account configured on this machine, never an address the agent supplied.
fn check_proposal(
    request: &TopupRequest,
    label: &str,
    scope: &crate::context::CallScope,
    accounts: &pay_core::accounts::AccountsFile,
) -> Result<(), String> {
    let mainnet = pay_core::accounts::MAINNET_NETWORK;
    if let Some(network) = scope.network_override.as_deref().filter(|n| *n != mainnet) {
        return Err(format!(
            "Proposed top-ups fund mainnet Pay accounts only; this server enforces {network}."
        ));
    }
    if !is_configured_mainnet_address(&request.address, accounts) {
        return Err(format!(
            "Proposed top-ups fund Pay accounts configured on this machine only; `{label}` is not \
             one. Run `pay account list` to see them."
        ));
    }
    if request.amount_text() == "0" {
        return Err("`amount_usdc` must be at least 0.000001 for this method".to_string());
    }
    Ok(())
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

/// The saved QR PNG's path. A proposal already exists by then, so a failed
/// save must not hide its link.
fn png_path_or_error(
    saved: std::io::Result<std::path::PathBuf>,
    effect: TopupEffect,
) -> Result<Option<String>, String> {
    match saved {
        Ok(path) => Ok(Some(path.to_string_lossy().to_string())),
        Err(error) if effect == TopupEffect::Proposal => {
            tracing::warn!(%error, "Failed to write the proposed top-up's QR PNG");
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
            curl_reach: crate::context::CurlReach::AnyUrl,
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
        let result = run(params, scope, &TopupFlows::default(), || false)
            .await
            .unwrap();
        assert_ne!(result.is_error, Some(true));
        assert!(result.content[1].as_image().is_some());
        serde_json::from_str(&result.content[0].as_text().unwrap().text).unwrap()
    }

    mod proposals {
        use super::*;
        use crate::topup::tests::FakeProposals;
        use pay_topup::TopupLink;
        use std::sync::Arc;

        const PAY_ADDRESS: &str = "So11111111111111111111111111111111111111112";
        const FOREIGN_ADDRESS: &str = "11111111111111111111111111111111";
        const REVIEW_URL: &str = "https://ledger.example/i/int-1";

        fn proposing() -> Arc<FakeProposals> {
            FakeProposals::answering(Ok(TopupLink {
                url: REVIEW_URL.to_string(),
                instructions: "Approve it.",
                amount_usdc: Some(5.0),
                provider: None,
                intent_id: Some("int-1".to_string()),
                sender: Some("Sender1".to_string()),
            }))
        }

        fn flows(proposals: &Arc<FakeProposals>) -> TopupFlows {
            let mut flows = TopupFlows::default();
            flows.add(proposals.clone());
            flows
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
                method: TopupMethod::LedgerAgentIntent,
                onramp: None,
                account: None,
                amount_usdc: None,
                ledger_profile: Some("p1".to_string()),
                ledger_account: Some("solana-1".to_string()),
                pixels_per_module: None,
            }
        }

        async fn call(
            params: Params,
            scope: &crate::context::CallScope,
            proposals: &Arc<FakeProposals>,
        ) -> Result<serde_json::Value, String> {
            let flows = flows(proposals);
            read(run(params, scope, &flows, || false).await.unwrap())
        }

        fn read(result: CallToolResult) -> Result<serde_json::Value, String> {
            let text = result.content[0].as_text().unwrap().text.clone();
            if result.is_error == Some(true) {
                return Err(text);
            }
            assert!(result.content[1].as_image().is_some());
            Ok(serde_json::from_str(&text).unwrap())
        }

        #[tokio::test]
        async fn proposes_a_transfer_to_the_pay_account() {
            let proposals = proposing();
            let json = call(params(), &pay_scope(), &proposals).await.unwrap();

            assert_eq!(json["method"], "ledger_agent_intent");
            assert_eq!(json["account"], "default");
            assert_eq!(json["funding_address"], PAY_ADDRESS);
            assert_eq!(json["target_url"], REVIEW_URL);
            assert_eq!(json["intent_id"], "int-1");
            assert_eq!(json["sender"], "Sender1");
            assert_eq!(json["amount_usdc"], 5.0);
            assert_eq!(json["instructions"], "Approve it.");
            let transfer = TopupRequest {
                address: PAY_ADDRESS.to_string(),
                amount_usdc: 5.0,
                onramp: None,
                ledger_profile: Some("p1".to_string()),
                ledger_account: Some("solana-1".to_string()),
            };
            assert_eq!(proposals.asked(), [transfer]);
        }

        #[tokio::test]
        async fn is_refused_where_the_flow_is_missing() {
            let result = run(params(), &pay_scope(), &TopupFlows::default(), || false)
                .await
                .unwrap();
            let err = read(result).unwrap_err();
            assert!(err.contains("`mobile_wallet` or `onramp`"), "{err}");
        }

        #[tokio::test]
        async fn funds_only_a_configured_pay_account() {
            let proposals = proposing();
            let funding = |address: &str| Params {
                account: Some(address.to_string()),
                ..params()
            };
            let err = call(funding(FOREIGN_ADDRESS), &pay_scope(), &proposals)
                .await
                .unwrap_err();
            assert!(err.contains("configured on this machine only"), "{err}");
            assert!(proposals.asked().is_empty());

            // Control: the configured account's own address is accepted.
            call(funding(PAY_ADDRESS), &pay_scope(), &proposals)
                .await
                .unwrap();
            assert_eq!(proposals.asked().len(), 1);
        }

        #[tokio::test]
        async fn needs_an_amount_of_at_least_one_millionth() {
            let proposals = proposing();
            let of = |amount| Params {
                amount_usdc: Some(amount),
                ..params()
            };
            for amount in [0.0, 0.0000004] {
                let err = call(of(amount), &pay_scope(), &proposals)
                    .await
                    .unwrap_err();
                assert!(err.contains("at least 0.000001"), "{amount}: {err}");
            }
            assert!(proposals.asked().is_empty());

            // Control: the smallest amount USDC can express is proposed.
            call(of(0.000001), &pay_scope(), &proposals).await.unwrap();
            assert_eq!(proposals.asked()[0].amount_text(), "0.000001");
        }

        #[tokio::test]
        async fn is_mainnet_only() {
            let proposals = proposing();
            let localnet = crate::context::CallScope {
                network_override: Some("localnet".to_string()),
                ..pay_scope()
            };
            let err = call(params(), &localnet, &proposals).await.unwrap_err();
            assert!(err.contains("mainnet Pay accounts only"), "{err}");
            assert!(proposals.asked().is_empty());
        }

        #[tokio::test]
        async fn passes_on_the_cancellation_and_the_failure() {
            let proposals = proposing();
            let result = run(params(), &pay_scope(), &flows(&proposals), || true).await;
            assert_eq!(read(result.unwrap()).unwrap_err(), "cancelled");
            assert!(proposals.asked().is_empty());

            let failing = FakeProposals::answering(Err("no such account".to_string()));
            let err = call(params(), &pay_scope(), &failing).await.unwrap_err();
            assert_eq!(err, "no such account");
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
    fn a_proposal_keeps_its_link_when_the_qr_png_cannot_be_saved() {
        let failed = || Err(std::io::Error::other("disk full"));
        assert_eq!(png_path_or_error(failed(), TopupEffect::Proposal), Ok(None));

        // Control: a link the user can ask for again still report the failure.
        let err = png_path_or_error(failed(), TopupEffect::Link).unwrap_err();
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
