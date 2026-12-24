//! Metered-stream mode of the payer proxy: one paid x402 stream, served as
//! plain bytes to a local media player.
//!
//! A player cannot parse SSE or pay refills, so pay runs the stream itself
//! and hands the player a loopback URL:
//!
//! 1. the URL path is an unguessable [`ProxyToken`]; any other path is 404,
//!    so another local process cannot spend the stream's budget;
//! 2. the first `GET` starts the paid stream and answers with its decoded
//!    bytes under the media type sniffed from them; the proxy serves one
//!    stream, and a second `GET` gets `409` (a replay would pay again);
//! 3. the bytes cross a bounded pipe, so a slow player slows the stream and
//!    a closed player closes it;
//! 4. [`StreamProxy::stop`] ends the stream when the player exits.
//!
//! The kernel's socket buffers hold up to 400 KB for a paused player on
//! macOS, which pay cannot lower and the listener pays for. A player that can
//! read its standard input gets the stream there instead ([`play_on_stdin`]):
//! a pipe holds 64 KB at most.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use futures_util::future::BoxFuture;
use pay_core::client::stream::StreamSummary;
use rand::RngCore as _;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream};

use super::serve_loopback;

/// Random bytes in a proxy token (256 bits, hex encoded in the path).
const TOKEN_BYTES: usize = 32;

/// Bytes in flight in each of pay's pipes. Everything between the server and
/// the player's ear is paid for, and a paused player stops the payments only
/// once every buffer on the way is full, so they are all kept short: this is
/// one second of 128 kbps audio.
const PIPE_BYTES: usize = 16 * 1024;

/// Largest read handed to the reader in one piece. Small because hyper queues
/// up to 16 pieces for a connection that is not being read.
const READ_CHUNK_BYTES: usize = 4 * 1024;

/// Longest the proxy waits for the first decoded bytes. Short of the opening
/// itself, which [`open_before_playing`] has already waited out.
const FIRST_BYTES_TIMEOUT: Duration = Duration::from_secs(90);

/// Longest [`open_before_playing`] waits for the paid open, its deposit to
/// confirm on chain, and the first bytes. The hosted sandbox has taken two
/// minutes; past this the server is not coming.
const OPEN_TIMEOUT: Duration = Duration::from_secs(300);

/// Most bytes one proxied stream may deliver. The budget bounds the spend;
/// this bounds a server that streams far more than it charges for.
const STREAM_BYTES_MAX: u64 = 4 * 1024 * 1024 * 1024;

/// Longest [`StreamProxy::stop`] waits for the stream to report how it ended.
const STOP_GRACE: Duration = Duration::from_secs(5);

/// Runs one paid stream into the pipe it is given.
pub(crate) type StreamJob =
    Box<dyn FnOnce(DuplexStream) -> BoxFuture<'static, pay_core::Result<StreamSummary>> + Send>;

/// How a proxied stream ended.
#[derive(Debug)]
pub(crate) enum StreamOutcome {
    /// The server ended the stream.
    Ended(StreamSummary),
    /// Payment or transport failed.
    Failed(String),
    /// The reader went away first (the player closed the connection).
    Closed,
    /// The proxy was stopped first (the player exited).
    Stopped,
}

impl StreamOutcome {
    /// How a stream that ran to its own end did.
    fn of(result: pay_core::Result<StreamSummary>) -> Self {
        match result {
            Ok(summary) => Self::Ended(summary),
            Err(pay_core::Error::Io(_)) => Self::Closed,
            Err(error) => {
                tracing::warn!(%error, "metered stream failed");
                Self::Failed(error.to_string())
            }
        }
    }
}

/// The secret path segment that guards a proxy. Only [`ProxyToken::generate`]
/// builds one.
pub(crate) struct ProxyToken(String);

impl ProxyToken {
    /// A fresh token from the OS random source.
    pub(crate) fn generate() -> Self {
        let mut bytes = [0u8; TOKEN_BYTES];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        assert_eq!(hex.len(), TOKEN_BYTES * 2);
        Self(hex)
    }

    /// Compare in time independent of where `candidate` first differs.
    pub(crate) fn matches(&self, candidate: &str) -> bool {
        let expected = self.0.as_bytes();
        let candidate = candidate.as_bytes();
        if expected.len() != candidate.len() {
            return false;
        }
        expected
            .iter()
            .zip(candidate)
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
    }

    fn as_str(&self) -> &str {
        &self.0
    }
}

/// Media types a player is handed, sniffed from the first bytes. The x402
/// stream advertises only `text/event-stream`, so the inner type is read
/// from the content itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MediaType {
    Mpeg,
    Ogg,
    Flac,
    Wav,
    Mp4,
    Matroska,
    MpegTs,
    Unknown,
}

impl MediaType {
    pub(crate) fn sniff(bytes: &[u8]) -> Self {
        let is_mpeg_frame = bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] & 0xE0 == 0xE0;
        if bytes.starts_with(b"ID3") || is_mpeg_frame {
            Self::Mpeg
        } else if bytes.starts_with(b"OggS") {
            Self::Ogg
        } else if bytes.starts_with(b"fLaC") {
            Self::Flac
        } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WAVE") {
            Self::Wav
        } else if bytes.get(4..8) == Some(b"ftyp") {
            Self::Mp4
        } else if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
            Self::Matroska
        } else if bytes.first() == Some(&0x47) && bytes.get(188) == Some(&0x47) {
            Self::MpegTs
        } else {
            Self::Unknown
        }
    }

    pub(crate) fn content_type(self) -> &'static str {
        match self {
            Self::Mpeg => "audio/mpeg",
            Self::Ogg => "audio/ogg",
            Self::Flac => "audio/flac",
            Self::Wav => "audio/wav",
            Self::Mp4 => "video/mp4",
            Self::Matroska => "video/x-matroska",
            Self::MpegTs => "video/mp2t",
            Self::Unknown => "application/octet-stream",
        }
    }
}

/// Whether the proxy's one stream is still available.
enum Slot {
    Ready {
        job: StreamJob,
        outcome: std::sync::mpsc::Sender<StreamOutcome>,
    },
    Taken,
}

struct ProxyState {
    token: ProxyToken,
    slot: Mutex<Slot>,
    stop: tokio::sync::watch::Receiver<bool>,
}

/// A running stream proxy. Dropping it leaves the server running until the
/// process exits; call [`StreamProxy::stop`] to end the stream first.
pub(crate) struct StreamProxy {
    /// The loopback URL to hand the player, token included.
    pub(crate) url: String,
    state: Arc<ProxyState>,
    stop: tokio::sync::watch::Sender<bool>,
    outcomes: std::sync::mpsc::Receiver<StreamOutcome>,
}

impl StreamProxy {
    /// Serve `job` behind a fresh token on an ephemeral loopback port.
    pub(crate) fn start(job: StreamJob) -> pay_core::Result<Self> {
        let (outcome_tx, outcomes) = std::sync::mpsc::channel();
        let (stop, stop_rx) = tokio::sync::watch::channel(false);
        let state = Arc::new(ProxyState {
            token: ProxyToken::generate(),
            slot: Mutex::new(Slot::Ready {
                job,
                outcome: outcome_tx,
            }),
            stop: stop_rx,
        });
        let path = format!("/{}", state.token.as_str());
        let addr = serve_loopback(router(state.clone()))?;
        Ok(Self {
            url: format!("http://{addr}{path}"),
            state,
            stop,
            outcomes,
        })
    }

    /// Stop the stream (if it still runs) and report how it ended. `None`
    /// when no player ever requested it.
    pub(crate) fn stop(self) -> Option<StreamOutcome> {
        {
            let mut slot = self.state.slot.lock().unwrap_or_else(|e| e.into_inner());
            if matches!(*slot, Slot::Ready { .. }) {
                // Never started: retire the job so a late request cannot pay.
                *slot = Slot::Taken;
                return None;
            }
        }
        // Ignored when the stream already ended and dropped its receiver.
        let _ = self.stop.send(true);
        self.outcomes.recv_timeout(STOP_GRACE).ok()
    }

    #[cfg(test)]
    pub(crate) fn wait(&self, timeout: Duration) -> Option<StreamOutcome> {
        self.outcomes.recv_timeout(timeout).ok()
    }
}

fn router(state: Arc<ProxyState>) -> Router {
    Router::new()
        .route("/{token}", any(serve))
        .with_state(state)
}

async fn serve(
    State(state): State<Arc<ProxyState>>,
    Path(token): Path<String>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    if !state.token.matches(&token) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if has_request_body(&headers) {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            "the stream proxy takes no body",
        )
            .into_response();
    }
    match method {
        Method::GET => {}
        // Players probe with HEAD; answering must not start a paid stream.
        Method::HEAD => return media_response(MediaType::Unknown, Body::empty()),
        _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
    let taken = {
        let mut slot = state.slot.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::replace(&mut *slot, Slot::Taken)
    };
    let Slot::Ready { job, outcome } = taken else {
        return (
            StatusCode::CONFLICT,
            "this stream was already played; run pay again to buy it again",
        )
            .into_response();
    };
    let (writer, reader) = tokio::io::duplex(PIPE_BYTES);
    tokio::spawn(drive(job, writer, state.stop.clone(), outcome));
    first_response(reader).await
}

/// Whether a request carries a body; the proxy accepts none.
fn has_request_body(headers: &HeaderMap) -> bool {
    let length = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    length.is_some_and(|length| length > 0) || headers.contains_key(header::TRANSFER_ENCODING)
}

/// Run the stream until it ends or the proxy stops, then report.
async fn drive(
    job: StreamJob,
    writer: DuplexStream,
    mut stop: tokio::sync::watch::Receiver<bool>,
    outcome: std::sync::mpsc::Sender<StreamOutcome>,
) {
    let ended = tokio::select! {
        result = job(writer) => StreamOutcome::of(result),
        _ = stop.wait_for(|stopped| *stopped) => StreamOutcome::Stopped,
    };
    // The receiver is gone only when the process is already exiting.
    let _ = outcome.send(ended);
}

/// Wait for the first bytes, then answer with them and the rest.
async fn first_response(mut reader: DuplexStream) -> Response {
    let mut first = vec![0u8; READ_CHUNK_BYTES];
    let read = tokio::time::timeout(FIRST_BYTES_TIMEOUT, reader.read(&mut first)).await;
    let length = match read {
        Ok(Ok(0)) | Ok(Err(_)) => {
            return (
                StatusCode::BAD_GATEWAY,
                "the paid stream ended before any bytes",
            )
                .into_response();
        }
        Ok(Ok(length)) => length,
        Err(_) => {
            return (StatusCode::GATEWAY_TIMEOUT, "the paid stream did not start").into_response();
        }
    };
    first.truncate(length);
    let media = MediaType::sniff(&first);
    media_response(media, Body::from_stream(body_stream(first, reader)))
}

fn media_response(media: MediaType, body: Body) -> Response {
    let mut response = Response::new(body);
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(media.content_type()),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    // A live stream: no length, no ranges, so players never seek or reopen.
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("none"));
    response
}

/// The first read, then the pipe, until it closes or the byte cap.
fn body_stream(
    first: Vec<u8>,
    reader: DuplexStream,
) -> impl futures_util::Stream<Item = std::io::Result<Bytes>> {
    let sent = first.len() as u64;
    futures_util::stream::unfold(
        (Some(first), reader, sent),
        |(first, mut reader, sent)| async move {
            if let Some(first) = first {
                return Some((Ok(Bytes::from(first)), (None, reader, sent)));
            }
            let remaining = STREAM_BYTES_MAX.saturating_sub(sent);
            if remaining == 0 {
                tracing::warn!("metered stream reached {STREAM_BYTES_MAX} bytes; closing it");
                return None;
            }
            let mut buffer = vec![0u8; piece_bytes(remaining)];
            match reader.read(&mut buffer).await {
                Ok(0) => None,
                Ok(length) => {
                    buffer.truncate(length);
                    let sent = sent + length as u64;
                    Some((Ok(Bytes::from(buffer)), (None, reader, sent)))
                }
                Err(error) => Some((Err(error), (None, reader, STREAM_BYTES_MAX))),
            }
        },
    )
}

/// Start `job` now and wait for its first bytes. Returns a job that delivers
/// those bytes and the rest, for a player that is only launched afterwards.
///
/// The stream runs on the current runtime, which must outlive the returned
/// job. Dropping that job closes the pipe, which ends the stream.
pub(crate) async fn open_before_playing(job: StreamJob) -> pay_core::Result<StreamJob> {
    let (writer, mut reader) = tokio::io::duplex(PIPE_BYTES);
    let running = tokio::spawn(job(writer));
    let mut first = vec![0u8; READ_CHUNK_BYTES];
    let length = match tokio::time::timeout(OPEN_TIMEOUT, reader.read(&mut first)).await {
        Ok(read) => read?,
        Err(_) => {
            running.abort();
            return Err(pay_core::Error::X402(format!(
                "the stream did not start within {} s; its payment channel may still open",
                OPEN_TIMEOUT.as_secs()
            )));
        }
    };
    if length == 0 {
        // The job is over: its own error says why.
        let summary = joined(running.await)?;
        let reason = summary.end.map(|end| format!(" ({:?})", end.reason));
        return Err(pay_core::Error::X402(format!(
            "the stream ended before any bytes{}",
            reason.unwrap_or_default()
        )));
    }
    first.truncate(length);
    Ok(Box::new(move |mut pipe| {
        let delivered = async move {
            pipe.write_all(&first).await?;
            pump(reader, pipe).await
        };
        Box::pin(async move {
            // The reader going away ends the stream too; report that first.
            delivered.await.map_err(pay_core::Error::Io)?;
            joined(running.await)
        })
    }))
}

fn joined(
    result: std::result::Result<pay_core::Result<StreamSummary>, tokio::task::JoinError>,
) -> pay_core::Result<StreamSummary> {
    result.map_err(|e| pay_core::Error::X402(format!("stream task: {e}")))?
}

/// Run `job` and copy its bytes to `output`, flushing every piece so a pipe
/// reader (`pay fetch --stream URL | ffplay -`) plays as bytes arrive.
pub(crate) async fn stream_to<W>(job: StreamJob, output: W) -> pay_core::Result<StreamSummary>
where
    W: AsyncWrite + Unpin,
{
    let (writer, reader) = tokio::io::duplex(PIPE_BYTES);
    let (streamed, pumped) = tokio::join!(job(writer), pump(reader, output));
    match (streamed, pumped) {
        (Ok(summary), Ok(_)) => Ok(summary),
        (Ok(_), Err(error)) => Err(pay_core::Error::Io(error)),
        // A closed output makes the stream fail on its next write; report
        // the output's error, which says why.
        (Err(_), Err(error)) => Err(pay_core::Error::Io(error)),
        (Err(error), Ok(_)) => Err(error),
    }
}

/// Run a player with the stream on its standard input, until it exits. The
/// stream ends with it, and stops being paid for while the player does not
/// read.
pub(crate) async fn play_on_stdin(
    job: StreamJob,
    mut player: tokio::process::Command,
) -> std::io::Result<(std::process::ExitStatus, StreamOutcome)> {
    let mut child = player.stdin(std::process::Stdio::piped()).spawn()?;
    let stdin = child.stdin.take().expect("stdin was just piped");
    let mut streaming = std::pin::pin!(stream_to(job, stdin));
    tokio::select! {
        // A player closes its input as it exits: when both are ready, the
        // stream's own ending says more.
        biased;
        ended = &mut streaming => {
            let outcome = StreamOutcome::of(ended);
            // The input is closed; the player still has its buffer to play.
            Ok((child.wait().await?, outcome))
        }
        status = child.wait() => Ok((status?, StreamOutcome::Stopped)),
    }
}

/// Copy `reader` to `writer` until end of stream, flushing after each piece.
/// Returns the bytes copied.
pub(crate) async fn pump<R, W>(mut reader: R, mut writer: W) -> std::io::Result<u64>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0u8; READ_CHUNK_BYTES];
    let mut copied: u64 = 0;
    loop {
        let remaining = STREAM_BYTES_MAX.saturating_sub(copied);
        if remaining == 0 {
            return Err(std::io::Error::other(format!(
                "the stream reached {STREAM_BYTES_MAX} bytes"
            )));
        }
        let piece = piece_bytes(remaining);
        let length = reader.read(&mut buffer[..piece]).await?;
        if length == 0 {
            writer.flush().await?;
            return Ok(copied);
        }
        writer.write_all(&buffer[..length]).await?;
        writer.flush().await?;
        copied += length as u64;
        assert!(copied <= STREAM_BYTES_MAX);
    }
}

/// The next read's size: a full piece, or what is left under the cap.
fn piece_bytes(remaining: u64) -> usize {
    assert!(remaining > 0);
    usize::try_from(remaining).map_or(READ_CHUNK_BYTES, |left| left.min(READ_CHUNK_BYTES))
}

#[cfg(test)]
#[path = "payer_proxy_stream_tests.rs"]
mod tests;
