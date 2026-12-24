use clap::Parser;

use super::*;

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: TestCommand,
}

#[derive(clap::Subcommand)]
enum TestCommand {
    Mpv(PlayerCommand),
    Play(PlayCommand),
}

fn parse(args: &[&str]) -> Result<TestCommand, clap::Error> {
    Cli::try_parse_from(std::iter::once("pay").chain(args.iter().copied())).map(|cli| cli.command)
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| value.to_string()).collect()
}

#[test]
fn player_commands_pass_everything_after_the_url_to_the_player() {
    let TestCommand::Mpv(command) = parse(&[
        "mpv",
        "--budget",
        "0.05",
        "https://host/song",
        "--no-video",
        "--volume=50",
    ])
    .unwrap() else {
        panic!("mpv expected");
    };
    assert_eq!(command.budget, Some(50_000));
    let (url, player_args) = command.url_and_player_args().unwrap();
    assert_eq!(url, "https://host/song");
    assert_eq!(player_args, strings(&["--no-video", "--volume=50"]));
    // After the URL, even pay's own flags belong to the player.
    let TestCommand::Mpv(command) = parse(&["mpv", "https://host/song", "--budget", "1"]).unwrap()
    else {
        panic!("mpv expected");
    };
    assert_eq!(command.budget, None);
    let (_, player_args) = command.url_and_player_args().unwrap();
    assert_eq!(player_args, strings(&["--budget", "1"]));
    // A flag pay does not know, before the URL, is not a URL.
    let TestCommand::Mpv(command) = parse(&["mpv", "-fs", "https://host/song"]).unwrap() else {
        panic!("mpv expected");
    };
    assert!(command.url_and_player_args().is_err());
    assert!(parse(&["mpv", "--budget", "0", "https://host/song"]).is_err());
    assert!(parse(&["mpv"]).is_err(), "the URL is required");
}

#[test]
fn play_takes_the_player_after_a_double_dash() {
    let TestCommand::Play(command) = parse(&[
        "play",
        "https://host/song",
        "--",
        "ffplay",
        "-nodisp",
        "{url}",
    ])
    .unwrap() else {
        panic!("play expected");
    };
    assert_eq!(command.url, "https://host/song");
    assert_eq!(command.command, strings(&["ffplay", "-nodisp", "{url}"]));
    assert!(
        parse(&["play", "https://host/song"]).is_err(),
        "a player is required"
    );
}

#[test]
fn known_players_read_their_standard_input_last() {
    let launch = player_launch(Player::Ffplay, &strings(&["-nodisp"]));
    assert_eq!(
        launch,
        Launch {
            program: "ffplay".into(),
            args: strings(&["-nodisp", "pipe:0"]),
        }
    );
    assert_eq!(player_launch(Player::Vlc, &[]).program, "vlc");
    assert_eq!(
        player_launch(Player::Mpv, &strings(&["--cache-secs=60"])).args,
        strings(&["--cache-secs=10", "--cache-secs=60", "fd://0"]),
        "the user's own setting comes last and wins"
    );
}

#[test]
fn play_substitutes_the_placeholder_and_requires_it() {
    let launch = command_launch(
        &strings(&["mpv", "--title=x", "{url}", "--input={url}#t"]),
        "http://l/t",
    )
    .unwrap();
    assert_eq!(launch.program, "mpv");
    assert_eq!(
        launch.args,
        strings(&["--title=x", "http://l/t", "--input=http://l/t#t"])
    );
    assert!(command_launch(&strings(&["mpv", "song"]), "u").is_err());
    assert!(command_launch(&strings(&["{url}", "x"]), "u").is_err());
    assert!(command_launch(&[], "u").is_err());
    let long = vec!["{url}".to_string(); PLAYER_ARGS_MAX + 1];
    assert!(command_launch(&[vec!["mpv".to_string()], long].concat(), "u").is_err());
}

#[test]
fn curl_gets_the_local_url_in_place_of_the_stream_url() {
    let args = strings(&["-sS", "-o", "song.mp3", "https://host/song"]);
    assert_eq!(
        replace_url_arg(&args, "https://host/song", "http://l/t").unwrap(),
        strings(&["-sS", "-o", "song.mp3", "http://l/t"])
    );
    assert!(replace_url_arg(&args, "https://host/other", "http://l/t").is_err());
}

fn summary(reason: Option<&str>) -> StreamSummary {
    let end = reason.map(|reason| {
        serde_json::from_value(serde_json::json!({
            "chunksPurchased": 3, "unitsDelivered": 5, "totalCharged": "3000", "reason": reason,
        }))
        .unwrap()
    });
    StreamSummary {
        end,
        payments_sent: 4,
        ..StreamSummary::default()
    }
}

const USDC: &str = "4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU";

mod starting {
    use super::*;

    fn gone() -> pay_core::Error {
        pay_core::Error::ReplayGone("it is too late")
    }

    #[test]
    fn a_play_that_opens_is_asked_for_once() {
        let mut asked = Vec::new();
        let opened = replay_or_start_over(|replay| {
            asked.push(replay);
            Ok("music")
        });
        assert_eq!(opened.unwrap(), "music");
        assert_eq!(asked, [Replay::Wanted]);
    }

    #[test]
    fn an_expired_replay_starts_over_without_it() {
        let mut asked = Vec::new();
        let opened = replay_or_start_over(|replay| {
            asked.push(replay);
            match replay {
                Replay::Wanted => Err(gone()),
                Replay::Skipped => Ok("music"),
            }
        });
        assert_eq!(opened.unwrap(), "music");
        assert_eq!(asked, [Replay::Wanted, Replay::Skipped]);
    }

    #[test]
    fn it_starts_over_once_and_for_nothing_else() {
        let mut asked = 0;
        let always_gone = replay_or_start_over(|_| -> pay_core::Result<()> {
            asked += 1;
            Err(gone())
        });
        assert!(always_gone.is_err());
        assert_eq!(asked, 2);

        let mut asked = 0;
        let refused = replay_or_start_over(|_| -> pay_core::Result<()> {
            asked += 1;
            Err(pay_core::Error::PaymentRejected("no".into()))
        });
        assert!(matches!(refused, Err(pay_core::Error::PaymentRejected(_))));
        assert_eq!(asked, 1, "paying in full needs a reason");
    }
}

mod telling {
    use super::*;

    #[test]
    fn every_outcome_reads_differently() {
        let told = |outcome: Option<StreamOutcome>| describe_outcome(outcome.as_ref(), USDC);
        let ended = told(Some(StreamOutcome::Ended(summary(Some("complete")))));
        assert_eq!(
            ended,
            "Stream ended (Complete): 3 chunks, 5 units, 0.003 USDC charged."
        );
        let failed = told(Some(StreamOutcome::Failed("no funds".into())));
        assert_eq!(failed, "The stream failed: no funds");
        let stories = std::collections::HashSet::from([
            ended,
            failed,
            told(None),
            told(Some(StreamOutcome::Closed)),
            told(Some(StreamOutcome::Stopped)),
        ]);
        assert_eq!(stories.len(), 5);
    }

    #[test]
    fn a_stream_cut_short_still_says_what_was_paid() {
        let told = describe_summary(&summary(None), USDC);
        assert_eq!(told, "Stream ended without a summary after 4 payments.");
    }

    #[test]
    fn a_closed_pipe_is_a_normal_end_of_a_fetch() {
        let io = |kind: std::io::ErrorKind| Err(pay_core::Error::Io(kind.into()));
        let closed = describe_fetch(io(std::io::ErrorKind::BrokenPipe), USDC);
        assert!(closed.unwrap().contains("output closed"));
        let full = describe_fetch(io(std::io::ErrorKind::StorageFull), USDC);
        assert!(matches!(full, Err(pay_core::Error::Io(_))));
        assert!(describe_fetch(Ok(summary(Some("complete"))), USDC).is_ok());
    }

    #[test]
    fn the_time_left_to_replay_is_never_overstated() {
        let mut paid = plan::tests::paid(4);
        paid.replay.expires_at = 10_000;
        for (left, expected) in [
            (-5, "0 seconds"),
            (119, "119 seconds"),
            (120, "2 minutes"),
            (299, "4 minutes"),
            (7_199, "119 minutes"),
            (7_201, "2 hours"),
        ] {
            let line = describe_replay(&paid, 10_000 - left);
            assert!(line.contains(expected), "{line}");
        }
    }
}

/// Real child processes, fed by a job that needs no payment.
#[cfg(unix)]
mod running {
    use tokio::io::AsyncWriteExt as _;

    use super::*;

    fn playing(streams: &std::path::Path) -> Playing {
        let job: StreamJob = Box::new(|mut pipe| {
            async move {
                pipe.write_all(b"music").await?;
                Ok(summary(Some("complete")))
            }
            .boxed()
        });
        let runtime = tokio::runtime::Runtime::new().unwrap();
        Playing {
            runtime,
            job,
            asset: USDC.into(),
            receipts: Receipts {
                url: "http://host/song".into(),
                streams: PaidStreams::at(streams.into()),
            },
        }
    }

    fn shell(script: &str, argument: &str) -> Launch {
        Launch {
            program: "sh".into(),
            args: strings(&["-c", script, "sh", argument]),
        }
    }

    #[test]
    fn a_player_gets_the_music_and_its_exit_code_is_ours() {
        let directory = tempfile::tempdir().unwrap();
        let heard = directory.path().join("heard");
        let launch = shell("cat > \"$1\"; exit 3", heard.to_str().unwrap());
        let code = play_in(&launch, playing(directory.path())).unwrap();
        assert_eq!(code, 3);
        assert_eq!(std::fs::read(heard).unwrap(), b"music");
    }

    #[test]
    fn a_player_killed_by_a_signal_failed() {
        let directory = tempfile::tempdir().unwrap();
        let launch = shell("kill -9 $$", "");
        let code = play_in(&launch, playing(directory.path())).unwrap();
        assert_eq!(code, 1);
    }

    #[test]
    fn a_player_that_is_not_installed_is_named() {
        let directory = tempfile::tempdir().unwrap();
        let launch = Launch {
            program: "no-such-player".into(),
            args: vec![],
        };
        let missing = |result: pay_core::Result<i32>| {
            let Err(pay_core::Error::CommandNotFound { cmd }) = result else {
                panic!("not a missing command");
            };
            assert_eq!(cmd, "no-such-player");
        };
        missing(play_in(&launch, playing(directory.path())));
        missing(play(playing(directory.path()), |_| Ok(launch)));
    }

    #[test]
    fn any_program_gets_the_loopback_url() {
        let directory = tempfile::tempdir().unwrap();
        let play =
            |test: &str| play(playing(directory.path()), |url| Ok(shell(test, url))).unwrap();
        assert_eq!(play("case $1 in http://127.0.0.1:*) exit 7;; esac"), 7);
    }

    #[test]
    fn a_bad_command_line_stops_the_stream() {
        let directory = tempfile::tempdir().unwrap();
        let refused = play(playing(directory.path()), |url| command_launch(&[], url));
        assert!(matches!(
            refused,
            Err(pay_core::Error::RequestValidation(_))
        ));
    }
}
