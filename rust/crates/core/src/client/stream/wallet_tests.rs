//! The real connector: what it signs, remembers and asks the chain. The seller
//! and the RPC are local servers.

use serde_json::{Value, json};

use super::super::test_support::*;
use super::*;

fn store() -> (tempfile::TempDir, PaidStreams) {
    let directory = tempfile::tempdir().unwrap();
    let streams = PaidStreams::at(directory.path().join("streams"));
    (directory, streams)
}

fn connector(url: &str, rpc_url: &str, streams: &PaidStreams) -> WalletConnector {
    let offer = stream_offer(url, song());
    WalletConnector::new(approved_by(7, offer, rpc_url, streams.clone())).unwrap()
}

fn limits() -> StreamLimits {
    StreamLimits {
        max_chunks: Some(10),
        max_total: Some(10_000),
    }
}

fn far_future() -> u64 {
    4_000_000_000
}

fn channel_of(payer: &ApprovedPayer) -> String {
    let channel = payer.inner.channel().expect("a channel");
    channel.channel_id().to_string()
}

/// The receipt of a seller that charged `charged` on `channel` so far.
fn receipt(channel: &str, chunk: u64, charged: u64, replay: Option<Value>) -> Value {
    let mut receipt = json!({
        "chunk": chunk, "unitsCharged": 2,
        "settlementResponse": {
            "success": true, "transaction": "", "network": NETWORK,
            "extra": {
                "commitmentId": "c", "chargedAmount": "1000",
                "channelState": {
                    "channelId": channel, "balance": "10000", "totalClaimed": "0",
                    "withdrawRequestedAt": 0, "chargedCumulativeAmount": charged.to_string(),
                },
            },
        },
    });
    if let Some(replay) = replay {
        receipt["replay"] = replay;
    }
    receipt
}

fn replay(units: u64) -> Value {
    json!({"id": ID, "units": units, "expiresAt": far_future()})
}

fn apply(payer: &mut ApprovedPayer, receipt: Value) {
    let receipt = serde_json::from_value(receipt).unwrap();
    payer.apply_receipt(&receipt).unwrap();
}

mod paying {
    use super::*;

    #[tokio::test]
    async fn an_open_escrows_the_budget_on_the_approved_terms() {
        let (_directory, streams) = store();
        let mut payer = connector("http://host/song", NO_RPC, &streams).payer;
        let offer = stream_offer("http://host/song", song()).frame;
        let (_header, accepted) = payer.pay_open(&offer).await.unwrap();
        assert_eq!(accepted.amount, "1000");
        assert_eq!(payer.inner.channel().unwrap().deposit(), 10_000);
    }

    #[tokio::test]
    async fn an_open_on_other_terms_than_approved_is_not_paid() {
        let (_directory, streams) = store();
        type Edit = fn(&mut OfferedRequirements);
        let edits: [(&str, Edit); 2] = [
            ("price", |r| r.amount = "1001".into()),
            ("receiver", |r| {
                r.pay_to = "So11111111111111111111111111111111111111112".into()
            }),
        ];
        for (term, edit) in edits {
            let mut payer = connector("http://host/song", NO_RPC, &streams).payer;
            let mut offer = stream_offer("http://host/song", song()).frame;
            edit(&mut offer.accepts[0]);
            assert!(payer.pay_open(&offer).await.is_err(), "{term}");
        }
    }

    #[tokio::test]
    async fn each_receipt_is_kept_for_a_later_run() {
        let (_directory, streams) = store();
        let mut payer = connector("http://host/song", NO_RPC, &streams).payer;
        let offer = stream_offer("http://host/song", song()).frame;
        payer.pay_open(&offer).await.unwrap();
        let channel = channel_of(&payer);
        apply(&mut payer, receipt(&channel, 1, 1_000, Some(replay(2))));

        assert_eq!(payer.granted.as_ref().unwrap().units, 2);
        let kept = streams.find("http://host/song").expect("a kept receipt");
        assert_eq!(
            (kept.replay.units, kept.replay.id.to_string()),
            (2, ID.into())
        );
        assert_eq!((kept.channel.id, kept.channel.charged), (channel, 1_000));
        assert_eq!(kept.channel.deposit, 10_000);
        assert_eq!(kept.network, NETWORK);
        assert_eq!(kept.payer, payer.payer);
    }

    #[tokio::test]
    async fn a_receipt_without_a_replay_keeps_nothing() {
        let (_directory, streams) = store();
        let mut payer = connector("http://host/song", NO_RPC, &streams).payer;
        let offer = stream_offer("http://host/song", song()).frame;
        payer.pay_open(&offer).await.unwrap();
        let channel = channel_of(&payer);
        apply(&mut payer, receipt(&channel, 1, 1_000, None));
        assert!(payer.granted.is_none());
        assert_eq!(streams.find("http://host/song"), None);
    }

    #[tokio::test]
    async fn a_receipt_that_cannot_be_kept_does_not_stop_the_music() {
        let file = tempfile::NamedTempFile::new().unwrap();
        // A file where the directory should be.
        let streams = PaidStreams::at(file.path().into());
        let mut payer = connector("http://host/song", NO_RPC, &streams).payer;
        let offer = stream_offer("http://host/song", song()).frame;
        payer.pay_open(&offer).await.unwrap();
        let channel = channel_of(&payer);
        apply(&mut payer, receipt(&channel, 1, 1_000, Some(replay(2))));
        assert!(payer.granted.is_some(), "this play can still be resumed");
    }

    #[tokio::test]
    async fn a_refused_open_leaves_no_channel() {
        let (_directory, streams) = store();
        let mut connector = connector("http://host/song", NO_RPC, &streams);
        let offer = stream_offer("http://host/song", song()).frame;
        connector.payer.pay_open(&offer).await.unwrap();
        assert!(connector.payer.inner.channel().is_some());
        connector.discard_channel().unwrap();
        assert!(connector.payer.inner.channel().is_none());
    }
}

mod replaying {
    use super::*;

    /// A stream the wallet of `seed` paid two chunks of.
    async fn paid_by(seed: u8, url: &str, streams: &PaidStreams) -> PaidStream {
        let approved = approved_by(seed, stream_offer(url, song()), NO_RPC, streams.clone());
        let mut payer = ApprovedPayer::of(&approved).unwrap();
        payer
            .pay_open(&stream_offer(url, song()).frame)
            .await
            .unwrap();
        let channel = channel_of(&payer);
        apply(&mut payer, receipt(&channel, 1, 1_000, Some(replay(2))));
        streams.find(url).unwrap()
    }

    #[tokio::test]
    async fn the_rest_is_paid_from_the_same_channel() {
        let (_directory, streams) = store();
        let paid = paid_by(7, "http://host/song", &streams).await;
        let offer = stream_offer("http://host/song", song());
        let stream = approved_by(7, offer, NO_RPC, streams.clone())
            .replaying(paid.clone())
            .unwrap();
        assert!(stream.is_replaying());
        let connector = WalletConnector::new(stream).unwrap();
        let channel = connector.payer.inner.channel().unwrap();
        assert_eq!(channel.channel_id().to_string(), paid.channel.id);
        assert_eq!(channel.charged_cumulative_amount(), 1_000);
        // A replay that has bought nothing yet can still outlast a pause.
        assert_eq!(connector.granted(), Some(&paid.replay));
    }

    #[tokio::test]
    async fn another_wallet_cannot_have_it() {
        let (_directory, streams) = store();
        let paid = paid_by(8, "http://host/song", &streams).await;
        let offer = stream_offer("http://host/song", song());
        let stream = approved_by(7, offer, NO_RPC, streams);
        let refused = stream.replaying(paid);
        assert!(matches!(refused, Err(Error::ReplayGone(_))));
    }

    fn challenge(url: &str) -> Reply {
        let mut frame = stream_offer(url, song()).frame;
        frame.extensions = Some(json!({"sign-in-with-x": {
            "info": {
                "domain": "127.0.0.1", "uri": url, "version": "1", "nonce": "abc123",
                "issuedAt": "2026-01-01T00:00:00Z",
            },
            "supportedChains": [{"chainId": NETWORK, "type": "ed25519"}],
        }}));
        Reply::challenge(&frame)
    }

    /// A seller that answers a resume with `refusal`, and a 402 otherwise.
    async fn refusing(refusal: &'static str) -> Server {
        Server::start(move |asked| {
            if asked.header("PAYMENT-STREAM-RESUME").is_some() {
                return Reply::status(refusal);
            }
            let host = asked.header("host").unwrap();
            challenge(&format!("http://{host}/song"))
        })
        .await
    }

    async fn resume(seller: &Server, paid: &PaidStream, streams: &PaidStreams) -> StreamError {
        let mut connector = connector(&seller.url, NO_RPC, streams);
        let target = ResumeTarget {
            id: paid.replay.id.clone(),
            from: 0,
        };
        let sink = &mut tokio::io::sink();
        let result = connector
            .resume(Offer::Fresh, &target, limits(), sink)
            .await;
        result.expect_err("the seller refuses")
    }

    #[tokio::test]
    async fn one_the_seller_no_longer_has_is_forgotten() {
        let (_directory, streams) = store();
        let seller = refusing("410 Gone").await;
        let paid = paid_by(7, &seller.url, &streams).await;
        let error = resume(&seller, &paid, &streams).await;
        assert!(matches!(error, StreamError::ReplayGone));
        assert_eq!(streams.find(&seller.url), None);
        let asked = seller.asked();
        assert_eq!(asked.len(), 2, "a fresh challenge, then the resume");
        assert!(asked[1].header("SIGN-IN-WITH-X").is_some());
        assert!(asked[1].header("PAYMENT-SIGNATURE").is_none());
    }

    #[tokio::test]
    async fn one_that_is_only_busy_is_kept() {
        let (_directory, streams) = store();
        let seller = refusing("409 Conflict").await;
        let paid = paid_by(7, &seller.url, &streams).await;
        let error = resume(&seller, &paid, &streams).await;
        assert!(matches!(error, StreamError::ReplayBusy));
        assert_eq!(streams.find(&seller.url), Some(paid));
    }
}

mod connecting {
    use super::*;

    fn end() -> String {
        let end = json!({
            "chunksPurchased": 0, "unitsDelivered": 0, "totalCharged": "0", "reason": "complete",
        });
        format!("event: x402-stream-end\ndata: {end}\n\n")
    }

    async fn seller() -> Server {
        Server::start(|asked| match asked.header("PAYMENT-SIGNATURE") {
            Some(_) => Reply::events(&end()),
            None => Reply::challenge(&stream_offer("http://host/song", song()).frame),
        })
        .await
    }

    async fn open(connector: &mut WalletConnector, offer: Offer) -> StreamSummary {
        let sink = &mut tokio::io::sink();
        connector.open(offer, limits(), sink).await.unwrap()
    }

    #[tokio::test]
    async fn the_approved_offer_saves_a_request_while_it_is_recent() {
        let (_directory, streams) = store();
        let seller = seller().await;
        let mut connector = connector(&seller.url, NO_RPC, &streams);
        open(&mut connector, Offer::Held).await;
        assert_eq!(seller.asked().len(), 1);
    }

    #[tokio::test]
    async fn a_fresh_offer_is_asked_for_first() {
        let (_directory, streams) = store();
        let seller = seller().await;
        let mut connector = connector(&seller.url, NO_RPC, &streams);
        open(&mut connector, Offer::Fresh).await;
        let asked = seller.asked();
        assert_eq!(asked.len(), 2);
        assert!(asked[0].header("PAYMENT-SIGNATURE").is_none());
        assert!(asked.iter().all(|asked| asked.method == "GET"));
    }
}

mod funding {
    use super::*;

    /// A sandbox RPC whose wallet holds `balance`; `None` for no account.
    async fn sandbox(balance: Option<&'static str>, funds: bool) -> Server {
        Server::start(move |asked| {
            let call: Value = serde_json::from_str(&asked.body).unwrap();
            let refusal = json!({"code": -32602, "message": "refused"});
            let answer = match (call["method"].as_str().unwrap(), balance) {
                ("getTokenAccountBalance", Some(amount)) => json!({"result": {
                    "context": {"slot": 1},
                    "value": {"amount": amount, "decimals": 6, "uiAmountString": "0"},
                }}),
                ("getTokenAccountBalance", None) => json!({"error": refusal}),
                (_, _) if funds => json!({"result": "ok"}),
                (_, _) => json!({"error": refusal}),
            };
            let mut reply = answer;
            reply["jsonrpc"] = "2.0".into();
            reply["id"] = call["id"].clone();
            Reply::json(&reply)
        })
        .await
    }

    async fn is_funded(rpc: &Server) -> bool {
        let (_directory, streams) = store();
        let mut connector = connector("http://host/song", &rpc.url, &streams);
        connector.fund_if_short().await
    }

    fn cheats(rpc: &Server) -> usize {
        let asked = rpc.asked();
        let cheats = asked.iter().filter(|asked| asked.body.contains("surfnet_"));
        cheats.count()
    }

    #[tokio::test]
    async fn a_wallet_that_covers_the_budget_is_left_alone() {
        let rpc = sandbox(Some("10000"), true).await;
        assert!(!is_funded(&rpc).await);
        assert_eq!(cheats(&rpc), 0);
    }

    #[tokio::test]
    async fn one_unit_short_is_short() {
        let rpc = sandbox(Some("9999"), true).await;
        assert!(is_funded(&rpc).await);
        assert_eq!(cheats(&rpc), 2, "SOL and USDC");
    }

    #[tokio::test]
    async fn a_wallet_that_never_held_the_token_is_short() {
        let rpc = sandbox(None, true).await;
        assert!(is_funded(&rpc).await);
    }

    #[tokio::test]
    async fn a_sandbox_that_will_not_fund_is_not_worth_another_try() {
        let rpc = sandbox(Some("0"), false).await;
        assert!(!is_funded(&rpc).await);
    }
}
