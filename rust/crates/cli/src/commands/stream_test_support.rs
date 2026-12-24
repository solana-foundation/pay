//! A metered stream server without a chain, for tests: pay-kit's real
//! [`MeteredStream`] controller and refill handler over a fake chunk scheme
//! that accepts every payment, plus a fake payer for pay-kit's client.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::MethodRouter;
use base64::Engine as _;
use futures_util::future::BoxFuture;
use pay_kit::x402::client::stream::StreamPayer;
use pay_kit::x402::protocol::stream::{
    OfferedRequirements, PAYMENT_STREAM_HEADER, PAYMENT_STREAM_RESUME_HEADER, PaymentFlow,
    PaymentRequiredFrame, PaymentResponseFrame, ReplayGrant, ResumeTarget, StreamOffer,
};
use pay_kit::x402::server::stream::{
    ChunkRejection, ChunkScheme, ChunkSettlement, InMemoryStreamRegistry, MeteredStream,
    PaymentInspection, RefillRequest, ReplayLedger, StreamConfig, StreamOpen, StreamRegistry,
    StreamReopen, VerifiedChunk, handle_refill,
};
use pay_kit::x402::{
    Error, PAYMENT_REQUIRED_HEADER, PAYMENT_SIGNATURE_HEADER, SIGN_IN_WITH_X_HEADER,
};
use serde_json::json;

/// Price of one chunk, in atomic units.
pub(crate) const PRICE: &str = "1000";
const PAYER: &str = "payer";
const NETWORK: &str = "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1";

fn requirements() -> OfferedRequirements {
    serde_json::from_value(json!({
        "scheme": "batch-settlement", "network": NETWORK, "amount": PRICE,
        "asset": "mint", "payTo": "receiver", "maxTimeoutSeconds": 300, "extra": {},
    }))
    .unwrap()
}

/// Accepts every payment; each grant is its chunk number.
pub(crate) struct FakeScheme;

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
            extensions: None,
        })
    }

    async fn verify(&self, header: &str) -> Result<VerifiedChunk<u64>, ChunkRejection> {
        let inspection = self.inspect(header).map_err(ChunkRejection::Final)?;
        let chunk = StreamOffer::from_extra(&inspection.accepted.extra)
            .ok()
            .flatten()
            .map_or(1, |offer| offer.chunk());
        let value: serde_json::Value = serde_json::from_str(header).expect("just inspected");
        Ok(VerifiedChunk {
            grant: chunk,
            payer: value["payer"].as_str().unwrap_or(PAYER).into(),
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
pub(crate) struct FakePayer;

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

/// Pays like [`FakePayer`], as a wallet of its own, and keeps the last receipt.
pub(crate) struct WalletPayer {
    pub(crate) address: String,
    pub(crate) granted: Option<ReplayGrant>,
}

#[async_trait]
impl StreamPayer for WalletPayer {
    async fn pay_open(
        &mut self,
        offer: &PaymentRequiredFrame,
    ) -> Result<(String, OfferedRequirements), Error> {
        let accepted = offer.accepts[0].clone();
        Ok((self.pay_refill(1, offer).await?, accepted))
    }

    async fn pay_refill(
        &mut self,
        _chunk: u64,
        offer: &PaymentRequiredFrame,
    ) -> Result<String, Error> {
        Ok(json!({"accepted": offer.accepts[0], "payer": self.address}).to_string())
    }

    fn apply_receipt(&mut self, receipt: &PaymentResponseFrame) -> Result<(), Error> {
        self.granted = receipt.replay.clone();
        Ok(())
    }

    fn abandon(&mut self, _chunk: u64) {}
}

/// What a stream route runs once chunk 1 is paid.
pub(crate) type Producer =
    Arc<dyn Fn(MeteredStream<FakeScheme>) -> BoxFuture<'static, ()> + Send + Sync>;

/// A route that opens metered streams and takes their refills, with the
/// same dispatch as pay-kit's `paid_batch_stream`, over [`FakeScheme`].
pub(crate) fn fake_stream_route(config: StreamConfig, producer: Producer) -> MethodRouter {
    let replay = config
        .replay()
        .map(|window| ReplayLedger::new(window, config.units_per_chunk()));
    let route = Arc::new(FakeRoute {
        scheme: Arc::new(FakeScheme),
        replay,
        registry: Arc::new(InMemoryStreamRegistry::new()),
        config,
        producer,
    });
    axum::routing::any(serve).with_state(route)
}

struct FakeRoute {
    scheme: Arc<FakeScheme>,
    registry: Arc<dyn StreamRegistry<u64>>,
    config: StreamConfig,
    /// What was paid, when the config lets it be played again.
    replay: Option<Arc<ReplayLedger>>,
    producer: Producer,
}

/// Take up the stream a request names, as its paying wallet.
async fn resume(route: &FakeRoute, target: &str, url: &str, proof: &str) -> Response {
    let ledger = route.replay.as_ref().expect("the route replays");
    let proof = ledger.authenticate(proof, url).unwrap();
    let target = ResumeTarget::parse(target).unwrap();
    let Ok(resumable) = ledger.resume(&target, url, proof) else {
        return StatusCode::CONFLICT.into_response();
    };
    let reopen = StreamReopen {
        scheme: route.scheme.clone(),
        registry: route.registry.clone(),
        config: route.config.clone(),
        resumable,
        from: target.from,
    };
    let (stream, frames) = MeteredStream::resume(reopen).await.unwrap();
    tokio::spawn((route.producer)(stream));
    event_stream(frames)
}

async fn serve(State(route): State<Arc<FakeRoute>>, request: Request) -> Response {
    let payment = request
        .headers()
        .get(PAYMENT_SIGNATURE_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let host = request.headers()[header::HOST].to_str().unwrap();
    let url = format!("http://{host}{}", request.uri().path());
    let Some(payment) = payment else {
        if let Some(target) = request.headers().get(PAYMENT_STREAM_RESUME_HEADER) {
            let proof = request.headers()[SIGN_IN_WITH_X_HEADER].to_str().unwrap();
            return resume(&route, target.to_str().unwrap(), &url, proof).await;
        }
        let open = route.config.open_offer().unwrap();
        let mut frame = route.scheme.offer(&open, None, None).await.unwrap();
        if let Some(ledger) = &route.replay {
            frame.extensions = Some(ledger.challenge(&url, NETWORK).unwrap());
        }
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
            registry: route.registry.clone(),
            scheme: route.scheme.clone(),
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
    let first_chunk = route.scheme.verify(&payment).await.unwrap();
    let accepted = route.scheme.inspect(&payment).unwrap().accepted;
    let (stream, frames) = MeteredStream::open(StreamOpen {
        scheme: route.scheme.clone(),
        registry: route.registry.clone(),
        config: route.config.clone(),
        first_chunk,
        accepted,
        resource: Some(url),
        replay: route.replay.clone(),
    })
    .await
    .unwrap();
    tokio::spawn((route.producer)(stream));
    event_stream(frames)
}

fn event_stream(frames: tokio::sync::mpsc::Receiver<String>) -> Response {
    let mut response = Response::new(Body::from_stream(Frames(frames)));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    response
}

struct Frames(tokio::sync::mpsc::Receiver<String>);

impl futures_util::Stream for Frames {
    type Item = Result<String, std::convert::Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx).map(|frame| frame.map(Ok))
    }
}

/// Serve `app` on an ephemeral loopback port; returns its base URL.
pub(crate) async fn serve_app(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("http://{addr}")
}
