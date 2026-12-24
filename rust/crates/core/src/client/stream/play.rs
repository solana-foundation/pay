//! One play of a metered stream, from its first byte to its last: what is
//! tried, in which order, and what each failure leads to.
//!
//! Nothing here opens a socket or signs. All of that goes through a
//! [`Connector`], so every path is tested with one that answers from a script,
//! on a clock that does not run.

use std::time::Duration;

use async_trait::async_trait;
use pay_kit::x402::client::stream::{AbortReason, StreamError, StreamLimits, StreamSummary};
use pay_kit::x402::protocol::stream::{EndReason, ReplayGrant, ResumeTarget, StreamEnd};
use tokio::io::AsyncWrite;

use crate::{Error, Result};

/// Times one play takes its stream up again after a pause outlasted the
/// seller's patience. Each pause that long is at least a minute, usually ten.
const RESUMES_MAX: u32 = 100;

/// Tries to resume a stream whose last connection the seller still counts, and
/// the wait between them: it notices a closed one within moments.
const BUSY_ATTEMPTS_MAX: u32 = 10;
const BUSY_RETRY_DELAY: Duration = Duration::from_millis(500);

/// Where the decoded bytes go.
pub(super) type Sink<'a> = dyn AsyncWrite + Unpin + Send + 'a;

/// Which 402 a connection is made against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Offer {
    /// The one the wallet approved, while it is recent.
    Held,
    /// One fetched for this connection.
    Fresh,
}

/// What a play needs of the seller, the chain and the wallet.
#[async_trait]
pub(super) trait Connector: Send {
    /// Pay for chunk 1 and play until the connection ends.
    async fn open(
        &mut self,
        offer: Offer,
        limits: StreamLimits,
        sink: &mut Sink<'_>,
    ) -> std::result::Result<StreamSummary, StreamError>;

    /// Take a paid stream up again and play until the connection ends.
    async fn resume(
        &mut self,
        offer: Offer,
        target: &ResumeTarget,
        limits: StreamLimits,
        sink: &mut Sink<'_>,
    ) -> std::result::Result<StreamSummary, StreamError>;

    /// What the wallet can have again, by the last receipt.
    fn granted(&self) -> Option<&ReplayGrant>;

    /// Forget the channel of an open the seller refused: it never was.
    fn discard_channel(&mut self) -> Result<()>;

    /// Fund the wallet if it cannot cover the budget. Returns whether it did,
    /// so the open is worth another try.
    async fn fund_if_short(&mut self) -> bool;
}

/// Where a play begins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Start {
    New,
    /// With what was paid for before.
    Replay(ResumeTarget),
}

/// What the wallet pays with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Money {
    Real,
    /// A sandbox's, which costs nothing to sign away twice.
    Play,
}

/// A play the wallet approved.
#[derive(Debug, Clone)]
pub(super) struct Play {
    pub(super) start: Start,
    pub(super) limits: StreamLimits,
    pub(super) price_per_chunk: u64,
    pub(super) money: Money,
}

impl Play {
    /// Play until the seller ends the stream, taking it up again when a pause
    /// outlasts the seller's patience.
    pub(super) async fn run(
        &self,
        connector: &mut dyn Connector,
        sink: &mut Sink<'_>,
    ) -> Result<StreamSummary> {
        let first = match &self.start {
            Start::New => self.open(connector, sink).await,
            Start::Replay(target) => {
                resume_when_free(connector, Offer::Held, target, self.limits, sink).await
            }
        };
        let mut summary = first.map_err(pay_error)?;
        for _ in 0..RESUMES_MAX {
            let Some(target) = next_position(&summary, connector.granted()) else {
                return Ok(summary);
            };
            let limits = self.limits_after(&summary);
            match resume_when_free(connector, Offer::Fresh, &target, limits, sink).await {
                Ok(more) => summary = joined(summary, more)?,
                // Too late to go on, but everything until here did play.
                Err(StreamError::ReplayGone) => return Ok(summary),
                Err(error) => return Err(pay_error(error)),
            }
        }
        Ok(summary)
    }

    /// Open the stream. In a sandbox, an open the seller could not check on
    /// chain is sent again, once; not with real money, where that would sign a
    /// second deposit. A sandbox wallet that turns out to be short is funded
    /// and the stream opened again, also once. Finding out from the refusal
    /// keeps every other play from waiting for a refill it does not need.
    async fn open(
        &self,
        connector: &mut dyn Connector,
        sink: &mut Sink<'_>,
    ) -> std::result::Result<StreamSummary, StreamError> {
        let refusal = match connector.open(Offer::Held, self.limits, sink).await {
            // Only a refused open is tried again: nothing was served or
            // charged, and the sink is untouched.
            Err(StreamError::Open(reason)) if self.money == Money::Play => reason,
            result => return result,
        };
        let is_worth_retrying = is_unchecked(&refusal) || connector.fund_if_short().await;
        if !is_worth_retrying {
            return Err(StreamError::Open(refusal));
        }
        connector
            .discard_channel()
            .map_err(|error| StreamError::Open(error.to_string()))?;
        connector.open(Offer::Fresh, self.limits, sink).await
    }

    /// The limits less what was paid so far. Counted in receipts the wallet
    /// checked against its own signatures: the seller's word for the total
    /// would let it have the budget again after every pause.
    fn limits_after(&self, summary: &StreamSummary) -> StreamLimits {
        let bought = summary.receipts_applied;
        let spent = bought.saturating_mul(self.price_per_chunk);
        StreamLimits {
            max_chunks: self.limits.max_chunks.map(|max| max.saturating_sub(bought)),
            max_total: self.limits.max_total.map(|max| max.saturating_sub(spent)),
        }
    }
}

/// Resume, waiting for the seller to notice that the last connection closed.
async fn resume_when_free(
    connector: &mut dyn Connector,
    first_offer: Offer,
    target: &ResumeTarget,
    limits: StreamLimits,
    sink: &mut Sink<'_>,
) -> std::result::Result<StreamSummary, StreamError> {
    let mut offer = first_offer;
    for _ in 1..BUSY_ATTEMPTS_MAX {
        let result = connector.resume(offer, target, limits, sink).await;
        if !matches!(result, Err(StreamError::ReplayBusy)) {
            return result;
        }
        tokio::time::sleep(BUSY_RETRY_DELAY).await;
        // Each try signs a new challenge: the last one is spent.
        offer = Offer::Fresh;
    }
    connector.resume(offer, target, limits, sink).await
}

/// Where to take the stream up again after `summary`, when it stopped only
/// because no payment came in time and the seller replays what was paid. The
/// position is what was delivered: the pipe to the player has all of it.
fn next_position(summary: &StreamSummary, granted: Option<&ReplayGrant>) -> Option<ResumeTarget> {
    let end = summary.end.as_ref()?;
    if end.reason != EndReason::PaymentTimeout {
        return None;
    }
    let start = summary.resumed.as_ref().map_or(0, |resumed| resumed.from);
    Some(ResumeTarget {
        id: granted?.id.clone(),
        // No stream is that long: a seller that says so is not resumed.
        from: start.checked_add(end.units_delivered)?,
    })
}

/// Two connections of one play, as one summary.
fn joined(first: StreamSummary, second: StreamSummary) -> Result<StreamSummary> {
    let end = match (first.end, second.end) {
        (Some(before), Some(after)) => Some(StreamEnd {
            chunks_purchased: before
                .chunks_purchased
                .saturating_add(after.chunks_purchased),
            units_delivered: before.units_delivered.saturating_add(after.units_delivered),
            total_charged: charged(&before)?
                .saturating_add(charged(&after)?)
                .to_string(),
            reason: after.reason,
        }),
        (before, after) => after.or(before),
    };
    let mut refill_outcomes = first.refill_outcomes;
    refill_outcomes.extend(second.refill_outcomes);
    Ok(StreamSummary {
        resumed: first.resumed,
        end,
        payments_sent: first.payments_sent + second.payments_sent,
        receipts_applied: first.receipts_applied + second.receipts_applied,
        refill_outcomes,
        bytes_written: first.bytes_written + second.bytes_written,
    })
}

fn charged(end: &StreamEnd) -> Result<u64> {
    end.total_charged
        .parse()
        .map_err(|e| Error::X402(format!("stream total {:?}: {e}", end.total_charged)))
}

/// Whether a refused open's `reason` blames no particular check: x402's
/// catch-all, which a seller sends when its own chain reads failed.
fn is_unchecked(reason: &str) -> bool {
    reason.ends_with("transaction_failed")
}

/// A stream failure as pay reports it.
pub(super) fn pay_error(error: StreamError) -> Error {
    match error {
        StreamError::Open(reason) if is_unchecked(&reason) => Error::X402(
            "the seller could not verify the payment on chain, so the stream did not start; \
             nothing was charged, try again (transaction_failed)"
                .into(),
        ),
        StreamError::ReplayGone => {
            Error::ReplayGone("The seller no longer replays what you paid for")
        }
        // The sink's reader went away (a player quit, a pipe closed): the
        // caller tells that apart from a failed payment.
        StreamError::Sink(io) => Error::Io(io),
        StreamError::Aborted {
            reason: AbortReason::MaxChunks | AbortReason::MaxTotal,
            ..
        } => Error::PaymentRejected(
            "the stream reached its budget before its end; a larger --budget plays the rest".into(),
        ),
        other => Error::X402(format!("metered stream: {other}")),
    }
}

#[cfg(test)]
#[path = "play_tests.rs"]
mod tests;
