//! Paying x402 metered streams (x402 `streaming.md`) from pay's wallet.
//!
//! pay-kit's [`StreamClient`] runs the wire protocol: it opens the stream,
//! decodes the SSE frames, writes the application bytes to a sink and pays
//! every refill through a [`RefillGuard`]. This module adds what pay owns:
//!
//! 1. [`probe_stream`] reads the open offer and keeps its `batch-settlement`
//!    entry, the only scheme pay streams with;
//! 2. [`ApprovedStream::approve`] runs pay's route resolution, network-intent
//!    check and wallet approval once, for the stream's whole budget;
//! 3. [`ApprovedStream::run`] escrows that budget in one channel and pays
//!    every chunk from it, refusing an open whose terms changed since the
//!    approval;
//! 4. what was paid is remembered ([`PaidStreams`]), and a later run resumes the
//!    stream: the paid part comes again, free, then the rest is paid from the
//!    same channel.
//!
//! [`RefillGuard`]: pay_kit::x402::client::stream::RefillGuard

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use pay_kit::x402::PAYMENT_REQUIRED_HEADER;
use pay_kit::x402::batch_settlement::{BATCH_SETTLEMENT_SCHEME, BatchRequirements};
use pay_kit::x402::client::batch_settlement::BatchChannel;
use pay_kit::x402::client::stream::{
    AbortReason, BatchStreamPayer, DataEncoding, StreamClient, StreamLimits, StreamPayer,
};
use pay_kit::x402::protocol::stream::{
    EndReason, OfferedRequirements, OpenStreamOffer, PaymentRequiredFrame, PaymentResponseFrame,
    PinnedTerms, ReplayGrant, ResumeTarget, StreamEnd, StreamOffer,
};
use tokio::io::AsyncWrite;
use tracing::{debug, warn};

pub use pay_kit::x402::client::stream::{StreamError, StreamSummary};

use super::paid_streams::{PaidChannel, PaidStream, PaidStreams};
use crate::accounts::AccountsStore;
use crate::{Error, Result};

/// Largest budget one stream may approve, in base units of a six-decimal
/// stablecoin (10 USDC). A stream escrows its whole budget up front.
pub const STREAM_BUDGET_MAX_BASE_UNITS: u64 = 10_000_000;

/// Budget when the caller names none, in base units (0.10 USDC).
pub const STREAM_BUDGET_DEFAULT_BASE_UNITS: u64 = 100_000;

/// Most chunks one stream may buy, whatever the budget allows: at two
/// seconds a chunk, about 55 hours.
pub const STREAM_CHUNKS_MAX: u64 = 100_000;

/// Longest the payer may take to sign one refill. A refill the server does
/// not receive in time pauses the stream, then ends it at its refill timeout.
pub const REFILL_SIGN_TIMEOUT: Duration = Duration::from_secs(15);

/// Longest the unpaid probe of a stream's open offer may take.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// Oldest probed offer that is still paid as it is. Its blockhash lives about
/// 60 seconds and may already be up to 45 old (pay-kit's `BlockhashCache`);
/// someone who thought about the price for longer gets a fresh offer.
const OFFER_AGE_MAX: Duration = Duration::from_secs(15);

/// Longest the paid open may wait for response headers, and a refill for its
/// answer. Verifying an open reads the chain several times, and a slow RPC
/// (the hosted sandbox at its worst) takes tens of seconds over that.
pub const STREAM_REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

/// Largest `PAYMENT-REQUIRED` header the probe decodes, base64 included.
const PAYMENT_REQUIRED_HEADER_BYTES_MAX: usize = 64 * 1024;

/// Times one play takes its stream up again after a pause outlasted the
/// seller's patience. Each pause that long is at least a minute, usually ten.
const RESUMES_MAX: u32 = 100;

/// Tries to resume a stream whose last connection the seller still counts, and
/// the wait between them: it notices a closed one within moments.
const BUSY_ATTEMPTS_MAX: u32 = 10;
const BUSY_RETRY_DELAY: Duration = Duration::from_millis(500);

/// Decimals the budget is denominated in: pay's caps are stablecoin
/// micro-units, so only six-decimal assets are priced.
const BUDGET_DECIMALS: u8 = 6;

/// How much one stream may spend, in base units of the offered stablecoin.
/// Built only through [`StreamBudget::new`], which enforces the bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamBudget(u64);

impl StreamBudget {
    /// A budget of `base_units`, in `1..=STREAM_BUDGET_MAX_BASE_UNITS`.
    pub fn new(base_units: u64) -> Result<Self> {
        if base_units == 0 {
            return Err(Error::RequestValidation(
                "the stream budget must be positive".into(),
            ));
        }
        if base_units > STREAM_BUDGET_MAX_BASE_UNITS {
            return Err(Error::RequestValidation(format!(
                "the stream budget {base_units} is above the limit of {STREAM_BUDGET_MAX_BASE_UNITS} base units"
            )));
        }
        Ok(Self(base_units))
    }

    /// The budget in base units.
    pub fn base_units(self) -> u64 {
        self.0
    }
}

/// A metered stream's open offer: the resource and the `batch-settlement`
/// entry pay will pay chunk 1 with.
#[derive(Debug, Clone)]
pub struct StreamOpenOffer {
    url: String,
    requirements: BatchRequirements,
    /// The 402 the entry came from, paid as it is while it is recent.
    frame: PaymentRequiredFrame,
    received_at: Instant,
}

impl StreamOpenOffer {
    /// The stream's URL.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The entry chunk 1 will be paid against.
    pub fn requirements(&self) -> &BatchRequirements {
        &self.requirements
    }

    /// What the whole stream costs at most, in base units, when the server
    /// says how many chunks it sells (`maxChunks`). `None` for a stream of
    /// unknown length.
    pub fn full_price(&self) -> Result<Option<u64>> {
        full_price(&self.requirements)
    }

    /// The name of what the stream counts (`second`), when the server says.
    pub fn unit(&self) -> Option<&str> {
        self.open_terms().and_then(|open| open.unit())
    }

    /// What is left to pay after `paid`, when the full price is known.
    pub fn price_after(&self, paid: &PaidStream) -> Result<Option<u64>> {
        let Some(full) = self.full_price()? else {
            return Ok(None);
        };
        let units_per_chunk = self.open_terms().and_then(|open| open.units_per_chunk());
        let chunks_paid = paid.replay.units / units_per_chunk.unwrap_or(1);
        let price = self
            .requirements
            .amount()
            .map_err(|e| Error::InvalidChallenge(format!("stream price: {e}")))?;
        Ok(Some(full.saturating_sub(chunks_paid.saturating_mul(price))))
    }

    /// Whether the seller replays paid units at all.
    pub fn is_replayable(&self) -> bool {
        self.open_terms()
            .is_some_and(|open| open.replay().is_some())
    }

    fn open_terms(&self) -> Option<&OpenStreamOffer> {
        match &self.requirements.extra.stream {
            Some(StreamOffer::Open(open)) => Some(open),
            _ => None,
        }
    }
}

/// Fetch `url` unpaid and read its metered stream offer.
pub async fn probe_stream(url: &str) -> Result<StreamOpenOffer> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(PROBE_TIMEOUT)
        .build()
        .map_err(|e| Error::Config(format!("stream probe client: {e}")))?;
    let response = http
        .get(url)
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .send()
        .await
        .map_err(|e| Error::X402(format!("stream probe of {url} failed: {e}")))?;
    if response.status() != reqwest::StatusCode::PAYMENT_REQUIRED {
        return Err(Error::InvalidChallenge(format!(
            "{url} answered {} instead of 402; it is not a paid stream",
            response.status()
        )));
    }
    let header = response
        .headers()
        .get(PAYMENT_REQUIRED_HEADER)
        .ok_or_else(|| Error::InvalidChallenge("402 without PAYMENT-REQUIRED".into()))?;
    let frame = decode_payment_required(header.as_bytes())?;
    Ok(StreamOpenOffer {
        url: url.to_string(),
        requirements: open_stream_entry(&frame)?,
        frame,
        received_at: Instant::now(),
    })
}

/// Decode a base64 `PAYMENT-REQUIRED` header value.
pub fn decode_payment_required(value: &[u8]) -> Result<PaymentRequiredFrame> {
    if value.len() > PAYMENT_REQUIRED_HEADER_BYTES_MAX {
        return Err(Error::InvalidChallenge(
            "PAYMENT-REQUIRED is too large".into(),
        ));
    }
    let json = base64::engine::general_purpose::STANDARD
        .decode(value)
        .map_err(|e| Error::InvalidChallenge(format!("PAYMENT-REQUIRED is not base64: {e}")))?;
    serde_json::from_slice(&json)
        .map_err(|e| Error::InvalidChallenge(format!("PAYMENT-REQUIRED shape: {e}")))
}

/// The `batch-settlement` entry of an offer that opens a metered stream.
pub fn open_stream_entry(frame: &PaymentRequiredFrame) -> Result<BatchRequirements> {
    let entry = frame
        .accepts
        .iter()
        .filter(|entry| entry.scheme == BATCH_SETTLEMENT_SCHEME)
        .find(|entry| opens_stream(&entry.extra))
        .ok_or_else(|| {
            Error::InvalidChallenge(
                "the 402 offers no batch-settlement metered stream (extra.stream)".into(),
            )
        })?;
    let value = serde_json::to_value(entry)?;
    serde_json::from_value(value)
        .map_err(|e| Error::InvalidChallenge(format!("batch-settlement stream offer: {e}")))
}

/// Whether any advertised x402 offer (decoded JSON, as the runner reports
/// them) opens a metered stream.
pub fn advertises_metered_stream(offers: &[serde_json::Value]) -> bool {
    offers.iter().any(|offer| {
        offer
            .get("extra")
            .and_then(serde_json::Value::as_object)
            .is_some_and(opens_stream)
    })
}

/// Metered streaming is detected from `extra.stream`, never the media type.
fn opens_stream(extra: &serde_json::Map<String, serde_json::Value>) -> bool {
    matches!(
        StreamOffer::from_extra(extra),
        Ok(Some(StreamOffer::Open(_)))
    )
}

/// A stream whose budget the wallet approved; [`ApprovedStream::run`] pays it.
pub struct ApprovedStream {
    offer: StreamOpenOffer,
    pinned: PinnedTerms,
    budget: StreamBudget,
    max_chunks: u64,
    approval: crate::client::x402::StreamEscrowApproval,
    /// What to have again before paying for more.
    paid: Option<PaidStream>,
    streams: PaidStreams,
}

impl ApprovedStream {
    /// Ask the wallet, once, to escrow `limit` for `offer`, or the whole
    /// stream's price when that is less. Runs the same network-intent check
    /// as every other channel payment.
    pub fn approve(
        offer: StreamOpenOffer,
        limit: StreamBudget,
        store: &dyn AccountsStore,
        network_override: Option<&str>,
        account_override: Option<&str>,
    ) -> Result<Self> {
        let budget = escrow_for(&offer.requirements, limit)?;
        let max_chunks = chunks_affordable(&offer.requirements, budget)?;
        let pinned = PinnedTerms::of(&offered(&offer.requirements)?)
            .map_err(|e| Error::InvalidChallenge(format!("stream terms: {e}")))?;
        let approval = crate::client::x402::approve_stream_escrow(
            &offer.requirements,
            budget.base_units(),
            store,
            network_override,
            account_override,
            Some(&offer.url),
        )?;
        Ok(Self {
            offer,
            pinned,
            budget,
            max_chunks,
            approval,
            paid: None,
            streams: PaidStreams::default_path(),
        })
    }

    /// Play what `paid` covers first, free. The budget is then for the rest.
    /// Another wallet than the one that paid cannot have it.
    pub fn replaying(mut self, paid: PaidStream) -> Result<Self> {
        if paid.payer != self.payer_pubkey() {
            return Err(Error::ReplayGone(
                "Another of your wallets paid for this, and only that one can replay it",
            ));
        }
        self.paid = Some(paid);
        Ok(self)
    }

    /// Whether it starts with what an earlier run paid for.
    pub fn is_replaying(&self) -> bool {
        self.paid.is_some()
    }

    /// The paying wallet's address.
    pub fn payer_pubkey(&self) -> String {
        use pay_kit::x402::solana_keychain::SolanaSigner;
        self.approval.signer.pubkey().to_string()
    }

    /// The approved budget.
    pub fn budget(&self) -> StreamBudget {
        self.budget
    }

    /// The stream's URL.
    pub fn url(&self) -> &str {
        &self.offer.url
    }

    /// The mint every chunk is paid in.
    pub fn asset(&self) -> &str {
        &self.offer.requirements.asset
    }

    /// Open the stream, write its decoded bytes to `sink`, and pay every
    /// chunk from one channel escrowing the whole budget. Returns when the
    /// server ends the stream; dropping the future closes it.
    ///
    /// On a sandbox, an open the seller could not check on chain is sent again,
    /// once; not with real money, where that would sign a second deposit. A
    /// sandbox wallet that turns out to be short is funded and the stream
    /// opened again, also once. Finding out from the refusal keeps every other play
    /// from waiting for a refill it does not need.
    pub async fn run<W>(self, sink: &mut W) -> Result<StreamSummary>
    where
        W: AsyncWrite + Unpin,
    {
        let mut payer = self.payer()?;
        let mut summary = match &self.paid {
            Some(paid) => self.replay(paid, &mut payer, sink).await?,
            None => self.open(&mut payer, sink).await?,
        };
        for _ in 0..RESUMES_MAX {
            let Some(target) = next_position(&summary, payer.granted.as_ref()) else {
                return Ok(summary);
            };
            // The listener paused for longer than the seller waits, and is back.
            let offer = probe_stream(&self.offer.url).await?;
            let limits = self.limits_after(&summary)?;
            let more = self
                .resume(&offer, &target, limits, &mut payer, sink)
                .await
                .map_err(pay_error)?;
            summary = joined(summary, more)?;
        }
        Ok(summary)
    }

    /// Have the paid part again, then pay for the rest.
    async fn replay<W>(
        &self,
        paid: &PaidStream,
        payer: &mut ApprovedPayer,
        sink: &mut W,
    ) -> Result<StreamSummary>
    where
        W: AsyncWrite + Unpin,
    {
        let target = ResumeTarget {
            id: paid.replay.id.clone(),
            from: 0,
        };
        let limits = self.limits();
        let result = self.resume(&self.offer, &target, limits, payer, sink).await;
        if matches!(result, Err(StreamError::ReplayGone)) {
            self.streams.forget(paid);
        }
        result.map_err(pay_error)
    }

    async fn resume<W>(
        &self,
        offer: &StreamOpenOffer,
        target: &ResumeTarget,
        limits: StreamLimits,
        payer: &mut ApprovedPayer,
        sink: &mut W,
    ) -> std::result::Result<StreamSummary, StreamError>
    where
        W: AsyncWrite + Unpin,
    {
        let client = stream_client(limits)?;
        let url = &self.offer.url;
        let wallet = self.approval.signer.as_ref();
        let mut frame = offer.frame.clone();
        for _ in 1..BUSY_ATTEMPTS_MAX {
            let result = client
                .resume(url, &frame, target, wallet, payer, sink)
                .await;
            if !matches!(result, Err(StreamError::ReplayBusy)) {
                return result;
            }
            tokio::time::sleep(BUSY_RETRY_DELAY).await;
            // Each try signs a new challenge: the last one is spent.
            frame = probe_stream(url)
                .await
                .map_err(|e| StreamError::Open(e.to_string()))?
                .frame;
        }
        client
            .resume(url, &frame, target, wallet, payer, sink)
            .await
    }

    async fn open<W>(&self, payer: &mut ApprovedPayer, sink: &mut W) -> Result<StreamSummary>
    where
        W: AsyncWrite + Unpin,
    {
        let first = if self.offer.received_at.elapsed() <= OFFER_AGE_MAX {
            self.attempt(Some(&self.offer.frame), payer, sink).await
        } else {
            self.attempt(None, payer, sink).await
        };
        match first {
            // Only a refused open is tried again: nothing was served or
            // charged, and the sink is untouched.
            Err(StreamError::Open(reason)) if self.approval.auto_fund_surfpool => {
                let is_worth_retrying = is_unchecked(&reason) || self.fund_if_short().await;
                if !is_worth_retrying {
                    return Err(pay_error(StreamError::Open(reason)));
                }
                // A refused open leaves a channel that never was.
                *payer = self.payer()?;
                self.attempt(None, payer, sink).await.map_err(pay_error)
            }
            result => result.map_err(pay_error),
        }
    }

    /// Open and pay the stream against `offer`, or a freshly fetched one.
    async fn attempt<W>(
        &self,
        offer: Option<&PaymentRequiredFrame>,
        payer: &mut ApprovedPayer,
        sink: &mut W,
    ) -> std::result::Result<StreamSummary, StreamError>
    where
        W: AsyncWrite + Unpin,
    {
        let client = stream_client(self.limits())?;
        let url = &self.offer.url;
        match offer {
            Some(offer) => client.run_from_offer(url, offer, payer, sink).await,
            None => client.run(url, payer, sink).await,
        }
    }

    /// A payer for the whole play: from the channel of the paid part, if any,
    /// else from a new one.
    fn payer(&self) -> Result<ApprovedPayer> {
        let rpc = Arc::new(pay_types::solana_rpc::confirmed_client(
            self.approval.rpc_url.clone(),
        ));
        let signer: Arc<dyn pay_kit::x402::solana_keychain::TransactionSigner> =
            self.approval.signer.clone();
        let budget = self.budget.base_units();
        let inner = match &self.paid {
            None => BatchStreamPayer::new(signer, rpc, budget),
            Some(paid) => {
                let channel = &paid.channel;
                let id = pay_kit::core::payment_channels::parse_pubkey(&channel.id)
                    .map_err(|e| Error::Config(format!("paid stream channel: {e}")))?;
                let config = channel.config.clone();
                let tracker = BatchChannel::new(id, config, channel.charged, channel.deposit);
                BatchStreamPayer::resume(signer, rpc, tracker, budget)
            }
        };
        Ok(ApprovedPayer {
            pinned: self.pinned.clone(),
            inner,
            granted: None,
            url: self.offer.url.clone(),
            payer: self.payer_pubkey(),
            network: self.offer.requirements.network.clone(),
            streams: self.streams.clone(),
        })
    }

    fn limits(&self) -> StreamLimits {
        StreamLimits {
            max_chunks: Some(self.max_chunks),
            max_total: Some(self.budget.base_units()),
        }
    }

    /// The limits less what `summary` already spent of them.
    fn limits_after(&self, summary: &StreamSummary) -> Result<StreamLimits> {
        let end = summary.end.as_ref();
        let spent = end.map_or(Ok(0), charged)?;
        let chunks = end.map_or(0, |end| end.chunks_purchased);
        Ok(StreamLimits {
            max_chunks: Some(self.max_chunks.saturating_sub(chunks)),
            max_total: Some(self.budget.base_units().saturating_sub(spent)),
        })
    }

    /// Fund the sandbox wallet if it cannot cover the budget. Returns whether
    /// it did, so the open is worth another try.
    async fn fund_if_short(&self) -> bool {
        let pubkey = self.payer_pubkey();
        let balance = match self.wallet_balance(&pubkey).await {
            Ok(balance) => balance,
            Err(error) => {
                // A wallet that never held the token has no account to read.
                debug!(%error, "no token balance for the sandbox wallet");
                0
            }
        };
        if balance >= self.budget.base_units() {
            return false;
        }
        match crate::client::sandbox::fund_via_surfpool(&self.approval.rpc_url, &pubkey).await {
            Ok(()) => true,
            Err(error) => {
                warn!(%error, "could not fund the sandbox wallet");
                false
            }
        }
    }

    /// What `owner` holds of the stream's asset, in base units.
    async fn wallet_balance(&self, owner: &str) -> Result<u64> {
        use pay_kit::core::payment_channels::{find_associated_token_address, parse_pubkey};
        let requirements = &self.offer.requirements;
        let key = |text: &str| parse_pubkey(text).map_err(|e| Error::Config(e.to_string()));
        let (account, _) = find_associated_token_address(
            &key(owner)?,
            &key(&requirements.asset)?,
            &key(&requirements.extra.token_program)?,
        );
        let rpc = pay_types::solana_rpc::confirmed_client(self.approval.rpc_url.clone());
        let balance = tokio::task::spawn_blocking(move || rpc.get_token_account_balance(&account))
            .await
            .map_err(|e| Error::Config(format!("balance task: {e}")))?
            .map_err(|e| Error::Config(format!("wallet balance: {e}")))?;
        balance
            .amount
            .parse()
            .map_err(|e| Error::Config(format!("wallet balance {:?}: {e}", balance.amount)))
    }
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
        from: start + end.units_delivered,
    })
}

/// Two connections of one play, as one summary.
fn joined(first: StreamSummary, second: StreamSummary) -> Result<StreamSummary> {
    let end = match (first.end, second.end) {
        (Some(before), Some(after)) => Some(StreamEnd {
            chunks_purchased: before.chunks_purchased + after.chunks_purchased,
            units_delivered: before.units_delivered + after.units_delivered,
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

/// pay-kit's stream client, with pay's limits and timeouts.
fn stream_client(limits: StreamLimits) -> std::result::Result<StreamClient, StreamError> {
    assert!(
        limits.max_chunks.is_some() && limits.max_total.is_some(),
        "pay never runs an uncapped stream"
    );
    Ok(StreamClient::new(limits, DataEncoding::Base64)?
        .with_request_timeout(STREAM_REQUEST_TIMEOUT))
}

/// Whether a refused open's `reason` blames no particular check: x402's
/// catch-all, which a seller sends when its own chain reads failed.
fn is_unchecked(reason: &str) -> bool {
    reason.ends_with("transaction_failed")
}

/// A stream failure as pay reports it.
fn pay_error(error: StreamError) -> Error {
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

/// Run one metered stream with any payer. [`ApprovedStream::run`] is the
/// production caller of the same client; tests drive this with a fake payer.
pub async fn run_stream<P, W>(
    url: &str,
    payer: &mut P,
    limits: StreamLimits,
    sink: &mut W,
) -> Result<StreamSummary>
where
    P: StreamPayer,
    W: AsyncWrite + Unpin,
{
    let client = stream_client(limits).map_err(pay_error)?;
    client.run(url, payer, sink).await.map_err(pay_error)
}

fn full_price(requirements: &BatchRequirements) -> Result<Option<u64>> {
    let price = requirements
        .amount()
        .map_err(|e| Error::InvalidChallenge(format!("stream price: {e}")))?;
    let max_chunks = match &requirements.extra.stream {
        Some(StreamOffer::Open(open)) => open.max_chunks(),
        _ => None,
    };
    // A product past u64 is no usable price: treat it as unknown.
    Ok(max_chunks.and_then(|chunks| chunks.checked_mul(price)))
}

/// The escrow for `offer` under `limit`: no more than the whole stream costs,
/// so a listener with a generous limit does not lock money the stream cannot
/// use, and no less than the server's minimum deposit.
fn escrow_for(requirements: &BatchRequirements, limit: StreamBudget) -> Result<StreamBudget> {
    let Some(full) = full_price(requirements)? else {
        return Ok(limit);
    };
    let needed = full.max(minimum_deposit(requirements)?.unwrap_or(0));
    if needed >= limit.base_units() {
        return Ok(limit);
    }
    StreamBudget::new(needed)
}

fn minimum_deposit(requirements: &BatchRequirements) -> Result<Option<u64>> {
    requirements
        .extra
        .min_deposit
        .as_deref()
        .map(str::parse::<u64>)
        .transpose()
        .map_err(|e| Error::InvalidChallenge(format!("minDeposit: {e}")))
}

/// Chunks `budget` buys at the offer's price, capped by the offer's own
/// `maxChunks` and [`STREAM_CHUNKS_MAX`].
fn chunks_affordable(requirements: &BatchRequirements, budget: StreamBudget) -> Result<u64> {
    let stablecoin = pay_types::Stablecoin::from_mint(&requirements.asset).ok_or_else(|| {
        Error::PaymentRejected(format!(
            "stream budgets are stablecoin-denominated and cannot price asset {}",
            requirements.asset
        ))
    })?;
    if stablecoin.decimals() != BUDGET_DECIMALS {
        return Err(Error::PaymentRejected(format!(
            "stream budgets assume {BUDGET_DECIMALS} decimals; {} has {}",
            requirements.asset,
            stablecoin.decimals()
        )));
    }
    let price = requirements
        .amount()
        .map_err(|e| Error::InvalidChallenge(format!("stream price: {e}")))?;
    if price == 0 {
        return Err(Error::InvalidChallenge(
            "a free chunk is not a paid stream".into(),
        ));
    }
    if price > budget.base_units() {
        return Err(Error::PaymentRejected(format!(
            "one chunk costs {price} base units, above the stream budget of {}",
            budget.base_units()
        )));
    }
    let minimum_deposit = minimum_deposit(requirements)?;
    if minimum_deposit.is_some_and(|minimum| minimum > budget.base_units()) {
        return Err(Error::PaymentRejected(format!(
            "the server's minimum deposit is above the stream budget of {}",
            budget.base_units()
        )));
    }
    let offered_max = match &requirements.extra.stream {
        Some(StreamOffer::Open(open)) => open.max_chunks(),
        _ => None,
    };
    let affordable = (budget.base_units() / price)
        .min(STREAM_CHUNKS_MAX)
        .min(offered_max.unwrap_or(u64::MAX));
    assert!(affordable >= 1, "price <= budget buys at least one chunk");
    Ok(affordable)
}

fn offered(requirements: &BatchRequirements) -> Result<OfferedRequirements> {
    let value = serde_json::to_value(requirements)?;
    Ok(serde_json::from_value(value)?)
}

/// pay-kit's `batch-settlement` payer, held to the terms the wallet approved.
struct ApprovedPayer {
    pinned: PinnedTerms,
    inner: BatchStreamPayer,
    /// What the last receipt lets the wallet have again.
    granted: Option<ReplayGrant>,
    url: String,
    payer: String,
    network: String,
    streams: PaidStreams,
}

impl ApprovedPayer {
    /// Keep the receipt where a later run finds it. Failing to costs a free
    /// replay, not the music playing now.
    fn remember(&self, replay: &ReplayGrant) {
        let Some(channel) = self.inner.channel() else {
            unreachable!("a receipt was just applied to the channel");
        };
        let paid = PaidStream {
            url: self.url.clone(),
            payer: self.payer.clone(),
            network: self.network.clone(),
            replay: replay.clone(),
            channel: PaidChannel {
                id: channel.channel_id().to_string(),
                config: channel.config().clone(),
                charged: channel.charged_cumulative_amount(),
                deposit: channel.deposit(),
            },
        };
        if let Err(error) = self.streams.remember(&paid) {
            warn!(%error, "could not save the receipt for a later replay");
        }
    }
}

#[async_trait]
impl StreamPayer for ApprovedPayer {
    async fn pay_open(
        &mut self,
        offer: &PaymentRequiredFrame,
    ) -> std::result::Result<(String, OfferedRequirements), pay_kit::x402::Error> {
        // This may be a later offer than the probed one, whose terms are all
        // the approval covered.
        let (header, accepted) = self.inner.pay_open(offer).await?;
        if !self.pinned.matches(&accepted) {
            return Err(pay_kit::x402::Error::Other(
                "the stream's terms changed after the budget was approved".into(),
            ));
        }
        Ok((header, accepted))
    }

    async fn pay_refill(
        &mut self,
        chunk: u64,
        offer: &PaymentRequiredFrame,
    ) -> std::result::Result<String, pay_kit::x402::Error> {
        tokio::time::timeout(REFILL_SIGN_TIMEOUT, self.inner.pay_refill(chunk, offer))
            .await
            .map_err(|_| {
                pay_kit::x402::Error::Other(format!(
                    "signing chunk {chunk} took longer than {REFILL_SIGN_TIMEOUT:?}"
                ))
            })?
    }

    fn apply_receipt(
        &mut self,
        receipt: &PaymentResponseFrame,
    ) -> std::result::Result<(), pay_kit::x402::Error> {
        self.inner.apply_receipt(receipt)?;
        if let Some(replay) = &receipt.replay {
            self.remember(replay);
            self.granted = Some(replay.clone());
        }
        Ok(())
    }

    fn abandon(&mut self, chunk: u64) {
        self.inner.abandon(chunk);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const USDC_DEVNET: &str = "4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU";

    fn entry(scheme: &str, amount: &str, stream: serde_json::Value) -> serde_json::Value {
        json!({
            "scheme": scheme,
            "network": "solana:EtWTRABZaYq6iMfeYKouRu166VU2xqa1",
            "amount": amount,
            "asset": USDC_DEVNET,
            "payTo": "CXhrFZJLKqjzmP3sjYLcF4dTeXWKCy9e2SXXZ2Yo6MPY",
            "maxTimeoutSeconds": 300,
            "extra": {
                "feePayer": "CXhrFZJLKqjzmP3sjYLcF4dTeXWKCy9e2SXXZ2Yo6MPY",
                "withdrawDelay": 3600,
                "tokenProgram": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
                "stream": stream,
            },
        })
    }

    fn frame(accepts: Vec<serde_json::Value>) -> PaymentRequiredFrame {
        serde_json::from_value(json!({"x402Version": 2, "accepts": accepts})).unwrap()
    }

    fn open() -> serde_json::Value {
        json!({"chunk": 1, "unit": "second", "unitsPerChunk": 2, "refillAt": 1})
    }

    #[test]
    fn budget_is_positive_and_bounded() {
        assert!(StreamBudget::new(0).is_err());
        assert!(StreamBudget::new(STREAM_BUDGET_MAX_BASE_UNITS + 1).is_err());
        assert_eq!(
            StreamBudget::new(STREAM_BUDGET_MAX_BASE_UNITS)
                .unwrap()
                .base_units(),
            STREAM_BUDGET_MAX_BASE_UNITS
        );
        assert!(StreamBudget::new(STREAM_BUDGET_DEFAULT_BASE_UNITS).is_ok());
    }

    #[test]
    fn the_open_entry_must_be_batch_settlement_with_an_open_stream() {
        let exact = entry("exact", "1000", open());
        let refill = entry(
            "batch-settlement",
            "1000",
            json!({"id": "ms_9f3c7e2a81b44d0e9c6f1a2b3c4d5e6f", "chunk": 2}),
        );
        assert!(open_stream_entry(&frame(vec![exact.clone()])).is_err());
        assert!(open_stream_entry(&frame(vec![refill])).is_err());
        let plain = entry("batch-settlement", "1000", serde_json::Value::Null);
        assert!(open_stream_entry(&frame(vec![plain])).is_err());
        let chosen = open_stream_entry(&frame(vec![
            exact,
            entry("batch-settlement", "1000", open()),
        ]))
        .unwrap();
        assert_eq!(chosen.amount, "1000");
        assert!(matches!(chosen.extra.stream, Some(StreamOffer::Open(_))));
    }

    #[test]
    fn advertised_offers_are_detected_from_extra_stream() {
        let stream = entry("batch-settlement", "1000", open());
        let mut plain = stream.clone();
        plain["extra"].as_object_mut().unwrap().remove("stream");
        assert!(advertises_metered_stream(&[plain.clone(), stream]));
        assert!(!advertises_metered_stream(&[plain]));
        assert!(!advertises_metered_stream(&[]));
    }

    #[test]
    fn payment_required_headers_are_bounded() {
        let oversized = vec![b'A'; PAYMENT_REQUIRED_HEADER_BYTES_MAX + 4];
        assert!(decode_payment_required(&oversized).is_err());
        let json = serde_json::to_vec(&json!({
            "x402Version": 2,
            "accepts": [entry("batch-settlement", "1000", open())],
        }))
        .unwrap();
        let encoded = base64::engine::general_purpose::STANDARD.encode(json);
        let decoded = decode_payment_required(encoded.as_bytes()).unwrap();
        assert_eq!(decoded.accepts.len(), 1);
    }

    fn offer(stream: serde_json::Value) -> BatchRequirements {
        open_stream_entry(&frame(vec![entry("batch-settlement", "1000", stream)])).unwrap()
    }

    fn summary(from: Option<u64>, delivered: u64, reason: &str) -> StreamSummary {
        let replay = json!({
            "id": "ms_9f3c7e2a81b44d0e9c6f1a2b3c4d5e6f", "units": 20, "expiresAt": 1,
        });
        let end = json!({
            "chunksPurchased": 2, "unitsDelivered": delivered, "totalCharged": "2000",
            "reason": reason,
        });
        StreamSummary {
            resumed: from.map(|from| {
                let resume = json!({"chunk": 10, "from": from, "replay": replay});
                serde_json::from_value(resume).unwrap()
            }),
            end: Some(serde_json::from_value(end).unwrap()),
            ..StreamSummary::default()
        }
    }

    #[test]
    fn a_play_that_timed_out_goes_on_where_it_stopped() {
        let grant: ReplayGrant = serde_json::from_value(json!({
            "id": "ms_9f3c7e2a81b44d0e9c6f1a2b3c4d5e6f", "units": 20, "expiresAt": 1,
        }))
        .unwrap();
        let first = summary(None, 4, "payment_timeout");
        let from = |summary: &StreamSummary| next_position(summary, Some(&grant)).map(|t| t.from);
        assert_eq!(from(&first), Some(4));
        assert_eq!(
            next_position(&first, None),
            None,
            "the seller replays nothing"
        );
        // A second pause counts from the start of the play, not of the connection.
        let twice = joined(first, summary(Some(4), 6, "payment_timeout")).unwrap();
        assert_eq!(from(&twice), Some(10));
        let end = twice.end.as_ref().unwrap();
        assert_eq!(
            (end.chunks_purchased, end.total_charged.as_str()),
            (4, "4000")
        );
        let rerun = joined(
            summary(Some(2), 4, "payment_timeout"),
            summary(Some(6), 1, "payment_timeout"),
        );
        assert_eq!(from(&rerun.unwrap()), Some(7));
        assert_eq!(from(&summary(None, 4, "complete")), None);
        assert_eq!(from(&summary(None, 4, "payment_failed")), None);
    }

    #[test]
    fn a_stream_of_known_length_has_a_full_price() {
        let song = json!({"chunk": 1, "unitsPerChunk": 2, "maxChunks": 105});
        assert_eq!(full_price(&offer(song)).unwrap(), Some(105_000));
        assert_eq!(full_price(&offer(open())).unwrap(), None);
        // A total past u64 is no price at all.
        let mut absurd = offer(json!({"chunk": 1, "unitsPerChunk": 2, "maxChunks": 3}));
        absurd.amount = (u64::MAX / 2).to_string();
        assert_eq!(full_price(&absurd).unwrap(), None);
    }

    #[test]
    fn the_escrow_is_the_full_price_within_the_limit() {
        let limit = StreamBudget::new(200_000).unwrap();
        let song = offer(json!({"chunk": 1, "unitsPerChunk": 2, "maxChunks": 105}));
        assert_eq!(escrow_for(&song, limit).unwrap().base_units(), 105_000);
        let tight = StreamBudget::new(100_000).unwrap();
        assert_eq!(escrow_for(&song, tight).unwrap(), tight);
        assert_eq!(escrow_for(&offer(open()), limit).unwrap(), limit);
        // The server's minimum deposit is a floor.
        let mut floored = offer(json!({"chunk": 1, "unitsPerChunk": 2, "maxChunks": 2}));
        floored.extra.min_deposit = Some("5000".into());
        assert_eq!(escrow_for(&floored, limit).unwrap().base_units(), 5_000);
    }

    #[test]
    fn an_unchecked_payment_is_not_blamed_on_the_buyer() {
        let open = |code: &str| {
            let reason = format!("paid open answered 402 Payment Required {code}");
            pay_error(StreamError::Open(reason)).to_string()
        };
        let unchecked = open("transaction_failed");
        assert!(unchecked.starts_with("x402 payment error: the seller could not verify"));
        let refused = open("invalid_payment_requirements");
        assert!(
            refused.contains("invalid_payment_requirements"),
            "{refused}"
        );
        assert!(!refused.contains("MPP"), "{refused}");
    }

    #[test]
    fn the_budget_caps_the_chunks_bought() {
        let budget = StreamBudget::new(10_500).unwrap();
        let requirements =
            open_stream_entry(&frame(vec![entry("batch-settlement", "1000", open())])).unwrap();
        assert_eq!(chunks_affordable(&requirements, budget).unwrap(), 10);

        let capped = json!({"chunk": 1, "unitsPerChunk": 2, "maxChunks": 3});
        let requirements =
            open_stream_entry(&frame(vec![entry("batch-settlement", "1000", capped)])).unwrap();
        assert_eq!(chunks_affordable(&requirements, budget).unwrap(), 3);

        let pricey =
            open_stream_entry(&frame(vec![entry("batch-settlement", "20000", open())])).unwrap();
        assert!(chunks_affordable(&pricey, budget).is_err());

        let mut unpriced = entry("batch-settlement", "1000", open());
        unpriced["asset"] = json!("So11111111111111111111111111111111111111112");
        let unpriced = open_stream_entry(&frame(vec![unpriced])).unwrap();
        assert!(chunks_affordable(&unpriced, budget).is_err());
    }
}
