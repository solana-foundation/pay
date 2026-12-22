//! The ways to fund a Pay account.
//!
//! [`TopupMethod`] is the closed set of options and [`TopupFlow`] what each
//! implements. The program offering top-ups picks the flows it holds, so a
//! server never runs one it was not given. [`MobileWallet`] and [`Onramp`] only
//! make a link and work anywhere; `LedgerAgentIntent` runs a program on the
//! user's machine and needs the `ledger-agent-intent` feature.

#[cfg(feature = "ledger-agent-intent")]
mod ledger_agent_intent;

#[cfg(feature = "ledger-agent-intent")]
pub use ledger_agent_intent::LedgerAgentIntent;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const USDC_MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, JsonSchema, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TopupMethod {
    MobileWallet,
    Onramp,
    LedgerAgentIntent,
}

impl TopupMethod {
    pub const ALL: [Self; 3] = [Self::MobileWallet, Self::Onramp, Self::LedgerAgentIntent];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::MobileWallet => "mobile_wallet",
            Self::Onramp => "onramp",
            Self::LedgerAgentIntent => "ledger_agent_intent",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, JsonSchema, Serialize)]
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

/// What starting a flow does, which decides how `topup` guards and lists it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopupEffect {
    /// Only makes a link: nothing leaves this process.
    Link,
    /// Submits a transfer for the user to approve elsewhere. `topup` starts it
    /// only for a mainnet Pay account configured on this machine and an amount
    /// above zero, and always returns its link once it exists.
    Proposal,
}

/// One way to fund a Pay account.
pub trait TopupFlow: Send + Sync {
    fn method(&self) -> TopupMethod;
    fn effect(&self) -> TopupEffect;
    /// Completes "`method` for …" in the tool description.
    fn summary(&self) -> &'static str;
    /// Start the top-up. May block. A [`TopupEffect::Proposal`] must submit
    /// nothing once `is_cancelled`: nobody would receive its link.
    fn start(
        &self,
        request: &TopupRequest,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<TopupLink, String>;
}

/// A top-up `topup` has checked.
#[derive(Clone, Debug, PartialEq)]
pub struct TopupRequest {
    /// The Solana address to fund.
    pub address: String,
    /// Zero leaves the amount to the user.
    pub amount_usdc: f64,
    pub onramp: Option<OnrampProvider>,
    pub ledger_profile: Option<String>,
    pub ledger_account: Option<String>,
}

impl TopupRequest {
    /// The amount in decimal digits, such as `5` or `2.5`; `0` when it is
    /// below what USDC can express.
    pub fn amount_text(&self) -> String {
        let text = format!("{:.6}", self.amount_usdc);
        text.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

/// Where the user completes a top-up.
#[derive(Clone, Debug, PartialEq)]
pub struct TopupLink {
    pub url: String,
    pub instructions: &'static str,
    /// The amount `url` asks for, when it names one.
    pub amount_usdc: Option<f64>,
    /// The onramp provider's name.
    pub provider: Option<&'static str>,
    /// The proposal's id, when the service returned one.
    pub intent_id: Option<String>,
    /// The address that sends the funds, when known.
    pub sender: Option<String>,
}

/// A Solana Pay request, for a mobile wallet to scan.
pub struct MobileWallet;

impl TopupFlow for MobileWallet {
    fn method(&self) -> TopupMethod {
        TopupMethod::MobileWallet
    }

    fn effect(&self) -> TopupEffect {
        TopupEffect::Link
    }

    fn summary(&self) -> &'static str {
        "a Solana Pay USDC QR code"
    }

    fn start(&self, request: &TopupRequest, _: &dyn Fn() -> bool) -> Result<TopupLink, String> {
        let address = &request.address;
        let has_amount = request.amount_usdc > 0.0;
        let url = if has_amount {
            let amount = request.amount_text();
            format!("solana:{address}?amount={amount}&spl-token={USDC_MINT}")
        } else {
            format!("solana:{address}?spl-token={USDC_MINT}")
        };
        Ok(TopupLink {
            url,
            instructions: "Scan with a Solana mobile wallet and send USDC to this Pay account.",
            amount_usdc: has_amount.then_some(request.amount_usdc),
            provider: None,
            intent_id: None,
            sender: None,
        })
    }
}

/// A provider's page, where the user buys stablecoins.
pub struct Onramp;

impl TopupFlow for Onramp {
    fn method(&self) -> TopupMethod {
        TopupMethod::Onramp
    }

    fn effect(&self) -> TopupEffect {
        TopupEffect::Link
    }

    fn summary(&self) -> &'static str {
        "a provider QR code"
    }

    fn start(&self, request: &TopupRequest, _: &dyn Fn() -> bool) -> Result<TopupLink, String> {
        let provider = request
            .onramp
            .ok_or("`onramp` is required when `method` is `onramp`")?;
        Ok(TopupLink {
            url: provider.url().to_string(),
            instructions: "Open the onramp provider, buy USDC or another supported stablecoin, then withdraw/send to the funding address.",
            amount_usdc: None,
            provider: Some(provider.as_str()),
            intent_id: None,
            sender: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ADDRESS: &str = "11111111111111111111111111111111";

    fn request(amount_usdc: f64, onramp: Option<OnrampProvider>) -> TopupRequest {
        TopupRequest {
            address: ADDRESS.to_string(),
            amount_usdc,
            onramp,
            ledger_profile: None,
            ledger_account: None,
        }
    }

    #[test]
    fn method_names_match_the_wire() {
        for method in TopupMethod::ALL {
            assert_eq!(serde_json::to_value(method).unwrap(), method.as_str());
        }
    }

    #[test]
    fn mobile_wallet_url_matches_tui_topup_shape() {
        let link = MobileWallet.start(&request(5.0, None), &|| false).unwrap();
        assert_eq!(
            link.url,
            format!("solana:{ADDRESS}?amount=5&spl-token={USDC_MINT}")
        );
        assert_eq!(link.amount_usdc, Some(5.0));
    }

    #[test]
    fn mobile_wallet_url_can_omit_amount() {
        let link = MobileWallet.start(&request(0.0, None), &|| false).unwrap();
        assert_eq!(link.url, format!("solana:{ADDRESS}?spl-token={USDC_MINT}"));
        assert_eq!(link.amount_usdc, None);
    }

    #[test]
    fn onramp_needs_a_provider() {
        let err = Onramp.start(&request(5.0, None), &|| false).unwrap_err();
        assert!(err.contains("`onramp` is required"), "{err}");
        let link = Onramp
            .start(&request(5.0, Some(OnrampProvider::Paypal)), &|| false)
            .unwrap();
        assert_eq!(link.provider, Some("paypal"));
        assert_eq!(link.url, "https://www.paypal.com/");
    }
}
