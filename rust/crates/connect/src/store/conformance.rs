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
            assert_eq!(added.unwrap(), Admitted::Added { evicted: vec![] });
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
            Admitted::Added { evicted: vec![] }
        );
        assert_eq!(
            store
                .zset_admit(admit("c", now + 5, WhenFull::EvictLowest))
                .await
                .unwrap(),
            Admitted::Added {
                evicted: vec!["b".to_string()]
            },
            "the newcomer is never its own victim, even with the lowest score"
        );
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
            Admitted::Added { evicted: vec![] },
            "a member scored at or below live_after no longer counts"
        );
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
