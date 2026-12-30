//! `pay curl` and `pay fetch` at an endpoint whose 402 offers both an x402
//! sign-in and a payment.

use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use pay_core::accounts::{FileAccountsStore, load_or_create_ephemeral_for_network};
use pay_core::test_rpc::install_blockhash_rpc;
use serde_json::{Value, json};

const DEVNET: &str = "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1";
const MAINNET: &str = "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp";
const USDC_DEVNET: &str = "4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU";
const PAY_TO: &str = "6cvgmdrsVxyiuPzqMCSBnS7fAmA5Mk2VG4BcfVhC8jdC";
const FEE_PAYER: &str = "2mzxbHhg2Avc1LayYztHnEuwjedXMqLNsBJK3M6DNnCr";
const TOKEN_PROGRAM: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
const BLOCKHASH: &str = "9sHcv6xwn9YkB8nxTUGKDwPwNnmqVp5oAXxU8Fdkm4J6";

/// An x402 payment offer: scheme and amount.
type Offer = Option<(&'static str, &'static str)>;

/// What the shop's 402 offers beside sign-in, first and after a sign-in that
/// did not grant access.
#[derive(Clone, Copy)]
struct Shop {
    payment: Offer,
    payment_after_sign_in: Offer,
    sign_in_chain: &'static str,
    wallet_has_credits: bool,
}

/// A shop that offers `payment` until it is paid.
fn shop(payment: Offer) -> Shop {
    Shop {
        payment,
        payment_after_sign_in: payment,
        sign_in_chain: DEVNET,
        wallet_has_credits: false,
    }
}

/// Serves the shop, runs `pay <args> <shop url>`, and returns its output with
/// what each request carried: "nothing", "sign-in" or "<scheme> <amount>".
async fn shop_at(shop: Shop, args: &[&str]) -> (Output, Vec<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let seen = Arc::new(Mutex::new(Vec::new()));

    let requests = seen.clone();
    let first = payment_required(&host, shop.sign_in_chain, shop.payment);
    let after_sign_in = payment_required(&host, shop.sign_in_chain, shop.payment_after_sign_in);
    let app = Router::new().fallback(move |headers: HeaderMap| {
        let carried = carried(&headers);
        requests.lock().unwrap().push(carried.clone());
        let granted = match carried.as_str() {
            "nothing" => false,
            "sign-in" => shop.wallet_has_credits,
            _ => true,
        };
        let offer = if carried == "sign-in" {
            after_sign_in.clone()
        } else {
            first.clone()
        };
        async move {
            if granted {
                "the paid page".into_response()
            } else {
                (StatusCode::PAYMENT_REQUIRED, [("PAYMENT-REQUIRED", offer)]).into_response()
            }
        }
    });
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut args: Vec<String> = args.iter().map(ToString::to_string).collect();
    args.push(format!("http://{host}/page"));
    let output = tokio::task::spawn_blocking(move || {
        let home = tempfile::tempdir().unwrap();
        let accounts = FileAccountsStore::at(home.path().join(".config/pay/accounts.yml"));
        load_or_create_ephemeral_for_network("devnet", &accounts).unwrap();
        Command::new(env!("CARGO_BIN_EXE_pay"))
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("PAY_RPC_URL", install_blockhash_rpc())
            .current_dir(home.path())
            .args(args)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    server.abort();
    let seen = seen.lock().unwrap().clone();
    (output, seen)
}

fn payment_required(host: &str, sign_in_chain: &str, payment: Offer) -> String {
    let accepts: Vec<Value> = payment
        .into_iter()
        .map(|(scheme, amount)| {
            json!({
                "scheme": scheme,
                "network": DEVNET,
                "amount": amount,
                "asset": USDC_DEVNET,
                "payTo": PAY_TO,
                "maxTimeoutSeconds": 300,
                "extra": {
                    "feePayer": FEE_PAYER,
                    "receiverAuthorizer": FEE_PAYER,
                    "decimals": 6,
                    "tokenProgram": TOKEN_PROGRAM,
                    "recentBlockhash": BLOCKHASH,
                    "recentSlot": "1",
                    "withdrawDelay": 900,
                }
            })
        })
        .collect();
    let body = json!({
        "x402Version": 2,
        "resource": { "url": format!("http://{host}/page") },
        "accepts": accepts,
        "extensions": { "sign-in-with-x": {
            "info": {
                "domain": host,
                "uri": format!("http://{host}"),
                "version": "1",
                "nonce": "nonce12345",
                "issuedAt": chrono::Utc::now().to_rfc3339(),
            },
            "supportedChains": [{ "chainId": sign_in_chain, "type": "ed25519", "signatureScheme": "siws" }]
        }}
    });
    STANDARD.encode(body.to_string())
}

fn carried(headers: &HeaderMap) -> String {
    if let Some(payment) = headers.get("PAYMENT-SIGNATURE") {
        let payment: Value = serde_json::from_slice(&STANDARD.decode(payment).unwrap()).unwrap();
        let accepted = &payment["accepted"];
        return format!(
            "{} {}",
            accepted["scheme"].as_str().unwrap(),
            accepted["amount"].as_str().unwrap()
        );
    }
    if headers.contains_key("SIGN-IN-WITH-X") {
        return "sign-in".to_string();
    }
    "nothing".to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn pays_when_sign_in_does_not_grant_access() {
    for (scheme, paid) in [("exact", "exact 10000"), ("upto", "upto 10000")] {
        for tool in [&["curl", "-s"][..], &["fetch"][..]] {
            let (output, seen) = shop_at(shop(Some((scheme, "10000"))), tool).await;
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{scheme} {tool:?}: {stderr}");
            assert_eq!(output.stdout, b"the paid page", "{scheme} {tool:?}");
            assert_eq!(seen, ["nothing", "sign-in", paid], "{scheme} {tool:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pays_the_offer_that_answers_the_sign_in() {
    for first in [None, Some(("exact", "10000"))] {
        let shop = Shop {
            payment_after_sign_in: Some(("exact", "20000")),
            ..shop(first)
        };
        let (output, seen) = shop_at(shop, &["curl", "-s"]).await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.stdout, b"the paid page", "{first:?}: {stderr}");
        assert_eq!(seen, ["nothing", "sign-in", "exact 20000"], "{first:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pays_when_the_wallet_cannot_sign_in() {
    // The wallet has a devnet account only.
    let shop = Shop {
        sign_in_chain: MAINNET,
        ..shop(Some(("exact", "10000")))
    };
    let (output, seen) = shop_at(shop, &["curl", "-s"]).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.stdout, b"the paid page", "{stderr}");
    assert_eq!(seen, ["nothing", "exact 10000"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn keeps_the_payment_cap_when_sign_in_does_not_grant_access() {
    let shop = Shop {
        payment_after_sign_in: Some(("exact", "10000")),
        ..shop(Some(("exact", "1000")))
    };
    let (output, seen) = shop_at(shop, &["--yolo-upto", "0.005", "curl", "-s"]).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(
        stderr.contains("above the automatic payment cap"),
        "{stderr}"
    );
    assert_eq!(seen, ["nothing", "sign-in"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn does_not_pay_when_sign_in_grants_access() {
    let shop = Shop {
        wallet_has_credits: true,
        ..shop(Some(("exact", "10000")))
    };
    let (output, seen) = shop_at(shop, &["curl", "-s"]).await;
    assert_eq!(output.stdout, b"the paid page");
    assert_eq!(seen, ["nothing", "sign-in"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn says_that_nothing_was_paid_when_only_sign_in_is_offered() {
    let (output, seen) = shop_at(shop(None), &["curl", "-s"]).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("402 again after sign-in"), "{stderr}");
    assert!(!stderr.contains("after payment"), "{stderr}");
    assert_eq!(seen, ["nothing", "sign-in"]);
}
