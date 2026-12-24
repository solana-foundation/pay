use std::sync::Arc;

use clap::Parser;
use futures_util::FutureExt as _;
use pay_kit::x402::client::stream::StreamLimits;
use pay_kit::x402::protocol::stream::EndReason;

use super::*;
use crate::commands::stream_test_support::{FakePayer, fake_stream_route, serve_app};

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Gate,
}

#[derive(clap::Subcommand)]
enum Gate {
    Media(MediaCommand),
}

fn parse(args: &[&str]) -> Result<MediaCommand, clap::Error> {
    Cli::try_parse_from(std::iter::once("gate").chain(args.iter().copied())).map(|cli| {
        let Gate::Media(command) = cli.command;
        command
    })
}

/// An MPEG-1 Layer III frame header at 128 kbps.
const FRAME_128K: [u8; 4] = [0xFF, 0xFB, 0x90, 0x00];

#[test]
fn arguments_have_metered_defaults() {
    let command = parse(&["media", "song.m4a"]).unwrap();
    assert_eq!(command.paths, vec![PathBuf::from("song.m4a")]);
    assert_eq!(command.price, 1_000);
    assert_eq!(command.per, 2);
    assert_eq!(command.refill_at, 1);
    assert_eq!(command.bind, DEFAULT_BIND);
    assert!(!command.sandbox && !command.tailnet);
    assert!(command.stream_config(None).is_ok());
}

#[test]
fn arguments_override_price_chunking_and_bind() {
    let command = parse(&[
        "media",
        "a.mp3",
        "music/",
        "--price",
        "0.002",
        "--per",
        "4s",
        "--refill-at",
        "3",
        "--bind",
        "0.0.0.0:9000",
        "--sandbox",
    ])
    .unwrap();
    assert_eq!(command.paths.len(), 2);
    assert_eq!(command.price, 2_000);
    assert_eq!((command.per, command.refill_at), (4, 3));
    assert_eq!(command.bind, "0.0.0.0:9000");
    assert!(command.sandbox);
    assert!(parse(&["media"]).is_err(), "a file is required");
    assert!(parse(&["media", "a.mp3", "--per", "0s"]).is_err());
    assert!(parse(&["media", "a.mp3", "--price", "0"]).is_err());
}

#[test]
fn chunking_and_price_are_validated() {
    let too_early = parse(&["media", "a.mp3", "--per", "4s", "--refill-at", "1s"]).unwrap();
    assert!(
        too_early.stream_config(None).is_err(),
        "below half of --per"
    );
    let too_late = parse(&["media", "a.mp3", "--per", "2s", "--refill-at", "3s"]).unwrap();
    assert!(too_late.stream_config(None).is_err(), "past the chunk");
    let pricey = parse(&["media", "a.mp3", "--price", "2"]).unwrap();
    assert!(pricey.stream_config(None).is_err());
    let long = parse(&["media", "a.mp3", "--per", "7200s", "--refill-at", "7200"]).unwrap();
    assert!(long.stream_config(None).is_err());
}

#[test]
fn seconds_parse_with_or_without_a_suffix() {
    assert_eq!(parse_seconds("2s"), Ok(2));
    assert_eq!(parse_seconds(" 90 "), Ok(90));
    assert!(parse_seconds("0").is_err());
    assert!(parse_seconds("1m").is_err());
    assert!(parse_seconds("-1s").is_err());
}

#[test]
fn replay_windows_parse_and_reach_the_offer() {
    let window = |seconds| ReplayFor::Window(ReplayWindow::new(seconds).unwrap());
    for (input, expected) in [
        ("0", ReplayFor::Never),
        ("0h", ReplayFor::Never),
        ("90s", window(90)),
        ("90", window(90)),
        ("5m", window(300)),
        ("24h", window(86_400)),
    ] {
        assert_eq!(parse_replay_window(input), Ok(expected), "{input}");
    }
    for bad in [
        "",
        "m",
        "-5m",
        "5d",
        "1.5h",
        "9000h",
        "18446744073709551615h",
        "5é",
    ] {
        assert!(parse_replay_window(bad).is_err(), "{bad}");
    }
    let config = |args: &[&str]| parse(args).unwrap().stream_config(None).unwrap();
    let default = config(&["media", "a.mp3"]);
    assert_eq!(default.replay().map(|window| window.seconds()), Some(300));
    let never = config(&["media", "a.mp3", "--replay-for", "0"]);
    assert_eq!(never.replay(), None);
}

#[test]
fn formats_are_read_from_the_extension() {
    assert_eq!(
        SourceFormat::of(Path::new("a.MP3")),
        Some(SourceFormat::Mp3)
    );
    assert_eq!(
        SourceFormat::of(Path::new("a.m4a")),
        Some(SourceFormat::Transcode)
    );
    assert_eq!(
        SourceFormat::of(Path::new("a.flac")),
        Some(SourceFormat::Transcode)
    );
    assert_eq!(SourceFormat::of(Path::new("cover.jpg")), None);
    assert_eq!(SourceFormat::of(Path::new("README")), None);
}

#[test]
fn slugs_are_path_safe_and_unique() {
    assert_eq!(slugify(Path::new("/m/My Song (Live).m4a")), "my-song-live");
    assert_eq!(slugify(Path::new("--.mp3")), "track");
    assert_eq!(slugify(Path::new("Été.mp3")), "t");
    assert!(slugify(Path::new(&format!("{}.mp3", "a".repeat(200)))).len() <= SLUG_LENGTH_MAX);
    assert_eq!(unique_slug("song", &[]), "song");
    assert_eq!(unique_slug("song", &["song", "song-2"]), "song-3");
}

#[test]
fn titles_drop_the_extension_and_a_downloaded_video_id() {
    let named = |name: &str| title(Path::new(name));
    assert_eq!(
        named("/m/Artist - Song (Official Video) [a1B2c3D4_-x].m4a"),
        "Artist - Song (Official Video)"
    );
    assert_eq!(named("Song [Live].mp3"), "Song [Live]");
    assert_eq!(named("Song [Remastered!].mp3"), "Song [Remastered!]");
    assert_eq!(named("[a1B2c3D4_-x].mp3"), "[a1B2c3D4_-x]");
    assert_eq!(named("a\u{1b}[2Jb.mp3"), "a[2Jb");
}

#[test]
fn receipts_open_where_the_settlement_can_be_found() {
    assert_eq!(
        receipt_url("sig", pay_core::config::SANDBOX_RPC_URL),
        "https://pay.sh/receipt/sig?network=sandbox"
    );
    let local = receipt_url("sig", "http://127.0.0.1:8899");
    assert!(local.starts_with("https://explorer.solana.com/tx/sig?cluster=custom"));
    assert!(local.contains("127.0.0.1"));
}

/// The watcher's line lasts from the paid GET until the body ends, and a
/// client cannot name someone else's.
#[tokio::test]
async fn only_a_paid_open_is_watched() {
    let screen = Arc::new(MediaScreen::new(ScreenMode::Lines, Receipts::Shown));
    let song = Arc::new(Track {
        slug: "song".into(),
        title: "Song".into(),
        audio: Arc::new(vec![0; 4]),
        bytes_per_second: 1,
    });
    let echo = |headers: HeaderMap| async move { format!("{:?}", opening_id(&headers)) };
    let route = get(echo)
        .post(echo)
        .layer(from_fn_with_state((screen.clone(), song), watch_opening));
    let base = serve_app(Router::new().route("/song", route)).await;
    for (method, is_paid, seen) in [
        (Method::GET, false, "None"),
        (Method::POST, true, "None"),
        (Method::GET, true, "Some(1)"),
        (Method::GET, true, "Some(2)"),
    ] {
        let mut request = reqwest::Client::new()
            .request(method, format!("{base}/song"))
            .header(OPENING_HEADER, "7");
        if is_paid {
            request = request.header(pay_kit::x402::PAYMENT_SIGNATURE_HEADER, "x");
        }
        let body = request.send().await.unwrap().text().await.unwrap();
        assert_eq!(body, seen);
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while screen.openings_count() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a line ends with its response body");
}

#[test]
fn directories_expand_to_their_audio_files_in_order() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["b.mp3", "a.m4a", "cover.jpg"] {
        std::fs::write(dir.path().join(name), b"x").unwrap();
    }
    let files = collect_files(&[dir.path().to_path_buf()]).unwrap();
    let names: Vec<_> = files
        .iter()
        .map(|file| file.file_name().unwrap().to_str().unwrap())
        .collect();
    assert_eq!(names, ["a.m4a", "b.mp3"]);
    assert!(collect_files(&[dir.path().join("cover.jpg")]).is_err());
    let empty = tempfile::tempdir().unwrap();
    assert!(collect_files(&[empty.path().to_path_buf()]).is_err());
}

#[test]
fn mp3_tracks_drop_their_tag_and_meter_by_bitrate() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("Tone.mp3");
    let tag = [b'I', b'D', b'3', 4, 0, 0, 0, 0, 0, 5];
    let mut bytes = tag.to_vec();
    bytes.extend([0xAA; 5]);
    bytes.extend(FRAME_128K);
    bytes.resize(bytes.len() + 32_000, 0x55);
    std::fs::write(&path, &bytes).unwrap();

    assert_eq!(id3v2_length(&bytes), 15);
    let track = load_mp3(&path, &path, "tone".into()).unwrap();
    assert_eq!(track.bytes_per_second, 16_000);
    assert_eq!(&track.audio[..4], FRAME_128K);
    assert_eq!(track.audio.len(), bytes.len() - 15);
    assert_eq!(track.seconds(), 3);
    assert_eq!(track.title, "Tone");

    let not_audio = dir.path().join("fake.mp3");
    std::fs::write(&not_audio, b"not an mp3").unwrap();
    assert!(load_mp3(&not_audio, &not_audio, "fake".into()).is_err());
}

#[test]
fn mpeg2_frames_use_their_own_bitrate_table() {
    // MPEG-2 Layer III, bitrate index 8 = 64 kbps.
    assert_eq!(mp3_bitrate_kbps(&[0x00, 0xFF, 0xF3, 0x80, 0x00]), Some(64));
    assert_eq!(
        mp3_bitrate_kbps(&[0xFF, 0xFB, 0xF0, 0x00]),
        None,
        "bad index"
    );
    assert_eq!(mp3_bitrate_kbps(b""), None);
}

/// Smoke test of the media route: the real track loader's output, router,
/// and paced producer, behind pay-kit's metered stream controller (with a
/// chainless scheme), bought by pay's stream client.
#[tokio::test(flavor = "multi_thread")]
async fn the_media_route_streams_a_track_by_the_second() {
    const BYTES_PER_SECOND: usize = 4_000;
    let audio: Vec<u8> = FRAME_128K
        .iter()
        .copied()
        .chain((0..3 * BYTES_PER_SECOND - 4).map(|i| (i % 253) as u8))
        .collect();
    let track = Arc::new(Track {
        slug: "tone".into(),
        title: "tone.mp3".into(),
        audio: Arc::new(audio.clone()),
        bytes_per_second: BYTES_PER_SECOND,
    });
    let command = parse(&["media", "tone.mp3"]).unwrap();
    let config = command.stream_config(Some(track.seconds() as u64)).unwrap();
    let pricing = Pricing {
        price_per_chunk: command.price,
        seconds_per_chunk: command.per,
    };
    let screen = Arc::new(MediaScreen::new(ScreenMode::Lines, Receipts::Shown));
    let app = media_router(&[track], |track| {
        let shown = screen.clone();
        let producer =
            Arc::new(move |stream| play(track.clone(), stream, shown.clone(), pricing).boxed());
        Ok(fake_stream_route(config.clone(), producer))
    })
    .unwrap();
    let base = serve_app(app).await;

    let index = reqwest::get(format!("{base}/")).await.unwrap();
    assert_eq!(index.status(), reqwest::StatusCode::OK, "the index is free");
    assert_eq!(index.text().await.unwrap(), "/tone\t3 s\ttone.mp3\n");
    let unknown = reqwest::get(format!("{base}/other")).await.unwrap();
    assert_eq!(unknown.status(), reqwest::StatusCode::NOT_FOUND);
    let unpaid = reqwest::get(format!("{base}/tone")).await.unwrap();
    assert_eq!(unpaid.status(), reqwest::StatusCode::PAYMENT_REQUIRED);

    let limits = StreamLimits {
        max_chunks: Some(10),
        max_total: Some(1_000_000),
    };
    let mut output = Vec::new();
    let started = std::time::Instant::now();
    let summary = tokio::time::timeout(
        Duration::from_secs(20),
        pay_core::client::stream::run_stream(
            &format!("{base}/tone"),
            &mut FakePayer,
            limits,
            &mut output,
        ),
    )
    .await
    .expect("the track finishes")
    .expect("the stream succeeds");
    assert_eq!(output, audio);
    let end = summary.end.expect("the server ended the stream");
    assert_eq!(end.reason, EndReason::Complete);
    assert_eq!(end.units_delivered, 3);
    assert_eq!(end.chunks_purchased, 2, "three seconds at two per chunk");
    // Three seconds paced at 1.25x take about 2.4 s; never all at once.
    assert!(
        started.elapsed() >= Duration::from_millis(1_500),
        "{:?}",
        started.elapsed()
    );
}
