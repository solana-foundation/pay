//! The ways `topup` can fund a Pay account.
//!
//! [`TopupMethod`] is the closed set of options and [`TopupFlow`] what each
//! implements. A server lists and accepts only the flows it holds: every
//! server has `mobile_wallet` and `onramp`, and the program embedding it may
//! add others with `McpOptions::topups`. pay-connect adds none, so it cannot
//! run a flow that needs the user's machine, whatever Cargo features a
//! workspace build turns on.

use std::sync::Arc;

use rmcp::schemars;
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
    pub(crate) const ALL: [Self; 3] = [Self::MobileWallet, Self::Onramp, Self::LedgerAgentIntent];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::MobileWallet => "mobile_wallet",
            Self::Onramp => "onramp",
            Self::LedgerAgentIntent => "ledger_agent_intent",
        }
    }

    /// The tool parameters only this method takes.
    pub(crate) fn parameters(self) -> &'static [&'static str] {
        match self {
            Self::MobileWallet => &[],
            Self::Onramp => &["onramp"],
            Self::LedgerAgentIntent => &["ledger_profile", "ledger_account"],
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

struct MobileWallet;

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

struct Onramp;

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

/// The flows one server offers, at most one per method.
#[derive(Clone)]
pub(crate) struct TopupFlows(Vec<Arc<dyn TopupFlow>>);

impl Default for TopupFlows {
    /// The flows that work on every server.
    fn default() -> Self {
        Self(vec![Arc::new(MobileWallet), Arc::new(Onramp)])
    }
}

impl TopupFlows {
    pub(crate) fn add(&mut self, flow: Arc<dyn TopupFlow>) {
        let method = flow.method();
        assert!(self.find(method).is_none(), "one flow per method");
        self.0.push(flow);
    }

    fn find(&self, method: TopupMethod) -> Option<&Arc<dyn TopupFlow>> {
        self.0.iter().find(|flow| flow.method() == method)
    }

    /// The flow for `method`, or why this server has none.
    pub(crate) fn get(&self, method: TopupMethod) -> Result<Arc<dyn TopupFlow>, String> {
        self.find(method).cloned().ok_or_else(|| {
            let offered = self
                .0
                .iter()
                .map(|flow| format!("`{}`", flow.method().as_str()));
            format!(
                "`{}` is not available on this server. Use {}.",
                method.as_str(),
                any_of(offered.collect())
            )
        })
    }

    /// List `topup` as this server runs it. `tool` is the declared one, whose
    /// schema covers every method.
    pub(crate) fn describe(&self, tool: &mut rmcp::model::Tool) {
        assert_eq!(tool.name, "topup");
        tool.description = Some(self.description().into());
        tool.input_schema = Arc::new(self.schema(&tool.input_schema));
        let is_link_only = !self.submits_proposals();
        let hints = tool.annotations.as_mut().expect("topup declares hints");
        // Each proposal is a new one at a third party. Neither effect is
        // destructive: only the user's approval moves funds.
        hints.read_only_hint = Some(is_link_only);
        hints.idempotent_hint = Some(is_link_only);
        hints.open_world_hint = Some(!is_link_only);
        hints.destructive_hint = Some(false);
    }

    fn submits_proposals(&self) -> bool {
        self.0
            .iter()
            .any(|flow| flow.effect() == TopupEffect::Proposal)
    }

    fn description(&self) -> String {
        let choices = self
            .0
            .iter()
            .map(|flow| format!("`{}` for {}", flow.method().as_str(), flow.summary()));
        let choices = any_of(choices.collect());
        let effect = if self.submits_proposals() {
            "This tool never moves funds: it renders a QR PNG and returns the funding address, and a \
             proposed transfer moves nothing until the user approves it."
        } else {
            "This tool does not spend funds or initiate a purchase; it only renders the QR PNG and \
             returns the funding address."
        };
        format!(
            "Generate a top-up QR code PNG for the user's Pay account.\n\n\
             Use this when the user asks to top up, fund, add money, deposit stablecoins, or \
             create a QR code for adding funds to Pay. The user must choose the top-up method: \
             {choices}. When `method` is `onramp`, the user must also specify the provider \
             (`coinbase`, `paypal`, or `venmo`). {effect}\n"
        )
    }

    /// `declared` without the methods this server lacks, nor the parameters
    /// only they take.
    fn schema(&self, declared: &rmcp::model::JsonObject) -> rmcp::model::JsonObject {
        let mut schema = declared.clone();
        for method in TopupMethod::ALL {
            if self.find(method).is_none() {
                remove_method(&mut schema, method);
            }
        }
        schema
    }
}

fn remove_method(schema: &mut rmcp::model::JsonObject, method: TopupMethod) {
    let properties = schema
        .get_mut("properties")
        .and_then(|properties| properties.as_object_mut())
        .expect("topup's schema has properties");
    for parameter in method.parameters() {
        let removed = properties.remove(*parameter);
        assert!(removed.is_some(), "topup declares {parameter}");
    }
    let methods = schema
        .get_mut("$defs")
        .and_then(|definitions| definitions.pointer_mut("/TopupMethod/enum"))
        .and_then(|methods| methods.as_array_mut())
        .expect("topup's schema lists its methods");
    let declared = methods.len();
    methods.retain(|listed| listed != method.as_str());
    assert_eq!(methods.len() + 1, declared, "topup declares the method");
}

/// `a`, `a or b`, or `a, b, or c`.
fn any_of(mut choices: Vec<String>) -> String {
    let last = choices.pop().expect("a server has a top-up method");
    match choices.len() {
        0 => last,
        1 => format!("{} or {last}", choices[0]),
        _ => format!("{}, or {last}", choices.join(", ")),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const ADDRESS: &str = "11111111111111111111111111111111";

    /// A proposal flow that answers `answer` and records what it is asked.
    pub(crate) struct FakeProposals {
        answer: Result<TopupLink, String>,
        asked: std::sync::Mutex<Vec<TopupRequest>>,
    }

    impl FakeProposals {
        pub(crate) fn answering(answer: Result<TopupLink, String>) -> Arc<Self> {
            let asked = std::sync::Mutex::default();
            Arc::new(Self { answer, asked })
        }

        pub(crate) fn asked(&self) -> Vec<TopupRequest> {
            self.asked.lock().unwrap().clone()
        }
    }

    impl TopupFlow for FakeProposals {
        fn method(&self) -> TopupMethod {
            TopupMethod::LedgerAgentIntent
        }

        fn effect(&self) -> TopupEffect {
            TopupEffect::Proposal
        }

        fn summary(&self) -> &'static str {
            "a USDC transfer proposed to their Ledger"
        }

        fn start(
            &self,
            request: &TopupRequest,
            is_cancelled: &dyn Fn() -> bool,
        ) -> Result<TopupLink, String> {
            if is_cancelled() {
                return Err("cancelled".to_string());
            }
            self.asked.lock().unwrap().push(request.clone());
            self.answer.clone()
        }
    }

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

    #[test]
    fn a_missing_flow_names_the_ones_offered() {
        let mut flows = TopupFlows::default();
        let refused = flows.get(TopupMethod::LedgerAgentIntent).err().unwrap();
        assert_eq!(
            refused,
            "`ledger_agent_intent` is not available on this server. Use `mobile_wallet` or \
             `onramp`."
        );

        // Control: once added, it is found.
        flows.add(FakeProposals::answering(Err(String::new())));
        assert!(flows.get(TopupMethod::LedgerAgentIntent).is_ok());
    }

    #[test]
    #[should_panic(expected = "one flow per method")]
    fn a_method_has_one_flow() {
        TopupFlows::default().add(Arc::new(MobileWallet));
    }
}
