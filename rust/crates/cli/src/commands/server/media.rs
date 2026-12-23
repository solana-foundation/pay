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

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::routing::{MethodRouter, get};
use clap::Args;
use pay_kit::x402::server::stream::{
    BatchChunkScheme, ChunkScheme, MeteredStream, SendStatus, StreamConfig,
};
use pay_kit::{PayKit, PayKitConfig, StreamRequest, paid_batch_stream};

use super::payments;
use super::tailnet::{GateShare, tailnet_bind};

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

/// Bitrate a transcoded track is encoded at.
const TRANSCODE_BITRATE_KBPS: u32 = 128;

/// Delivery speed relative to playback, as a fraction: fast enough to keep
/// a player's buffer ahead of a refill round trip, slow enough to stay
/// metered.
const PACE_NUMERATOR: u32 = 5;
const PACE_DENOMINATOR: u32 = 4;

/// How often vouchers are claimed and settled on chain.
const CLAIM_INTERVAL: Duration = Duration::from_secs(30);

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
        let scratch = tempfile::tempdir()
            .map_err(|e| pay_core::Error::Config(format!("transcode directory: {e}")))?;
        let tracks = load_tracks(&files, scratch.path())?;

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|e| pay_core::Error::Config(format!("tokio runtime: {e}")))?;
        // Before the gate is up, so a Tailscale problem costs nothing else.
        let sandbox_rpc = super::tailnet::sandbox_rpc_url();
        let share = self
            .tailnet
            .then(|| GateShare::start(&self.bind, Some(&sandbox_rpc)))
            .transpose()?;
        rt.block_on(self.serve(tracks, share))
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
    ) -> pay_core::Result<()> {
        let operator = payments::prepare_sandbox_operator().await?;
        // The mint pay funded, named explicitly: the kit's own `USDC` on
        // localnet is the devnet mint, the sandbox's is mainnet's.
        let [(_, mint, decimals)] = operator.currency_configs.as_slice() else {
            unreachable!("the sandbox operator takes USDC only");
        };
        let pay = PayKit::new(PayKitConfig {
            realm: Some("pay-gate-media".into()),
            currency: mint.clone(),
            decimals: *decimals,
            store: Some(Arc::new(pay_kit::mpp::store::MemoryStore::new())),
            recipient: operator.recipient.clone(),
            network: operator.network.slug().to_string(),
            rpc_url: Some(operator.rpc_url.clone()),
            fee_payer_signer: Some(operator.signer.clone()),
            challenge_binding_secret: Some(payments::init_challenge_binding_secret()),
            ..Default::default()
        })
        .map_err(|e| pay_core::Error::Config(format!("payment kit: {e}")))?;
        let price = crate::commands::format_stablecoin_amount(self.price);
        let app = media_router(&tracks, |track| {
            let config = self.stream_config(Some(track.seconds() as u64))?;
            let producer =
                move |_request: StreamRequest, stream: MeteredStream<BatchChunkScheme>| {
                    play(track.clone(), stream)
                };
            paid_batch_stream(producer, &price, config, &pay)
                .map_err(|e| pay_core::Error::Config(format!("stream route: {e}")))
        })?;
        spawn_claimer(&pay);

        let listener = tokio::net::TcpListener::bind(&self.bind)
            .await
            .map_err(|e| pay_core::Error::Config(format!("cannot bind {}: {e}", self.bind)))?;
        print_banner(&self, &tracks, &price, &operator.recipient);
        if let (Some(share), Some(first)) = (&share, tracks.first()) {
            share.announce();
            eprintln!(
                "⏺ play from another machine: {}pay --sandbox mpv {}/{}",
                share.buyer_env(),
                share.url,
                first.slug
            );
        }
        axum::serve(listener, app)
            .await
            .map_err(|e| pay_core::Error::Config(format!("media gate: {e}")))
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

fn load_tracks(files: &[PathBuf], scratch: &Path) -> pay_core::Result<Vec<Arc<Track>>> {
    let mut tracks: Vec<Arc<Track>> = Vec::with_capacity(files.len());
    for (index, file) in files.iter().enumerate() {
        let mp3 = match SourceFormat::of(file) {
            Some(SourceFormat::Mp3) => file.clone(),
            Some(SourceFormat::Transcode) => {
                eprintln!("⏺ transcoding {} to MP3 with ffmpeg…", file.display());
                transcode(file, &scratch.join(format!("track-{index}.mp3")))?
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
    let title = source
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| slug.clone());
    Ok(Track {
        slug,
        title,
        audio: Arc::new(audio),
        bytes_per_second,
    })
}

/// Transcode `input` to a constant-bitrate MP3 at `output`.
fn transcode(input: &Path, output: &Path) -> pay_core::Result<PathBuf> {
    let spawned = std::process::Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y", "-i"])
        .arg(input)
        .args(["-vn", "-map_metadata", "-1", "-ac", "2", "-ar", "44100"])
        // No Xing header: it states a file length, which a player reading a
        // live stream reports as a broken file.
        .args(["-write_xing", "0"])
        .args(["-b:a", &format!("{TRANSCODE_BITRATE_KBPS}k"), "-f", "mp3"])
        .arg(output)
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(pay_core::Error::Config(format!(
                "{} is not an MP3, and transcoding it needs ffmpeg on PATH. Install ffmpeg, \
                 or convert it yourself: ffmpeg -i {} -b:a 128k out.mp3",
                input.display(),
                input.display()
            )));
        }
        Err(e) => return Err(pay_core::Error::Io(e)),
    };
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
        if started.elapsed() > TRANSCODE_TIMEOUT {
            let _ = child.kill();
            return Err(pay_core::Error::Config(format!(
                "transcoding {} took longer than {TRANSCODE_TIMEOUT:?}",
                input.display()
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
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

/// Send `track` one second per send, paced at 1.25x real time, then end.
pub(crate) async fn play<S: ChunkScheme>(track: Arc<Track>, mut stream: MeteredStream<S>) {
    let id = stream.id().clone();
    eprintln!("⏺ stream {id} opened: {}", track.slug);
    let period = Duration::from_secs(1) * PACE_DENOMINATOR / PACE_NUMERATOR;
    let mut pace = tokio::time::interval(period);
    // After a pause for a slow refill, send the seconds already due at once:
    // the player's buffer drained while the stream waited, and each second
    // is still metered and paid for.
    pace.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
    for second in track.audio.chunks(track.bytes_per_second) {
        pace.tick().await;
        match stream.send_bytes(second, 1).await {
            Ok(SendStatus::Delivered) => {}
            Ok(SendStatus::Ended(end)) => {
                eprintln!(
                    "⏺ stream {id} ended early ({:?}): {} chunks, {} charged",
                    end.reason, end.chunks_purchased, end.total_charged
                );
                return;
            }
            Err(error) => {
                eprintln!("⏺ stream {id} failed: {error}");
                return;
            }
        }
    }
    let end = stream.end().await;
    eprintln!(
        "⏺ stream {id} ended ({:?}): {} chunks, {} charged",
        end.reason, end.chunks_purchased, end.total_charged
    );
}

/// Claim and settle vouchers out of band: `claim` advances each channel's
/// on-chain watermark, `settle` pays the claimed amount to the recipient.
fn spawn_claimer(pay: &PayKit) {
    let Some(batch) = pay.x402_batch().cloned() else {
        return;
    };
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(CLAIM_INTERVAL);
        tick.tick().await;
        loop {
            tick.tick().await;
            let channels: Vec<String> = match batch.store().list_channels().await {
                Ok(states) => states.into_iter().map(|state| state.channel_id).collect(),
                Err(error) => {
                    eprintln!("⏺ claimer: listing channels failed: {error}");
                    continue;
                }
            };
            if channels.is_empty() {
                continue;
            }
            match batch.claim(&channels).await {
                Ok(signatures) if signatures.is_empty() => continue,
                Ok(signatures) => eprintln!("⏺ claimer: claimed {}", signatures.len()),
                Err(error) => {
                    eprintln!("⏺ claimer: claim failed: {error}");
                    continue;
                }
            }
            match batch.settle(&channels).await {
                Ok(signatures) => eprintln!("⏺ claimer: settled {}", signatures.len()),
                Err(error) => eprintln!("⏺ claimer: settle failed: {error}"),
            }
        }
    });
}

fn print_banner(gate: &MediaCommand, tracks: &[Arc<Track>], price: &str, recipient: &str) {
    let per = gate.per;
    let host = gate.bind.replace("0.0.0.0", "127.0.0.1");
    eprintln!("⏺ sandbox — localnet only; mainnet stablecoins cannot move");
    eprintln!(
        "⏺ selling {} track(s) at {price} USDC per {per} s, paid to {recipient}",
        tracks.len()
    );
    for track in tracks {
        let chunks = (track.seconds() as u64).div_ceil(per);
        eprintln!(
            "  http://{host}/{}  ({} s, {} USDC, {})",
            track.slug,
            track.seconds(),
            crate::commands::format_stablecoin_amount(chunks.saturating_mul(gate.price)),
            track.title
        );
    }
    if let Some(first) = tracks.first() {
        eprintln!("⏺ play: pay --sandbox mpv http://{host}/{}", first.slug);
    }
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
