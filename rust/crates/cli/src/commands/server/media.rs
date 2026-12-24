//! `pay gate media <FILE|DIR>...`: sell local audio by the second as x402
//! metered streams.
//!
//! Each track is served on its own path with pay-kit's `paid_batch_stream`
//! route: `unit: "second"`, `--per` seconds per chunk, the next chunk offered
//! `--refill-at` seconds into the current one, and delivery paced at 1.25x
//! real time so a player's buffer stays ahead of each refill. A background
//! task claims and settles the buyers' vouchers on chain.
//!
//! Tracks are constant-bitrate MP3, so a second of audio is a fixed number
//! of bytes. An `.mp3` is served as is (minus its ID3v2 tag, which is not
//! audio); any other audio file is transcoded to a 128 kbps MP3 once, at
//! startup, with `ffmpeg`.
//!
//! Like `pay gate inference`, this gate charges on localnet only for now:
//! it requires `--sandbox`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use axum::routing::{MethodRouter, get};
use clap::Args;
use futures_util::StreamExt as _;
use pay_kit::core::blockhash::BlockhashCache;
use pay_kit::x402::protocol::stream::ReplayWindow;
use pay_kit::x402::server::X402BatchSettlement;
use pay_kit::x402::server::stream::{
    BatchChunkScheme, ChunkScheme, MeteredStream, REFILL_TIMEOUT_MAX, SendStatus, StreamConfig,
};
use pay_kit::{PayKit, PayKitConfig, StreamRequest, paid_batch_stream};

use super::media_screen::{
    MediaScreen, Offer, Receipts, ScreenMode, print_banner, print_listen, print_offer,
};
use super::payments;
use super::tailnet::{GateShare, tailnet_bind};
use crate::components::solana_explorer_cluster_query;
use crate::components::step::Step;
use crate::components::terminal::sanitize_terminal_text;
use crate::network::SolanaNetwork;

/// Default bind: loopback, the port the docs and examples use.
const DEFAULT_BIND: &str = "127.0.0.1:4570";

/// Most tracks one gate serves.
const TRACKS_MAX: usize = 256;

/// Largest track loaded into memory, after transcoding.
const TRACK_BYTES_MAX: u64 = 512 * 1024 * 1024;

/// Most a chunk may cost, in USDC micro-units (1 USDC).
const PRICE_PER_CHUNK_MAX: u64 = 1_000_000;

/// Longest chunk, in seconds.
const SECONDS_PER_CHUNK_MAX: u64 = 3_600;

/// Longest a single transcode may run.
const TRANSCODE_TIMEOUT: Duration = Duration::from_secs(600);

/// How often a running transcode is checked: often enough that a short song
/// does not wait on it.
const TRANSCODE_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Bitrate a transcoded track is encoded at.
const TRANSCODE_BITRATE_KBPS: u32 = 128;

/// Delivery speed relative to playback, as a fraction: fast enough to keep
/// a player's buffer ahead of a refill round trip, slow enough to stay
/// metered.
const PACE_NUMERATOR: u32 = 5;
const PACE_DENOMINATOR: u32 = 4;

/// How often vouchers are claimed and settled on chain.
const CLAIM_INTERVAL: Duration = Duration::from_secs(30);

/// Carries an opening's id from `watch_opening` to the producer.
const OPENING_HEADER: &str = "x-pay-gate-opening";

/// Longest a track's path segment may be.
const SLUG_LENGTH_MAX: usize = 64;

/// Sell local audio files by the second as x402 metered streams.
///
/// Example: `pay --sandbox gate media ~/Music/song.m4a`, then play the
/// printed URL with `pay --sandbox mpv <url>`.
#[derive(Args)]
pub struct MediaCommand {
    /// Audio files, or directories of them (not recursive). MP3 is served as
    /// is; other formats (.m4a, .aac, .flac, .wav, .ogg, ...) are transcoded
    /// to MP3 with ffmpeg at startup.
    #[arg(required = true, value_name = "FILE|DIR")]
    pub paths: Vec<PathBuf>,

    /// Price of one chunk, in USDC.
    #[arg(long, default_value = "0.001", value_name = "AMOUNT", value_parser = crate::parse_stablecoin_cap)]
    pub price: u64,

    /// Seconds of audio one chunk buys (`2s` or `2`).
    #[arg(long, default_value = "2s", value_name = "SECONDS", value_parser = parse_seconds)]
    pub per: u64,

    /// Seconds into a chunk at which the next one is offered (`1s` or `1`);
    /// at least half of `--per`.
    #[arg(long, default_value = "1s", value_name = "SECONDS", value_parser = parse_seconds)]
    pub refill_at: u64,

    /// How long a listener can have what they paid for again, free, after they
    /// stop: `90s`, `5m`, `24h`, or `0` for never.
    #[arg(long, default_value = "5m", value_name = "TIME", value_parser = parse_replay_window)]
    pub replay_for: ReplayFor,

    /// Address to serve on.
    #[arg(long, default_value = DEFAULT_BIND)]
    pub bind: String,

    /// Share the gate on your tailnet over HTTPS until pay exits, through the
    /// Tailscale installed on this machine. Never on the public internet. In
    /// sandbox mode a local Solana RPC is shared with it.
    #[arg(long)]
    pub tailnet: bool,

    /// Charge on localnet only (required for now; also set by `pay --sandbox`).
    #[arg(short = 's', long)]
    pub sandbox: bool,
}

/// One track, loaded and ready to meter.
pub(crate) struct Track {
    pub(crate) slug: String,
    /// The file's name, made presentable and safe to print.
    pub(crate) title: String,
    /// MP3 frames, without any ID3v2 tag.
    pub(crate) audio: Arc<Vec<u8>>,
    pub(crate) bytes_per_second: usize,
}

impl Track {
    pub(crate) fn seconds(&self) -> usize {
        self.audio.len().div_ceil(self.bytes_per_second)
    }
}

/// How a file becomes a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceFormat {
    /// Served as is.
    Mp3,
    /// Transcoded to MP3 with ffmpeg.
    Transcode,
}

impl SourceFormat {
    pub(crate) fn of(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        match extension.as_str() {
            "mp3" => Some(Self::Mp3),
            "m4a" | "aac" | "mp4" | "flac" | "wav" | "ogg" | "oga" | "opus" | "aif" | "aiff"
            | "wma" | "webm" | "alac" | "caf" => Some(Self::Transcode),
            _ => None,
        }
    }
}

impl MediaCommand {
    pub fn run(
        mut self,
        _legacy_signer_source: Option<&str>,
        _account_override: Option<&str>,
        global_sandbox: bool,
        is_verbose: bool,
    ) -> pay_core::Result<()> {
        let sandbox = self.sandbox || global_sandbox;
        if !sandbox {
            return Err(pay_core::Error::Config(
                "pay gate media charges on localnet only for now; run `pay --sandbox gate media ...`"
                    .into(),
            ));
        }
        // Refuse bad pricing before the transcode; each track's own config
        // adds its length.
        self.stream_config(None)?;
        if self.tailnet {
            self.bind = tailnet_bind(&self.bind)?;
        }
        probe_bind(&self.bind)?;
        let files = collect_files(&self.paths)?;
        print_banner();
        let scratch = tempfile::tempdir()
            .map_err(|e| pay_core::Error::Config(format!("transcode directory: {e}")))?;
        let tracks = load_tracks(&files, scratch.path(), &Encoder::ffmpeg())?;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| pay_core::Error::Config(format!("tokio runtime: {e}")))?;
        // Before the gate is up, so a Tailscale problem costs nothing else.
        let sandbox_rpc = super::tailnet::sandbox_rpc_url();
        let share = self
            .tailnet
            .then(|| {
                let step = Step::begin("sharing on your tailnet");
                GateShare::start(&self.bind, Some(&sandbox_rpc))
                    .inspect(|_| step.done("shared on your tailnet"))
            })
            .transpose()?;
        let log_format = pay_core::Config::load()?.log_format;
        let mode = ScreenMode::detect(log_format);
        let screen = MediaScreen::new(mode, Receipts::choose(mode, is_verbose));
        rt.block_on(self.serve(tracks, share, Arc::new(screen)))
    }

    /// The metering of a track of `seconds`, whose `maxChunks` tells a buyer
    /// what the whole track costs.
    fn stream_config(&self, seconds: Option<u64>) -> pay_core::Result<StreamConfig> {
        if self.price > PRICE_PER_CHUNK_MAX {
            return Err(pay_core::Error::Config(format!(
                "--price is above the limit of {} USDC per chunk",
                crate::commands::format_stablecoin_amount(PRICE_PER_CHUNK_MAX)
            )));
        }
        if self.per > SECONDS_PER_CHUNK_MAX {
            return Err(pay_core::Error::Config(format!(
                "--per is above the limit of {SECONDS_PER_CHUNK_MAX} seconds"
            )));
        }
        StreamConfig::new(
            Some("second".into()),
            self.per,
            seconds.map(|seconds| seconds.div_ceil(self.per)),
            Some(self.refill_at),
        )
        // A listener who pauses stops paying: wait for them as long as the kit
        // allows, ten minutes, instead of its one-minute default.
        .and_then(|config| config.with_refill_timeout(REFILL_TIMEOUT_MAX))
        .map(|config| match self.replay_for {
            ReplayFor::Never => config,
            ReplayFor::Window(window) => config.with_replay(window),
        })
        .map_err(|e| {
            pay_core::Error::Config(format!(
                "--refill-at must be between half of --per and --per: {e}"
            ))
        })
    }

    async fn serve(
        self,
        tracks: Vec<Arc<Track>>,
        share: Option<GateShare>,
        screen: Arc<MediaScreen>,
    ) -> pay_core::Result<()> {
        let is_hosted =
            payments::resolve_sandbox_rpc_url(None) == pay_core::config::SANDBOX_RPC_URL;
        let step = Step::begin(if is_hosted {
            "funding your wallet on the hosted sandbox, which can take a minute"
        } else {
            "funding your sandbox wallet"
        });
        let operator = payments::prepare_sandbox_operator(payments::SetupNotices::Hidden).await?;
        step.done("sandbox wallet funded");
        // The mint pay funded, named explicitly: the kit's own `USDC` on
        // localnet is the devnet mint, the sandbox's is mainnet's.
        let [(_, mint, decimals)] = operator.currency_configs.as_slice() else {
            unreachable!("the sandbox operator takes USDC only");
        };
        // Every listener's first request is a 402: with a blockhash at hand it
        // costs no chain call, so the price comes back at once.
        let blockhashes = BlockhashCache::new();
        let config = PayKitConfig {
            realm: Some("pay-gate-media".into()),
            currency: mint.clone(),
            decimals: *decimals,
            store: Some(Arc::new(pay_kit::mpp::store::MemoryStore::new())),
            recipient: operator.recipient.clone(),
            network: operator.network.slug().to_string(),
            rpc_url: Some(operator.rpc_url.clone()),
            fee_payer_signer: Some(operator.signer.clone()),
            challenge_binding_secret: Some(payments::init_challenge_binding_secret()),
            // Version 0 transactions work on every chain. Detecting version 1
            // costs one blocking RPC call per payment scheme, four in all,
            // which a slow sandbox turns into a minute of startup.
            tx_v1: pay_kit::core::tx::TxV1Mode::Off,
            blockhash_cache: Some(blockhashes.clone()),
            ..Default::default()
        };
        // The kit warns that one wallet both pays fees and gets paid. That
        // matters to a seller with real money; this gate is sandbox-only.
        let pay =
            tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::new(), || {
                PayKit::new(config)
            })
            .map_err(|e| pay_core::Error::Config(format!("payment kit: {e}")))?;
        let price = crate::commands::format_stablecoin_amount(self.price);
        let pricing = Pricing {
            price_per_chunk: self.price,
            seconds_per_chunk: self.per,
        };
        let app = media_router(&tracks, |track| {
            let config = self.stream_config(Some(track.seconds() as u64))?;
            let watched = (screen.clone(), track.clone());
            let screen = screen.clone();
            let producer =
                move |request: StreamRequest, stream: MeteredStream<BatchChunkScheme>| {
                    if let Some(id) = opening_id(&request.headers) {
                        screen.opened(id);
                    }
                    play(track.clone(), stream, screen.clone(), pricing)
                };
            paid_batch_stream(producer, &price, config, &pay)
                .map(|route| route.layer(from_fn_with_state(watched, watch_opening)))
                .map_err(|e| pay_core::Error::Config(format!("stream route: {e}")))
        })?;

        let listener = tokio::net::TcpListener::bind(&self.bind)
            .await
            .map_err(|e| pay_core::Error::Config(format!("cannot bind {}: {e}", self.bind)))?;
        self.present(&tracks, &operator, share.as_ref());
        screen.open();
        let rpc = pay_types::solana_rpc::confirmed_client(&operator.rpc_url);
        tokio::spawn(blockhashes.keep_fresh(Arc::new(rpc)));
        spawn_claimer(&pay, screen, operator.rpc_url);
        axum::serve(listener, app)
            .await
            .map_err(|e| pay_core::Error::Config(format!("media gate: {e}")))
    }

    /// Show what is on sale, and how to listen to it.
    fn present(
        &self,
        tracks: &[Arc<Track>],
        operator: &payments::SandboxOperator,
        share: Option<&GateShare>,
    ) {
        let url = format!("http://{}", self.bind.replace("0.0.0.0", "127.0.0.1"));
        print_offer(&Offer {
            tracks,
            url: &url,
            price_per_chunk: self.price,
            seconds_per_chunk: self.per,
            recipient: &operator.recipient,
            recipient_url: &explorer_url("address", &operator.recipient, &operator.rpc_url),
        });
        let first = tracks.first().expect("collect_files returns a file");
        print_listen(
            "listen from another terminal",
            &format!("pay --sandbox mpv {url}/{}", first.slug),
        );
        if let Some(share) = share {
            print_listen(
                "listen from another machine on your tailnet",
                &format!(
                    "{}pay --sandbox mpv {}/{}",
                    share.buyer_env(),
                    share.url,
                    first.slug
                ),
            );
        }
    }
}

/// Parse `2s` or `2` as a positive number of seconds.
pub(crate) fn parse_seconds(input: &str) -> Result<u64, String> {
    let trimmed = input.trim();
    let digits = trimmed.strip_suffix('s').unwrap_or(trimmed);
    let seconds: u64 = digits
        .parse()
        .map_err(|_| format!("`{input}` is not a number of seconds, e.g. `2s`"))?;
    if seconds == 0 {
        return Err("seconds must be positive".into());
    }
    Ok(seconds)
}

/// `--replay-for`, parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplayFor {
    Never,
    Window(ReplayWindow),
}

/// Parse `90s`, `5m`, `24h`, a bare number of seconds, or `0`.
pub(crate) fn parse_replay_window(input: &str) -> Result<ReplayFor, String> {
    let trimmed = input.trim();
    let (digits, unit_seconds) = match trimmed.char_indices().last() {
        Some((at, 's')) => (&trimmed[..at], 1),
        Some((at, 'm')) => (&trimmed[..at], 60),
        Some((at, 'h')) => (&trimmed[..at], 60 * 60),
        _ => (trimmed, 1),
    };
    let count: u64 = digits
        .parse()
        .map_err(|_| format!("`{input}` is not a time, e.g. `5m` or `24h`"))?;
    let seconds = count
        .checked_mul(unit_seconds)
        .ok_or_else(|| format!("`{input}` is too long"))?;
    if seconds == 0 {
        return Ok(ReplayFor::Never);
    }
    ReplayWindow::new(seconds)
        .map(ReplayFor::Window)
        .map_err(|_| format!("`{input}` is longer than a year"))
}

/// Fail early, and clearly, when the port is taken.
fn probe_bind(bind: &str) -> pay_core::Result<()> {
    match std::net::TcpListener::bind(bind) {
        Ok(probe) => {
            drop(probe);
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            Err(pay_core::Error::Config(format!(
                "{bind} is already in use; stop the other server or pass --bind with a free port"
            )))
        }
        Err(e) => Err(pay_core::Error::Config(format!("cannot bind {bind}: {e}"))),
    }
}

/// The audio files named on the command line, directories expanded one
/// level, in a stable order.
pub(crate) fn collect_files(paths: &[PathBuf]) -> pay_core::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for path in paths {
        if path.is_dir() {
            let mut found: Vec<PathBuf> = std::fs::read_dir(path)?
                .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                .filter(|file| file.is_file() && SourceFormat::of(file).is_some())
                .collect();
            found.sort();
            if found.is_empty() {
                return Err(pay_core::Error::Config(format!(
                    "{} holds no audio files",
                    path.display()
                )));
            }
            files.extend(found);
        } else if SourceFormat::of(path).is_some() {
            files.push(path.clone());
        } else {
            return Err(pay_core::Error::Config(format!(
                "{} is not an audio file pay can serve (mp3, m4a, aac, flac, wav, ogg, ...)",
                path.display()
            )));
        }
        if files.len() > TRACKS_MAX {
            return Err(pay_core::Error::Config(format!(
                "more than {TRACKS_MAX} tracks; serve fewer files"
            )));
        }
    }
    assert!(!files.is_empty(), "clap requires at least one path");
    Ok(files)
}

fn load_tracks(
    files: &[PathBuf],
    scratch: &Path,
    encoder: &Encoder,
) -> pay_core::Result<Vec<Arc<Track>>> {
    let mut tracks: Vec<Arc<Track>> = Vec::with_capacity(files.len());
    for (index, file) in files.iter().enumerate() {
        let mp3 = match SourceFormat::of(file) {
            Some(SourceFormat::Mp3) => file.clone(),
            Some(SourceFormat::Transcode) => {
                let title = title(file);
                let step = Step::begin(&format!("converting {title} to MP3"));
                let mp3 = encoder.transcode(file, &scratch.join(format!("track-{index}.mp3")))?;
                step.done(&format!("converted {title} to MP3"));
                mp3
            }
            None => unreachable!("collect_files keeps audio files only"),
        };
        let taken: Vec<&str> = tracks.iter().map(|track| track.slug.as_str()).collect();
        let slug = unique_slug(&slugify(file), &taken);
        tracks.push(Arc::new(load_mp3(file, &mp3, slug)?));
    }
    Ok(tracks)
}

fn load_mp3(source: &Path, mp3: &Path, slug: String) -> pay_core::Result<Track> {
    let length = std::fs::metadata(mp3)?.len();
    if length > TRACK_BYTES_MAX {
        return Err(pay_core::Error::Config(format!(
            "{} is larger than {TRACK_BYTES_MAX} bytes",
            source.display()
        )));
    }
    let bytes = std::fs::read(mp3)?;
    let audio = bytes[id3v2_length(&bytes).min(bytes.len())..].to_vec();
    let kbps = mp3_bitrate_kbps(&audio).ok_or_else(|| {
        pay_core::Error::Config(format!(
            "{} has no MP3 frame header; convert it with `ffmpeg -i {} -b:a 128k out.mp3`",
            source.display(),
            source.display()
        ))
    })?;
    let bytes_per_second = kbps as usize * 1000 / 8;
    assert!(bytes_per_second > 0);
    Ok(Track {
        slug,
        title: title(source),
        audio: Arc::new(audio),
        bytes_per_second,
    })
}

/// The program that turns other audio into MP3.
struct Encoder {
    program: PathBuf,
    /// Longest one track may take.
    timeout: Duration,
}

impl Encoder {
    fn ffmpeg() -> Self {
        Self {
            program: "ffmpeg".into(),
            timeout: TRANSCODE_TIMEOUT,
        }
    }

    /// Transcode `input` to a constant-bitrate MP3 at `output`.
    fn transcode(&self, input: &Path, output: &Path) -> pay_core::Result<PathBuf> {
        let mut child = self.start(input, output)?;
        let started = std::time::Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    return Err(pay_core::Error::Config(format!(
                        "ffmpeg could not transcode {} ({status})",
                        input.display()
                    )));
                }
                return Ok(output.to_path_buf());
            }
            if started.elapsed() > self.timeout {
                child.kill()?;
                child.wait()?;
                return Err(pay_core::Error::Config(format!(
                    "transcoding {} took longer than {:?}",
                    input.display(),
                    self.timeout
                )));
            }
            std::thread::sleep(TRANSCODE_POLL_INTERVAL);
        }
    }

    fn start(&self, input: &Path, output: &Path) -> pay_core::Result<std::process::Child> {
        let spawned = std::process::Command::new(&self.program)
            .args(["-nostdin", "-v", "error", "-y", "-i"])
            .arg(input)
            .args(["-vn", "-map_metadata", "-1", "-ac", "2", "-ar", "44100"])
            // No Xing header: it states a file length, which a player reading a
            // live stream reports as a broken file.
            .args(["-write_xing", "0"])
            .args(["-b:a", &format!("{TRANSCODE_BITRATE_KBPS}k"), "-f", "mp3"])
            .arg(output)
            .spawn();
        spawned.map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => pay_core::Error::Config(format!(
                "{} is not an MP3, and transcoding it needs ffmpeg on PATH. Install ffmpeg, \
                 or convert it yourself: ffmpeg -i {} -b:a 128k out.mp3",
                input.display(),
                input.display()
            )),
            _ => pay_core::Error::Io(error),
        })
    }
}

/// A title from a file name: no extension, and none of the ` [video id]`
/// that download tools append.
pub(crate) fn title(path: &Path) -> String {
    const VIDEO_ID_LENGTH: usize = 11;
    let stem = path
        .file_stem()
        .map(|stem| sanitize_terminal_text(&stem.to_string_lossy()))
        .unwrap_or_default();
    let without_id = stem
        .strip_suffix(']')
        .and_then(|rest| rest.rsplit_once(" ["))
        .filter(|(name, id)| {
            let is_id = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
            !name.trim().is_empty() && id.len() == VIDEO_ID_LENGTH && id.chars().all(is_id)
        })
        .map(|(name, _)| name.trim_end().to_string());
    without_id.unwrap_or(stem)
}

/// A path segment from a file name: lowercase ASCII letters and digits,
/// other runs as one `-`.
pub(crate) fn slugify(path: &Path) -> String {
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut slug = String::with_capacity(stem.len());
    for c in stem.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug: String = slug
        .trim_matches('-')
        .chars()
        .take(SLUG_LENGTH_MAX)
        .collect();
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "track".to_string()
    } else {
        slug.to_string()
    }
}

/// `slug`, or `slug-2`, `slug-3`, ... when taken.
pub(crate) fn unique_slug(slug: &str, taken: &[&str]) -> String {
    if !taken.contains(&slug) {
        return slug.to_string();
    }
    (2..=TRACKS_MAX + 1)
        .map(|n| format!("{slug}-{n}"))
        .find(|candidate| !taken.contains(&candidate.as_str()))
        .expect("fewer than TRACKS_MAX tracks leave a free suffix")
}

/// One paid route per track, and a free plain-text index at `/`.
pub(crate) fn media_router<F>(tracks: &[Arc<Track>], mut mount: F) -> pay_core::Result<Router>
where
    F: FnMut(Arc<Track>) -> pay_core::Result<MethodRouter>,
{
    let index: String = tracks
        .iter()
        .map(|track| format!("/{}\t{} s\t{}\n", track.slug, track.seconds(), track.title))
        .collect();
    let mut router = Router::new().route("/", get(move || async move { index }));
    for track in tracks {
        router = router.route(&format!("/{}", track.slug), mount(track.clone())?);
    }
    Ok(router)
}

/// What a play charges, for the seller's screen.
#[derive(Clone, Copy)]
pub(crate) struct Pricing {
    pub(crate) price_per_chunk: u64,
    pub(crate) seconds_per_chunk: u64,
}

/// Send `track` one second per send, paced at 1.25x real time, then end.
pub(crate) async fn play<S: ChunkScheme>(
    track: Arc<Track>,
    mut stream: MeteredStream<S>,
    screen: Arc<MediaScreen>,
    pricing: Pricing,
) {
    let shown = screen.play(
        &track,
        stream.payer(),
        pricing.seconds_per_chunk,
        stream.units_paid(),
    );
    // A second is the same bytes every time, so a listener who comes back gets
    // exactly what they paid for.
    let first = usize::try_from(stream.first_unit()).expect("a track fits in memory");
    let period = Duration::from_secs(1) * PACE_DENOMINATOR / PACE_NUMERATOR;
    let mut pace = tokio::time::interval(period);
    // After a pause for a slow refill, send the seconds already due at once:
    // the player's buffer drained while the stream waited, and each second
    // is still metered and paid for.
    pace.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
    let seconds = (1..).zip(track.audio.chunks(track.bytes_per_second));
    for (second, audio) in seconds.skip(first) {
        pace.tick().await;
        match stream.send_bytes(audio, 1).await {
            Ok(SendStatus::Delivered) => shown.delivered(second, pricing.price_per_chunk),
            Ok(SendStatus::Ended(end)) => return shown.ended(&end),
            Err(error) => {
                screen.warn(&format!("{} stopped: {error}", track.title));
                return;
            }
        }
    }
    shown.ended(&stream.end().await);
}

/// Show a listener's first payment while it confirms. That happens inside the
/// route, before its producer hears of the listener, and can take a minute on
/// a slow chain.
pub(crate) async fn watch_opening(
    State((screen, track)): State<(Arc<MediaScreen>, Arc<Track>)>,
    mut request: Request,
    next: Next,
) -> Response {
    // Only this function may set it: a client's own must not close the line
    // of someone else.
    request.headers_mut().remove(OPENING_HEADER);
    // Players open with GET; a paid POST is almost always a refill, for a
    // stream that already has its line.
    let is_opening = request.method() == Method::GET
        && request
            .headers()
            .contains_key(pay_kit::x402::PAYMENT_SIGNATURE_HEADER);
    if !is_opening {
        return next.run(request).await;
    }
    let mut opening = screen.opening(&track);
    request
        .headers_mut()
        .insert(OPENING_HEADER, HeaderValue::from(opening.id()));
    let response = next.run(request).await;
    if !response.status().is_success() {
        return response;
    }
    opening.accepted();
    // The payment confirms while the response is already open, so the body
    // carries the line: it goes away with a listener who does.
    response.map(|body| {
        Body::from_stream(body.into_data_stream().inspect(move |_| {
            let _held = &opening;
        }))
    })
}

fn opening_id(headers: &HeaderMap) -> Option<u64> {
    headers.get(OPENING_HEADER)?.to_str().ok()?.parse().ok()
}

/// Claim and settle vouchers out of band: `claim` advances each channel's
/// on-chain watermark, `settle` pays the claimed amount to the recipient.
fn spawn_claimer(pay: &PayKit, screen: Arc<MediaScreen>, rpc_url: String) {
    let Some(batch) = pay.x402_batch().cloned() else {
        return;
    };
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(CLAIM_INTERVAL);
        tick.tick().await;
        loop {
            tick.tick().await;
            match collect_payments(&batch).await {
                Ok(Some(payout)) => {
                    let receipts: Vec<String> = payout
                        .signatures
                        .iter()
                        .map(|signature| receipt_url(signature, &rpc_url))
                        .collect();
                    screen.settled(payout.amount, &receipts);
                }
                Ok(None) => {}
                Err(error) => screen.warn(&format!(
                    "could not collect payments, trying again in {} s: {error}",
                    CLAIM_INTERVAL.as_secs()
                )),
            }
        }
    });
}

/// Money that reached the recipient, and the transactions that moved it.
struct Payout {
    amount: u64,
    signatures: Vec<String>,
}

/// One round of claiming and settling every channel; `None` when nothing
/// was due.
async fn collect_payments(
    batch: &X402BatchSettlement,
) -> Result<Option<Payout>, Box<dyn std::error::Error + Send + Sync>> {
    let before = paid_out(batch).await?;
    if before.is_empty() {
        return Ok(None);
    }
    let channels: Vec<String> = before.keys().cloned().collect();
    batch.claim(&channels).await?;
    // Also when this round claimed nothing: an earlier round may have
    // claimed and then failed to settle.
    let signatures = batch.settle(&channels).await?;
    if signatures.is_empty() {
        return Ok(None);
    }
    let amount = amount_between(&before, &paid_out(batch).await?);
    Ok(Some(Payout { amount, signatures }))
}

/// What each channel has paid the recipient so far, by channel id.
type PaidOut = HashMap<String, u64>;

async fn paid_out(
    batch: &X402BatchSettlement,
) -> Result<PaidOut, Box<dyn std::error::Error + Send + Sync>> {
    let channels = batch.store().list_channels().await?;
    Ok(channels
        .into_iter()
        .map(|state| (state.channel_id, state.distributed_on_chain))
        .collect())
}

/// What the channels of `before` paid since. A channel opened meanwhile was
/// not part of the round, and one that is gone paid in a way not seen here.
fn amount_between(before: &PaidOut, after: &PaidOut) -> u64 {
    before
        .iter()
        .filter_map(|(channel, paid)| Some(after.get(channel)?.saturating_sub(*paid)))
        .fold(0, u64::saturating_add)
}

/// Where to look a settlement up. pay.sh reads the hosted sandbox only, so a
/// local chain goes through Solana Explorer, pointed at that chain.
pub(crate) fn receipt_url(signature: &str, rpc_url: &str) -> String {
    let network = SolanaNetwork::Localnet;
    if rpc_url == pay_core::config::SANDBOX_RPC_URL
        && let Some(url) = pay_core::explorer::tx_url(network.slug(), signature)
    {
        return url;
    }
    explorer_url("tx", signature, rpc_url)
}

fn explorer_url(kind: &str, id: &str, rpc_url: &str) -> String {
    let cluster = SolanaNetwork::Localnet.explorer_cluster(rpc_url);
    format!(
        "https://explorer.solana.com/{kind}/{id}{}",
        solana_explorer_cluster_query(&cluster)
    )
}

/// Bitrate of the first MPEG audio Layer III frame.
pub(crate) fn mp3_bitrate_kbps(bytes: &[u8]) -> Option<u32> {
    const MPEG1_LAYER3_KBPS: [u32; 15] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    const MPEG2_LAYER3_KBPS: [u32; 15] =
        [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
    // A frame header must appear within the first 64 KiB.
    const SYNC_SEARCH_BYTES_MAX: usize = 64 * 1024;
    let window = &bytes[..bytes.len().min(SYNC_SEARCH_BYTES_MAX)];
    window.windows(4).find_map(|header| {
        let is_sync = header[0] == 0xFF && header[1] & 0xE0 == 0xE0;
        let version = (header[1] >> 3) & 0b11; // 3 = MPEG-1, 2 = MPEG-2, 0 = MPEG-2.5
        let layer = (header[1] >> 1) & 0b11; // 1 = Layer III
        let index = usize::from(header[2] >> 4);
        if !is_sync || layer != 1 || version == 1 || index == 0 || index == 15 {
            return None;
        }
        Some(if version == 3 {
            MPEG1_LAYER3_KBPS[index]
        } else {
            MPEG2_LAYER3_KBPS[index]
        })
    })
}

/// Length of a leading ID3v2 tag (its size field is four 7-bit bytes).
pub(crate) fn id3v2_length(bytes: &[u8]) -> usize {
    match bytes.get(..10) {
        Some([b'I', b'D', b'3', _, _, flags, a, b, c, d]) => {
            let size = (usize::from(*a) << 21)
                | (usize::from(*b) << 14)
                | (usize::from(*c) << 7)
                | usize::from(*d);
            let footer = if flags & 0x10 != 0 { 10 } else { 0 };
            10 + size + footer
        }
        _ => 0,
    }
}

#[cfg(test)]
#[path = "media_tests.rs"]
mod tests;
