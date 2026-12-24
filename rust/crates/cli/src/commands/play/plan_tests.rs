use serde_json::{Value, json};

use super::*;

const USDC: &str = "4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU";
const KEY: &str = "CXhrFZJLKqjzmP3sjYLcF4dTeXWKCy9e2SXXZ2Yo6MPY";

/// A receipt for the first `units` of a stream.
pub(in crate::commands::play) fn paid(units: u64) -> PaidStream {
    serde_json::from_value(json!({
        "url": "u", "payer": "p", "network": "n",
        "replay": {"id": "ms_9f3c7e2a81b44d0e9c6f1a2b3c4d5e6f", "units": units, "expiresAt": 1},
        "channel": {"id": "c", "charged": 0, "deposit": 0, "config": {
            "payer": "p", "payerAuthorizer": "p", "receiver": "r", "receiverAuthorizer": "r",
            "token": "t", "withdrawDelay": 900, "salt": "1", "openSlot": 1,
        }},
    }))
    .unwrap()
}

/// Seconds of audio at 1000 base units for two of them.
fn offer(max_chunks: Option<u64>) -> StreamOpenOffer {
    let mut stream = json!({"chunk": 1, "unit": "second", "unitsPerChunk": 2});
    if let Some(chunks) = max_chunks {
        stream["maxChunks"] = Value::from(chunks);
    }
    let frame = json!({"x402Version": 2, "accepts": [{
        "scheme": "batch-settlement",
        "network": "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1",
        "amount": "1000", "asset": USDC, "payTo": KEY, "maxTimeoutSeconds": 300,
        "extra": {
            "feePayer": KEY, "receiverAuthorizer": KEY, "withdrawDelay": 3600,
            "tokenProgram": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
            "recentBlockhash": "4vJ9JU1bJJE96FWSJKvHsmmFADCg4gpZQff4P3bkLKi",
            "recentSlot": 341_000_000, "stream": stream,
        },
    }]});
    StreamOpenOffer::from_frame("u", serde_json::from_value(frame).unwrap()).unwrap()
}

fn requesting(budget: u64) -> Spending {
    Spending {
        requested: Some(budget),
        payment_cap: None,
    }
}

fn capped(cap: u64) -> Spending {
    Spending {
        requested: None,
        payment_cap: Some(cap),
    }
}

fn unasked(_: &str) -> bool {
    panic!("there is nothing to ask");
}

/// The budget and the last notice of a play.
fn planned(
    chunks: Option<u64>,
    units_paid: Option<u64>,
    spending: Spending,
    confirm: impl FnOnce(&str) -> bool,
) -> (u64, String) {
    let paid = units_paid.map(paid);
    let mut plan = plan_play(&offer(chunks), paid.as_ref(), spending, confirm).unwrap();
    assert_eq!(plan.notices.len(), 1 + usize::from(units_paid.is_some()));
    (plan.budget.base_units(), plan.notices.pop().unwrap())
}

#[test]
fn the_budget_respects_the_automatic_payment_cap() {
    let limit = |requested, payment_cap| {
        let spending = Spending {
            requested,
            payment_cap,
        };
        spending.limit().map(StreamBudget::base_units)
    };
    assert_eq!(limit(None, None).unwrap(), STREAM_BUDGET_DEFAULT_BASE_UNITS);
    assert_eq!(limit(Some(7), None).unwrap(), 7);
    assert_eq!(limit(None, Some(5)).unwrap(), 5);
    assert_eq!(limit(Some(5), Some(5)).unwrap(), 5);
    assert!(limit(Some(6), Some(5)).is_err());
    assert!(limit(Some(0), None).is_err());
    assert!(limit(Some(u64::MAX), None).is_err(), "above pay's ceiling");
}

#[test]
fn a_stream_within_budget_tells_its_whole_price() {
    let (budget, notice) = planned(Some(100), None, Spending::default(), unasked);
    assert_eq!(budget, STREAM_BUDGET_DEFAULT_BASE_UNITS);
    assert_eq!(
        notice,
        "Metered stream: 0.1 USDC for all of it (0.001 USDC per chunk)."
    );
}

#[test]
fn a_stream_of_unknown_length_tells_its_budget() {
    let (budget, notice) = planned(None, None, requesting(50_000), unasked);
    assert_eq!(budget, 50_000);
    assert_eq!(
        notice,
        "Metered stream: 0.001 USDC per chunk; budget 0.05 USDC."
    );
}

#[test]
fn one_chunk_over_the_default_budget_is_asked_about() {
    let (budget, notice) = planned(Some(101), None, Spending::default(), |price| {
        assert_eq!(price, "0.101 USDC");
        true
    });
    assert_eq!(budget, 101_000);
    assert!(notice.contains("0.101 USDC for all of it"), "{notice}");
}

#[test]
fn a_no_keeps_the_budget_and_says_it_will_stop() {
    let (budget, notice) = planned(Some(101), None, Spending::default(), |_| false);
    assert_eq!(budget, STREAM_BUDGET_DEFAULT_BASE_UNITS);
    assert!(notice.contains("but the budget is 0.1 USDC"), "{notice}");
    assert!(notice.contains("stop early"), "{notice}");
}

#[test]
fn a_chosen_budget_is_never_questioned() {
    let (budget, notice) = planned(Some(10), None, requesting(9_999), unasked);
    assert_eq!(budget, 9_999);
    assert!(notice.contains("stop early"), "{notice}");
}

#[test]
fn raising_the_budget_past_a_cap_is_not_offered() {
    let (budget, _) = planned(Some(101), None, capped(100_999), unasked);
    assert_eq!(budget, STREAM_BUDGET_DEFAULT_BASE_UNITS);
    let (budget, _) = planned(Some(101), None, capped(101_000), |_| true);
    assert_eq!(budget, 101_000);
    // Past pay's own ceiling, cap or no cap.
    let (budget, _) = planned(Some(1_000_000_000), None, Spending::default(), unasked);
    assert_eq!(budget, STREAM_BUDGET_DEFAULT_BASE_UNITS);
}

#[test]
fn only_the_unpaid_rest_is_asked_for() {
    let plan = plan_play(
        &offer(Some(10)),
        Some(&paid(8)),
        Spending::default(),
        unasked,
    )
    .unwrap();
    assert_eq!(plan.budget.base_units(), 6_000);
    assert_eq!(
        plan.notices,
        [
            "You already paid for 8 seconds of this: they play again free.",
            "Metered stream: 0.006 USDC for the rest (0.001 USDC per chunk).",
        ]
    );
}

/// The least a budget can be is a chunk; nothing asks for it.
#[test]
fn a_stream_paid_in_full_costs_nothing_more() {
    let (budget, notice) = planned(Some(10), Some(20), Spending::default(), unasked);
    assert_eq!(budget, 1_000);
    assert_eq!(notice, "Metered stream: nothing left to pay.");
}

#[test]
fn a_long_rest_is_asked_about_like_a_long_stream() {
    let (budget, notice) = planned(Some(200), Some(20), Spending::default(), |price| {
        assert_eq!(price, "0.19 USDC");
        true
    });
    assert_eq!(budget, 190_000);
    assert!(notice.contains("for the rest"), "{notice}");
    let (budget, notice) = planned(Some(200), Some(20), Spending::default(), |_| false);
    assert_eq!(budget, STREAM_BUDGET_DEFAULT_BASE_UNITS);
    assert!(notice.contains("for the rest, but"), "{notice}");
}

#[test]
fn a_paid_stream_of_unknown_length_keeps_the_whole_budget() {
    let (budget, _) = planned(None, Some(20), requesting(50_000), unasked);
    assert_eq!(budget, 50_000);
}

/// A replay once raised a budget below one chunk to a chunk.
#[test]
fn a_replay_never_raises_a_chosen_budget() {
    for units_paid in [None, Some(8), Some(20)] {
        let (budget, _) = planned(Some(10), units_paid, requesting(500), unasked);
        assert_eq!(budget, 500, "{units_paid:?} units paid");
    }
}
