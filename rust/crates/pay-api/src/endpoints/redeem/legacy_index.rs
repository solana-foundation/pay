//! Shared, immutable pre-rollout payouts. Only a complete index proves absence.
use super::*;
use std::time::Duration;

// Keep initialization below Cloud Run's startup probe deadline.
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(180);
// The measured history is 57 pages. Bound both scanning and lease contention.
const ITERATIONS_MAX: u32 = 4096;
// A crashed writer releases its lease without operator intervention.
const LEASE_SECONDS: u32 = 30;
// A page cannot run longer than the writer lease.
const PAGE_TIMEOUT: Duration = Duration::from_secs(20);
// Bound memory allocated by the history provider.
const PAGE_BYTES_MAX: usize = 4 * 1024 * 1024;
const STORE_TIMEOUT: Duration = Duration::from_secs(3);

pub async fn initialize(state: &AppState) -> Result<(), DedupScanError> {
    let Some(cfg) = &state.redemption else {
        return Ok(());
    };
    let signer = fee_payer_signer(state)
        .await
        .map_err(|error| DedupScanError::Unverifiable(error.to_string()))?;
    let rpc_url = state
        .rpc_url_for(cfg.network)
        .map_err(|error| DedupScanError::Unverifiable(error.to_string()))?;
    initialize_for(state, cfg, rpc_url, &signer.pubkey()).await
}

pub(super) async fn initialize_for(
    state: &AppState,
    cfg: &RedemptionState,
    rpc_url: &str,
    wallet: &Pubkey,
) -> Result<(), DedupScanError> {
    if cfg.solana_rpc_api_key.is_empty() {
        return Err(DedupScanError::NotConfigured);
    }
    tokio::time::timeout(INITIALIZE_TIMEOUT, async {
        for _ in 0..ITERATIONS_MAX {
            match tokio::time::timeout(PAGE_TIMEOUT, advance(state, cfg, rpc_url, wallet)).await {
                Ok(Ok(Progress::Complete)) => {
                    info!("redemption legacy index ready");
                    return Ok(());
                }
                Ok(Ok(Progress::Advanced)) => {}
                Ok(Ok(Progress::Leased)) => tokio::time::sleep(Duration::from_secs(1)).await,
                Ok(Err(error)) => return Err(error),
                Err(_) => return Err(DedupScanError::Timeout),
            }
        }
        Err(DedupScanError::PageCap)
    })
    .await
    .map_err(|_| DedupScanError::Timeout)?
}

pub(super) async fn lookup(
    cfg: &RedemptionState,
    wallet: &Pubkey,
    code: &str,
) -> Result<Option<String>, DedupScanError> {
    assert!(cfg.grants.contains_key(code));
    tokio::time::timeout(STORE_TIMEOUT, async {
        let mut connection = cfg.claim_store.get_multiplexed_async_connection().await?;
        let (complete, signature): (Option<String>, Option<String>) = redis::cmd("HMGET")
            .arg(index_key(cfg, wallet))
            .arg("complete")
            .arg(code_field(code))
            .query_async(&mut connection)
            .await?;
        match complete.as_deref() {
            Some("1") => Ok(signature),
            None => Err(DedupScanError::Busy),
            Some(_) => Err(DedupScanError::Unverifiable(
                "invalid index completion marker".into(),
            )),
        }
    })
    .await
    .map_err(|_| DedupScanError::Timeout)?
}

pub(super) fn index_key(cfg: &RedemptionState, wallet: &Pubkey) -> String {
    let mut hasher = blake3::Hasher::new();
    for value in [
        wallet.to_string(),
        cfg.mint.to_string(),
        cfg.token_program.to_string(),
        cfg.network.as_str().to_owned(),
        cfg.legacy_scan_before.to_string(),
    ] {
        hasher.update(&(value.len() as u64).to_le_bytes());
        hasher.update(value.as_bytes());
    }
    // New code sets cannot inherit an absence proof from an older index.
    let mut codes: Vec<_> = cfg.grants.keys().collect();
    codes.sort_unstable();
    for code in codes {
        hasher.update(&(code.len() as u64).to_le_bytes());
        hasher.update(code.as_bytes());
    }
    format!("pay-api:legacy-index:v1:{}", hasher.finalize().to_hex())
}

fn code_field(code: &str) -> String {
    format!("code:{}", blake3::hash(code.as_bytes()).to_hex())
}

enum Progress {
    Complete,
    Advanced,
    Leased,
}

async fn advance(
    state: &AppState,
    cfg: &RedemptionState,
    rpc_url: &str,
    wallet: &Pubkey,
) -> Result<Progress, DedupScanError> {
    let key = index_key(cfg, wallet);
    let lease_key = format!("{key}:lease");
    let token = uuid::Uuid::new_v4().to_string();
    let mut connection = cfg.claim_store.get_multiplexed_async_connection().await?;
    let complete: Option<String> = redis::cmd("HGET")
        .arg(&key)
        .arg("complete")
        .query_async(&mut connection)
        .await?;
    if complete.as_deref() == Some("1") {
        return Ok(Progress::Complete);
    }
    let acquired: Option<String> = redis::cmd("SET")
        .arg(&lease_key)
        .arg(&token)
        .arg("NX")
        .arg("EX")
        .arg(LEASE_SECONDS)
        .query_async(&mut connection)
        .await?;
    if acquired.is_none() {
        return Ok(Progress::Leased);
    }
    let cursor: Option<String> = redis::cmd("HGET")
        .arg(&key)
        .arg("cursor")
        .query_async(&mut connection)
        .await?;
    let cursor = cursor.unwrap_or_else(|| cfg.legacy_scan_before.to_string());
    let transactions = fetch_page(cfg, wallet, &cursor).await?;
    for transaction in &transactions {
        let mut payouts = Vec::new();
        verify_candidates(state, cfg, rpc_url, wallet, transaction, &mut payouts).await?;
        if !commit_page(
            &mut connection,
            &key,
            &lease_key,
            &token,
            &transaction.signature,
            Checkpoint::Transaction,
            &payouts,
        )
        .await?
        {
            return Ok(Progress::Leased);
        }
    }
    let complete = transactions.len() < HELIUS_PAGE_LIMIT;
    let next = transactions
        .last()
        .map(|tx| tx.signature.as_str())
        .unwrap_or(&cursor);
    if !complete && next == cursor {
        return Err(DedupScanError::Unverifiable(
            "history cursor did not advance".into(),
        ));
    }
    publish_page(
        &mut connection,
        &key,
        &lease_key,
        &token,
        next,
        complete,
        &[],
    )
    .await
}

async fn publish_page(
    connection: &mut redis::aio::MultiplexedConnection,
    key: &str,
    lease_key: &str,
    token: &str,
    next: &str,
    complete: bool,
    payouts: &[(String, String)],
) -> Result<Progress, DedupScanError> {
    let committed = commit_page(
        connection,
        key,
        lease_key,
        token,
        next,
        Checkpoint::Page { complete },
        payouts,
    )
    .await?;
    if !committed {
        return Ok(Progress::Leased);
    }
    info!(complete, "redemption legacy index checkpoint");
    Ok(if complete {
        Progress::Complete
    } else {
        Progress::Advanced
    })
}

async fn fetch_page(
    cfg: &RedemptionState,
    wallet: &Pubkey,
    cursor: &str,
) -> Result<Vec<HeliusTx>, DedupScanError> {
    let mut url = reqwest::Url::parse(&format!(
        "{}/v0/addresses/{wallet}/transactions",
        cfg.helius_base.trim_end_matches('/')
    ))
    .expect("configured Helius URL parses");
    url.query_pairs_mut()
        .append_pair("api-key", &cfg.solana_rpc_api_key)
        .append_pair("limit", &HELIUS_PAGE_LIMIT.to_string())
        .append_pair("before-signature", cursor);
    let mut response = cfg.http_client.get(url).send().await?.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > PAGE_BYTES_MAX.saturating_sub(bytes.len()) {
            return Err(DedupScanError::Unverifiable(
                "history page exceeds byte limit".into(),
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    let transactions: Vec<HeliusTx> = serde_json::from_slice(&bytes)
        .map_err(|_| DedupScanError::Unverifiable("invalid history page".into()))?;
    if transactions.len() > HELIUS_PAGE_LIMIT {
        return Err(DedupScanError::Unverifiable(
            "history page exceeds entry limit".into(),
        ));
    }
    Ok(transactions)
}

async fn verify_candidates(
    state: &AppState,
    cfg: &RedemptionState,
    rpc_url: &str,
    wallet: &Pubkey,
    transaction: &HeliusTx,
    payouts: &mut Vec<(String, String)>,
) -> Result<(), DedupScanError> {
    for instruction in &transaction.instructions {
        if instruction.program_id != MEMO_PROGRAM {
            continue;
        }
        let Ok(bytes) = bs58::decode(&instruction.data).into_vec() else {
            continue;
        };
        let Ok(memo) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let Some(code) = memo.strip_prefix(REDEEM_MEMO_PREFIX) else {
            continue;
        };
        if !cfg.grants.contains_key(code) {
            continue;
        }
        if verify_prior_payout(state, rpc_url, wallet, &transaction.signature, memo, cfg).await? {
            payouts.push((code_field(code), transaction.signature.clone()));
        }
    }
    Ok(())
}

enum Checkpoint {
    Transaction,
    Page { complete: bool },
}

async fn commit_page(
    connection: &mut redis::aio::MultiplexedConnection,
    key: &str,
    lease_key: &str,
    token: &str,
    cursor: &str,
    checkpoint: Checkpoint,
    payouts: &[(String, String)],
) -> Result<bool, DedupScanError> {
    // Verified payouts and cursor are atomic. Expired writers cannot commit.
    let script = redis::Script::new(
        r#"
        if redis.call('GET', KEYS[2]) ~= ARGV[1] then return 0 end
        for i = 5, #ARGV, 2 do
            redis.call('HSET', KEYS[1], ARGV[i], ARGV[i + 1])
        end
        redis.call('HSET', KEYS[1], 'cursor', ARGV[2])
        if ARGV[3] == '1' then redis.call('HSET', KEYS[1], 'complete', '1') end
        if ARGV[4] == '0' then
            redis.call('DEL', KEYS[2])
        else
            redis.call('EXPIRE', KEYS[2], ARGV[4])
        end
        return 1
    "#,
    );
    let (complete, lease_seconds) = match checkpoint {
        Checkpoint::Transaction => (false, LEASE_SECONDS),
        Checkpoint::Page { complete } => (complete, 0),
    };
    let mut invocation = script.prepare_invoke();
    invocation
        .key(key)
        .key(lease_key)
        .arg(token)
        .arg(cursor)
        .arg(if complete { "1" } else { "0" })
        .arg(lease_seconds);
    for (field, signature) in payouts {
        invocation.arg(field).arg(signature);
    }
    let committed: u32 = invocation.invoke_async(connection).await?;
    assert!(committed <= 1);
    Ok(committed == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoints::redeem::tests::flow::spawn_redis;

    #[tokio::test]
    async fn checkpoint_is_atomic_and_expired_writers_cannot_publish() {
        let Some(redis) = spawn_redis().await else {
            return;
        };
        let client = redis::Client::open(format!("redis://127.0.0.1:{}/", redis.1)).unwrap();
        let mut connection = client.get_multiplexed_async_connection().await.unwrap();
        let _: () = redis::cmd("SET")
            .arg("index:lease")
            .arg("new-writer")
            .query_async(&mut connection)
            .await
            .unwrap();
        assert!(
            !commit_page(
                &mut connection,
                "index",
                "index:lease",
                "old-writer",
                "cursor",
                Checkpoint::Page { complete: true },
                &[("code:hash".into(), "signature".into())]
            )
            .await
            .unwrap()
        );
        let size: u32 = redis::cmd("HLEN")
            .arg("index")
            .query_async(&mut connection)
            .await
            .unwrap();
        assert_eq!(size, 0);
        assert!(
            commit_page(
                &mut connection,
                "index",
                "index:lease",
                "new-writer",
                "page-one",
                Checkpoint::Page { complete: false },
                &[("code:hash".into(), "signature".into())]
            )
            .await
            .unwrap()
        );
        let (cursor, complete, signature): (String, Option<String>, String) = redis::cmd("HMGET")
            .arg("index")
            .arg("cursor")
            .arg("complete")
            .arg("code:hash")
            .query_async(&mut connection)
            .await
            .unwrap();
        assert_eq!(cursor, "page-one");
        assert_eq!(complete, None);
        assert_eq!(signature, "signature");
        let _: () = redis::cmd("SET")
            .arg("index:lease")
            .arg("transaction-writer")
            .query_async(&mut connection)
            .await
            .unwrap();
        assert!(
            commit_page(
                &mut connection,
                "index",
                "index:lease",
                "transaction-writer",
                "transaction-two",
                Checkpoint::Transaction,
                &[]
            )
            .await
            .unwrap()
        );
        let cursor: String = redis::cmd("HGET")
            .arg("index")
            .arg("cursor")
            .query_async(&mut connection)
            .await
            .unwrap();
        assert_eq!(cursor, "transaction-two");
        let complete: Option<String> = redis::cmd("HGET")
            .arg("index")
            .arg("complete")
            .query_async(&mut connection)
            .await
            .unwrap();
        assert_eq!(complete, None);
        let lease: String = redis::cmd("GET")
            .arg("index:lease")
            .query_async(&mut connection)
            .await
            .unwrap();
        assert_eq!(lease, "transaction-writer");
        // A fresh connection resumes the durable checkpoint.
        let mut connection = client.get_multiplexed_async_connection().await.unwrap();
        let _: () = redis::cmd("SET")
            .arg("index:lease")
            .arg("resumed")
            .query_async(&mut connection)
            .await
            .unwrap();
        assert!(
            commit_page(
                &mut connection,
                "index",
                "index:lease",
                "resumed",
                "page-two",
                Checkpoint::Page { complete: true },
                &[]
            )
            .await
            .unwrap()
        );
        let (complete, signature): (String, String) = redis::cmd("HMGET")
            .arg("index")
            .arg("complete")
            .arg("code:hash")
            .query_async(&mut connection)
            .await
            .unwrap();
        assert_eq!(complete, "1");
        assert_eq!(signature, "signature");
    }
}
