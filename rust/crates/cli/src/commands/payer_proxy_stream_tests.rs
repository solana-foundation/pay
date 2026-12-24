//! Stream proxy tests, end to end against an in-process pay-kit metered
//! stream server (see [`crate::commands::stream_test_support`]).

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::http::{StatusCode, header};
use futures_util::FutureExt as _;
use pay_kit::x402::client::stream::{StreamLimits, StreamPayer};
use pay_kit::x402::protocol::stream::{
    EndReason, OfferedRequirements, PaymentRequiredFrame, PaymentResponseFrame,
};
use pay_kit::x402::server::stream::{MeteredStream, SendStatus, StreamConfig};
use tokio::io::AsyncWrite;

use super::*;
use crate::commands::stream_test_support::{FakePayer, FakeScheme, fake_stream_route, serve_app};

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

async fn produce(song: Arc<Vec<u8>>, mut stream: MeteredStream<FakeScheme>) {
    for second in song.chunks(UNIT_BYTES) {
        match stream.send_bytes(second, 1).await {
            Ok(SendStatus::Delivered) => {}
            Ok(SendStatus::Ended(_)) | Err(_) => return,
        }
    }
    stream.end().await;
}

/// Serve a `units`-second song; returns its URL and bytes.
async fn song_server(units: usize) -> (String, Vec<u8>) {
    let song = Arc::new(song(units));
    let config = StreamConfig::new(Some("second".into()), UNITS_PER_CHUNK, None, Some(1)).unwrap();
    let producer = {
        let song = song.clone();
        Arc::new(move |stream| produce(song.clone(), stream).boxed())
    };
    let app = axum::Router::new().route("/song", fake_stream_route(config, producer));
    let base = serve_app(app).await;
    (format!("{base}/song"), song.as_ref().clone())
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

#[tokio::test(flavor = "multi_thread")]
async fn fetch_stream_writes_every_paid_byte_in_order() {
    let (url, song) = song_server(7).await;
    let mut output = Vec::new();
    let summary = tokio::time::timeout(TIMEOUT, stream_to(fake_job(url, generous()), &mut output))
        .await
        .expect("the stream finishes")
        .expect("the stream succeeds");
    assert_eq!(output, song);
    let end = summary.end.clone().expect("the server ended the stream");
    assert_eq!(end.reason, EndReason::Complete);
    // Seven seconds at two per chunk: four chunks, one paid on open.
    assert_eq!(end.chunks_purchased, 4);
    assert_eq!(end.total_charged, "4000");
    // A chunk prefetched at refillAt in the last chunk is paid, then
    // cancelled at zero charge when the song ends first.
    assert!((4..=5).contains(&summary.payments_sent), "{summary:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_budget_stops_the_stream_before_the_next_chunk() {
    let (url, song) = song_server(7).await;
    let limits = StreamLimits {
        max_chunks: Some(100),
        max_total: Some(2_000),
    };
    let mut output = Vec::new();
    let result = tokio::time::timeout(TIMEOUT, stream_to(fake_job(url, limits), &mut output))
        .await
        .expect("the stream stops");
    let error = result
        .expect_err("the third chunk is over budget")
        .to_string();
    assert!(error.contains("reached its budget"), "{error}");
    assert!(output.len() <= 2 * UNITS_PER_CHUNK as usize * UNIT_BYTES);
    assert_eq!(output, song[..output.len()], "a prefix, never other bytes");
}

/// Counts flushes, to show every piece reaches the pipe immediately.
#[derive(Default)]
struct FlushCounter {
    written: Vec<u8>,
    flushes: usize,
}

impl AsyncWrite for FlushCounter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        self.written.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.flushes += 1;
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn pump_flushes_every_piece() {
    let (mut writer, reader) = tokio::io::duplex(64);
    let mut output = FlushCounter::default();
    let pumping = pump(reader, &mut output);
    let writing = async move {
        for piece in [b"abc".as_slice(), b"def", b"ghi"] {
            writer.write_all(piece).await.unwrap();
            tokio::task::yield_now().await;
        }
    };
    let (copied, ()) = tokio::join!(pumping, writing);
    assert_eq!(copied.unwrap(), 9);
    assert_eq!(output.written, b"abcdefghi");
    assert!(
        output.flushes >= 2,
        "flushed per piece, not once at the end"
    );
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

#[tokio::test(flavor = "multi_thread")]
async fn a_closed_output_is_an_io_error_not_a_payment_failure() {
    let (url, _song) = song_server(400).await;
    let (output, reader) = tokio::io::duplex(1024);
    drop(reader);
    let result = tokio::time::timeout(TIMEOUT, stream_to(fake_job(url, generous()), output))
        .await
        .expect("the stream stops");
    assert!(
        matches!(&result, Err(pay_core::Error::Io(error)) if error.kind() == std::io::ErrorKind::BrokenPipe),
        "{result:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_opened_before_playing_loses_no_bytes() {
    let (url, song) = song_server(7).await;
    let job = tokio::time::timeout(TIMEOUT, open_before_playing(fake_job(url, generous())))
        .await
        .expect("the stream opens")
        .expect("the stream is paid");
    let mut output = Vec::new();
    let summary = tokio::time::timeout(TIMEOUT, stream_to(job, &mut output))
        .await
        .expect("the stream finishes")
        .expect("the stream succeeds");
    assert_eq!(output, song);
    assert_eq!(summary.end.unwrap().reason, EndReason::Complete);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_cannot_open_reports_its_own_error() {
    let job: StreamJob = Box::new(|_writer| {
        async { Err(pay_core::Error::Mpp("the open was refused".into())) }.boxed()
    });
    let Err(error) = open_before_playing(job).await else {
        panic!("nothing to play");
    };
    assert!(
        error.to_string().contains("the open was refused"),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reader_that_leaves_an_opened_stream_ends_it() {
    let (url, _) = song_server(400).await;
    let job = open_before_playing(fake_job(url, generous()))
        .await
        .unwrap();
    let (writer, reader) = tokio::io::duplex(1024);
    drop(reader);
    let ended = tokio::time::timeout(TIMEOUT, job(writer)).await;
    assert!(matches!(
        ended.expect("ends promptly"),
        Err(pay_core::Error::Io(_))
    ));
}

/// Counts what [`FakePayer`] pays for.
struct CountingPayer(Arc<std::sync::atomic::AtomicU64>);

#[async_trait::async_trait]
impl StreamPayer for CountingPayer {
    async fn pay_open(
        &mut self,
        offer: &PaymentRequiredFrame,
    ) -> Result<(String, OfferedRequirements), pay_kit::x402::Error> {
        self.0.fetch_add(1, Ordering::SeqCst);
        FakePayer.pay_open(offer).await
    }

    async fn pay_refill(
        &mut self,
        chunk: u64,
        offer: &PaymentRequiredFrame,
    ) -> Result<String, pay_kit::x402::Error> {
        self.0.fetch_add(1, Ordering::SeqCst);
        FakePayer.pay_refill(chunk, offer).await
    }

    fn apply_receipt(
        &mut self,
        receipt: &PaymentResponseFrame,
    ) -> Result<(), pay_kit::x402::Error> {
        FakePayer.apply_receipt(receipt)
    }

    fn abandon(&mut self, chunk: u64) {
        FakePayer.abandon(chunk);
    }
}

/// A paused player stays open and stops reading. The server here sends as
/// fast as it is paid, so only the buffers on the way bound what is bought
/// meanwhile; playing on then loses nothing.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_paused_player_stops_the_payments_until_it_plays_on() {
    const UNITS: usize = 1_000;
    /// Bytes bought ahead at most: a 64 KB pipe, pay's two, the server's
    /// connection to a client that stopped reading, and slack.
    const AHEAD_BYTES_MAX: u64 = 256 * 1024;
    let (url, song) = song_server(UNITS).await;
    let payments = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut payer = CountingPayer(payments.clone());
    let limits = StreamLimits {
        max_chunks: Some(UNITS as u64),
        max_total: Some(1_000_000_000),
    };
    let job: StreamJob = Box::new(move |mut writer| {
        async move {
            pay_core::client::stream::run_stream(&url, &mut payer, limits, &mut writer).await
        }
        .boxed()
    });
    let directory = tempfile::tempdir().unwrap();
    let (resume, heard) = (
        directory.path().join("resume"),
        directory.path().join("heard"),
    );
    let mut player = tokio::process::Command::new("sh");
    player
        .arg("-c")
        .arg(r#"while [ ! -e "$1" ]; do sleep 0.1; done; cat > "$2""#)
        .arg("player")
        .args([&resume, &heard])
        .kill_on_drop(true);
    let job = open_before_playing(job).await.unwrap();
    let playing = tokio::spawn(play_on_stdin(job, player));

    // Paused: the payments must come to rest, not merely slow down.
    let settled = tokio::time::timeout(TIMEOUT, async {
        let mut seen = 0;
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let now = payments.load(Ordering::SeqCst);
            if now == seen && now > 0 {
                return now;
            }
            seen = now;
        }
    })
    .await
    .expect("payments stop while the player is paused");
    let bought = settled * UNITS_PER_CHUNK * UNIT_BYTES as u64;
    assert!(
        bought <= AHEAD_BYTES_MAX,
        "{bought} bytes bought while paused"
    );

    std::fs::write(&resume, b"").unwrap();
    let (status, outcome) = tokio::time::timeout(TIMEOUT, playing)
        .await
        .expect("the stream resumes")
        .unwrap()
        .unwrap();
    assert!(status.success());
    assert!(matches!(outcome, StreamOutcome::Ended(_)), "{outcome:?}");
    assert_eq!(std::fs::read(&heard).unwrap(), song);
}

/// Quitting the player ends the stream, however much of it is left.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_player_that_quits_ends_the_stream_on_its_input() {
    let (url, _) = song_server(1_000).await;
    let job = open_before_playing(fake_job(url, generous()))
        .await
        .unwrap();
    let mut player = tokio::process::Command::new("sh");
    player.args(["-c", "head -c 1000 >/dev/null; exit 3"]);
    let (status, outcome) = tokio::time::timeout(TIMEOUT, play_on_stdin(job, player))
        .await
        .expect("the stream ends with the player")
        .unwrap();
    assert_eq!(status.code(), Some(3));
    assert!(
        matches!(outcome, StreamOutcome::Closed | StreamOutcome::Stopped),
        "{outcome:?}"
    );
}
