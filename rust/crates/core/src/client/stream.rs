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
//! What is tried in which order lives in [`play`], which reaches the seller,
//! the chain and the wallet only through its `Connector`; [`wallet`] is the
//! real one.
//!
//! [`RefillGuard`]: pay_kit::x402::client::stream::RefillGuard

use std::time::Duration;

use base64::Engine as _;
use pay_kit::x402::PAYMENT_REQUIRED_HEADER;
use pay_kit::x402::batch_settlement::{BATCH_SETTLEMENT_SCHEME, BatchRequirements};
use pay_kit::x402::client::stream::{DataEncoding, StreamClient, StreamLimits, StreamPayer};
use pay_kit::x402::protocol::stream::{
    OfferedRequirements, OpenStreamOffer, PaymentRequiredFrame, PinnedTerms, ResumeTarget,
    StreamOffer,
};
use tokio::io::AsyncWrite;
use tokio::time::Instant;

pub use pay_kit::x402::client::stream::{StreamError, StreamSummary};

use self::play::{Money, Play, Start, pay_error};
use self::wallet::WalletConnector;
use super::paid_streams::{PaidStream, PaidStreams};
use super::x402::StreamEscrowApproval;
use crate::accounts::AccountsStore;
use crate::{Error, Result};

mod play;
#[cfg(test)]
mod test_support;
mod wallet;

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
    /// The offer in `frame`, a 402 that `url` just sent.
    pub fn from_frame(url: &str, frame: PaymentRequiredFrame) -> Result<Self> {
        Ok(Self {
            url: url.to_string(),
            requirements: open_stream_entry(&frame)?,
            frame,
            received_at: Instant::now(),
        })
    }

    /// The 402 to pay against, while it is recent enough for that.
    fn recent_frame(&self) -> Option<&PaymentRequiredFrame> {
        (self.received_at.elapsed() <= OFFER_AGE_MAX).then_some(&self.frame)
    }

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

    /// What one chunk costs, in base units.
    pub fn price_per_chunk(&self) -> Result<u64> {
        self.requirements
            .amount()
            .map_err(|e| Error::InvalidChallenge(format!("stream price: {e}")))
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
        let price = self.price_per_chunk()?;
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
    StreamOpenOffer::from_frame(url, decode_payment_required(header.as_bytes())?)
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
    approval: StreamEscrowApproval,
    /// What to have again before paying for more.
    paid: Option<PaidStream>,
    /// Where receipts are kept for a later replay.
    streams: PaidStreams,
}

impl ApprovedStream {
    /// Ask the wallet, once, to escrow `limit` for `offer`, or the whole
    /// stream's price when that is less. Runs the same network-intent check
    /// as every other channel payment. Receipts are kept in `streams`.
    pub fn approve(
        offer: StreamOpenOffer,
        limit: StreamBudget,
        store: &dyn AccountsStore,
        streams: PaidStreams,
        network_override: Option<&str>,
        account_override: Option<&str>,
    ) -> Result<Self> {
        let budget = escrow_for(&offer.requirements, limit)?;
        // Before the wallet is asked: an offer that cannot be paid needs no
        // approval.
        chunks_affordable(&offer.requirements, budget)?;
        let approval = super::x402::approve_stream_escrow(
            &offer.requirements,
            budget.base_units(),
            store,
            network_override,
            account_override,
            Some(&offer.url),
        )?;
        Self::approved(offer, budget, approval, streams)
    }

    /// `offer`, once the wallet agreed to escrow `budget` for it.
    fn approved(
        offer: StreamOpenOffer,
        budget: StreamBudget,
        approval: StreamEscrowApproval,
        streams: PaidStreams,
    ) -> Result<Self> {
        let max_chunks = chunks_affordable(&offer.requirements, budget)?;
        let pinned = PinnedTerms::of(&offered(&offer.requirements)?)
            .map_err(|e| Error::InvalidChallenge(format!("stream terms: {e}")))?;
        Ok(Self {
            offer,
            pinned,
            budget,
            max_chunks,
            approval,
            paid: None,
            streams,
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
    pub async fn run<W>(self, sink: &mut W) -> Result<StreamSummary>
    where
        W: AsyncWrite + Unpin + Send,
    {
        let play = self.play()?;
        let mut connector = WalletConnector::new(self)?;
        play.run(&mut connector, sink).await
    }

    fn play(&self) -> Result<Play> {
        Ok(Play {
            start: match &self.paid {
                None => Start::New,
                Some(paid) => Start::Replay(ResumeTarget {
                    id: paid.replay.id.clone(),
                    from: 0,
                }),
            },
            limits: StreamLimits {
                max_chunks: Some(self.max_chunks),
                max_total: Some(self.budget.base_units()),
            },
            price_per_chunk: self.offer.price_per_chunk()?,
            money: if self.approval.auto_fund_surfpool {
                Money::Play
            } else {
                Money::Real
            },
        })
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

/// pay-kit's stream client, with pay's limits and timeouts.
fn stream_client(limits: StreamLimits) -> std::result::Result<StreamClient, StreamError> {
    assert!(
        limits.max_chunks.is_some() && limits.max_total.is_some(),
        "pay never runs an uncapped stream"
    );
    Ok(StreamClient::new(limits, DataEncoding::Base64)?
        .with_request_timeout(STREAM_REQUEST_TIMEOUT))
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

#[cfg(test)]
#[path = "stream/tests.rs"]
mod tests;
