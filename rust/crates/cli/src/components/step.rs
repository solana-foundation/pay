//! One slow thing the user waits for: a live line, then a line that stays.

use std::time::{Duration, Instant};

use indicatif::{ProgressBar, ProgressStyle};
use owo_colors::OwoColorize;

/// Time between animation frames: lively, and cheap to redraw over SSH.
const FRAME_INTERVAL: Duration = Duration::from_millis(140);

/// A small equalizer. indicatif shows the last frame once a line is done.
const EQUALIZER: &[&str] = &["▂▅▃", "▄▇▂", "▆▃▅", "▃▂▇", "▇▄▃", "▅▆▂", "▂▃▆", "   "];

/// A spinner and a running clock, then a line that stays. Dropped without
/// `done`, as on an error, it just clears.
pub(crate) struct Step {
    line: ProgressBar,
    started: Instant,
}

impl Step {
    pub(crate) fn begin(message: &str) -> Self {
        let line = ProgressBar::new_spinner();
        animate(&line, "{spinner:.green} {msg} {elapsed:.dim}");
        if line.is_hidden() {
            // Nothing can redraw here, so say it once.
            eprintln!("{message}");
        }
        line.set_message(message.to_string());
        Self {
            line,
            started: Instant::now(),
        }
    }

    pub(crate) fn done(self, message: &str) {
        let seconds = self.started.elapsed().as_secs();
        self.line.finish_and_clear();
        eprintln!(
            "{} {message} {}",
            "✓".green(),
            format!("in {}", clock(seconds)).dimmed()
        );
    }
}

impl Drop for Step {
    fn drop(&mut self) {
        self.line.finish_and_clear();
    }
}

/// Style `line` with the equalizer as its spinner and keep it moving.
pub(crate) fn animate(line: &ProgressBar, template: &str) {
    let style = ProgressStyle::with_template(template)
        .expect("a constant, valid template")
        .tick_strings(EQUALIZER);
    line.set_style(style);
    line.enable_steady_tick(FRAME_INTERVAL);
}

/// `seconds` as `m:ss`, or `h:mm:ss` from an hour.
pub(crate) fn clock(seconds: u64) -> String {
    let (hours, minutes, seconds) = (seconds / 3_600, seconds / 60 % 60, seconds % 60);
    if hours == 0 {
        format!("{minutes}:{seconds:02}")
    } else {
        format!("{hours}:{minutes:02}:{seconds:02}")
    }
}
