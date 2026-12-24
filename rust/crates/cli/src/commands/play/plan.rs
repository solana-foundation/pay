//! What a play may cost and what to tell the listener about it, decided before
//! the wallet is asked. Nothing here prints, prompts or touches the network.

use pay_core::client::paid_streams::PaidStream;
use pay_core::client::stream::{STREAM_BUDGET_DEFAULT_BASE_UNITS, StreamBudget, StreamOpenOffer};

use crate::commands::display_token_amount;

/// What the command line lets a stream cost.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Spending {
    /// `--budget`.
    pub(super) requested: Option<u64>,
    /// `--yolo-upto`: nothing above it is paid without asking.
    pub(super) payment_cap: Option<u64>,
}

impl Spending {
    /// The requested budget or the default, held under the cap.
    pub(super) fn limit(self) -> pay_core::Result<StreamBudget> {
        let limit = match (self.requested, self.payment_cap) {
            (Some(budget), Some(cap)) if budget > cap => {
                return Err(pay_core::Error::PaymentRejected(format!(
                    "the stream budget {budget} is above the automatic payment cap {cap}"
                )));
            }
            (Some(budget), _) => budget,
            (None, Some(cap)) => STREAM_BUDGET_DEFAULT_BASE_UNITS.min(cap),
            (None, None) => STREAM_BUDGET_DEFAULT_BASE_UNITS,
        };
        StreamBudget::new(limit)
    }

    /// Whether pay may offer to raise the budget to `full` at all: never past
    /// one the listener chose, the cap, or pay's own ceiling.
    fn may_raise_to(self, full: u64) -> bool {
        self.requested.is_none()
            && StreamBudget::new(full).is_ok()
            && self.payment_cap.is_none_or(|cap| full <= cap)
    }
}

/// A play as the wallet will be asked for it.
#[derive(Debug)]
pub(super) struct PlayPlan {
    pub(super) budget: StreamBudget,
    /// What to tell the listener first, one line each.
    pub(super) notices: Vec<String>,
}

/// Settle the budget of `offer`, less what `paid` covers. `confirm` is asked,
/// with the price in words, whether to go over the default budget for all of
/// it.
pub(super) fn plan_play(
    offer: &StreamOpenOffer,
    paid: Option<&PaidStream>,
    spending: Spending,
    confirm: impl FnOnce(&str) -> bool,
) -> pay_core::Result<PlayPlan> {
    let asset = &offer.requirements().asset;
    let usd = |amount: u64| display_token_amount(&amount.to_string(), asset);
    let limit = spending.limit()?.base_units();
    let chunk = offer.price_per_chunk()?;
    let price = match paid {
        Some(paid) => offer.price_after(paid)?,
        None => offer.full_price()?,
    };
    let mut notices = Vec::new();
    if let Some(paid) = paid {
        let unit = offer.unit().unwrap_or("unit");
        let units = paid.replay.units;
        notices.push(format!(
            "You already paid for {units} {unit}s of this: they play again free."
        ));
    }
    let what = if paid.is_some() {
        "the rest"
    } else {
        "all of it"
    };
    let per_chunk = usd(chunk);
    let (budget, notice) = match price {
        None => (
            limit,
            format!(
                "Metered stream: {per_chunk} per chunk; budget {}.",
                usd(limit)
            ),
        ),
        Some(0) => (limit, "Metered stream: nothing left to pay.".to_string()),
        Some(full) if full <= limit || (spending.may_raise_to(full) && confirm(&usd(full))) => (
            full.max(limit),
            format!(
                "Metered stream: {} for {what} ({per_chunk} per chunk).",
                usd(full)
            ),
        ),
        Some(full) => (
            limit,
            format!(
                "Metered stream: {} for {what}, but the budget is {}: it will stop early. \
                 Pass --budget to hear it to the end.",
                usd(full),
                usd(limit)
            ),
        ),
    };
    notices.push(notice);
    let budget = match (paid, price) {
        // The rest only. One chunk is the least a budget can be, also when
        // nothing is left: the server then offers nothing to spend it on.
        (Some(_), Some(rest)) => budget.min(rest.max(chunk)),
        _ => budget,
    };
    Ok(PlayPlan {
        budget: StreamBudget::new(budget)?,
        notices,
    })
}

#[cfg(test)]
#[path = "plan_tests.rs"]
pub(super) mod tests;
