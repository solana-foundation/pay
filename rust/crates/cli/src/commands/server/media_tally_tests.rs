use super::super::media_screen::tests::plain;
use super::*;

fn tally(title: &str, listeners: &[&str]) -> Tally {
    let mut tally = Tally::new(title);
    for listener in listeners {
        tally.started(listener);
    }
    tally
}

#[test]
fn a_tally_counts_people_once_and_plays_every_time() {
    let mut song = tally("Golden", &["ann", "bob", "ann"]);
    assert_eq!(song.story(), "2 listeners · 3 playing");
    song.ended(Outcome::Completed, 105_000);
    song.ended(Outcome::Interrupted, 4_000);
    assert_eq!(
        song.story(),
        "2 listeners · 1 playing · 1 completed · 1 interrupted"
    );
    assert_eq!(song.charged, 109_000);
}

#[test]
fn only_the_end_of_the_track_is_a_completed_play() {
    assert_eq!(Outcome::of(EndReason::Complete), Outcome::Completed);
    for reason in [
        EndReason::ClientClosed,
        EndReason::MaxChunks,
        EndReason::PaymentTimeout,
        EndReason::Error,
    ] {
        assert_eq!(Outcome::of(reason), Outcome::Interrupted);
    }
}

#[test]
fn the_scoreboard_ranks_tracks_and_stays_within_its_limits() {
    let tallies: Vec<Tally> = (0..TALLIES_SHOWN_MAX + 2)
        .map(|index| tally(&format!("{index} {}", "long title ".repeat(9)), &["ann"]))
        .collect();
    let earned = |tallies| -> Vec<(&Tally, u64)> { std::iter::zip(tallies, 1_000..).collect() };
    let lines = scoreboard(earned(&tallies), 80);
    assert_eq!(lines.len(), TALLIES_SHOWN_MAX + 1);
    assert!(lines[0].contains("$0.001009"), "{}", lines[0]);
    assert!(lines[TALLIES_SHOWN_MAX].contains("and 2 more"));
    for line in &lines {
        let shown = plain(line);
        assert!(columns(&shown) < 80, "{shown}");
    }
    assert!(scoreboard(Vec::new(), 80).is_empty());
}
