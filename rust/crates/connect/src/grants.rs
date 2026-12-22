//! Grants and their revocation, shared by MCP host connections (OAuth),
//! CLI links and browser sign-ins.
//!
//! A *grant* is one connection a user approved: an MCP host's OAuth grant
//! family (every access and refresh token rotated from one authorization
//! code) or one CLI token. Each credential carries what it was issued under:
//!
//! - its subject's **epoch**: [`Grants::revoke_subject`] replaces it, which
//!   ends every grant of the subject at once;
//! - its **family**: [`Grants::revoke_family`] tombstones one connection;
//! - the upstream login **session** it was approved in, if any:
//!   [`Grants::revoke_session`] tombstones it on sign-out.
//!
//! [`Grants::is_live`] checks all three on every use, so a revocation takes
//! effect on the next request whatever else is in flight: a token minted
//! concurrently with a revocation is minted dead. Nothing here relies on
//! finding and deleting every credential.
//!
//! An approval is minted under the epoch read *before* its login session
//! was checked ([`Grants::live_session`]), and "revoke everything" raises
//! the sign-out floor before it replaces epochs. Whichever way the two
//! interleave, the approval either fails its session check or carries an
//! epoch that the revocation then replaces.
//!
//! Each subject's grants are indexed in a capped sorted set per kind, which
//! is what the connections page lists.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::protocol::{random_token, sha256_hex};
use crate::store::{Admitted, Kv, StoreError, WhenFull, ZsetAdmit, millis};
use crate::tenants::LoginSession;

/// Tombstones outlive the longest credential they can refuse: a CLI token
/// lives 90 days, an OAuth refresh token 30.
pub const TOMBSTONE_TTL: Duration = Duration::from_secs(90 * 24 * 60 * 60);
/// Epochs, adoptions and sign-out floors live as long as a browser cookie
/// can (a year), so a subject's revocation outlives everything it covers.
const SUBJECT_STATE_TTL: Duration = Duration::from_secs(400 * 24 * 60 * 60);
/// Most grants listed for one subject and kind; every kind's cap is lower.
pub const MAX_LISTED_PER_KIND: usize = 64;
/// The epoch of a subject that was never revoked.
const FIRST_EPOCH: &str = "0";
const TOMBSTONE: &str = "revoked";
/// How long after a "sign out everywhere" a session it refused may still
/// ask for it again. Long enough for a person to press the button again
/// after an error; short enough that a stolen pre-revocation token cannot
/// keep ending the connections its owner makes afterwards.
pub const SIGN_OUT_RETRY_SECS: u64 = 120;
/// Login sessions that may attach a wallet to one guest. A link is retried
/// after a failure, by the same person in another sign-in at most; past
/// this the guest reconnects instead.
const ADOPTIONS_MAX: usize = 4;
/// Before this second (stored once, at the first start against a durable
/// store), sign-outs were only remembered in process memory and are lost:
/// a login session proven by an older token is refused.
const NOT_BEFORE_KEY: &str = "sessions:not_before";

/// Which kind of connection a grant is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantKind {
    /// An MCP host's OAuth grant (Claude, ChatGPT, Cursor, …).
    McpHost,
    /// A `pay` CLI linked to the hosted wallet.
    Cli,
}

impl GrantKind {
    fn index(self, subject: &str) -> String {
        match self {
            Self::McpHost => format!("grants:mcp:{subject}"),
            Self::Cli => format!("grants:cli:{subject}"),
        }
    }
}

/// One connection, as stored and as listed on the connections page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantRecord {
    pub family: String,
    pub kind: GrantKind,
    pub subject: String,
    /// The OAuth client, for an MCP host grant.
    pub client_id: Option<String>,
    /// What the host called itself at registration, for display only.
    pub client_name: Option<String>,
    /// Known host id (`claude`, `chatgpt`, …), `generic`, or `cli`.
    pub host: String,
    pub created_at_ms: u64,
    /// When the grant's longest-lived credential expires.
    pub expires_at_ms: u64,
    pub session: Option<String>,
    pub epoch: String,
    /// Hashes of the grant's current credentials, deleted on rotation and
    /// revocation (garbage collection only: liveness never depends on it).
    pub credential_keys: Vec<String>,
}

impl GrantRecord {
    /// The name the owner is shown for this connection's app: a verified
    /// host's own name, else the name the client gave. An unverified client
    /// may call itself anything, so a name claiming a known host is not
    /// shown, as on the consent page.
    pub fn display_name(&self) -> String {
        if self.kind == GrantKind::Cli {
            return "pay CLI".to_string();
        }
        let host = crate::hosts::by_id(&self.host);
        if host.id != crate::hosts::GENERIC.id {
            return host.display_name.to_string();
        }
        self.client_name
            .clone()
            .filter(|name| !crate::hosts::names_known_host(name))
            .unwrap_or_else(|| "MCP client".to_string())
    }
}

/// What a credential was issued under, checked on every use.
#[derive(Debug, Clone, Copy)]
pub struct Binding<'a> {
    pub subject: &'a str,
    pub epoch: &'a str,
    pub family: &'a str,
    pub session: Option<&'a str>,
}

/// A stored sign-out floor, as it applies to one session.
#[derive(Debug, Clone, Copy)]
struct Floor {
    /// The second the floor was set to; `None` when it does not parse.
    at: Option<u64>,
    /// Whether the session was proven at or after the floor.
    allows: bool,
}

/// What the store holds against one login session.
#[derive(Debug, Clone, Copy)]
struct SessionState {
    /// The session signed out by itself.
    signed_out: bool,
    /// The subject's "sign out everywhere" floor, if one was ever set.
    floor: Option<Floor>,
    /// The session was proven after sign-outs became durable.
    durable: bool,
}

/// How a login session may ask for "sign out everywhere": see
/// [`Grants::sign_out_everywhere_request`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignOutRequest {
    /// The session is live: raise the floor, then end every connection.
    Fresh,
    /// An earlier request already refused this session and may not have
    /// finished: end every connection again, under the floor it stored.
    Retry,
    /// The session may not ask.
    Refused,
}

/// How [`Grants::adopt_session`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Adoption {
    /// The guest's grants now answer to the session, and are live.
    Adopted,
    /// The session is already signed out: it adopts nothing.
    SessionSignedOut,
    /// A session that adopted this guest earlier has signed out, or too
    /// many have tried: the guest's grants are revoked and stay revoked.
    GuestRevoked,
}

/// Grant bookkeeping and revocation over the durable store.
#[derive(Clone)]
pub struct Grants {
    kv: Kv,
}

fn epoch_key(subject: &str) -> String {
    format!("epoch:{subject}")
}

fn family_tombstone(family: &str) -> String {
    format!("revoked:family:{family}")
}

/// Session ids come from the identity provider: hashed, so their length
/// and alphabet never reach a key name.
fn session_tombstone(session: &str) -> String {
    format!("revoked:session:{}", sha256_hex(session))
}

fn adopted_key(subject: &str) -> String {
    format!("adopted:{subject}")
}

fn floor_key(subject: &str) -> String {
    format!("floor:{subject}")
}

fn grant_key(family: &str) -> String {
    format!("grant:{family}")
}

impl Grants {
    pub fn new(kv: Kv) -> Self {
        Self { kv }
    }

    pub fn kv(&self) -> &Kv {
        &self.kv
    }

    fn subject_state_expiry(&self) -> u64 {
        self.kv.now().saturating_add(millis(SUBJECT_STATE_TTL))
    }

    fn tombstone_expiry(&self) -> u64 {
        self.kv.now().saturating_add(millis(TOMBSTONE_TTL))
    }

    /// The epoch new credentials of `subject` are issued under.
    pub async fn epoch(&self, subject: &str) -> Result<String, StoreError> {
        Ok(self
            .kv
            .read::<String>(&epoch_key(subject))
            .await?
            .unwrap_or_else(|| FIRST_EPOCH.to_string()))
    }

    /// The epoch to mint an approval under, when `session` (a login of
    /// `subject`) may still approve; `None` when it is signed out.
    ///
    /// The epoch is read before the session is checked, never after: see
    /// the module documentation for why that order closes the race with
    /// "revoke everything".
    pub async fn live_session(
        &self,
        subject: &str,
        session: &LoginSession,
    ) -> Result<Option<String>, StoreError> {
        let epoch = self.epoch(subject).await?;
        if self.session_is_live(subject, session).await? {
            Ok(Some(epoch))
        } else {
            Ok(None)
        }
    }

    /// Whether a credential issued under `binding` may still be used.
    pub async fn is_live(&self, binding: Binding<'_>) -> Result<bool, StoreError> {
        assert!(!binding.subject.is_empty() && !binding.family.is_empty());
        let mut keys = vec![epoch_key(binding.subject), family_tombstone(binding.family)];
        if let Some(session) = binding.session {
            keys.push(session_tombstone(session));
        }
        let values = self.kv.read_many::<String>(&keys).await?;
        let epoch = values[0].as_deref().unwrap_or(FIRST_EPOCH);
        if epoch != binding.epoch || values[1].is_some() {
            return Ok(false);
        }
        match binding.session {
            Some(_) => Ok(values[2].is_none()),
            // A guest's session-less grants answer to every login that
            // attached a wallet to the guest.
            None => self.adopters_are_live(binding.subject).await,
        }
    }

    /// Whether none of the login sessions that adopted the guest `subject`
    /// has signed out. True for a guest nobody adopted.
    async fn adopters_are_live(&self, subject: &str) -> Result<bool, StoreError> {
        let adopters = self
            .kv
            .read::<Vec<String>>(&adopted_key(subject))
            .await?
            .unwrap_or_default();
        assert!(
            adopters.len() <= ADOPTIONS_MAX,
            "adoptions are capped when written"
        );
        let tombstones: Vec<String> = adopters
            .iter()
            .map(|session| session_tombstone(session))
            .collect();
        let signed_out = self.kv.read_many::<String>(&tombstones).await?;
        Ok(signed_out.iter().all(Option::is_none))
    }

    /// End one connection: every credential of `family`, now and later.
    pub async fn revoke_family(&self, family: &str) -> Result<(), StoreError> {
        self.kv
            .write(
                &family_tombstone(family),
                &TOMBSTONE,
                self.tombstone_expiry(),
            )
            .await?;
        if let Some(record) = self.kv.read::<GrantRecord>(&grant_key(family)).await? {
            self.forget(&record).await?;
        }
        Ok(())
    }

    /// End every grant of `subject`: each one carries the epoch replaced here.
    pub async fn revoke_subject(&self, subject: &str) -> Result<(), StoreError> {
        let epoch = random_token();
        self.kv
            .write(&epoch_key(subject), &epoch, self.subject_state_expiry())
            .await
    }

    /// End everything approved in the login `session`, and refuse the
    /// session itself from now on.
    pub async fn revoke_session(&self, session: &str) -> Result<(), StoreError> {
        self.kv
            .write(
                &session_tombstone(session),
                &TOMBSTONE,
                self.tombstone_expiry(),
            )
            .await
    }

    /// Answer `subject`'s session-less grants (a guest's) to the login
    /// `session` that is attaching a wallet: signing it out ends them.
    ///
    /// Adoptions accumulate and are never replaced. A link that failed
    /// after adopting can be retried in another session, but once any
    /// adopter has signed out the guest's grants are revoked for good: a
    /// later adoption must not bring them back.
    pub async fn adopt_session(
        &self,
        subject: &str,
        session: &str,
    ) -> Result<Adoption, StoreError> {
        if self
            .kv
            .read::<String>(&session_tombstone(session))
            .await?
            .is_some()
        {
            return Ok(Adoption::SessionSignedOut);
        }
        let key = adopted_key(subject);
        self.kv
            .update::<Vec<String>, _>(&key, self.subject_state_expiry(), |adopters| {
                let adopters = adopters.map(Vec::as_slice).unwrap_or_default();
                if adopters.iter().any(|adopter| adopter == session)
                    || adopters.len() >= ADOPTIONS_MAX
                {
                    return None;
                }
                let mut next = adopters.to_vec();
                next.push(session.to_string());
                Some(next)
            })
            .await?;
        let adopters = self.kv.read::<Vec<String>>(&key).await?.unwrap_or_default();
        if !adopters.iter().any(|adopter| adopter == session) {
            // The list was full of other sessions.
            return Ok(Adoption::GuestRevoked);
        }
        // Read after the write: a sign-out of any adopter, this one
        // included, that raced the adoption is seen here and at every use.
        if self.adopters_are_live(subject).await? {
            Ok(Adoption::Adopted)
        } else {
            Ok(Adoption::GuestRevoked)
        }
    }

    /// Refuse every login session of `subject` proven before `now_secs`:
    /// "sign out everywhere". The floor only ever rises: of two overlapping
    /// calls the later second wins whichever write lands last, so no
    /// session signed out by one is let back in by the other.
    pub async fn sign_out_everywhere(
        &self,
        subject: &str,
        now_secs: u64,
    ) -> Result<(), StoreError> {
        self.kv
            .update::<String, _>(&floor_key(subject), self.subject_state_expiry(), |floor| {
                match floor.map(|floor| floor.parse::<u64>()) {
                    // An unreadable floor already refuses every session.
                    Some(Err(_)) => None,
                    Some(Ok(floor)) if floor >= now_secs => None,
                    Some(Ok(_)) | None => Some(now_secs.to_string()),
                }
            })
            .await
    }

    /// Whether `session`, a login of `subject`, may still approve anything.
    pub async fn session_is_live(
        &self,
        subject: &str,
        session: &LoginSession,
    ) -> Result<bool, StoreError> {
        let state = self.session_state(subject, session).await?;
        Ok(!state.signed_out && state.durable && state.floor.is_none_or(|floor| floor.allows))
    }

    /// How `session` may ask for "sign out everywhere" at `now_secs`.
    ///
    /// That request stores the floor and then replaces epochs. If it fails
    /// in between, the caller's own session is already below the floor,
    /// and it must be able to ask again or the connections it meant to end
    /// stay live. So a session the floor refuses may still finish that one
    /// request ([`SignOutRequest::Retry`]) until [`SIGN_OUT_RETRY_SECS`]
    /// after the floor was set. A retry does not raise the floor, so the
    /// deadline is fixed by the request that set it and nothing a refused
    /// session does can extend it. A session that signed out by itself
    /// may not ask at all.
    pub async fn sign_out_everywhere_request(
        &self,
        subject: &str,
        session: &LoginSession,
        now_secs: u64,
    ) -> Result<SignOutRequest, StoreError> {
        let state = self.session_state(subject, session).await?;
        if state.signed_out || !state.durable {
            return Ok(SignOutRequest::Refused);
        }
        Ok(match state.floor {
            None => SignOutRequest::Fresh,
            Some(floor) if floor.allows => SignOutRequest::Fresh,
            Some(Floor { at: Some(at), .. })
                if now_secs <= at.saturating_add(SIGN_OUT_RETRY_SECS) =>
            {
                SignOutRequest::Retry
            }
            Some(_) => SignOutRequest::Refused,
        })
    }

    /// What the store holds against `session`, in one batched read.
    async fn session_state(
        &self,
        subject: &str,
        session: &LoginSession,
    ) -> Result<SessionState, StoreError> {
        let keys = [
            session_tombstone(&session.id),
            floor_key(subject),
            NOT_BEFORE_KEY.to_string(),
        ];
        let values = self.kv.read_many::<String>(&keys).await?;
        assert_eq!(values.len(), 3, "one value per key");
        // A floor that does not parse refuses every session.
        let floor = |value: &Option<String>| {
            value.as_ref().map(|stored| {
                let at = stored.parse::<u64>().ok();
                Floor {
                    at,
                    allows: at.is_some_and(|at| session.issued_at >= at),
                }
            })
        };
        Ok(SessionState {
            signed_out: values[0].is_some(),
            floor: floor(&values[1]),
            durable: floor(&values[2]).is_none_or(|floor| floor.allows),
        })
    }

    /// Record, once, the second from which sign-outs are durable.
    pub async fn mark_durable_since(&self, now_secs: u64) -> Result<(), StoreError> {
        let written = self
            .kv
            .write_new(
                NOT_BEFORE_KEY,
                &now_secs.to_string(),
                // Effectively permanent: Redis takes absolute times far ahead.
                self.kv
                    .now()
                    .saturating_add(millis(Duration::from_secs(100 * 365 * 86_400))),
            )
            .await?;
        if written {
            tracing::warn!(
                "first start on a durable store: login sessions proven before now are refused"
            );
        }
        Ok(())
    }

    // ── The grant index ─────────────────────────────────────────────────

    /// Index a new grant under its subject. A full index either gives up
    /// the subject's oldest grants of this kind, which are revoked, or
    /// refuses.
    ///
    /// A grant leaves the index only after its revocation is stored. If
    /// that write fails, the old grant is still live, still listed and
    /// still revocable, and the next admission tries again.
    pub async fn admit(
        &self,
        record: &GrantRecord,
        cap: usize,
        when_full: WhenFull,
    ) -> Result<Admitted, StoreError> {
        assert!(
            cap <= MAX_LISTED_PER_KIND,
            "cap {cap} exceeds what a listing reads"
        );
        let index = record.kind.index(&record.subject);
        let admitted = self
            .kv
            .backend()
            .zset_admit(ZsetAdmit {
                key: &index,
                member: &record.family,
                score: record.expires_at_ms,
                live_after: self.kv.now(),
                cap,
                when_full,
                expires_at: record.expires_at_ms,
            })
            .await?;
        let Admitted::Added { over_cap } = &admitted else {
            return Ok(admitted);
        };
        let stored = async {
            for family in over_cap {
                self.revoke_family(family).await?;
                // `revoke_family` unlists a grant that has a record; this
                // also drops an entry whose record is already gone.
                self.kv.backend().zset_remove(&index, family).await?;
            }
            self.save(record).await
        }
        .await;
        if let Err(error) = stored {
            // The newcomer was never issued: leave no entry that would
            // count against the subject's quota. Best effort, since the
            // store is failing; an entry left behind lists nothing and
            // expires with the grant it was for.
            if let Err(cleanup) = self.kv.backend().zset_remove(&index, &record.family).await {
                tracing::warn!(%cleanup, "could not unlist a grant that was not issued");
            }
            return Err(error);
        }
        Ok(admitted)
    }

    /// Store a grant's record, and move its index entry to its new expiry.
    pub async fn save(&self, record: &GrantRecord) -> Result<(), StoreError> {
        self.kv
            .write(&grant_key(&record.family), record, record.expires_at_ms)
            .await?;
        // Re-admitting a present member only updates its score.
        self.kv
            .backend()
            .zset_admit(ZsetAdmit {
                key: &record.kind.index(&record.subject),
                member: &record.family,
                score: record.expires_at_ms,
                live_after: self.kv.now(),
                cap: MAX_LISTED_PER_KIND,
                when_full: WhenFull::Refuse,
                expires_at: record.expires_at_ms,
            })
            .await?;
        Ok(())
    }

    pub async fn record(&self, family: &str) -> Result<Option<GrantRecord>, StoreError> {
        self.kv.read(&grant_key(family)).await
    }

    /// `subject`'s live grants of both kinds, newest expiry last.
    pub async fn list(&self, subject: &str) -> Result<Vec<GrantRecord>, StoreError> {
        let now = self.kv.now();
        let mut listed = Vec::new();
        for kind in [GrantKind::McpHost, GrantKind::Cli] {
            let families = self
                .kv
                .backend()
                .zset_live(&kind.index(subject), now, MAX_LISTED_PER_KIND)
                .await?;
            let keys: Vec<String> = families.iter().map(|family| grant_key(family)).collect();
            for record in self
                .kv
                .read_many::<GrantRecord>(&keys)
                .await?
                .into_iter()
                .flatten()
            {
                let binding = Binding {
                    subject: &record.subject,
                    epoch: &record.epoch,
                    family: &record.family,
                    session: record.session.as_deref(),
                };
                if record.subject == subject && self.is_live(binding).await? {
                    listed.push(record);
                }
            }
        }
        Ok(listed)
    }

    /// Delete a revoked grant's record, index entry and credentials.
    async fn forget(&self, record: &GrantRecord) -> Result<(), StoreError> {
        let mut keys = record.credential_keys.clone();
        keys.push(grant_key(&record.family));
        self.kv.backend().delete(&keys).await?;
        self.kv
            .backend()
            .zset_remove(&record.kind.index(&record.subject), &record.family)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(
        subject: &str,
        family: &str,
        epoch: String,
        session: Option<&str>,
        expires_at_ms: u64,
    ) -> GrantRecord {
        GrantRecord {
            family: family.to_string(),
            kind: GrantKind::McpHost,
            subject: subject.to_string(),
            client_id: Some("cli_x".to_string()),
            client_name: Some("Claude".to_string()),
            host: "claude".to_string(),
            created_at_ms: 0,
            expires_at_ms,
            session: session.map(str::to_string),
            epoch,
            credential_keys: vec![],
        }
    }

    fn binding<'a>(record: &'a GrantRecord) -> Binding<'a> {
        Binding {
            subject: &record.subject,
            epoch: &record.epoch,
            family: &record.family,
            session: record.session.as_deref(),
        }
    }

    #[tokio::test]
    async fn each_revocation_ends_exactly_what_it_names() {
        let grants = Grants::new(Kv::memory());
        let later = grants.kv.now() + 3_600_000;
        let epoch = grants.epoch("sub_a").await.unwrap();
        let a1 = record("sub_a", "fam_1", epoch.clone(), Some("sess_1"), later);
        let a2 = record("sub_a", "fam_2", epoch.clone(), Some("sess_2"), later);
        let b = record(
            "sub_b",
            "fam_3",
            grants.epoch("sub_b").await.unwrap(),
            None,
            later,
        );
        for r in [&a1, &a2, &b] {
            assert!(grants.is_live(binding(r)).await.unwrap());
        }
        grants.revoke_family("fam_1").await.unwrap();
        assert!(!grants.is_live(binding(&a1)).await.unwrap());
        assert!(grants.is_live(binding(&a2)).await.unwrap());
        grants.revoke_session("sess_2").await.unwrap();
        assert!(!grants.is_live(binding(&a2)).await.unwrap());
        assert!(grants.is_live(binding(&b)).await.unwrap());
        grants.revoke_subject("sub_b").await.unwrap();
        assert!(!grants.is_live(binding(&b)).await.unwrap());
        let reissued = record(
            "sub_b",
            "fam_4",
            grants.epoch("sub_b").await.unwrap(),
            None,
            later,
        );
        assert!(
            grants.is_live(binding(&reissued)).await.unwrap(),
            "new grants live again"
        );
    }

    #[tokio::test]
    async fn an_adopted_guest_grant_ends_with_the_adopting_session() {
        let grants = Grants::new(Kv::memory());
        let later = grants.kv.now() + 3_600_000;
        let guest = record(
            "guest_1",
            "fam_g",
            grants.epoch("guest_1").await.unwrap(),
            None,
            later,
        );
        assert_eq!(
            grants.adopt_session("guest_1", "sess_owner").await.unwrap(),
            Adoption::Adopted
        );
        assert!(grants.is_live(binding(&guest)).await.unwrap());
        grants.revoke_session("sess_owner").await.unwrap();
        assert!(!grants.is_live(binding(&guest)).await.unwrap());
        assert_eq!(
            grants.adopt_session("guest_2", "sess_owner").await.unwrap(),
            Adoption::SessionSignedOut,
            "a signed-out session adopts nothing"
        );
    }

    /// A link that failed after adopting is retried in another session.
    /// Once the first session has signed out, the guest's grants are
    /// revoked, and the retry must not bring them back.
    #[tokio::test]
    async fn a_later_adoption_never_revives_a_signed_out_guest() {
        let grants = Grants::new(Kv::memory());
        let later = grants.kv.now() + 3_600_000;
        let epoch = grants.epoch("guest_1").await.unwrap();
        let guest = record("guest_1", "fam_g", epoch, None, later);

        assert_eq!(
            grants.adopt_session("guest_1", "sess_a").await.unwrap(),
            Adoption::Adopted
        );
        // Retried while the first session is live: both now answer for it.
        assert_eq!(
            grants.adopt_session("guest_1", "sess_b").await.unwrap(),
            Adoption::Adopted
        );
        assert!(grants.is_live(binding(&guest)).await.unwrap());

        grants.revoke_session("sess_a").await.unwrap();
        assert!(!grants.is_live(binding(&guest)).await.unwrap());
        assert_eq!(
            grants.adopt_session("guest_1", "sess_c").await.unwrap(),
            Adoption::GuestRevoked
        );
        assert_eq!(
            grants.adopt_session("guest_1", "sess_b").await.unwrap(),
            Adoption::GuestRevoked,
            "a session already on the list learns the guest is revoked"
        );
        assert!(!grants.is_live(binding(&guest)).await.unwrap());
    }

    #[tokio::test]
    async fn a_guest_takes_a_bounded_number_of_adoptions() {
        let grants = Grants::new(Kv::memory());
        for index in 0..ADOPTIONS_MAX {
            assert_eq!(
                grants
                    .adopt_session("guest_1", &format!("sess_{index}"))
                    .await
                    .unwrap(),
                Adoption::Adopted
            );
        }
        assert_eq!(
            grants.adopt_session("guest_1", "sess_extra").await.unwrap(),
            Adoption::GuestRevoked
        );
        // A session already on the list is not counted twice.
        assert_eq!(
            grants.adopt_session("guest_1", "sess_0").await.unwrap(),
            Adoption::Adopted
        );
    }

    /// Two overlapping "revoke everything" calls write their floors in
    /// either order; the later second must win both ways.
    #[tokio::test]
    async fn the_sign_out_floor_never_moves_back() {
        let grants = Grants::new(Kv::memory());
        let session = |issued_at| LoginSession {
            id: "s".to_string(),
            issued_at,
        };
        grants.sign_out_everywhere("sub_a", 200).await.unwrap();
        grants.sign_out_everywhere("sub_a", 150).await.unwrap();
        assert!(
            !grants
                .session_is_live("sub_a", &session(180))
                .await
                .unwrap(),
            "an older floor written later lets nothing back in"
        );
        assert!(
            grants
                .session_is_live("sub_a", &session(200))
                .await
                .unwrap()
        );

        let (low, high) = tokio::join!(
            grants.sign_out_everywhere("sub_b", 300),
            grants.sign_out_everywhere("sub_b", 400)
        );
        low.unwrap();
        high.unwrap();
        assert!(
            !grants
                .session_is_live("sub_b", &session(399))
                .await
                .unwrap()
        );
    }

    /// "Sign out everywhere" that failed after storing its floor must be
    /// retryable with the same sign-in, until a deadline the retries
    /// themselves cannot move.
    #[tokio::test]
    async fn a_refused_session_may_retry_sign_out_everywhere_until_a_fixed_deadline() {
        let grants = Grants::new(Kv::memory());
        let session = |id: &str, issued_at| LoginSession {
            id: id.to_string(),
            issued_at,
        };
        let caller = session("s1", 1_000);
        let ask = |grants: Grants, subject: &'static str, session: LoginSession, now_secs| async move {
            grants
                .sign_out_everywhere_request(subject, &session, now_secs)
                .await
                .unwrap()
        };
        assert_eq!(
            ask(grants.clone(), "sub_a", caller.clone(), 1_000).await,
            SignOutRequest::Fresh
        );
        grants.sign_out_everywhere("sub_a", 1_001).await.unwrap();
        assert!(!grants.session_is_live("sub_a", &caller).await.unwrap());
        for (now_secs, expected) in [
            (1_001, SignOutRequest::Retry),
            (1_001 + SIGN_OUT_RETRY_SECS, SignOutRequest::Retry),
            (1_002 + SIGN_OUT_RETRY_SECS, SignOutRequest::Refused),
        ] {
            assert_eq!(
                ask(grants.clone(), "sub_a", caller.clone(), now_secs).await,
                expected,
                "at {now_secs}"
            );
        }
        // A sign-in made after the floor is live, and asks afresh.
        assert_eq!(
            ask(grants.clone(), "sub_a", session("s_new", 1_001), 1_050).await,
            SignOutRequest::Fresh
        );
        // A session that signed out by itself never may, window or not.
        grants.revoke_session("s1").await.unwrap();
        assert_eq!(
            ask(grants.clone(), "sub_a", caller.clone(), 1_001).await,
            SignOutRequest::Refused
        );
        // Nor one from before sign-outs were durable.
        grants.mark_durable_since(2_000).await.unwrap();
        assert_eq!(
            ask(grants.clone(), "sub_b", session("s2", 1_999), 2_000).await,
            SignOutRequest::Refused
        );
    }

    /// The two orders in which an approval can meet "revoke everything":
    /// floor first, then epoch. Either the approval's session check fails,
    /// or what it mints carries an epoch that is then replaced.
    #[tokio::test]
    async fn an_approval_racing_revoke_everything_is_refused_or_minted_dead() {
        let grants = Grants::new(Kv::memory());
        let later = grants.kv.now() + 3_600_000;
        let session = LoginSession {
            id: "sess_1".to_string(),
            issued_at: 100,
        };

        // The approval read its epoch and passed its session check before
        // the revocation started.
        let epoch = grants
            .live_session("sub_a", &session)
            .await
            .unwrap()
            .expect("the session is live");
        grants.sign_out_everywhere("sub_a", 101).await.unwrap();
        grants.revoke_subject("sub_a").await.unwrap();
        let minted = record("sub_a", "fam_1", epoch, Some("sess_1"), later);
        assert!(
            !grants.is_live(binding(&minted)).await.unwrap(),
            "minted under the replaced epoch"
        );

        // The approval starts between the revocation's two writes: the
        // floor is stored, the epoch not yet replaced.
        grants.sign_out_everywhere("sub_b", 101).await.unwrap();
        assert!(
            grants
                .live_session("sub_b", &session)
                .await
                .unwrap()
                .is_none(),
            "the floor is already there to refuse it"
        );
        grants.revoke_subject("sub_b").await.unwrap();
    }

    /// Evicting the oldest grant must not unlist it before its revocation
    /// is stored: a store failure in between would leave a live connection
    /// nobody can see or revoke.
    #[tokio::test]
    async fn a_grant_stays_listed_until_its_revocation_is_stored() {
        use crate::store::conformance::{Faulty, Op};
        let clock = crate::store::system_clock();
        let backend = std::sync::Arc::new(Faulty::new(clock.clone()));
        let grants = Grants::new(Kv::new(
            backend.clone(),
            std::sync::Arc::new(crate::store::Sealer::random()),
            clock,
        ));
        let now = grants.kv.now();
        let epoch = grants.epoch("sub_a").await.unwrap();
        let records: Vec<GrantRecord> = (0..3)
            .map(|i| {
                record(
                    "sub_a",
                    &format!("fam_{i}"),
                    epoch.clone(),
                    None,
                    now + 1_000 + i,
                )
            })
            .collect();
        for r in &records[..2] {
            grants.admit(r, 2, WhenFull::EvictLowest).await.unwrap();
        }
        let listed = |grants: Grants| async move {
            grants
                .list("sub_a")
                .await
                .unwrap()
                .into_iter()
                .map(|r| r.family)
                .collect::<Vec<_>>()
        };

        backend.fail(Op::Set, "revoked:family:");
        assert!(
            grants
                .admit(&records[2], 2, WhenFull::EvictLowest)
                .await
                .is_err()
        );
        backend.heal();
        assert!(
            grants.is_live(binding(&records[0])).await.unwrap(),
            "the oldest grant was not revoked"
        );
        assert_eq!(
            listed(grants.clone()).await,
            vec!["fam_0".to_string(), "fam_1".to_string()],
            "so it is still listed, and the grant that was not issued is not"
        );

        grants
            .admit(&records[2], 2, WhenFull::EvictLowest)
            .await
            .unwrap();
        assert!(!grants.is_live(binding(&records[0])).await.unwrap());
        assert_eq!(
            listed(grants.clone()).await,
            vec!["fam_1".to_string(), "fam_2".to_string()]
        );
    }

    #[tokio::test]
    async fn sign_out_everywhere_refuses_older_logins_only() {
        let grants = Grants::new(Kv::memory());
        let session = |id: &str, issued_at| LoginSession {
            id: id.to_string(),
            issued_at,
        };
        assert!(
            grants
                .session_is_live("sub_a", &session("s1", 100))
                .await
                .unwrap()
        );
        grants.sign_out_everywhere("sub_a", 200).await.unwrap();
        assert!(
            !grants
                .session_is_live("sub_a", &session("s1", 100))
                .await
                .unwrap()
        );
        assert!(
            grants
                .session_is_live("sub_a", &session("s2", 200))
                .await
                .unwrap()
        );
        assert!(
            grants
                .session_is_live("sub_b", &session("s3", 100))
                .await
                .unwrap()
        );
        grants.revoke_session("s2").await.unwrap();
        assert!(
            !grants
                .session_is_live("sub_a", &session("s2", 300))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn the_durable_floor_is_set_once() {
        let grants = Grants::new(Kv::memory());
        grants.mark_durable_since(500).await.unwrap();
        grants.mark_durable_since(900).await.unwrap();
        let session = |issued_at| LoginSession {
            id: "s".to_string(),
            issued_at,
        };
        assert!(!grants.session_is_live("sub", &session(499)).await.unwrap());
        assert!(grants.session_is_live("sub", &session(500)).await.unwrap());
    }

    #[tokio::test]
    async fn a_full_index_revokes_the_oldest_grant_and_lists_the_rest() {
        let grants = Grants::new(Kv::memory());
        let now = grants.kv.now();
        let epoch = grants.epoch("sub_a").await.unwrap();
        let records: Vec<GrantRecord> = (0..3)
            .map(|i| {
                record(
                    "sub_a",
                    &format!("fam_{i}"),
                    epoch.clone(),
                    None,
                    now + 1_000 + i,
                )
            })
            .collect();
        for r in &records {
            grants.admit(r, 2, WhenFull::EvictLowest).await.unwrap();
        }
        assert!(
            !grants.is_live(binding(&records[0])).await.unwrap(),
            "evicted is revoked"
        );
        let listed: Vec<String> = grants
            .list("sub_a")
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.family)
            .collect();
        assert_eq!(listed, vec!["fam_1".to_string(), "fam_2".to_string()]);
        grants.revoke_family("fam_2").await.unwrap();
        assert_eq!(grants.list("sub_a").await.unwrap().len(), 1);
        assert!(grants.list("sub_other").await.unwrap().is_empty());
    }
}
