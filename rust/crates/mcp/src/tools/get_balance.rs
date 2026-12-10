use rmcp::model::CallToolResult;
use rmcp::schemars;
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct Params {
    /// Network whose wallet and credit balances to check. Defaults to "mainnet".
    #[schemars(
        description = "Network slug (e.g. \"mainnet\", \"localnet\"). Defaults to mainnet."
    )]
    #[serde(default = "default_network")]
    pub network: String,
}

fn default_network() -> String {
    "mainnet".to_string()
}

pub async fn run(
    params: Params,
    scope: &crate::context::CallScope,
    sell_inference_available: bool,
    ledger_topup_available: bool,
) -> Result<CallToolResult, rmcp::ErrorData> {
    // A forced network wins over the parameter, as it does for payments.
    let network = scope.network_override.clone().unwrap_or(params.network);
    let accounts = match scope.accounts.load() {
        Ok(accounts) => accounts,
        Err(err) => {
            return Ok(super::tool_error(format!(
                "Failed to load Pay accounts: {err}"
            )));
        }
    };
    let selected = match scope.account_override.as_deref() {
        Some(name) => accounts
            .named_account_for_network(&network, name)
            .map(|account| (name, account)),
        None => accounts.account_for_network(&network),
    };
    let Some((_name, account)) = selected else {
        return Ok(super::tool_error(format!(
            "No account configured for {network}. Run `pay setup` first."
        )));
    };

    let Some(pubkey) = account.pubkey.as_deref() else {
        return Ok(super::tool_error(
            "Account has no pubkey. Run `pay setup` again.",
        ));
    };
    let pubkey = pubkey.to_string();
    let rpc_url = scope.rpc_url(&network);

    let balances = match pay_core::client::balance::get_stablecoin_balances(&rpc_url, &pubkey).await
    {
        Ok(balances) => balances,
        Err(err) => return Ok(super::tool_error(format!("Balance lookup error: {err}"))),
    };

    let mut lines = vec![];

    for token in &balances.tokens {
        let label = token.symbol_or("unknown");
        lines.push(format!("{label}: {:.2}", token.ui_amount));
    }

    for credit in &balances.credits {
        lines.push(format!(
            "{} credits: {:.2} (program {})",
            credit.currency, credit.ui_amount, credit.program_id
        ));
    }

    if balances.tokens_unavailable {
        lines.push(
            "Stablecoin balances unavailable: both pay-api and Solana RPC lookups failed."
                .to_string(),
        );
    } else if balances.tokens.is_empty() {
        lines.push("No stablecoin balances found.".to_string());
    }
    if balances.credits_unavailable {
        lines.push("Program credit balances unavailable from pay-api.".to_string());
    } else if balances.credits.is_empty() {
        lines.push("No program credit balances found.".to_string());
    }
    let nothing_to_spend = !balances.tokens_unavailable
        && !balances.credits_unavailable
        && balances.tokens.iter().all(|t| t.raw_amount == 0)
        && balances.credits.iter().all(|c| c.raw_amount == 0);
    if nothing_to_spend {
        lines.push(empty_balance_guidance(
            sell_inference_available,
            ledger_topup_available,
            &network,
        ));
    }

    Ok(CallToolResult::success(vec![
        rmcp::model::ContentBlock::text(lines.join("\n")),
    ]))
}

fn empty_balance_guidance(
    sell_inference_available: bool,
    ledger_topup_available: bool,
    network: &str,
) -> String {
    let mut guidance = if sell_inference_available {
        "The balance is empty. Two ways to fund it: `topup` deposits stablecoins, \
         `sell_inference` earns them by serving this agent's inference for a while. \
         Offer both and let the user choose."
            .to_string()
    } else {
        "The balance is empty. Use `topup` to deposit stablecoins.".to_string()
    };
    // Ledger top-ups fund mainnet only.
    if ledger_topup_available && network == pay_core::accounts::MAINNET_NETWORK {
        guidance.push_str(" For `topup`, offer `ledger` first, then `mobile_wallet` or `onramp`.");
    }
    guidance
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn funding_guidance_only_recommends_available_tools() {
        assert!(empty_balance_guidance(true, false, "mainnet").contains("sell_inference"));
        assert!(!empty_balance_guidance(false, false, "mainnet").contains("sell_inference"));
        assert!(empty_balance_guidance(false, false, "mainnet").contains("topup"));
    }

    #[test]
    fn funding_guidance_puts_ledger_first_only_when_detected() {
        for sell in [true, false] {
            assert!(!empty_balance_guidance(sell, false, "mainnet").contains("ledger"));
            let guidance = empty_balance_guidance(sell, true, "mainnet");
            let ledger = guidance.find("`ledger`").expect("ledger offered");
            let mobile = guidance
                .find("mobile_wallet")
                .expect("mobile_wallet offered");
            assert!(ledger < mobile, "{guidance}");
        }
    }

    #[test]
    fn funding_guidance_offers_ledger_only_for_a_mainnet_balance() {
        for network in ["localnet", "devnet"] {
            let guidance = empty_balance_guidance(false, true, network);
            assert!(!guidance.contains("ledger"), "{network}: {guidance}");
        }
    }
}
