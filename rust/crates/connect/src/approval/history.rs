//! What each wallet's owner has approved, for connect.pay.sh's activity.
//!
//! An approval lives minutes; the owner wants to see what they paid for
//! weeks later. When a signature is accepted, the approval is copied into a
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
/// How long a payment stays listed: a quarter, enough to check a statement.
pub const HISTORY_RETENTION: Duration = Duration::from_secs(90 * 24 * 60 * 60);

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

fn paid_key(id: &str) -> String {
    format!("paid:{id}")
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
    let until = now_ms.saturating_add(millis(HISTORY_RETENTION));
    // The record first: an index entry without one is skipped by `list`.
    kv.write(&paid_key(&paid.id), &paid, until).await?;
    let admitted = kv
        .backend()
        .zset_admit(ZsetAdmit {
            key: &history_index(&paid.wallet),
            member: &paid.id,
            // Scored by expiry, so the oldest payment is the lowest score.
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
        kv.backend()
            .zset_remove(&history_index(&paid.wallet), &id)
            .await?;
        kv.backend().delete(&[paid_key(&id)]).await?;
    }
    Ok(())
}

/// `wallet`'s approved payments, newest first, at most
/// [`HISTORY_PER_WALLET`].
pub async fn list(kv: &Kv, wallet: &str) -> Result<Vec<Paid>, StoreError> {
    let ids = kv
        .backend()
        .zset_live(&history_index(wallet), kv.now(), HISTORY_PER_WALLET)
        .await?;
    let keys: Vec<String> = ids.iter().map(|id| paid_key(id)).collect();
    let mut paid: Vec<Paid> = kv
        .read_many::<Paid>(&keys)
        .await?
        .into_iter()
        .flatten()
        .filter(|paid| paid.wallet == wallet)
        .collect();
    paid.sort_by_key(|paid| std::cmp::Reverse(paid.approved_at_ms));
    Ok(paid)
}
