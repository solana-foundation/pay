//! The production [`Backend`]: Redis (Memorystore), over TLS with AUTH.
//!
//! Every key is prefixed with [`KEY_PREFIX`], so pay-connect can share an
//! instance with nothing and still be told apart in a dump. Single-command
//! operations are atomic in Redis; the two compound ones run as Lua scripts.

use std::time::Duration;

use redis::aio::ConnectionManager;

use super::{Admitted, Backend, MAX_BATCH_KEYS, Page, StoreError, WhenFull, ZsetAdmit};

/// Namespace and schema version of every key pay-connect writes.
pub const KEY_PREFIX: &str = "pay-connect:v1:";
/// Redis answers in about a millisecond inside the VPC; a command that takes
/// this long means the instance is failing over, and the request should fail
/// fast rather than hold a user's page.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(5);
/// Reconnection attempts before a command reports the store unavailable.
const RECONNECT_ATTEMPTS: usize = 3;

/// See [`Backend::zset_admit`]. KEYS[1] the set; ARGV member, score,
/// live_after, cap, refuse (1/0), expires_at.
const ZSET_ADMIT: &str = r#"
redis.call('ZREMRANGEBYSCORE', KEYS[1], '-inf', ARGV[3])
local cap = tonumber(ARGV[4])
local present = redis.call('ZSCORE', KEYS[1], ARGV[1])
if not present and ARGV[5] == '1' and redis.call('ZCARD', KEYS[1]) >= cap then
  return false
end
redis.call('ZADD', KEYS[1], ARGV[2], ARGV[1])
local over_cap = {}
local over = redis.call('ZCARD', KEYS[1]) - cap
if over > 0 then
  local lowest = redis.call('ZRANGE', KEYS[1], 0, over)
  for _, member in ipairs(lowest) do
    if #over_cap < over and member ~= ARGV[1] then
      table.insert(over_cap, member)
    end
  end
end
if redis.call('PTTL', KEYS[1]) < 0 then
  redis.call('PEXPIREAT', KEYS[1], ARGV[6])
else
  redis.call('PEXPIREAT', KEYS[1], ARGV[6], 'GT')
end
return over_cap
"#;

/// See [`Backend::zset_rescore`]. KEYS[1] the set; ARGV member, score.
const ZSET_RESCORE: &str = r#"
if redis.call('ZSCORE', KEYS[1], ARGV[1]) then
  redis.call('ZADD', KEYS[1], 'XX', ARGV[2], ARGV[1])
  return 1
end
return 0
"#;

/// See [`Backend::replace`]. KEYS[1] the record; ARGV expected, value.
const REPLACE: &str = r#"
if redis.call('GET', KEYS[1]) == ARGV[1] then
  redis.call('SET', KEYS[1], ARGV[2], 'KEEPTTL')
  return 1
end
return 0
"#;

/// See [`Backend::extend`]. KEYS[1] the key; ARGV expires_at.
const EXTEND: &str = r#"
if redis.call('EXISTS', KEYS[1]) == 0 then
  return 0
end
redis.call('PEXPIREAT', KEYS[1], ARGV[1], 'GT')
return 1
"#;

/// See [`Backend::within_rate`]. KEYS[1] the window counter; ARGV window_ms.
const WITHIN_RATE: &str = r#"
local count = redis.call('INCR', KEYS[1])
if count == 1 then
  redis.call('PEXPIRE', KEYS[1], ARGV[1])
end
return count
"#;

#[derive(Clone)]
pub struct RedisBackend {
    connection: ConnectionManager,
    zset_admit: redis::Script,
    zset_rescore: redis::Script,
    within_rate: redis::Script,
    replace: redis::Script,
    extend: redis::Script,
}

/// How to reach the store, from the environment.
#[derive(Debug, Clone)]
pub struct RedisConfig {
    /// `rediss://:<auth>@host:port` in production; `redis://` locally.
    pub url: String,
    /// PEM of the server CA to trust instead of the system roots: required
    /// for Memorystore, whose server certificates chain to a per-instance CA.
    pub ca_pem: Option<Vec<u8>>,
}

impl RedisBackend {
    pub async fn connect(config: &RedisConfig) -> Result<Self, StoreError> {
        let client = match &config.ca_pem {
            Some(pem) => {
                if !config.url.starts_with("rediss://") {
                    return Err(StoreError::Unavailable(
                        "a server CA is configured, so the store URL must be rediss://".into(),
                    ));
                }
                redis::Client::build_with_tls(
                    config.url.as_str(),
                    redis::TlsCertificates {
                        client_tls: None,
                        root_cert: Some(pem.clone()),
                    },
                )
            }
            None => redis::Client::open(config.url.as_str()),
        }
        .map_err(|error| StoreError::Unavailable(format!("invalid store URL: {error}")))?;
        let manager_config = redis::aio::ConnectionManagerConfig::new()
            .set_response_timeout(RESPONSE_TIMEOUT)
            .set_connection_timeout(CONNECTION_TIMEOUT)
            .set_number_of_retries(RECONNECT_ATTEMPTS);
        let connection = client
            .get_connection_manager_with_config(manager_config)
            .await
            .map_err(unavailable)?;
        let backend = Self {
            connection,
            zset_admit: redis::Script::new(ZSET_ADMIT),
            zset_rescore: redis::Script::new(ZSET_RESCORE),
            within_rate: redis::Script::new(WITHIN_RATE),
            replace: redis::Script::new(REPLACE),
            extend: redis::Script::new(EXTEND),
        };
        backend.check_eviction_policy().await?;
        Ok(backend)
    }

    /// Refuse to start on an instance that may evict keys: an evicted
    /// tombstone would bring a revoked grant back to life.
    async fn check_eviction_policy(&self) -> Result<(), StoreError> {
        let reply: Result<Vec<String>, _> = redis::cmd("CONFIG")
            .arg("GET")
            .arg("maxmemory-policy")
            .query_async(&mut self.connection.clone())
            .await;
        match reply {
            Ok(pair) => match pair.get(1).map(String::as_str) {
                Some("noeviction") => Ok(()),
                Some(policy) => Err(StoreError::Unavailable(format!(
                    "maxmemory-policy is `{policy}`; pay-connect needs `noeviction` so a \
                     revocation can never be evicted"
                ))),
                None => Err(StoreError::Unavailable(
                    "CONFIG GET maxmemory-policy returned nothing".into(),
                )),
            },
            // Memorystore does not allow CONFIG; its policy is set in
            // Terraform (`maxmemory-policy = noeviction`) and checked there.
            Err(error) if error.kind() == redis::ErrorKind::ResponseError => {
                tracing::info!("CONFIG is unavailable; trusting the provisioned eviction policy");
                Ok(())
            }
            Err(error) => Err(unavailable(error)),
        }
    }

    fn connection(&self) -> ConnectionManager {
        self.connection.clone()
    }
}

fn key(name: &str) -> String {
    format!("{KEY_PREFIX}{name}")
}

fn unavailable(error: redis::RedisError) -> StoreError {
    StoreError::Unavailable(error.to_string())
}

#[async_trait::async_trait]
impl Backend for RedisBackend {
    async fn get(&self, name: &str) -> Result<Option<Vec<u8>>, StoreError> {
        redis::cmd("GET")
            .arg(key(name))
            .query_async(&mut self.connection())
            .await
            .map_err(unavailable)
    }

    async fn get_many(&self, names: &[String]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        assert!(
            names.len() <= MAX_BATCH_KEYS,
            "batch of {} keys",
            names.len()
        );
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let keys: Vec<String> = names.iter().map(|name| key(name)).collect();
        redis::cmd("MGET")
            .arg(keys)
            .query_async(&mut self.connection())
            .await
            .map_err(unavailable)
    }

    async fn set(&self, name: &str, value: &[u8], expires_at: u64) -> Result<(), StoreError> {
        redis::cmd("SET")
            .arg(key(name))
            .arg(value)
            .arg("PXAT")
            .arg(expires_at)
            .query_async(&mut self.connection())
            .await
            .map_err(unavailable)
    }

    async fn set_new(&self, name: &str, value: &[u8], expires_at: u64) -> Result<bool, StoreError> {
        let reply: Option<String> = redis::cmd("SET")
            .arg(key(name))
            .arg(value)
            .arg("NX")
            .arg("PXAT")
            .arg(expires_at)
            .query_async(&mut self.connection())
            .await
            .map_err(unavailable)?;
        Ok(reply.is_some())
    }

    async fn take(&self, name: &str) -> Result<Option<Vec<u8>>, StoreError> {
        redis::cmd("GETDEL")
            .arg(key(name))
            .query_async(&mut self.connection())
            .await
            .map_err(unavailable)
    }

    async fn delete(&self, names: &[String]) -> Result<(), StoreError> {
        assert!(
            names.len() <= MAX_BATCH_KEYS,
            "batch of {} keys",
            names.len()
        );
        if names.is_empty() {
            return Ok(());
        }
        let keys: Vec<String> = names.iter().map(|name| key(name)).collect();
        redis::cmd("DEL")
            .arg(keys)
            .query_async(&mut self.connection())
            .await
            .map_err(unavailable)
    }

    async fn zset_admit(&self, admit: ZsetAdmit<'_>) -> Result<Admitted, StoreError> {
        assert!(admit.cap > 0, "a capped set holds at least one member");
        let refuse = u8::from(admit.when_full == WhenFull::Refuse);
        let reply: Option<Vec<String>> = self
            .zset_admit
            .key(key(admit.key))
            .arg(admit.member)
            .arg(admit.score)
            .arg(admit.live_after)
            .arg(admit.cap)
            .arg(refuse)
            .arg(admit.expires_at)
            .invoke_async(&mut self.connection())
            .await
            .map_err(unavailable)?;
        Ok(match reply {
            Some(over_cap) => Admitted::Added { over_cap },
            None => Admitted::Full,
        })
    }

    async fn replace(&self, name: &str, expected: &[u8], value: &[u8]) -> Result<bool, StoreError> {
        let replaced: u8 = self
            .replace
            .key(key(name))
            .arg(expected)
            .arg(value)
            .invoke_async(&mut self.connection())
            .await
            .map_err(unavailable)?;
        Ok(replaced == 1)
    }

    async fn extend(&self, name: &str, expires_at: u64) -> Result<bool, StoreError> {
        let present: u8 = self
            .extend
            .key(key(name))
            .arg(expires_at)
            .invoke_async(&mut self.connection())
            .await
            .map_err(unavailable)?;
        Ok(present == 1)
    }

    async fn scan(&self, cursor: u64, limit: usize) -> Result<Page, StoreError> {
        assert!(limit > 0, "a page holds at least one key");
        let (next, keys): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(format!("{KEY_PREFIX}*"))
            .arg("COUNT")
            .arg(limit)
            .arg("TYPE")
            .arg("string")
            .query_async(&mut self.connection())
            .await
            .map_err(unavailable)?;
        Ok(Page {
            keys: keys
                .into_iter()
                .filter_map(|name| name.strip_prefix(KEY_PREFIX).map(str::to_string))
                .collect(),
            // Redis ends a scan by returning the cursor it started from.
            next: (next != 0).then_some(next),
        })
    }

    async fn zset_live(
        &self,
        name: &str,
        live_after: u64,
        limit: usize,
    ) -> Result<Vec<String>, StoreError> {
        redis::cmd("ZRANGE")
            .arg(key(name))
            .arg(format!("({live_after}"))
            .arg("+inf")
            .arg("BYSCORE")
            .arg("LIMIT")
            .arg(0)
            .arg(limit)
            .query_async(&mut self.connection())
            .await
            .map_err(unavailable)
    }

    async fn zset_remove(&self, name: &str, member: &str) -> Result<(), StoreError> {
        redis::cmd("ZREM")
            .arg(key(name))
            .arg(member)
            .query_async(&mut self.connection())
            .await
            .map_err(unavailable)
    }

    async fn zset_rescore(&self, name: &str, member: &str, score: u64) -> Result<bool, StoreError> {
        let present: u8 = self
            .zset_rescore
            .key(key(name))
            .arg(member)
            .arg(score)
            .invoke_async(&mut self.connection())
            .await
            .map_err(unavailable)?;
        Ok(present == 1)
    }

    async fn within_rate(&self, name: &str, window_ms: u64, max: u64) -> Result<bool, StoreError> {
        let count: u64 = self
            .within_rate
            .key(key(name))
            .arg(window_ms)
            .invoke_async(&mut self.connection())
            .await
            .map_err(unavailable)?;
        Ok(count <= max)
    }
}
