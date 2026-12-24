//! Offers, budgets and approval.

use std::time::Duration;

use serde_json::{Value, json};

use super::test_support::*;
use super::*;

#[test]
fn budget_is_positive_and_bounded() {
    assert!(StreamBudget::new(0).is_err());
    assert!(StreamBudget::new(STREAM_BUDGET_MAX_BASE_UNITS + 1).is_err());
    assert_eq!(
        StreamBudget::new(STREAM_BUDGET_MAX_BASE_UNITS)
            .unwrap()
            .base_units(),
        STREAM_BUDGET_MAX_BASE_UNITS
    );
    assert!(StreamBudget::new(STREAM_BUDGET_DEFAULT_BASE_UNITS).is_ok());
}

#[test]
fn the_open_entry_must_be_batch_settlement_with_an_open_stream() {
    let exact = entry("exact", "1000", open());
    let refill = entry(
        "batch-settlement",
        "1000",
        json!({"id": "ms_9f3c7e2a81b44d0e9c6f1a2b3c4d5e6f", "chunk": 2}),
    );
    assert!(open_stream_entry(&frame(vec![exact.clone()])).is_err());
    assert!(open_stream_entry(&frame(vec![refill])).is_err());
    let plain = entry("batch-settlement", "1000", Value::Null);
    assert!(open_stream_entry(&frame(vec![plain])).is_err());
    let chosen = open_stream_entry(&frame(vec![
        exact,
        entry("batch-settlement", "1000", open()),
    ]))
    .unwrap();
    assert_eq!(chosen.amount, "1000");
    assert!(matches!(chosen.extra.stream, Some(StreamOffer::Open(_))));
}

#[test]
fn advertised_offers_are_detected_from_extra_stream() {
    let stream = entry("batch-settlement", "1000", open());
    let mut plain = stream.clone();
    plain["extra"].as_object_mut().unwrap().remove("stream");
    assert!(advertises_metered_stream(&[plain.clone(), stream]));
    assert!(!advertises_metered_stream(&[plain]));
    assert!(!advertises_metered_stream(&[]));
}

#[test]
fn payment_required_headers_are_bounded() {
    let oversized = vec![b'A'; PAYMENT_REQUIRED_HEADER_BYTES_MAX + 4];
    assert!(decode_payment_required(&oversized).is_err());
    let json = serde_json::to_vec(&json!({
        "x402Version": 2,
        "accepts": [entry("batch-settlement", "1000", open())],
    }))
    .unwrap();
    let encoded = base64::engine::general_purpose::STANDARD.encode(json);
    let decoded = decode_payment_required(encoded.as_bytes()).unwrap();
    assert_eq!(decoded.accepts.len(), 1);
}

fn offer(stream: Value) -> BatchRequirements {
    open_stream_entry(&frame(vec![entry("batch-settlement", "1000", stream)])).unwrap()
}

#[test]
fn a_stream_of_known_length_has_a_full_price() {
    let song = json!({"chunk": 1, "unitsPerChunk": 2, "maxChunks": 105});
    assert_eq!(full_price(&offer(song)).unwrap(), Some(105_000));
    assert_eq!(full_price(&offer(open())).unwrap(), None);
    // A total past u64 is no price at all.
    let mut absurd = offer(json!({"chunk": 1, "unitsPerChunk": 2, "maxChunks": 3}));
    absurd.amount = (u64::MAX / 2).to_string();
    assert_eq!(full_price(&absurd).unwrap(), None);
}

#[test]
fn the_escrow_is_the_full_price_within_the_limit() {
    let limit = StreamBudget::new(200_000).unwrap();
    let song = offer(json!({"chunk": 1, "unitsPerChunk": 2, "maxChunks": 105}));
    assert_eq!(escrow_for(&song, limit).unwrap().base_units(), 105_000);
    let tight = StreamBudget::new(100_000).unwrap();
    assert_eq!(escrow_for(&song, tight).unwrap(), tight);
    assert_eq!(escrow_for(&offer(open()), limit).unwrap(), limit);
    // The server's minimum deposit is a floor.
    let mut floored = offer(json!({"chunk": 1, "unitsPerChunk": 2, "maxChunks": 2}));
    floored.extra.min_deposit = Some("5000".into());
    assert_eq!(escrow_for(&floored, limit).unwrap().base_units(), 5_000);
}

#[test]
fn the_budget_caps_the_chunks_bought() {
    let budget = StreamBudget::new(10_500).unwrap();
    let requirements =
        open_stream_entry(&frame(vec![entry("batch-settlement", "1000", open())])).unwrap();
    assert_eq!(chunks_affordable(&requirements, budget).unwrap(), 10);

    let capped = json!({"chunk": 1, "unitsPerChunk": 2, "maxChunks": 3});
    let requirements =
        open_stream_entry(&frame(vec![entry("batch-settlement", "1000", capped)])).unwrap();
    assert_eq!(chunks_affordable(&requirements, budget).unwrap(), 3);

    let pricey =
        open_stream_entry(&frame(vec![entry("batch-settlement", "20000", open())])).unwrap();
    assert!(chunks_affordable(&pricey, budget).is_err());

    let mut unpriced = entry("batch-settlement", "1000", open());
    unpriced["asset"] = json!("So11111111111111111111111111111111111111112");
    let unpriced = open_stream_entry(&frame(vec![unpriced])).unwrap();
    assert!(chunks_affordable(&unpriced, budget).is_err());
}

fn paid(units: u64) -> PaidStream {
    serde_json::from_value(json!({
        "url": "u", "payer": "p", "network": NETWORK,
        "replay": {"id": ID, "units": units, "expiresAt": 1},
        "channel": {"id": "c", "charged": 0, "deposit": 0, "config": {
            "payer": "p", "payerAuthorizer": "p", "receiver": "r", "receiverAuthorizer": "r",
            "token": "t", "withdrawDelay": 900, "salt": "1", "openSlot": 1,
        }},
    }))
    .unwrap()
}

#[test]
fn what_is_left_to_pay_is_the_unpaid_chunks() {
    let song = stream_offer("u", song());
    assert_eq!(song.full_price().unwrap(), Some(10_000));
    for (units, left) in [(0, 10_000), (2, 9_000), (18, 1_000), (20, 0), (99, 0)] {
        let price = song.price_after(&paid(units)).unwrap();
        assert_eq!(price, Some(left), "{units} units paid");
    }
    let endless = stream_offer("u", open());
    assert_eq!(endless.price_after(&paid(2)).unwrap(), None);
}

#[test]
fn an_offer_says_what_it_counts_and_whether_it_replays() {
    let song = stream_offer("u", song());
    assert_eq!((song.unit(), song.is_replayable()), (Some("second"), true));
    let plain = stream_offer("u", json!({"chunk": 1, "unitsPerChunk": 2}));
    assert_eq!((plain.unit(), plain.is_replayable()), (None, false));
}

#[tokio::test(start_paused = true)]
async fn an_offer_is_paid_as_it_is_for_fifteen_seconds() {
    let offer = stream_offer("u", song());
    tokio::time::advance(OFFER_AGE_MAX).await;
    assert!(offer.recent_frame().is_some());
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(offer.recent_frame().is_none(), "its blockhash may expire");
}

mod probing {
    use super::*;

    async fn probe(reply: impl Fn() -> Reply + Send + Sync + 'static) -> Result<StreamOpenOffer> {
        let server = Server::start(move |_| reply()).await;
        probe_stream(&server.url).await
    }

    #[tokio::test]
    async fn a_stream_offer_is_read_from_the_402() {
        let offer = probe(|| Reply::challenge(&stream_offer("u", song()).frame)).await;
        let offer = offer.unwrap();
        assert_eq!(offer.full_price().unwrap(), Some(10_000));
        assert!(offer.url().ends_with("/song"));
    }

    #[tokio::test]
    async fn anything_else_is_not_a_paid_stream() {
        let free = probe(|| Reply::status("200 OK")).await;
        assert!(free.unwrap_err().to_string().contains("not a paid stream"));
        let bare = probe(|| Reply::status("402 Payment Required")).await;
        assert!(bare.unwrap_err().to_string().contains("PAYMENT-REQUIRED"));
        let single = entry("batch-settlement", "1000", Value::Null);
        let single = probe(move || Reply::challenge(&frame(vec![single.clone()]))).await;
        assert!(single.is_err(), "a payment for one answer");
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        let moved = probe(|| Reply::status("302 Found\r\nlocation: /elsewhere")).await;
        assert!(moved.unwrap_err().to_string().contains("302"));
    }
}

mod approving {
    use super::*;

    fn approved(auto_fund: bool) -> ApprovedStream {
        let directory = tempfile::tempdir().unwrap();
        let streams = PaidStreams::at(directory.path().into());
        let mut stream = approved_by(7, stream_offer("u", song()), NO_RPC, streams);
        stream.approval.auto_fund_surfpool = auto_fund;
        stream
    }

    #[test]
    fn a_play_is_held_to_the_approved_budget() {
        let play = approved(false).play().unwrap();
        assert_eq!(play.start, Start::New);
        assert_eq!(play.limits.max_chunks, Some(10));
        assert_eq!(play.limits.max_total, Some(10_000));
        assert_eq!(play.price_per_chunk, 1_000);
    }

    /// Only sandbox money may be signed away twice.
    #[test]
    fn money_is_real_unless_the_sandbox_gives_it_away() {
        assert_eq!(approved(false).play().unwrap().money, Money::Real);
        assert_eq!(approved(true).play().unwrap().money, Money::Play);
    }

    #[test]
    fn a_play_of_something_paid_starts_with_it() {
        let stream = approved(false);
        let mut paid = paid(4);
        paid.payer = stream.payer_pubkey();
        let play = stream.replaying(paid).unwrap().play().unwrap();
        let Start::Replay(target) = play.start else {
            panic!("a replay");
        };
        assert_eq!((target.id.to_string(), target.from), (ID.into(), 0));
    }

    #[test]
    fn an_offer_over_budget_never_reaches_the_wallet() {
        use crate::accounts::MemoryAccountsStore;
        let directory = tempfile::tempdir().unwrap();
        let store = MemoryAccountsStore::new();
        let refused = ApprovedStream::approve(
            stream_offer("u", open()),
            StreamBudget::new(999).unwrap(),
            &store,
            PaidStreams::at(directory.path().into()),
            None,
            None,
        );
        assert!(matches!(refused, Err(Error::PaymentRejected(_))));
        assert_eq!(store.save_count(), 0, "no wallet was made for it");
    }
}
