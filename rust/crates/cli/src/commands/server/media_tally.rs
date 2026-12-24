//! What each track earned, from how many people, and how its plays ended.

use std::collections::HashSet;

use owo_colors::OwoColorize;
use pay_kit::x402::protocol::stream::EndReason;

use super::media_screen::{TITLE_COLUMNS_MAX, columns, dollars, fit};

/// Tracks on the scoreboard. More would push the finished plays off a small
/// terminal; the total under it still counts the others.
const TALLIES_SHOWN_MAX: usize = 8;

/// Distinct listeners remembered per track: 44 bytes of address each, so a
/// popular track stays within a few megabytes however long the gate runs.
const LISTENERS_REMEMBERED_MAX: usize = 50_000;

/// How a play counts on the scoreboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Played to the track's end.
    Completed,
    /// Stopped before it, for whatever reason.
    Interrupted,
}

impl Outcome {
    pub(crate) fn of(reason: EndReason) -> Self {
        match reason {
            EndReason::Complete => Self::Completed,
            EndReason::ClientClosed
            | EndReason::MaxChunks
            | EndReason::PaymentTimeout
            | EndReason::PaymentFailed
            | EndReason::PaymentUnresolved
            | EndReason::Error
            | EndReason::Unknown => Self::Interrupted,
        }
    }
}

/// One track's plays since the gate started. Money is in USDC micro-units.
#[derive(Default)]
pub(crate) struct Tally {
    pub(crate) title: String,
    /// The wallets that paid for it.
    listeners: HashSet<String>,
    pub(crate) playing: u64,
    pub(crate) completed: u64,
    pub(crate) interrupted: u64,
    /// Charged by plays that ended.
    pub(crate) charged: u64,
}

impl Tally {
    pub(crate) fn new(title: &str) -> Self {
        Self {
            title: title.to_string(),
            ..Self::default()
        }
    }

    pub(crate) fn started(&mut self, listener: &str) {
        self.playing += 1;
        if self.listeners.len() < LISTENERS_REMEMBERED_MAX {
            self.listeners.insert(listener.to_string());
        }
    }

    pub(crate) fn ended(&mut self, outcome: Outcome, charged: u64) {
        assert!(self.playing > 0, "a play starts before it ends");
        self.playing -= 1;
        self.charged = self.charged.saturating_add(charged);
        match outcome {
            Outcome::Completed => self.completed += 1,
            Outcome::Interrupted => self.interrupted += 1,
        }
    }

    pub(crate) fn listeners(&self) -> usize {
        self.listeners.len()
    }

    /// `3 listeners · 2 completed · 1 interrupted`, without what is zero.
    pub(crate) fn story(&self) -> String {
        let more = if self.listeners() == LISTENERS_REMEMBERED_MAX {
            "+"
        } else {
            ""
        };
        let people = match self.listeners() {
            1 => "1 listener".to_string(),
            count => format!("{count}{more} listeners"),
        };
        let counts = [
            (self.playing, "playing"),
            (self.completed, "completed"),
            (self.interrupted, "interrupted"),
        ];
        counts
            .iter()
            .filter(|(count, _)| *count > 0)
            .fold(people, |story, (count, what)| {
                format!("{story} · {count} {what}")
            })
    }
}

/// The scoreboard: the tracks that earned most first. `earned` pairs each
/// tally with its charges so far, live plays included.
pub(crate) fn scoreboard(mut earned: Vec<(&Tally, u64)>, terminal_columns: usize) -> Vec<String> {
    earned.sort_by(|(a, a_earned), (b, b_earned)| {
        b_earned.cmp(a_earned).then_with(|| a.title.cmp(&b.title))
    });
    let unlisted = earned.len().saturating_sub(TALLIES_SHOWN_MAX);
    earned.truncate(TALLIES_SHOWN_MAX);
    let money_columns = widest(earned.iter().map(|(_, earned)| columns(&dollars(*earned))));
    let story_columns = widest(earned.iter().map(|(tally, _)| columns(&tally.story())));
    // Mark, gaps and one spare column: a wrapped line would break the redraw.
    let title_room = terminal_columns
        .saturating_sub(money_columns + story_columns + 7)
        .clamp(8, TITLE_COLUMNS_MAX);
    let title_columns = widest(
        earned
            .iter()
            .map(|(tally, _)| columns(&fit(&tally.title, title_room))),
    );
    let mut lines: Vec<String> = earned
        .iter()
        .map(|(tally, earned)| {
            let title = fit(&tally.title, title_room);
            let padding = " ".repeat(title_columns - columns(&title));
            format!(
                "{} {}{padding}  {}  {}",
                "♪".green(),
                title.bold(),
                format!("{:>money_columns$}", dollars(*earned)).green(),
                tally.story().dimmed(),
            )
        })
        .collect();
    if unlisted > 0 {
        lines.push(format!("  and {unlisted} more").dimmed().to_string());
    }
    lines
}

fn widest(widths: impl Iterator<Item = usize>) -> usize {
    widths.max().unwrap_or(0)
}

#[cfg(test)]
#[path = "media_tally_tests.rs"]
mod tests;
