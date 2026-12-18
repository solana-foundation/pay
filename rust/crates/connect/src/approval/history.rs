//! What each wallet's owner has approved, for connect.pay.sh's activity.
//!
//! An approval lives minutes; the owner wants to see what they paid for
//! afterwards. When a signature is accepted, the approval is copied into a
//! [`Paid`] record: sealed like every record, kept [`HISTORY_RETENTION`],
//! and listed in a per-wallet index capped at [`HISTORY_PER_WALLET`], the
//! oldest dropped first.
//!
//! A record says the owner approved the payment. Whether the payee then
//! settled it happens after pay-connect hands the signature over, so it is
//! not claimed here.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use super::inspect::Payment;
use super::{App, Approval};
use crate::store::{Admitted, Kv, MAX_BATCH_KEYS, StoreError, WhenFull, ZsetAdmit, millis};

/// Payments listed per wallet: months of everyday use, and one page.
pub const HISTORY_PER_WALLET: usize = 200;
/// How long a payment is kept: 29 days, so data received from an agent is
/// retained for under 30 days, as declared to the plugin directories.
pub const HISTORY_RETENTION: Duration = Duration::from_secs(29 * 24 * 60 * 60);

const _: () = assert!(
    HISTORY_PER_WALLET <= MAX_BATCH_KEYS,
    "one read lists a wallet"
);

/// One payment its wallet's owner approved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Paid {
    /// The approval's id.
    pub id: String,
    pub wallet: String,
    pub app: App,
    /// What pay said the payment was for.
    pub summary: String,
    pub amount_usd_minor: Option<u64>,
    /// The transfers read from the transaction the owner signed.
    pub payments: Vec<Payment>,
    pub approved_at_ms: u64,
}

const PAID_PREFIX: &str = "paid:";

fn paid_key(id: &str) -> String {
    format!("{PAID_PREFIX}{id}")
}

fn history_index(wallet: &str) -> String {
    format!("paid-index:{wallet}")
}

/// Record that `approval`, just signed, was approved at `now_ms`.
pub(super) async fn record(kv: &Kv, approval: &Approval, now_ms: u64) -> Result<(), StoreError> {
    let paid = Paid {
        id: approval.id.clone(),
        wallet: approval.wallet.clone(),
        app: approval.app.clone(),
        summary: approval.summary.clone(),
        amount_usd_minor: approval.amount_usd_minor,
        payments: approval.payments.clone(),
        approved_at_ms: now_ms,
    };
    file(kv, &paid, now_ms).await
}

/// Store `paid` and index it, both expiring [`HISTORY_RETENTION`] after its
/// approval and scored by that expiry, so the oldest payment is the lowest
/// score. Over the cap, the oldest are evicted.
async fn file(kv: &Kv, paid: &Paid, now_ms: u64) -> Result<(), StoreError> {
    let until = expiry(paid);
    // The record first: an index entry without one is skipped by `list`.
    kv.write(&paid_key(&paid.id), paid, until).await?;
    let admitted = kv
        .backend()
        .zset_admit(ZsetAdmit {
            key: &history_index(&paid.wallet),
            member: &paid.id,
            score: until,
            live_after: now_ms,
            cap: HISTORY_PER_WALLET,
            when_full: WhenFull::EvictLowest,
            expires_at: until,
        })
        .await?;
    let Admitted::Added { over_cap } = admitted else {
        unreachable!("an evicting index never refuses");
    };
    for id in over_cap {
        forget(kv, &paid.wallet, &id).await?;
    }
    Ok(())
}

fn expiry(paid: &Paid) -> u64 {
    paid.approved_at_ms
        .saturating_add(millis(HISTORY_RETENTION))
}

async fn forget(kv: &Kv, wallet: &str, id: &str) -> Result<(), StoreError> {
    kv.backend().zset_remove(&history_index(wallet), id).await?;
    kv.backend().delete(&[paid_key(id)]).await
}

/// Pages of keys [`apply_retention`] reads before it gives up: at the
/// page size below, far more records than the store holds.
const RETENTION_PASS_PAGES_MAX: usize = 10_000;
const RETENTION_PASS_PAGE_KEYS: usize = 200;

/// What [`apply_retention`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RetentionPass {
    /// Payment records found.
    pub records: u64,
    /// Records past the current retention, deleted.
    pub deleted: u64,
}

/// Bring every stored payment record under the current
/// [`HISTORY_RETENTION`]: delete those past it, and file the rest again
/// with the expiry and index score the current retention gives them.
///
/// Records written under a longer retention keep their old expiry until
/// this runs, which would keep data past what is declared and rank them
/// behind newer payments when a full index evicts. It is idempotent, so it
/// runs at every start.
pub async fn apply_retention(kv: &Kv) -> Result<RetentionPass, StoreError> {
    let mut pass = RetentionPass::default();
    let mut cursor = 0_u64;
    for _ in 0..RETENTION_PASS_PAGES_MAX {
        let page = kv.backend().scan(cursor, RETENTION_PASS_PAGE_KEYS).await?;
        for key in page.keys.iter().filter(|key| key.starts_with(PAID_PREFIX)) {
            // Gone since the scan (expired or evicted), or not a payment record.
            let Some(paid) = kv.read::<Paid>(key).await? else {
                continue;
            };
            pass.records += 1;
            let now = kv.now();
            if expiry(&paid) <= now {
                forget(kv, &paid.wallet, &paid.id).await?;
                pass.deleted += 1;
            } else {
                // Re-rank the entry in place, only while it is still indexed:
                // removing and re-adding it would free a slot a new payment
                // could take, then evict that payment, and would bring back
                // an entry another writer evicted. Only an entry still listed
                // has its record shortened.
                let until = expiry(&paid);
                if kv
                    .backend()
                    .zset_rescore(&history_index(&paid.wallet), &paid.id, until)
                    .await?
                {
                    kv.write(key, &paid, until).await?;
                }
            }
        }
        match page.next {
            Some(next) => cursor = next,
            None => return Ok(pass),
        }
    }
    Err(StoreError::Unavailable(format!(
        "the payment-history scan did not finish within {RETENTION_PASS_PAGES_MAX} pages"
    )))
}

/// `wallet`'s approved payments, newest first, at most
/// [`HISTORY_PER_WALLET`].
pub async fn list(kv: &Kv, wallet: &str) -> Result<Vec<Paid>, StoreError> {
    let ids = kv
        .backend()
        .zset_live(&history_index(wallet), kv.now(), HISTORY_PER_WALLET)
        .await?;
    let keys: Vec<String> = ids.iter().map(|id| paid_key(id)).collect();
    let oldest_kept_ms = kv.now().saturating_sub(millis(HISTORY_RETENTION));
    let (mut paid, expired): (Vec<Paid>, Vec<Paid>) = kv
        .read_many::<Paid>(&keys)
        .await?
        .into_iter()
        .flatten()
        .filter(|paid| paid.wallet == wallet)
        .partition(|paid| paid.approved_at_ms >= oldest_kept_ms);
    // Records written under a longer retention still carry their old expiry:
    // past the current one they are no longer listed, and are deleted here.
    for record in expired {
        forget(kv, wallet, &record.id).await?;
    }
    paid.sort_by_key(|paid| std::cmp::Reverse(paid.approved_at_ms));
    Ok(paid)
}
