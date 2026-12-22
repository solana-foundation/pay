//! A process-local [`Backend`] for tests and local development. It keeps
//! Redis's semantics for every operation pay-connect uses, including expiry,
//! measured by the injected [`Clock`].

use std::collections::HashMap;
use std::sync::Mutex;

use super::{Admitted, Backend, Clock, MAX_BATCH_KEYS, Page, StoreError, WhenFull, ZsetAdmit};

/// Most keys held at once. Local runs and tests stay far below this; it
/// only stops a runaway loop from exhausting the machine's memory.
const MAX_KEYS: usize = 1_000_000;

enum Value {
    Bytes(Vec<u8>),
    Counter(u64),
    /// Member to score.
    Zset(HashMap<String, u64>),
}

struct Slot {
    value: Value,
    /// Unix milliseconds; `None` never expires.
    expires_at: Option<u64>,
}

pub struct MemoryBackend {
    clock: Clock,
    slots: Mutex<HashMap<String, Slot>>,
}

impl MemoryBackend {
    pub fn new(clock: Clock) -> Self {
        Self {
            clock,
            slots: Mutex::default(),
        }
    }

    fn with<T>(
        &self,
        work: impl FnOnce(&mut Slots<'_>) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let now = (self.clock)();
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        work(&mut Slots {
            map: &mut slots,
            now,
        })
    }
}

/// The key map as of one instant: expired slots read as absent.
struct Slots<'a> {
    map: &'a mut HashMap<String, Slot>,
    now: u64,
}

impl Slots<'_> {
    fn live(&mut self, key: &str) -> Option<&mut Slot> {
        let expired = self
            .map
            .get(key)
            .is_some_and(|slot| slot.expires_at.is_some_and(|at| at <= self.now));
        if expired {
            self.map.remove(key);
        }
        self.map.get_mut(key)
    }

    fn insert(&mut self, key: &str, slot: Slot) -> Result<(), StoreError> {
        if !self.map.contains_key(key) && self.map.len() >= MAX_KEYS {
            let now = self.now;
            self.map
                .retain(|_, slot| slot.expires_at.is_none_or(|at| at > now));
            if self.map.len() >= MAX_KEYS {
                return Err(StoreError::Full);
            }
        }
        self.map.insert(key.to_string(), slot);
        Ok(())
    }

    fn bytes(&mut self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        match self.live(key).map(|slot| &slot.value) {
            Some(Value::Bytes(bytes)) => Ok(Some(bytes.clone())),
            Some(_) => Err(wrong_type(key)),
            None => Ok(None),
        }
    }
}

fn wrong_type(key: &str) -> StoreError {
    StoreError::Unavailable(format!("WRONGTYPE operation against `{key}`"))
}

#[async_trait::async_trait]
impl Backend for MemoryBackend {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        self.with(|slots| slots.bytes(key))
    }

    async fn get_many(&self, keys: &[String]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        assert!(keys.len() <= MAX_BATCH_KEYS, "batch of {} keys", keys.len());
        self.with(|slots| keys.iter().map(|key| slots.bytes(key)).collect())
    }

    async fn set(&self, key: &str, value: &[u8], expires_at: u64) -> Result<(), StoreError> {
        self.with(|slots| {
            slots.insert(
                key,
                Slot {
                    value: Value::Bytes(value.to_vec()),
                    expires_at: Some(expires_at),
                },
            )
        })
    }

    async fn set_new(&self, key: &str, value: &[u8], expires_at: u64) -> Result<bool, StoreError> {
        self.with(|slots| {
            if slots.live(key).is_some() {
                return Ok(false);
            }
            slots.insert(
                key,
                Slot {
                    value: Value::Bytes(value.to_vec()),
                    expires_at: Some(expires_at),
                },
            )?;
            Ok(true)
        })
    }

    async fn take(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        self.with(|slots| {
            let value = slots.bytes(key)?;
            slots.map.remove(key);
            Ok(value)
        })
    }

    async fn delete(&self, keys: &[String]) -> Result<(), StoreError> {
        assert!(keys.len() <= MAX_BATCH_KEYS, "batch of {} keys", keys.len());
        self.with(|slots| {
            for key in keys {
                slots.map.remove(key);
            }
            Ok(())
        })
    }

    async fn zset_admit(&self, admit: ZsetAdmit<'_>) -> Result<Admitted, StoreError> {
        assert!(admit.cap > 0, "a capped set holds at least one member");
        self.with(|slots| {
            if slots.live(admit.key).is_none() {
                slots.insert(
                    admit.key,
                    Slot {
                        value: Value::Zset(HashMap::new()),
                        expires_at: Some(admit.expires_at),
                    },
                )?;
            }
            let slot = slots.live(admit.key).expect("inserted above");
            slot.expires_at = slot.expires_at.map(|at| at.max(admit.expires_at));
            let Value::Zset(members) = &mut slot.value else {
                return Err(wrong_type(admit.key));
            };
            members.retain(|_, score| *score > admit.live_after);
            let present = members.contains_key(admit.member);
            if !present && members.len() >= admit.cap && admit.when_full == WhenFull::Refuse {
                return Ok(Admitted::Full);
            }
            members.insert(admit.member.to_string(), admit.score);
            let over = members.len().saturating_sub(admit.cap);
            let mut others: Vec<(&String, &u64)> = members
                .iter()
                .filter(|(member, _)| member.as_str() != admit.member)
                .collect();
            others.sort_by(|a, b| a.1.cmp(b.1).then_with(|| a.0.cmp(b.0)));
            let over_cap = others
                .into_iter()
                .take(over)
                .map(|(member, _)| member.clone())
                .collect();
            Ok(Admitted::Added { over_cap })
        })
    }

    async fn replace(&self, key: &str, expected: &[u8], value: &[u8]) -> Result<bool, StoreError> {
        self.with(|slots| match slots.live(key) {
            Some(slot) => match &mut slot.value {
                Value::Bytes(bytes) if bytes.as_slice() == expected => {
                    *bytes = value.to_vec();
                    Ok(true)
                }
                Value::Bytes(_) => Ok(false),
                _ => Err(wrong_type(key)),
            },
            None => Ok(false),
        })
    }

    async fn extend(&self, key: &str, expires_at: u64) -> Result<bool, StoreError> {
        self.with(|slots| match slots.live(key) {
            Some(slot) => {
                // A slot with no expiry already outlives any time.
                slot.expires_at = slot.expires_at.map(|at| at.max(expires_at));
                Ok(true)
            }
            None => Ok(false),
        })
    }

    async fn scan(&self, cursor: u64, limit: usize) -> Result<Page, StoreError> {
        assert!(limit > 0, "a page holds at least one key");
        self.with(|slots| {
            let now = slots.now;
            // The cursor is a position in key order. Like Redis's, it only
            // promises keys that exist for the whole scan.
            let mut names: Vec<&String> = slots
                .map
                .iter()
                .filter(|(_, slot)| {
                    matches!(slot.value, Value::Bytes(_))
                        && slot.expires_at.is_none_or(|at| at > now)
                })
                .map(|(name, _)| name)
                .collect();
            names.sort();
            let start = usize::try_from(cursor)
                .unwrap_or(usize::MAX)
                .min(names.len());
            let end = start.saturating_add(limit).min(names.len());
            Ok(Page {
                keys: names[start..end]
                    .iter()
                    .map(|name| (*name).clone())
                    .collect(),
                next: (end < names.len()).then_some(end as u64),
            })
        })
    }

    async fn zset_live(
        &self,
        key: &str,
        live_after: u64,
        limit: usize,
    ) -> Result<Vec<String>, StoreError> {
        self.with(|slots| {
            let Some(slot) = slots.live(key) else {
                return Ok(Vec::new());
            };
            let Value::Zset(members) = &slot.value else {
                return Err(wrong_type(key));
            };
            let mut live: Vec<(&String, &u64)> = members
                .iter()
                .filter(|(_, score)| **score > live_after)
                .collect();
            live.sort_by(|a, b| a.1.cmp(b.1).then_with(|| a.0.cmp(b.0)));
            Ok(live
                .into_iter()
                .take(limit)
                .map(|(member, _)| member.clone())
                .collect())
        })
    }

    async fn zset_remove(&self, key: &str, member: &str) -> Result<(), StoreError> {
        self.with(|slots| {
            if let Some(slot) = slots.live(key) {
                let Value::Zset(members) = &mut slot.value else {
                    return Err(wrong_type(key));
                };
                members.remove(member);
            }
            Ok(())
        })
    }

    async fn zset_rescore(&self, key: &str, member: &str, score: u64) -> Result<bool, StoreError> {
        self.with(|slots| {
            let Some(slot) = slots.live(key) else {
                return Ok(false);
            };
            let Value::Zset(members) = &mut slot.value else {
                return Err(wrong_type(key));
            };
            match members.get_mut(member) {
                Some(current) => {
                    *current = score;
                    Ok(true)
                }
                None => Ok(false),
            }
        })
    }

    async fn within_rate(&self, key: &str, window_ms: u64, max: u64) -> Result<bool, StoreError> {
        self.with(|slots| {
            let window_ends = slots.now.saturating_add(window_ms);
            if let Some(slot) = slots.live(key) {
                let Value::Counter(count) = &mut slot.value else {
                    return Err(wrong_type(key));
                };
                *count = count.saturating_add(1);
                return Ok(*count <= max);
            }
            slots.insert(
                key,
                Slot {
                    value: Value::Counter(1),
                    expires_at: Some(window_ends),
                },
            )?;
            Ok(1 <= max)
        })
    }
}
