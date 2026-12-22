//! The top-up flows one MCP server offers, and how `topup` lists them.
//!
//! Every server has `mobile_wallet` and `onramp`; `pay mcp` adds others with
//! `McpOptions::topups`. pay-connect adds none, so it cannot run a flow that
//! needs the user's machine, whatever Cargo features a workspace build turns on.

use std::sync::Arc;

use pay_topup::{MobileWallet, Onramp, TopupEffect, TopupFlow, TopupMethod};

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

/// The tool parameters only `method` takes.
fn parameters(method: TopupMethod) -> &'static [&'static str] {
    match method {
        TopupMethod::MobileWallet => &[],
        TopupMethod::Onramp => &["onramp"],
        TopupMethod::LedgerAgentIntent => &["ledger_profile", "ledger_account"],
    }
}

fn remove_method(schema: &mut rmcp::model::JsonObject, method: TopupMethod) {
    let properties = schema
        .get_mut("properties")
        .and_then(|properties| properties.as_object_mut())
        .expect("topup's schema has properties");
    for parameter in parameters(method) {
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
    use pay_topup::{TopupLink, TopupRequest};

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
