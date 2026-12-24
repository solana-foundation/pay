//! What `pay gate media` shows its seller: the Pay banner and the tracks on
//! sale, then one live line per listener above a running total of earnings.
//!
//! On a terminal the live lines and each track's tally redraw in place, and
//! finished plays scroll away above them. Anywhere else (a log file, an agent)
//! nothing redraws: each play prints a line when it starts and one when it
//! ends, as JSON objects when that is pay's log format.

use std::collections::HashMap;
use std::io::IsTerminal as _;
use std::sync::{Arc, Mutex, MutexGuard};

use indicatif::{MultiProgress, ProgressBar};
use owo_colors::OwoColorize;
use pay_core::LogFormat;
use pay_kit::x402::protocol::stream::{EndReason, StreamEnd};
use ratatui::text::Span;

use super::media::Track;
use super::media_tally::{Outcome, Tally, scoreboard};
use crate::components::log_writer::write_logs_around;
use crate::components::step::{animate, clock};
use crate::components::terminal::sanitize_terminal_text;
use crate::components::{PAY_SH_TAGLINE, link, link_with_arrow, render_pay_banner};

/// Listeners with a live line of their own. More would push the finished plays
/// off a small terminal; the total still counts the others.
const LIVE_LINES_MAX: usize = 8;

/// Tracks listed at startup; the free index at `/` has them all.
const TRACKS_LISTED_MAX: usize = 20;

/// Widest a title is shown, in terminal columns.
pub(crate) const TITLE_COLUMNS_MAX: usize = 44;

/// Columns of a live line that are not its title or progress bar.
const LIVE_LINE_FIXED_COLUMNS: usize = 44;

/// Progress bar width, in columns: useful at the least, tidy at the most.
const BAR_COLUMNS_MIN: usize = 8;
const BAR_COLUMNS_MAX: usize = 32;

/// Terminal width assumed when it cannot be read.
const TERMINAL_COLUMNS_DEFAULT: usize = 80;

/// Solana purple and green, the two ends of a progress bar.
const BAR_START: (u8, u8, u8) = (153, 69, 255);
const BAR_END: (u8, u8, u8) = (20, 241, 149);

/// The offer, as the startup screen describes it.
pub(crate) struct Offer<'a> {
    pub(crate) tracks: &'a [Arc<Track>],
    /// Where the gate listens, as a URL without a trailing slash.
    pub(crate) url: &'a str,
    pub(crate) price_per_chunk: u64,
    pub(crate) seconds_per_chunk: u64,
    pub(crate) recipient: &'a str,
    /// The explorer page of `recipient`.
    pub(crate) recipient_url: &'a str,
}

/// How the screen reports what happens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScreenMode {
    /// Lines that redraw in place, on a terminal someone watches.
    Live,
    /// One line of text per event.
    Lines,
    /// One JSON object per event.
    Json,
}

impl ScreenMode {
    /// The mode for this process's stderr.
    pub(crate) fn detect(log_format: LogFormat) -> Self {
        match log_format {
            LogFormat::Json => Self::Json,
            LogFormat::Text => {
                if std::io::stderr().is_terminal() && !crate::no_dna::is_agent() {
                    Self::Live
                } else {
                    Self::Lines
                }
            }
        }
    }
}

/// Whether each payout is reported, with its transactions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Receipts {
    Shown,
    Hidden,
}

impl Receipts {
    /// Logs keep every receipt; someone watching the terminal sees the total
    /// paid out, and asks for the receipts with `-v`.
    pub(crate) fn choose(mode: ScreenMode, is_verbose: bool) -> Self {
        match mode {
            ScreenMode::Live if !is_verbose => Self::Hidden,
            ScreenMode::Live | ScreenMode::Lines | ScreenMode::Json => Self::Shown,
        }
    }
}

/// A play in progress.
struct LivePlay {
    slug: String,
    /// Charged so far.
    charged: u64,
}

/// What the gate has taken since it started, in USDC micro-units.
#[derive(Default)]
struct Takings {
    plays: u64,
    /// The tracks played so far, by slug.
    tallies: HashMap<String, Tally>,
    /// The plays in progress, by play number.
    live: HashMap<u64, LivePlay>,
    /// Paid out on chain.
    settled: u64,
    openings_seen: u64,
    /// The lines of first payments still confirming, by opening id.
    openings: HashMap<u64, ProgressBar>,
}

impl Takings {
    fn earned(&self) -> u64 {
        self.earned_by_track()
            .iter()
            .fold(0, |sum, (_, earned)| sum.saturating_add(*earned))
    }

    /// Every tally with its charges, those of live plays included.
    fn earned_by_track(&self) -> Vec<(&Tally, u64)> {
        self.tallies
            .iter()
            .map(|(slug, tally)| {
                let live = self.live.values().filter(|play| play.slug == *slug);
                let earned = live.fold(tally.charged, |sum, play| sum.saturating_add(play.charged));
                (tally, earned)
            })
            .collect()
    }

    fn tally(&mut self, track: &Track) -> &mut Tally {
        self.tallies
            .entry(track.slug.clone())
            .or_insert_with(|| Tally::new(&track.title))
    }
}

/// Takes finished lines when nothing redraws.
type LineWriter = Box<dyn Fn(&str) + Send + Sync>;

/// The seller's screen, shared by every play and the settlement task.
pub(crate) struct MediaScreen {
    mode: ScreenMode,
    receipts: Receipts,
    write: LineWriter,
    lines: MultiProgress,
    total: ProgressBar,
    takings: Mutex<Takings>,
}

impl MediaScreen {
    pub(crate) fn new(mode: ScreenMode, receipts: Receipts) -> Self {
        Self::with_writer(mode, receipts, Box::new(|line| eprintln!("{line}")))
    }

    fn with_writer(mode: ScreenMode, receipts: Receipts, write: LineWriter) -> Self {
        Self {
            mode,
            receipts,
            write,
            lines: MultiProgress::new(),
            total: ProgressBar::hidden(),
            takings: Mutex::default(),
        }
    }

    /// Show the running total under everything else, from now on.
    pub(crate) fn open(&self) {
        if self.mode == ScreenMode::Live {
            write_logs_around(&self.lines);
            let total = self.lines.add(self.total.clone());
            // The prefix is the scoreboard, one line per track played.
            animate(&total, "\n{prefix}{spinner:.green} {msg}");
        }
        self.refresh_total(&self.takings());
    }

    /// Print one line above the live ones.
    pub(crate) fn print(&self, line: &str) {
        if self.mode == ScreenMode::Live {
            // Only a failed write to the terminal errs, and there is nowhere
            // left to report that.
            let _unwritable = self.lines.println(line);
        } else {
            (self.write)(line);
        }
    }

    /// Log `fields` as an event, in the shape of pay's other JSON logs.
    fn log(&self, level: &str, message: &str, mut fields: serde_json::Value) {
        assert!(fields.is_object(), "an event's fields have names");
        fields["message"] = message.into();
        let event = serde_json::json!({
            "timestamp": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
            "level": level,
            "fields": fields,
            "target": "pay::gate::media",
        });
        (self.write)(&event.to_string());
    }

    /// `listener`'s play started: count it, and give it a live line.
    pub(crate) fn play(
        self: &Arc<Self>,
        track: &Arc<Track>,
        listener: &str,
        seconds_per_chunk: u64,
        seconds_paid: u64,
    ) -> Play {
        assert!(seconds_per_chunk > 0, "StreamConfig rejects empty chunks");
        let mut takings = self.takings();
        takings.plays += 1;
        let number = takings.plays;
        let line = self.live_line(&takings, "{spinner:.green} {msg}");
        takings.tally(track).started(listener);
        let slug = track.slug.clone();
        takings.live.insert(number, LivePlay { slug, charged: 0 });
        self.refresh_total(&takings);
        drop(takings);
        match self.mode {
            ScreenMode::Live => {}
            ScreenMode::Lines => self.print(&format!(
                "{} {} {}",
                "♪".green(),
                track.title,
                if seconds_paid == 0 {
                    format!("#{number} started")
                } else {
                    format!("#{number} is back, {} already paid", clock(seconds_paid))
                }
                .dimmed()
            )),
            ScreenMode::Json => self.log(
                "INFO",
                "play started",
                serde_json::json!({
                    "track": track.slug,
                    "play": number,
                    "listener": listener,
                    "seconds_paid": seconds_paid,
                }),
            ),
        }
        let play = Play {
            screen: self.clone(),
            track: track.clone(),
            number,
            seconds_per_chunk,
            seconds_paid,
            line,
            is_counted: false,
        };
        play.line
            .set_message(live_line(track, 0, 0, terminal_columns()));
        play
    }

    /// Someone sent their first payment for `track`; show it confirming.
    pub(crate) fn opening(self: &Arc<Self>, track: &Arc<Track>) -> Opening {
        let mut takings = self.takings();
        takings.openings_seen += 1;
        let id = takings.openings_seen;
        let line = self.live_line(&takings, "{spinner:.yellow} {msg} {elapsed:.dim}");
        line.set_message(format!(
            "{}  {}",
            fit(&track.title, TITLE_COLUMNS_MAX).bold(),
            "confirming a listener's first payment".dimmed()
        ));
        takings.openings.insert(id, line);
        self.refresh_total(&takings);
        Opening {
            screen: self.clone(),
            track: track.clone(),
            id,
            is_accepted: false,
        }
    }

    /// Opening `id` is paid and about to play.
    pub(crate) fn opened(&self, id: u64) {
        self.close_opening(id);
    }

    /// Clear the line of opening `id`; false when it was already gone.
    fn close_opening(&self, id: u64) -> bool {
        let mut takings = self.takings();
        let Some(line) = takings.openings.remove(&id) else {
            return false;
        };
        line.finish_and_clear();
        self.refresh_total(&takings);
        true
    }

    /// A new animated line above the total, or a hidden one when nothing can
    /// redraw or the screen has enough of them.
    fn live_line(&self, takings: &Takings, template: &str) -> ProgressBar {
        let shown = takings.live.len() + takings.openings.len();
        if self.mode != ScreenMode::Live || shown >= LIVE_LINES_MAX {
            return ProgressBar::hidden();
        }
        // Joined first: a line that animates on its own draws over the rest.
        let line = self.lines.insert_before(&self.total, ProgressBar::hidden());
        animate(&line, template);
        line
    }

    /// `amount` reached the seller's wallet in `receipt_urls`' transactions.
    pub(crate) fn settled(&self, amount: u64, receipt_urls: &[String]) {
        if self.receipts == Receipts::Shown {
            self.print_payout(amount, receipt_urls);
        }
        let mut takings = self.takings();
        takings.settled = takings.settled.saturating_add(amount);
        self.refresh_total(&takings);
    }

    fn print_payout(&self, amount: u64, receipt_urls: &[String]) {
        if self.mode == ScreenMode::Json {
            let fields = serde_json::json!({"amount": amount, "receipts": receipt_urls});
            self.log("INFO", "paid out", fields);
            return;
        }
        let receipts: Vec<String> = receipt_urls
            .iter()
            .map(|url| link_with_arrow("receipt", url))
            .collect();
        self.print(&format!(
            "{} {} {}  {}",
            "◆".truecolor(BAR_START.0, BAR_START.1, BAR_START.2),
            dollars(amount).bold(),
            "landed in your wallet on Solana".dimmed(),
            receipts.join(" ")
        ));
    }

    /// Something the seller should know went wrong.
    pub(crate) fn warn(&self, message: &str) {
        if self.mode == ScreenMode::Json {
            self.log("WARN", message, serde_json::json!({}));
            return;
        }
        let message = sanitize_terminal_text(message);
        self.print(&format!("{} {message}", "!".yellow().bold()));
    }

    #[cfg(test)]
    pub(crate) fn openings_count(&self) -> usize {
        self.takings().openings.len()
    }

    fn takings(&self) -> MutexGuard<'_, Takings> {
        self.takings
            .lock()
            .expect("no code panics while holding the takings")
    }

    fn refresh_total(&self, takings: &Takings) {
        if self.mode != ScreenMode::Live {
            return;
        }
        let board = scoreboard(takings.earned_by_track(), terminal_columns());
        let board: String = board.iter().map(|line| format!("{line}\n")).collect();
        self.total.set_prefix(board);
        self.total.set_message(total_line(takings));
    }
}

/// A listener's first payment, from its arrival until the play starts.
pub(crate) struct Opening {
    screen: Arc<MediaScreen>,
    track: Arc<Track>,
    id: u64,
    is_accepted: bool,
}

impl Opening {
    pub(crate) fn id(&self) -> u64 {
        self.id
    }

    /// The payment is valid; only its confirmation is left.
    pub(crate) fn accepted(&mut self) {
        self.is_accepted = true;
    }
}

/// Gone before `opened`: refused, unconfirmed, or the listener gave up. A
/// refusal stays silent, because clients correct those and ask again.
impl Drop for Opening {
    fn drop(&mut self) {
        let was_waiting = self.screen.close_opening(self.id);
        if !(was_waiting && self.is_accepted) {
            return;
        }
        let story = "never started: no confirmed payment, or the listener left";
        if self.screen.mode == ScreenMode::Json {
            let fields = serde_json::json!({"track": self.track.slug});
            self.screen.log("WARN", story, fields);
            return;
        }
        self.screen.print(&format!(
            "{} {}  {}",
            "■".yellow(),
            fit(&self.track.title, TITLE_COLUMNS_MAX),
            story.dimmed()
        ));
    }
}

/// One listener's play, from its first second to its last.
pub(crate) struct Play {
    screen: Arc<MediaScreen>,
    track: Arc<Track>,
    number: u64,
    seconds_per_chunk: u64,
    /// Paid on an earlier connection, and free on this one.
    seconds_paid: u64,
    line: ProgressBar,
    /// Whether the track's tally has this play's outcome.
    is_counted: bool,
}

impl Play {
    /// `seconds` of the track were delivered at `price_per_chunk`.
    pub(crate) fn delivered(&self, seconds: u64, price_per_chunk: u64) {
        // A chunk is charged once the next one starts, so the one playing
        // is not money yet.
        let seconds_sold = seconds.saturating_sub(self.seconds_paid);
        let chunks_charged = seconds_sold.saturating_sub(1) / self.seconds_per_chunk;
        let charged = chunks_charged.saturating_mul(price_per_chunk);
        let line = live_line(&self.track, seconds, charged, terminal_columns());
        self.line.set_message(line);
        let mut takings = self.screen.takings();
        let live = takings.live.get_mut(&self.number);
        live.expect("a play is live until it drops").charged = charged;
        self.screen.refresh_total(&takings);
    }

    /// The play ended, and `end` is what it really charged.
    pub(crate) fn ended(mut self, end: &StreamEnd) {
        let charged = match end.total_charged.parse::<u64>() {
            Ok(charged) => charged,
            Err(error) => {
                self.screen
                    .warn(&format!("unreadable charge {}: {error}", end.total_charged));
                0
            }
        };
        let mut takings = self.screen.takings();
        // Its running charges give way to the final ones.
        takings.live.remove(&self.number);
        let tally = takings.tally(&self.track);
        tally.ended(Outcome::of(end.reason), charged);
        self.is_counted = true;
        let line = ended_line(&self.track, self.number, end, charged);
        match self.screen.mode {
            ScreenMode::Live => {
                drop(takings);
                self.screen.print(&line);
            }
            ScreenMode::Lines => {
                let so_far = format!("· {} from {}", dollars(tally.charged), tally.story());
                drop(takings);
                self.screen.print(&format!("{line}  {}", so_far.dimmed()));
            }
            ScreenMode::Json => {
                let fields = serde_json::json!({
                    "track": self.track.slug,
                    "play": self.number,
                    "reason": end.reason,
                    "seconds": end.units_delivered,
                    "charged": charged,
                    "track_charged": tally.charged,
                    "track_listeners": tally.listeners(),
                    "track_playing": tally.playing,
                    "track_completed": tally.completed,
                    "track_interrupted": tally.interrupted,
                });
                drop(takings);
                self.screen.log("INFO", "play ended", fields);
            }
        }
    }
}

/// However a play ends, a producer cancelled midway included, its live line
/// goes with it. One that never reported its end was interrupted, and charged
/// nothing this screen can vouch for.
impl Drop for Play {
    fn drop(&mut self) {
        self.line.finish_and_clear();
        let mut takings = self.screen.takings();
        takings.live.remove(&self.number);
        if !self.is_counted {
            takings.tally(&self.track).ended(Outcome::Interrupted, 0);
        }
        self.screen.refresh_total(&takings);
    }
}

/// Print the banner that opens the screen; nothing for an agent.
pub(crate) fn print_banner() {
    let banner = render_pay_banner(PAY_SH_TAGLINE.dimmed());
    if !banner.is_empty() {
        eprintln!("{banner}\n");
    }
}

/// The startup screen under the banner.
pub(crate) fn print_offer(offer: &Offer<'_>) {
    for line in offer_lines(offer) {
        eprintln!("{line}");
    }
}

fn offer_lines(offer: &Offer<'_>) -> Vec<String> {
    assert!(!offer.tracks.is_empty(), "a gate has something to sell");
    let field = |label: &str, value: String| format!("{}  {value}", format!("{label:<8}").dimmed());
    let hourly = offer.price_per_chunk.saturating_mul(3_600) / offer.seconds_per_chunk;
    let mut lines = vec![
        String::new(),
        field("network", format!("sandbox {}", "· play money".dimmed())),
        field(
            "price",
            format!(
                "{} every {} s {}",
                dollars(offer.price_per_chunk).green(),
                offer.seconds_per_chunk,
                format!("· {} per hour of listening", dollars(hourly)).dimmed()
            ),
        ),
        field(
            "wallet",
            link_with_arrow(&short_key(offer.recipient), offer.recipient_url),
        ),
        String::new(),
    ];
    let listed = &offer.tracks[..offer.tracks.len().min(TRACKS_LISTED_MAX)];
    let title_columns = listed
        .iter()
        .map(|track| columns(&fit(&track.title, TITLE_COLUMNS_MAX)))
        .max()
        .unwrap_or(0);
    for track in listed {
        let title = fit(&track.title, title_columns);
        let padding = " ".repeat(title_columns - columns(&title));
        let seconds = track.seconds() as u64;
        let price = seconds
            .div_ceil(offer.seconds_per_chunk)
            .saturating_mul(offer.price_per_chunk);
        lines.push(format!(
            "{} {}{padding}  {:>7}  {}",
            "♪".green(),
            link(&title, &format!("{}/{}", offer.url, track.slug)).bold(),
            clock(seconds).dimmed(),
            dollars(price).green(),
        ));
    }
    let unlisted = offer.tracks.len() - listed.len();
    if unlisted > 0 {
        let more = format!("  and {unlisted} more at {}/", offer.url);
        lines.push(more.dimmed().to_string());
    }
    lines.push(String::new());
    lines
}

/// Print a command for someone to listen with.
pub(crate) fn print_listen(label: &str, command: &str) {
    eprintln!("{}\n  {}\n", label.dimmed(), command.cyan());
}

fn live_line(track: &Track, seconds: u64, charged: u64, terminal_columns: usize) -> String {
    let flexible = terminal_columns.saturating_sub(LIVE_LINE_FIXED_COLUMNS);
    let bar_columns = (flexible / 2).clamp(BAR_COLUMNS_MIN, BAR_COLUMNS_MAX);
    let title_columns = flexible
        .saturating_sub(bar_columns)
        .clamp(BAR_COLUMNS_MIN, TITLE_COLUMNS_MAX);
    let length = track.seconds() as u64;
    format!(
        "{}  {}  {} {}  {}",
        fit(&track.title, title_columns).bold(),
        progress_bar(seconds, length, bar_columns),
        clock(seconds),
        format!("/ {}", clock(length)).dimmed(),
        format!("+{}", dollars(charged)).green(),
    )
}

fn progress_bar(done: u64, length: u64, bar_columns: usize) -> String {
    assert!(bar_columns >= BAR_COLUMNS_MIN);
    let filled = (done.min(length) as usize * bar_columns) / (length.max(1) as usize);
    let mut bar: String = (0..filled)
        .map(|column| {
            let (r, g, b) = blend(column, bar_columns - 1);
            "━".truecolor(r, g, b).to_string()
        })
        .collect();
    bar.push_str(&"─".repeat(bar_columns - filled).dimmed().to_string());
    bar
}

/// The bar's color at `column` of `last_column`.
fn blend(column: usize, last_column: usize) -> (u8, u8, u8) {
    let position = column as f32 / last_column.max(1) as f32;
    let channel = |from: u8, to: u8| {
        (f32::from(from) + (f32::from(to) - f32::from(from)) * position).round() as u8
    };
    (
        channel(BAR_START.0, BAR_END.0),
        channel(BAR_START.1, BAR_END.1),
        channel(BAR_START.2, BAR_END.2),
    )
}

fn total_line(takings: &Takings) -> String {
    if takings.plays == 0 && !takings.openings.is_empty() {
        return "your first listener is paying".dimmed().to_string();
    }
    if takings.plays == 0 {
        return "waiting for your first listener".dimmed().to_string();
    }
    let listening = match takings.live.len() {
        0 => "nobody listening".dimmed().to_string(),
        count => format!("{count} listening"),
    };
    let plays = match takings.plays {
        1 => "1 play".to_string(),
        count => format!("{count} plays"),
    };
    format!(
        "{} earned {} {listening} {}",
        dollars(takings.earned()).green().bold(),
        "·".dimmed(),
        format!("· {plays} · {} paid out", dollars(takings.settled)).dimmed(),
    )
}

fn ended_line(track: &Track, number: u64, end: &StreamEnd, charged: u64) -> String {
    let at = clock(end.units_delivered);
    let (mark, story) = match end.reason {
        EndReason::Complete => ("✓".green().to_string(), format!("played all {at}")),
        EndReason::ClientClosed => ("■".dimmed().to_string(), format!("left at {at}")),
        EndReason::MaxChunks => (
            "■".dimmed().to_string(),
            format!("reached the limit at {at}"),
        ),
        EndReason::PaymentTimeout => ("■".yellow().to_string(), format!("stopped paying at {at}")),
        EndReason::PaymentFailed => ("✗".red().to_string(), format!("payment refused at {at}")),
        EndReason::PaymentUnresolved => (
            "✗".red().to_string(),
            format!("payment not confirmed at {at}"),
        ),
        // `Unknown` is for reasons read off the wire; the server never ends
        // a stream with it.
        EndReason::Error | EndReason::Unknown => ("✗".red().to_string(), format!("failed at {at}")),
    };
    format!(
        "{mark} {}  {}  {}",
        fit(&track.title, TITLE_COLUMNS_MAX),
        format!("#{number} {story}").dimmed(),
        format!("+{}", dollars(charged)).green().bold(),
    )
}

/// `$0.105`: at least cents, and every micro-unit that is not zero.
pub(crate) fn dollars(amount: u64) -> String {
    let text = crate::commands::format_stablecoin_amount(amount);
    match text.split_once('.') {
        None => format!("${text}.00"),
        Some((whole, fraction)) => format!("${whole}.{fraction:0<2}"),
    }
}

fn short_key(key: &str) -> String {
    match (key.get(..4), key.get(key.len().saturating_sub(4)..)) {
        (Some(head), Some(tail)) if key.len() > 8 => format!("{head}…{tail}"),
        _ => key.to_string(),
    }
}

pub(crate) fn columns(text: &str) -> usize {
    Span::raw(text).width()
}

/// `text`, cut with an ellipsis to at most `columns_max` columns.
pub(crate) fn fit(text: &str, columns_max: usize) -> String {
    if columns(text) <= columns_max {
        return text.to_string();
    }
    let mut kept = String::new();
    for character in text.chars() {
        kept.push(character);
        if columns(&kept) >= columns_max {
            kept.pop();
            break;
        }
    }
    format!("{}…", kept.trim_end())
}

fn terminal_columns() -> usize {
    crossterm::terminal::size().map_or(TERMINAL_COLUMNS_DEFAULT, |(width, _)| usize::from(width))
}

#[cfg(test)]
#[path = "media_screen_tests.rs"]
pub(crate) mod tests;
