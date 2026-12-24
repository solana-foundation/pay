//! Every path of a play, against a connector that answers from a script. The
//! clock is stopped, so waits are measured and never sat out.

use std::collections::VecDeque;

use serde_json::json;
use tokio::time::Instant;

use super::*;

const ID: &str = "ms_9f3c7e2a81b44d0e9c6f1a2b3c4d5e6f";
const PRICE: u64 = 1_000;
const CHUNKS: u64 = 10;
const BUDGET: u64 = CHUNKS * PRICE;

type Answer = std::result::Result<StreamSummary, StreamError>;

/// Answers each connection from a script and writes down what it was asked.
#[derive(Default)]
struct Script {
    answers: VecDeque<Answer>,
    log: Vec<String>,
    granted: Option<ReplayGrant>,
    is_short: bool,
}

impl Script {
    fn new(answers: impl IntoIterator<Item = Answer>) -> Self {
        Self {
            answers: answers.into_iter().collect(),
            ..Self::default()
        }
    }

    /// The seller replays what was paid.
    fn granting(mut self) -> Self {
        self.granted = Some(grant());
        self
    }

    fn answer(&mut self, asked: String, limits: StreamLimits) -> Answer {
        let (chunks, total) = (limits.max_chunks.unwrap(), limits.max_total.unwrap());
        self.log.push(format!("{asked} for {chunks}/{total}"));
        self.answers.pop_front().expect("a scripted answer")
    }

    async fn play(&mut self, play: &Play) -> Result<StreamSummary> {
        let result = play.run(self, &mut tokio::io::sink()).await;
        assert!(self.answers.is_empty(), "unused: {:?}", self.answers);
        result
    }
}

#[async_trait]
impl Connector for Script {
    async fn open(&mut self, offer: Offer, limits: StreamLimits, _sink: &mut Sink<'_>) -> Answer {
        self.answer(format!("open {offer:?}"), limits)
    }

    async fn resume(
        &mut self,
        offer: Offer,
        target: &ResumeTarget,
        limits: StreamLimits,
        _sink: &mut Sink<'_>,
    ) -> Answer {
        self.answer(format!("resume {offer:?} at {}", target.from), limits)
    }

    fn granted(&self) -> Option<&ReplayGrant> {
        self.granted.as_ref()
    }

    fn discard_channel(&mut self) -> Result<()> {
        self.log.push("discard".into());
        Ok(())
    }

    async fn fund_if_short(&mut self) -> bool {
        self.log.push("fund?".into());
        self.is_short
    }
}

fn grant() -> ReplayGrant {
    serde_json::from_value(json!({"id": ID, "units": 20, "expiresAt": 1})).unwrap()
}

/// A play of ten chunks.
fn play(start: Start, money: Money) -> Play {
    Play {
        start,
        limits: StreamLimits {
            max_chunks: Some(CHUNKS),
            max_total: Some(BUDGET),
        },
        price_per_chunk: PRICE,
        money,
    }
}

fn new() -> Play {
    play(Start::New, Money::Real)
}

fn in_sandbox() -> Play {
    play(Start::New, Money::Play)
}

fn replaying() -> Play {
    let target = ResumeTarget {
        id: grant().id,
        from: 0,
    };
    play(Start::Replay(target), Money::Real)
}

/// A connection that delivered `units` and paid `chunks`.
fn ended(reason: &str, units: u64, chunks: u64) -> StreamSummary {
    let end = json!({
        "chunksPurchased": chunks, "unitsDelivered": units,
        "totalCharged": (chunks * PRICE).to_string(), "reason": reason,
    });
    StreamSummary {
        end: Some(serde_json::from_value(end).unwrap()),
        payments_sent: chunks,
        receipts_applied: chunks,
        bytes_written: units,
        ..StreamSummary::default()
    }
}

/// The same, on a connection that was resumed at `from`.
fn resumed(from: u64, summary: StreamSummary) -> StreamSummary {
    let resume = json!({"chunk": 10, "from": from, "replay": grant()});
    StreamSummary {
        resumed: Some(serde_json::from_value(resume).unwrap()),
        ..summary
    }
}

fn refused(code: &str) -> Answer {
    let reason = format!("paid open answered 402 Payment Required {code}");
    Err(StreamError::Open(reason))
}

fn gone() -> Answer {
    Err(StreamError::ReplayGone)
}

fn busy() -> Answer {
    Err(StreamError::ReplayBusy)
}

mod opening {
    use super::*;

    #[tokio::test]
    async fn a_play_without_trouble_is_one_connection() {
        let mut script = Script::new([Ok(ended("complete", 20, 10))]).granting();
        let summary = script.play(&new()).await.unwrap();
        assert_eq!(summary.end.unwrap().units_delivered, 20);
        assert_eq!(script.log, ["open Held for 10/10000"]);
    }

    /// A second try would sign a second deposit.
    #[tokio::test]
    async fn real_money_is_never_sent_twice() {
        for code in ["transaction_failed", "insufficient_funds"] {
            let mut script = Script::new([refused(code)]);
            script.is_short = true;
            let error = script.play(&new()).await.unwrap_err().to_string();
            assert!(error.contains(code), "{error}");
            assert_eq!(script.log, ["open Held for 10/10000"]);
        }
    }

    #[tokio::test]
    async fn a_sandbox_open_the_seller_could_not_check_is_sent_again() {
        let mut script = Script::new([refused("transaction_failed"), Ok(ended("complete", 2, 1))]);
        script.play(&in_sandbox()).await.unwrap();
        assert_eq!(
            script.log,
            [
                "open Held for 10/10000",
                "discard",
                "open Fresh for 10/10000"
            ],
            "a new channel against a new offer, and no funding"
        );
    }

    #[tokio::test]
    async fn a_short_sandbox_wallet_is_funded_and_pays_again() {
        let mut script = Script::new([refused("insufficient_funds"), Ok(ended("complete", 2, 1))]);
        script.is_short = true;
        script.play(&in_sandbox()).await.unwrap();
        assert_eq!(
            script.log[1..],
            ["fund?", "discard", "open Fresh for 10/10000"]
        );
    }

    #[tokio::test]
    async fn a_sandbox_wallet_with_enough_is_told_why_it_was_refused() {
        let mut script = Script::new([refused("invalid_signature")]);
        let error = script.play(&in_sandbox()).await.unwrap_err().to_string();
        assert!(error.contains("invalid_signature"), "{error}");
        assert_eq!(script.log, ["open Held for 10/10000", "fund?"]);
    }

    #[tokio::test]
    async fn a_second_refusal_is_final() {
        let mut script =
            Script::new([refused("transaction_failed"), refused("transaction_failed")]);
        assert!(script.play(&in_sandbox()).await.is_err());
        assert_eq!(script.log.len(), 3);
    }

    /// Anything but a refusal may come after bytes were played or paid for.
    #[tokio::test]
    async fn only_a_refused_open_is_tried_again() {
        let cut = StreamError::Transport("reset".into());
        let quit = StreamError::Sink(std::io::ErrorKind::BrokenPipe.into());
        for error in [cut, quit, StreamError::ReplayGone] {
            let mut script = Script::new([Err(error)]);
            script.is_short = true;
            assert!(script.play(&in_sandbox()).await.is_err());
            assert_eq!(script.log.len(), 1);
        }
    }
}

mod replaying {
    use super::*;

    #[tokio::test]
    async fn it_starts_at_the_first_unit() {
        let answer = resumed(0, ended("complete", 20, 0));
        let mut script = Script::new([Ok(answer)]).granting();
        script.play(&replaying()).await.unwrap();
        assert_eq!(script.log, ["resume Held at 0 for 10/10000"]);
    }

    #[tokio::test]
    async fn one_the_seller_forgot_is_not_paid_for_unasked() {
        let mut script = Script::new([gone()]).granting();
        let error = script.play(&replaying()).await.unwrap_err();
        assert!(matches!(error, Error::ReplayGone(_)));
        assert_eq!(script.log.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn it_waits_for_the_last_connection_to_close() {
        let answer = resumed(0, ended("complete", 20, 0));
        let mut script = Script::new([busy(), busy(), Ok(answer)]).granting();
        let started = Instant::now();
        script.play(&replaying()).await.unwrap();
        assert_eq!(started.elapsed(), 2 * BUSY_RETRY_DELAY);
        // Each try needs a challenge of its own.
        assert_eq!(
            script.log,
            [
                "resume Held at 0 for 10/10000",
                "resume Fresh at 0 for 10/10000",
                "resume Fresh at 0 for 10/10000",
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_playing_elsewhere_is_given_up_on() {
        let tries = (0..BUSY_ATTEMPTS_MAX).map(|_| busy());
        let mut script = Script::new(tries).granting();
        let started = Instant::now();
        let error = script.play(&replaying()).await.unwrap_err().to_string();
        assert!(error.contains("still playing"), "{error}");
        assert_eq!(
            started.elapsed(),
            (BUSY_ATTEMPTS_MAX - 1) * BUSY_RETRY_DELAY
        );
    }

    #[tokio::test]
    async fn a_refused_replay_does_not_open_a_paid_stream() {
        let mut script = Script::new([refused("replay_unauthorized")]).granting();
        let mut play = replaying();
        play.money = Money::Play;
        assert!(script.play(&play).await.is_err());
        assert_eq!(script.log.len(), 1);
    }
}

mod pausing {
    use super::*;

    fn paused(units: u64, chunks: u64) -> StreamSummary {
        ended("payment_timeout", units, chunks)
    }

    #[tokio::test]
    async fn a_play_that_timed_out_goes_on_where_it_stopped() {
        let more = resumed(4, ended("complete", 6, 3));
        let mut script = Script::new([Ok(paused(4, 2)), Ok(more)]).granting();
        let summary = script.play(&new()).await.unwrap();
        assert_eq!(
            script.log,
            ["open Held for 10/10000", "resume Fresh at 4 for 8/8000"],
            "the second connection has what is left of the budget"
        );
        let end = summary.end.unwrap();
        assert_eq!((end.units_delivered, end.chunks_purchased), (10, 5));
        assert_eq!(end.total_charged, "5000");
        assert_eq!((summary.payments_sent, summary.receipts_applied), (5, 5));
        assert_eq!(summary.bytes_written, 10);
        assert!(summary.resumed.is_none(), "the play began at its start");
    }

    #[tokio::test]
    async fn each_pause_goes_on_from_the_start_of_the_play() {
        let mut script = Script::new([
            Ok(resumed(0, paused(20, 0))),
            Ok(resumed(20, paused(4, 2))),
            Ok(resumed(24, paused(2, 1))),
            Ok(resumed(26, ended("complete", 1, 1))),
        ])
        .granting();
        let summary = script.play(&replaying()).await.unwrap();
        assert_eq!(
            script.log,
            [
                "resume Held at 0 for 10/10000",
                "resume Fresh at 20 for 10/10000",
                "resume Fresh at 24 for 8/8000",
                "resume Fresh at 26 for 7/7000",
            ]
        );
        assert_eq!(summary.end.unwrap().total_charged, "4000");
    }

    /// The seller reports the totals; the wallet counts what it paid.
    #[tokio::test]
    async fn a_seller_that_lies_about_the_total_gets_no_second_budget() {
        let mut lie = paused(20, 10);
        let end = lie.end.as_mut().unwrap();
        end.total_charged = "0".into();
        end.chunks_purchased = 0;
        let more = resumed(20, ended("complete", 0, 0));
        let mut script = Script::new([Ok(lie), Ok(more)]).granting();
        script.play(&new()).await.unwrap();
        assert_eq!(script.log[1], "resume Fresh at 20 for 0/0");
    }

    #[tokio::test]
    async fn without_a_replay_it_ends_there() {
        let mut script = Script::new([Ok(paused(4, 2))]);
        let summary = script.play(&new()).await.unwrap();
        assert_eq!(summary.end.unwrap().reason, EndReason::PaymentTimeout);
    }

    #[tokio::test]
    async fn no_other_ending_is_taken_up_again() {
        for reason in ["complete", "max_chunks", "payment_failed", "error"] {
            let mut script = Script::new([Ok(ended(reason, 4, 2))]).granting();
            script.play(&new()).await.unwrap();
            assert_eq!(script.log.len(), 1, "{reason}");
        }
        let mut script = Script::new([Ok(StreamSummary::default())]).granting();
        script.play(&new()).await.unwrap();
        assert_eq!(script.log.len(), 1, "no ending at all");
    }

    #[tokio::test]
    async fn one_too_long_to_go_on_keeps_what_was_played() {
        let mut script = Script::new([Ok(paused(4, 2)), gone()]).granting();
        let summary = script.play(&new()).await.unwrap();
        let end = summary.end.unwrap();
        assert_eq!(
            (end.units_delivered, end.total_charged.as_str()),
            (4, "2000")
        );
    }

    #[tokio::test]
    async fn a_failure_after_it_is_reported() {
        let cut = Err(StreamError::Transport("reset".into()));
        let mut script = Script::new([Ok(paused(4, 2)), cut]).granting();
        let error = script.play(&new()).await.unwrap_err().to_string();
        assert!(error.contains("reset"), "{error}");
    }

    #[tokio::test]
    async fn a_play_is_taken_up_a_bounded_number_of_times() {
        let answers = (0..=RESUMES_MAX).map(|_| Ok(paused(0, 0)));
        let mut script = Script::new(answers).granting();
        script.play(&new()).await.unwrap();
        assert_eq!(script.log.len(), RESUMES_MAX as usize + 1);
    }

    #[tokio::test]
    async fn an_impossible_position_is_not_asked_for() {
        let mut absurd = resumed(1, paused(0, 0));
        absurd.end.as_mut().unwrap().units_delivered = u64::MAX;
        let mut script = Script::new([Ok(absurd)]).granting();
        script.play(&replaying()).await.unwrap();
        assert_eq!(script.log.len(), 1);
    }
}

mod errors {
    use super::*;

    #[test]
    fn an_unchecked_payment_is_not_blamed_on_the_buyer() {
        let open = |code: &str| pay_error(refused(code).unwrap_err()).to_string();
        let unchecked = open("transaction_failed");
        assert!(unchecked.starts_with("x402 payment error: the seller could not verify"));
        let refused = open("invalid_payment_requirements");
        assert!(refused.contains("invalid_payment_requirements"));
        assert!(!refused.contains("MPP"), "{refused}");
    }

    /// The caller tells a player that quit from a payment that failed.
    #[test]
    fn a_closed_player_stays_an_io_error() {
        let quit = StreamError::Sink(std::io::ErrorKind::BrokenPipe.into());
        let Error::Io(error) = pay_error(quit) else {
            panic!("not an i/o error");
        };
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn a_spent_budget_says_how_to_hear_the_rest() {
        let abort = |reason| {
            let detail = "chunk 9".into();
            pay_error(StreamError::Aborted { reason, detail })
        };
        for reason in [AbortReason::MaxChunks, AbortReason::MaxTotal] {
            let error = abort(reason);
            assert!(matches!(error, Error::PaymentRejected(_)));
            assert!(error.to_string().contains("--budget"));
        }
        let changed = abort(AbortReason::PinnedTermsChanged);
        assert!(matches!(changed, Error::X402(_)));
    }
}
