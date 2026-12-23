//! Stream proxy tests, end to end against an in-process pay-kit metered
//! stream server: pay-kit's real [`MeteredStream`] controller and refill
//! handler, with a fake chunk scheme and payer so no chain is needed.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use futures_util::FutureExt as _;
use pay_kit::x402::client::stream::{StreamLimits, StreamPayer};
use pay_kit::x402::protocol::stream::{
    EndReason, OfferedRequirements, PAYMENT_STREAM_HEADER, PaymentFlow, PaymentRequiredFrame,
    PaymentResponseFrame, StreamOffer,
};
use pay_kit::x402::server::stream::{
    ChunkRejection, ChunkScheme, ChunkSettlement, InMemoryStreamRegistry, MeteredStream,
    PaymentInspection, RefillRequest, SendStatus, StreamConfig, StreamOpen, StreamRegistry,
    VerifiedChunk, handle_refill,
};
use pay_kit::x402::{Error, PAYMENT_REQUIRED_HEADER, PAYMENT_SIGNATURE_HEADER};
use serde_json::json;

use super::*;

const PRICE: &str = "1000";
const PAYER: &str = "payer";
/// Bytes per metered unit (one "second") the test server sends.
const UNIT_BYTES: usize = 3_000;
const UNITS_PER_CHUNK: u64 = 2;
const TIMEOUT: Duration = Duration::from_secs(20);

/// A fake MP3: an ID3 tag, then filler, `units` seconds long.
fn song(units: usize) -> Vec<u8> {
    let mut bytes = b"ID3\x04\x00\x00\x00\x00\x00\x00".to_vec();
    bytes.extend((0..units * UNIT_BYTES - bytes.len()).map(|i| (i % 251) as u8));
    bytes
}

fn requirements() -> OfferedRequirements {
    serde_json::from_value(json!({
        "scheme": "batch-settlement", "network": "solana:devnet", "amount": PRICE,
        "asset": "mint", "payTo": "receiver", "maxTimeoutSeconds": 300, "extra": {},
    }))
    .unwrap()
}

/// Accepts every payment; each grant is its chunk number.
struct FakeScheme;

#[async_trait]
impl ChunkScheme for FakeScheme {
    type Grant = u64;

    fn payment_flow(&self) -> PaymentFlow {
        PaymentFlow::Authorization
    }

    fn inspect(&self, header: &str) -> Result<PaymentInspection, Error> {
        let value: serde_json::Value =
            serde_json::from_str(header).map_err(|e| Error::Other(e.to_string()))?;
        Ok(PaymentInspection {
            accepted: serde_json::from_value(value["accepted"].clone())
                .map_err(|e| Error::Other(e.to_string()))?,
            claimed_payer: None,
        })
    }

    async fn offer(
        &self,
        stream: &StreamOffer,
        _resource: Option<&str>,
        failure: Option<(&str, &Error)>,
    ) -> Result<PaymentRequiredFrame, Error> {
        let mut accepted = requirements();
        stream.write_to_extra(&mut accepted.extra)?;
        Ok(PaymentRequiredFrame {
            x402_version: 2,
            resource: None,
            accepts: vec![accepted],
            error: failure.map(|(_, error)| error.to_string()),
        })
    }

    async fn verify(&self, header: &str) -> Result<VerifiedChunk<u64>, ChunkRejection> {
        let inspection = self.inspect(header).map_err(ChunkRejection::Final)?;
        let chunk = StreamOffer::from_extra(&inspection.accepted.extra)
            .ok()
            .flatten()
            .map_or(1, |offer| offer.chunk());
        Ok(VerifiedChunk {
            grant: chunk,
            payer: PAYER.into(),
        })
    }

    async fn settle(&self, grant: u64) -> ChunkSettlement {
        ChunkSettlement::Settled {
            response: json!({"success": true, "chunk": grant}),
            charged: PRICE.parse().unwrap(),
        }
    }

    async fn cancel(&self, _grant: u64) {}
}

/// Pays with a header naming the first offered entry.
struct FakePayer;

#[async_trait]
impl StreamPayer for FakePayer {
    async fn pay_open(
        &mut self,
        offer: &PaymentRequiredFrame,
    ) -> Result<(String, OfferedRequirements), Error> {
        let accepted = offer.accepts[0].clone();
        Ok((json!({"accepted": accepted}).to_string(), accepted))
    }

    async fn pay_refill(
        &mut self,
        _chunk: u64,
        offer: &PaymentRequiredFrame,
    ) -> Result<String, Error> {
        Ok(json!({"accepted": offer.accepts[0]}).to_string())
    }

    fn apply_receipt(&mut self, _receipt: &PaymentResponseFrame) -> Result<(), Error> {
        Ok(())
    }

    fn abandon(&mut self, _chunk: u64) {}
}

/// The server half: the same open/refill dispatch as pay-kit's
/// `paid_batch_stream`, over [`FakeScheme`].
struct SongServer {
    scheme: Arc<FakeScheme>,
    registry: Arc<dyn StreamRegistry<u64>>,
    config: StreamConfig,
    song: Arc<Vec<u8>>,
}

async fn serve_song(State(server): State<Arc<SongServer>>, request: Request) -> Response {
    let payment = request
        .headers()
        .get(PAYMENT_SIGNATURE_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let Some(payment) = payment else {
        let open = server.config.open_offer().unwrap();
        let frame = server.scheme.offer(&open, None, None).await.unwrap();
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&frame).unwrap());
        let mut response = StatusCode::PAYMENT_REQUIRED.into_response();
        response.headers_mut().insert(
            PAYMENT_REQUIRED_HEADER,
            HeaderValue::from_str(&encoded).unwrap(),
        );
        return response;
    };
    if request.method() == Method::POST {
        let refill = RefillRequest {
            registry: server.registry.clone(),
            scheme: server.scheme.clone(),
            payment_header: payment,
        };
        let outcome = handle_refill(refill)
            .await
            .expect("refills name an open stream");
        return StatusCode::from_u16(outcome.http_status())
            .unwrap()
            .into_response();
    }
    assert!(request.headers().contains_key(PAYMENT_STREAM_HEADER));
    let first_chunk = server.scheme.verify(&payment).await.unwrap();
    let accepted = server.scheme.inspect(&payment).unwrap().accepted;
    let (stream, frames) = MeteredStream::open(StreamOpen {
        scheme: server.scheme.clone(),
        registry: server.registry.clone(),
        config: server.config.clone(),
        first_chunk,
        accepted,
        resource: None,
    })
    .await
    .unwrap();
    tokio::spawn(produce(server.song.clone(), stream));
    let mut response = Response::new(Body::from_stream(Frames(frames)));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    response
}

async fn produce(song: Arc<Vec<u8>>, mut stream: MeteredStream<FakeScheme>) {
    for second in song.chunks(UNIT_BYTES) {
        match stream.send_bytes(second, 1).await {
            Ok(SendStatus::Delivered) => {}
            Ok(SendStatus::Ended(_)) | Err(_) => return,
        }
    }
    stream.end().await;
}

struct Frames(tokio::sync::mpsc::Receiver<String>);

impl futures_util::Stream for Frames {
    type Item = Result<String, std::convert::Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx).map(|frame| frame.map(Ok))
    }
}

/// Serve a `units`-second song; returns its URL and bytes.
async fn song_server(units: usize) -> (String, Vec<u8>) {
    let song = song(units);
    let server = Arc::new(SongServer {
        scheme: Arc::new(FakeScheme),
        registry: Arc::new(InMemoryStreamRegistry::new()),
        config: StreamConfig::new(Some("second".into()), UNITS_PER_CHUNK, None, Some(1)).unwrap(),
        song: Arc::new(song.clone()),
    });
    let app = axum::Router::new()
        .route("/song", axum::routing::any(serve_song))
        .with_state(server);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    (format!("http://{addr}/song"), song)
}

fn fake_job(url: String, limits: StreamLimits) -> StreamJob {
    Box::new(move |mut writer| {
        async move {
            let mut payer = FakePayer;
            pay_core::client::stream::run_stream(&url, &mut payer, limits, &mut writer).await
        }
        .boxed()
    })
}

fn generous() -> StreamLimits {
    StreamLimits {
        max_chunks: Some(100),
        max_total: Some(1_000_000),
    }
}

#[test]
fn tokens_are_random_and_compared_exactly() {
    let token = ProxyToken::generate();
    let other = ProxyToken::generate();
    assert_ne!(token.as_str(), other.as_str());
    assert_eq!(token.as_str().len(), TOKEN_BYTES * 2);
    assert!(token.as_str().bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(token.matches(token.as_str()));
    assert!(!token.matches(other.as_str()));
    assert!(!token.matches(&token.as_str()[1..]));
    assert!(!token.matches(""));
    let mut flipped = token.as_str().to_string();
    let last = if flipped.ends_with('0') { "1" } else { "0" };
    flipped.replace_range(flipped.len() - 1.., last);
    assert!(!token.matches(&flipped));
}

#[test]
fn media_types_are_sniffed_from_the_first_bytes() {
    assert_eq!(MediaType::sniff(b"ID3\x04rest"), MediaType::Mpeg);
    assert_eq!(MediaType::sniff(&[0xFF, 0xFB, 0x90, 0x00]), MediaType::Mpeg);
    assert_eq!(MediaType::sniff(b"OggS\x00"), MediaType::Ogg);
    assert_eq!(MediaType::sniff(b"fLaC"), MediaType::Flac);
    assert_eq!(
        MediaType::sniff(b"RIFF\x00\x00\x00\x00WAVEfmt "),
        MediaType::Wav
    );
    assert_eq!(
        MediaType::sniff(b"\x00\x00\x00\x20ftypisom"),
        MediaType::Mp4
    );
    assert_eq!(
        MediaType::sniff(&[0x1A, 0x45, 0xDF, 0xA3]),
        MediaType::Matroska
    );
    assert_eq!(MediaType::sniff(b"hello"), MediaType::Unknown);
    assert_eq!(MediaType::sniff(b""), MediaType::Unknown);
    assert_eq!(MediaType::Mpeg.content_type(), "audio/mpeg");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_proxy_serves_one_stream_behind_its_token() {
    let (url, song) = song_server(5).await;
    let proxy = StreamProxy::start(fake_job(url, generous())).unwrap();
    let local = reqwest::Url::parse(&proxy.url).unwrap();
    assert_eq!(local.host_str(), Some("127.0.0.1"));
    let http = reqwest::Client::builder().no_proxy().build().unwrap();

    let mut wrong = local.clone();
    wrong.set_path("/not-the-token");
    assert_eq!(
        http.get(wrong).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    let mut bare = local.clone();
    bare.set_path("/");
    assert_eq!(
        http.get(bare).send().await.unwrap().status(),
        StatusCode::NOT_FOUND
    );

    let head = http.head(local.clone()).send().await.unwrap();
    assert_eq!(
        head.status(),
        StatusCode::OK,
        "HEAD never starts the stream"
    );
    let posted = http.post(local.clone()).body("x").send().await.unwrap();
    assert_eq!(posted.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let response = http.get(local.clone()).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "audio/mpeg");
    let body = tokio::time::timeout(TIMEOUT, response.bytes())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(body.as_ref(), song.as_slice());

    let again = http.get(local).send().await.unwrap();
    assert_eq!(
        again.status(),
        StatusCode::CONFLICT,
        "a replay would pay twice"
    );
    match proxy.wait(TIMEOUT) {
        Some(StreamOutcome::Ended(summary)) => {
            assert_eq!(summary.end.unwrap().reason, EndReason::Complete);
        }
        other => panic!("expected a completed stream, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_the_proxy_ends_a_running_stream() {
    let (url, _song) = song_server(400).await;
    let proxy = StreamProxy::start(fake_job(url, generous())).unwrap();
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let mut response = http.get(&proxy.url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let first = response.chunk().await.unwrap();
    assert!(first.is_some_and(|bytes| !bytes.is_empty()));
    let outcome = tokio::task::spawn_blocking(move || proxy.stop())
        .await
        .unwrap();
    assert!(
        matches!(
            outcome,
            Some(StreamOutcome::Stopped) | Some(StreamOutcome::Failed(_))
        ),
        "{outcome:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stopping_an_unrequested_proxy_returns_at_once_and_retires_the_stream() {
    let (url, _song) = song_server(5).await;
    let proxy = StreamProxy::start(fake_job(url, generous())).unwrap();
    let local = proxy.url.clone();
    let started = std::time::Instant::now();
    let outcome = tokio::task::spawn_blocking(move || proxy.stop())
        .await
        .unwrap();
    assert!(outcome.is_none(), "{outcome:?}");
    assert!(
        started.elapsed() < STOP_GRACE,
        "no wait for a stream that never ran"
    );
    let http = reqwest::Client::builder().no_proxy().build().unwrap();
    let late = http.get(local).send().await.unwrap();
    assert_eq!(
        late.status(),
        StatusCode::CONFLICT,
        "a stopped proxy never pays"
    );
}
