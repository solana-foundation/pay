//! Proposing a top-up from the user's Ledger, for `topup` with
//! `method: "ledger_agent_intent"`.
//!
//! This crate only defines the request. `pay mcp` supplies the program that
//! makes it, so a server built without one, such as mcp.pay.sh, cannot run
//! anything and does not list the method.

/// Proposes USDC transfers through Ledger Agent Intent. A proposal moves
/// nothing until the user approves it on their Ledger.
pub trait LedgerAgentIntent: Send + Sync {
    /// Propose `transfer`, blocking until the proposal exists. Must propose
    /// nothing once `is_cancelled`: nobody would receive the review link.
    fn propose(
        &self,
        transfer: &LedgerTransfer,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<LedgerProposal, String>;
}

/// A USDC transfer to a Pay account configured on this machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerTransfer {
    pub recipient: String,
    /// Decimal amount above zero, such as `5` or `2.5`.
    pub amount_usdc: String,
    /// The USDC mint.
    pub mint: &'static str,
    /// Agent Intent profile id, when the call names one.
    pub profile: Option<String>,
    /// Sending account on the Ledger, when the call names one.
    pub sender: Option<String>,
}

/// A transfer waiting for the user's approval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerProposal {
    /// Where the user reviews it.
    pub review_url: String,
    /// Absent when the service did not return it.
    pub intent_id: Option<String>,
    /// The address on the Ledger that sends the funds.
    pub sender: Option<String>,
}
