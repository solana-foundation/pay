//! Tenants: who a connector session acts for, and with what.
//!
//! A tenant is an OAuth subject bound to one remote wallet: the account
//! entry, the provider that signs for it, and a spending policy.
//! [`CloudContext`] turns each MCP call into a [`CallScope`] for its tenant,
//! so pay-mcp's tools run unchanged against a per-tenant accounts store.
//!
//! Bindings live in the durable store, sealed. A stored binding never holds
//! signing credentials: the provider's operator credentials (Privy's app
//! secret and authorization key) are the same for every tenant and are
//! attached from this process's configuration when a binding is loaded, so
//! the store never holds the key that signs for every wallet.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hmac::{Hmac, Mac};
use pay_core::accounts::{Account, AccountsFile, AccountsStore, BackendKind, MAINNET_NETWORK};
use pay_core::keystore::{AuthIntent, USD_MINOR_UNITS_PER_DOLLAR};
use pay_core::remote::{CredentialSource, MemoryCredentials};
use pay_mcp::context::{CallScope, CurlReach, PayContext, ToolSurface};
use pay_mcp::policy::{MemoryLedger, PolicyGate, Reserved, SpendLedger, SpendPolicy};
use rmcp::service::{RequestContext, RoleServer};
use serde::{Deserialize, Serialize};

use crate::mcp::Tenant;
use crate::protocol::sha256_hex;
use crate::store::{Admitted, CookieKeys, Kv, StoreError, WhenFull, ZsetAdmit, millis};

/// What a fresh connector wallet may spend until its owner changes it:
/// a dollar a call, ten a day. Enough for a demo, small enough to lose.
pub const DEFAULT_POLICY: SpendPolicy = SpendPolicy {
    per_call_ceiling: Some(10_000),
    daily_cap: Some(100_000),
};

/// Account name a connector wallet carries in prompts and receipts.
pub const CONNECTOR_ACCOUNT: &str = "connector";

/// How long a wallet-link ticket handed to a guest stays valid.
pub const LINK_TTL: Duration = Duration::from_secs(30 * 60);
/// How long a claimed link or a wallet being provisioned is held. A claim
/// is released when its request ends; this bounds the wait if the process
/// dies mid-request. Privy wallet creation takes a few seconds.
const CLAIM_TTL: Duration = Duration::from_secs(60);
/// Most subjects bound to one wallet: its owner plus the guest connections
/// they linked. Real users link a handful; past this, linking is refused
/// rather than dropping a subject from the index that unbinding relies on.
const SUBJECTS_PER_WALLET: usize = 64;
/// Bindings and wallet indexes outlive any credential that uses them and
/// are refreshed on every sign-in; an abandoned one goes after a year.
const BINDING_TTL: Duration = Duration::from_secs(400 * 24 * 60 * 60);

/// Guests one browser remembers approving, newest last.
const GUESTS_PER_BROWSER: usize = 4;

/// Why a link ticket cannot be used here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkRefused {
    /// Unknown, used, being used, or expired.
    Unknown,
    /// Live, but its guest was approved in another browser: whoever sent
    /// the link would get the wallet.
    OtherBrowser,
}

/// Why a link could not be used, or the store failing.
#[derive(Debug)]
pub enum LinkError {
    Refused(LinkRefused),
    Store(StoreError),
}

impl From<StoreError> for LinkError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// Subjects minted for guests: connected, no wallet yet.
pub const GUEST_PREFIX: &str = "guest_";

pub fn is_guest(subject: &str) -> bool {
    subject.starts_with(GUEST_PREFIX)
}

/// The subject for a provider account: stable across sign-ins and
/// browsers, opaque, and not reversible to the provider's id. This is the
/// identity a tenant hangs on; the browser cookie is only a shortcut to it.
pub fn subject_for(provider_id: &str, account_identity: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(format!("{provider_id}:{account_identity}").as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("sub_{}", &hex[..32])
}

/// The upstream login session a browser or credential acts in: the
/// provider's session id (Privy's `sid`) and when the token proving it was
/// issued, in unix seconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginSession {
    pub id: String,
    pub issued_at: u64,
}

/// What a browser's signed subject cookie says: who it is and the login
/// session it was set in. A cookie never stands on its own; every approval
/// made with it is bound to, and revoked with, that session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserLogin {
    pub subject: String,
    pub session: LoginSession,
}

/// One tenant's wallet and rules.
#[derive(Clone)]
pub struct TenantRecord {
    /// OAuth subject (or static-token fingerprint) this wallet belongs to.
    pub subject: String,
    /// Account name shown in prompts and receipts.
    pub account_name: String,
    /// Remote provider id (`privy`).
    pub provider: String,
    /// Provider-side wallet id.
    pub wallet_id: String,
    /// The wallet's address.
    pub pubkey: String,
    pub policy: SpendPolicy,
    /// Wallets this tenant's payments may reach.
    pub recipients: pay_mcp::ApprovedRecipients,
}

/// Recipients a fresh connector wallet may pay: any, since a tenant has no
/// way yet to approve specific ones. Every approval names each destination.
pub const DEFAULT_RECIPIENTS: pay_mcp::ApprovedRecipients = pay_mcp::ApprovedRecipients::Any;

impl TenantRecord {
    /// The challenge-term checks every payment from this wallet passes
    /// before it is built or signed.
    pub fn payment_permissions(&self) -> pay_mcp::McpPermissions {
        pay_mcp::McpPermissions::hosted(&self.recipients)
    }

    /// The spend-ledger key: the provider wallet, not the subject, so every
    /// connection linked to one wallet shares one allowance.
    pub fn ledger_key(&self) -> String {
        format!("wallet:{}:{}", self.provider, self.wallet_id)
    }
}

/// A binding as stored: everything but the credentials.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredTenant {
    subject: String,
    account_name: String,
    provider: String,
    wallet_id: String,
    pubkey: String,
    per_call_ceiling: Option<u64>,
    daily_cap: Option<u64>,
    /// `None` for [`pay_mcp::ApprovedRecipients::Any`].
    recipients: Option<Vec<String>>,
}

impl From<&TenantRecord> for StoredTenant {
    fn from(record: &TenantRecord) -> Self {
        Self {
            subject: record.subject.clone(),
            account_name: record.account_name.clone(),
            provider: record.provider.clone(),
            wallet_id: record.wallet_id.clone(),
            pubkey: record.pubkey.clone(),
            per_call_ceiling: record.policy.per_call_ceiling,
            daily_cap: record.policy.daily_cap,
            recipients: match &record.recipients {
                pay_mcp::ApprovedRecipients::Any => None,
                pay_mcp::ApprovedRecipients::Only(keys) => {
                    Some(keys.iter().map(ToString::to_string).collect())
                }
            },
        }
    }
}

impl StoredTenant {
    fn into_record(self) -> Result<TenantRecord, StoreError> {
        let recipients = match self.recipients {
            None => pay_mcp::ApprovedRecipients::Any,
            Some(keys) => pay_mcp::ApprovedRecipients::Only(
                keys.iter()
                    .map(|key| solana_pubkey::Pubkey::from_str(key))
                    .collect::<Result<_, _>>()
                    .map_err(|_| StoreError::Corrupt)?,
            ),
        };
        Ok(TenantRecord {
            subject: self.subject,
            account_name: self.account_name,
            provider: self.provider,
            wallet_id: self.wallet_id,
            pubkey: self.pubkey,
            policy: SpendPolicy {
                per_call_ceiling: self.per_call_ceiling,
                daily_cap: self.daily_cap,
            },
            recipients,
        })
    }
}

/// A one-time ticket letting a browser attach a wallet to a subject that
/// has none: minted when a guest's tool call needs to pay, redeemed by the
/// pages app after a sign-in. Keyed by the ticket's hash; the subject's
/// live ticket is also kept, sealed, so every paying call in its lifetime
/// hands out the same link.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LinkTicket {
    subject: String,
    expires_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LiveLink {
    ticket: String,
    expires_at_ms: u64,
}

/// What a wallet has already paid out, from a record that outlives this
/// process, so a restart cannot hand out a second daily allowance.
#[async_trait::async_trait]
pub trait SpendHistory: Send + Sync {
    /// USD minor units `wallet` paid out in stablecoins during the current
    /// UTC day. An error means unavailable: binding still succeeds, with
    /// today's allowance held until a later read counts it.
    /// [`UNCOUNTABLE_SPEND`] means binding succeeds with nothing left today.
    async fn spent_today(&self, wallet: &str) -> Result<u64, String>;
}

/// What [`SpendHistory::spent_today`] answers for a wallet whose history
/// today exists but is too long to count: more than any daily cap, so the
/// wallet signs in but pays nothing more until the UTC day turns.
pub const UNCOUNTABLE_SPEND: u64 = u64::MAX;

/// A history with a fixed answer, for tests.
pub struct FixedHistory(pub u64);

#[async_trait::async_trait]
impl SpendHistory for FixedHistory {
    async fn spent_today(&self, _wallet: &str) -> Result<u64, String> {
        Ok(self.0)
    }
}

/// Every bound tenant, by subject, plus the link tickets outstanding.
pub struct TenantRegistry {
    kv: Kv,
    /// Ledger keys whose spend before this process started is accounted for.
    /// The ledger itself is per process; see [`TenantRegistry::seed_spend`].
    seeded: Mutex<HashMap<String, Seed>>,
    ledger: Arc<dyn SpendLedger>,
    cookies: CookieKeys,
    /// Served over HTTPS: cookies are `Secure` and `__Host-` prefixed, so no
    /// sibling host can set or widen them. Plain-HTTP local runs use bare names.
    secure_cookies: bool,
}

/// How a wallet's spend before this process started is accounted for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Seed {
    /// Read from its history; the in-process ledger covers the rest.
    Counted,
    /// History was unavailable: the ledger refuses every reservation, on any
    /// day, until a later read counts it.
    Held,
}

/// What [`TenantRegistry::seed_spend`] did. Neither outcome refuses the
/// binding: anyone can make a wallet's history unreadable by naming it in
/// transactions, so an unreadable history withholds spend, not sign-in.
#[must_use]
#[derive(Debug, PartialEq, Eq)]
pub enum Seeded {
    Counted,
    /// Nothing can be spent until a later sign-in reads the history.
    Held {
        why: String,
    },
}

/// An allowance reservation that is automatically released unless a wallet
/// provider actually returns a signature.
pub struct SpendReservation {
    subject: String,
    reserved: Option<Reserved>,
    ledger: Arc<dyn SpendLedger>,
    committed: bool,
}

impl SpendReservation {
    pub fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for SpendReservation {
    fn drop(&mut self) {
        if !self.committed
            && let Some(reserved) = self.reserved
        {
            self.ledger
                .release(&self.subject, reserved.day, reserved.amount);
        }
    }
}

impl Default for TenantRegistry {
    fn default() -> Self {
        Self::with_ledger(Arc::new(MemoryLedger::new()))
    }
}

fn tenant_key(subject: &str) -> String {
    format!("tenant:{subject}")
}

fn wallet_key(provider: &str, wallet_id: &str) -> String {
    format!("wallet:{}", sha256_hex(&format!("{provider}:{wallet_id}")))
}

fn link_key(ticket: &str) -> String {
    format!("link:{}", sha256_hex(ticket))
}

fn live_link_key(subject: &str) -> String {
    format!("link:subject:{subject}")
}

fn link_claim_key(ticket: &str) -> String {
    format!("link:claim:{}", sha256_hex(ticket))
}

// Only Privy sign-ins provision wallets.
#[cfg(feature = "privy")]
fn provisioning_key(subject: &str) -> String {
    format!("provisioning:{subject}")
}

impl TenantRegistry {
    /// A process-local registry, for tests.
    pub fn new() -> Self {
        Self::default()
    }

    /// A process-local registry over `ledger`, for tests.
    pub fn with_ledger(ledger: Arc<dyn SpendLedger>) -> Self {
        Self::with_store(Kv::memory(), CookieKeys::random(), ledger, true)
    }

    pub fn with_store(
        kv: Kv,
        cookies: CookieKeys,
        ledger: Arc<dyn SpendLedger>,
        secure_cookies: bool,
    ) -> Self {
        Self {
            kv,
            seeded: Mutex::default(),
            ledger,
            cookies,
            secure_cookies,
        }
    }

    /// Apply a tenant's hosted spending policy to a transaction whose amount
    /// has already been derived from its instructions, not supplied by the
    /// caller. Successful authorization reserves the amount in the ledger.
    pub fn reserve_cli_transaction(
        &self,
        tenant: &TenantRecord,
        amount_minor: u64,
    ) -> Result<SpendReservation, String> {
        let whole = amount_minor / USD_MINOR_UNITS_PER_DOLLAR;
        let fraction = amount_minor % USD_MINOR_UNITS_PER_DOLLAR;
        let amount = format!("${whole}.{fraction:04}");
        let key = tenant.ledger_key();
        // A wallet this process never counted must not spend: its ledger
        // would start at zero and hand out a second daily allowance.
        if !matches!(self.seeded.lock().unwrap().get(&key), Some(Seed::Counted)) {
            return Err("today's spend for this wallet is not counted yet; try again".to_string());
        }
        let reserved = PolicyGate::new(&key, tenant.policy, self.ledger.clone())
            .reserve(&AuthIntent::authorize_payment_details(
                &amount,
                "hosted CLI transaction",
                "connect.pay.sh",
            ))
            .map_err(|error| error.to_string())?;
        Ok(SpendReservation {
            subject: key,
            reserved,
            ledger: self.ledger.clone(),
            committed: false,
        })
    }

    /// Record what `tenant`'s wallet already spent today before this process
    /// saw it, once per wallet. The in-process ledger covers the rest.
    ///
    /// The ledger is per process: bindings outlive a process, spend counts
    /// do not. Every path that pays loads its tenant through
    /// [`TenantRegistry::load_for_payment`], which seeds first.
    pub async fn seed_spend(&self, tenant: &TenantRecord, history: &dyn SpendHistory) -> Seeded {
        let key = tenant.ledger_key();
        if matches!(self.seeded.lock().unwrap().get(&key), Some(Seed::Counted)) {
            return Seeded::Counted;
        }
        let cap = tenant.policy.daily_cap.unwrap_or(UNCOUNTABLE_SPEND);
        let read = history.spent_today(&tenant.pubkey).await;
        let mut seeded = self.seeded.lock().unwrap();
        if seeded.get(&key) == Some(&Seed::Counted) {
            return Seeded::Counted;
        }
        match read {
            Ok(mut spent) => {
                if spent == UNCOUNTABLE_SPEND {
                    // Exactly the cap: nothing more today, and a refusal that reads.
                    spent = cap;
                }
                self.ledger.count(&key, spent);
                seeded.insert(key, Seed::Counted);
                Seeded::Counted
            }
            Err(why) => {
                self.ledger.hold(&key);
                seeded.insert(key, Seed::Held);
                Seeded::Held { why }
            }
        }
    }

    /// The binding of `subject`, with today's spend counted in this process
    /// before anything can be paid from it.
    pub async fn load_for_payment(
        &self,
        subject: &str,
        history: &dyn SpendHistory,
    ) -> Result<Option<Arc<TenantRecord>>, StoreError> {
        let Some(record) = self.get(subject).await? else {
            return Ok(None);
        };
        if let Seeded::Held { why } = self.seed_spend(&record, history).await {
            tracing::warn!(error = %why, wallet = %record.pubkey, "wallet spend history unavailable; no spend until it is read");
        }
        Ok(Some(record))
    }

    fn mac_hex(&self, key: &[u8; 32], purpose: &[u8], value: &str) -> String {
        let mut mac =
            Hmac::<sha2::Sha256>::new_from_slice(key).expect("HMAC accepts a key of any size");
        mac.update(purpose);
        mac.update(&[0]);
        mac.update(value.as_bytes());
        mac.finalize()
            .into_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }

    fn sign_cookie_value(&self, purpose: &[u8], value: &str) -> String {
        format!(
            "{value}.{}",
            self.mac_hex(self.cookies.signing(), purpose, value)
        )
    }

    fn verify_cookie_value(&self, purpose: &[u8], signed: &str) -> Option<String> {
        let (value, signature) = signed.rsplit_once('.')?;
        let signature = hex_decode(signature)?;
        self.cookies.verifying().find_map(|key| {
            let mut mac = Hmac::<sha2::Sha256>::new_from_slice(key).ok()?;
            mac.update(purpose);
            mac.update(&[0]);
            mac.update(value.as_bytes());
            mac.verify_slice(&signature).ok()?;
            Some(value.to_string())
        })
    }

    /// A cookie's name as this deployment sets and reads it.
    fn cookie_name(&self, base: &str) -> String {
        cookie::name(base, self.secure_cookies)
    }

    fn set_cookie(&self, base: &str, value: &str) -> axum::http::HeaderValue {
        cookie::set(&self.cookie_name(base), value, self.secure_cookies)
    }

    /// `Set-Cookie` that deletes this browser's subject cookie.
    pub fn clear_subject_cookie(&self) -> axum::http::HeaderValue {
        cookie::clear(&self.cookie_name(cookie::SUBJECT_NAME), self.secure_cookies)
    }

    /// Read a server-authenticated browser subject. Unsigned and tampered
    /// cookies are deliberately ignored.
    pub fn subject_from_cookie(&self, headers: &axum::http::HeaderMap) -> Option<String> {
        self.login_from_cookie(headers).map(|login| login.subject)
    }

    /// Who this browser signed in as, and in which login session. Whether
    /// that session is still live is the caller's question to the store.
    pub fn login_from_cookie(&self, headers: &axum::http::HeaderMap) -> Option<BrowserLogin> {
        use base64::Engine;
        let signed = cookie::value(headers, &self.cookie_name(cookie::SUBJECT_NAME))?;
        let value = self.verify_cookie_value(b"subject", &signed)?;
        let mut parts = value.split('~');
        let (Some(subject), Some(id), Some(issued_at), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        let id = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(id)
            .ok()
            .and_then(|id| String::from_utf8(id).ok())
            .filter(|id| !id.is_empty())?;
        if subject.is_empty() || subject.len() > 128 {
            return None;
        }
        Some(BrowserLogin {
            subject: subject.to_string(),
            session: LoginSession {
                id,
                issued_at: issued_at.parse().ok()?,
            },
        })
    }

    /// Remember a browser as `subject`, signed in during `session`: the
    /// cookie can approve again only while that session is live.
    pub fn subject_cookie(&self, subject: &str, session: &LoginSession) -> axum::http::HeaderValue {
        use base64::Engine;
        let id = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&session.id);
        let value = format!("{subject}~{id}~{}", session.issued_at);
        self.set_cookie(
            cookie::SUBJECT_NAME,
            &self.sign_cookie_value(b"subject", &value),
        )
    }

    /// Bind link completion to the browser that deliberately opened the
    /// confirmation view. Only the ticket hash is placed in the cookie.
    pub fn link_cookie(&self, ticket: &str) -> axum::http::HeaderValue {
        let ticket_hash = sha256_hex(ticket);
        self.set_cookie(
            cookie::LINK_NAME,
            &self.sign_cookie_value(b"link", &ticket_hash),
        )
    }

    pub fn link_cookie_matches(&self, headers: &axum::http::HeaderMap, ticket: &str) -> bool {
        let Some(signed) = cookie::value(headers, &self.cookie_name(cookie::LINK_NAME)) else {
            return false;
        };
        self.verify_cookie_value(b"link", &signed).as_deref() == Some(sha256_hex(ticket).as_str())
    }

    /// The live link ticket for `subject`, minting one when it has none.
    /// The plaintext goes into the tool error; the ticket is stored by its
    /// hash, and the subject's copy is sealed.
    pub async fn live_link(&self, subject: &str) -> Result<String, StoreError> {
        assert!(!subject.is_empty());
        let now = self.kv.now();
        if let Some(live) = self.kv.read::<LiveLink>(&live_link_key(subject)).await?
            && now < live.expires_at_ms
        {
            return Ok(live.ticket);
        }
        let ticket = crate::protocol::random_token();
        let expires_at_ms = now.saturating_add(millis(LINK_TTL));
        let live = LiveLink {
            ticket: ticket.clone(),
            expires_at_ms,
        };
        // Of two concurrent mints for one subject, one wins and both hand
        // out the winner's ticket.
        if !self
            .kv
            .write_new(&live_link_key(subject), &live, expires_at_ms)
            .await?
        {
            return self
                .kv
                .read::<LiveLink>(&live_link_key(subject))
                .await?
                .map(|live| live.ticket)
                .ok_or_else(|| StoreError::Unavailable("link ticket vanished".to_string()));
        }
        let row = LinkTicket {
            subject: subject.to_string(),
            expires_at_ms,
        };
        self.kv
            .write(&link_key(&ticket), &row, expires_at_ms)
            .await?;
        Ok(ticket)
    }

    /// Remember that this browser approved guest `subject`, beside the
    /// last few guests it approved before: only this browser can later
    /// attach a wallet to that guest's connection.
    pub fn guest_cookie(
        &self,
        headers: &axum::http::HeaderMap,
        subject: &str,
    ) -> axum::http::HeaderValue {
        let mut guests = self.guests_from_cookie(headers);
        guests.retain(|guest| guest != subject);
        guests.push(subject.to_string());
        let keep = guests.len().saturating_sub(GUESTS_PER_BROWSER);
        self.set_cookie(
            cookie::GUEST_NAME,
            &self.sign_cookie_value(b"guest", &guests[keep..].join("~")),
        )
    }

    fn guests_from_cookie(&self, headers: &axum::http::HeaderMap) -> Vec<String> {
        cookie::value(headers, &self.cookie_name(cookie::GUEST_NAME))
            .and_then(|signed| self.verify_cookie_value(b"guest", &signed))
            .map(|value| value.split('~').map(str::to_string).collect())
            .unwrap_or_default()
    }

    async fn live_ticket(&self, ticket: &str) -> Result<Option<LinkTicket>, StoreError> {
        if ticket.len() > 256 {
            return Ok(None);
        }
        let row = self.kv.read::<LinkTicket>(&link_key(ticket)).await?;
        Ok(row.filter(|row| self.kv.now() < row.expires_at_ms))
    }

    /// The subject a live ticket is for, without consuming it, when this
    /// browser is the one that approved that guest.
    pub async fn peek_link(
        &self,
        ticket: &str,
        headers: &axum::http::HeaderMap,
    ) -> Result<String, LinkError> {
        let row = self
            .live_ticket(ticket)
            .await?
            .ok_or(LinkError::Refused(LinkRefused::Unknown))?;
        if self
            .kv
            .read::<String>(&link_claim_key(ticket))
            .await?
            .is_some()
        {
            return Err(LinkError::Refused(LinkRefused::Unknown));
        }
        if self.guests_from_cookie(headers).contains(&row.subject) {
            Ok(row.subject)
        } else {
            Err(LinkError::Refused(LinkRefused::OtherBrowser))
        }
    }

    /// Reserve a live ticket before external provisioning, when this
    /// browser approved its guest. Dropping the claim releases it for a
    /// retry; committing consumes it.
    pub(crate) async fn claim_link(
        &self,
        ticket: &str,
        headers: &axum::http::HeaderMap,
    ) -> Result<LinkClaim, LinkError> {
        let guests = self.guests_from_cookie(headers);
        let row = self
            .live_ticket(ticket)
            .await?
            .ok_or(LinkError::Refused(LinkRefused::Unknown))?;
        if !guests.contains(&row.subject) {
            return Err(LinkError::Refused(LinkRefused::OtherBrowser));
        }
        let held_until = self.kv.now().saturating_add(millis(CLAIM_TTL));
        if !self
            .kv
            .write_new(&link_claim_key(ticket), &row.subject, held_until)
            .await?
        {
            return Err(LinkError::Refused(LinkRefused::Unknown));
        }
        Ok(LinkClaim {
            kv: self.kv.clone(),
            ticket: ticket.to_string(),
            subject: row.subject,
            committed: false,
        })
    }

    // Only Privy sign-ins provision wallets.
    #[cfg(feature = "privy")]
    /// Reserve first-time provisioning for one stable provider subject,
    /// across every process sharing the store.
    pub(crate) async fn claim_provisioning(
        &self,
        subject: &str,
    ) -> Result<Option<ProvisioningClaim>, StoreError> {
        let held_until = self.kv.now().saturating_add(millis(CLAIM_TTL));
        let key = provisioning_key(subject);
        if !self
            .kv
            .write_new(&key, &subject.to_string(), held_until)
            .await?
        {
            return Ok(None);
        }
        Ok(Some(ProvisioningClaim {
            kv: self.kv.clone(),
            key,
        }))
    }

    /// Bind (or rebind) a subject to a wallet. Refused when the wallet
    /// already carries [`SUBJECTS_PER_WALLET`] subjects.
    pub async fn bind(&self, record: TenantRecord) -> Result<(), StoreError> {
        let expires_at = self.kv.now().saturating_add(millis(BINDING_TTL));
        let previous = self.get(&record.subject).await?;
        let admitted = self
            .kv
            .backend()
            .zset_admit(ZsetAdmit {
                key: &wallet_key(&record.provider, &record.wallet_id),
                member: &record.subject,
                score: expires_at,
                live_after: self.kv.now(),
                cap: SUBJECTS_PER_WALLET,
                when_full: WhenFull::Refuse,
                expires_at,
            })
            .await?;
        if admitted == Admitted::Full {
            return Err(StoreError::Full);
        }
        self.kv
            .write(
                &tenant_key(&record.subject),
                &StoredTenant::from(&record),
                expires_at,
            )
            .await?;
        if let Some(previous) = previous
            && (previous.provider != record.provider || previous.wallet_id != record.wallet_id)
        {
            self.kv
                .backend()
                .zset_remove(
                    &wallet_key(&previous.provider, &previous.wallet_id),
                    &record.subject,
                )
                .await?;
        }
        Ok(())
    }

    /// Bind the provider wallet's owner, unbinding every other subject still
    /// on that wallet: a former owner, or connections that former owner
    /// linked. Returns those subjects, whose credentials the caller must
    /// revoke.
    pub async fn bind_owner(&self, record: TenantRecord) -> Result<Vec<String>, StoreError> {
        let stale: Vec<String> = self
            .subjects_on(&record.provider, &record.wallet_id)
            .await?
            .into_iter()
            .filter(|subject| *subject != record.subject)
            .collect();
        for subject in &stale {
            self.remove(subject).await?;
        }
        self.bind(record).await?;
        Ok(stale)
    }

    pub async fn get(&self, subject: &str) -> Result<Option<Arc<TenantRecord>>, StoreError> {
        if subject.is_empty() || subject.len() > 128 {
            return Ok(None);
        }
        let Some(stored) = self.kv.read::<StoredTenant>(&tenant_key(subject)).await? else {
            return Ok(None);
        };
        if stored.subject != subject {
            tracing::error!(subject, "a stored binding names another subject");
            return Err(StoreError::Corrupt);
        }
        Ok(Some(Arc::new(stored.into_record()?)))
    }

    async fn subjects_on(
        &self,
        provider: &str,
        wallet_id: &str,
    ) -> Result<Vec<String>, StoreError> {
        self.kv
            .backend()
            .zset_live(
                &wallet_key(provider, wallet_id),
                self.kv.now(),
                SUBJECTS_PER_WALLET,
            )
            .await
    }

    /// Unbind every subject on one provider wallet; returns those subjects.
    pub async fn remove_wallet(
        &self,
        provider: &str,
        wallet_id: &str,
    ) -> Result<Vec<String>, StoreError> {
        let subjects = self.subjects_on(provider, wallet_id).await?;
        for subject in &subjects {
            self.remove(subject).await?;
        }
        Ok(subjects)
    }

    /// Unbind one subject; returns what it was bound to.
    pub async fn remove(&self, subject: &str) -> Result<Option<Arc<TenantRecord>>, StoreError> {
        let Some(record) = self.get(subject).await? else {
            return Ok(None);
        };
        self.kv.backend().delete(&[tenant_key(subject)]).await?;
        self.kv
            .backend()
            .zset_remove(&wallet_key(&record.provider, &record.wallet_id), subject)
            .await?;
        Ok(Some(record))
    }

    /// Every subject bound to the wallet `subject` is bound to, itself
    /// included: the connections one person controls.
    pub async fn wallet_subjects(&self, subject: &str) -> Result<Vec<String>, StoreError> {
        let Some(record) = self.get(subject).await? else {
            return Ok(vec![subject.to_string()]);
        };
        let mut subjects = self
            .subjects_on(&record.provider, &record.wallet_id)
            .await?;
        if !subjects.iter().any(|other| other == subject) {
            subjects.push(subject.to_string());
        }
        Ok(subjects)
    }
}

/// A reserved link ticket; see [`TenantRegistry::claim_link`].
pub(crate) struct LinkClaim {
    kv: Kv,
    ticket: String,
    subject: String,
    committed: bool,
}

impl LinkClaim {
    pub fn subject(&self) -> &str {
        &self.subject
    }

    /// Consume the ticket: it can never be used again.
    pub async fn commit(mut self) -> Result<(), StoreError> {
        self.committed = true;
        let keys = [
            link_key(&self.ticket),
            live_link_key(&self.subject),
            link_claim_key(&self.ticket),
        ];
        self.kv.backend().delete(&keys).await
    }
}

impl Drop for LinkClaim {
    fn drop(&mut self) {
        if !self.committed {
            release_later(self.kv.clone(), link_claim_key(&self.ticket));
        }
    }
}

// Only Privy sign-ins provision wallets.
#[cfg(feature = "privy")]
/// A reserved first-time provisioning; see
/// [`TenantRegistry::claim_provisioning`]. Released when dropped.
pub(crate) struct ProvisioningClaim {
    kv: Kv,
    key: String,
}

// Only Privy sign-ins provision wallets.
#[cfg(feature = "privy")]
impl Drop for ProvisioningClaim {
    fn drop(&mut self) {
        release_later(self.kv.clone(), self.key.clone());
    }
}

/// Release a claim from a destructor, which cannot wait on the store. When
/// no runtime is left to run it, the claim's own expiry releases it.
fn release_later(kv: Kv, key: String) {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        runtime.spawn(async move {
            if let Err(error) = kv.backend().delete(&[key]).await {
                tracing::warn!(%error, "a claim could not be released; it expires on its own");
            }
        });
    }
}

/// A read-only accounts store holding one tenant's single account for one
/// tool call. The account is on the `delegated` backend: its only
/// credential is the handle of the signer registered for this call, the
/// wallet's owner. No key and no provider secret is in it.
pub struct TenantAccounts {
    file: AccountsFile,
    credentials: MemoryCredentials,
    /// Keeps the call's signer reachable; dropped with the call.
    _registration: pay_core::remote::delegated::Registration,
}

impl TenantAccounts {
    pub fn owner_signed(
        record: &TenantRecord,
        signer: Arc<dyn pay_kit::solana_keychain::TransactionSigner>,
    ) -> pay_core::Result<Self> {
        assert_eq!(
            signer.pubkey().to_string(),
            record.pubkey,
            "a call's signer signs for the tenant's own wallet"
        );
        let registration = pay_core::remote::delegated::register(signer)?;
        let mut file = AccountsFile::default();
        file.upsert(
            MAINNET_NETWORK,
            &record.account_name,
            Account {
                backend: BackendKind::Remote,
                provider: Some("delegated".to_string()),
                active: true,
                // The gate must run: it is how the signer learns what is
                // being paid for.
                auth_required: Some(true),
                pubkey: Some(record.pubkey.clone()),
                vault: None,
                // The delegated backend identifies a wallet by its address.
                account: Some(record.pubkey.clone()),
                path: None,
                secret_key_b58: None,
                created_at: None,
                subscriptions: Default::default(),
            },
        );
        Ok(Self {
            file,
            credentials: MemoryCredentials::new(registration.credentials()),
            _registration: registration,
        })
    }
}

impl AccountsStore for TenantAccounts {
    fn load(&self) -> pay_core::Result<AccountsFile> {
        Ok(self.file.clone())
    }

    /// Tenant accounts change through the tenant store, never through a
    /// tool call.
    fn save(&self, _file: &AccountsFile) -> pay_core::Result<()> {
        Err(pay_core::Error::Config(
            "tenant accounts are read-only".to_string(),
        ))
    }

    fn credential_source(&self) -> &dyn CredentialSource {
        &self.credentials
    }
}

/// The browser's memory of who it is: a subject cookie set when a wallet
/// is provisioned, read when the same browser connects another client, so
/// one person keeps one wallet across hosts.
pub mod cookie {
    use axum::http::{HeaderMap, HeaderValue, header};

    pub const SUBJECT_NAME: &str = "pay_subject";
    pub const LINK_NAME: &str = "pay_link";
    pub const GUEST_NAME: &str = "pay_guest";
    const ONE_YEAR: u64 = 365 * 24 * 60 * 60;

    /// The subject the request's cookie names, if any.
    pub(super) fn value(headers: &HeaderMap, name: &str) -> Option<String> {
        headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|line| line.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.trim().to_string())
            .filter(|v| !v.is_empty() && v.len() <= 256)
    }

    /// The name a cookie carries. Over HTTPS the `__Host-` prefix makes the
    /// browser refuse it unless it is `Secure`, `Path=/` and has no `Domain`:
    /// no other host under the same site can set, read or widen it.
    pub(super) fn name(base: &str, secure: bool) -> String {
        if secure {
            format!("__Host-{base}")
        } else {
            base.to_string()
        }
    }

    /// `Set-Cookie` for `name`. `Secure` when the site is served over
    /// https; a local http server would otherwise never see it back.
    pub(super) fn set(name: &str, value: &str, secure: bool) -> HeaderValue {
        let mut cookie =
            format!("{name}={value}; Path=/; Max-Age={ONE_YEAR}; HttpOnly; SameSite=Lax");
        if secure {
            cookie.push_str("; Secure");
        }
        HeaderValue::from_str(&cookie).expect("cookie is ascii")
    }

    /// `Set-Cookie` that deletes the cookie `name`.
    pub(super) fn clear(name: &str, secure: bool) -> HeaderValue {
        let mut cookie = format!("{name}=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax");
        if secure {
            cookie.push_str("; Secure");
        }
        HeaderValue::from_str(&cookie).expect("cookie is ascii")
    }
}

fn hex_decode(value: &str) -> Option<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        return None;
    }
    (0..value.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&value[index..index + 2], 16).ok())
        .collect()
}

/// pay-mcp context for the hosted connector.
pub struct CloudContext {
    registry: Arc<TenantRegistry>,
    /// Counts a wallet's spend today before this process lets it pay.
    history: Arc<dyn SpendHistory>,
    /// The page where a wallet-less subject attaches a wallet; the ticket
    /// goes in `?link=`. `None` leaves the error without a link.
    link_page: Option<String>,
    /// How a payment reaches its wallet's owner. pay-connect has no other
    /// way to sign, so without it no tool call can pay.
    owner_signing: Option<OwnerSigning>,
}

/// What it takes to ask a wallet's owner for a signature.
#[derive(Clone)]
pub struct OwnerSigning {
    pub approvals: crate::approval::Approvals,
    pub grants: crate::grants::Grants,
    /// connect.pay.sh, where the owner approves.
    pub pages_url: String,
}

/// What the bearer middleware resolved a request's tenant to, before the
/// (synchronous) tool call runs: its wallet binding, or for a wallet-less
/// subject the message that tells the user how to attach one.
#[derive(Clone)]
pub enum ResolvedTenant {
    Bound {
        record: Arc<TenantRecord>,
        /// The connection the request came through, as its owner knows it.
        app: crate::approval::App,
    },
    NoWallet {
        message: String,
        /// The connection the request came through, so its tools are
        /// listed as they behave for that host even before a wallet exists.
        app: crate::approval::App,
    },
}

impl CloudContext {
    pub fn new(registry: Arc<TenantRegistry>, history: Arc<dyn SpendHistory>) -> Self {
        Self {
            registry,
            history,
            link_page: None,
            owner_signing: None,
        }
    }

    /// Let tool calls pay, by asking each wallet's owner to sign.
    pub fn with_owner_signing(mut self, owner_signing: OwnerSigning) -> Self {
        self.owner_signing = Some(OwnerSigning {
            pages_url: owner_signing.pages_url.trim_end_matches('/').to_string(),
            ..owner_signing
        });
        self
    }

    /// How the owner knows the connection `tenant` came through.
    async fn app_of(&self, tenant: &Tenant) -> Result<crate::approval::App, StoreError> {
        let unnamed = crate::approval::App {
            name: "A connected app".to_string(),
            host: crate::hosts::GENERIC.id.to_string(),
            kind: crate::grants::GrantKind::McpHost,
        };
        let (Some(owner_signing), Some(family)) = (&self.owner_signing, &tenant.connection) else {
            return Ok(unnamed);
        };
        Ok(match owner_signing.grants.record(family).await? {
            Some(grant) => crate::approval::App {
                name: grant.display_name(),
                host: grant.host,
                kind: grant.kind,
            },
            None => unnamed,
        })
    }

    /// Point wallet-less callers at `page` (`https://pay.sh/connect`).
    pub fn with_link_page(mut self, page: impl Into<String>) -> Self {
        self.link_page = Some(page.into().trim_end_matches('/').to_string());
        self
    }

    /// Load `tenant`'s binding, with its spend counted, or the message for
    /// a subject that has none.
    pub async fn resolve(&self, tenant: &Tenant) -> Result<ResolvedTenant, StoreError> {
        let app = self.app_of(tenant).await?;
        if let Some(record) = self
            .registry
            .load_for_payment(&tenant.id, self.history.as_ref())
            .await?
        {
            return Ok(ResolvedTenant::Bound { record, app });
        }
        let message = match &self.link_page {
            Some(page) if is_guest(&tenant.id) => {
                let url = format!("{page}?link={}", self.registry.live_link(&tenant.id).await?);
                format!(
                    "This connection has no pay wallet yet, so it cannot pay for this call. \
                     Set one up in a minute at {url} (sign in with your email, add USDC with a \
                     card), then ask again. Browsing the catalog works without a wallet."
                )
            }
            _ => "This connection has no wallet yet. Finish setting up your pay account at \
                  connect.pay.sh, then try again."
                .to_string(),
        };
        Ok(ResolvedTenant::NoWallet { message, app })
    }
}

/// What the bearer middleware resolved for this request.
fn resolved_of(call: &RequestContext<RoleServer>) -> Option<ResolvedTenant> {
    call.extensions
        .get::<http::request::Parts>()
        .and_then(|parts| parts.extensions.get::<ResolvedTenant>())
        .cloned()
}

/// Which URLs `curl` may request for calls through `app`: Pay's catalog
/// only, for a host whose connector directory asks tools to stay within
/// the product (Claude's and ChatGPT's).
fn curl_reach_of(app: &crate::approval::App) -> CurlReach {
    match crate::hosts::by_id(&app.host).tool_scope {
        crate::hosts::ToolScope::General => CurlReach::AnyUrl,
        crate::hosts::ToolScope::ProductOnly | crate::hosts::ToolScope::NamedApisOnly => {
            CurlReach::PayCatalogOnly
        }
    }
}

/// Which tools calls through `app` are offered: one per curated paid API
/// for a host whose directory wants each operation exposed upfront
/// (ChatGPT's), the router's otherwise.
fn tool_surface_of(app: &crate::approval::App) -> ToolSurface {
    match crate::hosts::by_id(&app.host).tool_scope {
        crate::hosts::ToolScope::General | crate::hosts::ToolScope::ProductOnly => {
            ToolSurface::Router
        }
        crate::hosts::ToolScope::NamedApisOnly => ToolSurface::NamedApis,
    }
}

impl PayContext for CloudContext {
    fn scope(&self, call: &RequestContext<RoleServer>) -> Result<CallScope, rmcp::ErrorData> {
        match resolved_of(call) {
            Some(ResolvedTenant::Bound { record, app }) => self.scope_for(&record, app),
            Some(ResolvedTenant::NoWallet { message, .. }) => {
                Err(rmcp::ErrorData::invalid_request(message, None))
            }
            None => Err(rmcp::ErrorData::invalid_request(
                "This call carries no authenticated tenant.".to_string(),
                None,
            )),
        }
    }

    fn curl_reach(&self, call: &RequestContext<RoleServer>) -> CurlReach {
        match resolved_of(call) {
            Some(ResolvedTenant::Bound { app, .. } | ResolvedTenant::NoWallet { app, .. }) => {
                curl_reach_of(&app)
            }
            // No tenant was resolved (a server without a resolver): `scope`
            // refuses every call, so the listing stays as it always was.
            None => CurlReach::AnyUrl,
        }
    }

    fn tool_surface(&self, call: &RequestContext<RoleServer>) -> ToolSurface {
        match resolved_of(call) {
            Some(ResolvedTenant::Bound { app, .. } | ResolvedTenant::NoWallet { app, .. }) => {
                tool_surface_of(&app)
            }
            // As for `curl_reach`: `scope` refuses every call anyway.
            None => ToolSurface::Router,
        }
    }
}

impl CloudContext {
    /// The scope of a call `record`'s wallet pays for, through `app`.
    fn scope_for(
        &self,
        record: &TenantRecord,
        app: crate::approval::App,
    ) -> Result<CallScope, rmcp::ErrorData> {
        let curl_reach = curl_reach_of(&app);
        let owner_signing = self.owner_signing.as_ref().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "This server cannot ask wallet owners to approve payments.".to_string(),
                None,
            )
        })?;
        // One signer per call, reachable only through this call's accounts:
        // the owner of the wallet, asked on connect.pay.sh.
        let wallet = crate::approval::inspect::parse_address(&record.pubkey).ok_or_else(|| {
            rmcp::ErrorData::internal_error("This wallet's address is invalid.".to_string(), None)
        })?;
        let this_call = Arc::new(crate::approval::signer::Call::default());
        let signer = Arc::new(crate::approval::signer::OwnerSigner {
            approvals: owner_signing.approvals.clone(),
            wallet,
            app,
            pages_url: owner_signing.pages_url.clone(),
            call: this_call.clone(),
        });
        let accounts = TenantAccounts::owner_signed(record, signer)
            .map_err(|error| rmcp::ErrorData::internal_error(error.to_string(), None))?;
        Ok(CallScope {
            accounts: Arc::new(accounts),
            // Hosted wallets live on mainnet and there is exactly one.
            network_override: Some(MAINNET_NETWORK.to_string()),
            account_override: Some(record.account_name.clone()),
            rpc_url_override: None,
            approval: Arc::new(crate::approval::signer::OwnerApproval {
                call: this_call,
                wallet,
            }),
            // Fail closed on challenge-selected terms: mainnet stablecoins
            // only, before any payment is built or signed.
            payment_permissions: Some(Arc::new(record.payment_permissions())),
            // The server has no access to the caller's files, and must not
            // leave tenant response artefacts on its own disk.
            local_files: None,
            // Tenant-controlled requests cannot reach Cloud Run metadata,
            // loopback, or private services from this privileged process,
            // and redirects stay on the origin requested.
            outbound_policy: pay_core::client::fetch::OutboundPolicy::PublicInternetOnly,
            // Public APIs remain available, except to a host whose directory
            // keeps tools within Pay: then only catalog APIs.
            curl_reach,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::conformance::manual_clock;
    use pay_core::backend::Gate;
    use pay_core::keystore::AuthIntent;

    pub(crate) fn record(subject: &str) -> TenantRecord {
        TenantRecord {
            subject: subject.to_string(),
            account_name: "grok".to_string(),
            provider: "test-provider".to_string(),
            wallet_id: "acc_1".to_string(),
            pubkey: "CcZFhGwFVkZevr555EZJpWbeq4irboT6zHfrSKWKCy3Z".to_string(),
            policy: SpendPolicy::dollars(1.0, 5.0),
            recipients: DEFAULT_RECIPIENTS,
        }
    }

    /// Count `tenant`'s wallet as having spent nothing yet today, as a
    /// sign-in or `load_for_payment` does before anything is reserved.
    async fn counted(registry: &TenantRegistry, tenant: &TenantRecord) {
        assert_eq!(
            registry.seed_spend(tenant, &FixedHistory(0)).await,
            Seeded::Counted
        );
    }

    /// The approval page names the app asking for a payment, so the name
    /// must be one the owner can trust: an unverified client calling itself
    /// "Claude" is not shown as Claude, as on the consent page.
    #[tokio::test]
    async fn a_payment_is_never_attributed_to_a_host_its_app_only_claims_to_be() {
        use crate::grants::{GrantKind, GrantRecord, Grants};
        let kv = Kv::memory();
        let grants = Grants::new(kv.clone());
        let now = kv.now();
        for (family, name, host) in [
            ("fam_impostor", "Claude", "generic"),
            ("fam_claude", "anything", "claude"),
            ("fam_other", "Some Agent", "generic"),
        ] {
            let grant = GrantRecord {
                family: family.to_string(),
                kind: GrantKind::McpHost,
                subject: "sub_a".to_string(),
                client_id: Some("client".to_string()),
                client_name: Some(name.to_string()),
                host: host.to_string(),
                created_at_ms: now,
                expires_at_ms: now + 60_000,
                session: None,
                epoch: grants.epoch("sub_a").await.unwrap(),
                credential_keys: vec![],
            };
            grants.admit(&grant, 8, WhenFull::Refuse).await.unwrap();
        }
        let context = CloudContext::new(Arc::new(TenantRegistry::new()), Arc::new(FixedHistory(0)))
            .with_owner_signing(OwnerSigning {
                approvals: crate::approval::Approvals::new(kv),
                grants,
                pages_url: "https://connect.test/".to_string(),
            });
        let name_of = async |family: Option<&str>| {
            let tenant = Tenant {
                id: "sub_a".to_string(),
                connection: family.map(str::to_string),
            };
            context.app_of(&tenant).await.unwrap().name
        };
        assert_eq!(name_of(Some("fam_impostor")).await, "MCP client");
        assert_eq!(name_of(Some("fam_claude")).await, "Claude");
        assert_eq!(name_of(Some("fam_other")).await, "Some Agent");
        assert_eq!(name_of(Some("fam_unknown")).await, "A connected app");
        assert_eq!(name_of(None).await, "A connected app");
    }

    fn app_on(host: &str) -> crate::approval::App {
        crate::approval::App {
            name: host.to_string(),
            host: host.to_string(),
            kind: crate::grants::GrantKind::McpHost,
        }
    }

    /// Claude's directory and ChatGPT's review refuse a general fetch tool,
    /// so their calls' `curl` reaches only catalog APIs; every other host
    /// keeps public APIs.
    #[test]
    fn only_directory_reviewed_calls_are_limited_to_the_catalog() {
        let kv = Kv::memory();
        let context = CloudContext::new(Arc::new(TenantRegistry::new()), Arc::new(FixedHistory(0)))
            .with_owner_signing(OwnerSigning {
                approvals: crate::approval::Approvals::new(kv.clone()),
                grants: crate::grants::Grants::new(kv),
                pages_url: "https://connect.test/".to_string(),
            });
        let tenant = record("sub_a");
        for (host, reach) in [
            ("claude", CurlReach::PayCatalogOnly),
            ("claude-code", CurlReach::PayCatalogOnly),
            ("chatgpt", CurlReach::PayCatalogOnly),
            ("grok", CurlReach::AnyUrl),
            ("cursor", CurlReach::AnyUrl),
            ("generic", CurlReach::AnyUrl),
            ("cli", CurlReach::AnyUrl),
            ("unknown-host", CurlReach::AnyUrl),
        ] {
            assert_eq!(curl_reach_of(&app_on(host)), reach, "{host}");
            let surface = if host == "chatgpt" {
                ToolSurface::NamedApis
            } else {
                ToolSurface::Router
            };
            assert_eq!(tool_surface_of(&app_on(host)), surface, "{host}");
            let Ok(scope) = context.scope_for(&tenant, app_on(host)) else {
                panic!("{host}: a bound tenant has a scope");
            };
            assert_eq!(scope.curl_reach, reach, "{host}");
            // Every hosted call, Claude's included, stays on the public internet.
            assert_eq!(
                scope.outbound_policy,
                pay_core::client::fetch::OutboundPolicy::PublicInternetOnly,
                "{host}"
            );
        }
    }

    /// A wallet-less request still names its host, so a Claude session is
    /// listed the catalog-only `curl` before it has a wallet.
    #[tokio::test]
    async fn a_wallet_less_request_keeps_its_app() {
        let context = CloudContext::new(Arc::new(TenantRegistry::new()), Arc::new(FixedHistory(0)));
        let Ok(ResolvedTenant::NoWallet { app, .. }) =
            context.resolve(&Tenant::unconnected("sub_1")).await
        else {
            panic!("a subject without a binding has no wallet");
        };
        assert_eq!(app.host, crate::hosts::GENERIC.id);
    }

    /// Let claims released from destructors (a spawned delete) land.
    async fn settle() {
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }

    #[test]
    fn a_tenant_pays_only_the_recipients_it_approved() {
        const PAYEE: &str = "CXhrFZJLKqjzmP3sjYLcF4dTeXWKCy9e2SXXZ2Yo6MPY";
        const SPLIT: &str = "9xQeWvG816bUx9EPjHmaT23yvVM2ZWbrrpZb9PusVFin";
        let charge = pay_kit::mpp::PaymentChallenge::new(
            "id",
            "realm",
            "solana",
            "charge",
            pay_kit::mpp::Base64UrlJson::from_value(&serde_json::json!({
                "amount": "5000000",
                "currency": "USDC",
                "recipient": PAYEE,
                "methodDetails": {
                    "network": "mainnet",
                    "splits": [{ "recipient": SPLIT, "amount": "4000000" }],
                },
            }))
            .unwrap(),
        );
        let url = "https://merchant.example/paid";
        let mut tenant = record("sub_1");
        tenant.recipients = pay_mcp::ApprovedRecipients::Only(vec![PAYEE.parse().unwrap()]);
        assert!(
            tenant
                .payment_permissions()
                .authorize_mpp(&charge, url)
                .is_err(),
            "the split goes to a wallet the tenant never approved"
        );
        tenant.recipients = DEFAULT_RECIPIENTS;
        assert!(
            tenant
                .payment_permissions()
                .authorize_mpp(&charge, url)
                .is_ok()
        );
    }

    /// A tool call's account names the wallet and carries no secret: its
    /// only credential is the handle of the signer made for that call.
    #[test]
    fn tenant_accounts_expose_one_gated_account_with_no_provider_secret() {
        use pay_kit::solana_keychain::{
            SignTransactionResult, SignerError, SolanaSigner, TransactionSigner,
        };
        struct Owner(solana_pubkey::Pubkey);
        #[async_trait::async_trait]
        impl SolanaSigner for Owner {
            fn pubkey(&self) -> solana_pubkey::Pubkey {
                self.0
            }
            async fn sign_message(
                &self,
                _: &[u8],
            ) -> Result<solana_signature::Signature, SignerError> {
                Err(SignerError::SigningFailed(
                    "not signed in tests".to_string(),
                ))
            }
            async fn is_available(&self) -> bool {
                true
            }
        }
        #[async_trait::async_trait]
        impl TransactionSigner for Owner {
            async fn sign_transaction(
                &self,
                _: &mut solana_transaction::versioned::VersionedTransaction,
            ) -> Result<SignTransactionResult, SignerError> {
                Err(SignerError::SigningFailed(
                    "not signed in tests".to_string(),
                ))
            }
        }

        let tenant = record("sub_1");
        let wallet = crate::approval::inspect::parse_address(&tenant.pubkey).unwrap();
        let accounts = TenantAccounts::owner_signed(&tenant, Arc::new(Owner(wallet))).unwrap();
        let file = accounts.load().unwrap();
        let (name, account) = file.account_for_network(MAINNET_NETWORK).unwrap();
        assert_eq!(name, "grok");
        assert_eq!(account.backend, BackendKind::Remote);
        assert_eq!(account.provider.as_deref(), Some("delegated"));
        assert_eq!(account.account.as_deref(), Some(tenant.pubkey.as_str()));
        assert!(
            account.auth_required_for_network(MAINNET_NETWORK),
            "the gate must run: it tells the signer what is being paid"
        );
        assert!(accounts.save(&file).is_err());

        let credentials = accounts
            .credential_source()
            .load(
                "grok",
                "delegated",
                Gate::Disabled,
                &AuthIntent::default_payment(),
            )
            .unwrap();
        assert_eq!(
            credentials.keys().collect::<Vec<_>>(),
            vec![pay_core::remote::delegated::HANDLE_FIELD],
            "nothing a provider could sign with"
        );
    }

    /// Over HTTPS a cookie is read only under its `__Host-` name, which a
    /// browser refuses unless this host set it. A validly signed cookie
    /// under the bare name (what a sibling `*.pay.sh` host could plant with
    /// `Domain=pay.sh`) is ignored; plain-HTTP local runs keep bare names.
    #[test]
    fn https_cookies_are_host_only_and_bare_names_are_ignored() {
        use axum::http::{HeaderMap, header};
        let keys = CookieKeys::random();
        let secure = TenantRegistry::with_store(
            Kv::memory(),
            keys.clone(),
            Arc::new(MemoryLedger::new()),
            true,
        );
        let local =
            TenantRegistry::with_store(Kv::memory(), keys, Arc::new(MemoryLedger::new()), false);
        let session = LoginSession {
            id: "sess_1".to_string(),
            issued_at: 1_700_000_000,
        };
        let pair = |value: axum::http::HeaderValue| {
            value
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap()
                .to_string()
        };
        let host_only = pair(secure.subject_cookie("sub_abc", &session));
        let bare = pair(local.subject_cookie("sub_abc", &session));
        assert!(host_only.starts_with("__Host-pay_subject="));
        assert!(bare.starts_with("pay_subject="));
        let headers = |cookie: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::COOKIE, cookie.parse().unwrap());
            headers
        };
        assert_eq!(
            secure.subject_from_cookie(&headers(&host_only)).as_deref(),
            Some("sub_abc")
        );
        assert_eq!(
            secure.subject_from_cookie(&headers(&bare)),
            None,
            "the same signature under a plantable name is not accepted"
        );
        assert_eq!(
            local.subject_from_cookie(&headers(&bare)).as_deref(),
            Some("sub_abc")
        );
        assert!(
            !local
                .subject_cookie("sub_abc", &session)
                .to_str()
                .unwrap()
                .contains("Secure")
        );
    }

    #[test]
    fn subject_cookie_round_trips() {
        use axum::http::{HeaderMap, header};
        let registry = TenantRegistry::new();
        let session = LoginSession {
            id: "sess_1".to_string(),
            issued_at: 1_700_000_000,
        };
        let value = registry.subject_cookie("sub_abc", &session);
        let text = value.to_str().unwrap();
        assert!(text.starts_with("__Host-pay_subject=sub_abc~"), "{text}");
        assert!(text.ends_with("; Path=/; Max-Age=31536000; HttpOnly; SameSite=Lax; Secure"));
        assert_eq!(
            TenantRegistry::new()
                .clear_subject_cookie()
                .to_str()
                .unwrap(),
            "__Host-pay_subject=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax; Secure"
        );

        let mut headers = HeaderMap::new();
        let request_cookie = text.split(';').next().unwrap();
        headers.insert(
            header::COOKIE,
            format!("theme=dark; {request_cookie}; other=1")
                .parse()
                .unwrap(),
        );
        assert_eq!(
            registry.subject_from_cookie(&headers).as_deref(),
            Some("sub_abc")
        );
        assert_eq!(
            registry.login_from_cookie(&headers),
            Some(BrowserLogin {
                subject: "sub_abc".to_string(),
                session: session.clone(),
            })
        );
        // A signed subject without a login session (the old format) is
        // not a login.
        let mut sessionless = HeaderMap::new();
        sessionless.insert(
            header::COOKIE,
            format!(
                "__Host-pay_subject={}",
                registry.sign_cookie_value(b"subject", "sub_abc")
            )
            .parse()
            .unwrap(),
        );
        assert_eq!(registry.login_from_cookie(&sessionless), None);

        let mut tampered = HeaderMap::new();
        tampered.insert(
            header::COOKIE,
            request_cookie
                .replace("sub_abc", "sub_evil")
                .parse()
                .unwrap(),
        );
        assert_eq!(registry.subject_from_cookie(&tampered), None);
        assert_eq!(TenantRegistry::new().subject_from_cookie(&headers), None);
        let mut none = HeaderMap::new();
        none.insert(header::COOKIE, "theme=dark".parse().unwrap());
        assert_eq!(registry.subject_from_cookie(&none), None);
        assert_eq!(registry.subject_from_cookie(&HeaderMap::new()), None);
    }

    #[test]
    fn subjects_are_stable_opaque_and_provider_scoped() {
        let a = subject_for("test-provider", "account_123");
        assert_eq!(a, subject_for("test-provider", "account_123"));
        assert_ne!(a, subject_for("test-provider", "account_124"));
        assert_ne!(a, subject_for("circle", "pro_123"));
        assert!(a.starts_with("sub_") && a.len() == 36, "{a}");
        assert!(!a.contains("pro_123"));
    }

    /// A binding names a wallet. There is nothing else to store: no
    /// provider secret exists that could sign for it.
    #[tokio::test]
    async fn a_stored_binding_names_a_wallet_and_nothing_to_sign_with() {
        let kv = Kv::memory();
        let registry = TenantRegistry::with_store(
            kv.clone(),
            CookieKeys::random(),
            Arc::new(MemoryLedger::new()),
            true,
        );
        registry.bind(record("sub_1")).await.unwrap();
        let stored = kv
            .read::<serde_json::Value>(&tenant_key("sub_1"))
            .await
            .unwrap()
            .expect("the binding is stored");
        let fields: Vec<&str> = stored
            .as_object()
            .expect("a binding is an object")
            .keys()
            .map(String::as_str)
            .collect();
        let mut fields = fields;
        fields.sort_unstable();
        assert_eq!(
            fields,
            [
                "account_name",
                "daily_cap",
                "per_call_ceiling",
                "provider",
                "pubkey",
                "recipients",
                "subject",
                "wallet_id",
            ],
            "a binding stores only what names the wallet and its limits"
        );
        let loaded = registry.get("sub_1").await.unwrap().unwrap();
        assert_eq!(loaded.wallet_id, "acc_1");
        assert_eq!(loaded.pubkey, record("sub_1").pubkey);
    }

    /// The headers of a browser holding `registry`'s guest cookie for
    /// `subjects`, approved in that order.
    fn browser_of(registry: &TenantRegistry, subjects: &[&str]) -> axum::http::HeaderMap {
        let mut headers = axum::http::HeaderMap::new();
        for subject in subjects {
            let set = registry.guest_cookie(&headers, subject);
            let pair = set.to_str().unwrap().split(';').next().unwrap().to_string();
            headers.insert(axum::http::header::COOKIE, pair.parse().unwrap());
        }
        headers
    }

    fn refused(result: Result<String, LinkError>) -> Option<LinkRefused> {
        match result {
            Err(LinkError::Refused(why)) => Some(why),
            _ => None,
        }
    }

    #[tokio::test]
    async fn link_tickets_are_single_use_and_name_their_subject() {
        let registry = TenantRegistry::new();
        let browser = browser_of(&registry, &["guest_1"]);
        let ticket = registry.live_link("guest_1").await.unwrap();
        assert!(ticket.len() >= 32);
        assert_eq!(
            registry.peek_link(&ticket, &browser).await.unwrap(),
            "guest_1"
        );
        let claim = registry.claim_link(&ticket, &browser).await.unwrap();
        assert_eq!(claim.subject(), "guest_1");
        assert_eq!(
            refused(registry.peek_link(&ticket, &browser).await),
            Some(LinkRefused::Unknown),
            "claimed"
        );
        assert!(
            registry.claim_link(&ticket, &browser).await.is_err(),
            "one claim at a time"
        );
        drop(claim);
        settle().await;
        assert!(
            registry.peek_link(&ticket, &browser).await.is_ok(),
            "released for retry"
        );
        registry
            .claim_link(&ticket, &browser)
            .await
            .unwrap()
            .commit()
            .await
            .unwrap();
        assert_eq!(
            refused(registry.peek_link(&ticket, &browser).await),
            Some(LinkRefused::Unknown),
            "consumed"
        );
        assert!(registry.claim_link("nope", &browser).await.is_err());
        assert!(is_guest("guest_abc") && !is_guest("sub_abc"));
        let next = registry.live_link("guest_1").await.unwrap();
        assert_ne!(next, ticket, "a consumed ticket is never handed out again");
    }

    /// connect/07: a ticket is good only in the browser that approved its
    /// guest, so whoever forwards it cannot have someone else link a wallet.
    #[tokio::test]
    async fn a_link_ticket_works_only_in_the_guests_own_browser() {
        let registry = TenantRegistry::new();
        let ticket = registry.live_link("guest_attacker").await.unwrap();
        let victim = browser_of(&registry, &["guest_victim"]);
        for headers in [axum::http::HeaderMap::new(), victim] {
            assert_eq!(
                refused(registry.peek_link(&ticket, &headers).await),
                Some(LinkRefused::OtherBrowser)
            );
            assert!(matches!(
                registry.claim_link(&ticket, &headers).await,
                Err(LinkError::Refused(LinkRefused::OtherBrowser))
            ));
        }
        // A forged cookie naming the guest proves nothing.
        let mut forged = axum::http::HeaderMap::new();
        forged.insert(
            axum::http::header::COOKIE,
            "pay_guest=guest_attacker.00".parse().unwrap(),
        );
        assert_eq!(
            refused(registry.peek_link(&ticket, &forged).await),
            Some(LinkRefused::OtherBrowser)
        );

        // Control: the approving browser links, among its last few guests.
        let own = browser_of(
            &registry,
            &["guest_attacker", "guest_2", "guest_3", "guest_4"],
        );
        assert!(registry.claim_link(&ticket, &own).await.is_ok());
        let one_too_many = browser_of(
            &registry,
            &["guest_attacker", "guest_2", "guest_3", "guest_4", "guest_5"],
        );
        assert_eq!(
            registry.guests_from_cookie(&one_too_many),
            ["guest_2", "guest_3", "guest_4", "guest_5"]
        );
    }

    #[tokio::test]
    async fn a_guest_gets_the_same_link_while_it_is_live() {
        let registry = TenantRegistry::new();
        let first = registry.live_link("guest_1").await.unwrap();
        assert_eq!(registry.live_link("guest_1").await.unwrap(), first);
        assert_ne!(registry.live_link("guest_2").await.unwrap(), first);
    }

    #[tokio::test]
    async fn a_link_ticket_expires_with_its_lifetime() {
        let (clock, now) = manual_clock();
        let registry = TenantRegistry::with_store(
            Kv::memory_with_clock(clock),
            CookieKeys::random(),
            Arc::new(MemoryLedger::new()),
            true,
        );
        let browser = browser_of(&registry, &["guest_1"]);
        let ticket = registry.live_link("guest_1").await.unwrap();
        now.fetch_add(millis(LINK_TTL) - 1, std::sync::atomic::Ordering::SeqCst);
        assert!(registry.peek_link(&ticket, &browser).await.is_ok());
        now.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            refused(registry.peek_link(&ticket, &browser).await),
            Some(LinkRefused::Unknown)
        );
        assert_ne!(registry.live_link("guest_1").await.unwrap(), ticket);
    }

    /// connect/06: one guest's tickets never cost another guest theirs,
    /// nor a link being completed.
    #[tokio::test]
    async fn a_burst_of_link_tickets_cannot_lock_out_other_guests() {
        // Far more than any one browser could approve; links are per subject.
        const BURST_GUESTS: usize = 256;
        let registry = TenantRegistry::new();
        let browser = browser_of(&registry, &["guest_linking", "guest_first", "guest_late"]);
        let claimed = registry.live_link("guest_linking").await.unwrap();
        let claim = registry.claim_link(&claimed, &browser).await.unwrap();
        let first = registry.live_link("guest_first").await.unwrap();
        for i in 0..BURST_GUESTS {
            registry
                .live_link(&format!("guest_burst_{i}"))
                .await
                .unwrap();
        }
        let late = registry.live_link("guest_late").await.unwrap();
        assert_eq!(
            registry.peek_link(&late, &browser).await.unwrap(),
            "guest_late"
        );
        assert_eq!(
            registry.peek_link(&first, &browser).await.unwrap(),
            "guest_first"
        );
        claim.commit().await.unwrap();
    }

    #[tokio::test]
    async fn first_time_provisioning_is_exclusive_per_subject() {
        let registry = TenantRegistry::new();
        let first = registry.claim_provisioning("sub_1").await.unwrap().unwrap();
        assert!(
            registry
                .claim_provisioning("sub_1")
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            registry
                .claim_provisioning("sub_2")
                .await
                .unwrap()
                .is_some()
        );
        drop(first);
        settle().await;
        assert!(
            registry
                .claim_provisioning("sub_1")
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn registry_binds_and_rebinds_by_subject() {
        let registry = TenantRegistry::new();
        assert!(registry.get("sub_1").await.unwrap().is_none());
        registry.bind(record("sub_1")).await.unwrap();
        let mut again = record("sub_1");
        again.wallet_id = "acc_2".to_string();
        registry.bind(again).await.unwrap();
        assert_eq!(
            registry.get("sub_1").await.unwrap().unwrap().wallet_id,
            "acc_2"
        );
        assert!(registry.get("sub_2").await.unwrap().is_none());
        assert!(
            registry
                .subjects_on("test-provider", "acc_1")
                .await
                .unwrap()
                .is_empty(),
            "a rebind leaves the former wallet's index"
        );
        assert!(registry.remove("sub_1").await.unwrap().is_some());
        assert!(registry.get("sub_1").await.unwrap().is_none());
        assert!(
            registry
                .subjects_on("test-provider", "acc_2")
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn binding_an_owner_unbinds_everyone_else_on_the_wallet() {
        let registry = TenantRegistry::new();
        let mut guest = record("sub_former");
        registry.bind(guest.clone()).await.unwrap();
        guest.subject = "guest_linked".to_string();
        registry.bind(guest).await.unwrap();
        let mut subjects = registry.wallet_subjects("sub_former").await.unwrap();
        subjects.sort();
        assert_eq!(subjects, ["guest_linked", "sub_former"]);
        let mut stale = registry.bind_owner(record("sub_owner")).await.unwrap();
        stale.sort();
        assert_eq!(stale, ["guest_linked", "sub_former"]);
        assert!(registry.get("sub_former").await.unwrap().is_none());
        assert!(registry.get("guest_linked").await.unwrap().is_none());
        assert_eq!(
            registry.wallet_subjects("sub_owner").await.unwrap(),
            ["sub_owner"]
        );
        assert_eq!(
            registry
                .remove_wallet("test-provider", "acc_1")
                .await
                .unwrap(),
            ["sub_owner"]
        );
        assert!(registry.get("sub_owner").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_wallet_refuses_subjects_past_its_cap_rather_than_forget_one() {
        let registry = TenantRegistry::new();
        for i in 0..SUBJECTS_PER_WALLET {
            registry.bind(record(&format!("guest_{i}"))).await.unwrap();
        }
        assert_eq!(
            registry.bind(record("guest_over")).await,
            Err(StoreError::Full)
        );
        assert!(registry.get("guest_over").await.unwrap().is_none());
        assert_eq!(
            registry
                .subjects_on("test-provider", "acc_1")
                .await
                .unwrap()
                .len(),
            SUBJECTS_PER_WALLET
        );
    }

    #[tokio::test]
    async fn an_uncounted_wallet_cannot_reserve() {
        let registry = TenantRegistry::new();
        let tenant = record("sub_1");
        assert!(
            registry.reserve_cli_transaction(&tenant, 1).is_err(),
            "a wallet this process never counted could spend a second allowance"
        );
        registry.bind(tenant.clone()).await.unwrap();
        let loaded = registry
            .load_for_payment("sub_1", &FixedHistory(0))
            .await
            .unwrap()
            .unwrap();
        registry
            .reserve_cli_transaction(&loaded, 1)
            .unwrap()
            .commit();
    }

    #[tokio::test]
    async fn failed_signing_releases_reserved_allowance() {
        let ledger = Arc::new(MemoryLedger::new());
        let registry = TenantRegistry::with_ledger(ledger.clone());
        let tenant = record("sub_1");
        counted(&registry, &tenant).await;

        {
            let _failed = registry.reserve_cli_transaction(&tenant, 10_000).unwrap();
            assert_eq!(ledger.spent_today(&tenant.ledger_key()), 10_000);
        }
        assert_eq!(ledger.spent_today(&tenant.ledger_key()), 0);

        registry
            .reserve_cli_transaction(&tenant, 10_000)
            .unwrap()
            .commit();
        assert_eq!(ledger.spent_today(&tenant.ledger_key()), 10_000);
    }

    #[tokio::test]
    async fn a_prior_day_failed_reservation_does_not_erase_new_day_spend() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let day = Arc::new(AtomicU64::new(100));
        let clock_day = day.clone();
        let ledger = Arc::new(MemoryLedger::with_clock(Arc::new(move || {
            clock_day.load(Ordering::SeqCst)
        })));
        let registry = TenantRegistry::with_ledger(ledger.clone());
        let mut tenant = record("sub_1");
        tenant.policy = SpendPolicy {
            per_call_ceiling: Some(100_000),
            daily_cap: Some(100_000),
        };
        counted(&registry, &tenant).await;

        let failed = registry.reserve_cli_transaction(&tenant, 60_000).unwrap();
        day.store(101, Ordering::SeqCst);
        registry
            .reserve_cli_transaction(&tenant, 60_000)
            .unwrap()
            .commit();
        drop(failed);
        assert_eq!(ledger.spent_today(&tenant.ledger_key()), 60_000);
        assert!(
            registry.reserve_cli_transaction(&tenant, 100_000).is_err(),
            "the committed day-101 spend still counts against the cap"
        );
        registry
            .reserve_cli_transaction(&tenant, 40_000)
            .unwrap()
            .commit();
    }

    #[tokio::test]
    async fn a_restarted_registry_counts_what_the_wallet_already_spent() {
        // Before the restart: the full $5 daily cap is spent.
        let before = TenantRegistry::new();
        let tenant = record("sub_1");
        counted(&before, &tenant).await;
        for _ in 0..5 {
            before
                .reserve_cli_transaction(&tenant, 10_000)
                .unwrap()
                .commit();
        }
        assert!(before.reserve_cli_transaction(&tenant, 1).is_err());

        // After it: the chain says $5 left the wallet today.
        let after = TenantRegistry::new();
        assert_eq!(
            after.seed_spend(&tenant, &FixedHistory(50_000)).await,
            Seeded::Counted
        );
        assert!(after.reserve_cli_transaction(&tenant, 1).is_err());
        // Seeding happens once; a later login does not double count.
        let partial = TenantRegistry::new();
        assert_eq!(
            partial.seed_spend(&tenant, &FixedHistory(30_000)).await,
            Seeded::Counted
        );
        assert_eq!(
            partial.seed_spend(&tenant, &FixedHistory(30_000)).await,
            Seeded::Counted
        );
        partial
            .reserve_cli_transaction(&tenant, 10_000)
            .unwrap()
            .commit();
        partial
            .reserve_cli_transaction(&tenant, 10_000)
            .unwrap()
            .commit();
        assert!(partial.reserve_cli_transaction(&tenant, 1).is_err());
    }

    #[tokio::test]
    async fn an_unknown_history_holds_the_day_and_retries() {
        struct Down;
        #[async_trait::async_trait]
        impl SpendHistory for Down {
            async fn spent_today(&self, _wallet: &str) -> Result<u64, String> {
                Err("rpc down".into())
            }
        }
        let registry = TenantRegistry::new();
        let tenant = record("sub_1");
        // Unreadable history binds, but nothing can be spent on it.
        assert!(matches!(
            registry.seed_spend(&tenant, &Down).await,
            Seeded::Held { .. }
        ));
        assert!(registry.reserve_cli_transaction(&tenant, 1).is_err());
        assert!(matches!(
            registry.seed_spend(&tenant, &Down).await,
            Seeded::Held { .. }
        ));
        assert!(registry.reserve_cli_transaction(&tenant, 1).is_err());
        // A later read replaces the hold with the real count.
        assert_eq!(
            registry.seed_spend(&tenant, &FixedHistory(30_000)).await,
            Seeded::Counted
        );
        for _ in 0..2 {
            registry
                .reserve_cli_transaction(&tenant, 10_000)
                .unwrap()
                .commit();
        }
        assert!(registry.reserve_cli_transaction(&tenant, 1).is_err());
        // Counted once: a later outage changes nothing.
        assert_eq!(registry.seed_spend(&tenant, &Down).await, Seeded::Counted);
    }

    #[tokio::test]
    async fn a_held_wallet_stays_held_across_midnight() {
        use std::sync::atomic::{AtomicU64, Ordering};
        struct Down;
        #[async_trait::async_trait]
        impl SpendHistory for Down {
            async fn spent_today(&self, _wallet: &str) -> Result<u64, String> {
                Err("rpc down".into())
            }
        }
        let day = Arc::new(AtomicU64::new(100));
        let clock_day = day.clone();
        let ledger = Arc::new(MemoryLedger::with_clock(Arc::new(move || {
            clock_day.load(Ordering::SeqCst)
        })));
        let registry = TenantRegistry::with_ledger(ledger);
        let mut tenant = record("sub_1");
        tenant.policy = SpendPolicy {
            per_call_ceiling: Some(50_000),
            daily_cap: Some(50_000),
        };
        assert!(matches!(
            registry.seed_spend(&tenant, &Down).await,
            Seeded::Held { .. }
        ));

        // A new day does not reset an unknown history into a full allowance.
        day.store(101, Ordering::SeqCst);
        assert!(registry.reserve_cli_transaction(&tenant, 1).is_err());

        // Only a read lifts it, and what it counted applies at once.
        assert_eq!(
            registry.seed_spend(&tenant, &FixedHistory(40_000)).await,
            Seeded::Counted
        );
        assert!(registry.reserve_cli_transaction(&tenant, 20_000).is_err());
        registry
            .reserve_cli_transaction(&tenant, 10_000)
            .unwrap()
            .commit();
    }

    #[tokio::test]
    async fn linked_subjects_share_one_wallet_allowance() {
        let registry = TenantRegistry::new();
        let stable = record("sub_owner");
        counted(&registry, &stable).await;
        // What `link_complete` binds: the stable record under a guest subject.
        let mut guest_one = stable.clone();
        guest_one.subject = "guest_one".to_string();
        let mut guest_two = stable.clone();
        guest_two.subject = "guest_two".to_string();

        // $1 per call, $5 per day, across every alias of the wallet.
        for tenant in [&stable, &guest_one, &guest_two, &guest_one, &stable] {
            registry
                .reserve_cli_transaction(tenant, 10_000)
                .unwrap()
                .commit();
        }
        for tenant in [&stable, &guest_one, &guest_two] {
            assert!(registry.reserve_cli_transaction(tenant, 1).is_err());
        }

        // A different wallet has its own allowance.
        let mut other = record("guest_three");
        other.wallet_id = "acc_2".to_string();
        counted(&registry, &other).await;
        registry
            .reserve_cli_transaction(&other, 10_000)
            .unwrap()
            .commit();
    }

    // ── Through /connect ───────────────────────────────────────────────────

    use crate::mcp::tests::{INIT, INITIALIZED, TOOLS_LIST, app_with_tenants, mcp_post, sse_json};
    use axum::http::StatusCode;

    const TOPUP: &str = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"topup","arguments":{"method":"mobile_wallet","amount_usdc":5}}}"#;
    const CURL_FILE: &str = r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"curl","arguments":{"url":"https://example.test/x","method":"POST","body_file":"/tmp/x.json"}}}"#;
    const CURL_PRIVATE: &str = r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"curl","arguments":{"url":"http://127.0.0.1:1/private"}}}"#;

    async fn session(app: &axum::Router, bearer: &str) -> String {
        let (status, headers, body) = mcp_post(app, Some(bearer), None, INIT).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let id = headers["mcp-session-id"].to_str().unwrap().to_string();
        let (status, _, _) = mcp_post(app, Some(bearer), Some(&id), INITIALIZED).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        id
    }

    #[tokio::test]
    async fn tools_act_for_the_bound_tenant() {
        let registry = Arc::new(TenantRegistry::new());
        registry
            .bind(record(&crate::mcp::token_fingerprint("tok-alpha")))
            .await
            .unwrap();
        let app = app_with_tenants(registry);
        let sid = session(&app, "tok-alpha").await;

        let (status, _, body) = mcp_post(&app, Some("tok-alpha"), Some(&sid), TOPUP).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let result = &sse_json(&body)[0]["result"];
        assert_ne!(result["isError"], true, "{body}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("CcZFhGwFVkZevr555EZJpWbeq4irboT6zHfrSKWKCy3Z"),
            "{text}"
        );
        assert!(text.contains("grok"), "{text}");
    }

    #[tokio::test]
    async fn a_subject_without_a_wallet_is_told_to_finish_setup() {
        let app = app_with_tenants(Arc::default());
        let sid = session(&app, "tok-alpha").await;
        let (status, _, body) = mcp_post(&app, Some("tok-alpha"), Some(&sid), TOPUP).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let message = sse_json(&body)[0]["error"]["message"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(message.contains("no wallet yet"), "{body}");
    }

    #[tokio::test]
    async fn a_wallet_less_guest_is_handed_one_live_link() {
        let registry = Arc::new(TenantRegistry::new());
        let context = CloudContext::new(registry.clone(), Arc::new(FixedHistory(0)))
            .with_link_page("https://pay.test/connect/");
        let guest = Tenant::unconnected("guest_1");
        let message = |resolved| match resolved {
            ResolvedTenant::NoWallet { message, .. } => message,
            ResolvedTenant::Bound { .. } => panic!("a guest has no wallet"),
        };
        let first = message(context.resolve(&guest).await.unwrap());
        let ticket = registry.live_link("guest_1").await.unwrap();
        assert!(
            first.contains(&format!("https://pay.test/connect?link={ticket}")),
            "{first}"
        );
        assert_eq!(message(context.resolve(&guest).await.unwrap()), first);
        // Only guests get a link: a link attaches a wallet to a guest.
        let signed_in = message(
            context
                .resolve(&Tenant::unconnected("sub_1"))
                .await
                .unwrap(),
        );
        assert!(!signed_in.contains("?link="), "{signed_in}");
    }

    #[tokio::test]
    async fn hosted_calls_cannot_read_the_servers_files() {
        let registry = Arc::new(TenantRegistry::new());
        registry
            .bind(record(&crate::mcp::token_fingerprint("tok-alpha")))
            .await
            .unwrap();
        let app = app_with_tenants(registry);
        let sid = session(&app, "tok-alpha").await;
        let (_, _, body) = mcp_post(&app, Some("tok-alpha"), Some(&sid), CURL_FILE).await;
        let result = &sse_json(&body)[0]["result"];
        assert_eq!(result["isError"], true, "{body}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("not available on this server"), "{text}");
    }

    /// A host other than Claude (here a static token, so no named host) is
    /// listed `curl` exactly as declared, with or without a wallet.
    #[tokio::test]
    async fn other_hosts_are_listed_the_general_curl() {
        let registry = Arc::new(TenantRegistry::new());
        registry
            .bind(record(&crate::mcp::token_fingerprint("tok-alpha")))
            .await
            .unwrap();
        let app = app_with_tenants(registry);
        for bearer in ["tok-alpha", "tok-beta"] {
            let sid = session(&app, bearer).await;
            let (status, _, body) = mcp_post(&app, Some(bearer), Some(&sid), TOOLS_LIST).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let tools = sse_json(&body)[0]["result"]["tools"].clone();
            let curl = tools
                .as_array()
                .and_then(|tools| tools.iter().find(|tool| tool["name"] == "curl"))
                .cloned()
                .unwrap_or_else(|| panic!("{bearer}: curl is listed: {body}"));
            assert_eq!(curl["title"], "Call an API through Pay", "{bearer}");
            assert!(
                !curl["description"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("cannot fetch arbitrary web addresses"),
                "{bearer}"
            );
        }
    }

    #[tokio::test]
    async fn hosted_curl_rejects_non_public_destinations() {
        let registry = Arc::new(TenantRegistry::new());
        registry
            .bind(record(&crate::mcp::token_fingerprint("tok-alpha")))
            .await
            .unwrap();
        let app = app_with_tenants(registry);
        let sid = session(&app, "tok-alpha").await;
        let (_, _, body) = mcp_post(&app, Some("tok-alpha"), Some(&sid), CURL_PRIVATE).await;
        let result = &sse_json(&body)[0]["result"];
        assert_eq!(result["isError"], true, "{body}");
        let text = result["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("non-public"), "{text}");
    }
}
