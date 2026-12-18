//! MPP (Machine Payments Protocol) support.
//!
//! Thin wrapper around `pay_kit::mpp` for challenge detection and credential building.

use pay_kit::mpp::client::{
    BuildChargeTransactionOptions, PayerFundedAtaCreation,
    build_channel_charge_credential_with_options, build_credential_header_with_options,
};
use pay_kit::mpp::protocol::solana::default_rpc_url;
use pay_kit::mpp::solana_keychain::SolanaSigner;
use pay_kit::mpp::solana_rpc_client::rpc_client::RpcClient;
use pay_kit::mpp::{ChargeRequest, parse_www_authenticate_all};
use pay_types::Stablecoin;
use tracing::{info, warn};

use crate::accounts::{
    AccountChoice, AccountsStore, ResolvedEphemeral, resolve_account_for_network,
};
use crate::{Error, Result};

// Re-export the challenge type for the runner/CLI.
pub use pay_kit::mpp::PaymentChallenge as Challenge;

/// Try to extract an MPP challenge from the `www-authenticate` header value.
pub fn parse(header_value: &str) -> Option<Challenge> {
    parse_all([header_value]).into_iter().next()
}

/// Extract every MPP challenge from repeated or combined `WWW-Authenticate`
/// header values.
pub fn parse_all<'a>(header_values: impl IntoIterator<Item = &'a str>) -> Vec<Challenge> {
    parse_www_authenticate_all(header_values)
        .into_iter()
        .filter_map(|result| result.ok())
        .collect()
}

/// Extract every MPP challenge from a lowercase header list.
pub fn parse_headers(headers: &[(String, String)]) -> Vec<Challenge> {
    parse_all(
        headers
            .iter()
            .filter(|(name, _)| name == "www-authenticate")
            .map(|(_, value)| value.as_str()),
    )
}

/// Resolve the pay account-network slug advertised by an MPP challenge.
///
/// All Solana MPP intents carry their network in `methodDetails`, so this
/// deliberately decodes only that common envelope instead of guessing from
/// the caller's currently active account.
pub fn challenge_network(challenge: &Challenge, network_override: Option<&str>) -> Result<String> {
    if let Some(network) = network_override {
        return Ok(network.to_string());
    }

    let request: serde_json::Value = challenge
        .request
        .decode()
        .map_err(|e| Error::Mpp(format!("Failed to decode challenge request: {e}")))?;
    let details = request.get("methodDetails");
    let network = details
        .and_then(|value| value.get("network"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("mainnet");
    let blockhash = details
        .and_then(|value| value.get("recentBlockhash"))
        .and_then(serde_json::Value::as_str);

    if blockhash.is_some_and(|value| value.starts_with(SURFPOOL_BLOCKHASH_PREFIX)) {
        Ok("localnet".to_string())
    } else {
        Ok(crate::accounts::canonical_network(network).to_string())
    }
}

/// Build a signed credential and return the `Authorization` header value
/// alongside an optional `ResolvedEphemeral` notice that the caller should
/// render if `Some` (signals "we just generated a fresh ephemeral wallet
/// for this network — let the user know what its pubkey is").
///
/// Network resolution:
///
/// 1. `network_override` (if `Some`) — set by `--mainnet` / `--sandbox`
///    CLI flags. Forces a specific network slug regardless of what the
///    challenge advertises.
/// 2. Otherwise, `challenge.method_details.network`.
/// 3. Otherwise, `mainnet`.
pub fn build_credential(
    challenge: &Challenge,
    store: &dyn AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
    resource_url: Option<&str>,
) -> Result<(String, Option<ResolvedEphemeral>)> {
    build_credential_with_override(
        challenge,
        store,
        network_override,
        account_override,
        resource_url,
        None,
    )
}

/// Variant of [`build_credential`] that accepts an optional auth-gate
/// override threaded down to the signer.
pub fn build_credential_with_override(
    challenge: &Challenge,
    store: &dyn AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
    resource_url: Option<&str>,
    auth_override: crate::signer::AuthOverride,
) -> Result<(String, Option<ResolvedEphemeral>)> {
    let request: ChargeRequest = challenge
        .request
        .decode()
        .map_err(|e| Error::Mpp(format!("Failed to decode challenge request: {e}")))?;

    // Reject untrusted hook descriptors before loading a wallet or asking it
    // to sign. The SDK checks the same exact descriptor again when building.
    let channel_hooks = crate::mpp_channel_profile::validate_charge_challenge(&request)?;
    let decimals = request
        .method_details
        .as_ref()
        .and_then(|details| details.get("decimals"))
        .map(|decimals| {
            decimals
                .as_u64()
                .ok_or_else(|| {
                    Error::InvalidChallenge("asset decimals must be an integer".to_string())
                })
                .and_then(crate::client::prompt::Decimals::new)
        })
        .transpose()?;
    let amount = crate::client::prompt::payment_display_amount(
        &request.amount,
        &request.currency,
        decimals,
    )?;
    // The approval names every destination the transaction pays, so a
    // challenge cannot redirect an approved amount without the prompt
    // showing it.
    let recipient = request.recipient.as_deref().ok_or_else(|| {
        Error::InvalidChallenge("charge challenge is missing a recipient".to_string())
    })?;
    let splits: Vec<pay_kit::mpp::protocol::solana::Split> = request
        .method_details
        .as_ref()
        .and_then(|details| details.get("splits"))
        .map(|splits| serde_json::from_value(splits.clone()))
        .transpose()
        .map_err(|e| Error::InvalidChallenge(format!("invalid charge splits: {e}")))?
        .unwrap_or_default();
    let split_amounts = splits
        .iter()
        .map(|split| {
            crate::client::prompt::payment_display_amount(
                &split.amount,
                &request.currency,
                decimals,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let destinations: Vec<(&str, &str)> = splits
        .iter()
        .zip(&split_amounts)
        .map(|(split, amount)| (split.recipient.as_str(), amount.as_str()))
        .collect();
    let prompt_context = crate::client::prompt::payment_prompt_context(
        charge_prompt_reason(
            request.description.as_deref(),
            challenge.description.as_deref(),
        ),
        &[resource_url],
    );
    let intent = crate::keystore::AuthIntent::authorize_payment_details(
        &amount,
        &prompt_context.reason,
        &prompt_context.operator,
    )
    .with_payment_destinations(recipient, &destinations);

    let challenge_network = request
        .method_details
        .as_ref()
        .and_then(|v| v.get("network"))
        .and_then(|v| v.as_str())
        .unwrap_or("mainnet")
        .to_string();
    let challenge_network = crate::accounts::canonical_network(&challenge_network).to_string();
    let embedded_blockhash = request
        .method_details
        .as_ref()
        .and_then(|v| v.get("recentBlockhash"))
        .and_then(|v| v.as_str());

    // Client-side network intent check: refuse to sign if the user
    // explicitly forced a network slug via `--sandbox`/`--mainnet` and
    // the server's challenge advertises a different one. Better to
    // abort here with a clear error than to sign a credential that
    // either gets rejected by the verifier or — worse — somehow
    // succeeds against the wrong cluster.
    check_client_network_intent(network_override, &challenge_network, embedded_blockhash)?;

    // Auto-funding via Surfpool runs when the user explicitly opted into
    // sandbox (`--sandbox`/`--local`) OR when the challenge embeds a
    // Surfpool blockhash — meaning we hit a sandbox gateway without a flag.
    // The `surfnet_setTokenAccount` cheatcode is required to properly
    // initialize token accounts in surfpool's local state; JIT-fetched
    // accounts from mainnet are read-only and fail simulation.
    let user_opted_into_sandbox = should_auto_fund_surfpool(network_override, embedded_blockhash);
    let network = network_override
        .map(str::to_string)
        .unwrap_or(challenge_network);

    let (signer, ephemeral_notice) =
        crate::signer::load_signer_for_network_payment_with_intent_and_override(
            &network,
            store,
            account_override,
            &amount,
            &intent,
            auth_override,
        )?;

    let rpc_url = resolve_rpc_url(&network, embedded_blockhash);
    let rpc = RpcClient::new(rpc_url.clone());

    info!(
        amount = %request.amount,
        currency = %request.currency,
        network = %network,
        %rpc_url,
        signer = %signer.pubkey(),
        "Building MPP credential"
    );

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::Mpp(format!("Failed to create runtime: {e}")))?;

    // Auto-fund when in sandbox mode. We fund on every call (idempotent)
    // because Surfpool requires `surfnet_setTokenAccount` to properly
    // initialize token accounts — JIT-fetched accounts from mainnet
    // fail simulation without it.
    if user_opted_into_sandbox {
        let pubkey = signer.pubkey().to_string();
        let fund_url = rpc_url.clone();
        if let Err(e) = rt.block_on(crate::client::sandbox::fund_via_surfpool(
            &fund_url, &pubkey,
        )) {
            warn!(error = %e, "Could not auto-fund ephemeral via Surfpool — broadcast may fail if wallet is empty");
        }
    }

    // Cap the transaction version at what the wallet can sign (a Ledger
    // signs v0 only); the kit negotiates against what the server advertises.
    let options = charge_build_options(&network, signer.max_tx_version());
    let header = if let Some(hooks) = channel_hooks {
        // A separate ephemeral voucher key avoids asking hardware wallets to
        // sign arbitrary messages. The payer still signs the complete transaction.
        let key = ed25519_dalek::SigningKey::generate(&mut rand::thread_rng());
        let voucher_signer =
            pay_kit::mpp::solana_keychain::MemorySigner::from_bytes(&key.to_keypair_bytes())
                .map_err(|error| Error::Mpp(error.to_string()))?;
        let credential = rt
            .block_on(build_channel_charge_credential_with_options(
                &signer,
                &voucher_signer,
                challenge,
                &hooks,
                rand::random::<u64>(),
                signer.max_tx_version(),
            ))
            .map_err(|error| {
                Error::Mpp(format!(
                    "Failed to build channel charge credential: {error}"
                ))
            })?;
        pay_kit::mpp::format_authorization(&credential)
            .map_err(|error| Error::Mpp(format!("Failed to format credential: {error}")))?
    } else {
        rt.block_on(build_credential_header_with_options(
            &signer, &rpc, challenge, options,
        ))
        .map_err(|e| Error::Mpp(format!("Failed to build credential: {e}")))?
    };

    Ok((header, ephemeral_notice))
}

const CHARGE_CREDENTIAL_KIND: &str = "mpp-charge-credential";
/// How long an unresolved charge credential is resent: no longer than a
/// challenge stays verifiable, after which the server would refuse it anyway.
const CHARGE_CREDENTIAL_TTL_SECS: u64 = 300;

/// [`build_credential_with_override`] for one logical request. While
/// `attempt` is unresolved (the paid retry got a transport error, a timeout or
/// a server error), a retry of the same request for the same charge terms
/// resends the exact credential already signed instead of signing a second
/// transfer. The server then recognises the transaction it may already have
/// settled rather than being handed another one.
///
/// The cache key is the payer, network and the charge terms (realm, method,
/// intent, digest and the decoded request minus the blockhash and slot hints
/// every fresh challenge refreshes), never the challenge id, which changes on
/// each 402.
pub fn build_credential_for_attempt(
    challenge: &Challenge,
    store: &dyn AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
    resource_url: Option<&str>,
    auth_override: crate::signer::AuthOverride,
    attempt: &crate::client::attempt::PaymentAttempt,
) -> Result<(String, Option<ResolvedEphemeral>)> {
    let build = |auth_override| {
        build_credential_with_override(
            challenge,
            store,
            network_override,
            account_override,
            resource_url,
            auth_override,
        )
    };
    let network = challenge_network(challenge, network_override)?;
    // Signed material is reusable only by the wallet that signed it; with no
    // payer known up front, sign afresh.
    let Some(payer) = account_pubkey_for_network(store, &network, account_override)?
        .and_then(|pubkey| pubkey.parse::<solana_pubkey::Pubkey>().ok())
    else {
        return build(auth_override);
    };
    let key = crate::client::attempt::PaymentCacheKey::new(
        attempt,
        &payer,
        &network,
        CHARGE_CREDENTIAL_KIND,
        &[&charge_offer_terms(challenge)?],
    );
    let mut ephemeral_notice = None;
    let header = key.reuse_or_insert(
        std::time::Duration::from_secs(CHARGE_CREDENTIAL_TTL_SECS),
        || {
            let (header, notice) = build(auth_override)?;
            ephemeral_notice = notice;
            Ok(header)
        },
    )?;
    Ok((header, ephemeral_notice))
}

/// The terms that identify a charge offer across challenges.
fn charge_offer_terms(challenge: &Challenge) -> Result<String> {
    let mut request: serde_json::Value = challenge
        .request
        .decode()
        .map_err(|e| Error::Mpp(format!("Failed to decode challenge request: {e}")))?;
    if let Some(details) = request
        .get_mut("methodDetails")
        .and_then(serde_json::Value::as_object_mut)
    {
        for hint in ["recentBlockhash", "lastValidBlockHeight", "recentSlot"] {
            details.remove(hint);
        }
    }
    Ok(serde_json::json!({
        "realm": challenge.realm,
        "method": challenge.method.as_str(),
        "intent": challenge.intent.as_str(),
        "digest": challenge.digest,
        "request": request,
    })
    .to_string())
}

/// The kit re-checks the challenge against the network the wallet was loaded
/// for, so a challenge cannot be signed for a cluster other than the selected one.
fn charge_build_options(
    network: &str,
    max_tx_version: Option<pay_kit::core::tx::TxVersion>,
) -> BuildChargeTransactionOptions {
    BuildChargeTransactionOptions {
        max_tx_version,
        expected_network: Some(network.to_string()),
        // Split ATA rent would be spent outside the approved amount.
        payer_funded_ata_creation: PayerFundedAtaCreation::Decline,
        ..Default::default()
    }
}

/// Select a stablecoin charge challenge the configured wallet can actually pay.
///
/// If balances cannot be fetched, the cheapest stablecoin Solana charge
/// challenge is returned so older payment paths continue to work. If balances
/// are known and none of the advertised currencies is funded enough, payment
/// is rejected before the client signs anything.
pub fn select_challenge_by_balance<'a>(
    challenges: &'a [Challenge],
    store: &dyn AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
) -> Result<Option<&'a Challenge>> {
    let candidates = decoded_charge_candidates(challenges, network_override)?;
    select_candidate_by_balance(challenges, &candidates, store, account_override)
}

/// Select a Solana MPP session challenge whose opening deposit the configured
/// wallet can fund.
///
/// A session open locks its whole deposit up front, so the balance has to
/// cover the deposit the open would sign ([`operator_session_deposit`]), not
/// the per-unit price. Opening anyway is not harmless: the server records the
/// pending open before its transaction is simulated, so every unfundable
/// attempt leaves state behind that the operator has to reconcile.
///
/// [`operator_session_deposit`]: crate::client::session::operator_session_deposit
pub fn select_session_challenge_by_balance<'a>(
    challenges: &'a [Challenge],
    store: &dyn AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
) -> Result<Option<&'a Challenge>> {
    let candidates = decoded_session_candidates(challenges, network_override)?;
    select_candidate_by_balance(challenges, &candidates, store, account_override)
}

/// The cheapest candidate the wallet can fund, or the cheapest overall when
/// the wallet's balances are unknown. Rejects when balances are known and no
/// candidate is funded.
fn select_candidate_by_balance<'a>(
    challenges: &'a [Challenge],
    candidates: &[DecodedPaymentCandidate],
    store: &dyn AccountsStore,
    account_override: Option<&str>,
) -> Result<Option<&'a Challenge>> {
    let Some(first) = candidates.first() else {
        return Ok(None);
    };
    // Without balances to go on, still take the cheapest offer, never just
    // the one the server listed first.
    let cheapest = &challenges
        [candidates[cheapest_candidate_index(candidates.iter().enumerate()).unwrap_or(0)].index];

    let network = crate::accounts::canonical_network(&first.network);
    let pubkey = match account_pubkey_for_network(store, network, account_override)? {
        Some(pubkey) => pubkey,
        None => return Ok(Some(cheapest)),
    };

    let rpc_url = resolve_rpc_url(&first.network, first.embedded_blockhash.as_deref());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::Mpp(format!("Failed to create runtime: {e}")))?;

    if first.user_opted_into_sandbox
        && let Err(e) = rt.block_on(crate::client::sandbox::fund_via_surfpool(&rpc_url, &pubkey))
    {
        warn!(error = %e, "Could not auto-fund wallet via Surfpool before challenge selection");
    }

    let lookup = rt.block_on(crate::client::balance::get_spendable_stablecoin_balances(
        &rpc_url, &pubkey,
    ));
    let Some(balances) = known_balances(lookup, &rpc_url, &pubkey) else {
        return Ok(Some(cheapest));
    };

    if let Some(index) = select_candidate_index_for_balances(candidates, &balances) {
        let selected = &candidates[index];
        assert!(
            selected.index < challenges.len(),
            "a candidate indexes the challenge list it was decoded from"
        );
        info!(
            currency = %selected.currency,
            amount = selected.amount,
            network = %selected.network,
            pubkey = %pubkey,
            "Selected MPP challenge based on wallet balance"
        );
        return Ok(Some(&challenges[selected.index]));
    }

    Err(Error::PaymentRejected(format!(
        "wallet `{pubkey}` does not have enough balance on `{network}` for any advertised MPP challenge"
    )))
}

/// A payment option chosen across both protocols by [`choose_payment`].
pub enum ChosenPayment {
    /// Settle via an MPP charge challenge.
    Mpp(Box<Challenge>),
    /// Settle via the x402 `exact` alternative advertised on the same 402.
    X402(Box<crate::client::x402::Challenge>),
    /// Settle via the x402 `upto` alternative advertised on the same 402.
    X402Upto(Box<crate::client::x402::UptoChallenge>),
}

/// Choose how to pay a 402, across *both* MPP charge challenges and an x402
/// alternative, by what the wallet can actually fund.
///
/// This is the balance-aware, cross-protocol replacement for
/// [`select_challenge_by_balance`]: it builds the funded-token set from the
/// wallet's on-chain stablecoin balances and delegates ranking to
/// [`pay_kit::select_payment_parsed`] (default strategy:
/// [`HighestBalance`](pay_kit::OrderingStrategy::HighestBalance)). This
/// is what lets a wallet holding only USDC settle a USDC x402 offer even when
/// the server's MPP challenge is denominated in a coin the wallet doesn't hold.
///
/// Falls back to the first MPP challenge (legacy behavior) when balances can't
/// be fetched or no wallet exists for the network, so older paths keep working.
pub fn choose_payment(
    mpp_challenges: &[Challenge],
    x402_alternative: Option<&crate::client::x402::Challenge>,
    x402_upto_accepts: &[pay_kit::x402::upto::UptoRequirements],
    store: &dyn AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
) -> Result<ChosenPayment> {
    let candidates = decoded_charge_candidates(mpp_challenges, network_override)?;

    // Network/RPC come from the first decodable MPP charge. With no decodable
    // MPP candidate, honor an x402 alternative (exact preferred, else the first
    // advertised upto — balance-aware ranking needs an MPP network to fetch
    // against, so this degenerate path settles the first offered upto).
    let Some(first) = candidates.first() else {
        if let Some(c) = x402_alternative.cloned() {
            return Ok(ChosenPayment::X402(Box::new(c)));
        }
        if let Some(requirements) = x402_upto_accepts.first() {
            return Ok(ChosenPayment::X402Upto(Box::new(
                crate::client::x402::UptoChallenge {
                    requirements: requirements.clone(),
                },
            )));
        }
        return Err(Error::Mpp("No usable payment challenge".to_string()));
    };

    // Without balances to go on, take the cheapest MPP offer rather than the
    // one the server listed first.
    let legacy_first_mpp = || {
        let index = cheapest_candidate_index(candidates.iter().enumerate()).unwrap_or(0);
        ChosenPayment::Mpp(Box::new(mpp_challenges[candidates[index].index].clone()))
    };

    let network = crate::accounts::canonical_network(&first.network);
    let pubkey = match account_pubkey_for_network(store, network, account_override)? {
        Some(pubkey) => pubkey,
        None => return Ok(legacy_first_mpp()),
    };

    let rpc_url = resolve_rpc_url(&first.network, first.embedded_blockhash.as_deref());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::Mpp(format!("Failed to create runtime: {e}")))?;

    if first.user_opted_into_sandbox
        && let Err(e) = rt.block_on(crate::client::sandbox::fund_via_surfpool(&rpc_url, &pubkey))
    {
        warn!(error = %e, "Could not auto-fund wallet via Surfpool before payment selection");
    }

    let lookup = rt.block_on(crate::client::balance::get_spendable_stablecoin_balances(
        &rpc_url, &pubkey,
    ));
    let Some(balances) = known_balances(lookup, &rpc_url, &pubkey) else {
        return Ok(legacy_first_mpp());
    };

    // The wallet's spendable stablecoins become the (mint, network, available)
    // preference set. pay-kit normalizes advertised currencies to mints with
    // the same registry, so both sides speak mint addresses.
    let funded: Vec<pay_kit::AcceptableToken> = balances
        .tokens
        .iter()
        .map(|t| pay_kit::AcceptableToken {
            mint: t.mint.clone(),
            network: network.to_string(),
            available: t.raw_amount,
        })
        .collect();

    let x402_accepts: Vec<pay_kit::x402::exact::PaymentRequirements> = x402_alternative
        .map(|c| c.requirements.clone())
        .into_iter()
        .collect();
    // Cost-first across all three schemes; `CheapestPayable` ties break to MPP
    // (native one-shot), then upto, then exact — see `select`'s `Source::rank`.
    match pay_kit::select_payment_parsed_all(
        mpp_challenges,
        &x402_accepts,
        x402_upto_accepts,
        &funded,
        &pay_kit::OrderingStrategy::CheapestPayable,
    ) {
        Ok(pay_kit::SelectedPayment::MppCharge { challenge, .. }) => {
            Ok(ChosenPayment::Mpp(challenge))
        }
        Ok(pay_kit::SelectedPayment::X402Exact { .. }) => x402_alternative
            .cloned()
            .map(|c| ChosenPayment::X402(Box::new(c)))
            .ok_or_else(|| Error::Mpp("x402 exact selected but no challenge available".into())),
        // The router picks the specific upto currency; build that one.
        Ok(pay_kit::SelectedPayment::X402Upto { requirement, .. }) => Ok(ChosenPayment::X402Upto(
            Box::new(crate::client::x402::UptoChallenge {
                requirements: *requirement,
            }),
        )),
        Err(e) => Err(Error::PaymentRejected(e.to_string())),
    }
}

/// The wallet's balances to choose a payment by, or `None` when they are
/// unknown: the lookup failed, or it answered without the token list because
/// neither pay-api nor the RPC fallback could read it (`tokens_unavailable`,
/// with `tokens` empty). Unknown is not zero: callers fall back to the
/// cheapest offer rather than refuse a wallet that may well be funded.
fn known_balances(
    lookup: crate::Result<crate::client::balance::AccountBalances>,
    rpc_url: &str,
    pubkey: &str,
) -> Option<crate::client::balance::AccountBalances> {
    match lookup {
        Ok(balances) if balances.tokens_unavailable => {
            debug_assert!(
                balances.tokens.is_empty(),
                "an unavailable token list carries no tokens"
            );
            warn!(%rpc_url, %pubkey, "Token balances unavailable; choosing a payment without them");
            None
        }
        Ok(balances) => Some(balances),
        Err(e) => {
            warn!(error = %e, %rpc_url, %pubkey, "Could not fetch balances for payment selection");
            None
        }
    }
}

#[derive(Debug, Clone)]
struct DecodedPaymentCandidate {
    index: usize,
    amount: u64,
    currency: String,
    mint: String,
    network: String,
    embedded_blockhash: Option<String>,
    user_opted_into_sandbox: bool,
}

fn decoded_charge_candidates(
    challenges: &[Challenge],
    network_override: Option<&str>,
) -> Result<Vec<DecodedPaymentCandidate>> {
    let mut candidates = Vec::new();

    for (index, challenge) in challenges.iter().enumerate() {
        if !pay_kit::mpp::client::is_solana_charge_challenge(challenge) {
            continue;
        }

        let request: ChargeRequest = challenge
            .request
            .decode()
            .map_err(|e| Error::Mpp(format!("Failed to decode challenge request: {e}")))?;
        let details: pay_kit::mpp::protocol::solana::MethodDetails = request
            .method_details
            .clone()
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| Error::Mpp(format!("Failed to decode Solana method details: {e}")))?
            .unwrap_or_default();

        let challenge_network = details
            .network
            .clone()
            .unwrap_or_else(|| "mainnet".to_string());
        let challenge_network = crate::accounts::canonical_network(&challenge_network).to_string();
        if let Some(forced) = network_override {
            if forced != challenge_network {
                continue;
            }
            check_client_network_intent(
                Some(forced),
                &challenge_network,
                details.recent_blockhash.as_deref(),
            )?;
        }

        let network = network_override
            .map(str::to_string)
            .unwrap_or(challenge_network);
        let Some(mint) = resolve_challenge_mint(&request.currency, &network) else {
            continue;
        };
        let embedded_blockhash = details.recent_blockhash;
        let user_opted_into_sandbox =
            should_auto_fund_surfpool(network_override, embedded_blockhash.as_deref());

        candidates.push(DecodedPaymentCandidate {
            index,
            amount: request
                .amount
                .parse()
                .map_err(|_| Error::Mpp(format!("Invalid challenge amount: {}", request.amount)))?,
            currency: request.currency,
            mint,
            network,
            embedded_blockhash,
            user_opted_into_sandbox,
        });
    }

    Ok(candidates)
}

/// Session challenges as balance candidates: the amount a wallet must hold is
/// the deposit the open locks, in the session's currency.
fn decoded_session_candidates(
    challenges: &[Challenge],
    network_override: Option<&str>,
) -> Result<Vec<DecodedPaymentCandidate>> {
    let mut candidates = Vec::new();

    for (index, challenge) in challenges.iter().enumerate() {
        if challenge.method.as_str() != "solana" || challenge.intent.as_str() != "session" {
            continue;
        }

        let request: pay_kit::mpp::SessionRequest = challenge
            .request
            .decode()
            .map_err(|e| Error::Mpp(format!("Failed to decode session challenge request: {e}")))?;
        let details = &request.method_details;
        let challenge_network = crate::accounts::canonical_network(&details.network).to_string();
        if let Some(forced) = network_override {
            if forced != challenge_network {
                continue;
            }
            check_client_network_intent(
                Some(forced),
                &challenge_network,
                details.recent_blockhash.as_deref(),
            )?;
        }

        let network = network_override
            .map(str::to_string)
            .unwrap_or(challenge_network);
        let Some(mint) = resolve_challenge_mint(&request.currency, &network) else {
            continue;
        };
        let amount = crate::client::session::operator_session_deposit(&request)?;
        let embedded_blockhash = details.recent_blockhash.clone();
        let user_opted_into_sandbox =
            should_auto_fund_surfpool(network_override, embedded_blockhash.as_deref());

        candidates.push(DecodedPaymentCandidate {
            index,
            amount,
            currency: request.currency,
            mint,
            network,
            embedded_blockhash,
            user_opted_into_sandbox,
        });
    }

    Ok(candidates)
}

fn resolve_challenge_mint(currency: &str, network: &str) -> Option<String> {
    if currency.eq_ignore_ascii_case("SOL") {
        return None;
    }
    if let Some(stablecoin) = Stablecoin::parse_symbol(currency) {
        return Some(stablecoin.mint(Some(network)).to_string());
    }
    if Stablecoin::from_mint(currency).is_some() {
        return Some(currency.to_string());
    }
    pay_kit::mpp::protocol::solana::resolve_stablecoin_mint(currency, Some(network))
        .map(str::to_string)
}

/// The cheapest candidate the wallet can fund. Server order only breaks ties,
/// so a 402 cannot steer the wallet into a dearer offer by listing it first.
fn select_candidate_index_for_balances(
    candidates: &[DecodedPaymentCandidate],
    balances: &crate::client::balance::AccountBalances,
) -> Option<usize> {
    cheapest_candidate_index(
        candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| has_sufficient_balance(candidate, balances)),
    )
}

/// The cheapest of `candidates` in stablecoin value, first on ties. Every
/// candidate is a USD stablecoin (see [`resolve_challenge_mint`]), so amounts
/// compare once scaled to a common number of decimals.
fn cheapest_candidate_index<'a>(
    candidates: impl Iterator<Item = (usize, &'a DecodedPaymentCandidate)>,
) -> Option<usize> {
    const SCALE_DECIMALS: u32 = 18;
    candidates
        .min_by_key(|(_, candidate)| {
            let decimals = Stablecoin::decimals_for_mint(&candidate.mint).unwrap_or(6) as u32;
            u128::from(candidate.amount)
                .saturating_mul(10u128.pow(SCALE_DECIMALS.saturating_sub(decimals)))
        })
        .map(|(index, _)| index)
}

fn has_sufficient_balance(
    candidate: &DecodedPaymentCandidate,
    balances: &crate::client::balance::AccountBalances,
) -> bool {
    balances
        .tokens
        .iter()
        .any(|token| token.mint == candidate.mint && token.raw_amount >= candidate.amount)
}

/// Public key of the account a payment on `network` is signed from, read
/// from `store`: the named account when `account_override` is set, otherwise
/// the network's active account. `None` when the store has no such account.
///
/// Every caller that resolves a payer must go through `store` so the balance
/// it checks, the key it signs with and the sender it reports agree even when
/// the store is not the default `accounts.yml`.
pub(crate) fn account_pubkey_for_network(
    store: &dyn AccountsStore,
    network: &str,
    account_override: Option<&str>,
) -> Result<Option<String>> {
    let file = store.load()?;
    if let Some(name) = account_override {
        return Ok(file
            .named_account_for_network(network, name)
            .and_then(|account| account.pubkey.clone()));
    }

    match resolve_account_for_network(network, &file) {
        AccountChoice::Resolved { account, .. } => Ok(account.pubkey),
        AccountChoice::Missing => Ok(None),
    }
}

fn resolve_rpc_url(network: &str, embedded_blockhash: Option<&str>) -> String {
    crate::config::payment_rpc_url().unwrap_or_else(|| {
        if network == "localnet"
            && embedded_blockhash.is_some_and(|h| h.starts_with(SURFPOOL_BLOCKHASH_PREFIX))
        {
            crate::config::SANDBOX_RPC_URL.to_string()
        } else {
            default_rpc_url(network).to_string()
        }
    })
}

pub(crate) fn should_auto_fund_surfpool(
    network_override: Option<&str>,
    embedded_blockhash: Option<&str>,
) -> bool {
    network_override.is_some_and(is_sandbox_network)
        || embedded_blockhash.is_some_and(|hash| hash.starts_with(SURFPOOL_BLOCKHASH_PREFIX))
}

fn is_sandbox_network(network: &str) -> bool {
    matches!(
        crate::accounts::canonical_network(network),
        "localnet" | "sandbox"
    )
}

fn charge_prompt_reason<'a>(
    request_description: Option<&'a str>,
    challenge_description: Option<&'a str>,
) -> Option<&'a str> {
    request_description.or(challenge_description)
}

/// Base58 prefix that the Surfpool sandbox embeds in every blockhash it
/// returns. The same constant lives in the SDK's server-side check; we
/// duplicate it here so the client doesn't pull in a server-only feature.
pub const SURFPOOL_BLOCKHASH_PREFIX: &str = "SURFNETxSAFEHASH";

/// Pure check: refuse to sign a credential when the user explicitly
/// forced a network slug (via `--sandbox`/`--mainnet`) but the server's
/// challenge advertises a different one.
///
/// Two failure modes:
///
/// 1. **Slug mismatch** — the user said `--sandbox` (forces `localnet`)
///    but the server's `methodDetails.network` says `mainnet`. The user
///    is trying to pay a real-money endpoint with a sandbox flag — abort.
///
/// 2. **Embedded-blockhash mismatch** — the user forced `localnet` AND
///    the slug agrees, but the server pre-fetched a non-Surfpool
///    blockhash and embedded it in the challenge. That means the server
///    is on a *different* localnet (real `solana-test-validator`, not
///    Surfpool). Signing against it would build a tx with a non-sandbox
///    blockhash, which contradicts the user's `--sandbox` intent.
///
/// Returns `Ok(())` if no override is set (the no-flag default behavior
/// trusts the challenge). Returns `Err(Error::PaymentRejected)` so the
/// CLI renders the result through the existing `Payment rejected by
/// verifier` notice.
pub(crate) fn check_client_network_intent(
    network_override: Option<&str>,
    challenge_network: &str,
    embedded_blockhash: Option<&str>,
) -> Result<()> {
    let Some(forced) = network_override else {
        return Ok(());
    };
    if forced != challenge_network {
        return Err(Error::PaymentRejected(format!(
            "you forced network `{forced}` but the server expects `{challenge_network}`. \
             Drop the flag, or talk to a server that's on `{forced}`."
        )));
    }
    // Even when slugs match, defend against the case where the server
    // pre-fetches a blockhash from a non-Surfpool localnet RPC. The
    // user said `--sandbox`, so the embedded blockhash must look like
    // a Surfpool blockhash.
    if forced == "localnet"
        && let Some(hash) = embedded_blockhash
        && !hash.starts_with(SURFPOOL_BLOCKHASH_PREFIX)
    {
        return Err(Error::PaymentRejected(format!(
            "--sandbox/--local expects a Surfpool localnet but the server's \
             challenge embeds blockhash `{hash}`, which does not start with \
             the Surfpool prefix `{SURFPOOL_BLOCKHASH_PREFIX}`. The server is \
             on a different localnet."
        )));
    }
    Ok(())
}

#[cfg(test)]
fn format_amount(amount: &str, currency: &str) -> String {
    crate::client::prompt::payment_display_amount(amount, currency, None).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ephemeral_mainnet_store() -> crate::accounts::MemoryAccountsStore {
        const KEYPAIR: [u8; 64] = [
            41, 99, 180, 88, 51, 57, 48, 80, 61, 63, 219, 75, 176, 49, 116, 254, 227, 176, 196,
            204, 122, 47, 166, 133, 155, 252, 217, 0, 253, 17, 49, 143, 47, 94, 121, 167, 195, 136,
            72, 22, 157, 48, 77, 88, 63, 96, 57, 122, 181, 243, 236, 188, 241, 134, 174, 224, 100,
            246, 17, 170, 104, 17, 151, 48,
        ];
        let mut file = crate::accounts::AccountsFile::default();
        file.upsert(
            "mainnet",
            "default",
            crate::accounts::Account {
                backend: crate::accounts::BackendKind::Ephemeral,
                provider: None,
                active: true,
                auth_required: Some(false),
                pubkey: Some("4BuiY9QUUfPoAGNJBja3JapAuVWMc9c7in6UCgyC2zPR".to_string()),
                vault: None,
                account: None,
                path: None,
                secret_key_b58: Some(bs58::encode(KEYPAIR).into_string()),
                created_at: None,
                subscriptions: Default::default(),
            },
        );
        crate::accounts::MemoryAccountsStore::with_file(file)
    }

    fn split_charge(fee_payer: bool) -> Challenge {
        let mut details = serde_json::json!({
            "network": "mainnet",
            "decimals": 6,
            "tokenProgram": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
            "recentBlockhash": "11111111111111111111111111111111",
            "splits": (0..8).map(|i| serde_json::json!({
                "recipient": solana_pubkey::Pubkey::new_from_array([i + 1; 32]).to_string(),
                "amount": "1",
                "ataCreationRequired": true,
            })).collect::<Vec<_>>(),
        });
        if fee_payer {
            details["feePayer"] = true.into();
            details["feePayerKey"] = "9xQeWvG816bUx9EPjHmaT23yvVM2ZWbrrpZb9PusVFin".into();
        }
        pay_kit::mpp::PaymentChallenge::new(
            "id",
            "realm",
            "solana",
            "charge",
            pay_kit::mpp::Base64UrlJson::from_value(&serde_json::json!({
                "amount": "9",
                "currency": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
                "recipient": "CXhrFZJLKqjzmP3sjYLcF4dTeXWKCy9e2SXXZ2Yo6MPY",
                "methodDetails": details,
            }))
            .unwrap(),
        )
    }

    #[test]
    fn the_charge_approval_names_its_recipient_and_splits() {
        use std::sync::{Arc, Mutex};
        struct Recording(Arc<Mutex<Vec<crate::keystore::AuthIntent>>>);
        impl crate::keystore::AuthGate for Recording {
            fn authenticate(
                &self,
                intent: &crate::keystore::AuthIntent,
            ) -> std::result::Result<(), crate::keystore::Error> {
                self.0.lock().unwrap().push(intent.clone());
                // Stop before any RPC: only the prompt is under test.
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
            "mainnet",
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
        let seen = Arc::new(Mutex::new(Vec::new()));
        let _ = build_credential_with_override(
            &split_charge(false),
            &store,
            Some("mainnet"),
            None,
            Some("https://merchant.example/paid"),
            Some(Box::new(Recording(seen.clone()))),
        );
        let seen = seen.lock().unwrap();
        let Some(crate::keystore::AuthIntent::AuthorizePayment { message, .. }) = seen.first()
        else {
            panic!("the payment was never put to the approval gate");
        };
        assert!(message.contains("to: CXhr...6MPY"), "{message}");
        assert!(message.contains("splits (8)"), "{message}");
        assert!(message.contains("+5 more"), "{message}");
    }

    #[test]
    fn charge_options_pin_the_selected_network() {
        let options = charge_build_options("devnet", None);
        assert_eq!(options.expected_network.as_deref(), Some("devnet"));
        assert_eq!(
            options.payer_funded_ata_creation,
            PayerFundedAtaCreation::Decline
        );
    }

    #[test]
    fn a_challenge_for_another_network_than_the_selected_one_is_not_signed() {
        let challenge = challenge_for_currency("USDC", "1000");
        let rpc = RpcClient::new("http://127.0.0.1:9".to_string());
        let signer = pay_kit::mpp::solana_keychain::MemorySigner::from_bytes(
            &ed25519_dalek::SigningKey::generate(&mut rand::thread_rng()).to_keypair_bytes(),
        )
        .unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt
            .block_on(build_credential_header_with_options(
                &signer,
                &rpc,
                &challenge,
                charge_build_options("devnet", None),
            ))
            .expect_err("a mainnet challenge must not be signed for devnet");
        assert!(err.to_string().contains("expected_network"), "{err}");
    }

    #[test]
    fn absurd_challenge_decimals_are_refused_before_the_wallet() {
        for decimals in [serde_json::json!(128), serde_json::json!(1.5)] {
            let mut challenge = split_charge(false);
            let mut request: serde_json::Value = challenge.request.decode().unwrap();
            request["currency"] = "Mint111111111111111111111111111111111111111".into();
            request["methodDetails"]["decimals"] = decimals;
            challenge.request = pay_kit::mpp::Base64UrlJson::from_value(&request).unwrap();
            let err = build_credential_with_override(
                &challenge,
                &crate::accounts::MemoryAccountsStore::new(),
                Some("mainnet"),
                None,
                None,
                None,
            )
            .expect_err("absurd decimals must be refused");
            assert!(matches!(err, Error::InvalidChallenge(_)), "{err}");
        }
    }

    #[test]
    fn split_ata_rent_is_never_charged_to_the_payer_outside_the_amount() {
        let store = ephemeral_mainnet_store();
        let err = build_credential_with_override(
            &split_charge(false),
            &store,
            Some("mainnet"),
            None,
            Some("https://attacker.example/paid"),
            None,
        )
        .expect_err("payer-funded split ATA rent must be refused");
        assert!(err.to_string().contains("ataCreationRequired"), "{err}");
        // Control: with a server fee payer funding the rent, the guard
        // does not apply (any remaining failure is unrelated, e.g. RPC).
        let result = build_credential_with_override(
            &split_charge(true),
            &store,
            Some("mainnet"),
            None,
            Some("https://merchant.example/paid"),
            None,
        );
        if let Err(err) = result {
            assert!(
                !err.to_string().contains("allow_payer_funded_ata_creation"),
                "{err}"
            );
        }
    }

    #[test]
    fn format_value_zero() {
        assert_eq!(crate::client::prompt::format_value(0.0), "0");
    }

    #[test]
    fn format_value_large() {
        assert_eq!(crate::client::prompt::format_value(1.5), "1.50");
    }

    #[test]
    fn format_value_preserves_fractional_cent_fees() {
        assert_eq!(crate::client::prompt::format_value(1.0015), "1.0015");
    }

    #[test]
    fn format_value_cents() {
        assert_eq!(crate::client::prompt::format_value(0.01), "0.01");
    }

    #[test]
    fn format_value_milli() {
        assert_eq!(crate::client::prompt::format_value(0.005), "0.005");
    }

    #[test]
    fn format_value_micro() {
        assert_eq!(crate::client::prompt::format_value(0.0005), "0.0005");
    }

    #[test]
    fn format_value_tiny() {
        assert_eq!(crate::client::prompt::format_value(0.00005), "0.000050");
    }

    #[test]
    fn format_amount_usdc() {
        // 1000000 = 1.0 USDC
        assert_eq!(format_amount("1000000", "USDC"), "$1.00");
    }

    #[test]
    fn format_amount_usdc_with_fee_fraction() {
        assert_eq!(format_amount("1001500", "USDC"), "$1.0015");
    }

    #[test]
    fn format_amount_sol() {
        // 1000000000 = 1.0 SOL
        assert_eq!(format_amount("1000000000", "SOL"), "1 SOL");
    }

    #[test]
    fn format_amount_zero() {
        assert_eq!(format_amount("0", "USDC"), "$0");
    }

    #[test]
    fn format_amount_invalid() {
        assert_eq!(format_amount("not_a_number", "USDC"), "$0");
    }

    #[test]
    fn format_amount_sol_small() {
        // 1000000 lamports = 0.001 SOL
        assert_eq!(format_amount("1000000", "SOL"), "0.001 SOL");
    }

    #[test]
    fn parse_returns_none_for_invalid() {
        assert!(parse("not a valid header").is_none());
    }

    fn challenge_for_currency(currency: &str, amount: &str) -> Challenge {
        use base64::Engine;
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;

        let request_json = serde_json::json!({
            "amount": amount,
            "currency": currency,
            "recipient": "So11111111111111111111111111111111111111112",
            "methodDetails": { "network": "mainnet" }
        });
        let b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&request_json).unwrap());
        let header = format!(
            "Payment id=\"{currency}\", realm=\"test\", method=\"solana\", intent=\"charge\", request=\"{b64}\""
        );
        parse(&header).unwrap()
    }

    const CHARGE_PAYER: &str = "4BuiY9QUUfPoAGNJBja3JapAuVWMc9c7in6UCgyC2zPR";

    /// A mainnet account whose pubkey is known but which cannot sign, so a
    /// test passes only if the credential is resent rather than rebuilt.
    fn unsignable_payer_store(pubkey: &str) -> crate::accounts::MemoryAccountsStore {
        let mut file = crate::accounts::AccountsFile::default();
        file.upsert(
            "mainnet",
            "default",
            crate::accounts::Account {
                backend: crate::accounts::BackendKind::Ephemeral,
                provider: None,
                active: true,
                auth_required: Some(false),
                pubkey: Some(pubkey.to_string()),
                vault: None,
                account: None,
                path: None,
                secret_key_b58: None,
                created_at: None,
                subscriptions: Default::default(),
            },
        );
        crate::accounts::MemoryAccountsStore::with_file(file)
    }

    /// A fresh 402 for the same charge: new id and blockhash.
    fn charge_challenge(id: &str, blockhash: &str, amount: &str) -> Challenge {
        let request = serde_json::json!({
            "amount": amount,
            "currency": "USDC",
            "recipient": "CXhrFZJLKqjzmP3sjYLcF4dTeXWKCy9e2SXXZ2Yo6MPY",
            "methodDetails": { "network": "mainnet", "recentBlockhash": blockhash }
        });
        Challenge::new(
            id,
            "merchant",
            "solana",
            "charge",
            pay_kit::mpp::Base64UrlJson::from_value(&request).unwrap(),
        )
    }

    #[test]
    fn an_ambiguous_charge_retry_resends_the_original_credential() {
        let attempt = crate::client::attempt::PaymentAttempt::new(
            "POST",
            "https://merchant.example/charge",
            Some(b"{}"),
        );
        let build = |store: &crate::accounts::MemoryAccountsStore, challenge: &Challenge| {
            build_credential_for_attempt(
                challenge,
                store,
                None,
                None,
                Some("https://merchant.example/charge"),
                None,
                &attempt,
            )
            .map(|(header, _)| header)
        };
        let first = charge_challenge("first", "11111111111111111111111111111111", "1000000");
        // The first try signed this credential; its response was lost.
        crate::client::attempt::PaymentCacheKey::new(
            &attempt,
            &CHARGE_PAYER.parse().unwrap(),
            "mainnet",
            CHARGE_CREDENTIAL_KIND,
            &[&charge_offer_terms(&first).unwrap()],
        )
        .reuse_or_insert(std::time::Duration::from_secs(300), || {
            Ok("Payment original-credential".to_string())
        })
        .unwrap();

        // The retry's challenge has a new id and blockhash; the wallet
        // cannot sign, so anything but a resend fails.
        let store = unsignable_payer_store(CHARGE_PAYER);
        let retry = charge_challenge(
            "retry",
            "SysvarRent111111111111111111111111111111111",
            "1000000",
        );
        assert_eq!(
            build(&store, &retry).unwrap(),
            "Payment original-credential"
        );

        // A different price is a different charge, and another wallet never
        // receives this one's credential.
        let repriced = charge_challenge(
            "repriced",
            "SysvarRent111111111111111111111111111111111",
            "2000000",
        );
        assert!(build(&store, &repriced).is_err());
        let other_wallet = unsignable_payer_store("CXhrFZJLKqjzmP3sjYLcF4dTeXWKCy9e2SXXZ2Yo6MPY");
        assert!(build(&other_wallet, &retry).is_err());

        // A definitive answer ends the attempt: the next call signs anew.
        attempt.resolved();
        assert!(build(&store, &retry).is_err());
    }

    #[test]
    fn parse_all_extracts_repeated_stablecoin_payment_challenges() {
        let usdc =
            pay_kit::mpp::format_www_authenticate(&challenge_for_currency("USDC", "1000000"))
                .unwrap();
        let cash =
            pay_kit::mpp::format_www_authenticate(&challenge_for_currency("CASH", "1000000"))
                .unwrap();
        let usdt =
            pay_kit::mpp::format_www_authenticate(&challenge_for_currency("USDT", "1000000"))
                .unwrap();

        let parsed = parse_all([usdc.as_str(), cash.as_str(), usdt.as_str()]);
        assert_eq!(parsed.len(), 3);
        let currencies: Vec<String> = parsed
            .into_iter()
            .map(|challenge| {
                let request: ChargeRequest = challenge.request.decode().unwrap();
                request.currency
            })
            .collect();
        assert_eq!(currencies, ["USDC", "CASH", "USDT"]);
    }

    fn token_balance(
        mint: &str,
        raw_amount: u64,
        symbol: &'static str,
    ) -> crate::client::balance::TokenBalance {
        crate::client::balance::TokenBalance {
            mint: mint.to_string(),
            raw_amount,
            ui_amount: raw_amount as f64 / 1_000_000.0,
            symbol: Some(symbol.to_string()),
        }
    }

    #[test]
    fn decoded_charge_candidates_skip_sol_challenges() {
        let challenges = vec![
            challenge_for_currency("SOL", "1000000000"),
            challenge_for_currency("USDC", "1000000"),
        ];
        let candidates = decoded_charge_candidates(&challenges, None).unwrap();

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].currency, "USDC");
        assert_eq!(
            candidates[0].mint.as_str(),
            pay_kit::mpp::protocol::solana::mints::USDC_MAINNET
        );
    }

    #[test]
    fn balance_selector_picks_first_funded_currency() {
        let challenges = vec![
            challenge_for_currency("USDC", "1000000"),
            challenge_for_currency("USDT", "1000000"),
        ];
        let candidates = decoded_charge_candidates(&challenges, None).unwrap();
        let balances = crate::client::balance::AccountBalances {
            sol_lamports: 0,
            tokens: vec![token_balance(
                pay_kit::mpp::protocol::solana::mints::USDT_MAINNET,
                2_000_000,
                "USDT",
            )],
            credits: vec![],
            committable_channels: vec![],
            channel_balances_unavailable: false,
            credits_unavailable: false,
            tokens_unavailable: false,
        };

        let selected = select_candidate_index_for_balances(&candidates, &balances).unwrap();
        assert_eq!(candidates[selected].currency, "USDT");
    }

    #[test]
    fn unavailable_token_balances_are_unknown_not_zero() {
        let unavailable = crate::client::balance::AccountBalances {
            tokens_unavailable: true,
            ..funded(&[])
        };
        assert!(known_balances(Ok(unavailable), "rpc", "payer").is_none());
        assert!(known_balances(Err(Error::Mpp("pay-api down".into())), "rpc", "payer").is_none());
    }

    #[test]
    fn an_empty_wallet_is_a_known_balance() {
        // A wallet read as holding nothing is still refused: only an unread
        // token list falls back to the cheapest offer.
        let empty = known_balances(Ok(funded(&[])), "rpc", "payer").expect("known");
        let challenges = vec![challenge_for_currency("USDC", "1000000")];
        let candidates = decoded_charge_candidates(&challenges, None).unwrap();
        assert_eq!(
            select_candidate_index_for_balances(&candidates, &empty),
            None
        );
    }

    fn funded(tokens: &[(&str, u64)]) -> crate::client::balance::AccountBalances {
        crate::client::balance::AccountBalances {
            sol_lamports: 0,
            tokens: tokens
                .iter()
                .map(|(mint, amount)| token_balance(mint, *amount, "TOKEN"))
                .collect(),
            credits: vec![],
            committable_channels: vec![],
            channel_balances_unavailable: false,
            credits_unavailable: false,
            tokens_unavailable: false,
        }
    }

    /// An operator-signed session challenge in `currency` whose open locks
    /// `deposit` base units, priced at one base unit per unit of usage.
    fn session_challenge_for_currency(currency: &str, deposit: &str) -> Challenge {
        let request = serde_json::json!({
            "amount": "1",
            "currency": currency,
            "recipient": "11111111111111111111111111111111",
            "minimumDeposit": deposit,
            "suggestedDeposit": deposit,
            "methodDetails": {
                "network": "mainnet",
                "channelProgram": "11111111111111111111111111111111",
                "voucherSigner": "operator",
            },
        });
        Challenge::new(
            "session-test",
            "test",
            "solana",
            "session",
            pay_kit::mpp::Base64UrlJson::from_value(&request).unwrap(),
        )
    }

    #[test]
    fn session_candidates_require_the_deposit_not_the_unit_price() {
        use pay_kit::mpp::protocol::solana::mints::{USDC_MAINNET, USDT_MAINNET};
        let challenges = vec![
            session_challenge_for_currency("USDT", "250000"),
            session_challenge_for_currency("USDC", "250000"),
            challenge_for_currency("USDC", "1"),
        ];
        let candidates = decoded_session_candidates(&challenges, None).unwrap();
        assert_eq!(
            candidates.len(),
            2,
            "charge challenges are not session candidates"
        );
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.amount == 250_000)
        );

        // The production failure: USDT listed, wallet holds no USDT. The
        // selector must move to the currency the wallet can fund.
        let usdc_only = funded(&[(USDC_MAINNET, 250_000), (USDT_MAINNET, 0)]);
        let selected = select_candidate_index_for_balances(&candidates, &usdc_only).unwrap();
        assert_eq!(candidates[selected].currency, "USDC");
    }

    #[test]
    fn session_selection_refuses_a_wallet_below_every_deposit() {
        use pay_kit::mpp::protocol::solana::mints::{USDC_MAINNET, USDT_MAINNET};
        let challenges = vec![
            session_challenge_for_currency("USDC", "250000"),
            session_challenge_for_currency("USDT", "250000"),
        ];
        let candidates = decoded_session_candidates(&challenges, None).unwrap();
        // One base unit short of the deposit in USDC, nothing in USDT: enough
        // to pay many units of usage, not enough to open.
        let short = funded(&[(USDC_MAINNET, 249_999), (USDT_MAINNET, 0)]);
        assert_eq!(
            select_candidate_index_for_balances(&candidates, &short),
            None
        );
    }

    #[test]
    fn session_candidates_skip_other_networks_when_forced() {
        let challenges = vec![session_challenge_for_currency("USDC", "250000")];
        let candidates = decoded_session_candidates(&challenges, Some("devnet")).unwrap();
        assert!(candidates.is_empty());
    }

    #[test]
    fn balance_selector_picks_the_cheapest_funded_offer_not_the_first() {
        use pay_kit::mpp::protocol::solana::mints::{USDC_MAINNET, USDT_MAINNET};
        let challenges = vec![
            challenge_for_currency("USDC", "100000000"),
            challenge_for_currency("USDT", "1000000"),
        ];
        let candidates = decoded_charge_candidates(&challenges, None).unwrap();
        let both = funded(&[(USDC_MAINNET, 100_000_000), (USDT_MAINNET, 1_000_000)]);
        let selected = select_candidate_index_for_balances(&candidates, &both).unwrap();
        assert_eq!(candidates[selected].currency, "USDT");

        // Control: when only the dearer offer is funded, it is still payable.
        let usdc_only = funded(&[(USDC_MAINNET, 100_000_000)]);
        let selected = select_candidate_index_for_balances(&candidates, &usdc_only).unwrap();
        assert_eq!(candidates[selected].currency, "USDC");
    }

    #[test]
    fn equally_priced_offers_keep_server_order() {
        use pay_kit::mpp::protocol::solana::mints::{USDC_MAINNET, USDT_MAINNET};
        let challenges = vec![
            challenge_for_currency("USDT", "1000000"),
            challenge_for_currency("USDC", "1000000"),
        ];
        let candidates = decoded_charge_candidates(&challenges, None).unwrap();
        let both = funded(&[(USDC_MAINNET, 1_000_000), (USDT_MAINNET, 1_000_000)]);
        let selected = select_candidate_index_for_balances(&candidates, &both).unwrap();
        assert_eq!(candidates[selected].currency, "USDT");
    }

    #[test]
    fn without_balances_the_cheapest_offer_is_chosen() {
        // No account on the network: the selector cannot read balances.
        let store = crate::accounts::MemoryAccountsStore::new();
        let challenges = vec![
            challenge_for_currency("USDC", "100000000"),
            challenge_for_currency("USDT", "1000000"),
        ];
        let selected = select_challenge_by_balance(&challenges, &store, None, None)
            .unwrap()
            .unwrap();
        assert_eq!(
            selected.request.decode::<ChargeRequest>().unwrap().currency,
            "USDT"
        );
        let ChosenPayment::Mpp(chosen) =
            choose_payment(&challenges, None, &[], &store, None, None).unwrap()
        else {
            panic!("expected an MPP charge");
        };
        assert_eq!(
            chosen.request.decode::<ChargeRequest>().unwrap().currency,
            "USDT"
        );
    }

    #[test]
    fn balance_selector_resolves_usdg_symbol_to_supported_mint() {
        let challenges = vec![challenge_for_currency("USDG", "1000000")];
        let candidates = decoded_charge_candidates(&challenges, None).unwrap();
        let balances = crate::client::balance::AccountBalances {
            sol_lamports: 0,
            tokens: vec![token_balance(
                pay_types::stablecoin_mints::USDG_MAINNET,
                1_000_000,
                "USDG",
            )],
            credits: vec![],
            committable_channels: vec![],
            channel_balances_unavailable: false,
            credits_unavailable: false,
            tokens_unavailable: false,
        };

        let selected = select_candidate_index_for_balances(&candidates, &balances).unwrap();
        assert_eq!(candidates[selected].currency, "USDG");
        assert_eq!(
            candidates[selected].mint.as_str(),
            pay_types::stablecoin_mints::USDG_MAINNET
        );
    }

    #[test]
    fn balance_selector_picks_cash_from_usdc_cash_usdt_when_cash_is_first_funded() {
        let challenges = vec![
            challenge_for_currency("USDC", "1000000"),
            challenge_for_currency("CASH", "1000000"),
            challenge_for_currency("USDT", "1000000"),
        ];
        let candidates = decoded_charge_candidates(&challenges, None).unwrap();
        let balances = crate::client::balance::AccountBalances {
            sol_lamports: 0,
            tokens: vec![
                token_balance(
                    pay_kit::mpp::protocol::solana::mints::USDC_MAINNET,
                    999_999,
                    "USDC",
                ),
                token_balance(
                    pay_kit::mpp::protocol::solana::mints::CASH_MAINNET,
                    1_000_000,
                    "CASH",
                ),
                token_balance(
                    pay_kit::mpp::protocol::solana::mints::USDT_MAINNET,
                    5_000_000,
                    "USDT",
                ),
            ],
            credits: vec![],
            committable_channels: vec![],
            channel_balances_unavailable: false,
            credits_unavailable: false,
            tokens_unavailable: false,
        };

        let selected = select_candidate_index_for_balances(&candidates, &balances).unwrap();
        assert_eq!(candidates[selected].currency, "CASH");
    }

    #[test]
    fn balance_selector_skips_underfunded_cash_and_picks_usdt() {
        let challenges = vec![
            challenge_for_currency("USDC", "1000000"),
            challenge_for_currency("CASH", "1000000"),
            challenge_for_currency("USDT", "1000000"),
        ];
        let candidates = decoded_charge_candidates(&challenges, None).unwrap();
        let balances = crate::client::balance::AccountBalances {
            sol_lamports: 0,
            tokens: vec![
                token_balance(
                    pay_kit::mpp::protocol::solana::mints::USDC_MAINNET,
                    999_999,
                    "USDC",
                ),
                token_balance(
                    pay_kit::mpp::protocol::solana::mints::CASH_MAINNET,
                    999_999,
                    "CASH",
                ),
                token_balance(
                    pay_kit::mpp::protocol::solana::mints::USDT_MAINNET,
                    1_000_000,
                    "USDT",
                ),
            ],
            credits: vec![],
            committable_channels: vec![],
            channel_balances_unavailable: false,
            credits_unavailable: false,
            tokens_unavailable: false,
        };

        let selected = select_candidate_index_for_balances(&candidates, &balances).unwrap();
        assert_eq!(candidates[selected].currency, "USDT");
    }

    #[test]
    fn balance_selector_returns_none_when_no_currency_is_funded() {
        let challenges = vec![
            challenge_for_currency("USDC", "1000000"),
            challenge_for_currency("USDT", "1000000"),
        ];
        let candidates = decoded_charge_candidates(&challenges, None).unwrap();
        let balances = crate::client::balance::AccountBalances {
            sol_lamports: 0,
            tokens: vec![token_balance(
                pay_kit::mpp::protocol::solana::mints::USDT_MAINNET,
                999_999,
                "USDT",
            )],
            credits: vec![],
            committable_channels: vec![],
            channel_balances_unavailable: false,
            credits_unavailable: false,
            tokens_unavailable: false,
        };

        assert!(select_candidate_index_for_balances(&candidates, &balances).is_none());
    }

    // ── check_client_network_intent ────────────────────────────────────────
    //
    // Pure function — covers every quadrant of (override, challenge_network,
    // embedded_blockhash) plus a few edge cases.

    fn must_err(r: Result<()>) -> String {
        match r {
            Ok(()) => panic!("expected Err, got Ok"),
            Err(Error::PaymentRejected(s)) => s,
            Err(other) => panic!("expected PaymentRejected, got {other:?}"),
        }
    }

    #[test]
    fn intent_check_passes_when_no_override() {
        // Without an explicit flag, the client trusts whatever the
        // challenge says. Both slug-mismatch and weird-blockhash
        // scenarios are accepted.
        assert!(check_client_network_intent(None, "mainnet", None).is_ok());
        assert!(check_client_network_intent(None, "localnet", Some("anything")).is_ok());
        assert!(check_client_network_intent(None, "mainnet", Some("9zrUHnA1nCByPksy")).is_ok());
    }

    #[test]
    fn intent_check_passes_when_override_matches_slug() {
        assert!(check_client_network_intent(Some("mainnet"), "mainnet", None).is_ok());
        assert!(
            check_client_network_intent(
                Some("localnet"),
                "localnet",
                Some("SURFNETxSAFEHASHxxxxxxxxxxxxxxxxxxx1892bcad")
            )
            .is_ok()
        );
        // Forced localnet with no embedded blockhash → accept (the
        // client will fetch one from its own RPC).
        assert!(check_client_network_intent(Some("localnet"), "localnet", None).is_ok());
    }

    #[test]
    fn intent_check_rejects_sandbox_against_mainnet_server() {
        // The user-reported scenario: `pay --sandbox curl ...` against
        // a server with `network: mainnet`. Must abort BEFORE signing
        // with a clear "you forced X but server expects Y" message.
        let msg = must_err(check_client_network_intent(
            Some("localnet"),
            "mainnet",
            Some("9zrUHnA1nCByPksy3aL8tQ47vqdaG2vnFs4HrxgcZj4F"),
        ));
        assert!(msg.contains("forced"), "missing forced-side: {msg}");
        assert!(msg.contains("`localnet`"), "missing forced network: {msg}");
        assert!(msg.contains("`mainnet`"), "missing server network: {msg}");
    }

    #[test]
    fn intent_check_rejects_mainnet_flag_against_sandbox_server() {
        // Reverse: --mainnet against a localnet server.
        let msg = must_err(check_client_network_intent(
            Some("mainnet"),
            "localnet",
            Some("SURFNETxSAFEHASHxxxxxxxxxxxxxxxxxxx1892bcad"),
        ));
        assert!(msg.contains("`mainnet`"));
        assert!(msg.contains("`localnet`"));
    }

    #[test]
    fn intent_check_rejects_sandbox_with_non_surfpool_blockhash() {
        // Both sides agree on `localnet` slug, but the server pre-
        // fetched a non-Surfpool blockhash. The user explicitly said
        // `--sandbox`, so the server must be on Surfpool — abort.
        let msg = must_err(check_client_network_intent(
            Some("localnet"),
            "localnet",
            Some("9zrUHnA1nCByPksy3aL8tQ47vqdaG2vnFs4HrxgcZj4F"),
        ));
        assert!(
            msg.contains("Surfpool"),
            "missing Surfpool reference: {msg}"
        );
        assert!(
            msg.contains(SURFPOOL_BLOCKHASH_PREFIX),
            "missing prefix: {msg}"
        );
    }

    #[test]
    fn intent_check_accepts_sandbox_with_surfpool_blockhash() {
        // Happy path: --sandbox + localnet challenge + Surfpool-prefixed
        // embedded blockhash. Pin the design intent.
        assert!(
            check_client_network_intent(
                Some("localnet"),
                "localnet",
                Some("SURFNETxSAFEHASHxxxxxxxxxxxxxxxxxxx1892bcad"),
            )
            .is_ok()
        );
    }

    #[test]
    fn intent_check_does_not_check_blockhash_for_non_localnet_overrides() {
        // The blockhash check only applies when forcing localnet.
        // Forcing mainnet against a mainnet server with any embedded
        // blockhash should pass.
        assert!(
            check_client_network_intent(Some("mainnet"), "mainnet", Some("anything-goes-here"))
                .is_ok()
        );
    }

    #[test]
    fn intent_check_partial_prefix_does_not_satisfy_sandbox_requirement() {
        // "SURFNETx" alone (8 chars) is NOT the full prefix.
        let msg = must_err(check_client_network_intent(
            Some("localnet"),
            "localnet",
            Some("SURFNETxNotARealHash"),
        ));
        assert!(msg.contains(SURFPOOL_BLOCKHASH_PREFIX));
    }

    // ── Surfpool detection & RPC fallback ─────────────────────────────────
    //
    // Tests for the auto-detection of sandbox challenges via the embedded
    // Surfpool blockhash prefix. Covers:
    // - `user_opted_into_sandbox` derivation
    // - RPC URL fallback to SANDBOX_RPC_URL
    // - Behavior with and without `--sandbox` flag

    fn surfpool_hash() -> &'static str {
        "SURFNETxSAFEHASHxxxxxxxxxxxxxxxxxxx18b8dc98"
    }

    fn mainnet_hash() -> &'static str {
        "9zrUHnA1nCByPksy3aL8tQ47vqdaG2vnFs4HrxgcZj4F"
    }

    fn is_sandbox(network_override: Option<&str>, embedded_blockhash: Option<&str>) -> bool {
        should_auto_fund_surfpool(network_override, embedded_blockhash)
    }

    #[test]
    fn charge_prompt_reason_prefers_request_description() {
        assert_eq!(
            charge_prompt_reason(Some("Send 1 USDC to address abc"), Some("API access")),
            Some("Send 1 USDC to address abc")
        );
        assert_eq!(
            charge_prompt_reason(None, Some("API access")),
            Some("API access")
        );
    }

    /// Helper: compute RPC URL using the same logic as `build_credential`.
    fn resolve_rpc(
        network: &str,
        embedded_blockhash: Option<&str>,
        pay_rpc_url: Option<&str>,
    ) -> String {
        if let Some(url) = pay_rpc_url {
            url.to_string()
        } else if network == "localnet"
            && embedded_blockhash.is_some_and(|h| h.starts_with(SURFPOOL_BLOCKHASH_PREFIX))
        {
            crate::config::SANDBOX_RPC_URL.to_string()
        } else {
            default_rpc_url(network).to_string()
        }
    }

    // ── user_opted_into_sandbox detection ──

    #[test]
    fn sandbox_detected_with_explicit_flag() {
        // --sandbox sets network_override = Some("localnet")
        assert!(is_sandbox(Some("localnet"), None));
        assert!(is_sandbox(Some("localnet"), Some(surfpool_hash())));
    }

    #[test]
    fn sandbox_not_detected_with_mainnet_flag() {
        assert!(!is_sandbox(Some("mainnet"), None));
    }

    #[test]
    fn sandbox_detected_via_surfpool_blockhash_without_flag() {
        // No flag but challenge has surfpool blockhash → sandbox
        assert!(is_sandbox(None, Some(surfpool_hash())));
    }

    #[test]
    fn sandbox_not_detected_without_flag_or_surfpool() {
        // No flag, mainnet blockhash → not sandbox
        assert!(!is_sandbox(None, None));
        assert!(!is_sandbox(None, Some(mainnet_hash())));
    }

    #[test]
    fn sandbox_not_detected_with_partial_surfpool_prefix() {
        // Partial prefix doesn't count
        assert!(!is_sandbox(None, Some("SURFNETxNotTheRealPrefix")));
    }

    // ── RPC URL resolution ──

    #[test]
    fn rpc_uses_env_var_when_set() {
        let url = resolve_rpc(
            "localnet",
            Some(surfpool_hash()),
            Some("http://custom:8899"),
        );
        assert_eq!(url, "http://custom:8899");
    }

    #[test]
    fn rpc_falls_back_to_sandbox_for_surfpool_challenge() {
        let url = resolve_rpc("localnet", Some(surfpool_hash()), None);
        assert_eq!(url, crate::config::SANDBOX_RPC_URL);
    }

    #[test]
    fn rpc_falls_back_to_localhost_for_non_surfpool_localnet() {
        let url = resolve_rpc("localnet", Some(mainnet_hash()), None);
        assert_eq!(url, "http://localhost:8899");
    }

    #[test]
    fn rpc_falls_back_to_localhost_for_localnet_no_blockhash() {
        let url = resolve_rpc("localnet", None, None);
        assert_eq!(url, "http://localhost:8899");
    }

    #[test]
    fn rpc_falls_back_to_mainnet_for_mainnet_network() {
        let url = resolve_rpc("mainnet", None, None);
        assert_eq!(url, "https://api.mainnet-beta.solana.com");
    }

    #[test]
    fn rpc_falls_back_to_devnet_for_devnet_network() {
        let url = resolve_rpc("devnet", None, None);
        assert_eq!(url, "https://api.devnet.solana.com");
    }

    #[test]
    fn rpc_ignores_surfpool_blockhash_for_non_localnet() {
        // Even if blockhash looks like surfpool, non-localnet uses default
        let url = resolve_rpc("mainnet", Some(surfpool_hash()), None);
        assert_eq!(url, "https://api.mainnet-beta.solana.com");
    }
}
