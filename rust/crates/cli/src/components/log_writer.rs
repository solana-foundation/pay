//! Where log lines go: stderr, around whatever is redrawing itself there.

use std::io::Write;
use std::sync::OnceLock;

use indicatif::MultiProgress;

/// The live lines of this process, once a command has some. Set at most once:
/// one command runs per process.
static LIVE_LINES: OnceLock<MultiProgress> = OnceLock::new();

/// From now on, take `lines` off the screen while a log line is written. A
/// write in the middle of them would leave a stale copy behind.
pub(crate) fn write_logs_around(lines: &MultiProgress) {
    let is_first = LIVE_LINES.set(lines.clone()).is_ok();
    assert!(is_first, "one live screen per process");
}

/// A `tracing` writer for stderr that keeps live lines intact.
pub(crate) struct LogWriter;

impl Write for LogWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        match LIVE_LINES.get() {
            Some(lines) => lines.suspend(|| std::io::stderr().write(bytes)),
            None => std::io::stderr().write(bytes),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stderr().flush()
    }
}
