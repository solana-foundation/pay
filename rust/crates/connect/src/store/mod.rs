//! Durable state for pay-connect.
//!
//! Every OAuth grant, CLI token, tenant binding and sign-out lives here, so
//! a restart or a deploy keeps every connected host connected, and more than
//! one process can serve the same users. Production runs on Redis
//! ([`redis::RedisBackend`]); tests and local development run on
//! [`memory::MemoryBackend`], which implements the same operations with the
//! same expiry rules against an injectable clock.
//!
//! Two layers:
//!
//! - [`Backend`] is a handful of storage primitives over opaque bytes. Each
//!   one is atomic on its own; the Redis implementation uses single commands
//!   or a short Lua script.
//! - [`Kv`] stores typed records through a backend, sealed with
//!   AES-256-GCM ([`seal::Sealer`]) under the record's key name. Whoever can
//!   read or write Redis still cannot read a record, forge one, or move a
//!   record to another key.
//!
//! Correctness never depends on deleting everything a revocation covers.
//! Revocations write a tombstone (a revoked grant family, a revoked login
//! session) or bump a subject's epoch, and every read checks them; deletes
//! after that are only garbage collection.

pub mod memory;
pub mod redis;
pub mod seal;

use std::sync::Arc;

use axum::http::StatusCode;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::protocol::ApiError;

pub use seal::{CookieKeys, Sealer};

/// Milliseconds since the Unix epoch. Injectable, so expiry is testable
/// without waiting; the memory backend expires keys by the same clock.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

/// The wall clock, in Unix milliseconds.
pub fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
            .unwrap_or(0)
    })
}

/// Milliseconds in `duration`, saturating.
pub fn millis(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StoreError {
    /// The backend could not be reached or refused the command.
    #[error("the state store is unavailable: {0}")]
    Unavailable(String),
    /// The memory backend reached its key limit.
    #[error("the state store is full")]
    Full,
    /// A record failed authentication or did not parse: tampered with,
    /// written under another key, or sealed with a key no longer configured.
    #[error("a stored record is unreadable")]
    Corrupt,
}

impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        tracing::error!(%error, "state store request failed");
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "temporarily_unavailable",
            "pay.sh could not reach its state store. Try again in a moment.",
        )
    }
}

/// What a capped sorted set does with a newcomer when it is full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhenFull {
    /// Make room by dropping the members with the lowest scores.
    EvictLowest,
    /// Refuse the newcomer.
    Refuse,
}

/// The result of [`Backend::zset_admit`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admitted {
    /// The member is in the set. `over_cap` names the lowest-scored other
    /// members beyond the cap, lowest first. They are **still in the set**:
    /// the caller removes each one after ending what it stands for, so a
    /// member never leaves the set while it is still live.
    Added { over_cap: Vec<String> },
    /// The set was full and refuses newcomers.
    Full,
}

/// A bounded, scored set operation: see [`Backend::zset_admit`].
#[derive(Debug, Clone)]
pub struct ZsetAdmit<'a> {
    pub key: &'a str,
    pub member: &'a str,
    /// The member's score: in this crate, always when it stops being live.
    pub score: u64,
    /// Members scored at or below this are dropped first (they are expired).
    pub live_after: u64,
    /// Most members the set holds.
    pub cap: usize,
    pub when_full: WhenFull,
    /// The set key expires no earlier than this.
    pub expires_at: u64,
}

/// Storage primitives over opaque bytes. Times are absolute Unix
/// milliseconds; a key past its expiry is gone for every operation.
#[async_trait::async_trait]
pub trait Backend: Send + Sync {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError>;
    /// Values for `keys`, in order. At most [`MAX_BATCH_KEYS`] keys.
    async fn get_many(&self, keys: &[String]) -> Result<Vec<Option<Vec<u8>>>, StoreError>;
    async fn set(&self, key: &str, value: &[u8], expires_at: u64) -> Result<(), StoreError>;
    /// Set only when the key is absent; true when it was set.
    async fn set_new(&self, key: &str, value: &[u8], expires_at: u64) -> Result<bool, StoreError>;
    /// Read and delete in one step: of two concurrent takes, one gets it.
    async fn take(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError>;
    /// At most [`MAX_BATCH_KEYS`] keys.
    async fn delete(&self, keys: &[String]) -> Result<(), StoreError>;
    /// In one step: drop expired members, then add `member` unless the set
    /// is full and refuses, and report the lowest-scored other members that
    /// are over its cap (see [`Admitted::Added`]).
    async fn zset_admit(&self, admit: ZsetAdmit<'_>) -> Result<Admitted, StoreError>;
    /// Replace `key`'s value only while it still holds `expected`, keeping
    /// its expiry; true when replaced. Of two concurrent replacements of
    /// the same value, one wins.
    async fn replace(&self, key: &str, expected: &[u8], value: &[u8]) -> Result<bool, StoreError>;
    /// Move `key`'s expiry later, never earlier; false when the key is absent.
    async fn extend(&self, key: &str, expires_at: u64) -> Result<bool, StoreError>;
    /// One page of the names of keys that hold bytes (records; not sets or
    /// counters), starting at `cursor` (0 for the first page). A key present
    /// for the whole scan is returned at least once.
    async fn scan(&self, cursor: u64, limit: usize) -> Result<Page, StoreError>;
    /// Members scored above `live_after`, lowest score first, at most `limit`.
    async fn zset_live(
        &self,
        key: &str,
        live_after: u64,
        limit: usize,
    ) -> Result<Vec<String>, StoreError>;
    async fn zset_remove(&self, key: &str, member: &str) -> Result<(), StoreError>;
    /// Change `member`'s score only while it is in the set; true when it was.
    /// One step: it never adds a member and never frees a slot, so a member
    /// another writer removed stays removed.
    async fn zset_rescore(&self, key: &str, member: &str, score: u64) -> Result<bool, StoreError>;
    /// Count one event in a fixed window; true while the window holds at
    /// most `max` events, including this one.
    async fn within_rate(&self, key: &str, window_ms: u64, max: u64) -> Result<bool, StoreError>;
}

/// One page of [`Backend::scan`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub keys: Vec<String>,
    /// The cursor of the next page; `None` after the last one.
    pub next: Option<u64>,
}

/// What [`Kv::reseal`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Resealed {
    /// Records read.
    pub scanned: u64,
    /// Records that were sealed with the previous secret and are now sealed
    /// with the current one.
    pub resealed: u64,
    /// Values neither secret opens. A rate counter is one; anything else
    /// here was unreadable before the pass and still is.
    pub unreadable: u64,
}

/// Attempts [`Kv::update`] makes. Each retry means another writer changed
/// the record in between; this many in a row is a fault, not contention.
const UPDATE_ATTEMPTS: u32 = 8;
/// Keys per [`Kv::reseal`] page: one batched read, well under [`MAX_BATCH_KEYS`].
const RESEAL_PAGE_KEYS: usize = 256;
/// Pages one [`Kv::reseal`] pass reads at most: 256 million keys, three
/// orders of magnitude above what the per-subject quotas allow at launch.
/// It bounds a cursor that never returns to its start.
const RESEAL_PAGES_MAX: u32 = 1_000_000;

/// Most keys one batched read or delete names. Every caller's batch is
/// bounded well below this by a per-subject quota.
pub const MAX_BATCH_KEYS: usize = 512;

/// Typed, sealed records over a [`Backend`].
#[derive(Clone)]
pub struct Kv {
    backend: Arc<dyn Backend>,
    sealer: Arc<Sealer>,
    clock: Clock,
}

impl Kv {
    pub fn new(backend: Arc<dyn Backend>, sealer: Arc<Sealer>, clock: Clock) -> Self {
        Self {
            backend,
            sealer,
            clock,
        }
    }

    /// A process-local store with a random sealing key, on the wall clock.
    pub fn memory() -> Self {
        Self::memory_with_clock(system_clock())
    }

    /// A process-local store with a random sealing key, on `clock`.
    pub fn memory_with_clock(clock: Clock) -> Self {
        Self::new(
            Arc::new(memory::MemoryBackend::new(clock.clone())),
            Arc::new(Sealer::random()),
            clock,
        )
    }

    pub fn now(&self) -> u64 {
        (self.clock)()
    }

    pub fn clock(&self) -> Clock {
        self.clock.clone()
    }

    pub fn backend(&self) -> &dyn Backend {
        self.backend.as_ref()
    }

    pub async fn read<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, StoreError> {
        match self.backend.get(key).await? {
            Some(sealed) => self.open(key, &sealed).map(Some),
            None => Ok(None),
        }
    }

    /// Records for `keys`, in order; at most [`MAX_BATCH_KEYS`].
    pub async fn read_many<T: DeserializeOwned>(
        &self,
        keys: &[String],
    ) -> Result<Vec<Option<T>>, StoreError> {
        assert!(keys.len() <= MAX_BATCH_KEYS, "batch of {} keys", keys.len());
        let values = self.backend.get_many(keys).await?;
        assert_eq!(
            values.len(),
            keys.len(),
            "backend answered a different batch"
        );
        keys.iter()
            .zip(values)
            .map(|(key, value)| value.map(|sealed| self.open(key, &sealed)).transpose())
            .collect()
    }

    pub async fn write<T: Serialize>(
        &self,
        key: &str,
        record: &T,
        expires_at: u64,
    ) -> Result<(), StoreError> {
        self.backend
            .set(key, &self.seal(key, record)?, expires_at)
            .await
    }

    /// Write only when nothing is stored under `key`; true when written.
    pub async fn write_new<T: Serialize>(
        &self,
        key: &str,
        record: &T,
        expires_at: u64,
    ) -> Result<bool, StoreError> {
        self.backend
            .set_new(key, &self.seal(key, record)?, expires_at)
            .await
    }

    /// Move `key`'s expiry later, never earlier; false when it is absent.
    pub async fn extend(&self, key: &str, expires_at: u64) -> Result<bool, StoreError> {
        self.backend.extend(key, expires_at).await
    }

    /// Change a record as a function of its current value, atomically:
    /// `next` sees what is stored and returns what to store, or `None` to
    /// leave it. A concurrent writer makes this read again, so of two
    /// updates neither is lost. The record expires no earlier than
    /// `expires_at`.
    pub async fn update<T, F>(&self, key: &str, expires_at: u64, next: F) -> Result<(), StoreError>
    where
        T: Serialize + DeserializeOwned,
        F: Fn(Option<&T>) -> Option<T>,
    {
        self.update_with(key, expires_at, |current| (next(current), ()))
            .await
    }

    /// [`Kv::update`], also returning what `decide` concluded from the
    /// value it last saw: the one its write, if any, replaced. That is how
    /// a caller learns why nothing was written, or what exactly was.
    pub async fn update_with<T, R, F>(
        &self,
        key: &str,
        expires_at: u64,
        decide: F,
    ) -> Result<R, StoreError>
    where
        T: Serialize + DeserializeOwned,
        F: Fn(Option<&T>) -> (Option<T>, R),
    {
        for _ in 0..UPDATE_ATTEMPTS {
            let stored = self.backend.get(key).await?;
            let current: Option<T> = stored
                .as_deref()
                .map(|sealed| self.open(key, sealed))
                .transpose()?;
            let (record, outcome) = decide(current.as_ref());
            let Some(record) = record else {
                return Ok(outcome);
            };
            let sealed = self.seal(key, &record)?;
            let written = match &stored {
                None => self.backend.set_new(key, &sealed, expires_at).await?,
                Some(expected) => self.backend.replace(key, expected, &sealed).await?,
            };
            if written {
                if stored.is_some() {
                    // False only when the record expired this instant; the
                    // next read then finds nothing, which is its meaning.
                    self.backend.extend(key, expires_at).await?;
                }
                return Ok(outcome);
            }
        }
        Err(StoreError::Unavailable(format!(
            "`{key}` changed under {UPDATE_ATTEMPTS} consecutive updates"
        )))
    }

    /// Change a record that exists, as [`Kv::update_with`] does, keeping
    /// its expiry: one compare-and-swap and nothing after it, so a write
    /// that happened is never reported as a failure. For records whose
    /// expiry was fixed when they were created. `decide` is not asked to
    /// create one: for an absent record it must return `None`.
    pub async fn revise_with<T, R, F>(&self, key: &str, decide: F) -> Result<R, StoreError>
    where
        T: Serialize + DeserializeOwned,
        F: Fn(Option<&T>) -> (Option<T>, R),
    {
        for _ in 0..UPDATE_ATTEMPTS {
            let stored = self.backend.get(key).await?;
            let current: Option<T> = stored
                .as_deref()
                .map(|sealed| self.open(key, sealed))
                .transpose()?;
            let (record, outcome) = decide(current.as_ref());
            let Some(record) = record else {
                return Ok(outcome);
            };
            let expected = stored
                .as_deref()
                .expect("a revision changes a record that exists; it never creates one");
            let sealed = self.seal(key, &record)?;
            if self.backend.replace(key, expected, &sealed).await? {
                return Ok(outcome);
            }
        }
        Err(StoreError::Unavailable(format!(
            "`{key}` changed under {UPDATE_ATTEMPTS} consecutive updates"
        )))
    }

    /// Whether a previous secret is configured: a rotation is under way.
    pub fn is_rotating(&self) -> bool {
        self.sealer.has_previous()
    }

    /// Rewrite every record sealed with the previous secret under the
    /// current one, keeping each record's expiry.
    ///
    /// A process still running the previous secret as its current one
    /// keeps sealing with it, behind this pass or over what it just
    /// resealed. So the previous secret opens nothing only after a pass
    /// that *started* once the last such process had stopped: one pass
    /// during a rolling deploy is not enough, the next start's is.
    pub async fn reseal(&self) -> Result<Resealed, StoreError> {
        let mut done = Resealed::default();
        let mut cursor = 0_u64;
        for _ in 0..RESEAL_PAGES_MAX {
            let page = self.backend.scan(cursor, RESEAL_PAGE_KEYS).await?;
            // A scan's page size is a hint: split what it returned.
            for keys in page.keys.chunks(RESEAL_PAGE_KEYS) {
                let values = self.backend.get_many(keys).await?;
                assert_eq!(
                    values.len(),
                    keys.len(),
                    "backend answered a different batch"
                );
                for (key, sealed) in keys.iter().zip(values) {
                    // Gone between the scan and the read: expired or consumed.
                    let Some(sealed) = sealed else { continue };
                    done.scanned += 1;
                    match self.sealer.open_by(key.as_bytes(), &sealed) {
                        Some((seal::SealedBy::Current, _)) => {}
                        Some((seal::SealedBy::Previous, plain)) => {
                            let resealed = self.sealer.seal(key.as_bytes(), &plain);
                            // False when a writer replaced the record in
                            // between. A writer still on the previous
                            // secret may have sealed it with that again,
                            // which the next pass picks up.
                            if self.backend.replace(key, &sealed, &resealed).await? {
                                done.resealed += 1;
                            }
                        }
                        None => done.unreadable += 1,
                    }
                }
            }
            match page.next {
                Some(next) => cursor = next,
                None => return Ok(done),
            }
        }
        Err(StoreError::Unavailable(format!(
            "the key scan did not finish within {RESEAL_PAGES_MAX} pages"
        )))
    }

    /// Read and delete in one step.
    pub async fn take<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, StoreError> {
        match self.backend.take(key).await? {
            Some(sealed) => self.open(key, &sealed).map(Some),
            None => Ok(None),
        }
    }

    fn seal<T: Serialize>(&self, key: &str, record: &T) -> Result<Vec<u8>, StoreError> {
        let plain = serde_json::to_vec(record).map_err(|_| StoreError::Corrupt)?;
        Ok(self.sealer.seal(key.as_bytes(), &plain))
    }

    fn open<T: DeserializeOwned>(&self, key: &str, sealed: &[u8]) -> Result<T, StoreError> {
        let plain = self.sealer.open(key.as_bytes(), sealed).ok_or_else(|| {
            tracing::error!(key, "stored record failed authentication");
            StoreError::Corrupt
        })?;
        serde_json::from_slice(&plain).map_err(|_| {
            tracing::error!(key, "stored record did not parse");
            StoreError::Corrupt
        })
    }
}

#[cfg(test)]
pub(crate) mod conformance;

/// Where state lives, from the environment.
pub const STORE_URL_ENV: &str = "PAY_CONNECT_STORE_URL";
/// PEM of the store's server CA, for `rediss://` to Memorystore.
pub const STORE_CA_ENV: &str = "PAY_CONNECT_STORE_CA_PEM";
/// At least 32 bytes; seals stored records and signs browser cookies.
pub const SECRET_ENV: &str = "PAY_CONNECT_SECRET";
/// The secret being rotated out: still opens records and cookies.
pub const SECRET_PREVIOUS_ENV: &str = "PAY_CONNECT_SECRET_PREVIOUS";
/// The explicit opt-in to process-local state.
pub const MEMORY_URL: &str = "memory://";

/// The configured store and cookie keys.
pub struct Configured {
    pub kv: Kv,
    pub cookies: CookieKeys,
    /// False for `memory://`: state dies with the process.
    pub durable: bool,
}

/// Connect to the store `PAY_CONNECT_STORE_URL` names. There is no
/// default: production must say Redis, and process-local state must be
/// asked for by name (`memory://`), so a missing variable never silently
/// loses every connection on the next deploy.
pub async fn from_env() -> Result<Configured, String> {
    let env = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let url = env(STORE_URL_ENV).ok_or_else(|| {
        format!("{STORE_URL_ENV} is required: a rediss:// URL, or {MEMORY_URL} for local runs")
    })?;
    let clock = system_clock();
    if url == MEMORY_URL {
        tracing::warn!(
            "{STORE_URL_ENV}={MEMORY_URL}: every connection ends when this process does"
        );
        let cookies = match env(SECRET_ENV) {
            Some(secret) => CookieKeys::from_secrets(secret.as_bytes(), None)?,
            None => CookieKeys::random(),
        };
        return Ok(Configured {
            kv: Kv::memory_with_clock(clock),
            cookies,
            durable: false,
        });
    }
    let secret =
        env(SECRET_ENV).ok_or_else(|| format!("{SECRET_ENV} is required with a durable store"))?;
    let previous = env(SECRET_PREVIOUS_ENV);
    let sealer = Sealer::from_secrets(secret.as_bytes(), previous.as_deref().map(str::as_bytes))?;
    let cookies =
        CookieKeys::from_secrets(secret.as_bytes(), previous.as_deref().map(str::as_bytes))?;
    let backend = redis::RedisBackend::connect(&redis::RedisConfig {
        url,
        ca_pem: env(STORE_CA_ENV).map(String::into_bytes),
    })
    .await
    .map_err(|error| error.to_string())?;
    Ok(Configured {
        kv: Kv::new(Arc::new(backend), Arc::new(sealer), clock),
        cookies,
        durable: true,
    })
}
