//! Play a paid x402 metered stream in a local media player.
//!
//! `pay mpv <url>`, `pay ffplay <url>`, `pay vlc <url>` and
//! `pay play <url> -- <player> {url} [args]` approve the stream's budget once,
//! serve the stream's decoded bytes on a loopback URL (the payer proxy's
//! stream mode), run the player on that URL, and stop the stream when the
//! player exits. `pay fetch --stream` and `pay curl` on a stream offer reuse
//! the same pieces.

use clap::Args;
use futures_util::FutureExt as _;
use pay_core::client::stream::{
    ApprovedStream, STREAM_BUDGET_DEFAULT_BASE_UNITS, StreamBudget, StreamSummary,
};

use super::payer_proxy::stream::{StreamJob, StreamOutcome, StreamProxy, stream_to};

/// Stands for the loopback stream URL in `pay play`'s player command line.
pub(crate) const URL_PLACEHOLDER: &str = "{url}";

/// Most arguments a player command line may carry.
const PLAYER_ARGS_MAX: usize = 256;

/// Play a paid x402 metered stream in a known player.
///
/// The budget is approved once and escrowed up front; what the stream does
/// not use stays in the payment channel. pay's own flags go before the URL;
/// everything after it goes to the player.
#[derive(Args)]
pub struct PlayerCommand {
    /// Most to spend on this stream, in USDC (default 0.10).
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
    /// Most to spend on this stream, in USDC (default 0.10).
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
}

/// A child process to run on the local stream URL.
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
}

impl PlayerCommand {
    pub fn run(self, player: Player, context: PaymentContext<'_>) -> pay_core::Result<i32> {
        let (url, player_args) = self.url_and_player_args()?;
        let stream = open_paid_stream(url, self.budget, context)?;
        play(stream, |local| {
            Ok(player_launch(player, player_args, local))
        })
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
        let stream = open_paid_stream(&self.url, self.budget, context)?;
        play(stream, |local| command_launch(&self.command, local))
    }
}

/// `pay fetch --stream`: write the decoded stream to stdout as it arrives.
pub(crate) fn fetch_stream(
    url: &str,
    budget: Option<u64>,
    context: PaymentContext<'_>,
) -> pay_core::Result<()> {
    let stream = open_paid_stream(url, budget, context)?;
    let asset = stream.asset().to_string();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| pay_core::Error::Config(format!("stream runtime: {e}")))?;
    let result = rt.block_on(stream_to(paid_job(stream), tokio::io::stdout()));
    match result {
        Ok(summary) => {
            eprintln!("{}", describe_summary(&summary, &asset));
            Ok(())
        }
        // The reader of a pipe quit (`| ffplay -` closed): a normal stop.
        Err(pay_core::Error::Io(error)) if error.kind() == std::io::ErrorKind::BrokenPipe => {
            eprintln!("The stream stopped when its output closed.");
            Ok(())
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
    let stream = open_paid_stream(resource_url, None, context)?;
    play(stream, |local| {
        Ok(Launch {
            program: "curl".to_string(),
            args: replace_url_arg(args, resource_url, local)?,
        })
    })
}

/// Probe `url`, then ask the wallet once for the stream's budget.
fn open_paid_stream(
    url: &str,
    budget: Option<u64>,
    context: PaymentContext<'_>,
) -> pay_core::Result<ApprovedStream> {
    let budget = StreamBudget::new(resolve_budget(budget, context.payment_cap)?)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| pay_core::Error::Config(format!("stream probe runtime: {e}")))?;
    let offer = rt.block_on(pay_core::client::stream::probe_stream(url))?;
    let requirements = offer.requirements();
    eprintln!(
        "Metered stream: {} per chunk; budget {}.",
        super::display_token_amount(&requirements.amount, &requirements.asset),
        super::display_token_amount(&budget.base_units().to_string(), &requirements.asset),
    );
    ApprovedStream::approve(
        offer,
        budget,
        &super::interactive_accounts_store(),
        context.network_override,
        context.account_override,
    )
}

/// The requested budget, held under `--yolo-upto` when one is set.
fn resolve_budget(requested: Option<u64>, payment_cap: Option<u64>) -> pay_core::Result<u64> {
    match (requested, payment_cap) {
        (Some(budget), Some(cap)) if budget > cap => Err(pay_core::Error::PaymentRejected(
            format!("the stream budget {budget} is above the automatic payment cap {cap}"),
        )),
        (Some(budget), _) => Ok(budget),
        (None, Some(cap)) => Ok(STREAM_BUDGET_DEFAULT_BASE_UNITS.min(cap)),
        (None, None) => Ok(STREAM_BUDGET_DEFAULT_BASE_UNITS),
    }
}

fn paid_job(stream: ApprovedStream) -> StreamJob {
    Box::new(move |mut pipe| async move { stream.run(&mut pipe).await }.boxed())
}

/// Serve the stream, run the player on it, stop the stream when it exits.
fn play(
    stream: ApprovedStream,
    launch: impl FnOnce(&str) -> pay_core::Result<Launch>,
) -> pay_core::Result<i32> {
    let asset = stream.asset().to_string();
    let proxy = StreamProxy::start(paid_job(stream))?;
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
    status
}

fn run_child(launch: &Launch) -> pay_core::Result<i32> {
    let status = std::process::Command::new(&launch.program)
        .args(&launch.args)
        .status()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => pay_core::Error::CommandNotFound {
                cmd: launch.program.clone(),
            },
            _ => pay_core::Error::Io(error),
        })?;
    // A player killed by a signal has no code; report a failure.
    Ok(status.code().unwrap_or(1))
}

fn player_launch(player: Player, player_args: &[String], local_url: &str) -> Launch {
    let mut args = player_args.to_vec();
    // ffplay reads options before the input only; the others accept both.
    args.push(local_url.to_string());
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
        None => "The player never opened the stream; nothing was paid.".to_string(),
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
mod tests {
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
        Cli::try_parse_from(std::iter::once("pay").chain(args.iter().copied()))
            .map(|cli| cli.command)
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
        let TestCommand::Mpv(command) =
            parse(&["mpv", "https://host/song", "--budget", "1"]).unwrap()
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
    fn known_players_get_the_local_url_last() {
        let launch = player_launch(Player::Ffplay, &strings(&["-nodisp"]), "http://l/t");
        assert_eq!(
            launch,
            Launch {
                program: "ffplay".into(),
                args: strings(&["-nodisp", "http://l/t"]),
            }
        );
        assert_eq!(player_launch(Player::Vlc, &[], "u").program, "vlc");
        assert_eq!(player_launch(Player::Mpv, &[], "u").args, strings(&["u"]));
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

    #[test]
    fn the_budget_respects_the_automatic_payment_cap() {
        assert_eq!(
            resolve_budget(None, None).unwrap(),
            STREAM_BUDGET_DEFAULT_BASE_UNITS
        );
        assert_eq!(resolve_budget(Some(7), None).unwrap(), 7);
        assert_eq!(resolve_budget(None, Some(5)).unwrap(), 5);
        assert_eq!(resolve_budget(Some(5), Some(5)).unwrap(), 5);
        assert!(resolve_budget(Some(6), Some(5)).is_err());
    }
}
