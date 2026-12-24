//! What the stream tests share: offers, an approved wallet, and a local HTTP
//! server that answers from a closure.

use std::sync::{Arc, Mutex};

use ed25519_dalek::SigningKey;
use pay_kit::x402::protocol::stream::PaymentRequiredFrame;
use pay_kit::x402::solana_keychain::MemorySigner;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};

use super::*;
use crate::signer::ResolvedSigner;

pub(super) const USDC_DEVNET: &str = "4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU";
pub(super) const SELLER: &str = "CXhrFZJLKqjzmP3sjYLcF4dTeXWKCy9e2SXXZ2Yo6MPY";
pub(super) const NETWORK: &str = "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1";
pub(super) const ID: &str = "ms_9f3c7e2a81b44d0e9c6f1a2b3c4d5e6f";
/// Nothing listens here: a test that reads the chain without meaning to fails.
pub(super) const NO_RPC: &str = "http://127.0.0.1:1";

pub(super) fn entry(scheme: &str, amount: &str, stream: Value) -> Value {
    json!({
        "scheme": scheme,
        "network": NETWORK,
        "amount": amount,
        "asset": USDC_DEVNET,
        "payTo": SELLER,
        "maxTimeoutSeconds": 300,
        "extra": {
            "feePayer": SELLER,
            "receiverAuthorizer": SELLER,
            "withdrawDelay": 3600,
            "tokenProgram": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
            "recentBlockhash": "4vJ9JU1bJJE96FWSJKvHsmmFADCg4gpZQff4P3bkLKi",
            "recentSlot": 341_000_000,
            "stream": stream,
        },
    })
}

pub(super) fn frame(accepts: Vec<Value>) -> PaymentRequiredFrame {
    serde_json::from_value(json!({"x402Version": 2, "accepts": accepts})).unwrap()
}

/// A stream of unknown length.
pub(super) fn open() -> Value {
    json!({"chunk": 1, "unit": "second", "unitsPerChunk": 2, "refillAt": 1})
}

/// A stream of ten chunks that can be replayed.
pub(super) fn song() -> Value {
    json!({
        "chunk": 1, "unit": "second", "unitsPerChunk": 2, "maxChunks": 10,
        "replay": {"windowSeconds": 300},
    })
}

/// The offer of `stream` at 1000 a chunk.
pub(super) fn stream_offer(url: &str, stream: Value) -> StreamOpenOffer {
    let frame = frame(vec![entry("batch-settlement", "1000", stream)]);
    StreamOpenOffer::from_frame(url, frame).unwrap()
}

/// `frame` as the value of a `PAYMENT-REQUIRED` header.
pub(super) fn encoded(frame: &PaymentRequiredFrame) -> String {
    base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(frame).unwrap())
}

/// The wallet of `seed`, approved for `offer` with a budget of ten chunks.
pub(super) fn approved_by(
    seed: u8,
    offer: StreamOpenOffer,
    rpc_url: &str,
    streams: PaidStreams,
) -> ApprovedStream {
    let key = SigningKey::from_bytes(&[seed; 32]);
    let memory = MemorySigner::from_bytes(&key.to_keypair_bytes()).unwrap();
    let approval = StreamEscrowApproval {
        signer: Arc::new(ResolvedSigner::local(&crate::backend::Ephemeral, memory)),
        ephemeral_notice: None,
        rpc_url: rpc_url.into(),
        auto_fund_surfpool: true,
    };
    let budget = StreamBudget::new(10_000).unwrap();
    ApprovedStream::approved(offer, budget, approval, streams).unwrap()
}

/// What a test server was asked.
#[derive(Debug, Clone)]
pub(super) struct Asked {
    pub(super) method: String,
    /// Header lines, names in lowercase.
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: String,
}

impl Asked {
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        let found = self.headers.iter().find(|(key, _)| *key == name);
        found.map(|(_, value)| value.as_str())
    }
}

/// A response: its status line, headers and body.
pub(super) struct Reply(pub(super) String);

impl Reply {
    pub(super) fn status(status: &str) -> Self {
        Self(format!("HTTP/1.1 {status}\r\nconnection: close\r\n\r\n"))
    }

    pub(super) fn challenge(frame: &PaymentRequiredFrame) -> Self {
        let status = "402 Payment Required\r\nPAYMENT-REQUIRED: ".to_string();
        Self::status(&(status + &encoded(frame)))
    }

    pub(super) fn events(body: &str) -> Self {
        let head = Self::status("200 OK\r\ncontent-type: text/event-stream").0;
        Self(head + body)
    }

    pub(super) fn json(body: &Value) -> Self {
        let head = Self::status("200 OK\r\ncontent-type: application/json").0;
        Self(head + &body.to_string())
    }
}

/// An HTTP server that answers each request with `answer`.
pub(super) struct Server {
    pub(super) url: String,
    asked: Arc<Mutex<Vec<Asked>>>,
}

impl Server {
    pub(super) async fn start(answer: impl Fn(&Asked) -> Reply + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/song", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                serve(socket, &answer, &seen).await;
            }
        });
        Self { url, asked }
    }

    pub(super) fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }
}

/// One request per connection.
async fn serve(socket: TcpStream, answer: &impl Fn(&Asked) -> Reply, seen: &Mutex<Vec<Asked>>) {
    let mut socket = BufReader::new(socket);
    let mut line = String::new();
    // A client may connect ahead of time and never ask.
    if socket.read_line(&mut line).await.unwrap_or(0) == 0 {
        return;
    }
    let method = line.split(' ').next().unwrap().to_string();
    let mut headers = Vec::new();
    loop {
        line.clear();
        socket.read_line(&mut line).await.unwrap();
        let Some((name, value)) = line.trim_end().split_once(": ") else {
            break;
        };
        headers.push((name.to_ascii_lowercase(), value.to_string()));
    }
    let mut asked = Asked {
        method,
        headers,
        body: String::new(),
    };
    let length = asked.header("content-length").map(|n| n.parse().unwrap());
    let mut body = vec![0; length.unwrap_or(0)];
    socket.read_exact(&mut body).await.unwrap();
    asked.body = String::from_utf8(body).unwrap();
    let Reply(reply) = answer(&asked);
    seen.lock().unwrap().push(asked);
    // The client may have what it wanted and be gone.
    let _closed = socket.write_all(reply.as_bytes()).await;
    let _closed = socket.shutdown().await;
}
