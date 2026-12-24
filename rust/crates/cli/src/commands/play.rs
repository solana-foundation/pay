//! Play a paid x402 metered stream in a local media player.
//!
//! `pay mpv <url>`, `pay ffplay <url>` and `pay vlc <url>` approve the
//! stream's budget once, run the player with the stream's decoded bytes on its
//! standard input, and stop the stream when the player exits.
//! `pay play <url> -- <player> {url} [args]` does the same for any player,
//! through a loopback URL (the payer proxy's stream mode). `pay fetch --stream` and `pay curl` on a stream offer reuse
//! the same pieces.

use clap::Args;
use futures_util::FutureExt as _;
use pay_core::client::paid_streams::{PaidStream, PaidStreams};
use pay_core::client::stream::{ApprovedStream, StreamSummary};

use crate::components::step::Step;

use super::payer_proxy::stream::{
    StreamJob, StreamOutcome, StreamProxy, open_before_playing, play_on_stdin, stream_to,
};

mod plan;

use plan::{Spending, plan_play};

/// Stands for the loopback stream URL in `pay play`'s player command line.
pub(crate) const URL_PLACEHOLDER: &str = "{url}";

/// Most arguments a player command line may carry.
const PLAYER_ARGS_MAX: usize = 256;

/// Play a paid x402 metered stream in a known player.
///
/// The budget is approved once. The stream's full price, up to the budget, is
/// escrowed up front; what it does not use stays in the payment channel. pay's own flags go before the URL;
/// everything after it goes to the player.
#[derive(Args)]
pub struct PlayerCommand {
    /// Most to spend on this stream, in USDC (default 0.10; pay asks before
    /// going over it for a stream that costs more).
    #[arg(long, value_name = "AMOUNT", value_parser = crate::parse_stablecoin_cap)]
    pub budget: Option<u64>,

    /// The metered stream URL, then arguments for the player.
    #[arg(
        required = true,
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "URL [PLAYER_ARGS]"
    )]
    pub args: Vec<String>,
}

/// Play a paid x402 metered stream in any player.
///
/// Example: `pay play https://host/song -- ffplay -nodisp -autoexit {url}`.
#[derive(Args)]
pub struct PlayCommand {
    /// Most to spend on this stream, in USDC (default 0.10; pay asks before
    /// going over it for a stream that costs more).
    #[arg(long, value_name = "AMOUNT", value_parser = crate::parse_stablecoin_cap)]
    pub budget: Option<u64>,

    /// The metered stream URL.
    pub url: String,

    /// The player command line; `{url}` stands for the local stream URL.
    #[arg(last = true, required = true, value_name = "PLAYER")]
    pub command: Vec<String>,
}

/// Players pay knows how to launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Player {
    Mpv,
    Ffplay,
    Vlc,
}

impl Player {
    fn program(self) -> &'static str {
        match self {
            Self::Mpv => "mpv",
            Self::Ffplay => "ffplay",
            Self::Vlc => "vlc",
        }
    }

    /// Options that keep the player from reading far ahead. By default mpv
    /// buffers 150 MB and VLC 16 MB, whole songs at audio bitrates, and go on
    /// while paused: the listener would pay for all of it. ffplay stops by
    /// itself about a second ahead. The user's own options come later and win.
    fn read_ahead_args(self) -> &'static [&'static str] {
        match self {
            // Ten seconds outlast a slow payment, for half a cent at the
            // default price.
            Self::Mpv => &["--cache-secs=10"],
            // 128 KiB: eight seconds of 128 kbps audio. VLC raises the buffer
            // to its read size, 16 MB unless lowered too.
            Self::Vlc => &["--prefetch-buffer-size=128", "--prefetch-read-size=4096"],
            Self::Ffplay => &[],
        }
    }

    /// How the player is told to read its standard input. None of the three
    /// needs it for its controls: mpv takes keys from the terminal itself, the
    /// others from their window.
    fn stdin_input(self) -> &'static str {
        match self {
            Self::Mpv | Self::Vlc => "fd://0",
            Self::Ffplay => "pipe:0",
        }
    }
}

/// A child process to run on the stream.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Launch {
    pub(crate) program: String,
    pub(crate) args: Vec<String>,
}

/// Where the caller's payment settings come from.
#[derive(Clone, Copy)]
pub(crate) struct PaymentContext<'a> {
    pub(crate) payment_cap: Option<u64>,
    pub(crate) network_override: Option<&'a str>,
    pub(crate) account_override: Option<&'a str>,
    /// What earlier runs paid for.
    pub(crate) paid_streams: &'a PaidStreams,
}

impl PlayerCommand {
    pub fn run(self, player: Player, context: PaymentContext<'_>) -> pay_core::Result<i32> {
        let (url, player_args) = self.url_and_player_args()?;
        let playing = open_to_play(url, self.budget, context)?;
        play_in(&player_launch(player, player_args), playing)
    }

    /// The stream URL (the first argument) and the player's arguments.
    fn url_and_player_args(&self) -> pay_core::Result<(&str, &[String])> {
        let Some((url, player_args)) = self.args.split_first() else {
            return Err(pay_core::Error::RequestValidation(
                "name the metered stream URL".into(),
            ));
        };
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            return Err(pay_core::Error::RequestValidation(format!(
                "`{url}` is not an http(s) URL; pay's flags go before the URL"
            )));
        }
        if player_args.len() > PLAYER_ARGS_MAX {
            return Err(pay_core::Error::RequestValidation(format!(
                "the player command line has more than {PLAYER_ARGS_MAX} arguments"
            )));
        }
        Ok((url, player_args))
    }
}

impl PlayCommand {
    pub fn run(self, context: PaymentContext<'_>) -> pay_core::Result<i32> {
        // Refuse a malformed command line before asking for approval.
        command_launch(&self.command, URL_PLACEHOLDER)?;
        let playing = open_to_play(&self.url, self.budget, context)?;
        play(playing, |local| command_launch(&self.command, local))
    }
}

/// `pay fetch --stream`: write the decoded stream to stdout as it arrives.
pub(crate) fn fetch_stream(
    url: &str,
    budget: Option<u64>,
    context: PaymentContext<'_>,
) -> pay_core::Result<()> {
    let Playing {
        runtime,
        job,
        asset,
        ..
    } = open_to_play(url, budget, context)?;
    let result = runtime.block_on(stream_to(job, tokio::io::stdout()));
    eprintln!("{}", describe_fetch(result, &asset)?);
    Ok(())
}

fn describe_fetch(
    result: pay_core::Result<StreamSummary>,
    asset: &str,
) -> pay_core::Result<String> {
    match result {
        Ok(summary) => Ok(describe_summary(&summary, asset)),
        // The reader of a pipe quit (`| ffplay -` closed): a normal stop.
        Err(pay_core::Error::Io(error)) if error.kind() == std::io::ErrorKind::BrokenPipe => {
            Ok("The stream stopped when its output closed.".to_string())
        }
        Err(error) => Err(error),
    }
}

/// `pay curl` hit a metered stream: curl cannot pay refills, so run it on
/// the loopback URL instead. Returns curl's exit code.
pub(crate) fn reroute_curl(
    args: &[String],
    resource_url: &str,
    context: PaymentContext<'_>,
) -> pay_core::Result<i32> {
    // Refuse before approval when the URL cannot be swapped.
    replace_url_arg(args, resource_url, URL_PLACEHOLDER)?;
    eprintln!("{resource_url} is a metered stream; curl will read it through pay.");
    let playing = open_to_play(resource_url, None, context)?;
    play(playing, |local| {
        Ok(Launch {
            program: "curl".to_string(),
            args: replace_url_arg(args, resource_url, local)?,
        })
    })
}

/// Whether what an earlier run paid for is asked for again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Replay {
    Wanted,
    Skipped,
}

/// Probe `url`, then ask the wallet once for the stream's budget: all of it,
/// or what an earlier run has not paid for yet.
fn open_paid_stream(
    url: &str,
    spending: Spending,
    context: PaymentContext<'_>,
    replay: Replay,
) -> pay_core::Result<ApprovedStream> {
    // Refuse an out-of-range budget before touching the network.
    spending.limit()?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| pay_core::Error::Config(format!("stream probe runtime: {e}")))?;
    let offer = rt.block_on(pay_core::client::stream::probe_stream(url))?;
    let paid = (replay == Replay::Wanted && offer.is_replayable())
        .then(|| context.paid_streams.find(url))
        .flatten();
    let plan = plan_play(&offer, paid.as_ref(), spending, confirm_budget)?;
    for notice in &plan.notices {
        eprintln!("{notice}");
    }
    let stream = ApprovedStream::approve(
        offer,
        plan.budget,
        &super::interactive_accounts_store(),
        context.paid_streams.clone(),
        context.network_override,
        context.account_override,
    )?;
    match paid {
        Some(paid) => stream.replaying(paid),
        None => Ok(stream),
    }
}

/// Ask a person whether to pay for the whole stream. No one to ask (a script,
/// an agent) means no.
fn confirm_budget(full: &str) -> bool {
    let is_interactive = !crate::no_dna::is_agent()
        && std::io::IsTerminal::is_terminal(&std::io::stdin())
        && std::io::IsTerminal::is_terminal(&std::io::stderr());
    is_interactive
        && dialoguer::Confirm::with_theme(&dialoguer::theme::ColorfulTheme::default())
            .with_prompt(format!(
                "All of it costs {full}, more than the default budget. Pay for all of it?"
            ))
            .default(true)
            .interact()
            .unwrap_or(false)
}

fn paid_job(stream: ApprovedStream) -> StreamJob {
    Box::new(move |mut pipe| async move { stream.run(&mut pipe).await }.boxed())
}

/// Show the user, live, why nothing plays yet.
fn begin_opening(stream: &ApprovedStream) -> Step {
    if stream.is_replaying() {
        return Step::begin("picking up what you paid for");
    }
    let escrow =
        super::display_token_amount(&stream.budget().base_units().to_string(), stream.asset());
    Step::begin(&format!("setting aside {escrow} for the stream"))
}

/// A stream whose first bytes are in, ready for a player.
struct Playing {
    /// The job runs on it: keep it to the end.
    runtime: tokio::runtime::Runtime,
    job: StreamJob,
    asset: String,
    receipts: Receipts,
}

/// Where this stream's receipts are kept.
struct Receipts {
    url: String,
    streams: PaidStreams,
}

impl Receipts {
    /// Tell the listener they can have what they paid for again.
    fn say_what_replays(&self) {
        if let Some(paid) = self.streams.find(&self.url) {
            eprintln!("{}", describe_replay(&paid, chrono::Utc::now().timestamp()));
        }
    }
}

/// Approve and open the stream at `url`.
fn open_to_play(
    url: &str,
    requested: Option<u64>,
    context: PaymentContext<'_>,
) -> pay_core::Result<Playing> {
    let spending = Spending {
        requested,
        payment_cap: context.payment_cap,
    };
    replay_or_start_over(|replay| {
        let stream = open_paid_stream(url, spending, context, replay)?;
        open(stream, context.paid_streams.clone())
    })
}

/// When an earlier payment turns out not to be good for a replay any more,
/// start over at the full price, with an approval of its own.
fn replay_or_start_over<T>(
    mut attempt: impl FnMut(Replay) -> pay_core::Result<T>,
) -> pay_core::Result<T> {
    match attempt(Replay::Wanted) {
        Err(error @ pay_core::Error::ReplayGone(_)) => {
            eprintln!("{error}; playing from the start.");
            attempt(Replay::Skipped)
        }
        result => result,
    }
}

/// Pay for the stream's opening and wait for its first bytes: a player gives
/// up on a source that stays silent, so it starts only after this.
fn open(stream: ApprovedStream, streams: PaidStreams) -> pay_core::Result<Playing> {
    let asset = stream.asset().to_string();
    let url = stream.url().to_string();
    let receipts = Receipts { url, streams };
    let is_replaying = stream.is_replaying();
    let step = begin_opening(&stream);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| pay_core::Error::Config(format!("stream runtime: {e}")))?;
    let job = runtime.block_on(open_before_playing(paid_job(stream)))?;
    step.done(if is_replaying {
        "picked up what you paid for"
    } else {
        "payment channel open"
    });
    Ok(Playing {
        runtime,
        job,
        asset,
        receipts,
    })
}

/// Run `launch` with the stream on its standard input.
fn play_in(launch: &Launch, playing: Playing) -> pay_core::Result<i32> {
    let Playing {
        runtime,
        job,
        asset,
        receipts,
    } = playing;
    let mut command = tokio::process::Command::new(&launch.program);
    command.args(&launch.args);
    let (status, outcome) = runtime
        .block_on(play_on_stdin(job, command))
        .map_err(|error| launch_error(&launch.program, error))?;
    eprintln!("{}", describe_outcome(Some(&outcome), &asset));
    receipts.say_what_replays();
    Ok(exit_code(status))
}

/// Serve the stream on a loopback URL, run any program on it, stop the stream
/// when it exits.
fn play(
    playing: Playing,
    launch: impl FnOnce(&str) -> pay_core::Result<Launch>,
) -> pay_core::Result<i32> {
    let Playing {
        runtime: _runtime,
        job,
        asset,
        receipts,
    } = playing;
    let proxy = StreamProxy::start(job)?;
    let launch = match launch(&proxy.url) {
        Ok(launch) => launch,
        Err(error) => {
            proxy.stop();
            return Err(error);
        }
    };
    let status = run_child(&launch);
    let outcome = proxy.stop();
    eprintln!("{}", describe_outcome(outcome.as_ref(), &asset));
    receipts.say_what_replays();
    status
}

fn describe_replay(paid: &PaidStream, now: i64) -> String {
    const MINUTE: u64 = 60;
    const HOUR: u64 = 60 * MINUTE;
    let left = paid
        .replay
        .expires_at
        .saturating_sub(u64::try_from(now).unwrap_or(0));
    // Rounded down: it is a promise.
    let left = if left >= 2 * HOUR {
        format!("{} hours", left / HOUR)
    } else if left >= 2 * MINUTE {
        format!("{} minutes", left / MINUTE)
    } else {
        format!("{left} seconds")
    };
    format!("Run it again within {left} and what you paid for plays free.")
}

fn run_child(launch: &Launch) -> pay_core::Result<i32> {
    let status = std::process::Command::new(&launch.program)
        .args(&launch.args)
        .status()
        .map_err(|error| launch_error(&launch.program, error))?;
    Ok(exit_code(status))
}

fn launch_error(program: &str, error: std::io::Error) -> pay_core::Error {
    match error.kind() {
        std::io::ErrorKind::NotFound => pay_core::Error::CommandNotFound {
            cmd: program.to_string(),
        },
        _ => pay_core::Error::Io(error),
    }
}

/// A player killed by a signal has no code; report a failure.
fn exit_code(status: std::process::ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

fn player_launch(player: Player, player_args: &[String]) -> Launch {
    let mut args: Vec<String> = player
        .read_ahead_args()
        .iter()
        .map(|arg| arg.to_string())
        .collect();
    args.extend_from_slice(player_args);
    // ffplay reads options before the input only; the others accept both.
    args.push(player.stdin_input().to_string());
    Launch {
        program: player.program().to_string(),
        args,
    }
}

/// Substitute the local URL for every `{url}` in a `pay play` command line.
fn command_launch(command: &[String], local_url: &str) -> pay_core::Result<Launch> {
    let Some((program, rest)) = command.split_first() else {
        return Err(pay_core::Error::RequestValidation(
            "name a player after `--`, e.g. `-- ffplay {url}`".into(),
        ));
    };
    if command.len() > PLAYER_ARGS_MAX {
        return Err(pay_core::Error::RequestValidation(format!(
            "the player command line has more than {PLAYER_ARGS_MAX} arguments"
        )));
    }
    if program.contains(URL_PLACEHOLDER) {
        return Err(pay_core::Error::RequestValidation(
            "the player program cannot be {url}; put {url} among its arguments".into(),
        ));
    }
    if !rest.iter().any(|arg| arg.contains(URL_PLACEHOLDER)) {
        return Err(pay_core::Error::RequestValidation(format!(
            "put {URL_PLACEHOLDER} where `{program}` expects the stream URL"
        )));
    }
    Ok(Launch {
        program: program.clone(),
        args: rest
            .iter()
            .map(|arg| arg.replace(URL_PLACEHOLDER, local_url))
            .collect(),
    })
}

/// Swap every curl argument equal to the stream URL for the local one.
fn replace_url_arg(args: &[String], url: &str, local_url: &str) -> pay_core::Result<Vec<String>> {
    if !args.iter().any(|arg| arg == url) {
        return Err(pay_core::Error::RequestValidation(format!(
            "{url} is a metered stream, but its URL is not one of curl's arguments; use `pay fetch --stream {url}`"
        )));
    }
    Ok(args
        .iter()
        .map(|arg| {
            if arg == url {
                local_url.to_string()
            } else {
                arg.clone()
            }
        })
        .collect())
}

fn describe_outcome(outcome: Option<&StreamOutcome>, asset: &str) -> String {
    match outcome {
        None => "The player never opened the stream; at most its first chunk was paid.".to_string(),
        Some(StreamOutcome::Ended(summary)) => describe_summary(summary, asset),
        Some(StreamOutcome::Failed(error)) => format!("The stream failed: {error}"),
        Some(StreamOutcome::Closed) => "The stream stopped when the player closed it.".to_string(),
        Some(StreamOutcome::Stopped) => "The stream stopped when the player exited.".to_string(),
    }
}

fn describe_summary(summary: &StreamSummary, asset: &str) -> String {
    match &summary.end {
        Some(end) => format!(
            "Stream ended ({:?}): {} chunks, {} units, {} charged.",
            end.reason,
            end.chunks_purchased,
            end.units_delivered,
            super::display_token_amount(&end.total_charged, asset),
        ),
        None => format!(
            "Stream ended without a summary after {} payments.",
            summary.payments_sent
        ),
    }
}

#[cfg(test)]
#[path = "play_tests.rs"]
mod tests;
