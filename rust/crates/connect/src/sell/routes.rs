//! HTTP surface of `sell_inference`.
//!
//! Two sides. Sellers (their MCP tool and worker) use `/v1/endpoints`: create
//! an endpoint, long-poll its queue, stream answers back, adjust pricing,
//! delete it. Buyers use `/endpoints/<id>/v1/chat/completions`, which is
//! gated by the seller's own payment backends before it reaches the queue.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Extension, Json, middleware};
use base64::Engine;
use futures_util::StreamExt;
use pay_core::pricing::{PricingConfig, TokenRate};
use pay_core::sell_inference::{SellInference, SellPricing};
use pay_core::server::completion_stream::{MeteredSettlement, StreamCompletion};
use pay_core::server::payment::payment_middleware;
use pay_types::metering::Scheme;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tower::ServiceExt;

use super::backends::{EndpointBackends, Operator, SessionStores};
use super::queue::{Admission, EndpointQueue, Event, QueueError};
use crate::protocol::ApiError;

/// Most endpoints one process holds.
pub const MAX_ENDPOINTS: usize = 256;
/// The most a seller may set out to earn on one endpoint, in USD. Selling
/// inference is for covering a small balance, not running a business, and
/// the platform fronts the gas for every request.
pub const MAX_EARN_CAP_USD: f64 = 2.0;
/// Least earn cap accepted.
pub const MIN_EARN_CAP_USD: f64 = 0.01;
/// Earnings are counted in millionths of a dollar.
const USD_MICRO: f64 = 1_000_000.0;
/// How long a buyer waits for a worker to claim the request.
pub const CLAIM_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a non-streaming buyer waits for the whole answer.
pub const RESPONSE_TIMEOUT: Duration = Duration::from_secs(600);
/// Longest silence inside a stream before it is closed.
pub const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Longest a worker's long-poll may ask to wait.
pub const MAX_POLL_WAIT: Duration = Duration::from_secs(60);
const MAX_REQUEST_BYTES: usize = 10 * 1024 * 1024;
/// Largest create or reprice body; endpoint terms are a few hundred bytes.
const MAX_TERMS_BYTES: usize = 64 * 1024;
/// Largest body of one worker push; workers split their output to fit.
const MAX_PUSH_BYTES: usize = pay_core::sell_inference::MAX_WORKER_PUSH_BYTES;
const OWNER_TOKEN_PREFIX: &str = "pso_";

/// Who may create endpoints: the bearer of a connector or CLI token whose
/// account has a wallet. Endpoint slots are shared by every seller, so they
/// go to accounts, never to identities anyone can mint, like a guest's.
#[async_trait::async_trait]
pub trait CreatorAuth: Send + Sync {
    async fn authenticate(&self, bearer: &str) -> Result<Creator, CreatorError>;
}

/// An authenticated creator with a wallet, the default payee.
#[derive(Debug, Clone)]
pub struct Creator {
    pub subject: String,
    pub wallet: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreatorError {
    /// No such token.
    Unauthenticated,
    /// A real token for an account with no wallet yet (a guest).
    NoWallet,
    /// The state store could not answer.
    Unavailable,
}

impl From<CreatorError> for ApiError {
    fn from(error: CreatorError) -> Self {
        match error {
            CreatorError::Unauthenticated => unauthorized(),
            CreatorError::NoWallet => ApiError::new(
                StatusCode::FORBIDDEN,
                "wallet_required",
                "Sign in with a pay wallet to sell; guest connections cannot create endpoints.",
            ),
            CreatorError::Unavailable => {
                crate::store::StoreError::Unavailable("creator lookup".to_string()).into()
            }
        }
    }
}

/// Shared state of the sell routes.
pub struct SellState {
    pub registry: Arc<EndpointRegistry>,
    pub operator: Arc<Operator>,
    /// Origin buyers reach endpoints at, e.g. `https://connect.pay.sh`.
    pub public_url: String,
    pub creators: Arc<dyn CreatorAuth>,
}

impl SellState {
    pub fn new(
        operator: Arc<Operator>,
        public_url: impl Into<String>,
        creators: Arc<dyn CreatorAuth>,
    ) -> Self {
        Self {
            registry: Arc::default(),
            operator,
            public_url: public_url.into().trim_end_matches('/').to_string(),
            creators,
        }
    }
}

/// Every live endpoint.
#[derive(Default)]
pub struct EndpointRegistry {
    endpoints: Mutex<HashMap<String, Arc<EndpointEntry>>>,
}

impl EndpointRegistry {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<EndpointEntry>>> {
        self.endpoints.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn get(&self, id: &str) -> Option<Arc<EndpointEntry>> {
        self.lock().get(id).cloned()
    }

    /// Whether `owner` may add an endpoint now. Checked before building
    /// one, and again, atomically, by [`Self::insert`].
    fn admits(&self, owner: &str) -> Result<(), ApiError> {
        Self::room_for(&self.lock(), owner)
    }

    fn room_for(
        endpoints: &HashMap<String, Arc<EndpointEntry>>,
        owner: &str,
    ) -> Result<(), ApiError> {
        if let Some(open) = endpoints
            .values()
            .find(|e| e.owner == owner && !e.is_closed())
        {
            // One open endpoint per seller bounds what the platform fronts.
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "endpoint_exists",
                format!(
                    "You already have an open endpoint, {}. Stop it first, or let it reach its cap.",
                    open.id
                ),
            )
            .with_details(json!({ "endpoint_id": open.id })));
        }
        if endpoints.len() >= MAX_ENDPOINTS {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "endpoints_full",
                "This server holds as many endpoints as it can; try again later.",
            ));
        }
        Ok(())
    }

    fn insert(&self, entry: Arc<EndpointEntry>) -> Result<(), ApiError> {
        let mut endpoints = self.lock();
        Self::room_for(&endpoints, &entry.owner)?;
        endpoints.insert(entry.id.clone(), entry);
        Ok(())
    }

    fn remove(&self, id: &str) -> Option<Arc<EndpointEntry>> {
        self.lock().remove(id)
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The parts of an endpoint that change when its pricing does.
struct Live {
    sale: SellInference,
    /// The buyer-facing routes behind the payment gate.
    gated: Router,
    streaming: Router,
}

/// Buyer handler state captured with the payment gate. Keeping both in the
/// same `Live` generation prevents a concurrent reprice from splitting the
/// price the buyer paid from the price reserved and recorded as earnings.
struct BuyerState {
    entry: Weak<EndpointEntry>,
    sale: SellInference,
}

/// Admission reserved before the payment gate. The handler marks it claimed
/// as soon as it takes responsibility for parking or releasing it.
#[derive(Clone)]
struct ReservedAdmission {
    admission: Admission,
    claimed: Arc<AtomicBool>,
}

/// Releases a pre-gate reservation when payment is rejected or the request is
/// cancelled before the paid handler takes ownership.
struct ReservationGuard {
    entry: Arc<EndpointEntry>,
    expected_usd: f64,
    claimed: Arc<AtomicBool>,
}

impl Drop for ReservationGuard {
    fn drop(&mut self) {
        if !self.claimed.load(Ordering::Acquire) {
            self.entry.release(self.expected_usd);
        }
    }
}

/// Who settles a streamed request's reservation: the payment adapter, once it
/// has committed (or given up on) the buyer's payment.
#[derive(Clone)]
enum ResponseSettlement {
    /// Flat price, charged only at explicit completion.
    Completion(StreamCompletion),
    /// Per-token price, earned as the session meter commits usage.
    Metered(MeteredSettlement),
}

/// Releases a parked request if its buyer response is dropped before the
/// worker completes or fails it.
struct ClaimedRequestGuard {
    entry: Arc<EndpointEntry>,
    request_id: String,
    expected_usd: f64,
    settlement: Option<ResponseSettlement>,
}

impl Drop for ClaimedRequestGuard {
    fn drop(&mut self) {
        if self.entry.queue.abandon(&self.request_id).is_some() && self.settlement.is_none() {
            self.entry.release(self.expected_usd);
        }
    }
}

#[derive(Default)]
struct Earnings {
    earned_micro: u64,
    reserved_micro: u64,
    closed: bool,
}

/// One seller's endpoint.
pub struct EndpointEntry {
    pub id: String,
    pub owner: String,
    token_hash: [u8; 32],
    pub queue: Arc<EndpointQueue>,
    live: RwLock<Arc<Live>>,
    /// Session channels outlive pricing generations; see [`SessionStores`].
    session_stores: SessionStores,
    /// Stop taking requests once this much has been earned (micro-USD).
    earn_cap_micro: u64,
    /// Earned and temporarily reserved capacity are updated under one lock so
    /// reserve/release/settle cannot race each other across separate atomics.
    earnings: Mutex<Earnings>,
}

impl EndpointEntry {
    fn live(&self) -> Arc<Live> {
        self.live.read().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub fn earn_cap_usd(&self) -> f64 {
        self.earn_cap_micro as f64 / USD_MICRO
    }

    pub fn earned_usd(&self) -> f64 {
        self.earnings().earned_micro as f64 / USD_MICRO
    }

    pub fn pending_usd(&self) -> f64 {
        self.earnings().reserved_micro as f64 / USD_MICRO
    }

    pub fn is_closed(&self) -> bool {
        self.earnings().closed
    }

    fn earnings(&self) -> std::sync::MutexGuard<'_, Earnings> {
        self.earnings.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn micro(usd: f64) -> u64 {
        (usd.max(0.0) * USD_MICRO).round() as u64
    }

    /// Hold one request's maximum earnings against the cap. Reservations can
    /// temporarily fill the cap, but only settled earnings close the endpoint:
    /// unused per-token capacity is released when the request completes.
    fn try_reserve(&self, expected_usd: f64) -> bool {
        let mut earnings = self.earnings();
        if earnings.closed
            || earnings
                .earned_micro
                .saturating_add(earnings.reserved_micro)
                >= self.earn_cap_micro
        {
            return false;
        }
        earnings.reserved_micro = earnings
            .reserved_micro
            .saturating_add(Self::micro(expected_usd));
        true
    }

    /// A parked request went away unanswered.
    fn release(&self, expected_usd: f64) {
        let micro = Self::micro(expected_usd);
        let mut earnings = self.earnings();
        earnings.reserved_micro = earnings.reserved_micro.saturating_sub(micro);
    }

    /// An answered request: its reservation becomes what it actually earned.
    fn settle(&self, expected_usd: f64, earned_usd: f64) {
        let mut earnings = self.earnings();
        earnings.reserved_micro = earnings
            .reserved_micro
            .saturating_sub(Self::micro(expected_usd));
        earnings.earned_micro = earnings
            .earned_micro
            .saturating_add(Self::micro(earned_usd));
        if earnings.earned_micro >= self.earn_cap_micro && !earnings.closed {
            earnings.closed = true;
            tracing::info!(
                endpoint = %self.id,
                earned_usd = earnings.earned_micro as f64 / USD_MICRO,
                cap_usd = self.earn_cap_usd(),
                "sell_inference endpoint reached its earn cap; closing"
            );
        }
    }

    pub fn sale(&self) -> SellInference {
        self.live().sale.clone()
    }

    fn owns(&self, bearer: &str) -> bool {
        let hash = token_hash(bearer);
        hash.iter()
            .zip(self.token_hash.iter())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0
    }
}

/// What one answered request earned, from its pricing and the worker's
/// final event: the flat price, or the reported token usage at the model's
/// rates. Unknown usage under per-token pricing earns nothing here; the
/// gate refunds it too.
fn request_earnings(
    pricing: &SellPricing,
    model: Option<&str>,
    final_event: Option<&Value>,
) -> f64 {
    match pricing {
        SellPricing::PerRequest { usd } => *usd,
        SellPricing::PerToken { rates, max_usd } => {
            let usage = final_event.and_then(|e| e.get("usage"));
            let tokens = |key: &str| {
                usage
                    .and_then(|u| u.get(key))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0)
            };
            let rate = model
                .and_then(|m| rates.resolve(m))
                .or(rates.default)
                .or_else(|| {
                    (!rates.per_model.is_empty()).then(|| {
                        rates.per_model.values().fold(
                            TokenRate {
                                input_per_1m: 0.0,
                                output_per_1m: 0.0,
                            },
                            |highest, rate| TokenRate {
                                input_per_1m: highest.input_per_1m.max(rate.input_per_1m),
                                output_per_1m: highest.output_per_1m.max(rate.output_per_1m),
                            },
                        )
                    })
                });
            let Some(rate) = rate else { return 0.0 };
            let usd = tokens("prompt_tokens") / 1e6 * rate.input_per_1m
                + tokens("completion_tokens") / 1e6 * rate.output_per_1m;
            usd.min(*max_usd)
        }
    }
}

fn token_hash(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

fn mint_owner_token() -> String {
    let bytes: [u8; 32] = rand::random();
    format!(
        "{OWNER_TOKEN_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

// ── Wire types ───────────────────────────────────────────────────────────

/// Pricing as the tool sends it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PricingInput {
    /// `{"per_request_usd": 0.02}`
    PerRequestUsd(f64),
    /// `{"per_token": {"default": {"in": 0.1, "out": 0.3}, "models": {...}, "max_usd": 0.25}}`
    PerToken(PerTokenInput),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PerTokenInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<RateInput>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub models: std::collections::BTreeMap<String, RateInput>,
    pub max_usd: f64,
}

/// USD per 1M tokens.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub struct RateInput {
    #[serde(rename = "in")]
    pub input: f64,
    #[serde(rename = "out")]
    pub output: f64,
}

impl From<PricingInput> for SellPricing {
    fn from(input: PricingInput) -> Self {
        match input {
            PricingInput::PerRequestUsd(usd) => SellPricing::PerRequest { usd },
            PricingInput::PerToken(t) => SellPricing::PerToken {
                rates: PricingConfig {
                    default: t.default.map(TokenRate::from),
                    per_model: t
                        .models
                        .into_iter()
                        .map(|(m, r)| (m, TokenRate::from(r)))
                        .collect(),
                },
                max_usd: t.max_usd,
            },
        }
    }
}

impl From<RateInput> for TokenRate {
    fn from(r: RateInput) -> Self {
        TokenRate {
            input_per_1m: r.input,
            output_per_1m: r.output,
        }
    }
}

impl From<&SellPricing> for PricingInput {
    fn from(pricing: &SellPricing) -> Self {
        match pricing {
            SellPricing::PerRequest { usd } => PricingInput::PerRequestUsd(*usd),
            SellPricing::PerToken { rates, max_usd } => PricingInput::PerToken(PerTokenInput {
                default: rates.default.map(|r| RateInput {
                    input: r.input_per_1m,
                    output: r.output_per_1m,
                }),
                models: rates
                    .per_model
                    .iter()
                    .map(|(m, r)| {
                        (
                            m.clone(),
                            RateInput {
                                input: r.input_per_1m,
                                output: r.output_per_1m,
                            },
                        )
                    })
                    .collect(),
                max_usd: *max_usd,
            }),
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct CreateEndpoint {
    pub pricing: PricingInput,
    /// The model id the endpoint answers as.
    pub model: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    /// Payee. Defaults to the creator's connected wallet.
    #[serde(default)]
    pub recipient: Option<String>,
    #[serde(default)]
    pub currencies: Option<Vec<String>>,
    #[serde(default)]
    pub network: Option<String>,
    #[serde(default)]
    pub session_cap_usd: Option<f64>,
    /// Idle seconds before a buyer's session channel closes and settles.
    #[serde(default)]
    pub session_idle_close_secs: Option<u32>,
    /// Stop selling once this much has been earned, in USD. Required; at
    /// most [`MAX_EARN_CAP_USD`].
    pub earn_cap_usd: f64,
}

#[derive(Debug, Deserialize)]
pub struct UpdateEndpoint {
    pub pricing: PricingInput,
}

#[derive(Debug, Serialize)]
pub struct EndpointView {
    pub id: String,
    /// OpenAI-compatible base URL: point an SDK's `base_url` here.
    pub base_url: String,
    pub chat_completions_url: String,
    pub model: String,
    pub pricing: PricingInput,
    pub schemes: Vec<Scheme>,
    pub recipient: String,
    pub network: String,
    pub currencies: Vec<String>,
    pub queue: QueueDepth,
    /// Selling stops once `earned_usd` plus `pending_usd` reaches this.
    pub earn_cap_usd: f64,
    /// Earned by answered requests.
    pub earned_usd: f64,
    /// The most that admitted, unfinished requests can still earn.
    pub pending_usd: f64,
    /// The cap was reached; buyers get 410 and the worker is winding down.
    pub closed: bool,
    /// Only on creation. Whoever holds it drains the queue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_token: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct QueueDepth {
    pub waiting: usize,
    pub claimed: usize,
}

#[derive(Debug, Deserialize)]
pub struct PollQuery {
    /// Seconds to wait for a request before answering 204.
    #[serde(default)]
    pub wait: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct NextRequest {
    pub request_id: String,
    pub stream: bool,
    /// The buyer's chat-completion request.
    pub body: Value,
}

/// Chunks stay raw: they are relayed verbatim, never inspected.
#[derive(Debug, Deserialize)]
pub struct PushChunks<'a> {
    #[serde(borrow)]
    pub chunks: Vec<&'a serde_json::value::RawValue>,
}

#[derive(Debug, Deserialize, Default)]
pub struct Complete {
    /// Streaming: a final chunk, usually carrying `usage`. Non-streaming:
    /// the whole `chat.completion` object.
    #[serde(default)]
    pub event: Option<Value>,
}

#[derive(Debug, Deserialize)]
pub struct Fail {
    #[serde(default)]
    pub status: Option<u16>,
    pub message: String,
}

// ── Router ───────────────────────────────────────────────────────────────

/// Seller and buyer routes.
pub fn router(state: Arc<SellState>) -> Router {
    Router::new()
        .route(
            "/v1/endpoints",
            post(create).layer(DefaultBodyLimit::max(MAX_TERMS_BYTES)),
        )
        .route(
            "/v1/endpoints/{id}",
            get(view)
                .patch(update)
                .delete(delete)
                .layer(DefaultBodyLimit::max(MAX_TERMS_BYTES)),
        )
        .route("/v1/endpoints/{id}/queue/next", get(next_request))
        .route(
            "/v1/endpoints/{id}/requests/{request}/chunks",
            post(push_chunks).layer(DefaultBodyLimit::max(MAX_PUSH_BYTES)),
        )
        .route(
            "/v1/endpoints/{id}/requests/{request}/complete",
            post(complete),
        )
        .route("/v1/endpoints/{id}/requests/{request}/fail", post(fail))
        .route("/endpoints/{id}/{*rest}", any(dispatch))
        .layer(DefaultBodyLimit::max(MAX_REQUEST_BYTES))
        .with_state(state)
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

fn unauthorized() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "A bearer token is required.",
    )
}

fn not_found() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "endpoint_not_found",
        "No such endpoint.",
    )
}

/// The endpoint, if `headers` carry its owner token.
fn owned(state: &SellState, id: &str, headers: &HeaderMap) -> Result<Arc<EndpointEntry>, ApiError> {
    let token = bearer(headers).ok_or_else(unauthorized)?;
    let entry = state.registry.get(id).ok_or_else(not_found)?;
    if !entry.owns(token) {
        // The same answer as for a missing endpoint: a token that is not
        // the owner's learns nothing about which ids exist.
        return Err(not_found());
    }
    Ok(entry)
}

fn view_of(state: &SellState, entry: &EndpointEntry, owner_token: Option<String>) -> EndpointView {
    let sale = entry.sale();
    let (waiting, claimed) = entry.queue.depth();
    EndpointView {
        id: entry.id.clone(),
        base_url: format!("{}/{}/v1", state.public_url, sale.path_prefix()),
        chat_completions_url: format!("{}/{}", state.public_url, sale.chat_path()),
        model: sale.model.clone(),
        pricing: PricingInput::from(&sale.pricing),
        schemes: state.operator.schemes(&sale.pricing),
        recipient: sale.recipient.clone(),
        network: sale.network.clone(),
        currencies: sale.currencies.clone(),
        queue: QueueDepth { waiting, claimed },
        earn_cap_usd: entry.earn_cap_usd(),
        earned_usd: entry.earned_usd(),
        pending_usd: entry.pending_usd(),
        closed: entry.is_closed(),
        owner_token,
    }
}

fn live_for(
    state: &SellState,
    entry: &Arc<EndpointEntry>,
    sale: SellInference,
) -> Result<Arc<Live>, ApiError> {
    let backends = EndpointBackends::build_with_session_stores(
        &sale,
        &state.operator,
        &state.public_url,
        &entry.session_stores,
    )
    .map_err(|message| ApiError::bad_request("invalid_endpoint", message))?;
    let routes = Router::new()
        .route(&format!("/{}", sale.chat_path()), post(chat_completions))
        .route(&format!("/{}", sale.models_path()), get(models))
        .with_state(Arc::new(BuyerState {
            entry: Arc::downgrade(entry),
            sale: sale.clone(),
        }));
    let streaming = routes.clone().layer(middleware::from_fn_with_state(
        backends.streaming(),
        payment_middleware::<EndpointBackends>,
    ));
    let gated = routes.layer(middleware::from_fn_with_state(
        backends,
        payment_middleware::<EndpointBackends>,
    ));
    Ok(Arc::new(Live {
        sale,
        gated,
        streaming,
    }))
}

async fn create(
    State(state): State<Arc<SellState>>,
    headers: HeaderMap,
    Json(input): Json<CreateEndpoint>,
) -> Result<(StatusCode, Json<EndpointView>), ApiError> {
    let token = bearer(&headers).ok_or_else(unauthorized)?;
    let creator = state.creators.authenticate(token).await?;
    state.registry.admits(&creator.subject)?;
    if !input.earn_cap_usd.is_finite()
        || input.earn_cap_usd < MIN_EARN_CAP_USD
        || input.earn_cap_usd > MAX_EARN_CAP_USD
    {
        return Err(ApiError::bad_request(
            "invalid_earn_cap",
            format!(
                "earn_cap_usd must be between {MIN_EARN_CAP_USD} and {MAX_EARN_CAP_USD} USD, got {}",
                input.earn_cap_usd
            ),
        ));
    }
    let recipient = input.recipient.unwrap_or(creator.wallet);
    let id = uuid::Uuid::new_v4().to_string();
    let model = input.model.trim().to_string();
    let sale = SellInference {
        endpoint_id: id.clone(),
        recipient,
        network: input
            .network
            .unwrap_or_else(|| pay_core::accounts::MAINNET_NETWORK.to_string()),
        currencies: input.currencies.unwrap_or_else(|| vec!["USDC".to_string()]),
        pricing: input.pricing.into(),
        title: input.title.unwrap_or_else(|| model.clone()),
        description: input
            .description
            .unwrap_or_else(|| format!("Inference served by {model} through pay.")),
        model,
        upstream_url: String::new(),
        session_cap_usd: input.session_cap_usd.unwrap_or(1.0),
        session_idle_close_secs: input
            .session_idle_close_secs
            .unwrap_or(pay_core::sell_inference::DEFAULT_SESSION_IDLE_CLOSE_SECS),
    };
    let owner_token = mint_owner_token();
    let entry = Arc::new(EndpointEntry {
        id: id.clone(),
        owner: creator.subject,
        token_hash: token_hash(&owner_token),
        queue: Arc::default(),
        live: RwLock::new(Arc::new(Live {
            sale: sale.clone(),
            gated: Router::new(),
            streaming: Router::new(),
        })),
        session_stores: SessionStores::default(),
        earn_cap_micro: (input.earn_cap_usd * USD_MICRO).round() as u64,
        earnings: Mutex::new(Earnings::default()),
    });
    let live = live_for(&state, &entry, sale)?;
    *entry.live.write().unwrap_or_else(|p| p.into_inner()) = live;
    state.registry.insert(entry.clone())?;
    tracing::info!(endpoint = %id, owner = %entry.owner, "sell_inference endpoint created");
    Ok((
        StatusCode::CREATED,
        Json(view_of(&state, &entry, Some(owner_token))),
    ))
}

async fn view(
    State(state): State<Arc<SellState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<EndpointView>, ApiError> {
    let entry = owned(&state, &id, &headers)?;
    Ok(Json(view_of(&state, &entry, None)))
}

async fn update(
    State(state): State<Arc<SellState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<UpdateEndpoint>,
) -> Result<Json<EndpointView>, ApiError> {
    let entry = owned(&state, &id, &headers)?;
    let mut sale = entry.sale();
    sale.pricing = input.pricing.into();
    let live = live_for(&state, &entry, sale)?;
    // Requests already in flight retain this generation. Both generations
    // share the endpoint's session backends and their one lifecycle runloop.
    *entry.live.write().unwrap_or_else(|p| p.into_inner()) = live;
    tracing::info!(endpoint = %id, "sell_inference pricing updated");
    Ok(Json(view_of(&state, &entry, None)))
}

async fn delete(
    State(state): State<Arc<SellState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, ApiError> {
    owned(&state, &id, &headers)?;
    state.registry.remove(&id);
    tracing::info!(endpoint = %id, "sell_inference endpoint deleted");
    Ok(StatusCode::NO_CONTENT)
}

async fn next_request(
    State(state): State<Arc<SellState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<PollQuery>,
) -> Result<Response, ApiError> {
    let entry = owned(&state, &id, &headers)?;
    if entry.is_closed() && entry.queue.depth() == (0, 0) {
        return Err(endpoint_closed(&entry));
    }
    let wait = Duration::from_secs(query.wait.unwrap_or(30)).min(MAX_POLL_WAIT);
    let next = entry.queue.next(wait).await;
    for request in next.abandoned {
        // A streamed request's response settlement owns its reservation.
        if !request.stream {
            entry.release(request.admission.expected_usd);
        }
    }
    match next.request {
        Some(request) => {
            let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
            Ok(Json(NextRequest {
                request_id: request.id,
                stream: request.stream,
                body,
            })
            .into_response())
        }
        None => Ok(StatusCode::NO_CONTENT.into_response()),
    }
}

/// 410 for a worker or buyer of an endpoint that earned its cap.
fn endpoint_closed(entry: &EndpointEntry) -> ApiError {
    ApiError::new(
        StatusCode::GONE,
        "endpoint_closed",
        format!(
            "This endpoint reached its earn cap (${:.2} of ${:.2}) and no longer takes requests.",
            entry.earned_usd(),
            entry.earn_cap_usd()
        ),
    )
    .with_details(json!({
        "earned_usd": entry.earned_usd(),
        "earn_cap_usd": entry.earn_cap_usd(),
    }))
}

fn queue_error(error: QueueError) -> ApiError {
    match error {
        QueueError::Unknown => ApiError::new(
            StatusCode::NOT_FOUND,
            "request_not_found",
            "No claimed request with that id.",
        ),
        QueueError::Gone => ApiError::new(
            StatusCode::GONE,
            "client_gone",
            "The buyer stopped waiting; drop this request.",
        ),
        QueueError::Full => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "queue_full",
            error.to_string(),
        ),
        QueueError::Backlogged => ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "buyer_backlogged",
            error.to_string(),
        ),
        QueueError::TooLarge => ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "push_too_large",
            error.to_string(),
        ),
    }
}

async fn push_chunks(
    State(state): State<Arc<SellState>>,
    Path((id, request)): Path<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode, ApiError> {
    let entry = owned(&state, &id, &headers)?;
    let input: PushChunks<'_> = serde_json::from_slice(&body)
        .map_err(|e| ApiError::bad_request("invalid_chunks", e.to_string()))?;
    entry
        .queue
        .push(&request, &input.chunks)
        .map_err(queue_error)?;
    Ok(StatusCode::ACCEPTED)
}

async fn complete(
    State(state): State<Arc<SellState>>,
    Path((id, request)): Path<(String, String)>,
    headers: HeaderMap,
    Json(input): Json<Complete>,
) -> Result<StatusCode, ApiError> {
    let entry = owned(&state, &id, &headers)?;
    let event = input.event.clone();
    let completion = entry
        .queue
        .complete(&request, input.event)
        .map_err(queue_error)?;
    let admission = completion.admission;
    if completion.stream {
        // Enqueuing is not delivery or payment commitment. The response's
        // settlement observer still owns the earning reservation.
        return if completion.delivered {
            Ok(StatusCode::OK)
        } else {
            Err(queue_error(QueueError::Gone))
        };
    }
    if !completion.delivered {
        // The buyer left; nothing was served, so nothing is earned.
        entry.release(admission.expected_usd);
        return Err(queue_error(QueueError::Gone));
    }
    // Earnings follow what the buyer was admitted under: the pricing at
    // the time and the model they asked for, whatever the worker reports.
    let earned = request_earnings(
        &admission.pricing,
        admission.model.as_deref(),
        event.as_ref(),
    );
    entry.settle(admission.expected_usd, earned);
    Ok(StatusCode::OK)
}

async fn fail(
    State(state): State<Arc<SellState>>,
    Path((id, request)): Path<(String, String)>,
    headers: HeaderMap,
    Json(input): Json<Fail>,
) -> Result<StatusCode, ApiError> {
    let entry = owned(&state, &id, &headers)?;
    let completion = entry
        .queue
        .fail(&request, input.status.unwrap_or(502), input.message)
        .map_err(queue_error)?;
    if !completion.stream {
        entry.release(completion.admission.expected_usd);
    }
    if !completion.delivered {
        return Err(queue_error(QueueError::Gone));
    }
    Ok(StatusCode::OK)
}

// ── Buyer side ───────────────────────────────────────────────────────────

/// Hand a buyer's request to the endpoint's gated router.
async fn dispatch(
    State(state): State<Arc<SellState>>,
    Path((id, _rest)): Path<(String, String)>,
    mut req: Request,
) -> Response {
    let Some(entry) = state.registry.get(&id) else {
        return openai_error(
            StatusCode::NOT_FOUND,
            "endpoint_not_found",
            "No such endpoint.",
        );
    };
    if entry.is_closed() {
        // Before the payment gate: a closed endpoint charges nobody.
        return openai_error(
            StatusCode::GONE,
            "endpoint_closed",
            "This endpoint reached its earning cap and no longer takes requests.",
        );
    }
    let live = entry.live();
    let mut _reservation_guard = None;
    let mut streaming = false;
    if req.method() == axum::http::Method::POST
        && req.uri().path() == format!("/{}", live.sale.chat_path())
    {
        let (parts, body) = req.into_parts();
        let body = match to_bytes(body, MAX_REQUEST_BYTES).await {
            Ok(body) => body,
            Err(error) => {
                return openai_error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "request_too_large",
                    &error.to_string(),
                );
            }
        };
        let head = match ChatHead::parse(&body) {
            Ok(head) => head,
            Err(error) => {
                return openai_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    &format!("invalid request body: {error}"),
                );
            }
        };
        let admission = match admission_for(&live.sale, &head) {
            Ok(admission) => admission,
            Err(error) => {
                return openai_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_request",
                    &format!("invalid request body: {error}"),
                );
            }
        };
        streaming = head.stream;
        if !entry.try_reserve(admission.expected_usd) {
            return openai_error(
                StatusCode::GONE,
                "earn_cap_reserved",
                "This endpoint has no unreserved earning capacity right now.",
            );
        }
        let claimed = Arc::new(AtomicBool::new(false));
        _reservation_guard = Some(ReservationGuard {
            entry: entry.clone(),
            expected_usd: admission.expected_usd,
            claimed: claimed.clone(),
        });
        req = Request::from_parts(parts, Body::from(body));
        req.extensions_mut()
            .insert(ReservedAdmission { admission, claimed });
    }
    let router = if streaming {
        live.streaming.clone()
    } else {
        live.gated.clone()
    };
    match router.oneshot(req).await {
        Ok(response) => response,
        Err(never) => match never {},
    }
}

/// An error in the shape OpenAI clients parse.
fn openai_error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(json!({
            "error": { "message": message, "type": "server_error", "code": code }
        })),
    )
        .into_response()
}

async fn models(State(state): State<Arc<BuyerState>>) -> Json<Value> {
    Json(json!({
        "object": "list",
        "data": [{
            "id": state.sale.model,
            "object": "model",
            "owned_by": "pay",
        }],
    }))
}

/// The fields of a chat request read before it is paid for. Everything
/// else (`messages` above all) is skipped by the parser, never built, so an
/// unpaid body costs its own bytes and no more. Fields read as
/// `Value::get(..).and_then(Value::as_*)` would: a wrong type is absent,
/// and a repeated key keeps its last value.
#[derive(Debug, Default, PartialEq)]
struct ChatHead {
    model: Option<String>,
    stream: bool,
}

impl ChatHead {
    fn parse(body: &[u8]) -> Result<Self, serde_json::Error> {
        serde_json::from_slice(body)
    }
}

impl<'de> Deserialize<'de> for ChatHead {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Head;
        impl<'de> serde::de::Visitor<'de> for Head {
            type Value = ChatHead;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a chat completion request object")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<ChatHead, A::Error> {
                let mut head = ChatHead::default();
                while let Some(key) = map.next_key::<std::borrow::Cow<'de, str>>()? {
                    match (key.as_ref(), map.next_value::<Scalar>()?) {
                        ("model", Scalar::Str(model)) => head.model = Some(model),
                        ("model", _) => head.model = None,
                        ("stream", Scalar::Bool(stream)) => head.stream = stream,
                        ("stream", _) => head.stream = false,
                        _ => {}
                    }
                }
                Ok(head)
            }
        }
        deserializer.deserialize_map(Head)
    }
}

/// A JSON value kept only if it is a string or a bool; arrays and objects
/// are walked and dropped.
enum Scalar {
    Str(String),
    Bool(bool),
    Other,
}

impl<'de> Deserialize<'de> for Scalar {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{IgnoredAny, MapAccess, SeqAccess};
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = Scalar;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_str<E>(self, v: &str) -> Result<Scalar, E> {
                Ok(Scalar::Str(v.to_string()))
            }
            fn visit_bool<E>(self, v: bool) -> Result<Scalar, E> {
                Ok(Scalar::Bool(v))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Scalar, E> {
                Ok(Scalar::Other)
            }
            fn visit_u64<E>(self, _: u64) -> Result<Scalar, E> {
                Ok(Scalar::Other)
            }
            fn visit_f64<E>(self, _: f64) -> Result<Scalar, E> {
                Ok(Scalar::Other)
            }
            fn visit_unit<E>(self) -> Result<Scalar, E> {
                Ok(Scalar::Other)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Scalar, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Scalar::Other)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Scalar, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Scalar::Other)
            }
        }
        deserializer.deserialize_any(V)
    }
}

/// The terms a request is admitted under.
fn admission_for(sale: &SellInference, head: &ChatHead) -> Result<Admission, &'static str> {
    // The gate prices this exact model string; never let accounting resolve
    // a different rate for a whitespace variant of it.
    if head.model.as_deref().is_some_and(|m| m.trim() != m) {
        return Err("model must not have leading or trailing whitespace");
    }
    let pricing = sale.pricing.clone();
    Ok(Admission {
        expected_usd: pricing.max_usd(),
        pricing,
        model: head.model.clone(),
    })
}

fn flat_stream(stream: bool, pricing: &SellPricing) -> bool {
    stream && matches!(pricing, SellPricing::PerRequest { .. })
}

async fn chat_completions(
    State(state): State<Arc<BuyerState>>,
    reserved: Option<Extension<ReservedAdmission>>,
    body: Bytes,
) -> Response {
    let Some(entry) = state.entry.upgrade() else {
        return openai_error(
            StatusCode::GONE,
            "endpoint_deleted",
            "This endpoint is no longer available.",
        );
    };
    let head = match ChatHead::parse(&body) {
        Ok(head) => head,
        Err(e) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                &format!("request body is not JSON: {e}"),
            );
        }
    };
    let stream = head.stream;
    let admission = match reserved {
        Some(Extension(reserved)) => {
            reserved.claimed.store(true, Ordering::Release);
            reserved.admission
        }
        None => {
            let admission = match admission_for(&state.sale, &head) {
                Ok(admission) => admission,
                Err(error) => {
                    return openai_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_request",
                        &format!("invalid request body: {error}"),
                    );
                }
            };
            if !entry.try_reserve(admission.expected_usd) {
                return openai_error(
                    StatusCode::GONE,
                    "earn_cap_reserved",
                    "This endpoint has no unreserved earning capacity right now.",
                );
            }
            admission
        }
    };
    let expected_usd = admission.expected_usd;
    let completion_billed = flat_stream(stream, &admission.pricing);
    let (id, mut rx) = match entry.queue.park(body, stream, admission) {
        Ok(parked) => parked,
        Err(QueueError::Full) => {
            entry.release(expected_usd);
            return openai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "queue_full",
                "This endpoint has too many requests waiting; retry shortly.",
            );
        }
        Err(other) => {
            entry.release(expected_usd);
            return openai_error(StatusCode::BAD_GATEWAY, "queue", &other.to_string());
        }
    };

    let settlement = stream.then(|| {
        let entry = entry.clone();
        if completion_billed {
            ResponseSettlement::Completion(StreamCompletion::with_settlement_callback(
                move |paid| {
                    if paid {
                        entry.settle(expected_usd, expected_usd);
                    } else {
                        entry.release(expected_usd);
                    }
                },
            ))
        } else {
            ResponseSettlement::Metered(MeteredSettlement::with_callback(move |committed_usd| {
                entry.settle(expected_usd, committed_usd.min(expected_usd));
            }))
        }
    });
    // Own cleanup before the first await: cancellation can race with claim.
    let guard = ClaimedRequestGuard {
        entry,
        request_id: id,
        expected_usd,
        settlement,
    };
    // No answer starts until a worker takes the request.
    match tokio::time::timeout(CLAIM_TIMEOUT, rx.recv()).await {
        Ok(Some(Event::Claimed)) => {}
        Ok(Some(other)) => {
            // A worker that skips the claim event is not one of ours.
            tracing::warn!(?other, "unexpected event before claim");
            return openai_error(StatusCode::BAD_GATEWAY, "protocol", "worker protocol error");
        }
        Ok(None) | Err(_) => {
            return openai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "no_worker",
                "No worker picked up the request in time; the seller's agent may be offline.",
            );
        }
    }

    if stream {
        stream_response(rx, guard)
    } else {
        buffered_response(rx, guard).await
    }
}

async fn buffered_response(
    mut rx: mpsc::UnboundedReceiver<Event>,
    _guard: ClaimedRequestGuard,
) -> Response {
    let deadline = tokio::time::Instant::now() + RESPONSE_TIMEOUT;
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(Event::Chunk(_))) | Ok(Some(Event::Claimed)) => continue,
            Ok(Some(Event::Complete(Some(body)))) => {
                return (StatusCode::OK, Json(body)).into_response();
            }
            Ok(Some(Event::Complete(None))) => {
                return openai_error(
                    StatusCode::BAD_GATEWAY,
                    "empty_completion",
                    "The worker completed the request without a response body.",
                );
            }
            Ok(Some(Event::Fail { status, message })) => {
                let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
                return openai_error(status, "worker_failed", &message);
            }
            Ok(None) => {
                return openai_error(
                    StatusCode::BAD_GATEWAY,
                    "worker_disconnected",
                    "The worker went away before answering.",
                );
            }
            Err(_) => {
                return openai_error(
                    StatusCode::GATEWAY_TIMEOUT,
                    "timeout",
                    "The worker did not answer in time.",
                );
            }
        }
    }
}

fn sse(value: &Value) -> Bytes {
    Bytes::from(format!("data: {value}\n\n"))
}

fn stream_response(rx: mpsc::UnboundedReceiver<Event>, guard: ClaimedRequestGuard) -> Response {
    let settlement = guard.settlement.clone();
    let completion = match &settlement {
        Some(ResponseSettlement::Completion(completion)) => completion.clone(),
        _ => StreamCompletion::default(),
    };
    let signal = completion.clone();
    let done = Bytes::from_static(b"data: [DONE]\n\n");
    let frames = futures_util::stream::unfold(Some((rx, guard)), move |state| {
        let done = done.clone();
        let signal = signal.clone();
        async move {
            let (mut rx, guard) = state?;
            let (frame, next) = match tokio::time::timeout(STREAM_IDLE_TIMEOUT, rx.recv()).await {
                Ok(Some(Event::Claimed)) => (Bytes::new(), Some((rx, guard))),
                Ok(Some(Event::Chunk(frame))) => (frame.into_bytes(), Some((rx, guard))),
                Ok(Some(Event::Complete(Some(last)))) => {
                    signal.complete();
                    let mut frame = sse(&last).to_vec();
                    frame.extend_from_slice(&done);
                    (Bytes::from(frame), None)
                }
                Ok(Some(Event::Complete(None))) => {
                    signal.complete();
                    (done, None)
                },
                Ok(Some(Event::Fail { message, .. })) => (
                    sse(&json!({ "error": { "message": message, "type": "server_error", "code": "worker_failed" } })),
                    None,
                ),
                Ok(None) => (
                    sse(&json!({ "error": { "message": "The worker went away mid-stream.", "type": "server_error", "code": "worker_disconnected" } })),
                    None,
                ),
                Err(_) => (
                    sse(&json!({ "error": { "message": "The stream went quiet for too long.", "type": "server_error", "code": "timeout" } })),
                    None,
                ),
            };
            Some((Ok::<Bytes, Infallible>(frame), next))
        }
    })
    .filter(|frame: &Result<Bytes, Infallible>| {
        let keep = frame.as_ref().is_ok_and(|b| !b.is_empty());
        async move { keep }
    });
    let mut response = Response::new(Body::from_stream(frames));
    match settlement {
        Some(ResponseSettlement::Metered(metered)) => {
            response.extensions_mut().insert(metered);
        }
        _ => {
            response.extensions_mut().insert(completion);
        }
    }
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    response
}

use axum::http::HeaderName;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::http::{Method, Request};

    const CREATOR_WALLET: &str = "7xKXtg2CW87d97TXJSDpbD5jBkheTqA83TZRuJosgAsU";
    const SECRET: &str = "0123456789abcdef0123456789abcdef0123456789abcdef";

    struct FixedCreators;

    #[async_trait::async_trait]
    impl CreatorAuth for FixedCreators {
        async fn authenticate(&self, bearer: &str) -> Result<Creator, CreatorError> {
            match bearer {
                "creator" => Ok(Creator {
                    subject: "sub_creator".into(),
                    wallet: CREATOR_WALLET.into(),
                }),
                "guest" => Err(CreatorError::NoWallet),
                _ => Err(CreatorError::Unauthenticated),
            }
        }
    }

    fn operator() -> Arc<Operator> {
        let sk = ed25519_dalek::SigningKey::from_bytes(&[5u8; 32]);
        let mut keypair = [0u8; 64];
        keypair[..32].copy_from_slice(sk.as_bytes());
        keypair[32..].copy_from_slice(sk.verifying_key().as_bytes());
        let signer = pay_kit::solana_keychain::MemorySigner::from_bytes(&keypair).unwrap();
        let operator = Operator::new(Arc::new(signer), "http://127.0.0.1:1", SECRET)
            .with_batch_store(Arc::new(pay_kit::core::store::MemoryChannelStore::new()));
        // No RPC in tests: challenges read this cached blockhash.
        operator
            .blockhashes
            .set("11111111111111111111111111111111".into(), 1_000, 1);
        Arc::new(operator)
    }

    fn state() -> Arc<SellState> {
        Arc::new(SellState::new(
            operator(),
            "https://connect.test/",
            Arc::new(FixedCreators),
        ))
    }

    async fn send(
        app: &Router,
        method: Method,
        path: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "connect.test")
            .header(header::ACCEPT, "application/json");
        if let Some(bearer) = bearer {
            req = req.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
        }
        let req = match body {
            Some(body) => req
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
            None => req.body(Body::empty()).unwrap(),
        };
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
        // Extractor rejections are plain text; keep them readable in asserts.
        let json = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, headers, json)
    }

    fn per_request(usd: f64) -> Value {
        json!({ "pricing": { "per_request_usd": usd }, "model": "agent", "network": "devnet",
                "earn_cap_usd": 1.0 })
    }

    async fn create_endpoint(app: &Router, body: Value) -> (String, String) {
        let (status, _, view) = send(
            app,
            Method::POST,
            "/v1/endpoints",
            Some("creator"),
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{view}");
        (
            view["id"].as_str().unwrap().to_string(),
            view["owner_token"].as_str().unwrap().to_string(),
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn creating_needs_a_creator_and_hands_back_the_owner_token_once() {
        let state = state();
        let app = router(state.clone());

        let (status, _, body) = send(
            &app,
            Method::POST,
            "/v1/endpoints",
            None,
            Some(per_request(0.02)),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        let (status, _, body) = send(
            &app,
            Method::POST,
            "/v1/endpoints",
            Some("stranger"),
            Some(per_request(0.02)),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

        // A guest holds no endpoint slot, even naming a payee.
        let mut guest = per_request(0.02);
        guest["recipient"] = json!(CREATOR_WALLET);
        let (status, _, body) = send(
            &app,
            Method::POST,
            "/v1/endpoints",
            Some("guest"),
            Some(guest),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "wallet_required");
        assert!(state.registry.is_empty());

        let (status, _, view) = send(
            &app,
            Method::POST,
            "/v1/endpoints",
            Some("creator"),
            Some(per_request(0.02)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{view}");
        let id = view["id"].as_str().unwrap();
        assert_eq!(
            view["base_url"],
            format!("https://connect.test/endpoints/{id}/v1")
        );
        assert_eq!(view["model"], "agent");
        assert_eq!(
            view["recipient"], CREATOR_WALLET,
            "the creator's wallet is the default payee"
        );
        assert_eq!(view["currencies"], json!(["USDC"]));
        assert_eq!(view["pricing"], json!({ "per_request_usd": 0.02 }));
        assert_eq!(
            view["schemes"],
            json!(["mpp-session", "x402-upto", "x402-batch-settlement"])
        );
        let token = view["owner_token"].as_str().unwrap();
        assert!(token.starts_with("pso_"), "{token}");
        assert_eq!(state.registry.len(), 1);

        // The token is shown once; later views omit it.
        let (status, _, again) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}"),
            Some(token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(again.get("owner_token").is_none());
        assert_eq!(again["queue"], json!({ "waiting": 0, "claimed": 0 }));

        // Anything but the owner token sees no endpoint at all.
        let (status, _, _) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}"),
            Some("pso_x"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_buyer_without_payment_is_challenged_and_the_model_list_is_free() {
        let state = state();
        let app = router(state.clone());
        let (id, _) = create_endpoint(&app, per_request(0.02)).await;

        let (status, headers, body) = send(
            &app,
            Method::POST,
            &format!("/endpoints/{id}/v1/chat/completions"),
            None,
            Some(json!({ "model": "agent", "messages": [] })),
        )
        .await;
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{body}");
        assert_eq!(
            state.registry.get(&id).unwrap().pending_usd(),
            0.0,
            "a rejected payment challenge must release its pre-gate reservation"
        );
        let www: Vec<&str> = headers
            .get_all(header::WWW_AUTHENTICATE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert!(
            www.iter().any(|v| v.contains("intent=\"session\"")),
            "{www:?}"
        );
        assert!(!www.iter().any(|v| v.contains("intent=\"charge\"")));
        // x402 upto challenges from the cached blockhash. Batch-settlement
        // needs RPC for its challenge and is absent offline; the backends
        // test covers that it is built and wired.
        assert_eq!(
            headers
                .get_all(pay_kit::x402::PAYMENT_REQUIRED_HEADER)
                .iter()
                .count(),
            1,
            "x402 upto"
        );

        let (status, _, models) = send(
            &app,
            Method::GET,
            &format!("/endpoints/{id}/v1/models"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{models}");
        assert_eq!(models["data"][0]["id"], "agent");

        let (status, _, body) = send(
            &app,
            Method::POST,
            "/endpoints/nope/v1/chat/completions",
            None,
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], "endpoint_not_found");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn streaming_buyers_are_challenged_only_for_channel_modes() {
        for token_priced in [false, true] {
            let state = state();
            let app = router(state.clone());
            let mut creation = per_request(0.02);
            if token_priced {
                creation["pricing"] =
                    json!({"per_token":{"default":{"in":1.0,"out":3.0},"max_usd":0.25}});
            }
            let (id, _) = create_endpoint(&app, creation).await;
            let (status, headers, _) = send(
                &app,
                Method::POST,
                &format!("/endpoints/{id}/v1/chat/completions"),
                None,
                Some(json!({"model":"agent","stream":true,"messages":[]})),
            )
            .await;
            assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
            assert!(
                headers
                    .get_all(header::WWW_AUTHENTICATE)
                    .iter()
                    .any(|value| value.to_str().unwrap().contains("intent=\"session\""))
            );
            // Batch's opening challenge requires RPC, unavailable in this fixture.
            // Upto has a cached blockhash, so any x402 challenge here would reveal
            // accidentally retaining that non-streaming scheme.
            assert!(!headers.contains_key(pay_kit::x402::PAYMENT_REQUIRED_HEADER));
            assert_eq!(state.registry.get(&id).unwrap().queue.depth(), (0, 0));
            assert_eq!(state.registry.get(&id).unwrap().pending_usd(), 0.0);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn whitespace_padded_model_is_refused_before_admission() {
        let state = state();
        let app = router(state.clone());
        let (id, token) = create_endpoint(
            &app,
            json!({
                "pricing": { "per_token": {
                    "default": { "in": 1.0, "out": 1.0 },
                    "models": { "fast": { "in": 0.1, "out": 0.1 } },
                    "max_usd": 0.25 } },
                "model": "agent",
                "network": "devnet",
                "earn_cap_usd": 0.25
            }),
        )
        .await;

        let response = buyer(&state, &id, json!({ "model": " fast ", "messages": [] })).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let entry = state.registry.get(&id).unwrap();
        assert_eq!(entry.queue.depth(), (0, 0));
        assert_eq!(entry.pending_usd(), 0.0);
        let (_, _, view) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(view["earned_usd"], 0.0);
        assert_eq!(view["closed"], false);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repricing_per_token_narrows_the_schemes_to_metered_ones() {
        let app = router(state());
        let (id, token) = create_endpoint(&app, per_request(0.02)).await;

        let (status, _, view) = send(
            &app,
            Method::PATCH,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            Some(json!({ "pricing": { "per_token": {
                "default": { "in": 0.1, "out": 0.3 },
                "models": { "agent": { "in": 0.2, "out": 0.6 } },
                "max_usd": 0.25 } } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{view}");
        assert_eq!(view["schemes"], json!(["mpp-session", "x402-upto"]));
        assert_eq!(view["pricing"]["per_token"]["max_usd"], 0.25);
        assert_eq!(view["pricing"]["per_token"]["models"]["agent"]["out"], 0.6);

        let (status, headers, _) = send(
            &app,
            Method::POST,
            &format!("/endpoints/{id}/v1/chat/completions"),
            None,
            Some(json!({ "model": "agent", "messages": [] })),
        )
        .await;
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED);
        assert_eq!(headers.get_all(header::WWW_AUTHENTICATE).iter().count(), 1);
        assert_eq!(
            headers
                .get_all(pay_kit::x402::PAYMENT_REQUIRED_HEADER)
                .iter()
                .count(),
            1
        );

        // A price that cannot be billed is refused and the old one stays.
        let (status, _, body) = send(
            &app,
            Method::PATCH,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            Some(json!({ "pricing": { "per_request_usd": 0.0 } })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "invalid_endpoint");
        let (_, _, view) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(view["schemes"], json!(["mpp-session", "x402-upto"]));
    }

    /// A paid buyer's request, as the gate would hand it to the handler.
    fn buyer(state: &SellState, id: &str, body: Value) -> impl Future<Output = Response> + use<> {
        let entry = state.registry.get(id).unwrap();
        let sale = entry.sale();
        chat_completions(
            State(Arc::new(BuyerState {
                entry: Arc::downgrade(&entry),
                sale,
            })),
            None,
            Bytes::from(body.to_string()),
        )
    }

    use std::future::Future;

    struct PaidBatchSeller {
        state: Arc<SellState>,
        worker: Router,
        buyer: Router,
        id: String,
        token: String,
        payment: String,
        channel: String,
        store: Arc<dyn pay_kit::core::store::ChannelStore>,
    }

    impl PaidBatchSeller {
        async fn new() -> Self {
            Self::with_cap(1.0).await
        }

        async fn with_cap(cap: f64) -> Self {
            use ed25519_dalek::Signer;
            use pay_core::PaymentState;
            use pay_kit::core::payment_channels as pc;
            use pay_kit::x402::batch_settlement::{
                BatchChannelConfig, BatchPayload, BatchPaymentPayload, BatchVoucher,
                VOUCHER_EXPIRES_AT, derive_channel_id,
            };
            let state = state();
            let worker = router(state.clone());
            let mut creation = per_request(0.02);
            creation["earn_cap_usd"] = json!(cap);
            let (id, token) = create_endpoint(&worker, creation).await;
            let entry = state.registry.get(&id).unwrap();
            let sale = entry.sale();
            let backends =
                EndpointBackends::build(&sale, &state.operator, &state.public_url).unwrap();
            let batch = backends.x402_batch().unwrap();
            let requirements = batch.requirements("0.02").unwrap();
            let key = ed25519_dalek::SigningKey::from_bytes(&[22; 32]);
            let payer = bs58::encode(key.verifying_key().as_bytes()).into_string();
            let config = BatchChannelConfig {
                payer: payer.clone(),
                payer_authorizer: payer.clone(),
                receiver: requirements.pay_to.clone(),
                receiver_authorizer: requirements.extra.receiver_authorizer.clone(),
                token: requirements.asset.clone(),
                withdraw_delay: requirements.extra.withdraw_delay,
                salt: "42".into(),
                open_slot: 341_000_000,
                voucher_signer: None,
            };
            let channel =
                derive_channel_id(&config, &state.operator.pubkey(), &pc::default_program_id())
                    .unwrap();
            let signature =
                key.sign(&pc::voucher_message_bytes(&channel, 20_000, VOUCHER_EXPIRES_AT).unwrap());
            let payload = BatchPaymentPayload {
                x402_version: 2,
                accepted: requirements,
                payload: BatchPayload::Voucher {
                    channel_config: config.clone(),
                    voucher: BatchVoucher {
                        channel_id: channel.to_string(),
                        max_claimable_amount: "20000".into(),
                        expires_at: VOUCHER_EXPIRES_AT,
                        signature: bs58::encode(signature.to_bytes()).into_string(),
                    },
                },
            };
            let payment = base64::engine::general_purpose::STANDARD
                .encode(serde_json::to_vec(&payload).unwrap());
            let store = batch.store().clone();
            let mut record: pay_kit::core::store::ChannelState = serde_json::from_value(json!({
                "channel_id": channel.to_string(),
                "authorized_signer": payer, "payer": config.payer,
                "deposit": 1_000_000, "cumulative": 0, "sealed": false,
                "open_slot": config.open_slot, "voucher_signer": "client",
            }))
            .unwrap();
            // Admission needs this deployment's binding and a fresh
            // observation of the open channel in place of a chain read.
            record.set_binding(&batch.binding());
            record.set_grace_period(config.withdraw_delay);
            record.record_onchain_observation(
                pay_kit::core::store::OnchainObservation {
                    slot: None,
                    lifecycle: pay_kit::core::store::ObservedLifecycle::Open,
                },
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
            );
            store
                .put_channel(&channel.to_string(), record)
                .await
                .unwrap();
            let buyer = Router::new()
                .route(&format!("/{}", sale.chat_path()), post(chat_completions))
                .layer(middleware::from_fn_with_state(
                    backends,
                    payment_middleware::<EndpointBackends>,
                ))
                .with_state(Arc::new(BuyerState {
                    entry: Arc::downgrade(&entry),
                    sale,
                }));
            Self {
                state,
                worker,
                buyer,
                id,
                token,
                payment,
                channel: channel.to_string(),
                store,
            }
        }

        fn request(&self) -> Request<Body> {
            Request::builder()
                .method(Method::POST)
                .uri(format!("/endpoints/{}/v1/chat/completions", self.id))
                .header(pay_kit::x402::PAYMENT_SIGNATURE_HEADER, &self.payment)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({"model":"agent","stream":true,"messages":[]}).to_string(),
                ))
                .unwrap()
        }

        async fn channel_state(&self) -> pay_kit::core::store::ChannelState {
            self.store
                .get_channel(&self.channel)
                .await
                .unwrap()
                .unwrap()
        }

        async fn start(&self) -> (Response, String) {
            let buyer = tokio::spawn(self.buyer.clone().oneshot(self.request()));
            let (_, _, next) = send(
                &self.worker,
                Method::GET,
                &format!("/v1/endpoints/{}/queue/next?wait=5", self.id),
                Some(&self.token),
                None,
            )
            .await;
            let response = tokio::time::timeout(Duration::from_secs(1), buyer)
                .await
                .expect("headers must arrive without waiting for completion")
                .unwrap()
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            (response, next["request_id"].as_str().unwrap().to_string())
        }

        async fn event(&self, rid: &str, event: &str, body: Value) {
            let (status, _, result) = send(
                &self.worker,
                Method::POST,
                &format!("/v1/endpoints/{}/requests/{rid}/{event}", self.id),
                Some(&self.token),
                Some(body),
            )
            .await;
            assert!(status.is_success(), "{status}: {result}");
        }

        async fn released(&self) {
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    if self.channel_state().await.pending_deliveries.is_empty() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("cancelled reservation must be released");
            assert_eq!(self.channel_state().await.cumulative, 0);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queued_flat_completion_does_not_earn_without_payment_commit() {
        let fixture = PaidBatchSeller::with_cap(0.02).await;
        let (response, rid) = fixture.start().await;
        let mut body = response.into_body().into_data_stream();
        fixture
            .event(
                &rid,
                "chunks",
                json!({"chunks":[{"choices":[{"delta":{"content":"partial"}}]}]}),
            )
            .await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), body.next())
                .await
                .is_err(),
            "an uncharged prefix is held"
        );
        fixture.event(&rid, "complete", json!({})).await;
        let entry = fixture.state.registry.get(&fixture.id).unwrap();
        assert_eq!(entry.earned_usd(), 0.0, "enqueue is not payment settlement");
        assert_eq!(entry.pending_usd(), 0.02);
        drop(body);
        fixture.released().await;
        assert_eq!(entry.earned_usd(), 0.0);
        assert_eq!(entry.pending_usd(), 0.0);
        assert!(!entry.is_closed());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_flat_commit_does_not_earn_or_release_another_reservation() {
        let fixture = PaidBatchSeller::new().await;
        let (response, rid) = fixture.start().await;
        let entry = fixture.state.registry.get(&fixture.id).unwrap();
        assert!(
            entry.try_reserve(0.03),
            "a separate buyer also reserves capacity"
        );
        fixture
            .store
            .update_channel(
                &fixture.channel,
                Box::new(|state| {
                    let mut state = state.unwrap();
                    state.sealed = true; // A concurrent channel close makes commitment fail.
                    Ok(state)
                }),
            )
            .await
            .unwrap();
        fixture.event(&rid, "complete", json!({})).await;
        assert_eq!(entry.earned_usd(), 0.0);
        assert_eq!(entry.pending_usd(), 0.05);
        assert!(to_bytes(response.into_body(), 1024).await.is_err());
        assert_eq!(fixture.channel_state().await.cumulative, 0);
        assert_eq!(entry.earned_usd(), 0.0);
        assert_eq!(
            entry.pending_usd(),
            0.03,
            "only this request releases its reservation"
        );
        assert!(!entry.is_closed());
        entry.release(0.03);
        assert_eq!(entry.pending_usd(), 0.0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn signed_batch_stream_is_held_until_completion_and_a_replay_is_not_charged_twice() {
        let fixture = PaidBatchSeller::new().await;
        let (response, rid) = fixture.start().await;
        assert!(
            !response
                .headers()
                .contains_key(pay_kit::x402::PAYMENT_RESPONSE_HEADER)
        );
        let mut body = response.into_body().into_data_stream();
        fixture
            .event(
                &rid,
                "chunks",
                json!({"chunks":[{"choices":[{"delta":{"content":"live"}}]}]}),
            )
            .await;
        // A buyer cannot read an uncharged prefix and disconnect.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), body.next())
                .await
                .is_err(),
            "partial output is held until the charge commits"
        );
        assert_eq!(
            fixture.channel_state().await.cumulative,
            0,
            "partial answer is not a flat completion"
        );
        fixture.event(&rid, "complete", json!({})).await;
        let first = body.next().await.unwrap().unwrap();
        assert!(String::from_utf8_lossy(&first).contains("live"));
        let last = body.next().await.unwrap().unwrap();
        assert_eq!(last, "data: [DONE]\n\n");
        assert_eq!(
            fixture.channel_state().await.cumulative,
            20_000,
            "commit precedes terminal success"
        );
        assert!(body.next().await.is_none());
        let replay = fixture
            .buyer
            .clone()
            .oneshot(fixture.request())
            .await
            .unwrap();
        assert_eq!(replay.status(), StatusCode::OK);
        assert!(
            replay
                .headers()
                .contains_key(pay_kit::x402::PAYMENT_RESPONSE_HEADER)
        );
        // A replay returns its payment result, never the paid body: the
        // voucher that unlocks it is public once a claim discloses it.
        let replay: serde_json::Value =
            serde_json::from_slice(&to_bytes(replay.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(replay["status"], "already_settled");
        assert!(!replay.to_string().contains("live"));
        assert_eq!(fixture.channel_state().await.cumulative, 20_000);
        let entry = fixture.state.registry.get(&fixture.id).unwrap();
        assert_eq!(
            entry.earned_usd(),
            0.02,
            "replay must not credit earnings twice"
        );
        assert_eq!(entry.pending_usd(), 0.0);
        assert_eq!(
            fixture
                .state
                .registry
                .get(&fixture.id)
                .unwrap()
                .queue
                .depth(),
            (0, 0)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn signed_batch_partial_failure_and_dropped_stream_release_for_retry() {
        for fail in [true, false] {
            let fixture = PaidBatchSeller::new().await;
            let (response, rid) = fixture.start().await;
            let entry = fixture.state.registry.get(&fixture.id).unwrap();
            assert!(entry.try_reserve(0.03));
            let mut body = response.into_body().into_data_stream();
            fixture
                .event(
                    &rid,
                    "chunks",
                    json!({"chunks":[{"choices":[{"delta":{"content":"partial"}}]}]}),
                )
                .await;
            assert!(
                tokio::time::timeout(Duration::from_millis(50), body.next())
                    .await
                    .is_err()
            );
            if fail {
                fixture
                    .event(&rid, "fail", json!({"message":"failed after text"}))
                    .await;
                // The worker's own failure answer is released uncharged.
                assert!(body.next().await.unwrap().is_ok());
                assert!(
                    String::from_utf8_lossy(&body.next().await.unwrap().unwrap())
                        .contains("worker_failed")
                );
                assert!(body.next().await.is_none());
            }
            drop(body);
            fixture.released().await;
            assert_eq!(
                entry.pending_usd(),
                0.03,
                "failure/drop cannot release another buyer's capacity"
            );
            assert_eq!(entry.earned_usd(), 0.0);
            entry.release(0.03);
            // Identical signed voucher is usable again, not a replay/duplicate.
            let (retry, rid) = fixture.start().await;
            fixture
                .event(&rid, "fail", json!({"message":"end retry"}))
                .await;
            to_bytes(retry.into_body(), 1024).await.unwrap();
            fixture.released().await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn signed_batch_cancellation_before_claim_releases_authorization() {
        let fixture = PaidBatchSeller::new().await;
        let buyer = tokio::spawn(fixture.buyer.clone().oneshot(fixture.request()));
        tokio::time::timeout(Duration::from_secs(1), async {
            while fixture
                .state
                .registry
                .get(&fixture.id)
                .unwrap()
                .queue
                .depth()
                .0
                == 0
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        buyer.abort();
        assert!(buyer.await.unwrap_err().is_cancelled());
        fixture.released().await;
        let (retry, rid) = fixture.start().await;
        fixture
            .event(&rid, "fail", json!({"message":"end retry"}))
            .await;
        to_bytes(retry.into_body(), 1024).await.unwrap();
        fixture.released().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn signed_batch_stream_failure_is_uncharged_and_retryable() {
        let fixture = PaidBatchSeller::new().await;
        let buyer = tokio::spawn(fixture.buyer.clone().oneshot(fixture.request()));
        let (_, _, next) = send(
            &fixture.worker,
            Method::GET,
            &format!("/v1/endpoints/{}/queue/next?wait=5", fixture.id),
            Some(&fixture.token),
            None,
        )
        .await;
        let rid = next["request_id"].as_str().unwrap();
        let response = buyer.await.unwrap().unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            fixture.channel_state().await.cumulative,
            0,
            "claim is not billable completion"
        );
        send(
            &fixture.worker,
            Method::POST,
            &format!("/v1/endpoints/{}/requests/{rid}/fail", fixture.id),
            Some(&fixture.token),
            Some(json!({"message":"worker failed"})),
        )
        .await;
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        assert!(String::from_utf8_lossy(&body).contains("worker_failed"));
        let saved = fixture.channel_state().await;
        assert_eq!(saved.cumulative, 0);
        assert!(saved.pending_deliveries.is_empty());
        assert_eq!(
            fixture
                .state
                .registry
                .get(&fixture.id)
                .unwrap()
                .queue
                .depth(),
            (0, 0)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn seller_sse_and_json_have_the_same_upto_token_charge() {
        use pay_core::sell_inference::RESPONSE_BODY_LIMIT;
        use pay_core::server::metering::{
            RequestProperties, UptoSettlementPlan, upto_actual_amount_from_response,
        };

        for stream in [false, true] {
            let state = state();
            let app = router(state.clone());
            let mut creation = per_request(0.02);
            creation["pricing"] = json!({ "per_token": {
                "default": { "in": 1.0, "out": 3.0 }, "max_usd": 0.25
            } });
            let (id, token) = create_endpoint(&app, creation).await;
            let buyer = tokio::spawn(buyer(
                &state,
                &id,
                json!({ "model": "agent", "stream": stream, "messages": [] }),
            ));
            let (_, _, next) = send(
                &app,
                Method::GET,
                &format!("/v1/endpoints/{id}/queue/next?wait=5"),
                Some(&token),
                None,
            )
            .await;
            let rid = next["request_id"].as_str().unwrap();
            let completion = json!({
                "model": "agent", "choices": [],
                "usage": { "prompt_tokens": 10_000, "completion_tokens": 10_000 }
            });
            let (status, _, result) = send(
                &app,
                Method::POST,
                &format!("/v1/endpoints/{id}/requests/{rid}/complete"),
                Some(&token),
                Some(json!({ "event": completion })),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{result}");
            let response = buyer.await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let (parts, body) = response.into_parts();
            let body = to_bytes(body, RESPONSE_BODY_LIMIT).await.unwrap();
            let api = state.registry.get(&id).unwrap().sale().api_spec();
            let plan = UptoSettlementPlan {
                metering: api
                    .endpoints
                    .iter()
                    .find_map(|endpoint| endpoint.metering.clone())
                    .unwrap(),
                variant_hint: Some("agent".into()),
                request_properties: RequestProperties::default(),
                ceiling_usd: 0.25,
                inferred_usage: None,
            };
            assert_eq!(
                upto_actual_amount_from_response(&plan, 250_000, &parts.headers, Some(&body))
                    .unwrap()
                    .base_units,
                40_000,
                "stream={stream}",
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_streaming_answer_is_relayed_as_sse_with_done() {
        let state = state();
        let app = router(state.clone());
        let (id, token) = create_endpoint(&app, per_request(0.02)).await;

        let request = json!({ "model": "agent", "stream": true,
            "messages": [{ "role": "user", "content": "hi" }] });
        let buyer = tokio::spawn(buyer(&state, &id, request.clone()));

        // The worker takes it.
        let (status, _, next) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}/queue/next?wait=5"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{next}");
        assert!(next["stream"].as_bool().unwrap());
        assert_eq!(next["body"], request);
        let rid = next["request_id"].as_str().unwrap();

        let chunk = |text: &str| {
            json!({ "id": "c1", "object": "chat.completion.chunk", "model": "agent",
                "choices": [{ "index": 0, "delta": { "content": text } }] })
        };
        let (status, _, _) = send(
            &app,
            Method::POST,
            &format!("/v1/endpoints/{id}/requests/{rid}/chunks"),
            Some(&token),
            Some(json!({ "chunks": [chunk("Hello"), chunk(", world")] })),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let usage = json!({ "id": "c1", "object": "chat.completion.chunk", "choices": [],
            "usage": { "prompt_tokens": 3, "completion_tokens": 2 } });
        let (status, _, _) = send(
            &app,
            Method::POST,
            &format!("/v1/endpoints/{id}/requests/{rid}/complete"),
            Some(&token),
            Some(json!({ "event": usage })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let response = buyer.await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            HeaderValue::from_static("text/event-stream")
        );
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        let events: Vec<&str> = text.split("\n\n").filter(|s| !s.is_empty()).collect();
        assert_eq!(events.len(), 4, "{text}");
        assert_eq!(events[0], format!("data: {}", chunk("Hello")));
        assert_eq!(events[1], format!("data: {}", chunk(", world")));
        assert_eq!(events[2], format!("data: {usage}"));
        assert_eq!(events[3], "data: [DONE]");

        // Once finished, the request id is gone.
        let (status, _, body) = send(
            &app,
            Method::POST,
            &format!("/v1/endpoints/{id}/requests/{rid}/chunks"),
            Some(&token),
            Some(json!({ "chunks": [] })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_buyer_that_stops_reading_backpressures_the_worker() {
        let state = state();
        let app = router(state.clone());
        let (id, token) = create_endpoint(&app, per_request(0.02)).await;
        let buyer = tokio::spawn(buyer(
            &state,
            &id,
            json!({ "model": "agent", "stream": true, "messages": [] }),
        ));
        let (_, _, next) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}/queue/next?wait=5"),
            Some(&token),
            None,
        )
        .await;
        let rid = next["request_id"].as_str().unwrap().to_string();
        let response = buyer.await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let path = format!("/v1/endpoints/{id}/requests/{rid}/chunks");
        let push = |chunks: Value| {
            send(
                &app,
                Method::POST,
                &path,
                Some(&token),
                Some(json!({ "chunks": chunks })),
            )
        };

        let chunk = json!({ "choices": [{ "delta": { "content": "x".repeat(100 * 1024) } }] });
        let mut accepted = 0;
        let status = loop {
            let (status, _, body) = push(json!([chunk])).await;
            if status != StatusCode::ACCEPTED {
                assert_eq!(body["error"], "buyer_backlogged", "{body}");
                break status;
            }
            accepted += 1;
            assert!(accepted <= 64, "pushes to an unread stream never stop");
        };
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert!(accepted * 100 * 1024 <= super::super::queue::MAX_BUFFERED_PER_REQUEST);

        // Once the buyer reads, the worker may push again.
        let mut body = response.into_body().into_data_stream();
        assert!(body.next().await.unwrap().unwrap().starts_with(b"data: "));
        assert_eq!(push(json!([chunk])).await.0, StatusCode::ACCEPTED);

        // One push is a few chunks, not megabytes of them.
        let zeros = vec![0; MAX_PUSH_BYTES / 2];
        assert_eq!(push(json!(zeros)).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_buffered_answer_is_the_completion_object_and_failures_are_errors() {
        let state = state();
        let app = router(state.clone());
        let (id, token) = create_endpoint(&app, per_request(0.02)).await;

        let buyer_task = tokio::spawn(buyer(
            &state,
            &id,
            json!({ "model": "agent", "messages": [] }),
        ));
        let (_, _, next) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}/queue/next?wait=5"),
            Some(&token),
            None,
        )
        .await;
        assert!(!next["stream"].as_bool().unwrap());
        let rid = next["request_id"].as_str().unwrap();
        let completion = json!({ "id": "x", "object": "chat.completion",
            "choices": [{ "message": { "role": "assistant", "content": "hi" } }],
            "usage": { "prompt_tokens": 1, "completion_tokens": 1 } });
        send(
            &app,
            Method::POST,
            &format!("/v1/endpoints/{id}/requests/{rid}/complete"),
            Some(&token),
            Some(json!({ "event": completion })),
        )
        .await;
        let response = buyer_task.await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), completion);

        // A worker failure becomes an OpenAI-shaped error with its status.
        let buyer_task = tokio::spawn(buyer(
            &state,
            &id,
            json!({ "model": "agent", "messages": [] }),
        ));
        let (_, _, next) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}/queue/next?wait=5"),
            Some(&token),
            None,
        )
        .await;
        let rid = next["request_id"].as_str().unwrap();
        send(
            &app,
            Method::POST,
            &format!("/v1/endpoints/{id}/requests/{rid}/fail"),
            Some(&token),
            Some(json!({ "status": 429, "message": "agent is busy" })),
        )
        .await;
        let response = buyer_task.await.unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], "worker_failed");
        assert_eq!(body["error"]["message"], "agent is busy");

        // Not JSON: refused before parking.
        let entry = state.registry.get(&id).unwrap();
        let response = chat_completions(
            State(Arc::new(BuyerState {
                sale: entry.sale(),
                entry: Arc::downgrade(&entry),
            })),
            None,
            Bytes::from_static(b"nope"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(entry.queue.depth(), (0, 0));

        // An empty poll answers 204.
        let (status, _, _) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}/queue/next?wait=0"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_removes_the_endpoint_for_everyone() {
        let state = state();
        let app = router(state.clone());
        let (id, token) = create_endpoint(&app, per_request(0.02)).await;
        let (status, _, _) = send(
            &app,
            Method::DELETE,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(state.registry.is_empty());
        let (status, _, _) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = send(
            &app,
            Method::POST,
            &format!("/endpoints/{id}/v1/chat/completions"),
            None,
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn the_chat_head_reads_model_and_stream_as_the_body_says() {
        let head = |body: &str| ChatHead::parse(body.as_bytes()).map_err(|e| e.to_string());
        for body in [
            r#"{"model":"agent","stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
            r#"{"model":"other","stream":false,"model":"agent","stream":true}"#,
            r#"{"messages":[[1,{"model":"x"}]],"model":"ag\u0065nt","stream":true}"#,
        ] {
            let value: Value = serde_json::from_str(body).unwrap();
            assert_eq!(value["model"], "agent", "{body}");
            assert_eq!(
                head(body),
                Ok(ChatHead {
                    model: Some("agent".into()),
                    stream: true,
                }),
                "{body}"
            );
        }
        for body in [
            r#"{}"#,
            r#"{"model":7,"stream":"yes"}"#,
            r#"{"model":["agent"],"stream":{"on":true}}"#,
            r#"{"model":"agent","model":null,"stream":true,"stream":1}"#,
        ] {
            assert_eq!(head(body), Ok(ChatHead::default()), "{body}");
        }
        for body in [
            "",
            "[]",
            r#"["agent",true]"#,
            r#"{"model":"agent"} x"#,
            "{\"a\":[0,]}",
        ] {
            assert!(head(body).is_err(), "{body}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn endpoint_terms_are_small_and_currencies_a_set() {
        let state = state();
        let app = router(state.clone());
        let create = |currencies: Value| {
            let mut body = per_request(0.02);
            body["currencies"] = currencies;
            send(
                &app,
                Method::POST,
                "/v1/endpoints",
                Some("creator"),
                Some(body),
            )
        };

        let (status, _, err) = create(json!(["USDC", "usdc"])).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
        assert!(err.to_string().contains("more than once"), "{err}");
        let (status, _, _) = create(json!(vec!["USDC"; 20_000])).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(state.registry.is_empty());

        let (status, _, view) = create(json!(["USDC", "USDT"])).await;
        assert_eq!(status, StatusCode::CREATED, "{view}");
        assert_eq!(view["currencies"], json!(["USDC", "USDT"]));
        let mut models = serde_json::Map::new();
        for i in 0..5_000 {
            models.insert(format!("model-{i}"), json!({ "in": 1.0, "out": 1.0 }));
        }
        let (status, _, _) = send(
            &app,
            Method::PATCH,
            &format!("/v1/endpoints/{}", view["id"].as_str().unwrap()),
            Some(view["owner_token"].as_str().unwrap()),
            Some(json!({ "pricing": { "per_token": { "models": models, "max_usd": 0.1 } } })),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_earn_cap_is_required_bounded_and_one_endpoint_per_seller() {
        let state = state();
        let app = router(state.clone());
        for (cap, needle) in [
            (json!(null), "earn_cap_usd"),
            (json!(0.0), "between"),
            (json!(5.0), "between"),
        ] {
            let mut body = per_request(0.02);
            body["earn_cap_usd"] = cap;
            let (status, _, err) = send(
                &app,
                Method::POST,
                "/v1/endpoints",
                Some("creator"),
                Some(body),
            )
            .await;
            assert!(
                status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY,
                "{status} {err}"
            );
            assert!(err.to_string().contains(needle), "{err}");
        }

        let (id, token) = create_endpoint(&app, per_request(0.02)).await;
        let (status, _, err) = send(
            &app,
            Method::POST,
            "/v1/endpoints",
            Some("creator"),
            Some(per_request(0.02)),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{err}");
        assert_eq!(err["error"], "endpoint_exists");
        assert_eq!(err["details"]["endpoint_id"], id);
        // The slot is checked before anything is built for the endpoint.
        let mut unbuildable = per_request(0.02);
        unbuildable["currencies"] = json!(["NOPE"]);
        let (status, _, err) = send(
            &app,
            Method::POST,
            "/v1/endpoints",
            Some("creator"),
            Some(unbuildable),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{err}");

        // Stopping frees the slot.
        send(
            &app,
            Method::DELETE,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            None,
        )
        .await;
        let (status, _, _) = send(
            &app,
            Method::POST,
            "/v1/endpoints",
            Some("creator"),
            Some(per_request(0.02)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    /// Every sponsored session open fronts operator rent until the channel
    /// closes; a seller cannot stretch the close or shrink the deposit.
    #[tokio::test(flavor = "multi_thread")]
    async fn session_terms_that_lock_operator_rent_are_refused() {
        let state = state();
        let app = router(state.clone());
        for (field, value) in [
            ("session_idle_close_secs", json!(2_592_000)),
            ("session_cap_usd", json!(0.000_001)),
        ] {
            let mut body = per_request(0.02);
            body[field] = value;
            let (status, _, err) = send(
                &app,
                Method::POST,
                "/v1/endpoints",
                Some("creator"),
                Some(body),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{err}");
            assert!(err.to_string().contains(field), "{err}");
        }

        let mut body = per_request(0.02);
        body["session_idle_close_secs"] = json!(3_600);
        body["session_cap_usd"] = json!(1.0);
        create_endpoint(&app, body).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reaching_the_cap_closes_the_endpoint_for_buyers_and_then_the_worker() {
        let state = state();
        let app = router(state.clone());
        let mut body = per_request(0.02);
        body["earn_cap_usd"] = json!(0.03);
        let (id, token) = create_endpoint(&app, body).await;

        let answer = |n: u32| {
            let (app, state, id, token) = (app.clone(), state.clone(), id.clone(), token.clone());
            async move {
                let buyer_task = tokio::spawn(buyer(
                    &state,
                    &id,
                    json!({ "model": "agent", "messages": [] }),
                ));
                let (_, _, next) = send(
                    &app,
                    Method::GET,
                    &format!("/v1/endpoints/{id}/queue/next?wait=5"),
                    Some(&token),
                    None,
                )
                .await;
                let rid = next["request_id"].as_str().unwrap();
                let (status, _, _) = send(
                    &app,
                    Method::POST,
                    &format!("/v1/endpoints/{id}/requests/{rid}/complete"),
                    Some(&token),
                    Some(
                        json!({ "event": { "object": "chat.completion", "choices": [], "n": n } }),
                    ),
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                buyer_task.await.unwrap()
            }
        };

        assert_eq!(answer(1).await.status(), StatusCode::OK);
        let (_, _, view) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(view["earned_usd"], 0.02);
        assert_eq!(view["closed"], false);

        // The second answer crosses the cap: the buyer in flight is served,
        // then the endpoint is closed.
        assert_eq!(answer(2).await.status(), StatusCode::OK);
        let (_, _, view) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(view["earned_usd"], 0.04);
        assert_eq!(view["closed"], true);

        // Buyers are turned away before the payment gate.
        let (status, _, body) = send(
            &app,
            Method::POST,
            &format!("/endpoints/{id}/v1/chat/completions"),
            None,
            Some(json!({ "model": "agent", "messages": [] })),
        )
        .await;
        assert_eq!(status, StatusCode::GONE, "{body}");
        assert_eq!(body["error"]["code"], "endpoint_closed");

        // The worker's next poll tells it to stop.
        let (status, _, body) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}/queue/next?wait=0"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::GONE, "{body}");
        assert_eq!(body["error"], "endpoint_closed");

        // The seller may open a new one now.
        let (status, _, _) = send(
            &app,
            Method::POST,
            "/v1/endpoints",
            Some("creator"),
            Some(per_request(0.02)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn repricing_keeps_admitted_terms() {
        let state = state();
        let app = router(state.clone());
        let (id, token) = create_endpoint(&app, per_request(0.02)).await;

        // A buyer is admitted at $0.02 and waits.
        let buyer_task = tokio::spawn(buyer(
            &state,
            &id,
            json!({ "model": "agent", "messages": [] }),
        ));
        let (_, _, next) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}/queue/next?wait=5"),
            Some(&token),
            None,
        )
        .await;
        let rid = next["request_id"].as_str().unwrap().to_string();
        let (_, _, view) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(
            view["pending_usd"], 0.02,
            "admitted work is held against the cap"
        );

        // The seller reprices while it waits.
        let (status, _, _) = send(
            &app,
            Method::PATCH,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            Some(json!({ "pricing": { "per_request_usd": 0.5 } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        send(
            &app,
            Method::POST,
            &format!("/v1/endpoints/{id}/requests/{rid}/complete"),
            Some(&token),
            Some(json!({ "event": { "object": "chat.completion", "choices": [] } })),
        )
        .await;
        assert_eq!(buyer_task.await.unwrap().status(), StatusCode::OK);
        let (_, _, view) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(
            view["earned_usd"], 0.02,
            "earned at the admitted price, not the new one"
        );
        assert_eq!(view["pending_usd"], 0.0);

        // Deleting releases the HTTP backends. Any open session lifecycle
        // remains detached until its channels finish.
        send(
            &app,
            Method::DELETE,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            None,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn gate_generation_keeps_its_price_if_repriced_before_handler_runs() {
        let state = state();
        let app = router(state.clone());
        let (id, token) = create_endpoint(&app, per_request(0.02)).await;

        // Dispatch selected the old gate, but its handler has not run yet.
        let admitted = buyer(&state, &id, json!({ "model": "agent", "messages": [] }));
        let (status, _, _) = send(
            &app,
            Method::PATCH,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            Some(json!({ "pricing": { "per_request_usd": 0.5 } })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        let buyer_task = tokio::spawn(admitted);
        let (_, _, next) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}/queue/next?wait=5"),
            Some(&token),
            None,
        )
        .await;
        let rid = next["request_id"].as_str().unwrap();
        let (_, _, view) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(view["pending_usd"], 0.02);

        send(
            &app,
            Method::POST,
            &format!("/v1/endpoints/{id}/requests/{rid}/complete"),
            Some(&token),
            Some(json!({ "event": { "object": "chat.completion", "choices": [] } })),
        )
        .await;
        assert_eq!(buyer_task.await.unwrap().status(), StatusCode::OK);
        let (_, _, view) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(view["earned_usd"], 0.02);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reserved_capacity_rejects_the_next_buyer_before_the_payment_gate() {
        let state = state();
        let app = router(state.clone());
        let mut body = per_request(0.02);
        body["earn_cap_usd"] = json!(0.02);
        let (id, token) = create_endpoint(&app, body).await;

        let first_buyer = tokio::spawn(buyer(
            &state,
            &id,
            json!({ "model": "agent", "messages": [] }),
        ));
        for _ in 0..100 {
            if state.registry.get(&id).unwrap().pending_usd() == 0.02 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        let (status, headers, response) = send(
            &app,
            Method::POST,
            &format!("/endpoints/{id}/v1/chat/completions"),
            None,
            Some(json!({ "model": "agent", "messages": [] })),
        )
        .await;
        assert_eq!(status, StatusCode::GONE, "{response}");
        assert_eq!(response["error"]["code"], "earn_cap_reserved");
        assert!(headers.get(header::WWW_AUTHENTICATE).is_none());
        assert!(
            headers
                .get(pay_kit::x402::PAYMENT_REQUIRED_HEADER)
                .is_none()
        );

        first_buyer.abort();
        let _ = first_buyer.await;
        let (status, _, _) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}/queue/next?wait=0"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn disconnected_waiting_buyer_releases_its_cap_reservation() {
        let state = state();
        let app = router(state.clone());
        let mut body = per_request(0.02);
        body["earn_cap_usd"] = json!(0.02);
        let (id, token) = create_endpoint(&app, body).await;

        let buyer_task = tokio::spawn(buyer(
            &state,
            &id,
            json!({ "model": "agent", "messages": [] }),
        ));
        for _ in 0..100 {
            if state.registry.get(&id).unwrap().queue.depth().0 == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let entry = state.registry.get(&id).unwrap();
        assert_eq!(entry.queue.depth(), (1, 0));
        assert_eq!(entry.pending_usd(), 0.02);
        buyer_task.abort();
        let _ = buyer_task.await;

        // The worker poll discards the gone buyer and returns its admission so
        // the route can release the exact reservation.
        let (status, _, _) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}/queue/next?wait=0"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let entry = state.registry.get(&id).unwrap();
        assert_eq!(entry.pending_usd(), 0.0);
        assert!(!entry.is_closed());

        // Capacity is available to the next buyer instead of being exhausted
        // by work that was never served.
        let next_buyer = tokio::spawn(buyer(
            &state,
            &id,
            json!({ "model": "agent", "messages": [] }),
        ));
        let (status, _, next) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}/queue/next?wait=5"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let rid = next["request_id"].as_str().unwrap();
        send(
            &app,
            Method::POST,
            &format!("/v1/endpoints/{id}/requests/{rid}/fail"),
            Some(&token),
            Some(json!({ "status": 502, "message": "test cleanup" })),
        )
        .await;
        assert_eq!(next_buyer.await.unwrap().status(), StatusCode::BAD_GATEWAY);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn per_token_earnings_use_the_model_the_buyer_asked_for() {
        let state = state();
        let app = router(state.clone());
        let (id, token) = create_endpoint(
            &app,
            json!({ "pricing": { "per_token": {
                "default": { "in": 1.0, "out": 1.0 },
                "models": { "fast": { "in": 0.1, "out": 0.1 } },
                "max_usd": 0.25 } },
                "model": "agent", "network": "devnet", "earn_cap_usd": 0.25 }),
        )
        .await;
        let buyer_task = tokio::spawn(buyer(
            &state,
            &id,
            json!({ "model": "fast", "messages": [] }),
        ));
        let (_, _, next) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}/queue/next?wait=5"),
            Some(&token),
            None,
        )
        .await;
        let rid = next["request_id"].as_str().unwrap().to_string();
        let (_, _, view) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(
            view["pending_usd"], 0.25,
            "per-token work reserves its ceiling"
        );
        // The worker reports the wrong model; the buyer's request wins.
        send(
            &app,
            Method::POST,
            &format!("/v1/endpoints/{id}/requests/{rid}/complete"),
            Some(&token),
            Some(
                json!({ "event": { "object": "chat.completion", "model": "agent", "choices": [],
                "usage": { "prompt_tokens": 100_000, "completion_tokens": 100_000 } } }),
            ),
        )
        .await;
        buyer_task.await.unwrap();
        let (_, _, view) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            None,
        )
        .await;
        assert!(
            (view["earned_usd"].as_f64().unwrap() - 0.02).abs() < 1e-9,
            "{view}"
        );
        assert_eq!(view["closed"], false, "unused reservation is temporary");

        // A max-sized reservation reaching the cap did not permanently close
        // the endpoint; another request can be admitted after actual usage is
        // known and the unused reservation is released.
        let second = tokio::spawn(buyer(
            &state,
            &id,
            json!({ "model": "fast", "messages": [] }),
        ));
        let (status, _, next) = send(
            &app,
            Method::GET,
            &format!("/v1/endpoints/{id}/queue/next?wait=5"),
            Some(&token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let rid = next["request_id"].as_str().unwrap();
        send(
            &app,
            Method::POST,
            &format!("/v1/endpoints/{id}/requests/{rid}/fail"),
            Some(&token),
            Some(json!({ "status": 502, "message": "test cleanup" })),
        )
        .await;
        assert_eq!(second.await.unwrap().status(), StatusCode::BAD_GATEWAY);
    }

    #[test]
    fn unknown_models_use_componentwise_highest_rates() {
        let pricing = SellPricing::PerToken {
            rates: PricingConfig {
                default: None,
                per_model: [
                    (
                        "input".into(),
                        TokenRate {
                            input_per_1m: 9.0,
                            output_per_1m: 1.0,
                        },
                    ),
                    (
                        "output".into(),
                        TokenRate {
                            input_per_1m: 1.0,
                            output_per_1m: 9.0,
                        },
                    ),
                ]
                .into(),
            },
            max_usd: 0.25,
        };
        let usage = json!({ "usage": { "prompt_tokens": 10_000, "completion_tokens": 10_000 } });
        for model in [None, Some("unknown")] {
            assert!((request_earnings(&pricing, model, Some(&usage)) - 0.18).abs() < 1e-9);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleted_endpoints_do_not_retain_their_router() {
        let state = state();
        let app = router(state.clone());
        let (id, token) = create_endpoint(&app, per_request(0.02)).await;
        let weak = Arc::downgrade(&state.registry.get(&id).unwrap());
        let (status, _, _) = send(
            &app,
            Method::DELETE,
            &format!("/v1/endpoints/{id}"),
            Some(&token),
            None,
        )
        .await;
        assert!(status.is_success());
        assert!(weak.upgrade().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn disconnected_claimed_buyers_release_capacity() {
        for stream in [false, true] {
            let state = state();
            let app = router(state.clone());
            let (id, token) = create_endpoint(&app, per_request(0.02)).await;
            let mut response = Box::pin(buyer(
                &state,
                &id,
                json!({ "model": "agent", "messages": [], "stream": stream }),
            ));
            assert!(futures_util::poll!(response.as_mut()).is_pending());
            let (status, _, next) = send(
                &app,
                Method::GET,
                &format!("/v1/endpoints/{id}/queue/next?wait=0"),
                Some(&token),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let entry = state.registry.get(&id).unwrap();
            assert!(entry.pending_usd() > 0.0);
            if stream {
                drop(response.await);
            } else {
                // Drop before the buyer can consume the claim notification.
                drop(response);
            }
            assert_eq!(entry.pending_usd(), 0.0);
            assert!(
                entry
                    .queue
                    .abandon(next["request_id"].as_str().unwrap())
                    .is_none()
            );
        }
    }

    #[test]
    fn earnings_follow_the_pricing() {
        assert_eq!(
            request_earnings(&SellPricing::PerRequest { usd: 0.02 }, None, None),
            0.02
        );
        let per_token = SellPricing::PerToken {
            rates: PricingConfig {
                default: Some(TokenRate {
                    input_per_1m: 1.0,
                    output_per_1m: 3.0,
                }),
                per_model: [(
                    "fast".to_string(),
                    TokenRate {
                        input_per_1m: 0.5,
                        output_per_1m: 0.5,
                    },
                )]
                .into(),
            },
            max_usd: 0.25,
        };
        let big =
            json!({ "usage": { "prompt_tokens": 1_000_000, "completion_tokens": 1_000_000 } });
        assert_eq!(
            request_earnings(&per_token, None, Some(&big)),
            0.25,
            "capped"
        );
        let small = json!({ "usage": { "prompt_tokens": 10_000, "completion_tokens": 10_000 } });
        assert!((request_earnings(&per_token, None, Some(&small)) - 0.04).abs() < 1e-9);
        assert!((request_earnings(&per_token, Some("fast"), Some(&small)) - 0.01).abs() < 1e-9);
        assert_eq!(
            request_earnings(&per_token, None, None),
            0.0,
            "no usage, nothing counted"
        );
    }

    #[test]
    fn pricing_input_round_trips() {
        let input = PricingInput::PerToken(PerTokenInput {
            default: Some(RateInput {
                input: 0.1,
                output: 0.3,
            }),
            models: [(
                "m".to_string(),
                RateInput {
                    input: 1.0,
                    output: 2.0,
                },
            )]
            .into(),
            max_usd: 0.5,
        });
        let pricing: SellPricing = input.clone().into();
        assert_eq!(PricingInput::from(&pricing), input);
        let json = serde_json::to_value(&input).unwrap();
        assert_eq!(json["per_token"]["default"]["in"], 0.1);
        assert_eq!(json["per_token"]["models"]["m"]["out"], 2.0);
        let flat: PricingInput =
            serde_json::from_value(json!({ "per_request_usd": 0.02 })).unwrap();
        assert_eq!(flat, PricingInput::PerRequestUsd(0.02));
    }

    /// Per-token SSE through a real delegated MPP session gate.
    mod metered_session {
        use super::*;
        use pay_core::PaymentState;
        use pay_core::client::session::SessionHandle;
        use pay_core::server::session::{SessionMpp, test_channel_state};
        use pay_kit::core::store::{ChannelStore, MemoryChannelStore};
        use pay_kit::mpp::server::session::SessionConfig;
        use pay_kit::mpp::{SessionAuthentication, SessionVoucherSigner};
        use pay_kit::solana_keychain::{MemorySigner, TransactionSigner};
        use pay_types::metering::ApiSpec;
        use solana_pubkey::Pubkey;

        #[derive(Clone)]
        struct SessionPaymentState {
            apis: Vec<ApiSpec>,
            session: Arc<SessionMpp>,
        }

        impl PaymentState for SessionPaymentState {
            fn apis(&self) -> &[ApiSpec] {
                &self.apis
            }

            fn mpp(&self) -> Option<&pay_kit::mpp::server::Mpp> {
                None
            }

            fn session_mpp_handle(&self) -> Option<Arc<SessionMpp>> {
                Some(self.session.clone())
            }
        }

        pub(super) struct Fixture {
            pub state: Arc<SellState>,
            pub worker: Router,
            pub id: String,
            pub token: String,
            pub entry: Arc<EndpointEntry>,
            pub session: Arc<SessionMpp>,
            pub channel: String,
            buyer: Router,
            authorization: String,
        }

        impl Fixture {
            pub async fn new() -> Self {
                let state = state();
                let worker = router(state.clone());
                let (id, token) = create_endpoint(
                    &worker,
                    json!({
                        "pricing": {"per_token": {
                            "default": {"in": 1.0, "out": 3.0},
                            "max_usd": 0.25
                        }},
                        "model": "agent",
                        "network": "devnet",
                        "earn_cap_usd": 0.25
                    }),
                )
                .await;
                let entry = state.registry.get(&id).unwrap();
                let sale = entry.sale();
                let operator = &state.operator;
                let store: Arc<dyn ChannelStore> = Arc::new(MemoryChannelStore::new());
                let config = SessionConfig {
                    operator: operator.pubkey(),
                    recipient: operator.pubkey(),
                    amount: 1,
                    suggested_deposit: Some(1_000_000),
                    minimum_deposit: Some(1_000_000),
                    currency: "USDC".into(),
                    decimals: 6,
                    network: "devnet".into(),
                    voucher_signer: SessionVoucherSigner::Operator,
                    fee_payer_signer: Some(operator.signer.clone()),
                    // No chain: the seeded channel is not re-read on `use`.
                    rpc_url: None,
                    ..SessionConfig::default()
                };
                let cache = pay_kit::mpp::blockhash::BlockhashCache::new();
                cache.set("11111111111111111111111111111111".into(), 1_000, 1);
                let session = Arc::new(
                    SessionMpp::new_with_channel_store(config, SECRET, store.clone())
                        .with_blockhash_cache(cache)
                        .with_payment_channel_signer(operator.signer.clone()),
                );
                let challenge = session.challenge(None).unwrap();
                let payer = ed25519_dalek::SigningKey::from_bytes(&[17; 32]);
                let channel = Pubkey::new_unique().to_string();
                let proof =
                    SessionAuthentication::sign(challenge.id.clone(), &channel, &payer).unwrap();
                store
                    .put_channel(
                        &channel,
                        test_channel_state(
                            &channel,
                            1_000_000,
                            operator.pubkey(),
                            "operator",
                            &challenge.id,
                            bs58::encode(payer.verifying_key().as_bytes()).into_string(),
                            Some(serde_json::to_string(&proof).unwrap()),
                        ),
                    )
                    .await
                    .unwrap();
                let mut keypair = [0u8; 64];
                keypair[..32].copy_from_slice(payer.as_bytes());
                keypair[32..].copy_from_slice(payer.verifying_key().as_bytes());
                let signer: Box<dyn TransactionSigner> =
                    Box::new(MemorySigner::from_bytes(&keypair).unwrap());
                let authorization = SessionHandle::new(channel.parse().unwrap(), signer, challenge)
                    .with_authentication(proof)
                    .use_header()
                    .await
                    .unwrap();
                let buyer = Router::new()
                    .route(&format!("/{}", sale.chat_path()), post(chat_completions))
                    .layer(middleware::from_fn_with_state(
                        SessionPaymentState {
                            apis: vec![sale.api_spec()],
                            session: session.clone(),
                        },
                        payment_middleware::<SessionPaymentState>,
                    ))
                    .with_state(Arc::new(BuyerState {
                        entry: Arc::downgrade(&entry),
                        sale,
                    }));
                Self {
                    state,
                    worker,
                    id,
                    token,
                    entry,
                    session,
                    channel,
                    buyer,
                    authorization,
                }
            }

            /// Start a streamed buyer request and claim it as the worker.
            pub async fn start(&self) -> (Response, String) {
                let request = Request::builder()
                    .method(Method::POST)
                    .uri(format!("/{}", self.entry.sale().chat_path()))
                    .header(header::HOST, "connect.test")
                    .header(header::AUTHORIZATION, &self.authorization)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        json!({"model":"agent","stream":true,"messages":[]}).to_string(),
                    ))
                    .unwrap();
                let buyer = tokio::spawn(self.buyer.clone().oneshot(request));
                let (_, _, next) = self
                    .worker_call(Method::GET, "queue/next?wait=5", None)
                    .await;
                let rid = next["request_id"].as_str().unwrap().to_string();
                let response = tokio::time::timeout(Duration::from_secs(5), buyer)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                assert_eq!(
                    response.headers()[header::CONTENT_TYPE],
                    "text/event-stream"
                );
                (response, rid)
            }

            pub async fn worker_call(
                &self,
                method: Method,
                path: &str,
                body: Option<Value>,
            ) -> (StatusCode, HeaderMap, Value) {
                send(
                    &self.worker,
                    method,
                    &format!("/v1/endpoints/{}/{path}", self.id),
                    Some(&self.token),
                    body,
                )
                .await
            }

            pub fn committed(&self) -> u64 {
                self.session
                    .committed_watermark(&self.channel)
                    .unwrap_or_default()
            }

            /// Settlement runs when the response's meter drops; wait for it.
            pub async fn settled(&self) {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while self.entry.pending_usd() > 0.0 {
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the response settlement must resolve the reservation");
            }
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn unread_per_token_stream_does_not_earn_before_session_commit() {
            let fixture = Fixture::new().await;
            let (response, rid) = fixture.start().await;
            let (status, _, body) = fixture
                .worker_call(
                    Method::POST,
                    &format!("requests/{rid}/complete"),
                    Some(json!({
                        "event": {"usage": {"prompt_tokens": 250_000, "completion_tokens": 0}}
                    })),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(fixture.committed(), 0, "the buyer has not paid yet");
            assert_eq!(fixture.entry.earned_usd(), 0.0, "delivery is not payment");
            assert_eq!(fixture.entry.pending_usd(), 0.25, "the response owns it");
            assert!(!fixture.entry.is_closed());

            drop(response);
            fixture.settled().await;
            assert_eq!(fixture.entry.earned_usd(), 0.0);
            assert!(!fixture.entry.is_closed());
            assert!(
                fixture
                    .session
                    .reserve_delegated_capacity(&fixture.channel, 250_000)
                    .await
                    .unwrap()
                    .is_some()
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn cancelled_per_token_stream_earns_its_committed_prefix() {
            let fixture = Fixture::new().await;
            let (response, rid) = fixture.start().await;
            let (status, _, _) = fixture
                .worker_call(
                    Method::POST,
                    &format!("requests/{rid}/chunks"),
                    Some(json!({ "chunks": [
                        {"choices": [{"delta": {"content": "partial"}}],
                         "usage": {"prompt_tokens": 50_000, "completion_tokens": 0}}
                    ]})),
                )
                .await;
            assert_eq!(status, StatusCode::ACCEPTED);
            let mut body = response.into_body().into_data_stream();
            let first = body.next().await.unwrap().unwrap();
            assert!(first.starts_with(b"data: "));
            let committed = fixture.committed();
            assert!(committed >= 50_000, "the prefix is paid: {committed}");
            let paid_usd = committed as f64 / 1e6;

            // The buyer disconnects before the worker finishes.
            drop(body);
            fixture.settled().await;
            assert!((fixture.entry.earned_usd() - paid_usd).abs() < 1e-9);
            assert_eq!(fixture.entry.pending_usd(), 0.0);

            // The worker's late completion cannot settle it again.
            let (status, _, _) = fixture
                .worker_call(
                    Method::POST,
                    &format!("requests/{rid}/complete"),
                    Some(json!({
                        "event": {"usage": {"prompt_tokens": 250_000, "completion_tokens": 0}}
                    })),
                )
                .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
            assert!((fixture.entry.earned_usd() - paid_usd).abs() < 1e-9);
            assert!(!fixture.entry.is_closed());
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn repeated_paid_cancellations_close_the_endpoint_at_its_cap() {
            let fixture = Fixture::new().await;
            for _ in 0..5 {
                let (response, rid) = fixture.start().await;
                fixture
                    .worker_call(
                        Method::POST,
                        &format!("requests/{rid}/chunks"),
                        Some(json!({ "chunks": [
                            {"usage": {"prompt_tokens": 50_000, "completion_tokens": 0}}
                        ]})),
                    )
                    .await;
                let mut body = response.into_body().into_data_stream();
                body.next().await.unwrap().unwrap();
                drop(body);
                fixture.settled().await;
            }
            assert!((fixture.entry.earned_usd() - 0.25).abs() < 1e-9);
            assert!(
                fixture.entry.is_closed(),
                "paid prefixes count toward the cap"
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn read_per_token_stream_earns_what_the_session_committed() {
            let fixture = Fixture::new().await;
            let (response, rid) = fixture.start().await;
            let (status, _, _) = fixture
                .worker_call(
                    Method::POST,
                    &format!("requests/{rid}/complete"),
                    Some(json!({
                        "event": {"usage": {"prompt_tokens": 100_000, "completion_tokens": 0}}
                    })),
                )
                .await;
            assert_eq!(status, StatusCode::OK);
            let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            assert!(body.ends_with(b"data: [DONE]\n\n"));
            fixture.settled().await;
            assert_eq!(fixture.committed(), 100_000);
            assert!((fixture.entry.earned_usd() - 0.1).abs() < 1e-9);
            assert!(!fixture.entry.is_closed());
            assert_eq!(fixture.state.registry.len(), 1);
        }
    }
}
