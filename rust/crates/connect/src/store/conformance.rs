//! One behavioural suite, run against both backends: the memory backend
//! the unit tests use must answer exactly as Redis does in production.
//! Redis cases spawn a throwaway `redis-server`, and are skipped with a
//! note when it is not installed (CI installs it).

use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::redis::{RedisBackend, RedisConfig};
use super::*;

pub(crate) struct RedisProcess(Child, pub(crate) u16);

impl Drop for RedisProcess {
    fn drop(&mut self) {
        // Best effort: the process may already have exited.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Spawn a throwaway redis-server, or `None` when it isn't installed.
pub(crate) async fn spawn_redis() -> Option<RedisProcess> {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .ok()?
        .local_addr()
        .ok()?
        .port();
    let child = Command::new("redis-server")
        .args(["--bind", "127.0.0.1", "--port", &port.to_string()])
        .args([
            "--save",
            "",
            "--appendonly",
            "no",
            "--maxmemory-policy",
            "noeviction",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(child) = child else {
        eprintln!("skipping: redis-server not installed");
        return None;
    };
    let process = RedisProcess(child, port);
    // Five seconds: a cold redis-server listens within a few milliseconds.
    for _ in 0..250 {
        if tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_ok()
        {
            return Some(process);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("redis-server did not start");
}

/// A clock tests move by hand; starts at a realistic Unix time so Redis
/// accepts the absolute expiries it derives.
pub(crate) fn manual_clock() -> (Clock, Arc<AtomicU64>) {
    let start = system_clock()();
    let now = Arc::new(AtomicU64::new(start));
    let read = now.clone();
    (Arc::new(move || read.load(Ordering::SeqCst)), now)
}

/// A store operation [`Faulty`] can be told to fail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    Get,
    GetMany,
    Set,
    SetNew,
    Replace,
    Extend,
    Delete,
    ZsetRemove,
}

/// A memory backend that fails one kind of operation on keys with a given
/// prefix while armed: what a store outage leaves behind, deterministically.
pub(crate) struct Faulty {
    inner: memory::MemoryBackend,
    fault: std::sync::Mutex<Option<(Op, &'static str)>>,
}

impl Faulty {
    pub(crate) fn new(clock: Clock) -> Self {
        Self {
            inner: memory::MemoryBackend::new(clock),
            fault: std::sync::Mutex::new(None),
        }
    }

    /// Fail every `op` on a key starting with `key_prefix` until [`Self::heal`].
    pub(crate) fn fail(&self, op: Op, key_prefix: &'static str) {
        *self.fault.lock().expect("no test panics holding this") = Some((op, key_prefix));
    }

    pub(crate) fn heal(&self) {
        *self.fault.lock().expect("no test panics holding this") = None;
    }

    fn check<'a>(&self, op: Op, keys: impl IntoIterator<Item = &'a str>) -> Result<(), StoreError> {
        let fault = *self.fault.lock().expect("no test panics holding this");
        match fault {
            Some((failing, prefix))
                if failing == op && keys.into_iter().any(|key| key.starts_with(prefix)) =>
            {
                Err(StoreError::Unavailable("injected fault".to_string()))
            }
            _ => Ok(()),
        }
    }
}

#[async_trait::async_trait]
impl Backend for Faulty {
    async fn get(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        self.check(Op::Get, [key])?;
        self.inner.get(key).await
    }
    async fn get_many(&self, keys: &[String]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        self.check(Op::GetMany, keys.iter().map(String::as_str))?;
        self.inner.get_many(keys).await
    }
    async fn set(&self, key: &str, value: &[u8], expires_at: u64) -> Result<(), StoreError> {
        self.check(Op::Set, [key])?;
        self.inner.set(key, value, expires_at).await
    }
    async fn set_new(&self, key: &str, value: &[u8], expires_at: u64) -> Result<bool, StoreError> {
        self.check(Op::SetNew, [key])?;
        self.inner.set_new(key, value, expires_at).await
    }
    async fn take(&self, key: &str) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.take(key).await
    }
    async fn delete(&self, keys: &[String]) -> Result<(), StoreError> {
        self.check(Op::Delete, keys.iter().map(String::as_str))?;
        self.inner.delete(keys).await
    }
    async fn zset_admit(&self, admit: ZsetAdmit<'_>) -> Result<Admitted, StoreError> {
        self.inner.zset_admit(admit).await
    }
    async fn replace(&self, key: &str, expected: &[u8], value: &[u8]) -> Result<bool, StoreError> {
        self.check(Op::Replace, [key])?;
        self.inner.replace(key, expected, value).await
    }
    async fn extend(&self, key: &str, expires_at: u64) -> Result<bool, StoreError> {
        self.check(Op::Extend, [key])?;
        self.inner.extend(key, expires_at).await
    }
    async fn scan(&self, cursor: u64, limit: usize) -> Result<Page, StoreError> {
        self.inner.scan(cursor, limit).await
    }
    async fn zset_live(
        &self,
        key: &str,
        live_after: u64,
        limit: usize,
    ) -> Result<Vec<String>, StoreError> {
        self.inner.zset_live(key, live_after, limit).await
    }
    async fn zset_remove(&self, key: &str, member: &str) -> Result<(), StoreError> {
        self.check(Op::ZsetRemove, [key])?;
        self.inner.zset_remove(key, member).await
    }
    async fn zset_rescore(&self, key: &str, member: &str, score: u64) -> Result<bool, StoreError> {
        self.inner.zset_rescore(key, member, score).await
    }
    async fn within_rate(&self, key: &str, window_ms: u64, max: u64) -> Result<bool, StoreError> {
        self.inner.within_rate(key, window_ms, max).await
    }
}

/// Run `case` against the memory backend, then against Redis if available.
/// Redis expires keys by its own clock, so cases only use the manual clock
/// to compute absolute times, and wait for real time to pass where they
/// test expiry.
async fn both<F, Fut>(case: F)
where
    F: Fn(Arc<dyn Backend>, Clock) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let clock = system_clock();
    case(
        Arc::new(memory::MemoryBackend::new(clock.clone())),
        clock.clone(),
    )
    .await;
    let Some(redis) = spawn_redis().await else {
        return;
    };
    let backend = RedisBackend::connect(&RedisConfig {
        url: format!("redis://127.0.0.1:{}/", redis.1),
        ca_pem: None,
    })
    .await
    .expect("connect to the throwaway redis-server");
    case(Arc::new(backend), clock).await;
}

#[tokio::test]
async fn values_round_trip_and_expire() {
    both(|store, clock| async move {
        let now = clock();
        store.set("a", b"one", now + 60_000).await.unwrap();
        assert_eq!(store.get("a").await.unwrap().as_deref(), Some(&b"one"[..]));
        store.set("short", b"x", now + 50).await.unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(store.get("short").await.unwrap(), None);
        let many = store
            .get_many(&["a".to_string(), "missing".to_string()])
            .await
            .unwrap();
        assert_eq!(many, vec![Some(b"one".to_vec()), None]);
        store.delete(&["a".to_string()]).await.unwrap();
        assert_eq!(store.get("a").await.unwrap(), None);
    })
    .await;
}

#[tokio::test]
async fn set_new_and_take_are_exclusive() {
    both(|store, clock| async move {
        let later = clock() + 60_000;
        assert!(store.set_new("lock", b"1", later).await.unwrap());
        assert!(!store.set_new("lock", b"2", later).await.unwrap());
        assert_eq!(store.get("lock").await.unwrap().as_deref(), Some(&b"1"[..]));
        let (first, second) = tokio::join!(store.take("lock"), store.take("lock"));
        let taken = [first.unwrap(), second.unwrap()];
        assert_eq!(taken.iter().filter(|value| value.is_some()).count(), 1);
    })
    .await;
}

#[tokio::test]
async fn a_capped_set_evicts_its_lowest_or_refuses() {
    both(|store, clock| async move {
        let now = clock();
        let admit = |member: &'static str, score: u64, when_full| ZsetAdmit {
            key: "families",
            member,
            score,
            live_after: now,
            cap: 2,
            when_full,
            expires_at: now + 60_000,
        };
        for (member, score) in [("a", now + 10), ("b", now + 20)] {
            let added = store
                .zset_admit(admit(member, score, WhenFull::Refuse))
                .await;
            assert_eq!(added.unwrap(), Admitted::Added { over_cap: vec![] });
        }
        assert_eq!(
            store
                .zset_admit(admit("c", now + 30, WhenFull::Refuse))
                .await
                .unwrap(),
            Admitted::Full
        );
        // A member already present is updated even when full.
        assert_eq!(
            store
                .zset_admit(admit("a", now + 40, WhenFull::Refuse))
                .await
                .unwrap(),
            Admitted::Added { over_cap: vec![] }
        );
        assert_eq!(
            store
                .zset_admit(admit("c", now + 5, WhenFull::EvictLowest))
                .await
                .unwrap(),
            Admitted::Added {
                over_cap: vec!["b".to_string()]
            },
            "the newcomer is never its own victim, even with the lowest score"
        );
        assert_eq!(
            store.zset_live("families", now, 10).await.unwrap(),
            vec!["c".to_string(), "b".to_string(), "a".to_string()],
            "a member over the cap stays until the caller removes it"
        );
        // Until then every admission names it again.
        assert_eq!(
            store
                .zset_admit(admit("c", now + 5, WhenFull::EvictLowest))
                .await
                .unwrap(),
            Admitted::Added {
                over_cap: vec!["b".to_string()]
            }
        );
        store.zset_remove("families", "b").await.unwrap();
        assert_eq!(
            store.zset_live("families", now, 10).await.unwrap(),
            vec!["c".to_string(), "a".to_string()]
        );
        store.zset_remove("families", "c").await.unwrap();
        assert_eq!(
            store.zset_live("families", now, 10).await.unwrap(),
            vec!["a".to_string()]
        );
        assert_eq!(
            store.zset_live("families", now + 40, 10).await.unwrap(),
            Vec::<String>::new()
        );
    })
    .await;
}

#[tokio::test]
async fn expired_members_make_room_first() {
    both(|store, clock| async move {
        let now = clock();
        let admit = |member: &'static str, score: u64, live_after: u64| ZsetAdmit {
            key: "guests",
            member,
            score,
            live_after,
            cap: 1,
            when_full: WhenFull::Refuse,
            expires_at: now + 60_000,
        };
        store.zset_admit(admit("old", now + 10, now)).await.unwrap();
        assert_eq!(
            store.zset_admit(admit("new", now + 99, now)).await.unwrap(),
            Admitted::Full
        );
        assert_eq!(
            store
                .zset_admit(admit("new", now + 99, now + 10))
                .await
                .unwrap(),
            Admitted::Added { over_cap: vec![] },
            "a member scored at or below live_after no longer counts"
        );
    })
    .await;
}

#[tokio::test]
async fn a_rescore_moves_a_present_member_and_never_adds_one() {
    both(|store, clock| async move {
        let now = clock();
        let admit = |member: &'static str, score: u64| ZsetAdmit {
            key: "history",
            member,
            score,
            live_after: now,
            cap: 2,
            when_full: WhenFull::EvictLowest,
            expires_at: now + 60_000,
        };
        store.zset_admit(admit("old", now + 90)).await.unwrap();
        store.zset_admit(admit("new", now + 50)).await.unwrap();
        assert_eq!(
            store.zset_live("history", now, 10).await.unwrap(),
            vec!["new".to_string(), "old".to_string()]
        );
        // A present member takes its new score, in place.
        assert!(
            store
                .zset_rescore("history", "old", now + 10)
                .await
                .unwrap()
        );
        assert_eq!(
            store.zset_live("history", now, 10).await.unwrap(),
            vec!["old".to_string(), "new".to_string()]
        );
        // An absent member, or an absent set, is not added.
        assert!(
            !store
                .zset_rescore("history", "gone", now + 5)
                .await
                .unwrap()
        );
        assert!(
            !store
                .zset_rescore("no-such-set", "old", now + 5)
                .await
                .unwrap()
        );
        assert_eq!(store.zset_live("history", now, 10).await.unwrap().len(), 2);
    })
    .await;
}

#[tokio::test]
async fn a_rate_window_counts_then_resets() {
    both(|store, _| async move {
        assert!(store.within_rate("register", 100, 2).await.unwrap());
        assert!(store.within_rate("register", 100, 2).await.unwrap());
        assert!(!store.within_rate("register", 100, 2).await.unwrap());
        tokio::time::sleep(Duration::from_millis(180)).await;
        assert!(store.within_rate("register", 100, 2).await.unwrap());
    })
    .await;
}

#[tokio::test]
async fn sealed_records_refuse_a_swap_between_keys() {
    both(|store, clock| async move {
        let kv = Kv::new(store.clone(), Arc::new(Sealer::random()), clock.clone());
        let later = clock() + 60_000;
        kv.write("token:victim", &"subject-a", later).await.unwrap();
        kv.write("token:attacker", &"subject-b", later)
            .await
            .unwrap();
        let stolen = store.get("token:victim").await.unwrap().unwrap();
        store.set("token:attacker", &stolen, later).await.unwrap();
        assert_eq!(
            kv.read::<String>("token:attacker").await,
            Err(StoreError::Corrupt)
        );
        assert_eq!(
            kv.read::<String>("token:victim").await.unwrap().as_deref(),
            Some("subject-a")
        );
        let raw = store.get("token:victim").await.unwrap().unwrap();
        assert!(
            !raw.windows(b"subject-a".len()).any(|w| w == b"subject-a"),
            "the stored bytes do not contain the plaintext"
        );
    })
    .await;
}

#[tokio::test]
async fn the_memory_backend_expires_by_its_injected_clock() {
    let (clock, now) = manual_clock();
    let store = memory::MemoryBackend::new(clock.clone());
    let start = clock();
    store.set("k", b"v", start + 1_000).await.unwrap();
    now.store(start + 999, Ordering::SeqCst);
    assert!(store.get("k").await.unwrap().is_some());
    now.store(start + 1_000, Ordering::SeqCst);
    assert!(store.get("k").await.unwrap().is_none());
}

#[tokio::test]
async fn a_replacement_needs_the_value_it_read_and_keeps_the_expiry() {
    both(|store, clock| async move {
        let expires_at = clock() + 400;
        assert!(!store.replace("floor", b"1", b"2").await.unwrap(), "absent");
        store.set("floor", b"1", expires_at).await.unwrap();
        assert!(!store.replace("floor", b"0", b"2").await.unwrap(), "stale");
        assert!(store.replace("floor", b"1", b"2").await.unwrap());
        // Of two replacements of the same value, one wins.
        let (first, second) = tokio::join!(
            store.replace("floor", b"2", b"3"),
            store.replace("floor", b"2", b"4")
        );
        assert_ne!(first.unwrap(), second.unwrap());
        assert!(store.get("floor").await.unwrap().is_some());
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert!(
            store.get("floor").await.unwrap().is_none(),
            "a replacement keeps the original expiry"
        );
    })
    .await;
}

#[tokio::test]
async fn an_expiry_only_moves_later() {
    both(|store, clock| async move {
        let now = clock();
        assert!(
            !store.extend("client", now + 60_000).await.unwrap(),
            "absent"
        );
        store.set("client", b"v", now + 60_000).await.unwrap();
        // An earlier time is ignored: the key outlives it.
        assert!(store.extend("client", now + 200).await.unwrap());
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(store.get("client").await.unwrap().is_some());

        store.set("short", b"v", clock() + 200).await.unwrap();
        assert!(store.extend("short", clock() + 60_000).await.unwrap());
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(
            store.get("short").await.unwrap().is_some(),
            "a later time extends"
        );
    })
    .await;
}

#[tokio::test]
async fn a_scan_pages_through_records_and_skips_sets_and_counters() {
    both(|store, clock| async move {
        let later = clock() + 60_000;
        let mut expected = Vec::new();
        for index in 0..25 {
            let key = format!("record:{index:02}");
            store.set(&key, b"v", later).await.unwrap();
            expected.push(key);
        }
        store.within_rate("rate:x", 60_000, 5).await.unwrap();
        store
            .zset_admit(ZsetAdmit {
                key: "set:x",
                member: "m",
                score: later,
                live_after: clock(),
                cap: 2,
                when_full: WhenFull::Refuse,
                expires_at: later,
            })
            .await
            .unwrap();

        let mut seen = std::collections::BTreeSet::new();
        let mut cursor = 0;
        // A scan of 27 keys ends long before this many pages.
        for _ in 0..1_000 {
            let page = store.scan(cursor, 10).await.unwrap();
            seen.extend(page.keys);
            match page.next {
                Some(next) => cursor = next,
                None => break,
            }
        }
        // Redis stores a counter as a string, so it may list it; the set never is.
        seen.remove("rate:x");
        assert_eq!(seen.into_iter().collect::<Vec<_>>(), expected);
    })
    .await;
}

#[tokio::test]
async fn an_update_reads_again_when_another_writer_got_there_first() {
    both(|store, clock| async move {
        let kv = Kv::new(store.clone(), Arc::new(Sealer::random()), clock.clone());
        let later = clock() + 60_000;
        let raise_to = |floor: u64| {
            let kv = kv.clone();
            async move {
                kv.update::<u64, _>("floor", later, |current| match current {
                    Some(current) if *current >= floor => None,
                    _ => Some(floor),
                })
                .await
            }
        };
        let (a, b, c) = tokio::join!(raise_to(300), raise_to(100), raise_to(200));
        a.unwrap();
        b.unwrap();
        c.unwrap();
        assert_eq!(kv.read::<u64>("floor").await.unwrap(), Some(300));
        raise_to(250).await.unwrap();
        assert_eq!(kv.read::<u64>("floor").await.unwrap(), Some(300));
    })
    .await;
}

#[tokio::test]
async fn a_reseal_lets_the_previous_secret_be_retired() {
    both(|store, clock| async move {
        let old_secret = [7_u8; 32];
        let new_secret = [9_u8; 32];
        let sealer = |current: &[u8], previous: Option<&[u8]>| {
            Arc::new(Sealer::from_secrets(current, previous).unwrap())
        };
        let before = Kv::new(store.clone(), sealer(&old_secret, None), clock.clone());
        let rotating = Kv::new(
            store.clone(),
            sealer(&new_secret, Some(&old_secret)),
            clock.clone(),
        );
        let after = Kv::new(store.clone(), sealer(&new_secret, None), clock.clone());
        assert!(rotating.is_rotating() && !after.is_rotating());

        let later = clock() + 60_000;
        // More than one page of records, sealed before the rotation.
        for index in 0..300 {
            before
                .write(&format!("old:{index}"), &index, later)
                .await
                .unwrap();
        }
        before
            .write("short", &"gone soon", clock() + 300)
            .await
            .unwrap();
        rotating.write("new", &"current", later).await.unwrap();
        store.within_rate("rate:x", 60_000, 5).await.unwrap();
        assert_eq!(
            after.read::<u32>("old:0").await,
            Err(StoreError::Corrupt),
            "without the pass, retiring the secret loses the record"
        );

        let done = rotating.reseal().await.unwrap();
        assert_eq!(done.resealed, 301);
        assert!(done.scanned >= 302);

        for index in [0_u32, 150, 299] {
            assert_eq!(
                after.read::<u32>(&format!("old:{index}")).await.unwrap(),
                Some(index)
            );
        }
        assert_eq!(
            after.read::<String>("new").await.unwrap().as_deref(),
            Some("current")
        );
        assert_eq!(
            rotating.reseal().await.unwrap().resealed,
            0,
            "a second pass finds nothing"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            after.read::<String>("short").await.unwrap().is_none(),
            "a resealed record keeps its expiry"
        );
    })
    .await;
}
