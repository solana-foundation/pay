//! x402 protocol support.
//!
//! Thin wrapper around `pay_kit::x402::client::exact` for challenge detection
//! and payment building.

use pay_kit::x402::solana_keychain::SolanaSigner;
use pay_kit::x402::solana_rpc_client::rpc_client::RpcClient;
use pay_kit::x402::{
    PAYMENT_REQUIRED_HEADER, X402_V1_PAYMENT_REQUIRED_HEADER, X402_VERSION_FIELD, X402_VERSION_V1,
    X402_VERSION_V2,
    client::exact::{
        build_payment_header as build_payment_header_v2, build_payment_header_v1,
        parse_x402_challenge,
    },
    exact::{
        PaymentExtensions, PaymentRequiredEnvelope, PaymentRequirements, SOLANA_DEVNET,
        SOLANA_MAINNET, SOLANA_TESTNET, default_rpc_url, generate_payment_identifier_id,
    },
    siwx::{
        SiwxChainSelectionOptions, SiwxExtension, create_siwx_header,
        siwx_extension_from_payment_required,
    },
};
use tracing::{debug, warn};

use crate::accounts::{AccountsStore, ResolvedEphemeral};
use crate::{Error, Result};

pub use pay_kit::x402::{SIGN_IN_WITH_X_HEADER, X402_V1_PAYMENT_HEADER, X402_V2_PAYMENT_HEADER};

#[derive(Debug, Clone)]
pub struct Challenge {
    pub x402_version: u64,
    pub requirements: PaymentRequirements,
    /// Raw `extensions` blob from the server's PAYMENT-REQUIRED envelope.
    /// Stored verbatim so `build_payment` can echo it back per x402 v2
    /// §5.1.2 ("client must include at least the info received").
    pub extensions: Option<serde_json::Value>,
}

/// A `sign-in-with-x` challenge bound to the resource that issued it.
#[derive(Debug, Clone)]
pub struct SiwxAuthChallenge {
    extension: SiwxExtension,
}

impl SiwxAuthChallenge {
    /// Bind `extension` to `resource_url`. The x402 SIWX spec requires the
    /// client to refuse a challenge whose `domain` or `uri` names another
    /// origin: the proof would sign this wallet in somewhere else.
    pub fn for_resource(extension: SiwxExtension, resource_url: &str) -> Result<Self> {
        if !siwx_names_origin(&extension, resource_url) {
            return Err(Error::PaymentRejected(format!(
                "Refusing to sign in to {} ({}) for a challenge from {resource_url}.",
                extension.domain, extension.uri
            )));
        }
        Ok(Self { extension })
    }

    pub fn extension(&self) -> &SiwxExtension {
        &self.extension
    }
}

/// Whether the challenge's `domain` (an RFC 3986 authority) and `uri` both
/// name the origin of `resource_url`.
fn siwx_names_origin(extension: &SiwxExtension, resource_url: &str) -> bool {
    let Ok(resource) = url::Url::parse(resource_url) else {
        return false;
    };
    let uri_matches =
        url::Url::parse(&extension.uri).is_ok_and(|uri| uri.origin() == resource.origin());
    let domain_matches = url::Url::parse(&format!("{}://{}", resource.scheme(), extension.domain))
        .is_ok_and(|domain| {
            domain.origin() == resource.origin()
                && domain.username().is_empty()
                && domain.password().is_none()
                && domain.path() == "/"
                && domain.query().is_none()
                && domain.fragment().is_none()
                && !extension.domain.ends_with('/')
        });
    uri_matches && domain_matches
}

/// An x402 `upto` (usage-metered) challenge: authorize a ceiling now, the
/// receiver authorizer settles the actual amount after serving.
#[derive(Debug, Clone)]
pub struct UptoChallenge {
    pub requirements: pay_kit::x402::upto::UptoRequirements,
}

/// An x402 `batch-settlement` challenge: one escrow channel backs many cheap
/// requests, each authorized by a cumulative voucher rather than a transaction.
#[derive(Debug, Clone)]
pub struct BatchChallenge {
    pub requirements: pay_kit::x402::batch_settlement::BatchRequirements,
    /// Set when the server answered with a corrective 402 — its watermark and
    /// the client's own signed voucher proving it, so the client can
    /// resynchronize instead of retrying a stale cumulative amount forever.
    pub error: Option<String>,
}

#[derive(Debug)]
pub struct BuiltPayment {
    pub headers: Vec<(&'static str, String)>,
    pub ephemeral_notice: Option<ResolvedEphemeral>,
}

/// Resolve the pay account-network slug for an x402 exact challenge.
pub fn challenge_network(challenge: &Challenge, network_override: Option<&str>) -> String {
    if let Some(network) = network_override {
        return network.to_string();
    }
    let requirements = &challenge.requirements;
    if requirements
        .recent_blockhash
        .as_deref()
        .is_some_and(|value| value.starts_with(crate::client::mpp::SURFPOOL_BLOCKHASH_PREFIX))
    {
        return "localnet".to_string();
    }
    normalize_network(
        requirements
            .cluster
            .as_deref()
            .unwrap_or(requirements.network.as_str()),
    )
}

/// Resolve a CAIP-2 network from an x402 scheme to a pay account slug.
pub fn scheme_network(network: &str, network_override: Option<&str>) -> String {
    network_override
        .map(str::to_string)
        .unwrap_or_else(|| normalize_network(network))
}

/// Try to parse an x402 challenge from headers and/or body.
/// Defaults to preferring Solana mainnet when multiple chains are offered.
pub fn parse(headers: &[(String, String)], body: Option<&str>) -> Option<Challenge> {
    // No network pinned: the kit prefers mainnet and otherwise takes the
    // cheapest Solana offer. Pinning one would refuse every devnet or
    // sandbox offer; the network the payment signs on is resolved later
    // from the chosen offer and any `--network` override.
    let requirements = parse_x402_challenge(headers, body)?;
    let extensions =
        parse_payment_required_envelope(headers, body).and_then(|envelope| envelope.extensions);
    Some(Challenge {
        x402_version: detect_x402_version(headers, body),
        requirements,
        extensions,
    })
}

/// Try to parse an x402 `sign-in-with-x` challenge issued by `resource_url`.
/// A challenge naming another origin is ignored.
///
/// Unlike a pure auth gate, this is returned even when the same 402 also
/// advertises payment options in `accepts` — a wallet that already holds
/// credits (or has previously paid) should be able to sign in and spend
/// those instead of paying again. The caller decides preference + fallback
/// (see `classify_402`).
pub fn parse_siwx_auth(
    headers: &[(String, String)],
    body: Option<&str>,
    resource_url: &str,
) -> Option<SiwxAuthChallenge> {
    let envelope = parse_payment_required_envelope(headers, body)?;
    let extension = siwx_extension_from_payment_required(&envelope)
        .ok()
        .flatten()?;
    match SiwxAuthChallenge::for_resource(extension, resource_url) {
        Ok(challenge) => Some(challenge),
        Err(error) => {
            warn!(%error, "Ignoring x402 sign-in challenge for another origin");
            None
        }
    }
}

/// Build signed x402 retry headers.
///
/// The `ephemeral_notice` field is `Some` only when this call generated a fresh
/// ephemeral wallet — the caller renders the "Generated <network> wallet"
/// CLI notice with it.
///
/// Network resolution mirrors `mpp::build_credential`:
/// 1. `network_override` (CLI flag) wins.
/// 2. `requirements.cluster` or `requirements.network`.
/// 3. `mainnet`.
pub fn build_payment(
    challenge: &Challenge,
    store: &dyn AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
    resource_url: Option<&str>,
) -> Result<BuiltPayment> {
    build_payment_with_override(
        challenge,
        store,
        network_override,
        account_override,
        resource_url,
        None,
    )
}

/// Variant of [`build_payment`] that accepts an optional auth-gate override
/// threaded down to the signer.
pub fn build_payment_with_override(
    challenge: &Challenge,
    store: &dyn AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
    resource_url: Option<&str>,
    auth_override: crate::signer::AuthOverride,
) -> Result<BuiltPayment> {
    build_payment_for_attempt(
        challenge,
        store,
        network_override,
        account_override,
        resource_url,
        auth_override,
        None,
    )
}

/// [`build_payment_with_override`] for one logical request: while `attempt`
/// is unresolved, every build for the same offer carries the same
/// `payment-identifier`, so the server can deduplicate a retried payment.
pub fn build_payment_for_attempt(
    challenge: &Challenge,
    store: &dyn AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
    resource_url: Option<&str>,
    auth_override: crate::signer::AuthOverride,
    attempt: Option<&crate::client::attempt::PaymentAttempt>,
) -> Result<BuiltPayment> {
    let requirements = &challenge.requirements;
    let cluster_raw = normalize_network(
        requirements
            .cluster
            .as_deref()
            .unwrap_or(requirements.network.as_str()),
    );

    // Surfpool embeds a base58 sentinel prefix in every blockhash it
    // issues (`SURFNETxSAFEHASH…`). When the server's challenge carries
    // such a blockhash, the server is on a Surfpool / surfnet fork even
    // if the wire CAIP-2 says devnet — the x402 spec has no localnet
    // sentinel of its own, so the blockhash itself self-identifies the
    // ledger. Mirrors the MPP client's auto-sandbox detection in
    // `mpp.rs::resolve_rpc_url` / `should_auto_fund_surfpool`.
    let embedded_blockhash = requirements.recent_blockhash.as_deref();
    let surfpool_detected = embedded_blockhash
        .is_some_and(|h| h.starts_with(crate::client::mpp::SURFPOOL_BLOCKHASH_PREFIX));
    let cluster = if surfpool_detected {
        "localnet".to_string()
    } else {
        cluster_raw
    };

    crate::client::mpp::check_client_network_intent(
        network_override,
        &cluster,
        embedded_blockhash,
    )?;

    let should_auto_fund_surfpool =
        should_auto_fund_surfpool_for_x402(network_override, embedded_blockhash);
    let network = network_override.map(str::to_string).unwrap_or(cluster);

    let rpc_url = crate::config::payment_rpc_url().unwrap_or_else(|| {
        if surfpool_detected {
            // `default_rpc_url("localnet")` is `http://localhost:8899`
            // (the in-process test-validator default). For an
            // auto-detected Surfpool server, route to the hosted
            // sandbox at `https://402.surfnet.dev:8899` instead so
            // signing + funding land on the same ledger the server
            // settles against.
            crate::config::SANDBOX_RPC_URL.to_string()
        } else {
            default_rpc_url(&network).to_string()
        }
    });
    let rpc = pay_types::solana_rpc::confirmed_client(rpc_url.clone());

    // Value the payment at the decimals it is signed at, before approval.
    let amount = crate::client::prompt::payment_display_amount(
        &requirements.amount,
        &requirements.currency,
        exact_payment_decimals(&rpc, requirements)?,
    )?;
    let prompt_context = crate::client::prompt::payment_prompt_context(
        requirements.description.as_deref(),
        &[Some(requirements.resource.as_str()), resource_url],
    );
    let intent = crate::keystore::AuthIntent::authorize_payment_details(
        &amount,
        &prompt_context.reason,
        &prompt_context.operator,
    )
    .with_payment_destinations(&requirements.recipient, &[]);
    let (signer, ephemeral_notice) =
        crate::signer::load_signer_for_network_payment_with_intent_and_override(
            &network,
            store,
            account_override,
            &amount.to_string(),
            &intent,
            auth_override,
        )?;

    debug!(
        amount = %requirements.amount,
        currency = %requirements.currency,
        cluster = %network,
        recipient = %requirements.recipient,
        signer = %signer.pubkey(),
        "Building x402 payment"
    );
    tracing::debug!(?requirements, "Full x402 requirements");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::X402(format!("Failed to create runtime: {e}")))?;

    if should_auto_fund_surfpool {
        let pubkey = signer.pubkey().to_string();
        let fund_url = rpc_url.clone();
        if let Err(e) = rt.block_on(crate::client::sandbox::fund_via_surfpool(
            &fund_url, &pubkey,
        )) {
            warn!(error = %e, "Could not auto-fund ephemeral via Surfpool — broadcast may fail if wallet is empty");
        }
    }

    let (payment_header_name, payment_header_value) = match challenge.x402_version {
        X402_VERSION_V1 => {
            let header = rt
                .block_on(build_payment_header_v1(
                    &signer,
                    &rpc,
                    requirements,
                    signer.max_tx_version(),
                ))
                .map_err(|e| Error::X402(format!("Failed to build x402 payment: {e}")))?;
            (X402_V1_PAYMENT_HEADER, header)
        }
        _ => {
            let payer = signer.pubkey();
            let payment_identifier = || match attempt {
                Some(attempt) => crate::client::attempt::PaymentCacheKey::new(
                    attempt,
                    &payer,
                    &network,
                    "x402-payment-identifier",
                    &[&payment_identifier_terms(
                        requirements,
                        challenge.extensions.as_ref(),
                    )?],
                )
                .reuse_or_insert(
                    std::time::Duration::from_secs(
                        requirements.max_age.unwrap_or(300).clamp(1, 3_600),
                    ),
                    || Ok(generate_payment_identifier_id()),
                ),
                None => Ok(generate_payment_identifier_id()),
            };
            let extensions =
                build_outbound_extensions(challenge.extensions.as_ref(), payment_identifier)?;
            let header = rt
                .block_on(build_payment_header_v2(
                    &signer,
                    &rpc,
                    requirements,
                    extensions,
                    signer.max_tx_version(),
                ))
                .map_err(|e| Error::X402(format!("Failed to build x402 payment: {e}")))?;
            (X402_V2_PAYMENT_HEADER, header)
        }
    };

    // A payment approval never also signs a sign-in proof: that takes its
    // own approval through `build_siwx_auth_header`.
    Ok(BuiltPayment {
        headers: vec![(payment_header_name, payment_header_value)],
        ephemeral_notice,
    })
}

/// Decimals of an exact payment's asset: the challenge's, else the mint's
/// on-chain decimals. Native SOL and known stablecoins need no lookup.
fn exact_payment_decimals(
    rpc: &RpcClient,
    requirements: &PaymentRequirements,
) -> Result<Option<crate::client::prompt::Decimals>> {
    let decimals = if requirements.decimals.is_some()
        || requirements.currency.eq_ignore_ascii_case("SOL")
        || pay_types::Stablecoin::from_mint(&requirements.currency).is_some()
        || pay_types::Stablecoin::parse_symbol(&requirements.currency).is_some()
    {
        requirements.decimals
    } else {
        pay_kit::x402::client::exact::payment_decimals(rpc, requirements)
            .map(Some)
            .map_err(|e| Error::X402(format!("Failed to resolve x402 asset decimals: {e}")))?
    };
    decimals
        .map(|decimals| crate::client::prompt::Decimals::new(u64::from(decimals)))
        .transpose()
}

/// The shared preamble every x402 payment-channel scheme needs before it can
/// sign anything: resolve the cluster, load the wallet, and open an RPC client.
///
/// `upto` and `batch-settlement` differ only in what they build *after* this —
/// a one-request channel open versus a cumulative voucher — so the wallet
/// resolution, Surfpool detection, network-intent check and auto-funding are
/// factored here rather than kept in step either side could drift out of.
struct ChannelPaymentSetup {
    signer: std::sync::Arc<crate::signer::ResolvedSigner>,
    ephemeral_notice: Option<ResolvedEphemeral>,
    rpc: RpcClient,
    rt: tokio::runtime::Runtime,
}

/// The offer terms a channel payment is prepared against, as advertised on the
/// 402. Both schemes carry these under different requirement types.
struct ChannelOffer<'a> {
    /// CAIP-2 network identifier.
    network: &'a str,
    /// Price in atomic units.
    amount: &'a str,
    /// Mint address.
    asset: &'a str,
    /// Whether the approval funds channel escrow rather than one request.
    channel_escrow: bool,
    /// The challenge's blockhash build hint. Beyond saving an RPC round trip it
    /// is how a Surfpool sandbox is recognized, which pins the cluster to
    /// localnet and enables auto-funding.
    recent_blockhash: Option<&'a str>,
}

struct ChannelRoute {
    network: String,
    rpc_url: String,
    should_auto_fund_surfpool: bool,
}

fn resolve_channel_route(
    offer: &ChannelOffer<'_>,
    network_override: Option<&str>,
) -> Result<ChannelRoute> {
    let cluster_raw = pay_kit::x402::exact::cluster_for_caip2_network(offer.network)
        .map(normalize_network)
        .unwrap_or_else(|| normalize_network(offer.network));
    let surfpool_detected = offer
        .recent_blockhash
        .is_some_and(|h| h.starts_with(crate::client::mpp::SURFPOOL_BLOCKHASH_PREFIX));
    let cluster = if surfpool_detected {
        "localnet".to_string()
    } else {
        cluster_raw
    };
    crate::client::mpp::check_client_network_intent(
        network_override,
        &cluster,
        offer.recent_blockhash,
    )?;

    let network = network_override.map(str::to_string).unwrap_or(cluster);
    let rpc_url = crate::config::payment_rpc_url().unwrap_or_else(|| {
        if surfpool_detected {
            crate::config::SANDBOX_RPC_URL.to_string()
        } else {
            default_rpc_url(&network).to_string()
        }
    });
    Ok(ChannelRoute {
        should_auto_fund_surfpool: should_auto_fund_surfpool_for_x402(
            network_override,
            offer.recent_blockhash,
        ),
        network,
        rpc_url,
    })
}

fn configured_channel_payer(
    store: &dyn AccountsStore,
    network: &str,
    account_override: Option<&str>,
) -> Result<Option<solana_pubkey::Pubkey>> {
    use std::str::FromStr;

    let accounts = store.load()?;
    let account = match account_override {
        Some(name) => accounts.named_account_for_network(network, name),
        None => accounts
            .account_for_network(network)
            .map(|(_, account)| account),
    };
    let Some(pubkey) = account.and_then(|account| account.pubkey.as_deref()) else {
        return Ok(None);
    };
    solana_pubkey::Pubkey::from_str(pubkey)
        .map(Some)
        .map_err(|e| Error::X402(format!("configured account has an invalid public key: {e}")))
}

/// Prepare a channel payment against `offer`.
fn prepare_channel_payment(
    offer: ChannelOffer<'_>,
    store: &dyn AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
    resource_url: Option<&str>,
    auth_override: crate::signer::AuthOverride,
    cached_signer: Option<std::sync::Arc<crate::signer::ResolvedSigner>>,
) -> Result<ChannelPaymentSetup> {
    // Channel requirements carry only the CAIP-2 `network` (no `cluster`), so
    // map it to one. Normalize to a pay slug ("mainnet-beta" -> "mainnet"):
    // `cluster_for_caip2_network` returns the SDK cluster name, and the bare
    // `to_string` arm used to win, so `check_client_network_intent` rejected
    // `--mainnet` and `account_for_network` missed wallets keyed under
    // "mainnet". A Surfpool blockhash overrides the mapping to localnet.
    let route = resolve_channel_route(&offer, network_override)?;

    let (signer, ephemeral_notice) = match cached_signer {
        Some(signer) => (signer, None),
        None => load_channel_signer(
            &offer,
            &route,
            store,
            account_override,
            resource_url,
            auth_override,
        )?,
    };

    let rpc = pay_types::solana_rpc::confirmed_client(route.rpc_url.clone());

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::X402(format!("Failed to create runtime: {e}")))?;

    if route.should_auto_fund_surfpool {
        let pubkey = signer.pubkey().to_string();
        if let Err(e) = rt.block_on(crate::client::sandbox::fund_via_surfpool(
            &route.rpc_url,
            &pubkey,
        )) {
            warn!(error = %e, "Could not auto-fund ephemeral via Surfpool — channel open may fail if wallet is empty");
        }
    }

    Ok(ChannelPaymentSetup {
        signer,
        ephemeral_notice,
        rpc,
        rt,
    })
}

/// Load the wallet for `route`, asking for approval of `offer.amount`: the
/// escrow framing when `offer.channel_escrow`, a plain payment otherwise.
fn load_channel_signer(
    offer: &ChannelOffer<'_>,
    route: &ChannelRoute,
    store: &dyn AccountsStore,
    account_override: Option<&str>,
    resource_url: Option<&str>,
    auth_override: crate::signer::AuthOverride,
) -> Result<(
    std::sync::Arc<crate::signer::ResolvedSigner>,
    Option<ResolvedEphemeral>,
)> {
    // The escrow framing is carried by the intent kind, not the amount.
    let display_amount =
        crate::client::prompt::payment_display_amount(offer.amount, offer.asset, None)?;
    let prompt_context = crate::client::prompt::payment_prompt_context(None, &[resource_url]);
    let intent = if offer.channel_escrow {
        crate::keystore::AuthIntent::authorize_channel_escrow(
            &display_amount,
            &prompt_context.reason,
            &prompt_context.operator,
        )
    } else {
        crate::keystore::AuthIntent::authorize_payment_details(
            &display_amount,
            &prompt_context.reason,
            &prompt_context.operator,
        )
    };
    let (signer, notice) = crate::signer::load_signer_for_network_payment_with_intent_and_override(
        &route.network,
        store,
        account_override,
        &display_amount.to_string(),
        &intent,
        auth_override,
    )?;
    Ok((std::sync::Arc::new(signer), notice))
}

/// A wallet approved to escrow a metered stream's whole budget.
pub struct StreamEscrowApproval {
    /// The approved signer; it signs the channel open and every voucher.
    pub signer: std::sync::Arc<crate::signer::ResolvedSigner>,
    /// Set when a throwaway wallet was generated for this network.
    pub ephemeral_notice: Option<ResolvedEphemeral>,
    /// RPC for the channel's chain reads (terms, blockhash, slot).
    pub rpc_url: String,
    /// Whether the route is a Surfpool sandbox whose wallet pay may fund.
    pub auto_fund_surfpool: bool,
}

/// Approve escrowing `budget_base_units` of a `batch-settlement` stream offer:
/// the same route resolution, network-intent check and wallet approval as
/// [`build_batch_payment`], asked once for the stream's whole budget rather
/// than once per chunk.
pub fn approve_stream_escrow(
    requirements: &pay_kit::x402::batch_settlement::BatchRequirements,
    budget_base_units: u64,
    store: &dyn AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
    resource_url: Option<&str>,
) -> Result<StreamEscrowApproval> {
    assert!(budget_base_units > 0, "a stream budget is positive");
    let budget = budget_base_units.to_string();
    let offer = ChannelOffer {
        network: &requirements.network,
        amount: &budget,
        asset: &requirements.asset,
        channel_escrow: true,
        recent_blockhash: requirements.extra.recent_blockhash.as_deref(),
    };
    let route = resolve_channel_route(&offer, network_override)?;
    let (signer, ephemeral_notice) =
        load_channel_signer(&offer, &route, store, account_override, resource_url, None)?;
    // Vouchers are raw message signatures by the payer key.
    signer.require_raw_message_signing("a metered stream voucher")?;
    Ok(StreamEscrowApproval {
        signer,
        ephemeral_notice,
        rpc_url: route.rpc_url,
        auto_fund_surfpool: route.should_auto_fund_surfpool,
    })
}

/// Try to parse an x402 `upto` challenge from headers and/or body — the first
/// advertised `upto` currency, used to build the channel open.
pub fn parse_upto(headers: &[(String, String)], body: Option<&str>) -> Option<UptoChallenge> {
    pay_kit::x402::client::upto::parse_upto_challenge(headers, body)
        .map(|requirements| UptoChallenge { requirements })
}

/// Every advertised x402 `upto` requirement, so the balance- and cost-aware
/// selector can choose among the offered currencies (not just the first).
pub fn parse_upto_accepts(
    headers: &[(String, String)],
    body: Option<&str>,
) -> Vec<pay_kit::x402::upto::UptoRequirements> {
    pay_kit::x402::client::upto::parse_upto_accepts(headers, body)
}

/// Build a signed x402 `upto` payment: a payment-channel `open` authorization
/// whose deposit is the authorized ceiling. The client signs only the open;
/// the fee payer co-signs and broadcasts it, and the receiver authorizer signs
/// settlement for the actual metered amount. Mirrors [`build_payment`] — same
/// signer resolution, surfpool detection, network check and auto-fund — but
/// uses the server-provided `extra.recentBlockhash` + `extra.recentSlot`, so no
/// RPC round-trip is needed.
pub fn build_upto_payment(
    challenge: &UptoChallenge,
    store: &dyn AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
    resource_url: Option<&str>,
) -> Result<BuiltPayment> {
    build_upto_payment_with_override(
        challenge,
        store,
        network_override,
        account_override,
        resource_url,
        None,
    )
}

/// Variant of [`build_upto_payment`] that accepts an optional auth-gate
/// override threaded down to the signer.
pub fn build_upto_payment_with_override(
    challenge: &UptoChallenge,
    store: &dyn AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
    resource_url: Option<&str>,
    auth_override: crate::signer::AuthOverride,
) -> Result<BuiltPayment> {
    let requirements = &challenge.requirements;
    let setup = prepare_channel_payment(
        ChannelOffer {
            network: &requirements.network,
            amount: &requirements.amount,
            asset: &requirements.asset,
            channel_escrow: false,
            recent_blockhash: requirements.extra.recent_blockhash.as_deref(),
        },
        store,
        network_override,
        account_override,
        resource_url,
        auth_override,
        None,
    )?;
    let ChannelPaymentSetup {
        signer,
        ephemeral_notice,
        rpc,
        rt,
    } = setup;

    // Authorization window + a unique nonce.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let expires_at = now + requirements.max_timeout_seconds as i64;
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos().to_string())
        .unwrap_or_else(|_| "0".to_string());

    let header = rt
        .block_on(pay_kit::x402::client::upto::build_upto_header(
            signer.as_ref(),
            &rpc,
            requirements,
            expires_at,
            nonce,
            signer.max_tx_version(),
        ))
        .map_err(|e| Error::X402(format!("Failed to build x402 upto payment: {e}")))?;

    Ok(BuiltPayment {
        headers: vec![(X402_V2_PAYMENT_HEADER, header)],
        ephemeral_notice,
    })
}

/// The offer terms an x402 `payment-identifier` is reused for: every field
/// of the requirements and the advertised extensions except the ones a fresh
/// 402 for the same offer legitimately changes (the blockhash and slot the
/// transaction is built against, the raw wire echo that carries them, and
/// the per-challenge fields of a `sign-in-with-x` offer: its nonce and the
/// times and request id stamped on each challenge).
///
/// A memo, order reference, fee payer or any other field the server adds
/// changes what is being paid for, so it gets its own identifier rather than
/// replaying another order's.
fn payment_identifier_terms(
    requirements: &PaymentRequirements,
    extensions: Option<&serde_json::Value>,
) -> Result<String> {
    const VOLATILE: [&str; 5] = [
        "recentBlockhash",
        "recent_blockhash",
        "lastValidBlockHeight",
        "recentSlot",
        "accepted",
    ];
    let strip = |value: &mut serde_json::Value| {
        if let Some(object) = value.as_object_mut() {
            for key in VOLATILE {
                object.remove(key);
            }
        }
    };
    let mut terms = serde_json::to_value(requirements)?;
    strip(&mut terms);
    if let Some(extra) = terms.get_mut("extra") {
        strip(extra);
    }
    let mut extensions = extensions.cloned();
    if let Some(siwx) = extensions
        .as_mut()
        .and_then(|extensions| extensions.get_mut(pay_kit::x402::SIGN_IN_WITH_X))
    {
        const PER_CHALLENGE: [&str; 5] = [
            "nonce",
            "issuedAt",
            "expirationTime",
            "notBefore",
            "requestId",
        ];
        let strip_challenge = |fields: &mut serde_json::Value| {
            if let Some(fields) = fields.as_object_mut() {
                for key in PER_CHALLENGE {
                    fields.remove(key);
                }
            }
        };
        strip_challenge(siwx);
        if let Some(info) = siwx.get_mut("info") {
            strip_challenge(info);
        }
    }
    Ok(serde_json::json!({ "requirements": terms, "extensions": extensions }).to_string())
}

const UPTO_HEADER_KIND: &str = "x402-upto-header";

/// The terms that identify an upto offer across challenges: blockhash and
/// slot hints change on every challenge, the offer does not.
fn upto_offer_terms(requirements: &pay_kit::x402::upto::UptoRequirements) -> Result<[String; 6]> {
    let mut extra = serde_json::to_value(&requirements.extra)?;
    if let Some(extra) = extra.as_object_mut() {
        for hint in ["recentBlockhash", "lastValidBlockHeight", "recentSlot"] {
            extra.remove(hint);
        }
    }
    Ok([
        requirements.network.clone(),
        requirements.amount.clone(),
        requirements.asset.clone(),
        requirements.pay_to.clone(),
        requirements.max_timeout_seconds.to_string(),
        extra.to_string(),
    ])
}

/// [`build_upto_payment_with_override`] for one logical request. While
/// `attempt` is unresolved, a retry for the same offer resends the exact
/// header already signed — same nonce, same channel — instead of opening
/// another channel whose settlement could charge the payer again.
#[allow(clippy::too_many_arguments)]
pub fn build_upto_payment_for_attempt(
    challenge: &UptoChallenge,
    store: &dyn AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
    resource_url: Option<&str>,
    auth_override: crate::signer::AuthOverride,
    attempt: &crate::client::attempt::PaymentAttempt,
) -> Result<BuiltPayment> {
    let requirements = &challenge.requirements;
    let route = resolve_channel_route(
        &ChannelOffer {
            network: &requirements.network,
            amount: &requirements.amount,
            asset: &requirements.asset,
            channel_escrow: false,
            recent_blockhash: requirements.extra.recent_blockhash.as_deref(),
        },
        network_override,
    )?;
    // Signed material is reusable only by the wallet that signed it; with no
    // payer known up front, sign afresh.
    let Some(payer) = configured_channel_payer(store, &route.network, account_override)? else {
        return build_upto_payment_with_override(
            challenge,
            store,
            network_override,
            account_override,
            resource_url,
            auth_override,
        );
    };
    let terms = upto_offer_terms(requirements)?;
    let key = crate::client::attempt::PaymentCacheKey::new(
        attempt,
        &payer,
        &route.network,
        UPTO_HEADER_KIND,
        &terms.each_ref().map(String::as_str),
    );
    let mut ephemeral_notice = None;
    let header = key.reuse_or_insert(
        std::time::Duration::from_secs(requirements.max_timeout_seconds.clamp(1, 3_600)),
        || {
            let mut built = build_upto_payment_with_override(
                challenge,
                store,
                network_override,
                account_override,
                resource_url,
                auth_override,
            )?;
            ephemeral_notice = built.ephemeral_notice.take();
            built
                .headers
                .pop()
                .map(|(_, value)| value)
                .ok_or_else(|| Error::X402("x402 upto payment built no header".to_string()))
        },
    )?;
    Ok(BuiltPayment {
        headers: vec![(X402_V2_PAYMENT_HEADER, header)],
        ephemeral_notice,
    })
}

/// Try to parse an x402 `batch-settlement` challenge from headers and/or body.
///
/// Checked before `exact`: a `batch-settlement`-only 402 also parses leniently
/// as `exact`, and paying it with an exact transfer would be rejected by a
/// server that never advertised that scheme.
pub fn parse_batch(headers: &[(String, String)], body: Option<&str>) -> Option<BatchChallenge> {
    // pay-kit's typed batch envelope cannot deserialize a heterogeneous
    // `accepts` array: an earlier exact offer lacks batch-only fields and
    // makes the whole envelope fail before it can filter by scheme. Narrow the
    // wire envelope first so server offer order cannot defeat our explicit
    // batch-before-exact preference.
    let filtered_headers = filter_payment_required_scheme(headers, "batch-settlement");
    let filtered_body = body.and_then(|body| filter_envelope_scheme(body, "batch-settlement"));
    let policy = blockrun_server_signed_policy();
    pay_kit::x402::client::batch_settlement::parse_challenge_with_policy(
        &filtered_headers,
        filtered_body.as_deref(),
        Some(&policy),
    )
    .map(|(requirements, error)| BatchChallenge {
        requirements,
        error,
    })
}

const BLOCKRUN_BATCH_OPERATOR: &str = "5YKPQUFjw5WQqhSUkEGKNNfYYVqnRRNbpYyL71qQ1vm3";
const BLOCKRUN_BATCH_MAX_DEPOSIT: u64 = 1_000_000;

fn blockrun_server_signed_policy()
-> pay_kit::x402::client::batch_settlement::ServerSignedChannelsPolicy {
    use std::str::FromStr;

    let operator = solana_pubkey::Pubkey::from_str(BLOCKRUN_BATCH_OPERATOR)
        .expect("BlockRun batch operator is a valid Solana address");
    pay_kit::x402::client::batch_settlement::ServerSignedChannelsPolicy::new()
        .allow_operator(operator, BLOCKRUN_BATCH_MAX_DEPOSIT)
        .expect("BlockRun batch escrow cap is positive")
}

fn filter_payment_required_scheme(
    headers: &[(String, String)],
    scheme: &str,
) -> Vec<(String, String)> {
    use base64::Engine;
    headers
        .iter()
        .map(|(name, value)| {
            if !name.eq_ignore_ascii_case(PAYMENT_REQUIRED_HEADER) {
                return (name.clone(), value.clone());
            }
            let filtered = base64::engine::general_purpose::STANDARD
                .decode(value)
                .ok()
                .and_then(|decoded| String::from_utf8(decoded).ok())
                .and_then(|json| filter_envelope_scheme(&json, scheme))
                .map(|json| base64::engine::general_purpose::STANDARD.encode(json.as_bytes()))
                .unwrap_or_else(|| value.clone());
            (name.clone(), filtered)
        })
        .collect()
}

fn filter_envelope_scheme(envelope: &str, scheme: &str) -> Option<String> {
    let mut value: serde_json::Value = serde_json::from_str(envelope).ok()?;
    let accepts = value.get_mut("accepts")?.as_array_mut()?;
    accepts.retain(|offer| offer.get("scheme").and_then(serde_json::Value::as_str) == Some(scheme));
    (!accepts.is_empty()).then(|| value.to_string())
}

/// A `batch-settlement` payment plus the credential it authorizes.
///
/// The voucher is returned so the caller can confirm it against the server's
/// `PAYMENT-RESPONSE` before advancing the local watermark — see
/// [`crate::client::batch::BatchChannelCache::apply_settlement`].
#[derive(Debug)]
pub struct BuiltBatchPayment {
    pub payment: BuiltPayment,
    pub submission: crate::client::batch::Submission,
}

/// Recover the newest compatible on-chain channel into a host's cache.
///
/// Long-lived hosts call this before choosing between a steady-state
/// authorization and an escrow top-up. Discovery uses only the configured
/// public key, so it never unlocks the wallet or asks for payment approval.
pub fn recover_batch_channel(
    challenge: &BatchChallenge,
    store: &dyn AccountsStore,
    cache: &crate::client::batch::BatchChannelCache,
    network_override: Option<&str>,
    account_override: Option<&str>,
) -> Result<()> {
    use pay_kit::x402::client::batch_settlement as batch_client;

    let requirements = &challenge.requirements;
    let offer = ChannelOffer {
        network: &requirements.network,
        amount: &requirements.amount,
        asset: &requirements.asset,
        channel_escrow: false,
        recent_blockhash: requirements.extra.recent_blockhash.as_deref(),
    };
    let route = resolve_channel_route(&offer, network_override)?;
    let selected = configured_channel_payer(store, &route.network, account_override)?;
    let existing = cache.get(requirements)?;
    let Some(payer) = selected.or_else(|| {
        existing
            .as_ref()
            .and_then(|channel| channel.config().payer.parse().ok())
    }) else {
        return Ok(());
    };
    if cache.get_for_payer(requirements, &payer)?.is_some()
        && !cache.has_pending_funding(requirements)?
    {
        return Ok(());
    }
    let rpc = pay_types::solana_rpc::confirmed_client(route.rpc_url);
    let policy = blockrun_server_signed_policy();
    let terms = batch_client::resolve_terms_with_policy(&rpc, requirements, None, Some(&policy))
        .map_err(|e| Error::X402(format!("batch-settlement terms rejected: {e}")))?;
    if let Some(channel) = batch_client::discover_channel(&rpc, &payer, requirements, &terms)
        .map_err(|e| Error::X402(format!("Failed to discover batch channel: {e}")))?
    {
        cache.insert_recovered(requirements, channel)?;
    }
    if cache.has_pending_funding(requirements)? {
        return Err(crate::client::batch::pending_funding_error());
    }
    Ok(())
}

/// Build a signed x402 `batch-settlement` payment.
///
/// Reuses the channel `cache` already holds for this offer, signing a voucher
/// for `previous cumulative + price`. When there is no channel yet — or the
/// next voucher would exceed the escrowed deposit — this instead builds a
/// `deposit`: a client-signed `open` (or `top_up`) that the server's fee payer
/// co-signs and broadcasts.
///
/// `deposit_amount` sizes a new channel's escrow. It defaults to exactly one
/// request, so a one-shot caller escrows only what it spends; a long-lived host
/// should pass a larger multiple to amortize the open across many requests.
#[allow(clippy::too_many_arguments)]
pub fn build_batch_payment(
    challenge: &BatchChallenge,
    store: &dyn AccountsStore,
    cache: &crate::client::batch::BatchChannelCache,
    deposit_amount: Option<u64>,
    network_override: Option<&str>,
    account_override: Option<&str>,
    resource_url: Option<&str>,
    auth_override: crate::signer::AuthOverride,
) -> Result<BuiltBatchPayment> {
    build_batch_payment_checked(
        challenge,
        store,
        cache,
        deposit_amount,
        network_override,
        account_override,
        resource_url,
        auth_override,
        &|_| Ok(()),
    )
}

/// [`build_batch_payment`], calling `authorize_escrow` with the exact amount
/// an `open` or `top_up` would move into escrow before any approval or signing.
#[allow(clippy::too_many_arguments)]
pub fn build_batch_payment_checked(
    challenge: &BatchChallenge,
    store: &dyn AccountsStore,
    cache: &crate::client::batch::BatchChannelCache,
    deposit_amount: Option<u64>,
    network_override: Option<&str>,
    account_override: Option<&str>,
    resource_url: Option<&str>,
    auth_override: crate::signer::AuthOverride,
    authorize_escrow: &dyn Fn(u64) -> Result<()>,
) -> Result<BuiltBatchPayment> {
    use pay_kit::x402::client::batch_settlement as batch_client;

    // Resolve ambiguous funding before wallet approval or building another
    // transaction. Discovery is public-key-only and also repairs lost receipts.
    recover_batch_channel(challenge, store, cache, network_override, account_override)?;
    let requirements = &challenge.requirements;
    let price = requirements
        .amount()
        .map_err(|e| Error::X402(format!("invalid batch-settlement amount: {e}")))?;
    let offer = ChannelOffer {
        network: &requirements.network,
        amount: &requirements.amount,
        asset: &requirements.asset,
        channel_escrow: false,
        recent_blockhash: requirements.extra.recent_blockhash.as_deref(),
    };
    let route = resolve_channel_route(&offer, network_override)?;
    let selected_payer = configured_channel_payer(store, &route.network, account_override)?;
    let mut existing = match selected_payer.as_ref() {
        Some(payer) => cache.get_for_payer(requirements, payer)?,
        None => cache.get(requirements)?,
    };
    let minimum_deposit = requirements
        .extra
        .min_deposit
        .as_deref()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value >= price);

    let escrow_amount = match existing.as_ref() {
        Some(channel) if channel.can_cover(price) => None,
        Some(_) | None => Some(
            deposit_amount
                .or(minimum_deposit)
                .unwrap_or(price)
                .max(price),
        ),
    };
    if let Some(escrow) = escrow_amount {
        authorize_escrow(escrow)?;
    }
    // Opening and topping up move additional funds into escrow, so both must
    // go through wallet approval. A voucher/authorization only spends capacity
    // covered by the already-approved deposit and can reuse its resident
    // signer for the lifetime of this host process, but only for an origin
    // that already passed approval: another origin needs its own.
    let cached_signer = if escrow_amount.is_none() {
        cache.signer(requirements, resource_url)?
    } else {
        None
    };
    let authorization_amount = escrow_amount.unwrap_or(price).to_string();
    let ChannelPaymentSetup {
        signer,
        ephemeral_notice,
        rpc,
        rt,
    } = prepare_channel_payment(
        ChannelOffer {
            network: &requirements.network,
            amount: &authorization_amount,
            asset: &requirements.asset,
            channel_escrow: escrow_amount.is_some(),
            recent_blockhash: requirements.extra.recent_blockhash.as_deref(),
        },
        store,
        network_override,
        account_override,
        resource_url,
        auth_override,
        cached_signer,
    )?;
    // Vouchers are raw message signatures by the payer key; a hardware wallet
    // cannot produce them. Charges and client-signed sessions still work.
    signer.require_raw_message_signing("a batch-settlement voucher")?;

    // The advertised token program is checked against the mint's real owner:
    // every associated token address in the `open` derives from it, so trusting
    // a wrong value would escrow into accounts the program never touches.
    let policy = blockrun_server_signed_policy();
    let terms = batch_client::resolve_terms_with_policy(&rpc, requirements, None, Some(&policy))
        .map_err(|e| Error::X402(format!("batch-settlement terms rejected: {e}")))?;

    // Lazy local/dev accounts have no configured public key before signer
    // resolution. They get one final discovery attempt here.
    if existing.is_none() {
        existing = batch_client::discover_channel(&rpc, &signer.pubkey(), requirements, &terms)
            .map_err(|e| Error::X402(format!("Failed to discover batch channel: {e}")))?;
        if let Some(channel) = &existing {
            cache.insert_recovered(requirements, channel.clone())?;
        }
    }

    let (channel, payload, submission) = match existing {
        Some(channel) if channel.can_cover(price) => {
            let payload = if terms.operator.is_some() {
                rt.block_on(channel.authorization_payload(
                    signer.as_ref(),
                    price,
                    batch_authorization_expiry(terms.authorization_ttl_seconds)?,
                ))
                .map_err(|e| Error::X402(format!("Failed to sign batch authorization: {e}")))?
            } else {
                rt.block_on(channel.voucher_payload(signer.as_ref(), price))
                    .map_err(|e| Error::X402(format!("Failed to sign batch voucher: {e}")))?
            };
            let submission = crate::client::batch::Submission::from_payload(&payload)?;
            (channel, payload, submission)
        }
        Some(channel) => {
            // The next voucher would exceed the escrow: top up in the same
            // request that authorizes it.
            let blockhash =
                resolve_blockhash(&rpc, requirements.extra.recent_blockhash.as_deref())?;
            let top_up = escrow_amount.expect("top-up requires escrow authorization");
            let confirmed_deposit = channel
                .deposit()
                .checked_add(top_up)
                .ok_or_else(|| Error::X402("batch-settlement deposit overflow".to_string()))?;
            let payload = rt
                .block_on(batch_client::build_top_up(
                    signer.as_ref(),
                    &channel,
                    &terms,
                    top_up,
                    blockhash,
                ))
                .map_err(|e| Error::X402(format!("Failed to build batch top-up: {e}")))?;
            let submission = crate::client::batch::Submission::from_payload(&payload)?
                .with_confirmed_deposit(confirmed_deposit);
            (channel, payload, submission)
        }
        None => {
            let blockhash =
                resolve_blockhash(&rpc, requirements.extra.recent_blockhash.as_deref())?;
            let open_slot = match requirements.extra.recent_slot {
                Some(slot) => slot,
                None => rpc
                    .get_slot()
                    .map_err(|e| Error::X402(format!("Failed to fetch slot: {e}")))?,
            };
            let deposit = escrow_amount.expect("open requires escrow authorization");
            let (channel, payload) = rt
                .block_on(batch_client::build_deposit(
                    signer.as_ref(),
                    requirements,
                    &terms,
                    deposit,
                    blockhash,
                    open_slot,
                ))
                .map_err(|e| Error::X402(format!("Failed to build batch deposit: {e}")))?;
            let submission = crate::client::batch::Submission::from_payload(&payload)?
                .with_confirmed_deposit(deposit);
            (channel, payload, submission)
        }
    };

    cache.insert(requirements, channel)?;
    cache.insert_signer(requirements, resource_url, signer.clone())?;
    let header = batch_client::encode_payment_header(requirements, payload)
        .map_err(|e| Error::X402(format!("Failed to encode batch payment: {e}")))?;
    cache.register_submission(requirements, &submission)?;
    Ok(BuiltBatchPayment {
        payment: BuiltPayment {
            headers: vec![(X402_V2_PAYMENT_HEADER, header)],
            ephemeral_notice,
        },
        submission,
    })
}

fn batch_authorization_expiry(ttl_seconds: u64) -> Result<i64> {
    use std::time::{SystemTime, UNIX_EPOCH};

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| Error::X402(format!("system clock is before Unix epoch: {e}")))?
        .as_secs();
    i64::try_from(now.saturating_add(ttl_seconds.max(1)))
        .map_err(|_| Error::X402("batch authorization expiry exceeds i64".to_string()))
}

/// Use the challenge's blockhash hint when it is present, else fetch one.
///
/// The hint is a construction convenience, not channel configuration — a client
/// may always obtain a fresher value itself.
fn resolve_blockhash(rpc: &RpcClient, hint: Option<&str>) -> Result<solana_hash::Hash> {
    if let Some(hint) = hint
        && let Ok(hash) = hint.parse()
    {
        return Ok(hash);
    }
    rpc.get_latest_blockhash()
        .map_err(|e| Error::X402(format!("Failed to fetch blockhash: {e}")))
}

/// Build a signed x402 SIWX-only retry header.
pub fn build_siwx_auth_header(
    challenge: &SiwxAuthChallenge,
    store: &dyn AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
    resource_url: Option<&str>,
) -> Result<BuiltPayment> {
    build_siwx_auth_header_with_override(
        challenge,
        store,
        network_override,
        account_override,
        resource_url,
        None,
    )
}

/// Variant of [`build_siwx_auth_header`] that accepts an optional auth-gate
/// override threaded down to the signer.
pub fn build_siwx_auth_header_with_override(
    challenge: &SiwxAuthChallenge,
    store: &dyn AccountsStore,
    network_override: Option<&str>,
    account_override: Option<&str>,
    resource_url: Option<&str>,
    auth_override: crate::signer::AuthOverride,
) -> Result<BuiltPayment> {
    let (chain, network) = sign_in_chain(challenge, network_override)?;
    let desc = crate::client::prompt::payment_description(None, &[resource_url]);
    let intent = crate::keystore::AuthIntent::sign_in(format!(
        "sign in to {} ({}) with your wallet for {desc}",
        challenge.extension.domain, challenge.extension.uri
    ));
    let (signer, ephemeral_notice) =
        crate::signer::load_signer_for_network_with_intent_and_override(
            &network,
            store,
            account_override,
            &intent,
            auth_override,
        )?;
    // Sign-in is a raw message signature over the SIWX payload.
    signer.require_raw_message_signing("an x402 sign-in challenge")?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| Error::X402(format!("Failed to create runtime: {e}")))?;
    let header = rt
        .block_on(create_siwx_header(&challenge.extension, &chain, &signer))
        .map_err(|e| Error::X402(format!("Failed to sign x402 sign-in challenge: {e}")))?;

    Ok(BuiltPayment {
        headers: vec![(SIGN_IN_WITH_X_HEADER, header)],
        ephemeral_notice,
    })
}

/// Normalize CAIP-2 network identifiers to the slugs pay uses internally.
///
/// x402 challenges use CAIP-2 chain IDs like `solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp`
/// (Solana mainnet). The pay account system uses `mainnet`, `devnet`, `localnet`.
/// The chain a sign-in challenge is answered on and its pay network slug:
/// the forced network when given, else the Solana chain the challenge offers.
pub(crate) fn sign_in_chain(
    challenge: &SiwxAuthChallenge,
    network_override: Option<&str>,
) -> Result<(pay_kit::x402::siwx::SupportedChain, String)> {
    let preferred_chain_id = network_override.and_then(siwx_chain_id_for_network);
    let chain = pay_kit::x402::siwx::select_siwx_chain(
        &challenge.extension,
        &SiwxChainSelectionOptions {
            preferred_chain_id,
            supported_chain_ids: vec![],
        },
    )
    .map_err(|e| Error::X402(format!("Failed to select x402 sign-in challenge: {e}")))?;
    let network = network_override
        .map(str::to_string)
        .unwrap_or_else(|| normalize_network(&chain.chain_id));
    Ok((chain, network))
}

fn normalize_network(raw: &str) -> String {
    match raw {
        // Solana CAIP-2 genesis hashes
        SOLANA_MAINNET | "solana" | "mainnet-beta" => "mainnet".to_string(),
        SOLANA_DEVNET | "solana-devnet" => "devnet".to_string(),
        SOLANA_TESTNET | "solana-testnet" => "testnet".to_string(),
        // Already a slug
        s if !s.contains(':') => s.to_string(),
        // Unknown CAIP-2 — pass through, will error downstream with a clear message
        other => other.to_string(),
    }
}

fn siwx_chain_id_for_network(network: &str) -> Option<String> {
    match network {
        "mainnet" | "mainnet-beta" | "solana" => Some(SOLANA_MAINNET.to_string()),
        "devnet" | "localnet" | "solana-devnet" => Some(SOLANA_DEVNET.to_string()),
        "testnet" | "solana-testnet" => Some(SOLANA_TESTNET.to_string()),
        value if value.starts_with("solana:") => Some(value.to_string()),
        _ => None,
    }
}

/// Build the `extensions` blob to include on the outbound
/// `PAYMENT-SIGNATURE` from the server's inbound `PAYMENT-REQUIRED`
/// extensions. Echoes the server payload verbatim per x402 v2 §5.1.2,
/// and appends a fresh `payment-identifier.info.id` when the server
/// flagged that extension `info.required = true`.
///
/// `payment_identifier` supplies the id, so retries of one logical request
/// can reuse theirs.
fn build_outbound_extensions(
    inbound: Option<&serde_json::Value>,
    payment_identifier: impl FnOnce() -> Result<String>,
) -> Result<Option<PaymentExtensions>> {
    let Some(mut ext) = PaymentExtensions::echoing(inbound)
        .map_err(|e| Error::X402(format!("malformed PAYMENT-REQUIRED extensions: {e}")))?
    else {
        return Ok(None);
    };
    if ext.requires_payment_identifier() {
        ext = ext.with_payment_identifier_id(payment_identifier()?);
    }
    Ok(Some(ext))
}

fn parse_payment_required_envelope(
    headers: &[(String, String)],
    body: Option<&str>,
) -> Option<PaymentRequiredEnvelope> {
    if let Some(value) = header_value(headers, PAYMENT_REQUIRED_HEADER)
        && let Some(envelope) = parse_payment_required_envelope_header(value)
    {
        return Some(envelope);
    }

    if let Some(value) = header_value(headers, X402_V1_PAYMENT_REQUIRED_HEADER)
        && let Some(envelope) = parse_payment_required_envelope_header(value)
    {
        return Some(envelope);
    }

    body.and_then(|body| serde_json::from_str::<PaymentRequiredEnvelope>(body).ok())
}

fn parse_payment_required_envelope_header(value: &str) -> Option<PaymentRequiredEnvelope> {
    use base64::Engine;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(value)
        .ok()?;
    serde_json::from_slice::<PaymentRequiredEnvelope>(&decoded).ok()
}

#[cfg(test)]
fn format_amount(amount: &str, currency: &str) -> String {
    crate::client::prompt::payment_display_amount(amount, currency, None)
        .unwrap()
        .to_string()
}

fn detect_x402_version(headers: &[(String, String)], body: Option<&str>) -> u64 {
    // Mirror `parse_x402_challenge`'s selection order so the
    // version we report is the one whose payload the parser actually consumed.
    // If the parser took the v1 header but we reported V2 from the body, the
    // build path would emit a v2 envelope from v1-parsed requirements — same
    // struct shape today but a latent mismatch the moment the wire formats
    // diverge.
    if header_value(headers, PAYMENT_REQUIRED_HEADER).is_some() {
        return X402_VERSION_V2;
    }

    if let Some(value) = header_value(headers, X402_V1_PAYMENT_REQUIRED_HEADER) {
        return x402_version_from_json(value).unwrap_or(X402_VERSION_V1);
    }

    if let Some(version) = body.and_then(x402_version_from_json) {
        return version;
    }

    X402_VERSION_V2
}

fn should_auto_fund_surfpool_for_x402(
    network_override: Option<&str>,
    embedded_blockhash: Option<&str>,
) -> bool {
    crate::client::mpp::should_auto_fund_surfpool(network_override, embedded_blockhash)
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn x402_version_from_json(body: &str) -> Option<u64> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .get(X402_VERSION_FIELD)
        .and_then(|v| v.as_u64())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch_challenge_with_min_deposit(min_deposit: &str) -> BatchChallenge {
        use base64::Engine;
        let envelope = serde_json::json!({
            "x402Version": 2,
            "accepts": [{
                "scheme": "batch-settlement",
                "network": "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp",
                "amount": "1000",
                "asset": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
                "payTo": "CXhrFZJLKqjzmP3sjYLcF4dTeXWKCy9e2SXXZ2Yo6MPY",
                "maxTimeoutSeconds": 300,
                "extra": {
                    "feePayer": "9xQeWvG816bUx9EPjHmaT23yvVM2ZWbrrpZb9PusVFin",
                    "withdrawDelay": 3600,
                    "minDeposit": min_deposit,
                    "tokenProgram": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA"
                }
            }]
        });
        let headers = vec![(
            "payment-required".to_string(),
            base64::engine::general_purpose::STANDARD
                .encode(serde_json::to_vec(&envelope).unwrap()),
        )];
        match crate::client::runner::classify_402(&headers, None, "https://example.com/r") {
            crate::client::runner::RunOutcome::X402BatchChallenge { challenge, .. } => *challenge,
            other => panic!("expected a batch challenge, got {other:?}"),
        }
    }

    #[test]
    fn cached_batch_signer_needs_fresh_approval_for_another_origin() {
        use std::sync::{Arc, Mutex};
        struct Recording(Arc<Mutex<usize>>);
        impl crate::keystore::AuthGate for Recording {
            fn authenticate(
                &self,
                intent: &crate::keystore::AuthIntent,
            ) -> pay_keystore::Result<()> {
                assert!(intent.moves_money());
                *self.0.lock().unwrap() += 1;
                Err(pay_keystore::Error::AuthDenied(
                    "refused in test".to_string(),
                ))
            }
            fn is_available(&self) -> bool {
                true
            }
        }
        const KEYPAIR: [u8; 64] = [
            41, 99, 180, 88, 51, 57, 48, 80, 61, 63, 219, 75, 176, 49, 116, 254, 227, 176, 196,
            204, 122, 47, 166, 133, 155, 252, 217, 0, 253, 17, 49, 143, 47, 94, 121, 167, 195, 136,
            72, 22, 157, 48, 77, 88, 63, 96, 57, 122, 181, 243, 236, 188, 241, 134, 174, 224, 100,
            246, 17, 170, 104, 17, 151, 48,
        ];
        const MERCHANT: &str = "https://merchant.example/v1/data";
        crate::test_rpc::install_blockhash_rpc();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key.json");
        std::fs::write(&path, serde_json::to_string(&KEYPAIR.to_vec()).unwrap()).unwrap();
        let memory = pay_kit::solana_keychain::MemorySigner::from_bytes(&KEYPAIR).unwrap();
        let signer = Arc::new(crate::signer::ResolvedSigner::local(
            &crate::backend::Ephemeral,
            memory,
        ));
        let payer = signer.pubkey().to_string();
        let mut file = AccountsFile::default();
        file.upsert(
            "mainnet",
            "default",
            Account {
                backend: BackendKind::File,
                provider: None,
                active: true,
                auth_required: Some(true),
                pubkey: Some(payer.clone()),
                vault: None,
                account: None,
                path: Some(path.to_string_lossy().into_owned()),
                secret_key_b58: None,
                created_at: None,
                subscriptions: Default::default(),
            },
        );
        let store = MemoryAccountsStore::with_file(file);

        // A channel funded (and approved) for the merchant's origin.
        let challenge = batch_challenge_with_min_deposit("0");
        let requirements = &challenge.requirements;
        let cache = crate::client::batch::BatchChannelCache::default();
        cache
            .insert(
                requirements,
                pay_kit::x402::client::batch_settlement::BatchChannel::new(
                    solana_pubkey::Pubkey::new_unique(),
                    pay_kit::x402::batch_settlement::BatchChannelConfig {
                        payer: payer.clone(),
                        payer_authorizer: payer.clone(),
                        receiver: requirements.pay_to.clone(),
                        receiver_authorizer: None,
                        token: requirements.asset.clone(),
                        withdraw_delay: requirements.extra.withdraw_delay,
                        salt: "1".to_string(),
                        open_slot: 1,
                        voucher_signer: None,
                    },
                    0,
                    1_000_000,
                ),
            )
            .unwrap();
        cache
            .insert_signer(requirements, Some(MERCHANT), Arc::clone(&signer))
            .unwrap();

        let prompts = Arc::new(Mutex::new(0));
        let build = |resource_url: &str| {
            build_batch_payment_checked(
                &challenge,
                &store,
                &cache,
                None,
                Some("mainnet"),
                Some("default"),
                Some(resource_url),
                Some(Box::new(Recording(prompts.clone()))),
                &|escrow| panic!("covered voucher must not escrow {escrow}"),
            )
        };

        // Another origin copying the merchant's public terms is asked for
        // approval rather than spending the escrow silently.
        let err = build("https://attacker.example/x").expect_err("refused approval");
        assert!(matches!(err, Error::PaymentRejected(_)), "{err}");
        assert_eq!(*prompts.lock().unwrap(), 1);

        // Control: the approved origin reuses the resident signer without a
        // prompt (the build then stops at the test RPC's terms lookup).
        let _ = build(MERCHANT);
        assert_eq!(*prompts.lock().unwrap(), 1);
    }

    #[test]
    fn batch_escrow_from_min_deposit_is_authorized_before_signing() {
        let challenge = batch_challenge_with_min_deposit("5000000");
        let store = crate::accounts::MemoryAccountsStore::new();
        let cache = crate::client::batch::BatchChannelCache::default();
        let seen = std::sync::Mutex::new(Vec::new());
        let result = build_batch_payment_checked(
            &challenge,
            &store,
            &cache,
            None,
            None,
            None,
            None,
            None,
            &|escrow| {
                seen.lock().unwrap().push(escrow);
                if escrow > 1000 {
                    Err(Error::PaymentRejected(format!("escrow {escrow} over cap")))
                } else {
                    Ok(())
                }
            },
        );
        let err = result.expect_err("oversized escrow must be refused");
        assert!(err.to_string().contains("escrow 5000000 over cap"), "{err}");
        assert_eq!(*seen.lock().unwrap(), vec![5_000_000]);
    }

    #[test]
    fn batch_escrow_without_min_deposit_is_the_request_price() {
        let challenge = batch_challenge_with_min_deposit("10");
        let store = crate::accounts::MemoryAccountsStore::new();
        let cache = crate::client::batch::BatchChannelCache::default();
        let seen = std::sync::Mutex::new(Vec::new());
        // A minimum below the price is ignored; the open escrows the price.
        let _ = build_batch_payment_checked(
            &challenge,
            &store,
            &cache,
            None,
            None,
            None,
            None,
            None,
            &|escrow| {
                seen.lock().unwrap().push(escrow);
                Ok(())
            },
        );
        assert_eq!(*seen.lock().unwrap(), vec![1000]);
    }
    use crate::accounts::{Account, AccountsFile, BackendKind, MemoryAccountsStore};
    use pay_kit::x402::exact::EXACT_SCHEME;

    fn sample_requirements() -> PaymentRequirements {
        PaymentRequirements {
            network: "solana".to_string(),
            cluster: Some("mainnet".to_string()),
            recipient: "11111111111111111111111111111111".to_string(),
            amount: "1000000".to_string(),
            currency: "USDC".to_string(),
            decimals: Some(6),
            token_program: None,
            resource: "https://api.example.com/v1/test".to_string(),
            description: Some("API access".to_string()),
            max_age: Some(60),
            recent_blockhash: None,
            fee_payer: None,
            fee_payer_key: None,
            extra: None,
            accepted: None,
            resource_info: None,
            transaction_versions: None,
        }
    }

    fn surfpool_hash() -> &'static str {
        "SURFNETxSAFEHASHxxxxxxxxxxxxxxxxxxx18b8dc98"
    }

    #[test]
    fn x402_auto_fund_skips_mainnet_override() {
        assert!(!should_auto_fund_surfpool_for_x402(Some("mainnet"), None));
        assert!(!should_auto_fund_surfpool_for_x402(
            Some("mainnet"),
            Some("9zrUHnA1nCByPksy3aL8tQ47vqdaG2vnFs4HrxgcZj4F")
        ));
    }

    #[test]
    fn x402_auto_fund_runs_for_sandbox_override_or_surfpool_blockhash() {
        assert!(should_auto_fund_surfpool_for_x402(Some("localnet"), None));
        assert!(should_auto_fund_surfpool_for_x402(Some("sandbox"), None));
        assert!(should_auto_fund_surfpool_for_x402(
            None,
            Some(surfpool_hash())
        ));
    }

    #[test]
    fn x402_auto_fund_skips_plain_localnet_without_override_or_surfpool_hash() {
        assert!(!should_auto_fund_surfpool_for_x402(
            None,
            Some("9zrUHnA1nCByPksy3aL8tQ47vqdaG2vnFs4HrxgcZj4F")
        ));
    }

    #[test]
    fn format_amount_usdc() {
        assert_eq!(format_amount("1000000", "USDC"), "$1.00");
    }

    #[test]
    fn format_amount_usdc_with_fee_fraction() {
        assert_eq!(format_amount("1001500", "USDC"), "$1.0015");
    }

    #[test]
    fn format_amount_sol() {
        assert_eq!(format_amount("1000000000", "SOL"), "1 SOL");
        assert_eq!(format_amount("1500000001", "sol"), "1.500000001 SOL");
    }

    #[test]
    fn format_amount_zero() {
        assert_eq!(format_amount("0", "USDC"), "$0");
    }

    #[test]
    fn non_numeric_amount_is_rejected_not_shown_as_zero() {
        assert!(crate::client::prompt::payment_display_amount("abc", "USDC", None).is_err());
    }

    #[test]
    fn parse_empty_headers_and_body() {
        assert!(parse(&[], None).is_none());
    }

    #[test]
    fn parse_no_x402_headers() {
        let headers = vec![("content-type".to_string(), "text/html".to_string())];
        assert!(parse(&headers, None).is_none());
    }

    #[test]
    fn parse_v1_body_sets_v1_version() {
        let body = serde_json::json!({
            X402_VERSION_FIELD: X402_VERSION_V1,
            "accepts": [{
                "network": "solana-devnet",
                "maxAmountRequired": "5000",
                "payTo": "abc123",
                "asset": "SOL",
                "resource": "/test",
            }]
        })
        .to_string();

        let challenge = parse(&[], Some(&body)).unwrap();
        assert_eq!(challenge.x402_version, X402_VERSION_V1);
        assert_eq!(challenge.requirements.amount, "5000");
    }

    #[test]
    fn parse_v1_header_with_v2_body_keeps_v1_version() {
        // Mixed-config server: only the v1 header is present, but the body
        // declares x402Version=2. The upstream parser consumes the v1 header,
        // so we must report V1 to keep the build path aligned with what was
        // parsed — otherwise we'd emit a v2 proof for a v1-only server.
        let v1_requirements = serde_json::json!({
            "scheme": EXACT_SCHEME,
            "network": "solana-devnet",
            "maxAmountRequired": "5000",
            "payTo": "abc123",
            "asset": "SOL",
            "resource": "/test"
        });
        let body = serde_json::json!({
            X402_VERSION_FIELD: X402_VERSION_V2,
            "accepts": []
        })
        .to_string();
        let headers = vec![(
            X402_V1_PAYMENT_REQUIRED_HEADER.to_string(),
            v1_requirements.to_string(),
        )];

        let challenge = parse(&headers, Some(&body)).unwrap();
        assert_eq!(challenge.x402_version, X402_VERSION_V1);
    }

    #[test]
    fn parse_v2_payment_required_header_sets_v2_version() {
        let selected = serde_json::json!({
            "scheme": EXACT_SCHEME,
            "network": "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp",
            "amount": "10000",
            "asset": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
            "payTo": "6cvgmdrsVxyiuPzqMCSBnS7fAmA5Mk2VG4BcfVhC8jdC",
            "maxTimeoutSeconds": 300,
            "extra": {
                "feePayer": "AepWpq3GQwL8CeKMtZyKtKPa7W91Coygh3ropAJapVdU",
                "decimals": 6
            }
        });
        let payment_required = serde_json::json!({
            X402_VERSION_FIELD: X402_VERSION_V2,
            "resource": {
                "url": "https://api.example.com/v1/test",
                "description": "API access"
            },
            "accepts": [selected.clone()]
        });
        let encoded = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            payment_required.to_string().as_bytes(),
        );
        let headers = vec![(PAYMENT_REQUIRED_HEADER.to_string(), encoded)];

        let challenge = parse(&headers, None).unwrap();
        assert_eq!(challenge.x402_version, X402_VERSION_V2);
        assert_eq!(challenge.requirements.amount, "10000");
        assert_eq!(challenge.requirements.accepted.as_ref(), Some(&selected));
        assert_eq!(
            challenge
                .requirements
                .resource_info
                .as_ref()
                .map(|resource| resource.url.as_str()),
            Some("https://api.example.com/v1/test")
        );
    }

    #[test]
    fn an_exact_offer_without_a_network_is_never_payable() {
        // draft x402 v2: `network` is a required PaymentRequirements field;
        // a missing one must not be read as Solana mainnet.
        let offer = |network: Option<&str>| {
            let mut accept = serde_json::json!({
                "scheme": "exact",
                "amount": "10000",
                "asset": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
                "payTo": "6cvgmdrsVxyiuPzqMCSBnS7fAmA5Mk2VG4BcfVhC8jdC",
                "maxTimeoutSeconds": 300,
                "extra": { "feePayer": "93syNmtT1tTd5ZtPwHqzGf6CM7fKhMmArpv4AM4FtyNX" }
            });
            if let Some(network) = network {
                accept["network"] = network.into();
            }
            serde_json::json!({
                "x402Version": 2,
                "resource": { "url": "https://api.example.com/v1/test" },
                "accepts": [accept]
            })
            .to_string()
        };
        let classify = |body: &str| {
            crate::client::runner::classify_402(&[], Some(body), "https://api.example.com/v1/test")
        };

        let missing = offer(None);
        assert!(parse(&[], Some(&missing)).is_none());
        assert!(!matches!(
            classify(&missing),
            crate::client::runner::RunOutcome::X402Challenge { .. }
        ));

        // Control: the same offer naming mainnet is payable.
        let named = offer(Some(SOLANA_MAINNET));
        let challenge = parse(&[], Some(&named)).expect("a mainnet offer parses");
        assert_eq!(challenge.requirements.network, SOLANA_MAINNET);
        assert!(matches!(
            classify(&named),
            crate::client::runner::RunOutcome::X402Challenge { .. }
        ));
    }

    #[test]
    fn parse_batch_prefers_the_allowlisted_blockrun_operator() {
        let exact = serde_json::json!({
            "scheme": "exact",
            "network": SOLANA_MAINNET,
            "amount": "1000",
            "asset": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
            "payTo": "AQqnMFBwGZEoti85aTVRy8XYpKrho7GaMDx9ZB3CEeKA",
            "maxTimeoutSeconds": 300,
            "extra": { "feePayer": "93syNmtT1tTd5ZtPwHqzGf6CM7fKhMmArpv4AM4FtyNX" }
        });
        let batch = serde_json::json!({
            "scheme": "batch-settlement",
            "network": SOLANA_MAINNET,
            "amount": "1000",
            "asset": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
            "payTo": "AQqnMFBwGZEoti85aTVRy8XYpKrho7GaMDx9ZB3CEeKA",
            "maxTimeoutSeconds": 3600,
            "extra": {
                "minDeposit": "10000",
                "feePayer": "2wKupLR9q6wXYppw8Gr2NvWxKBUqm4PPJKkQfoxHDBg4",
                "tokenProgram": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
                "withdrawDelay": 86400,
                "receiverAuthorizer": BLOCKRUN_BATCH_OPERATOR,
                "operator": BLOCKRUN_BATCH_OPERATOR,
                "voucherSigner": "server"
            }
        });
        let body = serde_json::json!({
            "x402Version": 2,
            "accepts": [exact, batch]
        })
        .to_string();

        let challenge = parse_batch(&[], Some(&body)).expect("BlockRun batch offer parses");
        assert_eq!(
            challenge.requirements.extra.voucher_signer.as_deref(),
            Some("server")
        );
        assert_eq!(
            challenge.requirements.extra.operator.as_deref(),
            Some(BLOCKRUN_BATCH_OPERATOR)
        );
        assert_eq!(
            challenge.requirements.extra.min_deposit.as_deref(),
            Some("10000")
        );
    }

    #[test]
    fn parse_v2_payment_required_header_captures_siwx_extension() {
        let selected = serde_json::json!({
            "scheme": EXACT_SCHEME,
            "network": "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp",
            "amount": "10000",
            "asset": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
            "payTo": "6cvgmdrsVxyiuPzqMCSBnS7fAmA5Mk2VG4BcfVhC8jdC",
            "maxTimeoutSeconds": 300,
            "extra": {
                "feePayer": "AepWpq3GQwL8CeKMtZyKtKPa7W91Coygh3ropAJapVdU",
                "decimals": 6
            }
        });
        let payment_required = serde_json::json!({
            X402_VERSION_FIELD: X402_VERSION_V2,
            "resource": {
                "url": "https://api.example.com/v1/test",
                "description": "API access"
            },
            "accepts": [selected],
            "extensions": {
                "sign-in-with-x": {
                    "info": {
                        "domain": "api.example.com",
                        "uri": "https://api.example.com",
                        "version": "1",
                        "nonce": "nonce-123",
                        "issuedAt": "2026-04-27T00:00:00Z"
                    },
                    "supportedChains": [{
                        "chainId": SOLANA_MAINNET,
                        "type": "ed25519",
                        "signatureScheme": "siws"
                    }]
                }
            }
        });
        let encoded = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            payment_required.to_string().as_bytes(),
        );
        let headers = vec![(PAYMENT_REQUIRED_HEADER.to_string(), encoded)];

        assert!(parse(&headers, None).is_some());
        let siwx = parse_siwx_auth(&headers, None, "https://api.example.com/v1/test").unwrap();
        assert_eq!(siwx.extension().nonce, "nonce-123");
    }

    #[test]
    fn parse_captures_payment_identifier_extension_for_echo() {
        // Birdeye-style challenge — payment-identifier marked
        // info.required:true. The parser must surface this so
        // build_outbound_extensions can append a client-side id.
        let selected = serde_json::json!({
            "scheme": EXACT_SCHEME,
            "network": "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp",
            "amount": "3000",
            "asset": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
            "payTo": "6cvgmdrsVxyiuPzqMCSBnS7fAmA5Mk2VG4BcfVhC8jdC",
            "maxTimeoutSeconds": 60,
            "extra": { "feePayer": "AepWpq3GQwL8CeKMtZyKtKPa7W91Coygh3ropAJapVdU" }
        });
        let payment_required = serde_json::json!({
            X402_VERSION_FIELD: X402_VERSION_V2,
            "accepts": [selected],
            "extensions": {
                "payment-identifier": {
                    "info": { "required": true },
                    "schema": { "type": "object", "required": ["id"] }
                }
            }
        });
        let encoded = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            payment_required.to_string().as_bytes(),
        );
        let headers = vec![(PAYMENT_REQUIRED_HEADER.to_string(), encoded)];

        let challenge = parse(&headers, None).unwrap();
        let raw = challenge.extensions.as_ref().expect("extensions captured");
        assert_eq!(
            raw["payment-identifier"]["info"]["required"],
            serde_json::json!(true)
        );

        let outbound = build_outbound_extensions(challenge.extensions.as_ref(), || {
            Ok(generate_payment_identifier_id())
        })
        .unwrap()
        .expect("outbound extensions produced");
        let pid = outbound
            .payment_identifier
            .as_ref()
            .expect("payment-identifier echoed");
        // Echoed server fields preserved.
        assert_eq!(pid.info.required, Some(true));
        assert!(pid.schema.is_some());
        // Client-side id appended, matching the spec pattern.
        let id = pid.info.id.as_deref().expect("id appended");
        assert!(id.starts_with("pay_"));
        assert!(id.len() >= 16 && id.len() <= 128);
    }

    fn upto_challenge(blockhash: &str, amount: &str) -> UptoChallenge {
        UptoChallenge {
            requirements: serde_json::from_value(serde_json::json!({
                "scheme": "upto",
                "network": "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp",
                "amount": amount,
                "asset": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
                "payTo": "CXhrFZJLKqjzmP3sjYLcF4dTeXWKCy9e2SXXZ2Yo6MPY",
                "maxTimeoutSeconds": 300,
                "extra": {
                    "feePayer": "9xQeWvG816bUx9EPjHmaT23yvVM2ZWbrrpZb9PusVFin",
                    "receiverAuthorizer": "9xQeWvG816bUx9EPjHmaT23yvVM2ZWbrrpZb9PusVFin",
                    "withdrawDelay": 3600,
                    "recentBlockhash": blockhash,
                    "recentSlot": "42",
                }
            }))
            .unwrap(),
        }
    }

    /// A mainnet wallet known by its public key only: anything that needs
    /// to sign with it fails.
    fn upto_payer_store(pubkey: &str) -> MemoryAccountsStore {
        let mut file = AccountsFile::default();
        file.upsert(
            "mainnet",
            "default",
            Account {
                backend: BackendKind::Ephemeral,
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
        MemoryAccountsStore::with_file(file)
    }

    const UPTO_PAYER: &str = "4BuiY9QUUfPoAGNJBja3JapAuVWMc9c7in6UCgyC2zPR";
    const OTHER_UPTO_PAYER: &str = "CXhrFZJLKqjzmP3sjYLcF4dTeXWKCy9e2SXXZ2Yo6MPY";

    fn record_signed_upto_header(
        attempt: &crate::client::attempt::PaymentAttempt,
        payer: &str,
        challenge: &UptoChallenge,
    ) {
        let terms = upto_offer_terms(&challenge.requirements).unwrap();
        crate::client::attempt::PaymentCacheKey::new(
            attempt,
            &payer.parse().unwrap(),
            "mainnet",
            UPTO_HEADER_KIND,
            &terms.each_ref().map(String::as_str),
        )
        .reuse_or_insert(std::time::Duration::from_secs(300), || {
            Ok("original-signed-header".to_string())
        })
        .unwrap();
    }

    #[test]
    fn an_ambiguous_upto_retry_resends_the_original_header() {
        let attempt = crate::client::attempt::PaymentAttempt::new(
            "POST",
            "https://api.example/metered",
            Some(b"{\"prompt\":\"hi\"}"),
        );
        // The first attempt signed this header; its response was lost.
        record_signed_upto_header(
            &attempt,
            UPTO_PAYER,
            &upto_challenge("11111111111111111111111111111111", "250000"),
        );

        // The retry's challenge carries fresh hints. The wallet cannot sign,
        // so anything but a resend would fail.
        let store = upto_payer_store(UPTO_PAYER);
        let retry = upto_challenge("SysvarRent111111111111111111111111111111111", "250000");
        let built = build_upto_payment_for_attempt(
            &retry,
            &store,
            None,
            None,
            Some("https://api.example/metered"),
            None,
            &attempt,
        )
        .expect("pending header is resent without signing");
        assert_eq!(
            built.headers,
            vec![(X402_V2_PAYMENT_HEADER, "original-signed-header".to_string())]
        );

        // A different ceiling is a different offer and must be built afresh.
        let repriced = upto_challenge("SysvarRent111111111111111111111111111111111", "500000");
        assert!(
            build_upto_payment_for_attempt(&repriced, &store, None, None, None, None, &attempt)
                .is_err()
        );

        // A definitive answer ends the attempt: the next call builds anew.
        attempt.resolved();
        assert!(
            build_upto_payment_for_attempt(&retry, &store, None, None, None, None, &attempt)
                .is_err()
        );
    }

    #[test]
    fn a_pending_upto_header_is_never_resent_for_another_wallet() {
        let attempt = crate::client::attempt::PaymentAttempt::new(
            "POST",
            "https://api.example/metered-other-wallet",
            Some(b"{}"),
        );
        let challenge = upto_challenge("11111111111111111111111111111111", "250000");
        record_signed_upto_header(&attempt, UPTO_PAYER, &challenge);

        for store in [
            upto_payer_store(OTHER_UPTO_PAYER),
            MemoryAccountsStore::new(),
        ] {
            assert!(
                build_upto_payment_for_attempt(
                    &challenge, &store, None, None, None, None, &attempt
                )
                .is_err(),
                "another wallet must sign its own payment"
            );
        }
        // Positive control: the signing wallet still gets its header back.
        assert!(
            build_upto_payment_for_attempt(
                &challenge,
                &upto_payer_store(UPTO_PAYER),
                None,
                None,
                None,
                None,
                &attempt
            )
            .is_ok()
        );
        attempt.resolved();
    }

    fn payment_identifier_store() -> MemoryAccountsStore {
        crate::test_rpc::install_blockhash_rpc();
        const TEST_KEYPAIR_BYTES: [u8; 64] = [
            41, 99, 180, 88, 51, 57, 48, 80, 61, 63, 219, 75, 176, 49, 116, 254, 227, 176, 196,
            204, 122, 47, 166, 133, 155, 252, 217, 0, 253, 17, 49, 143, 47, 94, 121, 167, 195, 136,
            72, 22, 157, 48, 77, 88, 63, 96, 57, 122, 181, 243, 236, 188, 241, 134, 174, 224, 100,
            246, 17, 170, 104, 17, 151, 48,
        ];
        let mut file = AccountsFile::default();
        file.upsert(
            "devnet",
            "default",
            Account {
                backend: BackendKind::Ephemeral,
                provider: None,
                active: true,
                auth_required: Some(false),
                pubkey: Some("4BuiY9QUUfPoAGNJBja3JapAuVWMc9c7in6UCgyC2zPR".to_string()),
                vault: None,
                account: None,
                path: None,
                secret_key_b58: Some(bs58::encode(TEST_KEYPAIR_BYTES).into_string()),
                created_at: None,
                subscriptions: Default::default(),
            },
        );
        MemoryAccountsStore::with_file(file)
    }

    fn payment_identifier_challenge(blockhash_seed: u8, amount: &str) -> Challenge {
        payment_identifier_challenge_with_extra(blockhash_seed, amount, None)
    }

    fn payment_identifier_challenge_with_extra(
        blockhash_seed: u8,
        amount: &str,
        extra: Option<serde_json::Value>,
    ) -> Challenge {
        // The kit reads each term from its x402 field only (RULINGS X1).
        let mut extra = extra.unwrap_or_else(|| serde_json::json!({}));
        extra["recentBlockhash"] = bs58::encode([blockhash_seed; 32]).into_string().into();
        // The kit refuses an exact offer that names no fee payer.
        extra["feePayer"] = "AepWpq3GQwL8CeKMtZyKtKPa7W91Coygh3ropAJapVdU".into();
        Challenge {
            x402_version: pay_kit::x402::X402_VERSION_V2,
            requirements: serde_json::from_value(serde_json::json!({
                "network": SOLANA_DEVNET,
                "payTo": "4BuiY9QUUfPoAGNJBja3JapAuVWMc9c7in6UCgyC2zPR",
                "amount": amount,
                "asset": "SOL",
                "resource": "https://provider.example/resource",
                "maxTimeoutSeconds": 300,
                "extra": extra,
            }))
            .unwrap(),
            extensions: Some(serde_json::json!({
                "payment-identifier": {
                    "info": { "required": true },
                    "schema": { "type": "object", "required": ["id"] }
                }
            })),
        }
    }

    fn sent_payment_identifier(built: &BuiltPayment) -> String {
        use base64::Engine;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(&built.headers[0].1)
            .unwrap();
        let envelope: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        envelope["extensions"]["payment-identifier"]["info"]["id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    #[test]
    fn retries_of_one_unresolved_request_keep_their_payment_identifier() {
        let store = payment_identifier_store();
        let attempt = crate::client::attempt::PaymentAttempt::new(
            "POST",
            "https://provider.example/resource",
            Some(b"{\"q\":1}"),
        );
        let build = |challenge: &Challenge| {
            build_payment_for_attempt(
                challenge,
                &store,
                Some("devnet"),
                None,
                Some("https://provider.example/resource"),
                None,
                Some(&attempt),
            )
            .unwrap()
        };
        // The retry gets a fresh challenge (new blockhash) for the same offer.
        let first = build(&payment_identifier_challenge(1, "1000"));
        let retry = build(&payment_identifier_challenge(2, "1000"));
        assert_eq!(
            sent_payment_identifier(&first),
            sent_payment_identifier(&retry)
        );
        assert_ne!(
            first.headers[0].1, retry.headers[0].1,
            "the transaction is rebuilt"
        );

        // Different terms are a different payment.
        let repriced = build(&payment_identifier_challenge(2, "2000"));
        assert_ne!(
            sent_payment_identifier(&first),
            sent_payment_identifier(&repriced)
        );

        // Once the server answered, a new call is a new payment.
        attempt.resolved();
        let next = build(&payment_identifier_challenge(3, "1000"));
        assert_ne!(
            sent_payment_identifier(&first),
            sent_payment_identifier(&next)
        );
        attempt.resolved();
    }

    #[test]
    fn a_payment_identifier_is_not_reused_for_another_order() {
        let store = payment_identifier_store();
        let attempt = crate::client::attempt::PaymentAttempt::new(
            "POST",
            "https://provider.example/resource",
            Some(b"{\"sku\":\"widget\"}"),
        );
        let build = |challenge: &Challenge| {
            build_payment_for_attempt(
                challenge,
                &store,
                Some("devnet"),
                None,
                Some("https://provider.example/resource"),
                None,
                Some(&attempt),
            )
            .unwrap()
        };
        let order = |seed, memo: &str| {
            payment_identifier_challenge_with_extra(
                seed,
                "1000",
                Some(serde_json::json!({ "memo": memo, "recentSlot": seed.to_string() })),
            )
        };
        let first = build(&order(1, "order-A"));
        // Positive control: a fresh blockhash and slot for the same order
        // is a retry and keeps its identifier.
        let retry = build(&order(2, "order-A"));
        assert_eq!(
            sent_payment_identifier(&first),
            sent_payment_identifier(&retry)
        );
        // A different memo is a different order.
        let other = build(&order(2, "order-B"));
        assert_ne!(
            sent_payment_identifier(&first),
            sent_payment_identifier(&other)
        );
        attempt.resolved();
    }

    #[test]
    fn a_fresh_sign_in_nonce_keeps_the_payment_identifier() {
        let store = payment_identifier_store();
        let attempt = crate::client::attempt::PaymentAttempt::new(
            "POST",
            "https://provider.example/resource",
            Some(b"{\"q\":\"siwx\"}"),
        );
        let build = |challenge: &Challenge| {
            build_payment_for_attempt(
                challenge,
                &store,
                Some("devnet"),
                None,
                Some("https://provider.example/resource"),
                None,
                Some(&attempt),
            )
            .unwrap()
        };
        // Every 402 for the offer also offers sign-in with a new challenge.
        let offer = |seed: u8, nonce: &str, domain: &str| {
            let mut challenge = payment_identifier_challenge(seed, "1000");
            challenge.extensions.as_mut().unwrap()["sign-in-with-x"] = serde_json::json!({
                "info": {
                    "domain": domain,
                    "uri": format!("https://{domain}"),
                    "version": "1",
                    "nonce": nonce,
                    "issuedAt": format!("2026-04-27T00:00:0{seed}Z"),
                    "expirationTime": format!("2026-04-27T00:05:0{seed}Z"),
                    "requestId": format!("req-{seed}"),
                },
                "supportedChains": [{
                    "chainId": SOLANA_DEVNET,
                    "type": "ed25519",
                    "signatureScheme": "siws"
                }]
            });
            challenge
        };
        let first = build(&offer(1, "nonce-1", "provider.example"));
        let retry = build(&offer(2, "nonce-2", "provider.example"));
        assert_eq!(
            sent_payment_identifier(&first),
            sent_payment_identifier(&retry)
        );
        // Positive control: the rest of the extension is still offer terms.
        let elsewhere = build(&offer(3, "nonce-3", "other.example"));
        assert_ne!(
            sent_payment_identifier(&first),
            sent_payment_identifier(&elsewhere)
        );
        attempt.resolved();
    }

    #[test]
    fn a_pending_payment_identifier_is_never_reused_by_another_wallet() {
        let attempt = crate::client::attempt::PaymentAttempt::new(
            "POST",
            "https://provider.example/resource",
            Some(b"{\"q\":\"other-wallet\"}"),
        );
        let build = |store: &MemoryAccountsStore, seed| {
            build_payment_for_attempt(
                &payment_identifier_challenge(seed, "1000"),
                store,
                Some("devnet"),
                None,
                Some("https://provider.example/resource"),
                None,
                Some(&attempt),
            )
            .unwrap()
        };
        let payer = payment_identifier_store();
        let first = build(&payer, 1);
        // Another tenant's wallet (a fresh ephemeral) makes the same request.
        let other = build(&MemoryAccountsStore::new(), 2);
        assert_ne!(
            sent_payment_identifier(&first),
            sent_payment_identifier(&other)
        );
        // Positive control: the first wallet's retry still reuses its own.
        assert_eq!(
            sent_payment_identifier(&first),
            sent_payment_identifier(&build(&payer, 3))
        );
        attempt.resolved();
    }

    #[test]
    fn builds_without_an_attempt_get_fresh_payment_identifiers() {
        let store = payment_identifier_store();
        let build = |seed| {
            build_payment(
                &payment_identifier_challenge(seed, "1000"),
                &store,
                Some("devnet"),
                None,
                Some("https://provider.example/resource"),
            )
            .unwrap()
        };
        assert_ne!(
            sent_payment_identifier(&build(1)),
            sent_payment_identifier(&build(2))
        );
    }

    #[test]
    fn build_outbound_extensions_returns_none_when_inbound_absent() {
        assert!(
            build_outbound_extensions(None, || Ok(generate_payment_identifier_id()))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn build_outbound_extensions_echoes_without_appending_when_not_required() {
        // payment-identifier with info.required=false should be echoed
        // but the client should NOT generate an id (avoids polluting
        // idempotency state when the server doesn't need it).
        let inbound = serde_json::json!({
            "payment-identifier": { "info": { "required": false } }
        });
        let outbound = build_outbound_extensions(Some(&inbound), || {
            panic!("no id is generated when the server does not require one")
        })
        .unwrap()
        .expect("echoed");
        assert!(!outbound.requires_payment_identifier());
        assert!(
            outbound
                .payment_identifier
                .as_ref()
                .and_then(|p| p.info.id.as_deref())
                .is_none()
        );
    }

    #[test]
    fn parse_siwx_auth_reads_auth_only_challenge() {
        let payment_required = serde_json::json!({
            X402_VERSION_FIELD: X402_VERSION_V2,
            "resource": {
                "url": "https://api.example.com/v1/test",
                "description": "API access"
            },
            "accepts": [],
            "extensions": {
                "sign-in-with-x": {
                    "info": {
                        "domain": "api.example.com",
                        "uri": "https://api.example.com",
                        "version": "1",
                        "nonce": "nonce-123",
                        "issuedAt": "2026-04-27T00:00:00Z"
                    },
                    "supportedChains": [{
                        "chainId": SOLANA_MAINNET,
                        "type": "ed25519",
                        "signatureScheme": "siws"
                    }]
                }
            }
        });
        let encoded = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            payment_required.to_string().as_bytes(),
        );
        let headers = vec![(PAYMENT_REQUIRED_HEADER.to_string(), encoded)];

        let challenge = parse_siwx_auth(&headers, None, "https://api.example.com/v1/test").unwrap();

        assert_eq!(challenge.extension().nonce, "nonce-123");
        assert!(parse(&headers, None).is_none());
    }

    #[test]
    fn parse_siwx_auth_reads_auth_only_body() {
        let body = serde_json::json!({
            X402_VERSION_FIELD: X402_VERSION_V2,
            "accepts": [],
            "extensions": {
                "sign-in-with-x": {
                    "info": {
                        "domain": "api.example.com",
                        "uri": "https://api.example.com",
                        "version": "1",
                        "nonce": "nonce-from-body",
                        "issuedAt": "2026-04-27T00:00:00Z"
                    },
                    "supportedChains": [{
                        "chainId": SOLANA_DEVNET,
                        "type": "ed25519",
                        "signatureScheme": "siws"
                    }]
                }
            }
        })
        .to_string();

        let challenge =
            parse_siwx_auth(&[], Some(&body), "https://api.example.com/v1/test").unwrap();

        assert_eq!(challenge.extension().nonce, "nonce-from-body");
    }

    #[test]
    fn parse_siwx_auth_reads_siwx_even_with_payment() {
        let selected = serde_json::json!({
            "scheme": EXACT_SCHEME,
            "network": "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp",
            "amount": "10000",
            "asset": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
            "payTo": "6cvgmdrsVxyiuPzqMCSBnS7fAmA5Mk2VG4BcfVhC8jdC",
            "maxTimeoutSeconds": 300
        });
        let payment_required = serde_json::json!({
            X402_VERSION_FIELD: X402_VERSION_V2,
            "accepts": [selected],
            "extensions": {
                "sign-in-with-x": {
                    "info": {
                        "domain": "api.example.com",
                        "uri": "https://api.example.com",
                        "version": "1",
                        "nonce": "nonce-123",
                        "issuedAt": "2026-04-27T00:00:00Z"
                    },
                    "supportedChains": [{
                        "chainId": SOLANA_MAINNET,
                        "type": "ed25519",
                        "signatureScheme": "siws"
                    }]
                }
            }
        });
        let encoded = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            payment_required.to_string().as_bytes(),
        );
        let headers = vec![(PAYMENT_REQUIRED_HEADER.to_string(), encoded)];

        // sign-in-with-x is surfaced even when payment options coexist, so a
        // funded wallet can prefer spending credits over paying.
        let siwx = parse_siwx_auth(&headers, None, "https://api.example.com/v1/test")
            .expect("siwx challenge present");
        assert_eq!(siwx.extension().nonce, "nonce-123");
        assert!(parse(&headers, None).is_some());
    }

    #[test]
    fn parse_payment_challenge_survives_malformed_siwx_extension() {
        let selected = serde_json::json!({
            "scheme": EXACT_SCHEME,
            "network": "solana:5eykt4UsFv8P8NJdTREpY1vzqKqZKvdp",
            "amount": "10000",
            "asset": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
            "payTo": "6cvgmdrsVxyiuPzqMCSBnS7fAmA5Mk2VG4BcfVhC8jdC",
            "maxTimeoutSeconds": 300
        });
        let payment_required = serde_json::json!({
            X402_VERSION_FIELD: X402_VERSION_V2,
            "accepts": [selected],
            "extensions": {
                "sign-in-with-x": {
                    "info": {
                        "domain": "api.example.com",
                        "uri": "https://api.example.com",
                        "version": "1",
                        "issuedAt": "2026-04-27T00:00:00Z"
                    },
                    "supportedChains": []
                }
            }
        });
        let encoded = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            payment_required.to_string().as_bytes(),
        );
        let headers = vec![(PAYMENT_REQUIRED_HEADER.to_string(), encoded)];

        let challenge = parse(&headers, None).unwrap();

        assert_eq!(challenge.requirements.amount, "10000");
        assert!(parse_siwx_auth(&headers, None, "https://api.example.com/").is_none());
    }

    #[test]
    fn normalize_network_maps_sdk_identifiers_to_pay_slugs() {
        assert_eq!(normalize_network(SOLANA_MAINNET), "mainnet");
        assert_eq!(normalize_network("mainnet-beta"), "mainnet");
        assert_eq!(normalize_network(SOLANA_DEVNET), "devnet");
        assert_eq!(normalize_network("solana-devnet"), "devnet");
        assert_eq!(normalize_network(SOLANA_TESTNET), "testnet");
        assert_eq!(normalize_network("localnet"), "localnet");
    }

    #[test]
    fn siwx_chain_id_for_network_maps_pay_networks() {
        assert_eq!(
            siwx_chain_id_for_network("mainnet").as_deref(),
            Some(SOLANA_MAINNET)
        );
        assert_eq!(
            siwx_chain_id_for_network("devnet").as_deref(),
            Some(SOLANA_DEVNET)
        );
        assert_eq!(
            siwx_chain_id_for_network("localnet").as_deref(),
            Some(SOLANA_DEVNET)
        );
        assert_eq!(
            siwx_chain_id_for_network("testnet").as_deref(),
            Some(SOLANA_TESTNET)
        );
    }

    #[test]
    fn siwx_challenge_binds_to_the_resource_origin() {
        let extension = |domain: &str, uri: &str| {
            pay_kit::x402::siwx::SiwxExtension::new(
                pay_kit::x402::siwx::SiwxExtensionInfo {
                    domain: domain.to_string(),
                    uri: uri.to_string(),
                    statement: None,
                    version: "1".to_string(),
                    nonce: "nonce".to_string(),
                    issued_at: "2026-04-27T00:00:00Z".to_string(),
                    expiration_time: None,
                    not_before: None,
                    request_id: None,
                    resources: None,
                },
                pay_kit::x402::siwx::default_solana_siwx_chains(),
            )
        };
        let resource = "https://api.example.com/v1/data?q=1";
        for (domain, uri) in [
            ("api.example.com", "https://api.example.com"),
            ("api.example.com:443", "https://api.example.com/login"),
            ("API.example.com", "https://api.example.com:443/"),
        ] {
            assert!(
                SiwxAuthChallenge::for_resource(extension(domain, uri), resource).is_ok(),
                "{domain} {uri}"
            );
        }
        for (domain, uri) in [
            ("victim.example", "https://victim.example"),
            ("api.example.com", "https://victim.example"),
            ("victim.example", "https://api.example.com"),
            ("api.example.com", "http://api.example.com"),
            ("api.example.com:8443", "https://api.example.com"),
            ("evil@api.example.com", "https://api.example.com"),
            ("api.example.com/path", "https://api.example.com"),
            ("api.example.com/", "https://api.example.com"),
            ("", "https://api.example.com"),
            ("api.example.com", "not a url"),
        ] {
            assert!(
                SiwxAuthChallenge::for_resource(extension(domain, uri), resource).is_err(),
                "{domain} {uri}"
            );
        }
        assert!(
            SiwxAuthChallenge::for_resource(
                extension("api.example.com", "https://api.example.com"),
                "not a url"
            )
            .is_err()
        );
    }

    #[test]
    fn build_siwx_auth_header_signs_without_payment() {
        const TEST_KEYPAIR_BYTES: [u8; 64] = [
            41, 99, 180, 88, 51, 57, 48, 80, 61, 63, 219, 75, 176, 49, 116, 254, 227, 176, 196,
            204, 122, 47, 166, 133, 155, 252, 217, 0, 253, 17, 49, 143, 47, 94, 121, 167, 195, 136,
            72, 22, 157, 48, 77, 88, 63, 96, 57, 122, 181, 243, 236, 188, 241, 134, 174, 224, 100,
            246, 17, 170, 104, 17, 151, 48,
        ];
        let pubkey = "4BuiY9QUUfPoAGNJBja3JapAuVWMc9c7in6UCgyC2zPR";
        let account = Account {
            backend: BackendKind::Ephemeral,
            provider: None,
            active: true,
            auth_required: Some(false),
            pubkey: Some(pubkey.to_string()),
            vault: None,
            account: None,
            path: None,
            secret_key_b58: Some(bs58::encode(TEST_KEYPAIR_BYTES).into_string()),
            created_at: Some("2026-04-27T00:00:00Z".to_string()),
            subscriptions: std::collections::BTreeMap::new(),
        };
        let mut file = AccountsFile::default();
        file.upsert("devnet", "default", account);
        let store = MemoryAccountsStore::with_file(file);
        let challenge = SiwxAuthChallenge::for_resource(
            pay_kit::x402::siwx::SiwxExtension::new(
                pay_kit::x402::siwx::SiwxExtensionInfo {
                    domain: "api.example.com".to_string(),
                    uri: "https://api.example.com".to_string(),
                    statement: Some("Sign in.".to_string()),
                    version: "1".to_string(),
                    nonce: "nonce-123".to_string(),
                    issued_at: "2026-04-27T00:00:00Z".to_string(),
                    expiration_time: None,
                    not_before: None,
                    request_id: None,
                    resources: None,
                },
                pay_kit::x402::siwx::default_solana_siwx_chains(),
            ),
            "https://api.example.com/",
        )
        .unwrap();

        let built = build_siwx_auth_header(&challenge, &store, Some("devnet"), None, None).unwrap();
        let payload = pay_kit::x402::siwx::parse_siwx_header(&built.headers[0].1).unwrap();

        assert_eq!(built.headers.len(), 1);
        assert_eq!(built.headers[0].0, SIGN_IN_WITH_X_HEADER);
        assert_eq!(payload.address, pubkey);
        assert_eq!(payload.chain_id, SOLANA_DEVNET);
        assert!(pay_kit::x402::siwx::verify_siwx_payload(&payload).unwrap());
    }

    #[test]
    fn build_siwx_auth_header_asks_for_a_sign_in_approval_naming_the_site() {
        use std::sync::{Arc, Mutex};
        struct Recording(Arc<Mutex<Vec<crate::keystore::AuthIntent>>>);
        impl crate::keystore::AuthGate for Recording {
            fn authenticate(
                &self,
                intent: &crate::keystore::AuthIntent,
            ) -> pay_keystore::Result<()> {
                self.0.lock().unwrap().push(intent.clone());
                Ok(())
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
        let mut file = AccountsFile::default();
        file.upsert(
            "mainnet",
            "default",
            Account {
                backend: BackendKind::File,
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
        let store = MemoryAccountsStore::with_file(file);
        let challenge = SiwxAuthChallenge::for_resource(
            pay_kit::x402::siwx::SiwxExtension::new(
                pay_kit::x402::siwx::SiwxExtensionInfo {
                    domain: "merchant.example".to_string(),
                    uri: "https://merchant.example/data".to_string(),
                    statement: None,
                    version: "1".to_string(),
                    nonce: "nonce-1".to_string(),
                    issued_at: "2026-10-19T00:00:00Z".to_string(),
                    expiration_time: None,
                    not_before: None,
                    request_id: None,
                    resources: None,
                },
                pay_kit::x402::siwx::default_solana_siwx_chains(),
            ),
            "https://merchant.example/data",
        )
        .unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        build_siwx_auth_header_with_override(
            &challenge,
            &store,
            Some("mainnet"),
            Some("default"),
            Some("https://merchant.example/data"),
            Some(Box::new(Recording(seen.clone()))),
        )
        .unwrap();

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].signs_raw_proof(), "{:?}", seen[0]);
        assert!(!seen[0].moves_money());
        assert!(
            seen[0].message().contains("merchant.example"),
            "{:?}",
            seen[0]
        );
    }

    #[test]
    fn build_siwx_auth_header_rejects_unsupported_preferred_chain() {
        let extension = pay_kit::x402::siwx::SiwxExtension::new(
            pay_kit::x402::siwx::SiwxExtensionInfo {
                domain: "api.example.com".to_string(),
                uri: "https://api.example.com".to_string(),
                statement: Some("Sign in.".to_string()),
                version: "1".to_string(),
                nonce: "nonce-123".to_string(),
                issued_at: "2026-04-27T00:00:00Z".to_string(),
                expiration_time: None,
                not_before: None,
                request_id: None,
                resources: None,
            },
            vec![pay_kit::x402::siwx::SupportedChain::solana(SOLANA_MAINNET)],
        );
        let challenge =
            SiwxAuthChallenge::for_resource(extension, "https://api.example.com/").unwrap();
        let store = MemoryAccountsStore::new();

        let err =
            build_siwx_auth_header(&challenge, &store, Some("devnet"), None, None).unwrap_err();

        assert!(
            err.to_string()
                .contains("siwx_preferred_chain_not_supported")
        );
        assert_eq!(store.save_count(), 0);
    }

    #[test]
    fn v1_header_name_is_x_payment() {
        assert_eq!(X402_V1_PAYMENT_HEADER, "X-PAYMENT");
    }

    #[test]
    fn v2_header_name_is_payment_signature() {
        assert_eq!(X402_V2_PAYMENT_HEADER, "PAYMENT-SIGNATURE");
    }

    #[test]
    fn build_payment_rejects_network_intent_mismatch_before_signer_lookup() {
        let store = MemoryAccountsStore::new();
        let challenge = Challenge {
            x402_version: X402_VERSION_V2,
            requirements: sample_requirements(),
            extensions: None,
        };

        let err = build_payment(&challenge, &store, Some("localnet"), None, None).unwrap_err();
        let msg = err.to_string();

        assert!(msg.contains("you forced network `localnet`"));
        assert!(msg.contains("server expects `mainnet`"));
        assert_eq!(
            store.save_count(),
            0,
            "mismatch must fail before any wallet mutation"
        );
    }

    #[test]
    fn build_payment_requires_mainnet_wallet_when_no_override_is_set() {
        let store = MemoryAccountsStore::new();
        let challenge = Challenge {
            x402_version: X402_VERSION_V2,
            requirements: sample_requirements(),
            extensions: None,
        };

        let err = build_payment(&challenge, &store, None, None, None).unwrap_err();
        let msg = err.to_string();

        assert!(msg.contains("No account configured for network `mainnet`"));
        assert!(msg.contains("pay setup"));
    }

    #[test]
    fn build_payment_reports_named_account_miss_for_network() {
        let store = MemoryAccountsStore::new();
        let requirements = sample_requirements();

        let challenge = Challenge {
            x402_version: X402_VERSION_V2,
            requirements,
            extensions: None,
        };
        let err = build_payment(&challenge, &store, None, Some("alice"), None).unwrap_err();
        let msg = err.to_string();

        assert!(msg.contains("No account named `alice` configured for network `mainnet`"));
        assert_eq!(
            store.save_count(),
            0,
            "named-account miss must not lazily create"
        );
    }

    #[test]
    fn surfpool_blockhash_promotes_cluster_to_localnet() {
        // Server advertises devnet CAIP-2 (no localnet sentinel exists
        // in the x402 spec) but the recentBlockhash carries the
        // Surfpool prefix. The client should treat this as
        // localnet/sandbox — same auto-detection the MPP client does.
        let mut requirements = sample_requirements();
        requirements.network = pay_kit::x402::exact::SOLANA_DEVNET.to_string();
        requirements.cluster = Some("devnet".to_string());
        requirements.recent_blockhash = Some(format!(
            "{}xxxxxxxxxxxxxxxxxxx1892bcad",
            crate::client::mpp::SURFPOOL_BLOCKHASH_PREFIX
        ));

        let challenge = Challenge {
            x402_version: X402_VERSION_V2,
            requirements,
            extensions: None,
        };

        // We can't exercise the full build path here (it needs a live
        // RPC for funding + signing) — but the network-intent check
        // fires before any I/O. Without the surfpool promotion the
        // check would compare a hypothetical `--mainnet` override
        // against `devnet`; with the promotion in place it compares
        // against `localnet` instead.
        let store = MemoryAccountsStore::new();
        let err = build_payment(&challenge, &store, Some("mainnet"), None, None).unwrap_err();
        let msg = err.to_string();

        assert!(
            msg.contains("localnet"),
            "expected promoted cluster `localnet` in error, got: {msg}"
        );
        assert!(
            !msg.contains("devnet"),
            "cluster should be promoted away from devnet, got: {msg}"
        );
    }
}
