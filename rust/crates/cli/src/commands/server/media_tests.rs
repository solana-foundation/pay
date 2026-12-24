use std::sync::Arc;

use base64::Engine as _;
use clap::Parser;
use futures_util::FutureExt as _;
use pay_kit::x402::client::stream::{DataEncoding, StreamClient, StreamError, StreamLimits};
use pay_kit::x402::protocol::stream::{EndReason, PaymentRequiredFrame, ResumeTarget};

use super::*;
use crate::commands::stream_test_support::{FakePayer, WalletPayer, fake_stream_route, serve_app};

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

const BYTES_PER_SECOND: usize = 4_000;

/// `seconds` of audio, no two of them alike.
fn tone(seconds: usize) -> Arc<Track> {
    let audio = (0..seconds * BYTES_PER_SECOND).map(|i| (i % 253) as u8);
    Arc::new(Track {
        slug: "tone".into(),
        title: "tone.mp3".into(),
        audio: Arc::new(audio.collect()),
        bytes_per_second: BYTES_PER_SECOND,
    })
}

/// Serve `track` as the gate does, on a scheme without a chain.
async fn gate(track: Arc<Track>, arguments: &[&str]) -> String {
    let command = parse(&[&["media", "tone.mp3"], arguments].concat()).unwrap();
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
    serve_app(app).await
}

fn limits(max_chunks: u64) -> StreamLimits {
    StreamLimits {
        max_chunks: Some(max_chunks),
        max_total: Some(1_000_000),
    }
}

/// Smoke test of the media route: the real track loader's output, router,
/// and paced producer, behind pay-kit's metered stream controller (with a
/// chainless scheme), bought by pay's stream client.
#[tokio::test(flavor = "multi_thread")]
async fn the_media_route_streams_a_track_by_the_second() {
    let track = tone(3);
    let audio = track.audio.clone();
    let base = gate(track, &[]).await;

    let index = reqwest::get(format!("{base}/")).await.unwrap();
    assert_eq!(index.status(), reqwest::StatusCode::OK, "the index is free");
    assert_eq!(index.text().await.unwrap(), "/tone\t3 s\ttone.mp3\n");
    let unknown = reqwest::get(format!("{base}/other")).await.unwrap();
    assert_eq!(unknown.status(), reqwest::StatusCode::NOT_FOUND);
    let unpaid = reqwest::get(format!("{base}/tone")).await.unwrap();
    assert_eq!(unpaid.status(), reqwest::StatusCode::PAYMENT_REQUIRED);

    let mut output = Vec::new();
    let started = std::time::Instant::now();
    let summary = tokio::time::timeout(
        Duration::from_secs(20),
        pay_core::client::stream::run_stream(
            &format!("{base}/tone"),
            &mut FakePayer,
            limits(10),
            &mut output,
        ),
    )
    .await
    .expect("the track finishes")
    .expect("the stream succeeds");
    assert_eq!(output, *audio);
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

/// The terms of the unpaid answer at `url`.
async fn challenge(url: &str) -> PaymentRequiredFrame {
    let response = reqwest::get(url).await.unwrap();
    let frame = &response.headers()[pay_kit::x402::PAYMENT_REQUIRED_HEADER];
    let frame = base64::engine::general_purpose::STANDARD.decode(frame);
    serde_json::from_slice(&frame.unwrap()).unwrap()
}

/// A listener who stopped after two chunks hears them again free, then pays
/// for the rest only.
#[tokio::test(flavor = "multi_thread")]
async fn a_listener_who_is_back_gets_the_same_seconds_and_buys_the_rest() {
    let wallet = pay_kit::x402::solana_keychain::MemorySigner::from_bytes(
        &ed25519_dalek::SigningKey::from_bytes(&[7; 32]).to_keypair_bytes(),
    )
    .unwrap();
    let mut payer = WalletPayer {
        address: pay_kit::x402::solana_keychain::SolanaSigner::pubkey(&wallet).to_string(),
        granted: None,
    };
    let track = tone(5);
    let audio = track.audio.clone();
    let url = format!("{}/tone", gate(track, &[]).await);

    let client = StreamClient::new(limits(2), DataEncoding::Base64).unwrap();
    let mut heard = Vec::new();
    let stopped = client.run(&url, &mut payer, &mut heard).await;
    assert!(stopped.is_err(), "the budget ends before the track");
    assert_eq!(heard, audio[..heard.len()]);
    let granted = payer.granted.clone().expect("two chunks are paid");
    assert_eq!(granted.units, 4);

    // From the second second on: a player can also come back midway.
    let target = ResumeTarget {
        id: granted.id,
        from: 1,
    };
    let client = StreamClient::new(limits(10), DataEncoding::Base64).unwrap();
    let mut rest = Vec::new();
    // The gate may still be closing the first connection.
    let summary = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let frame = challenge(&url).await;
            let resumed = client
                .resume(&url, &frame, &target, &wallet, &mut payer, &mut rest)
                .await;
            match resumed {
                Err(StreamError::ReplayBusy) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                result => break result.unwrap(),
            }
        }
    })
    .await
    .expect("the stream is free soon after its listener left");
    assert_eq!(rest, audio[BYTES_PER_SECOND..]);
    let end = summary.end.expect("the server ended the stream");
    assert_eq!(end.reason, EndReason::Complete);
    assert_eq!(end.units_delivered, 4);
    assert_eq!(end.chunks_purchased, 1, "only the fifth second is new");
}

/// Everything a listener who leaves had paid for stays paid; nothing more is.
#[tokio::test(flavor = "multi_thread")]
async fn a_track_stops_with_its_last_paid_chunk() {
    let track = tone(20);
    let url = format!("{}/tone", gate(track.clone(), &["--per", "1s"]).await);
    let client = StreamClient::new(limits(2), DataEncoding::Base64).unwrap();
    let mut heard = Vec::new();
    let stopped = client.run(&url, &mut FakePayer, &mut heard).await;
    assert!(stopped.is_err());
    assert!(heard.len() <= 2 * BYTES_PER_SECOND, "{}", heard.len());
}

#[test]
fn a_taken_port_is_reported_before_any_work() {
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let bind = taken.local_addr().unwrap().to_string();
    let error = probe_bind(&bind).unwrap_err().to_string();
    assert!(error.contains("already in use"), "{error}");
    probe_bind("127.0.0.1:0").expect("a free port");
    let error = probe_bind("nowhere").unwrap_err().to_string();
    assert!(error.contains("cannot bind nowhere"), "{error}");
}

#[test]
fn the_gate_refuses_to_run_outside_the_sandbox() {
    let command = parse(&["media", "missing.mp3"]).unwrap();
    let refused = command.run(None, None, false, false).unwrap_err();
    assert!(refused.to_string().contains("pay --sandbox gate media"));
}

#[test]
fn too_many_tracks_are_refused() {
    let song = PathBuf::from("song.mp3");
    let most = collect_files(&vec![song.clone(); TRACKS_MAX]).unwrap();
    assert_eq!(most.len(), TRACKS_MAX);
    assert!(collect_files(&vec![song; TRACKS_MAX + 1]).is_err());
}

mod loading {
    use super::*;

    fn mp3(path: &Path) {
        let mut bytes = FRAME_128K.to_vec();
        bytes.resize(16_000, 0x55);
        std::fs::write(path, bytes).unwrap();
    }

    fn no_encoder() -> Encoder {
        Encoder {
            program: "no-such-encoder".into(),
            timeout: TRANSCODE_TIMEOUT,
        }
    }

    #[test]
    fn files_of_one_name_get_paths_of_their_own() {
        let directory = tempfile::tempdir().unwrap();
        let files = ["a", "b"].map(|album| {
            let album = directory.path().join(album);
            std::fs::create_dir(&album).unwrap();
            let file = album.join("Intro.mp3");
            mp3(&file);
            file
        });
        // MP3s are served as they are: no encoder is needed.
        let tracks = load_tracks(&files, directory.path(), &no_encoder()).unwrap();
        let slugs: Vec<_> = tracks.iter().map(|track| track.slug.as_str()).collect();
        assert_eq!(slugs, ["intro", "intro-2"]);
        assert_eq!(tracks[0].seconds(), 1);
    }

    #[test]
    fn a_missing_ffmpeg_says_what_to_do() {
        let directory = tempfile::tempdir().unwrap();
        let files = [directory.path().join("song.flac")];
        let error = load_tracks(&files, directory.path(), &no_encoder());
        let error = error.err().expect("no encoder").to_string();
        assert!(error.contains("needs ffmpeg on PATH"), "{error}");
        assert!(error.contains("song.flac"), "{error}");
    }

    #[cfg(unix)]
    fn script(directory: &Path, body: &str, timeout: Duration) -> Encoder {
        use std::os::unix::fs::PermissionsExt as _;
        let program = directory.join("encoder");
        std::fs::write(&program, format!("#!/bin/sh\n{body}\n")).unwrap();
        let runnable = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(&program, runnable).unwrap();
        Encoder { program, timeout }
    }

    #[cfg(unix)]
    #[test]
    fn other_audio_is_converted_and_keeps_its_name() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("My Song.flac");
        mp3(&source);
        // Copies its input (after `-i`) to its last argument.
        let copy = "for last; do :; done; cp \"$6\" \"$last\"";
        let encoder = script(directory.path(), copy, TRANSCODE_TIMEOUT);
        let tracks = load_tracks(&[source], directory.path(), &encoder).unwrap();
        assert_eq!(
            (&*tracks[0].slug, &*tracks[0].title),
            ("my-song", "My Song")
        );
        assert_eq!(tracks[0].bytes_per_second, 16_000);
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_conversion_names_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let encoder = script(directory.path(), "exit 2", TRANSCODE_TIMEOUT);
        let output = directory.path().join("out.mp3");
        let error = encoder.transcode(Path::new("song.flac"), &output);
        let error = error.unwrap_err().to_string();
        assert!(error.contains("could not transcode song.flac"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn a_stuck_conversion_is_stopped() {
        let directory = tempfile::tempdir().unwrap();
        let encoder = script(directory.path(), "exec sleep 60", Duration::ZERO);
        let output = directory.path().join("out.mp3");
        let started = std::time::Instant::now();
        let error = encoder.transcode(Path::new("song.flac"), &output);
        let error = error.unwrap_err().to_string();
        assert!(error.contains("took longer than"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(30), "it was killed");
    }

    #[test]
    fn an_oversized_track_is_not_read() {
        let directory = tempfile::tempdir().unwrap();
        let huge = directory.path().join("huge.mp3");
        // Sparse: it takes no space on disk.
        let file = std::fs::File::create(&huge).unwrap();
        file.set_len(TRACK_BYTES_MAX + 1).unwrap();
        let error = load_mp3(&huge, &huge, "huge".into());
        let error = error.err().expect("too large").to_string();
        assert!(error.contains("larger than"), "{error}");
    }

    /// The tag's stated size is the file's word; it may point past the end.
    #[test]
    fn a_tag_longer_than_its_file_is_not_audio() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("cut.mp3");
        std::fs::write(&path, [b'I', b'D', b'3', 4, 0, 0, 127, 127, 127, 127]).unwrap();
        assert!(load_mp3(&path, &path, "cut".into()).is_err());
        assert_eq!(id3v2_length(b"ID3"), 0, "too short to be a tag");
        let with_footer = [b'I', b'D', b'3', 4, 0, 0x10, 0, 0, 1, 0];
        assert_eq!(id3v2_length(&with_footer), 10 + 128 + 10);
    }
}

#[test]
fn a_payout_is_what_the_claimed_channels_gained() {
    let paid = |channels: &[(&str, u64)]| -> PaidOut {
        channels
            .iter()
            .map(|(channel, paid)| (channel.to_string(), *paid))
            .collect()
    };
    let before = paid(&[("a", 1_000), ("b", 0), ("gone", 500)]);
    let after = paid(&[("a", 4_000), ("b", 2_000), ("new", 9_000)]);
    assert_eq!(amount_between(&before, &after), 5_000);
    assert_eq!(amount_between(&after, &before), 0, "never negative");
    assert_eq!(amount_between(&PaidOut::new(), &after), 0);
    let most = paid(&[("a", u64::MAX), ("b", u64::MAX)]);
    let least = paid(&[("a", 0), ("b", 0)]);
    assert_eq!(amount_between(&least, &most), u64::MAX, "saturates");
}
