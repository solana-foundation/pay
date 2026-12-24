use pay_kit::x402::protocol::stream::{EndReason, StreamEnd};

use super::*;

/// `text` without its colors and hyperlinks.
pub(crate) fn plain(text: &str) -> String {
    let mut shown = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('\u{1b}') {
        shown.push_str(&rest[..start]);
        let escape = &rest[start..];
        let end = if escape.starts_with("\u{1b}]") {
            escape.find("\u{1b}\\").expect("a closed hyperlink") + 2
        } else {
            escape.find('m').expect("a closed color") + 1
        };
        rest = &escape[end..];
    }
    shown + rest
}

fn track(title: &str, seconds: usize) -> Arc<Track> {
    Arc::new(Track {
        slug: "song".into(),
        title: title.into(),
        audio: Arc::new(vec![0; seconds]),
        bytes_per_second: 1,
    })
}

fn end(reason: EndReason, units_delivered: u64, total_charged: &str) -> StreamEnd {
    StreamEnd {
        chunks_purchased: units_delivered.div_ceil(2),
        units_delivered,
        total_charged: total_charged.into(),
        reason,
    }
}

#[test]
fn money_and_time_read_naturally() {
    assert_eq!(dollars(0), "$0.00");
    assert_eq!(dollars(100_000), "$0.10");
    assert_eq!(dollars(105_000), "$0.105");
    assert_eq!(dollars(2_000_000), "$2.00");
    assert_eq!(clock(0), "0:00");
    assert_eq!(clock(210), "3:30");
    assert_eq!(clock(3_723), "1:02:03");
}

#[test]
fn titles_fit_their_columns() {
    assert_eq!(fit("Golden", 6), "Golden");
    assert_eq!(fit("Golden Hour", 8), "Golden…");
    let wide = fit("東京東京東京", 7);
    assert!(columns(&wide) <= 7, "{wide}");
}

#[test]
fn a_live_line_fits_the_terminal() {
    let long = track(&"long title ".repeat(20), 7_300);
    for terminal in [60, 80, 120, 300] {
        let line = plain(&live_line(&long, 3_700, 1_850_000, terminal));
        // The equalizer and its space come before the message.
        assert!(columns(&line) + 4 <= terminal, "{terminal}: {line}");
    }
}

#[test]
fn a_progress_bar_is_empty_at_the_start_and_full_at_the_end() {
    let bar = |done| plain(&progress_bar(done, 10, 10));
    assert_eq!(bar(0), "─".repeat(10));
    assert_eq!(bar(5), format!("{}{}", "━".repeat(5), "─".repeat(5)));
    assert_eq!(bar(10), "━".repeat(10));
    assert_eq!(bar(99), "━".repeat(10), "never past its end");
}

#[test]
fn the_offer_shows_every_price() {
    let tracks = [track("Golden", 210)];
    let lines = offer_lines(&Offer {
        tracks: &tracks,
        url: "http://127.0.0.1:4570",
        price_per_chunk: 1_000,
        seconds_per_chunk: 2,
        recipient: "CsUpabcdefghijkf1Xy",
        recipient_url: "https://explorer.solana.com/address/x",
    });
    let text = plain(&lines.join("\n"));
    assert!(text.contains("$0.001 every 2 s · $1.80 per hour"), "{text}");
    assert!(text.contains("CsUp…f1Xy"), "{text}");
    assert!(text.contains("♪ Golden     3:30  $0.105"), "{text}");
}

#[test]
fn a_long_offer_is_cut_and_says_so() {
    let tracks = vec![track("Song", 10); TRACKS_LISTED_MAX + 3];
    let lines = offer_lines(&Offer {
        tracks: &tracks,
        url: "http://127.0.0.1:4570",
        price_per_chunk: 1_000,
        seconds_per_chunk: 2,
        recipient: "key",
        recipient_url: "https://explorer.solana.com",
    });
    let text = plain(&lines.join("\n"));
    assert_eq!(text.matches('♪').count(), TRACKS_LISTED_MAX);
    assert!(text.contains("and 3 more at http://127.0.0.1:4570/"));
}

#[test]
fn only_charged_chunks_count_as_earned_while_playing() {
    let screen = Arc::new(MediaScreen::new(ScreenMode::Lines, Receipts::Shown));
    let play = screen.play(&track("Golden", 10), "ann", 2, 0);
    play.delivered(2, 1_000);
    assert_eq!(screen.takings().earned(), 0, "chunk 1 is still playing");
    play.delivered(3, 1_000);
    assert_eq!(screen.takings().earned(), 1_000);
    // The end's own total replaces the running one, never adds to it.
    play.ended(&end(EndReason::ClientClosed, 3, "2000"));
    let takings = screen.takings();
    assert_eq!((takings.earned(), takings.live.len()), (2_000, 0));
}

#[test]
fn a_cancelled_play_leaves_the_screen() {
    let screen = Arc::new(MediaScreen::new(ScreenMode::Lines, Receipts::Shown));
    let play = screen.play(&track("Golden", 10), "ann", 2, 0);
    play.delivered(5, 1_000);
    drop(play);
    let takings = screen.takings();
    assert_eq!((takings.plays, takings.live.len()), (1, 0));
    assert_eq!(takings.earned(), 0, "nothing confirmed its charges");
    assert_eq!(takings.tallies["song"].interrupted, 1);
}

#[test]
fn an_opening_shows_until_it_plays() {
    let screen = Arc::new(MediaScreen::new(ScreenMode::Lines, Receipts::Shown));
    let opening = screen.opening(&track("Golden", 10));
    assert!(plain(&total_line(&screen.takings())).contains("first listener is paying"));
    screen.opened(opening.id());
    assert!(screen.takings().openings.is_empty());
    drop(opening);
    assert!(!screen.close_opening(1), "closed exactly once");

    let abandoned = screen.opening(&track("Golden", 10));
    assert_eq!(abandoned.id(), 2, "ids are never reused");
    drop(abandoned);
    assert!(screen.takings().openings.is_empty());
}

#[test]
fn the_total_tells_earned_from_paid_out() {
    let mut takings = Takings::default();
    assert!(plain(&total_line(&takings)).contains("waiting for your first listener"));
    takings.plays = 2;
    let song = track("Golden", 210);
    takings.tally(&song).started("ann");
    takings.tally(&song).started("bob");
    takings.tally(&song).ended(Outcome::Completed, 105_000);
    let (slug, charged) = (song.slug.clone(), 3_000);
    takings.live.insert(2, LivePlay { slug, charged });
    takings.settled = 100_000;
    assert_eq!(
        plain(&total_line(&takings)),
        "$0.108 earned · 1 listening · 2 plays · $0.10 paid out"
    );
}

#[test]
fn every_ending_tells_its_own_story() {
    let song = track("Golden", 210);
    let line = |reason| plain(&ended_line(&song, 1, &end(reason, 72, "36000"), 36_000));
    assert_eq!(
        line(EndReason::Complete),
        "✓ Golden  #1 played all 1:12  +$0.036"
    );
    assert_eq!(
        line(EndReason::ClientClosed),
        "■ Golden  #1 left at 1:12  +$0.036"
    );
    let stories: std::collections::HashSet<String> = [
        EndReason::Complete,
        EndReason::ClientClosed,
        EndReason::MaxChunks,
        EndReason::PaymentTimeout,
        EndReason::PaymentFailed,
        EndReason::PaymentUnresolved,
        EndReason::Error,
    ]
    .map(line)
    .into();
    assert_eq!(stories.len(), 7, "no two endings read the same");
}

#[test]
fn receipts_stay_out_of_the_live_screen_unless_asked_for() {
    use {Receipts::*, ScreenMode::*};
    assert_eq!(Receipts::choose(Live, false), Hidden);
    assert_eq!(Receipts::choose(Live, true), Shown);
    assert_eq!(Receipts::choose(Lines, false), Shown);
    assert_eq!(Receipts::choose(Json, false), Shown);
    assert_eq!(ScreenMode::detect(LogFormat::Json), Json);
}

#[test]
fn a_listener_who_is_back_is_charged_for_new_seconds_only() {
    let screen = Arc::new(MediaScreen::new(ScreenMode::Lines, Receipts::Hidden));
    let play = screen.play(&track("Golden", 10), "ann", 2, 4);
    let charged = || screen.takings().live[&1].charged;
    for (second, expected) in [(1, 0), (4, 0), (5, 0), (6, 0), (7, 1_000), (9, 2_000)] {
        play.delivered(second, 1_000);
        assert_eq!(charged(), expected, "second {second}");
    }
}
