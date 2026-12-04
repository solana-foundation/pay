//! Session intent client — open channels, sign vouchers, close.
//!
//! A session keeps a pre-funded on-chain payment channel open across many API
//! calls. Each call consumes a small voucher increment instead of a full
//! on-chain transaction, making high-frequency AI workloads cheap.
//!
//! # Lifecycle
//!
//! ```text
//! 1. Server returns 402 with session challenge (intent="session")
//! 2. Client builds a challenge-bound open transaction and sends the `open`
//!    action; the server verifies, broadcasts, and confirms it
//! 3. Client-signed channels send voucher_header(cost) per request and
//!    record_voucher() once the server accepts it; operator-signed channels
//!    send use_header() and the operator meters
//! 4. When done: close_header() triggers on-chain settlement
//! ```

use std::str::FromStr;
use std::sync::Arc;

use pay_kit::mpp::client::session::ActiveSession;
use pay_kit::mpp::solana_keychain::{SolanaSigner, TransactionSigner};
use pay_kit::mpp::{
    ClosePayload, PaymentChallenge, PaymentCredential, SessionAction, SessionAuthentication,
    SessionAuthenticationType, SessionRequest, SessionVoucherSigner, SignedVoucher, TopUpPayload,
    UsePayload, VoucherData, VoucherSignatureType, format_authorization, parse_authorization,
    parse_www_authenticate,
};
use solana_pubkey::Pubkey;
use tokio::sync::Mutex;

use crate::{Error, Result};

// Re-export so callers can construct their own sessions without depending on
// pay_kit::mpp directly.
pub use pay_kit::mpp::client::session::ActiveSession as RawSession;

/// A live session: wraps an [`ActiveSession`] and the original challenge so
/// authorization headers can be produced without re-parsing the challenge on
/// each call.
///
/// `SessionHandle` is `Clone` and `Send + Sync` — safe to share across async
/// tasks. Client vouchers advance the watermark only through
/// [`Self::record_voucher`], so concurrent requests sign the same voucher and
/// the server accepts it once; a rejected request never raises what settles.
#[derive(Clone)]
pub struct SessionHandle {
    inner: Arc<Mutex<ActiveSession>>,
    /// Original challenge — echoed back in every `PaymentCredential`.
    challenge: PaymentChallenge,
    /// Reusable payer proof bound at open. Present for operator-signed
    /// channels, where it authenticates `use` and `close` actions.
    authentication: Option<SessionAuthentication>,
    /// Client-mode ephemeral voucher key. Kept so `close_header` can sign an
    /// equal-watermark voucher (close authentication without advancing
    /// settlement) — [`ActiveSession`] only signs strictly increasing ones.
    voucher_key: Option<ed25519_dalek::SigningKey>,
}

impl SessionHandle {
    /// Try to parse a session challenge from a `WWW-Authenticate` header value.
    ///
    /// Returns `None` if the header is absent, uses a different scheme, or
    /// carries a non-session intent.
    pub fn parse_challenge(header: &str) -> Option<(PaymentChallenge, SessionRequest)> {
        let challenge = parse_www_authenticate(header).ok()?;
        if challenge.intent.as_str() != "session" {
            return None;
        }
        let request: SessionRequest = challenge.request.decode().ok()?;
        Some((challenge, request))
    }

    /// Create a handle wrapping an already-opened channel.
    ///
    /// `channel_id` is the on-chain payment-channel public key — obtained after
    /// broadcasting and confirming the open transaction.
    /// `signer` is the session key whose public key was passed as
    /// `authorized_signer` in the open transaction.
    pub fn new(
        channel_id: Pubkey,
        signer: Box<dyn TransactionSigner>,
        challenge: PaymentChallenge,
    ) -> Self {
        Self::from_active(ActiveSession::new(channel_id, signer), challenge)
    }

    /// Wrap an existing [`ActiveSession`] (e.g. one produced by the PayKit
    /// session opener).
    pub fn from_active(session: ActiveSession, challenge: PaymentChallenge) -> Self {
        Self {
            inner: Arc::new(Mutex::new(session)),
            challenge,
            authentication: None,
            voucher_key: None,
        }
    }

    /// Attach the reusable payer proof bound at open (operator-signed mode).
    pub fn with_authentication(mut self, authentication: SessionAuthentication) -> Self {
        self.authentication = Some(authentication);
        self
    }

    /// Retain the client-mode ephemeral voucher key so `close_header` can
    /// authenticate a close without advancing settlement.
    pub fn with_voucher_key(mut self, key: ed25519_dalek::SigningKey) -> Self {
        self.voucher_key = Some(key);
        self
    }

    /// Build an `Authorization` header carrying a voucher for `amount` base
    /// units above the recorded watermark, without advancing it. Call
    /// [`Self::record_voucher`] with the header once the server accepts the
    /// request; until then every call re-signs the same voucher.
    pub async fn voucher_header(&self, amount: u64) -> Result<String> {
        let session = self.inner.lock().await;
        let action = session
            .prepare_voucher_action(amount)
            .await
            .map_err(|e| Error::Mpp(format!("Failed to sign voucher: {e}")))?;
        build_header(&self.challenge, &action)
    }

    /// Advance the watermark to the voucher in `header` (from
    /// [`Self::voucher_header`]) after the server accepted it.
    pub async fn record_voucher(&self, header: &str) -> Result<()> {
        let credential = pay_kit::mpp::parse_authorization(header)
            .map_err(|e| Error::Mpp(format!("Invalid voucher header: {e}")))?;
        let Ok(SessionAction::Voucher(payload)) =
            serde_json::from_value::<SessionAction>(credential.payload)
        else {
            return Err(Error::Mpp("header does not carry a session voucher".into()));
        };
        let mut session = self.inner.lock().await;
        if payload.voucher.data.channel_id != session.channel_id_str() {
            return Err(Error::Mpp("voucher belongs to another channel".into()));
        }
        session
            .record_voucher(&payload.voucher)
            .map_err(|e| Error::Mpp(format!("Failed to record voucher: {e}")))
    }

    /// Build an `Authorization` header for a metered request on an
    /// operator-signed channel, presenting the reusable payer proof.
    pub async fn use_header(&self) -> Result<String> {
        let authentication = self.authentication.clone().ok_or_else(|| {
            Error::Mpp("use requires the payer proof bound at open (operator mode)".to_string())
        })?;
        let session = self.inner.lock().await;
        let action = SessionAction::Use(UsePayload {
            channel_id: session.channel_id_str(),
            authentication,
        });
        build_header(&self.challenge, &action)
    }

    /// Build an `Authorization` header for cooperative channel close.
    ///
    /// Operator-signed channels authenticate with the bound payer proof and
    /// never carry a voucher. Client-signed channels must always authenticate
    /// with a final voucher: `final_increment` adds any outstanding balance,
    /// while `None` (or zero) re-signs the current watermark, which
    /// authenticates the close without advancing settlement.
    pub async fn close_header(&self, final_increment: Option<u64>) -> Result<String> {
        let mut session = self.inner.lock().await;
        if let Some(authentication) = self.authentication.clone() {
            let action = SessionAction::Close(ClosePayload {
                channel_id: session.channel_id_str(),
                authentication: Some(authentication),
                voucher: None,
            });
            return build_header(&self.challenge, &action);
        }
        let action = match final_increment {
            Some(increment) if increment > 0 => session
                .close_action(Some(increment))
                .await
                .map_err(|e| Error::Mpp(format!("Failed to build close action: {e}")))?,
            _ => SessionAction::Close(ClosePayload {
                channel_id: session.channel_id_str(),
                authentication: None,
                voucher: Some(self.watermark_voucher(&session)?),
            }),
        };
        build_header(&self.challenge, &action)
    }

    /// Sign a voucher at the session's current cumulative watermark.
    fn watermark_voucher(&self, session: &ActiveSession) -> Result<SignedVoucher> {
        use ed25519_dalek::Signer;

        let key = self.voucher_key.as_ref().ok_or_else(|| {
            Error::Mpp(
                "close without a final increment requires the session voucher key".to_string(),
            )
        })?;
        let data = VoucherData {
            channel_id: session.channel_id_str(),
            cumulative_amount: session.cumulative.to_string(),
            expires_at: Some(pay_kit::mpp::DEFAULT_SESSION_EXPIRES_AT),
        };
        let message = data
            .message_bytes()
            .map_err(|e| Error::Mpp(format!("Failed to encode close voucher: {e}")))?;
        let signature = crate::b58::encode_64(&key.sign(&message).to_bytes());
        Ok(SignedVoucher {
            data,
            signer: session.authorized_signer(),
            signature,
            signature_type: VoucherSignatureType::Ed25519,
        })
    }

    /// Build an `Authorization` header for a payment-channel `open` action.
    ///
    /// `open_slot` must come from the challenge's `recentSlot` and
    /// `transaction` must be the base64 open transaction built against the
    /// challenge's `recentBlockhash` — the server rejects anything else.
    #[allow(clippy::too_many_arguments)]
    pub async fn open_payment_channel_header(
        &self,
        deposit: u64,
        payer: &str,
        payee: &str,
        mint: &str,
        salt: u64,
        grace_period: u32,
        open_slot: u64,
        transaction: String,
    ) -> Result<String> {
        let session = self.inner.lock().await;
        let SessionAction::Open(mut payload) = session.open_payment_channel_action(
            deposit,
            payer,
            payee,
            mint,
            salt,
            grace_period,
            open_slot,
            &transaction,
        ) else {
            unreachable!("open_payment_channel_action always returns SessionAction::Open")
        };
        payload.authentication = self.authentication.clone();
        build_header(&self.challenge, &SessionAction::Open(payload))
    }

    /// Build an `Authorization` header for a top-up after adding more funds
    /// on-chain.
    ///
    /// * `additional_amount` — amount added to the deposit (base units)
    /// * `transaction` — base64 signed top-up transaction
    pub async fn topup_header(&self, additional_amount: u64, transaction: &str) -> Result<String> {
        let session = self.inner.lock().await;
        let action = session.topup_action(additional_amount, transaction);
        build_header(&self.challenge, &action)
    }

    /// Current cumulative amount authorized so far (base units).
    pub async fn cumulative(&self) -> u64 {
        self.inner.lock().await.cumulative
    }

    /// Channel ID as base58 (matches what was registered with the server).
    pub async fn channel_id(&self) -> String {
        self.inner.lock().await.channel_id_str()
    }

    /// The original server challenge — useful for logging or re-use.
    pub fn challenge(&self) -> &PaymentChallenge {
        &self.challenge
    }
}

// ── Session open ─────────────────────────────────────────────────────────────

/// Whether `backend` can open this session challenge.
///
/// An operator-signed session authenticates the payer with a reusable proof
/// signed as a raw message; a backend that only signs transactions (a
/// hardware wallet) cannot produce it and gets the same refusal the signing
/// path would raise later. Client-signed sessions need only the channel
/// open transaction, which every backend signs.
pub fn check_signer(
    challenge: &PaymentChallenge,
    backend: &dyn crate::backend::SigningBackend,
) -> Result<()> {
    let request: SessionRequest = challenge
        .request
        .decode()
        .map_err(|error| Error::Mpp(format!("invalid MPP session challenge: {error}")))?;
    crate::mpp_channel_profile::validate_challenge(&request)?;
    if request.method_details.voucher_signer == Some(SessionVoucherSigner::Operator) {
        backend.require_raw_message_signing("an operator-signed session proof")?;
    }
    Ok(())
}

/// Open a payment-channel session from a 402 challenge.
///
/// Builds the open transaction against the challenge's `recentBlockhash` and
/// `recentSlot`, prompts for spend authorization, and returns the handle plus
/// the `Authorization` header for the retry. For operator-signed challenges
/// (`voucherSigner: "operator"`) the payer also signs the reusable session
/// proof bound to the opening challenge and derived channel.
#[allow(clippy::too_many_arguments)]
pub fn open_payment_channel_session_header(
    challenge: &PaymentChallenge,
    request: &SessionRequest,
    store: &dyn crate::accounts::AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
    deposit: u64,
    resource_url: &str,
    sandbox: bool,
) -> Result<(SessionHandle, String)> {
    open_payment_channel_session_header_with_override(
        challenge,
        request,
        store,
        network_override,
        account_override,
        deposit,
        resource_url,
        sandbox,
        None,
        None,
        None,
    )
}

/// Variant of [`open_payment_channel_session_header`] that lets an MCP host
/// route the wallet approval through its own authenticated approval surface.
///
/// With an `attempt`, an open that got no definitive answer keeps its salt
/// for the attempt's retries: the same payer, deposit and offer derive the
/// same channel, so a retry after a lost response re-presents that channel
/// (which the program refuses to open twice) instead of funding a second.
///
/// With an `approved_payout`, the open fails unless the channel's payee and
/// distribution splits are exactly those, so a caller that checked the
/// destinations against a policy signs only the payout it approved.
#[allow(clippy::too_many_arguments)]
pub fn open_payment_channel_session_header_with_override(
    challenge: &PaymentChallenge,
    request: &SessionRequest,
    store: &dyn crate::accounts::AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
    deposit: u64,
    resource_url: &str,
    sandbox: bool,
    auth_override: crate::signer::AuthOverride,
    attempt: Option<&crate::client::attempt::PaymentAttempt>,
    approved_payout: Option<&pay_kit::mpp::client::SessionPayout>,
) -> Result<(SessionHandle, String)> {
    use pay_kit::mpp::client::{
        DerivePaymentChannelOpenParams, OpenBlockhash, PaymentChannelOpenOptions,
        PaymentChannelSessionOpenOptions, SessionOpenAuthorization,
        create_payment_channel_session_opener, derive_payment_channel_open,
    };
    use pay_kit::mpp::protocol::solana::default_rpc_url;
    use pay_kit::mpp::solana_keychain::MemorySigner;
    use pay_kit::mpp::solana_rpc_client::rpc_client::RpcClient;

    crate::mpp_channel_profile::validate_challenge(request)?;
    let details = &request.method_details;
    // One canonical slug for account selection, approval policy and RPC: a
    // `mainnet-beta` challenge is a mainnet payment in every respect.
    let challenge_network = crate::accounts::canonical_network(&details.network);
    let network = match network_override.map(crate::accounts::canonical_network) {
        Some(selected) if selected != challenge_network => {
            return Err(Error::Mpp(format!(
                "MPP session network mismatch: payer requires `{selected}`, gateway offered `{}`",
                details.network
            )));
        }
        Some(selected) => selected.to_string(),
        None => challenge_network.to_string(),
    };
    canonical_session_origin(resource_url)?;
    let prompt_context = crate::client::prompt::payment_prompt_context(None, &[Some(resource_url)]);
    let limit = session_spend_limit(deposit, request);
    // The approval names who can settle the escrow: the channel payee and
    // every distribution split with its share.
    let split_shares: Vec<String> = details
        .distribution_splits
        .iter()
        .map(|split| format!("{}.{:02}%", split.share_bps / 100, split.share_bps % 100))
        .collect();
    let splits: Vec<(&str, &str)> = details
        .distribution_splits
        .iter()
        .zip(&split_shares)
        .map(|(split, share)| (split.recipient.as_str(), share.as_str()))
        .collect();
    let intent = crate::keystore::AuthIntent::authorize_spend_up_to(
        limit.usd_amount.as_deref(),
        &limit.display,
        &prompt_context.operator,
    )
    .with_payment_destinations(&request.recipient, &splits);
    let (signer, ephemeral_notice) =
        crate::signer::load_signer_for_network_with_intent_and_override(
            &network,
            store,
            account_override,
            &intent,
            auth_override,
        )?;
    let payer = signer.pubkey();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::Mpp(format!("Failed to create async runtime: {e}")))?;

    if sandbox && ephemeral_notice.is_some() {
        let pubkey = payer.to_string();
        let rpc = crate::config::payment_rpc_url()
            .unwrap_or_else(|| default_rpc_url(&network).to_string());
        if let Err(e) = rt.block_on(crate::client::sandbox::fund_via_surfpool(&rpc, &pubkey)) {
            tracing::warn!(error = %e, "Surfpool auto-fund failed — USDC balance may be 0");
        }
    }

    // Fresh ephemeral session keypair — the voucher signer for client-signed
    // channels; unused for signing in operator mode but still generated so the
    // handle can be constructed uniformly.
    let sk = ed25519_dalek::SigningKey::generate(&mut rand::thread_rng());
    let vk = sk.verifying_key();
    let mut kp_bytes = [0u8; 64];
    kp_bytes[..32].copy_from_slice(sk.as_bytes());
    kp_bytes[32..].copy_from_slice(vk.as_bytes());
    let session_signer: Box<dyn pay_kit::mpp::solana_keychain::TransactionSigner> =
        Box::new(MemorySigner::from_bytes(&kp_bytes).map_err(|e| Error::Mpp(e.to_string()))?);

    let voucher_signer = details
        .voucher_signer
        .unwrap_or(SessionVoucherSigner::Client);
    let authorized_signer = match voucher_signer {
        SessionVoucherSigner::Client => session_signer.pubkey(),
        SessionVoucherSigner::Operator => {
            let operator = details.operator.as_deref().ok_or_else(|| {
                Error::Mpp("operator-signed session challenge is missing operator".to_string())
            })?;
            std::str::FromStr::from_str(operator)
                .map_err(|_| Error::Mpp(format!("invalid session operator: {operator}")))?
        }
        _ => {
            return Err(Error::Mpp(
                "unsupported MPP session voucher signer".to_string(),
            ));
        }
    };

    let salt = match attempt {
        Some(attempt) => crate::client::attempt::PaymentCacheKey::new(
            attempt,
            &payer,
            &network,
            SESSION_OPEN_SALT_KIND,
            &[&session_offer_terms(request)?, &deposit.to_string()],
        )
        .reuse_or_insert(
            std::time::Duration::from_secs(SESSION_OPEN_SALT_TTL_SECS),
            || Ok(rand::random::<u64>().to_string()),
        )?
        .parse::<u64>()
        .map_err(|_| Error::Mpp("corrupt pending session salt".to_string()))?,
        None => rand::random::<u64>(),
    };
    // The user approved spending up to `deposit`, which is all an operator
    // can settle with its own vouchers, so an operator-signed channel names
    // the challenge's operator as authorized for exactly that deposit.
    let authorization = match voucher_signer {
        SessionVoucherSigner::Operator => {
            SessionOpenAuthorization::operator_signed(deposit, authorized_signer)
        }
        _ => SessionOpenAuthorization::client_signed(deposit),
    };
    let open_options = PaymentChannelOpenOptions {
        salt: Some(salt),
        // A Ledger signs v0 only; the kit negotiates against the challenge.
        max_tx_version: signer.max_tx_version(),
        approved_payout: approved_payout.cloned(),
        ..PaymentChannelOpenOptions::default()
    };

    // Derive the channel address up front: the operator-mode proof signs over
    // (challengeId, channelId) and must exist before the opener builds the
    // payload. The opener below re-derives the same channel from the same
    // salt/deposit/challenge inputs.
    let open = derive_payment_channel_open(DerivePaymentChannelOpenParams {
        request,
        payer,
        authorized_signer,
        authorization: &authorization,
        options: open_options.clone(),
    })
    .map_err(|e| Error::Mpp(format!("derive_payment_channel_open: {e}")))?;

    let authentication = if voucher_signer == SessionVoucherSigner::Operator {
        // The proof is a raw message signature by the payer key; a hardware
        // wallet cannot produce one. Client-signed sessions use an ephemeral
        // voucher key and are unaffected.
        signer.require_raw_message_signing("an operator-signed session proof")?;
        let mut proof = SessionAuthentication {
            kind: SessionAuthenticationType::Proof,
            challenge_id: challenge.id.clone(),
            payer: payer.to_string(),
            signature: String::new(),
        };
        let message = proof
            .message_bytes(&open.channel_id.to_string())
            .map_err(|e| Error::Mpp(format!("failed to encode session proof: {e}")))?;
        let signature = rt
            .block_on(signer.sign_message(&message))
            .map_err(|e| Error::Mpp(format!("failed to sign session proof: {e}")))?;
        proof.signature = crate::b58::encode_64(&<[u8; 64]>::from(signature));
        Some(proof)
    } else {
        None
    };

    // The challenged `recentBlockhash` binds the open to a cluster, so it is
    // checked against the RPC of the network the deposit was approved for.
    let rpc_url =
        crate::config::payment_rpc_url().unwrap_or_else(|| default_rpc_url(&network).to_string());
    let blockhash = rt
        .block_on(OpenBlockhash::verify(&RpcClient::new(rpc_url), request))
        .map_err(|e| Error::Mpp(format!("session open blockhash: {e}")))?;
    let opened = rt
        .block_on(create_payment_channel_session_opener(
            request,
            &signer,
            session_signer,
            blockhash,
            &authorization,
            PaymentChannelSessionOpenOptions {
                open: open_options,
                cumulative: None,
                expires_at: None,
                authentication: authentication.clone(),
                idle_timeout_seconds: None,
            },
        ))
        .map_err(|e| Error::Mpp(format!("create_payment_channel_session_opener: {e}")))?;
    debug_assert_eq!(opened.open.channel_id, open.channel_id);

    let auth_header = build_header(challenge, &opened.action)?;
    let mut handle = SessionHandle::from_active(opened.session, challenge.clone());
    handle = match authentication {
        Some(authentication) => handle.with_authentication(authentication),
        None => handle.with_voucher_key(sk),
    };

    tracing::debug!(
        payer = %payer,
        channel = %open.channel_id,
        deposit,
        voucher_signer = ?voucher_signer,
        "payment-channel session authorization header ready"
    );

    Ok((handle, auth_header))
}

const SESSION_OPEN_SALT_KIND: &str = "mpp-session-open-salt";
/// How long an unresolved open keeps its salt: the challenge lifetime the
/// gateways issue, after which a stale open can no longer be submitted.
const SESSION_OPEN_SALT_TTL_SECS: u64 = 300;

/// The terms that identify a session offer across challenges: every request
/// field except the blockhash and slot hints a fresh challenge refreshes.
fn session_offer_terms(request: &SessionRequest) -> Result<String> {
    let mut terms = serde_json::to_value(request)?;
    if let Some(details) = terms
        .get_mut("methodDetails")
        .and_then(serde_json::Value::as_object_mut)
    {
        for hint in ["recentBlockhash", "lastValidBlockHeight", "recentSlot"] {
            details.remove(hint);
        }
    }
    Ok(terms.to_string())
}

/// Open an operator-metered MPP payment-channel session and return its first
/// `open` authorization plus the reusable `use` authorization.
///
/// Agent runtimes use this form because the operator, rather than the client,
/// meters each response. Client-voucher sessions require the caller to advance
/// a voucher by the delivered usage on every request.
///
/// `approved_payout`, when a policy checked the challenge's payee and
/// distribution splits, holds the open to exactly that payout.
#[allow(clippy::too_many_arguments)]
pub fn open_operator_signed_session_authorizations(
    challenge: &PaymentChallenge,
    store: &dyn crate::accounts::AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
    resource_url: &str,
    auth_override: crate::signer::AuthOverride,
    attempt: Option<&crate::client::attempt::PaymentAttempt>,
    approved_payout: Option<&pay_kit::mpp::client::SessionPayout>,
) -> Result<(String, String)> {
    let request: SessionRequest = challenge
        .request
        .decode()
        .map_err(|error| Error::Mpp(format!("invalid MPP session challenge: {error}")))?;
    if request.method_details.voucher_signer != Some(SessionVoucherSigner::Operator) {
        return Err(Error::Mpp(
            "agent payer requires an operator-signed MPP session".to_string(),
        ));
    }
    // The opener rejects a network override that differs from the
    // challenge's (canonical) network before loading any wallet.
    let deposit = operator_session_deposit(&request)?;
    let sandbox = network_override == Some("localnet");
    let (handle, open_authorization) = open_payment_channel_session_header_with_override(
        challenge,
        &request,
        store,
        network_override,
        account_override,
        deposit,
        resource_url,
        sandbox,
        auth_override,
        attempt,
        approved_payout,
    )?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| Error::Mpp(format!("Failed to build runtime: {error}")))?;
    let use_authorization = runtime.block_on(handle.use_header())?;
    Ok((open_authorization, use_authorization))
}

/// Validated, locally cached terms for one operator-signed channel top-up.
/// The gateway's capacity advisory is never used to choose any transaction account.
pub struct ValidatedTopUp {
    credential: PaymentCredential,
    request: SessionRequest,
    channel: Pubkey,
    payer: Pubkey,
    mint: Pubkey,
    token_program: Pubkey,
    program: Pubkey,
    fee_payer: Pubkey,
    amount: u64,
}

impl ValidatedTopUp {
    /// Only the existing channel, verified proof, and original challenge are
    /// allowed to supply account and transaction policy.
    pub fn from_cached_use(
        authorization: &str,
        advisory_channel: &str,
        required_capacity: &str,
        available_capacity: &str,
        network_override: Option<&str>,
        per_request_cap: Option<u128>,
    ) -> Result<Self> {
        fn amount(value: &str) -> Result<u64> {
            if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(Error::Mpp("invalid session top-up capacity".into()));
            }
            value
                .parse::<u64>()
                .map_err(|_| Error::Mpp("session top-up capacity overflow".into()))
        }
        fn key(value: &str) -> Result<Pubkey> {
            Pubkey::from_str(value).map_err(|_| Error::Mpp("invalid cached session account".into()))
        }
        let credential = parse_authorization(authorization)
            .map_err(|_| Error::Mpp("invalid cached MPP session credential".into()))?;
        if credential.challenge.method.as_str() != "solana"
            || credential.challenge.intent.as_str() != "session"
        {
            return Err(Error::Mpp(
                "cached credential is not a Solana session".into(),
            ));
        }
        let request: SessionRequest = credential
            .challenge
            .request
            .decode()
            .map_err(|_| Error::Mpp("invalid cached MPP session terms".into()))?;
        let action: SessionAction = credential
            .payload_as()
            .map_err(|_| Error::Mpp("invalid cached MPP session action".into()))?;
        let SessionAction::Use(use_payload) = action else {
            return Err(Error::Mpp("cached credential is not a session use".into()));
        };
        if request.method_details.voucher_signer != Some(SessionVoucherSigner::Operator)
            || request.suggested_deposit.is_none()
            || network_override.is_some_and(|network| network != request.method_details.network)
        {
            return Err(Error::Mpp(
                "session top-up requires bounded operator-signed terms on the selected network"
                    .into(),
            ));
        }
        let channel = key(&use_payload.channel_id)?;
        if use_payload.channel_id != channel.to_string()
            || advisory_channel != use_payload.channel_id
            || request
                .method_details
                .channel_id
                .as_ref()
                .is_some_and(|id| id != &use_payload.channel_id)
        {
            return Err(Error::Mpp("session top-up channel mismatch".into()));
        }
        let proof = &use_payload.authentication;
        let payer = key(&proof.payer)?;
        if proof.challenge_id != credential.challenge.id
            || proof.payer != payer.to_string()
            || !proof
                .verify(&use_payload.channel_id)
                .map_err(|_| Error::Mpp("invalid cached session proof".into()))?
        {
            return Err(Error::Mpp(
                "cached session proof does not bind payer and channel".into(),
            ));
        }
        let required = amount(required_capacity)?;
        let available = amount(available_capacity)?;
        let ceiling = amount(request.suggested_deposit.as_deref().unwrap())?
            .checked_mul(2)
            .ok_or_else(|| Error::Mpp("session top-up ceiling overflow".into()))?;
        let additional = required
            .checked_sub(available)
            .ok_or_else(|| Error::Mpp("session top-up has no shortfall".into()))?;
        if additional == 0
            || additional > ceiling
            || per_request_cap.is_some_and(|cap| u128::from(additional) > cap)
        {
            return Err(Error::Mpp(
                "session top-up exceeds authorized bounds".into(),
            ));
        }
        let details = &request.method_details;
        let mint =
            pay_kit::mpp::try_resolve_stablecoin_mint(&request.currency, Some(&details.network))
                .map_err(|_| Error::Mpp("invalid cached session currency".into()))?
                .ok_or_else(|| Error::Mpp("unsupported cached session currency".into()))?;
        let mint = key(mint)?;
        let token_program = key(details.token_program.as_deref().unwrap_or_else(|| {
            pay_kit::mpp::default_token_program_for_currency(
                &request.currency,
                Some(&details.network),
            )
        }))?;
        let program = key(&details.channel_program)?;
        let fee_payer = if details.fee_payer == Some(true) {
            key(details
                .fee_payer_key
                .as_deref()
                .ok_or_else(|| Error::Mpp("sponsored session has no fee payer key".into()))?)?
        } else {
            if details.fee_payer_key.is_some() {
                return Err(Error::Mpp("ambiguous session fee payer".into()));
            }
            payer
        };
        if details
            .transaction_versions
            .as_ref()
            .is_some_and(|versions| !versions.contains(&pay_kit::core::tx::TxVersion::V0))
        {
            return Err(Error::Mpp(
                "session does not accept v0 top-up transactions".into(),
            ));
        }
        Ok(Self {
            credential,
            request,
            channel,
            payer,
            mint,
            token_program,
            program,
            fee_payer,
            amount: additional,
        })
    }

    pub fn amount(&self) -> u64 {
        self.amount
    }

    /// Same MPP credential format as [`SessionHandle::topup_header`], reusing
    /// the cached challenge echo rather than accepting a fresh untrusted one.
    pub fn header(&self, transaction: &str) -> Result<String> {
        let action = SessionAction::TopUp(TopUpPayload {
            channel_id: self.channel.to_string(),
            additional_amount: self.amount.to_string(),
            transaction: transaction.to_owned(),
        });
        format_authorization(&PaymentCredential::new(
            self.credential.challenge.clone(),
            action,
        ))
        .map_err(|e| Error::Mpp(format!("failed to encode top-up authorization: {e}")))
    }
}

/// Build a client-signed transaction only. The gateway co-signs the sponsored
/// fee payer, broadcasts and confirms the top-up when it receives the header.
pub fn sign_operator_session_topup(
    terms: &ValidatedTopUp,
    store: &dyn crate::accounts::AccountsStore,
    account_override: Option<&str>,
    resource_url: &str,
) -> Result<String> {
    use pay_kit::mpp::solana_rpc_client::rpc_client::RpcClient;
    let network = &terms.request.method_details.network;
    canonical_session_origin(resource_url)?;
    let context = crate::client::prompt::payment_prompt_context(None, &[Some(resource_url)]);
    let limit = session_spend_limit(terms.amount, &terms.request);
    let intent = crate::keystore::AuthIntent::authorize_spend_up_to(
        limit.usd_amount.as_deref(),
        &limit.display,
        &context.operator,
    );
    let (signer, _) = crate::signer::load_signer_for_network_with_intent_and_override(
        network,
        store,
        account_override,
        &intent,
        None,
    )?;
    if signer.pubkey() != terms.payer {
        return Err(Error::Mpp(
            "selected payer does not match cached session proof".into(),
        ));
    }
    let rpc_url = std::env::var("PAY_RPC_URL")
        .unwrap_or_else(|_| pay_kit::mpp::protocol::solana::default_rpc_url(network).to_owned());
    let blockhash = RpcClient::new(rpc_url)
        .get_latest_blockhash()
        .map_err(|e| Error::Mpp(format!("failed to fetch top-up blockhash: {e}")))?;
    let instruction = pay_kit::core::payment_channels::build_top_up_instruction(
        &terms.payer,
        &terms.channel,
        &terms.mint,
        terms.amount,
        &terms.token_program,
        &terms.program,
    );
    let mut tx = pay_kit::core::tx::build_unsigned(
        pay_kit::core::tx::TxVersion::V0,
        &terms.fee_payer,
        &[instruction],
        blockhash,
        None,
    )
    .map_err(|e| Error::Mpp(format!("failed to build top-up transaction: {e}")))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::Mpp(format!("failed to start top-up signer: {e}")))?;
    runtime
        .block_on(pay_kit::core::signing::sign_versioned_transaction_slot(
            &signer, &mut tx,
        ))
        .map_err(|e| Error::Mpp(format!("failed to sign top-up transaction: {e}")))?;
    let transaction = pay_kit::core::tx::wire::encode(&tx)
        .map_err(|e| Error::Mpp(format!("failed to encode top-up transaction: {e}")))?;
    terms.header(&transaction)
}

/// Base-unit deposit an operator-signed session open locks for `request`.
pub fn operator_session_deposit(request: &SessionRequest) -> Result<u64> {
    let minimum = request
        .minimum_deposit
        .as_deref()
        .map(parse_session_deposit)
        .transpose()?
        .unwrap_or(0);
    Ok(request
        .suggested_deposit
        .as_deref()
        .map(parse_session_deposit)
        .transpose()?
        .unwrap_or(1_000_000)
        .max(minimum)
        .max(1))
}

fn parse_session_deposit(value: &str) -> Result<u64> {
    value.parse::<u64>().map_err(|_| {
        Error::Mpp(format!(
            "MPP session challenge advertised a non-numeric deposit: {value}"
        ))
    })
}

/// Build a voucher header for a subsequent call on an open session.
pub fn voucher_header_sync(handle: &SessionHandle, amount: u64) -> Result<String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::Mpp(format!("Failed to build runtime: {e}")))?;
    rt.block_on(handle.voucher_header(amount))
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Normalize an HTTP(S) resource URL to the origin used to scope a session.
/// Credentials and paths are deliberately excluded so one session cannot be
/// keyed by an unsafe or overly-specific URL representation.
pub fn canonical_session_origin(resource_url: &str) -> Result<String> {
    let url = reqwest::Url::parse(resource_url)
        .map_err(|e| Error::Mpp(format!("invalid session authorization URL: {e}")))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(Error::Mpp(
            "session authorization URL must be an absolute HTTP(S) URL".to_string(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Error::Mpp(
            "session authorization URL must not contain credentials".to_string(),
        ));
    }
    Ok(url.origin().ascii_serialization())
}

struct SessionSpendLimit {
    display: String,
    usd_amount: Option<String>,
}

fn session_spend_limit(deposit: u64, request: &SessionRequest) -> SessionSpendLimit {
    let stablecoin = pay_types::Stablecoin::from_mint(&request.currency)
        .or_else(|| pay_types::Stablecoin::parse_symbol(&request.currency));

    if let Some(stablecoin) = stablecoin {
        let amount = crate::client::send::format_token_amount(deposit, stablecoin.decimals());
        let usd = if !amount.contains('.') {
            format!("{amount}.00")
        } else if amount
            .split_once('.')
            .is_some_and(|(_, fraction)| fraction.len() == 1)
        {
            format!("{amount}0")
        } else {
            amount.clone()
        };
        let usd_amount = format!("${usd}");
        SessionSpendLimit {
            display: usd_amount.clone(),
            usd_amount: Some(usd_amount),
        }
    } else {
        SessionSpendLimit {
            display: format!("{deposit} base units of {}", request.currency),
            usd_amount: None,
        }
    }
}

fn build_header(challenge: &PaymentChallenge, action: &SessionAction) -> Result<String> {
    let credential = PaymentCredential::new(challenge.to_echo(), action);
    format_authorization(&credential)
        .map_err(|e| Error::Mpp(format!("Failed to format authorization header: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pay_kit::mpp::{Base64UrlJson, SessionMethodDetails, SessionSplit, parse_authorization};

    fn test_request() -> SessionRequest {
        SessionRequest {
            amount: "25".to_string(),
            currency: solana_pubkey::Pubkey::new_unique().to_string(),
            recipient: solana_pubkey::Pubkey::new_unique().to_string(),
            description: Some("test session".to_string()),
            external_id: Some("ext-123".to_string()),
            minimum_deposit: Some("100".to_string()),
            suggested_deposit: Some("1000000".to_string()),
            unit_type: Some("request".to_string()),
            method_details: SessionMethodDetails {
                network: "localnet".to_string(),
                channel_program: pay_kit::mpp::program::payment_channels::default_program_id()
                    .to_string(),
                channel_version: None,
                channel_hooks: None,
                channel_id: None,
                recent_blockhash: Some(solana_hash::Hash::new_unique().to_string()),
                recent_slot: Some(314),
                decimals: Some(6),
                token_program: None,
                fee_payer: None,
                fee_payer_key: None,
                voucher_signer: Some(SessionVoucherSigner::Client),
                operator: None,
                min_voucher_delta: Some("25".to_string()),
                ttl_seconds: None,
                idle_timeout_options_seconds: None,
                idle_timeout_seconds: None,
                grace_period_seconds: Some(900),
                distribution_splits: vec![SessionSplit {
                    recipient: solana_pubkey::Pubkey::new_unique().to_string(),
                    share_bps: 100,
                }],
                transaction_versions: None,
            },
        }
    }

    fn test_challenge(intent: &str) -> PaymentChallenge {
        let request = Base64UrlJson::from_typed(&test_request()).unwrap();
        PaymentChallenge::with_challenge_binding_secret(
            "test-secret",
            "test-realm",
            "solana",
            intent,
            request,
        )
    }

    fn test_challenge_signed_by(signer: SessionVoucherSigner) -> PaymentChallenge {
        let mut request = test_request();
        request.method_details.voucher_signer = Some(signer);
        request.method_details.operator = Some(Pubkey::new_unique().to_string());
        PaymentChallenge::with_challenge_binding_secret(
            "test-secret",
            "test-realm",
            "solana",
            "session",
            Base64UrlJson::from_typed(&request).unwrap(),
        )
    }

    /// Open an operator-signed session on a fresh challenge for the same
    /// offer (new blockhash, slot and challenge id) and return its channel.
    fn open_channel(
        store: &crate::accounts::MemoryAccountsStore,
        operator: &str,
        attempt: Option<&crate::client::attempt::PaymentAttempt>,
    ) -> String {
        crate::test_rpc::install_blockhash_rpc();
        let mut request = test_request();
        request.currency = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v".to_string();
        request.recipient = "CXhrFZJLKqjzmP3sjYLcF4dTeXWKCy9e2SXXZ2Yo6MPY".to_string();
        request.method_details.distribution_splits = vec![];
        request.method_details.voucher_signer = Some(SessionVoucherSigner::Operator);
        request.method_details.operator = Some(operator.to_string());
        let challenge = PaymentChallenge::with_challenge_binding_secret(
            "test-secret",
            "test-realm",
            "solana",
            "session",
            Base64UrlJson::from_typed(&request).unwrap(),
        );
        let (handle, _) = open_payment_channel_session_header_with_override(
            &challenge,
            &request,
            store,
            None,
            None,
            1_000_000,
            "https://api.example/session",
            false,
            None,
            attempt,
            None,
        )
        .unwrap();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(handle.channel_id())
    }

    fn open_on(
        network: &str,
        network_override: Option<&str>,
        store: &crate::accounts::MemoryAccountsStore,
    ) -> Error {
        let mut request = test_request();
        request.method_details.network = network.to_string();
        let challenge = PaymentChallenge::with_challenge_binding_secret(
            "test-secret",
            "test-realm",
            "solana",
            "session",
            Base64UrlJson::from_typed(&request).unwrap(),
        );
        open_payment_channel_session_header_with_override(
            &challenge,
            &request,
            store,
            network_override,
            None,
            1_000_000,
            "https://api.example/session",
            false,
            None,
            None,
            None,
        )
        .err()
        .expect("no wallet can open this session")
    }

    #[test]
    fn a_mainnet_beta_session_is_a_mainnet_payment() {
        let store = crate::accounts::MemoryAccountsStore::new();
        // The alias selects (and would gate) the mainnet account, exactly
        // like the canonical name does.
        for network in ["mainnet-beta", "mainnet"] {
            let err = open_on(network, None, &store).to_string();
            assert!(err.contains("network `mainnet`"), "{network}: {err}");
        }
        // A forced network must match the challenge's canonical network.
        let err = open_on("mainnet-beta", Some("devnet"), &store).to_string();
        assert!(err.contains("network mismatch"), "{err}");
        let err = open_on("mainnet-beta", Some("mainnet"), &store).to_string();
        assert!(!err.contains("network mismatch"), "{err}");
    }

    /// Open a session on `request` held to `approved`, returning the error.
    fn open_approved(
        request: &SessionRequest,
        approved: &pay_kit::mpp::client::SessionPayout,
        auth: crate::signer::AuthOverride,
        store: &dyn crate::accounts::AccountsStore,
    ) -> Result<(SessionHandle, String)> {
        crate::test_rpc::install_blockhash_rpc();
        let challenge = PaymentChallenge::with_challenge_binding_secret(
            "test-secret",
            "test-realm",
            "solana",
            "session",
            Base64UrlJson::from_typed(request).unwrap(),
        );
        open_payment_channel_session_header_with_override(
            &challenge,
            request,
            store,
            None,
            None,
            1_000_000,
            "https://api.example/session",
            false,
            auth,
            None,
            Some(approved),
        )
    }

    #[test]
    fn a_session_opens_only_on_the_payout_it_was_approved_for() {
        use pay_kit::mpp::client::SessionPayout;
        let store = crate::accounts::MemoryAccountsStore::new();
        let mut request = test_request();
        request.currency = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v".to_string();
        let approved = SessionPayout::from_request(&request).unwrap();

        // The server swaps the payee after the payout was approved.
        let mut redirected = request.clone();
        redirected.recipient = Pubkey::new_unique().to_string();
        let error = open_approved(&redirected, &approved, None, &store)
            .err()
            .expect("a redirected payee must not open");
        assert!(error.to_string().contains("approved payee"), "{error}");

        // Or adds a distribution split nobody approved.
        let mut extra_split = request.clone();
        extra_split
            .method_details
            .distribution_splits
            .push(SessionSplit {
                recipient: Pubkey::new_unique().to_string(),
                share_bps: 500,
            });
        assert!(open_approved(&extra_split, &approved, None, &store).is_err());

        // Control: the approved payout opens.
        assert!(open_approved(&request, &approved, None, &store).is_ok());
    }

    #[test]
    fn the_session_approval_names_its_payee_and_splits() {
        use std::sync::{Arc, Mutex};
        struct Recording(Arc<Mutex<Vec<crate::keystore::AuthIntent>>>);
        impl crate::keystore::AuthGate for Recording {
            fn authenticate(
                &self,
                intent: &crate::keystore::AuthIntent,
            ) -> std::result::Result<(), crate::keystore::Error> {
                self.0.lock().unwrap().push(intent.clone());
                Err(crate::keystore::Error::AuthDenied("recorded".to_string()))
            }
            fn is_available(&self) -> bool {
                true
            }
        }
        let keypair = solana_keypair::Keypair::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key.json");
        std::fs::write(
            &path,
            serde_json::to_string(&keypair.to_bytes().to_vec()).unwrap(),
        )
        .unwrap();
        let mut file = crate::accounts::AccountsFile::default();
        file.upsert(
            "localnet",
            "default",
            crate::accounts::Account {
                backend: crate::accounts::BackendKind::File,
                provider: None,
                active: true,
                auth_required: Some(true),
                pubkey: Some(solana_signer::Signer::pubkey(&keypair).to_string()),
                vault: None,
                account: None,
                path: Some(path.to_string_lossy().into_owned()),
                secret_key_b58: None,
                created_at: None,
                subscriptions: Default::default(),
            },
        );
        let store = crate::accounts::MemoryAccountsStore::with_file(file);
        let mut request = test_request();
        request.currency = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v".to_string();
        let approved = pay_kit::mpp::client::SessionPayout::from_request(&request).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let _ = open_approved(
            &request,
            &approved,
            Some(Box::new(Recording(seen.clone()))),
            &store,
        );
        let seen = seen.lock().unwrap();
        let Some(crate::keystore::AuthIntent::AuthorizePayment { message, .. }) = seen.first()
        else {
            panic!("the session was never put to the approval gate");
        };
        let payee = &request.recipient;
        assert!(
            message.contains(&format!("to: {}", &payee[..4])),
            "{message}"
        );
        assert!(message.contains("splits (1): 1.00%"), "{message}");
    }

    #[test]
    fn an_unresolved_session_open_keeps_its_channel_across_retries() {
        let store = crate::accounts::MemoryAccountsStore::new();
        let operator = Pubkey::new_unique().to_string();
        let attempt = crate::client::attempt::PaymentAttempt::new(
            "POST",
            "https://api.example/session",
            Some(b"{}"),
        );
        let first = open_channel(&store, &operator, Some(&attempt));
        // The response was lost: the retry re-derives the same channel, so it
        // cannot fund a second one.
        assert_eq!(open_channel(&store, &operator, Some(&attempt)), first);

        // Controls: a definitive answer ends the attempt, and opens outside
        // an attempt always pick a new channel.
        attempt.resolved();
        assert_ne!(open_channel(&store, &operator, Some(&attempt)), first);
        attempt.resolved();
        assert_ne!(
            open_channel(&store, &operator, None),
            open_channel(&store, &operator, None)
        );
    }

    #[test]
    fn check_signer_lets_any_backend_open_a_client_signed_session() {
        use crate::backend::testing::{SignsAnything, TransactionsOnly};
        let challenge = test_challenge_signed_by(SessionVoucherSigner::Client);
        assert!(check_signer(&challenge, &TransactionsOnly).is_ok());
        assert!(check_signer(&challenge, &SignsAnything).is_ok());
    }

    #[test]
    fn check_signer_refuses_an_operator_signed_session_without_raw_messages() {
        use crate::backend::testing::{SignsAnything, TransactionsOnly};
        let challenge = test_challenge_signed_by(SessionVoucherSigner::Operator);
        assert!(check_signer(&challenge, &SignsAnything).is_ok());
        let Err(Error::Config(msg)) = check_signer(&challenge, &TransactionsOnly) else {
            panic!("a transactions-only backend cannot sign the session proof");
        };
        assert!(msg.contains("operator-signed session proof"), "{msg}");
    }

    #[test]
    fn check_signer_rejects_unknown_abi_before_wallet_capabilities() {
        use crate::backend::testing::TransactionsOnly;
        let mut request = test_request();
        request.method_details.voucher_signer = Some(SessionVoucherSigner::Operator);
        request.method_details.channel_version = Some(3);
        let challenge = PaymentChallenge::with_challenge_binding_secret(
            "test-secret",
            "test-realm",
            "solana",
            "session",
            Base64UrlJson::from_typed(&request).unwrap(),
        );
        let Err(Error::Mpp(message)) = check_signer(&challenge, &TransactionsOnly) else {
            panic!("an unknown ABI must fail before querying wallet capabilities");
        };
        assert!(message.contains("channel deployment"), "{message}");
    }

    #[test]
    fn check_signer_reports_a_malformed_session_request() {
        use crate::backend::testing::TransactionsOnly;
        let challenge = PaymentChallenge::with_challenge_binding_secret(
            "test-secret",
            "test-realm",
            "solana",
            "session",
            Base64UrlJson::from_typed(&serde_json::json!({"not": "a session"})).unwrap(),
        );
        let Err(Error::Mpp(msg)) = check_signer(&challenge, &TransactionsOnly) else {
            panic!("an undecodable request is an MPP error");
        };
        assert!(msg.starts_with("invalid MPP session challenge"), "{msg}");
    }

    fn test_keypair() -> (ed25519_dalek::SigningKey, Box<dyn TransactionSigner>) {
        use ed25519_dalek::SigningKey;
        use pay_kit::mpp::solana_keychain::MemorySigner;

        let sk = SigningKey::generate(&mut rand::thread_rng());
        let vk = sk.verifying_key();
        let mut kp = [0u8; 64];
        kp[..32].copy_from_slice(sk.as_bytes());
        kp[32..].copy_from_slice(vk.as_bytes());
        (sk.clone(), Box::new(MemorySigner::from_bytes(&kp).unwrap()))
    }

    fn test_signer() -> Box<dyn TransactionSigner> {
        test_keypair().1
    }

    fn parse_action(header: &str) -> SessionAction {
        let credential = parse_authorization(header).expect("parse authorization");
        serde_json::from_value(credential.payload).expect("decode session action")
    }

    #[test]
    fn parse_challenge_only_accepts_session_headers() {
        let challenge = test_challenge("session");
        let header = challenge.to_header().unwrap();

        let Some((parsed_challenge, request)) = SessionHandle::parse_challenge(&header) else {
            panic!("expected a session challenge");
        };
        assert_eq!(parsed_challenge.intent.as_str(), "session");
        assert_eq!(request.suggested_deposit.as_deref(), Some("1000000"));

        let non_session = test_challenge("charge").to_header().unwrap();
        assert!(SessionHandle::parse_challenge(&non_session).is_none());
        assert!(SessionHandle::parse_challenge("not a challenge").is_none());
    }

    #[test]
    fn canonical_origin_normalizes_paths_case_and_default_ports() {
        assert_eq!(
            canonical_session_origin("HTTPS://Example.COM:443/v1/chat?model=test").unwrap(),
            "https://example.com"
        );
        assert_eq!(
            canonical_session_origin("http://localhost:1402/v1/chat").unwrap(),
            "http://localhost:1402"
        );
    }

    #[test]
    fn canonical_origin_rejects_relative_non_http_and_credential_urls() {
        for invalid in [
            "/v1/chat",
            "file:///tmp/provider",
            "https://user:secret@example.com/v1/chat",
        ] {
            assert!(
                canonical_session_origin(invalid).is_err(),
                "accepted invalid session URL: {invalid}"
            );
        }
    }

    #[test]
    fn spend_limit_displays_usd_amount() {
        let mut request = test_request();
        request.currency = "USDC".to_string();
        let limit = session_spend_limit(1_000_000, &request);
        assert_eq!(limit.display, "$1.00");
        assert_eq!(limit.usd_amount.as_deref(), Some("$1.00"));
    }

    #[test]
    fn spend_limit_does_not_trust_unknown_asset_decimals() {
        let request = test_request();

        let limit = session_spend_limit(1_000_000, &request);

        assert_eq!(
            limit.display,
            format!("1000000 base units of {}", request.currency)
        );
        assert_eq!(limit.usd_amount, None);
    }

    #[tokio::test]
    async fn session_handle_builds_expected_headers() {
        let channel_id = Pubkey::new_unique();
        let channel_id_str = channel_id.to_string();
        let challenge = test_challenge("session");
        let (voucher_key, signer) = test_keypair();
        let handle =
            SessionHandle::new(channel_id, signer, challenge.clone()).with_voucher_key(voucher_key);

        let open = parse_action(
            &handle
                .open_payment_channel_header(
                    1_000_000,
                    &Pubkey::new_unique().to_string(),
                    &Pubkey::new_unique().to_string(),
                    &Pubkey::new_unique().to_string(),
                    7,
                    900,
                    314,
                    "AQAB".to_string(),
                )
                .await
                .unwrap(),
        );
        match open {
            SessionAction::Open(payload) => {
                assert_eq!(payload.channel_id, channel_id_str);
                assert_eq!(payload.deposit_amount, "1000000");
                assert_eq!(payload.open_slot, 314);
                assert_eq!(payload.transaction, "AQAB");
                assert!(payload.authentication.is_none());
            }
            _ => panic!("expected open action"),
        }

        let header = handle.voucher_header(125).await.unwrap();
        // Signing alone never advances what settles.
        assert_eq!(handle.cumulative().await, 0);
        handle.record_voucher(&header).await.unwrap();
        let voucher = parse_action(&header);
        match voucher {
            SessionAction::Voucher(payload) => {
                assert_eq!(payload.voucher.data.channel_id, channel_id_str);
                assert_eq!(payload.voucher.data.cumulative_amount, "125");
            }
            _ => panic!("expected voucher action"),
        }
        assert_eq!(handle.cumulative().await, 125);
        assert_eq!(handle.channel_id().await, channel_id.to_string());
        assert_eq!(handle.challenge().intent, challenge.intent);

        let topup = parse_action(&handle.topup_header(2_000_000, "AQAB").await.unwrap());
        match topup {
            SessionAction::TopUp(payload) => {
                assert_eq!(payload.channel_id, channel_id.to_string());
                assert_eq!(payload.additional_amount, "2000000");
                assert_eq!(payload.transaction, "AQAB");
            }
            _ => panic!("expected topup action"),
        }

        let close = parse_action(&handle.close_header(Some(25)).await.unwrap());
        match close {
            SessionAction::Close(payload) => {
                let voucher = payload.voucher.expect("final voucher");
                assert_eq!(voucher.data.cumulative_amount, "150");
            }
            _ => panic!("expected close action"),
        }
    }

    #[tokio::test]
    async fn client_close_without_increment_signs_watermark_voucher() {
        let channel_id = Pubkey::new_unique();
        let challenge = test_challenge("session");
        let (voucher_key, signer) = test_keypair();
        let handle =
            SessionHandle::new(channel_id, signer, challenge).with_voucher_key(voucher_key);
        let header = handle.voucher_header(100).await.unwrap();
        handle.record_voucher(&header).await.unwrap();

        let close = parse_action(&handle.close_header(None).await.unwrap());
        let SessionAction::Close(payload) = close else {
            panic!("expected close action");
        };
        assert!(payload.authentication.is_none());
        let voucher = payload.voucher.expect("watermark voucher");
        assert_eq!(voucher.data.cumulative_amount, "100");
    }

    #[tokio::test]
    async fn operator_session_uses_bound_proof_for_use_and_close() {
        let channel_id = Pubkey::new_unique();
        let challenge = test_challenge("session");
        let payer = ed25519_dalek::SigningKey::generate(&mut rand::thread_rng());
        let proof =
            SessionAuthentication::sign(challenge.id.clone(), &channel_id.to_string(), &payer)
                .unwrap();
        let handle = SessionHandle::new(channel_id, test_signer(), challenge)
            .with_authentication(proof.clone());

        let SessionAction::Use(payload) = parse_action(&handle.use_header().await.unwrap()) else {
            panic!("expected use action");
        };
        assert_eq!(payload.channel_id, channel_id.to_string());
        assert_eq!(payload.authentication, proof);

        let SessionAction::Close(payload) = parse_action(&handle.close_header(None).await.unwrap())
        else {
            panic!("expected close action");
        };
        assert!(payload.voucher.is_none());
        assert_eq!(payload.authentication, Some(proof));
    }

    #[tokio::test]
    async fn concurrent_vouchers_sign_one_increment_until_recorded() {
        let (voucher_key, signer) = test_keypair();
        let handle = SessionHandle::new(Pubkey::new_unique(), signer, test_challenge("session"))
            .with_voucher_key(voucher_key);
        let cumulative = |header: &str| match parse_action(header) {
            SessionAction::Voucher(payload) => payload.voucher.data.cumulative_amount,
            _ => panic!("expected voucher action"),
        };
        let (first, second) = tokio::join!(handle.voucher_header(10), handle.voucher_header(10));
        let (first, second) = (first.unwrap(), second.unwrap());
        // Both in-flight requests carry the same voucher: the server accepts
        // it once, so the rejected one cannot raise the settled watermark.
        assert_eq!(cumulative(&first), "10");
        assert_eq!(cumulative(&second), "10");
        assert_eq!(handle.cumulative().await, 0);

        handle.record_voucher(&first).await.unwrap();
        assert_eq!(handle.cumulative().await, 10);
        // The duplicate cannot be recorded twice; the next request advances.
        assert!(handle.record_voucher(&second).await.is_err());
        assert_eq!(cumulative(&handle.voucher_header(10).await.unwrap()), "20");
    }

    #[tokio::test]
    async fn record_voucher_rejects_foreign_headers() {
        let challenge = test_challenge("session");
        let handle = SessionHandle::new(Pubkey::new_unique(), test_signer(), challenge.clone());
        let other = SessionHandle::new(Pubkey::new_unique(), test_signer(), challenge);
        let foreign = other.voucher_header(10).await.unwrap();
        assert!(handle.record_voucher(&foreign).await.is_err());
        assert!(handle.record_voucher("Payment garbage").await.is_err());
        assert_eq!(handle.cumulative().await, 0);
    }

    #[test]
    fn cached_operator_topup_uses_only_bound_terms_and_shortfall() {
        let payer = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let channel = Pubkey::new_unique().to_string();
        let mut request = test_request();
        request.currency = "USDC".into();
        request.suggested_deposit = Some("250000".into());
        request.method_details.voucher_signer = Some(SessionVoucherSigner::Operator);
        request.method_details.fee_payer = Some(true);
        request.method_details.fee_payer_key = Some(Pubkey::new_unique().to_string());
        let challenge = PaymentChallenge::with_challenge_binding_secret(
            "secret",
            "realm",
            "solana",
            "session",
            Base64UrlJson::from_typed(&request).unwrap(),
        );
        let proof = SessionAuthentication::sign(challenge.id.clone(), &channel, &payer).unwrap();
        let authorization = format_authorization(&PaymentCredential::new(
            challenge.to_echo(),
            SessionAction::Use(UsePayload {
                channel_id: channel.clone(),
                authentication: proof,
            }),
        ))
        .unwrap();
        let valid = |channel: &str, required: &str, available: &str, cap| {
            ValidatedTopUp::from_cached_use(
                &authorization,
                channel,
                required,
                available,
                Some("localnet"),
                cap,
            )
        };
        let terms = valid(&channel, "250000", "38", Some(250000)).unwrap();
        assert_eq!(terms.amount(), 249962);
        let credential = parse_authorization(&terms.header("AQAB").unwrap()).unwrap();
        assert_eq!(credential.challenge.id, challenge.id);
        let SessionAction::TopUp(payload) = credential.payload_as().unwrap() else {
            panic!("expected top-up action");
        };
        assert_eq!(payload.channel_id, channel);
        assert_eq!(payload.additional_amount, "249962");

        assert!(valid(&Pubkey::new_unique().to_string(), "250000", "38", None).is_err());
        assert!(valid(&channel, "500040", "38", None).is_err());
        assert!(valid(&channel, "250000", "38", Some(249961)).is_err());
        assert!(valid(&channel, "38", "38", None).is_err());
        assert!(valid(&channel, "250000", "-1", None).is_err());
        assert!(
            ValidatedTopUp::from_cached_use(
                &authorization,
                &channel,
                "250000",
                "38",
                Some("mainnet"),
                None,
            )
            .is_err()
        );

        let mut forged = parse_authorization(&authorization).unwrap();
        let SessionAction::Use(mut use_payload) =
            serde_json::from_value::<SessionAction>(forged.payload.clone()).unwrap()
        else {
            unreachable!()
        };
        use_payload.authentication.payer = Pubkey::new_unique().to_string();
        forged.payload = serde_json::to_value(SessionAction::Use(use_payload)).unwrap();
        let forged = format_authorization(&forged).unwrap();
        assert!(
            ValidatedTopUp::from_cached_use(
                &forged,
                &channel,
                "250000",
                "38",
                Some("localnet"),
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn voucher_header_sync_matches_async_builder() {
        let handle = SessionHandle::new(
            Pubkey::new_unique(),
            test_signer(),
            test_challenge("session"),
        );
        let sync = voucher_header_sync(&handle, 42).unwrap();
        let action = parse_action(&sync);
        match action {
            SessionAction::Voucher(payload) => {
                assert_eq!(payload.voucher.data.cumulative_amount, "42");
            }
            _ => panic!("expected voucher action"),
        }
    }
}
