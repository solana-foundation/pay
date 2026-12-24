//! The [`Connector`] of real plays: pay-kit's client over HTTP, paid from the
//! channel of an approved wallet.

use std::sync::Arc;

use async_trait::async_trait;
use pay_kit::x402::client::batch_settlement::BatchChannel;
use pay_kit::x402::client::stream::{
    BatchStreamPayer, StreamError, StreamLimits, StreamPayer, StreamSummary,
};
use pay_kit::x402::protocol::stream::{
    OfferedRequirements, PaymentRequiredFrame, PaymentResponseFrame, PinnedTerms, ReplayGrant,
    ResumeTarget,
};
use tracing::{debug, warn};

use super::play::{Connector, Offer, Sink};
use super::{ApprovedStream, REFILL_SIGN_TIMEOUT, probe_stream, stream_client};
use crate::client::paid_streams::{PaidChannel, PaidStream, PaidStreams};
use crate::{Error, Result};

/// An approved stream and the payer of its chunks.
pub(super) struct WalletConnector {
    stream: ApprovedStream,
    payer: ApprovedPayer,
}

impl WalletConnector {
    pub(super) fn new(stream: ApprovedStream) -> Result<Self> {
        let payer = ApprovedPayer::of(&stream)?;
        Ok(Self { stream, payer })
    }

    /// What `owner` holds of the stream's asset, in base units.
    async fn wallet_balance(&self, owner: &str) -> Result<u64> {
        use pay_kit::core::payment_channels::{find_associated_token_address, parse_pubkey};
        let requirements = &self.stream.offer.requirements;
        let key = |text: &str| parse_pubkey(text).map_err(|e| Error::Config(e.to_string()));
        let (account, _) = find_associated_token_address(
            &key(owner)?,
            &key(&requirements.asset)?,
            &key(&requirements.extra.token_program)?,
        );
        let rpc = pay_types::solana_rpc::confirmed_client(self.stream.approval.rpc_url.clone());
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

#[async_trait]
impl Connector for WalletConnector {
    async fn open(
        &mut self,
        offer: Offer,
        limits: StreamLimits,
        mut sink: &mut Sink<'_>,
    ) -> std::result::Result<StreamSummary, StreamError> {
        let client = stream_client(limits)?;
        let held = match offer {
            Offer::Held => self.stream.offer.recent_frame(),
            Offer::Fresh => None,
        };
        let (url, payer) = (&self.stream.offer.url, &mut self.payer);
        match held {
            Some(frame) => client.run_from_offer(url, frame, payer, &mut sink).await,
            None => client.run(url, payer, &mut sink).await,
        }
    }

    async fn resume(
        &mut self,
        offer: Offer,
        target: &ResumeTarget,
        limits: StreamLimits,
        mut sink: &mut Sink<'_>,
    ) -> std::result::Result<StreamSummary, StreamError> {
        let client = stream_client(limits)?;
        let url = &self.stream.offer.url;
        let held = match offer {
            Offer::Held => self.stream.offer.recent_frame(),
            Offer::Fresh => None,
        };
        let frame = match held {
            Some(frame) => frame.clone(),
            None => {
                let probed = probe_stream(url).await;
                probed.map_err(|e| StreamError::Open(e.to_string()))?.frame
            }
        };
        let wallet = self.stream.approval.signer.as_ref();
        let payer = &mut self.payer;
        let result = client
            .resume(url, &frame, target, wallet, payer, &mut sink)
            .await;
        if matches!(result, Err(StreamError::ReplayGone)) {
            self.stream.streams.forget(&target.id);
        }
        result
    }

    fn granted(&self) -> Option<&ReplayGrant> {
        self.payer.granted.as_ref()
    }

    fn discard_channel(&mut self) -> Result<()> {
        self.payer = ApprovedPayer::of(&self.stream)?;
        Ok(())
    }

    async fn fund_if_short(&mut self) -> bool {
        let pubkey = self.stream.payer_pubkey();
        let balance = match self.wallet_balance(&pubkey).await {
            Ok(balance) => balance,
            Err(error) => {
                // A wallet that never held the token has no account to read.
                debug!(%error, "no token balance for the sandbox wallet");
                0
            }
        };
        if balance >= self.stream.budget.base_units() {
            return false;
        }
        let rpc_url = &self.stream.approval.rpc_url;
        match crate::client::sandbox::fund_via_surfpool(rpc_url, &pubkey).await {
            Ok(()) => true,
            Err(error) => {
                warn!(%error, "could not fund the sandbox wallet");
                false
            }
        }
    }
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
    /// A payer for the whole play: from the channel of the paid part, if any,
    /// else from a new one.
    fn of(stream: &ApprovedStream) -> Result<Self> {
        let rpc = Arc::new(pay_types::solana_rpc::confirmed_client(
            stream.approval.rpc_url.clone(),
        ));
        let signer: Arc<dyn pay_kit::x402::solana_keychain::TransactionSigner> =
            stream.approval.signer.clone();
        let budget = stream.budget.base_units();
        let inner = match &stream.paid {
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
        Ok(Self {
            pinned: stream.pinned.clone(),
            inner,
            // A replay that buys nothing gets no receipt, and can still be paused.
            granted: stream.paid.as_ref().map(|paid| paid.replay.clone()),
            url: stream.offer.url.clone(),
            payer: stream.payer_pubkey(),
            network: stream.offer.requirements.network.clone(),
            streams: stream.streams.clone(),
        })
    }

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
#[path = "wallet_tests.rs"]
mod tests;
