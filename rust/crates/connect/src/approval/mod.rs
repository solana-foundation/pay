//! Payments waiting for their wallet's owner.
//!
//! pay-connect holds no key for the wallets it hosts. When a connected app
//! needs to pay, the payment is built, stored here as an *approval*, and
//! the wallet's owner is sent to connect.pay.sh to sign it with a passkey.
//! The signature comes back through [`Approvals::sign`]; the tool call that
//! asked has been waiting in [`Approvals::wait`] and finishes the payment
//! with it.
//!
//! An approval is one transaction and at most one signature:
//!
//! - it is created only for a transaction that [`inspect`] read as a plain
//!   payment from the wallet;
//! - it belongs to that wallet: every operation names the wallet of whoever
//!   is asking, and an approval of another wallet does not exist for them;
//! - the owner signs the stored transaction's own message, byte for byte.
//!   Nothing is changed after [`inspect`] read it, the recent blockhash
//!   included: a payee may have chosen that blockhash and refuse any other,
//!   so the owner has as long as a blockhash lives ([`APPROVAL_TTL`]);
//! - a signature is accepted only if it verifies over that message under
//!   the wallet's key, and whoever uses it checks both again.
//!
//! Approvals live in the durable store, so the instance that receives the
//! signature need not be the one whose tool call waits for it.

pub mod history;
pub mod inspect;
#[cfg(feature = "privy")]
pub mod routes;
pub mod signer;

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;

use crate::grants::GrantKind;
use crate::protocol::random_token;
use crate::store::{Admitted, Kv, StoreError, WhenFull, ZsetAdmit, millis};
use inspect::{Inspected, Payment, Refusal, inspect, parse_address};

/// How long an owner has to approve. The transaction is signed with the
/// recent blockhash it was built with, and the network accepts a blockhash
/// for 150 slots, about 60 seconds. The ten seconds short of that leave the
/// signed payment time to reach its payee and land; a later approval could
/// only produce a payment that expires on the way.
pub const APPROVAL_TTL: Duration = Duration::from_secs(50);
/// How long a finished or expired approval stays readable, so the page can
/// say what happened to it rather than "unknown".
const RETAIN_AFTER_EXPIRY: Duration = Duration::from_secs(10 * 60);
/// Most approvals waiting on one wallet. An owner approves one at a time;
/// past this an app is flooding them, and new requests are refused.
pub const PENDING_PER_WALLET: usize = 32;
/// How often a waiting tool call looks for its signature. The store answers
/// in about a millisecond; half a second is not felt next to a passkey.
const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// Longest summary kept: one sentence naming a payee and an amount.
const SUMMARY_CHARS_MAX: usize = 240;
/// A serialized transaction is at most one packet.
const TRANSACTION_BYTES_MAX: usize = 1_232;

/// The connection that asked for a payment, as its owner knows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct App {
    pub name: String,
    /// Known host id (`claude`, …), `generic`, or `cli`.
    pub host: String,
    pub kind: GrantKind,
}

/// Where an approval stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum Status {
    /// Waiting for the owner.
    Pending,
    /// Signed by the owner: the signature, base58, over the transaction's
    /// message.
    Signed { signature: String },
    /// Refused by the owner.
    Denied,
}

/// One payment waiting for, or settled by, its wallet's owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub id: String,
    /// The wallet that must sign, base58.
    pub wallet: String,
    pub app: App,
    /// What pay says the payment is for. The page shows it as a claim; the
    /// amounts it shows are the ones it reads from the transaction.
    pub summary: String,
    /// The amount pay announced, in ten-thousandths of a dollar.
    pub amount_usd_minor: Option<u64>,
    /// The transfers [`inspect`] found in the transaction.
    pub payments: Vec<Payment>,
    /// The unsigned transaction as it was built, base64. The owner signs
    /// its message as it is.
    transaction: String,
    pub status: Status,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
}

impl Approval {
    pub fn is_expired(&self, now_ms: u64) -> bool {
        now_ms >= self.expires_at_ms
    }

    fn is_open(&self, now_ms: u64) -> bool {
        self.status == Status::Pending && !self.is_expired(now_ms)
    }

    /// The transaction with its owner's signature on it, for a signed
    /// approval. The signature is checked against the transaction again
    /// ([`apply_signature`]); an approval that is not signed, or whose
    /// signature does not fit, is an error.
    pub fn signed_transaction(&self) -> Result<VersionedTransaction, &'static str> {
        let Status::Signed { signature } = &self.status else {
            return Err("the approval is not signed");
        };
        let signed = Signed {
            message: stored_transaction(self).message.serialize(),
            signature: signature
                .parse()
                .map_err(|_| "the stored signature does not parse")?,
        };
        let wallet = parse_address(&self.wallet).ok_or("the stored wallet is not an address")?;
        let mut transaction = stored_transaction(self);
        apply_signature(&mut transaction, &wallet, &signed)?;
        Ok(transaction)
    }
}

/// A payment to put in front of a wallet's owner.
pub struct NewApproval<'a> {
    pub wallet: Pubkey,
    pub app: App,
    pub summary: &'a str,
    pub amount_usd_minor: Option<u64>,
    /// The payment, unsigned.
    pub transaction: &'a VersionedTransaction,
}

/// Why an approval was not created.
#[derive(Debug, thiserror::Error)]
pub enum CreateError {
    #[error("{0}")]
    Refused(#[from] Refusal),
    #[error("too many payments are already waiting for this wallet's approval")]
    TooManyPending,
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Why a step on an approval did nothing.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StepError {
    /// No such approval, or not this wallet's.
    #[error("unknown approval")]
    Unknown,
    /// Already signed, denied, or expired.
    #[error("this payment is no longer waiting for approval")]
    NotPending,
    #[error("the signature is not the wallet's signature of this payment")]
    InvalidSignature,
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// What an owner's signature authorizes: the exact message, and the
/// signature over it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signed {
    pub message: Vec<u8>,
    pub signature: Signature,
}

/// How a wait for the owner ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Signed(Signed),
    Denied,
    /// Nobody decided before the approval expired, or before `wait`'s own
    /// deadline.
    TimedOut,
}

/// The approvals in the durable store.
#[derive(Clone)]
pub struct Approvals {
    kv: Kv,
}

fn approval_key(id: &str) -> String {
    format!("approval:{id}")
}

fn wallet_index(wallet: &str) -> String {
    format!("approvals:{wallet}")
}

impl Approvals {
    pub fn new(kv: Kv) -> Self {
        Self { kv }
    }

    /// Store a payment for its owner's approval. Refused unless the
    /// transaction is a plain payment from `new.wallet`.
    pub async fn create(&self, new: NewApproval<'_>) -> Result<Approval, CreateError> {
        let Inspected { payments, .. } = inspect(new.transaction, &new.wallet)?;
        let bytes = bincode::serialize(new.transaction)
            .expect("an in-memory transaction always serializes");
        assert!(
            bytes.len() <= TRANSACTION_BYTES_MAX,
            "an inspected payment fits one packet"
        );
        let now = self.kv.now();
        let approval = Approval {
            id: random_token(),
            wallet: new.wallet.to_string(),
            app: new.app,
            summary: new.summary.chars().take(SUMMARY_CHARS_MAX).collect(),
            amount_usd_minor: new.amount_usd_minor,
            payments,
            transaction: STANDARD.encode(bytes),
            status: Status::Pending,
            created_at_ms: now,
            expires_at_ms: now.saturating_add(millis(APPROVAL_TTL)),
        };
        let admitted = self
            .kv
            .backend()
            .zset_admit(ZsetAdmit {
                key: &wallet_index(&approval.wallet),
                member: &approval.id,
                score: approval.expires_at_ms,
                live_after: now,
                cap: PENDING_PER_WALLET,
                when_full: WhenFull::Refuse,
                expires_at: approval.expires_at_ms,
            })
            .await?;
        if admitted == Admitted::Full {
            return Err(CreateError::TooManyPending);
        }
        let written = self
            .kv
            .write_new(
                &approval_key(&approval.id),
                &approval,
                self.retained_until(&approval),
            )
            .await;
        match written {
            Ok(written) => {
                assert!(written, "approval ids are 256-bit random and never collide");
                Ok(approval)
            }
            Err(error) => {
                // The slot was reserved for a record that does not exist:
                // give it back, or it counts against the wallet's cap while
                // `pending` shows nothing to decide.
                self.unlist(&approval.id, &approval.wallet).await;
                Err(error.into())
            }
        }
    }

    /// `wallet`'s approval `id`, whatever its state; `None` when there is
    /// none or it belongs to another wallet.
    pub async fn get(&self, id: &str, wallet: &str) -> Result<Option<Approval>, StoreError> {
        Ok(self
            .kv
            .read::<Approval>(&approval_key(id))
            .await?
            .filter(|approval| approval.wallet == wallet))
    }

    /// The payments still waiting on `wallet`, soonest to expire first.
    pub async fn pending(&self, wallet: &str) -> Result<Vec<Approval>, StoreError> {
        let now = self.kv.now();
        let ids = self
            .kv
            .backend()
            .zset_live(&wallet_index(wallet), now, PENDING_PER_WALLET)
            .await?;
        let keys: Vec<String> = ids.iter().map(|id| approval_key(id)).collect();
        Ok(self
            .kv
            .read_many::<Approval>(&keys)
            .await?
            .into_iter()
            .flatten()
            .filter(|approval| approval.wallet == wallet && approval.is_open(now))
            .collect())
    }

    /// The transaction `wallet`'s owner is asked to sign for `id`: unsigned,
    /// as wire bytes, exactly as it was stored.
    pub async fn transaction_to_sign(&self, id: &str, wallet: &str) -> Result<Vec<u8>, StepError> {
        let approval = self.get(id, wallet).await?.ok_or(StepError::Unknown)?;
        if !approval.is_open(self.kv.now()) {
            return Err(StepError::NotPending);
        }
        Ok(STANDARD
            .decode(&approval.transaction)
            .expect("a stored transaction was encoded here"))
    }

    /// Record the owner's signature over the transaction's message. Refused
    /// unless it verifies under the wallet's key.
    pub async fn sign(
        &self,
        id: &str,
        wallet: &str,
        signature: Signature,
    ) -> Result<(), StepError> {
        let now = self.kv.now();
        let signed = self
            .transition(id, wallet, |approval| {
                if !approval.is_open(now) {
                    return Err(StepError::NotPending);
                }
                let message = stored_transaction(approval).message.serialize();
                let key = parse_address(&approval.wallet).expect("a stored wallet is an address");
                if !signature.verify(key.as_ref(), &message) {
                    return Err(StepError::InvalidSignature);
                }
                let mut next = approval.clone();
                next.status = Status::Signed {
                    signature: signature.to_string(),
                };
                Ok((Some(next.clone()), next))
            })
            .await?;
        self.unlist(id, wallet).await;
        // Best effort: the signature is stored and the payment proceeds
        // whether or not its owner's activity list hears of it.
        if let Err(error) = history::record(&self.kv, &signed, now).await {
            tracing::warn!(%error, "an approved payment was not added to its wallet's activity");
        }
        Ok(())
    }

    /// What `wallet`'s owner has approved, newest first.
    pub async fn paid(&self, wallet: &str) -> Result<Vec<history::Paid>, StoreError> {
        history::list(&self.kv, wallet).await
    }

    /// Record that the owner refused.
    pub async fn deny(&self, id: &str, wallet: &str) -> Result<(), StepError> {
        let now = self.kv.now();
        self.transition(id, wallet, |approval| {
            if !approval.is_open(now) {
                return Err(StepError::NotPending);
            }
            let mut next = approval.clone();
            next.status = Status::Denied;
            Ok((Some(next), ()))
        })
        .await?;
        self.unlist(id, wallet).await;
        Ok(())
    }

    /// Wait for the owner to decide on `id`, for `patience` at most.
    pub async fn wait(
        &self,
        id: &str,
        wallet: &str,
        patience: Duration,
    ) -> Result<Outcome, StoreError> {
        let give_up_at = self.kv.now().saturating_add(millis(patience));
        // One read per interval until the earlier of the two deadlines: a
        // bounded loop even if the clock were to stall.
        let polls_max = patience.as_millis() / POLL_INTERVAL.as_millis() + 2;
        for _ in 0..polls_max {
            let Some(approval) = self.get(id, wallet).await? else {
                return Ok(Outcome::TimedOut);
            };
            match &approval.status {
                Status::Signed { signature } => {
                    let signature = signature
                        .parse::<Signature>()
                        .expect("a stored signature was verified before it was stored");
                    let message = stored_transaction(&approval).message.serialize();
                    return Ok(Outcome::Signed(Signed { message, signature }));
                }
                Status::Denied => return Ok(Outcome::Denied),
                Status::Pending => {}
            }
            let now = self.kv.now();
            if approval.is_expired(now) || now >= give_up_at {
                return Ok(Outcome::TimedOut);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
        Ok(Outcome::TimedOut)
    }

    /// Apply `step` to `wallet`'s approval `id`, atomically: `step` sees the
    /// stored approval and returns what to store and what to answer.
    ///
    /// The record keeps the expiry it was created with, which already
    /// covers the retention window, so the transition is one write: a
    /// decision that was stored is never answered with an error.
    async fn transition<R>(
        &self,
        id: &str,
        wallet: &str,
        step: impl Fn(&Approval) -> Result<(Option<Approval>, R), StepError>,
    ) -> Result<R, StepError> {
        self.kv
            .revise_with::<Approval, _, _>(&approval_key(id), |stored| {
                let Some(approval) = stored.filter(|approval| approval.wallet == wallet) else {
                    return (None, Err(StepError::Unknown));
                };
                match step(approval) {
                    Ok((next, answer)) => (next, Ok(answer)),
                    Err(refused) => (None, Err(refused)),
                }
            })
            .await?
    }

    /// Stop listing an approval among the wallet's pending ones. Best
    /// effort, because the decision (or the failed write) it follows is
    /// already final: an entry left behind is hidden by `pending`, which
    /// filters by status, and stops counting against the cap when the
    /// approval expires, [`APPROVAL_TTL`] at most.
    async fn unlist(&self, id: &str, wallet: &str) {
        let removed = self
            .kv
            .backend()
            .zset_remove(&wallet_index(wallet), id)
            .await;
        if let Err(error) = removed {
            tracing::warn!(%error, "an approval stayed in its wallet's pending index");
        }
    }

    fn retained_until(&self, approval: &Approval) -> u64 {
        approval
            .expires_at_ms
            .saturating_add(millis(RETAIN_AFTER_EXPIRY))
    }
}

/// The transaction an approval was created for.
fn stored_transaction(approval: &Approval) -> VersionedTransaction {
    let bytes = STANDARD
        .decode(&approval.transaction)
        .expect("a stored transaction was encoded here");
    bincode::deserialize(&bytes).expect("a stored transaction was serialized here")
}

/// Put the owner's signature on `transaction`, after checking, here and
/// again, that it signs this transaction and nothing else: `signed.message`
/// must be `transaction`'s own message, byte for byte, and the signature
/// must verify over it under `wallet`.
///
/// This is the last check before a payment leaves, and it trusts nothing
/// the store returned: a tampered or misdelivered record fails here.
pub fn apply_signature(
    transaction: &mut VersionedTransaction,
    wallet: &Pubkey,
    signed: &Signed,
) -> Result<(), &'static str> {
    let Inspected { signer_index, .. } =
        inspect(transaction, wallet).map_err(|_| "the transaction is not a plain payment")?;
    if transaction.message.serialize() != signed.message {
        return Err("the approved message is not this transaction");
    }
    if !signed.signature.verify(wallet.as_ref(), &signed.message) {
        return Err("the signature is not the wallet's signature of this transaction");
    }
    transaction.signatures[signer_index] = signed.signature;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::inspect::tests::{transfer, unsigned};
    use super::*;
    use crate::store::conformance::manual_clock;
    use ed25519_dalek::{Signer, SigningKey};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    const TOKEN_PROGRAM: Pubkey =
        Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");

    struct Owner {
        key: SigningKey,
        wallet: Pubkey,
    }

    fn owner(seed: u8) -> Owner {
        let key = SigningKey::from_bytes(&[seed; 32]);
        let wallet = Pubkey::new_from_array(key.verifying_key().to_bytes());
        Owner { key, wallet }
    }

    impl Owner {
        fn sign(&self, message: &[u8]) -> Signature {
            Signature::from(self.key.sign(message).to_bytes())
        }
    }

    fn app() -> App {
        App {
            name: "Claude".to_string(),
            host: "claude".to_string(),
            kind: GrantKind::McpHost,
        }
    }

    fn payment(wallet: &Pubkey) -> VersionedTransaction {
        let sponsor = Pubkey::new_from_array([201; 32]);
        let payee = Pubkey::new_from_array([202; 32]);
        unsigned(
            &sponsor,
            &[transfer(wallet, &payee, 50_000, &TOKEN_PROGRAM)],
        )
    }

    async fn created(approvals: &Approvals, wallet: &Pubkey) -> (Approval, VersionedTransaction) {
        let transaction = payment(wallet);
        let approval = approvals
            .create(NewApproval {
                wallet: *wallet,
                app: app(),
                summary: "Pay $0.05 to api.example.com",
                amount_usd_minor: Some(500),
                transaction: &transaction,
            })
            .await
            .expect("a plain payment is stored");
        (approval, transaction)
    }

    fn message_of(wire: &[u8]) -> Vec<u8> {
        let transaction: VersionedTransaction = bincode::deserialize(wire).unwrap();
        transaction.message.serialize()
    }

    #[tokio::test]
    async fn an_owner_signs_the_payment_as_built_and_the_waiter_gets_it() {
        let approvals = Approvals::new(Kv::memory());
        let owner = owner(1);
        let wallet = owner.wallet.to_string();
        let (approval, mut transaction) = created(&approvals, &owner.wallet).await;
        assert_eq!(approval.payments.len(), 1);
        assert_eq!(approval.payments[0].amount, 50_000);
        assert_eq!(approvals.pending(&wallet).await.unwrap().len(), 1);

        let wire = approvals
            .transaction_to_sign(&approval.id, &wallet)
            .await
            .unwrap();
        // A payee may pin the blockhash it challenged with, so the owner is
        // shown the transaction exactly as it was built.
        let shown: VersionedTransaction = bincode::deserialize(&wire).unwrap();
        assert_eq!(shown, transaction);

        let signature = owner.sign(&shown.message.serialize());
        approvals
            .sign(&approval.id, &wallet, signature)
            .await
            .unwrap();
        assert!(approvals.pending(&wallet).await.unwrap().is_empty());

        let outcome = approvals
            .wait(&approval.id, &wallet, Duration::from_secs(1))
            .await
            .unwrap();
        let Outcome::Signed(signed) = outcome else {
            panic!("expected a signature, got {outcome:?}");
        };
        let built = transaction.message.clone();
        apply_signature(&mut transaction, &owner.wallet, &signed).unwrap();
        assert_eq!(
            transaction.message, built,
            "signing changes no message byte"
        );
        let index = transaction
            .message
            .static_account_keys()
            .iter()
            .position(|key| *key == owner.wallet)
            .unwrap();
        assert!(
            transaction.signatures[index]
                .verify(owner.wallet.as_ref(), &transaction.message.serialize())
        );
    }

    async fn sign_it(approvals: &Approvals, owner: &Owner, approval: &Approval) {
        let wallet = owner.wallet.to_string();
        let wire = approvals
            .transaction_to_sign(&approval.id, &wallet)
            .await
            .unwrap();
        approvals
            .sign(&approval.id, &wallet, owner.sign(&message_of(&wire)))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_approved_payment_is_listed_for_its_owner_only_newest_first() {
        let approvals = Approvals::new(Kv::memory());
        let stranger = owner(12);
        let owner = owner(11);
        let wallet = owner.wallet.to_string();
        let (first, _) = created(&approvals, &owner.wallet).await;
        sign_it(&approvals, &owner, &first).await;
        let (second, _) = created(&approvals, &owner.wallet).await;
        sign_it(&approvals, &owner, &second).await;

        let paid = approvals.paid(&wallet).await.unwrap();
        assert_eq!(paid.len(), 2);
        let ids: Vec<&str> = paid.iter().map(|p| p.id.as_str()).collect();
        assert!(ids.contains(&first.id.as_str()) && ids.contains(&second.id.as_str()));
        assert!(
            paid[0].approved_at_ms >= paid[1].approved_at_ms,
            "newest first"
        );
        assert_eq!(paid[0].summary, "Pay $0.05 to api.example.com");
        assert_eq!(
            paid[0].payments, first.payments,
            "the transfers read from the transaction"
        );
        assert_eq!(paid[0].app, app());

        // Another wallet sees none of it.
        assert!(
            approvals
                .paid(&stranger.wallet.to_string())
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn denied_or_expired_payments_are_not_listed() {
        let approvals = Approvals::new(Kv::memory());
        let owner = owner(13);
        let wallet = owner.wallet.to_string();
        let (denied, _) = created(&approvals, &owner.wallet).await;
        approvals.deny(&denied.id, &wallet).await.unwrap();
        let (_pending, _) = created(&approvals, &owner.wallet).await;
        assert!(approvals.paid(&wallet).await.unwrap().is_empty());
    }

    /// Store a payment record as the 90-day retention did: expiry and index
    /// score 90 days after its approval.
    async fn write_ninety_day_record(kv: &Kv, approval: &Approval, id: &str, approved_at_ms: u64) {
        let until = approved_at_ms + millis(Duration::from_secs(90 * 24 * 60 * 60));
        let paid = history::Paid {
            id: id.to_string(),
            wallet: approval.wallet.clone(),
            app: approval.app.clone(),
            summary: approval.summary.clone(),
            amount_usd_minor: approval.amount_usd_minor,
            payments: approval.payments.clone(),
            approved_at_ms,
        };
        kv.write(&format!("paid:{id}"), &paid, until).await.unwrap();
        kv.backend()
            .zset_admit(ZsetAdmit {
                key: &format!("paid-index:{}", approval.wallet),
                member: id,
                score: until,
                live_after: kv.now(),
                cap: history::HISTORY_PER_WALLET,
                when_full: WhenFull::EvictLowest,
                expires_at: until,
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_record_kept_under_a_longer_retention_is_dropped_past_the_current_one() {
        let (clock_fn, clock) = manual_clock();
        let kv = Kv::memory_with_clock(clock_fn);
        let approvals = Approvals::new(kv.clone());
        let owner = owner(15);
        let wallet = owner.wallet.to_string();
        let (approval, _) = created(&approvals, &owner.wallet).await;
        write_ninety_day_record(&kv, &approval, "old", kv.now()).await;
        assert_eq!(approvals.paid(&wallet).await.unwrap().len(), 1);

        // Past the current retention it is neither listed nor kept.
        clock.fetch_add(millis(history::HISTORY_RETENTION) + 1_000, Ordering::SeqCst);
        assert!(approvals.paid(&wallet).await.unwrap().is_empty());
        assert!(
            kv.read::<history::Paid>("paid:old")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn the_retention_pass_shortens_records_no_one_reads() {
        let (clock_fn, clock) = manual_clock();
        let kv = Kv::memory_with_clock(clock_fn);
        let approvals = Approvals::new(kv.clone());
        let owner = owner(16);
        let (approval, _) = created(&approvals, &owner.wallet).await;
        let now = kv.now();
        let past_retention = now - millis(history::HISTORY_RETENTION) - 1_000;
        write_ninety_day_record(&kv, &approval, "stale", past_retention).await;
        write_ninety_day_record(&kv, &approval, "recent", now).await;

        let pass = history::apply_retention(&kv).await.unwrap();
        assert_eq!(
            pass,
            history::RetentionPass {
                records: 2,
                deleted: 1
            }
        );
        assert!(
            kv.read::<history::Paid>("paid:stale")
                .await
                .unwrap()
                .is_none()
        );

        // Without anyone listing the wallet, the recent record now expires
        // with the current retention, not 90 days out.
        clock.fetch_add(millis(history::HISTORY_RETENTION) + 1_000, Ordering::SeqCst);
        assert!(
            kv.read::<history::Paid>("paid:recent")
                .await
                .unwrap()
                .is_none()
        );
        // Running it again is harmless.
        assert_eq!(history::apply_retention(&kv).await.unwrap().records, 0);
    }

    #[tokio::test]
    async fn the_retention_pass_never_brings_back_an_evicted_entry() {
        let (clock_fn, _) = manual_clock();
        let kv = Kv::memory_with_clock(clock_fn);
        let approvals = Approvals::new(kv.clone());
        let owner = owner(18);
        let wallet = owner.wallet.to_string();
        let (approval, _) = created(&approvals, &owner.wallet).await;
        let start = kv.now();
        for index in 0..history::HISTORY_PER_WALLET {
            write_ninety_day_record(&kv, &approval, &format!("old{index}"), start + index as u64)
                .await;
        }
        // Another writer evicts old0 from the full index; its record is not
        // yet deleted when the pass reads it.
        kv.backend()
            .zset_remove(&format!("paid-index:{wallet}"), "old0")
            .await
            .unwrap();
        let mut newest = approval.clone();
        newest.id = "newest".to_string();
        history::record(&kv, &newest, kv.now()).await.unwrap();

        history::apply_retention(&kv).await.unwrap();
        let ids: Vec<String> = approvals
            .paid(&wallet)
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(ids.len(), history::HISTORY_PER_WALLET);
        assert!(
            ids.contains(&"newest".to_string()),
            "the newer payment keeps its slot"
        );
        assert!(
            !ids.contains(&"old0".to_string()),
            "the evicted entry stays evicted"
        );
    }

    #[tokio::test]
    async fn a_full_history_mixing_retentions_evicts_the_oldest_payment() {
        let (clock_fn, clock) = manual_clock();
        let kv = Kv::memory_with_clock(clock_fn);
        let approvals = Approvals::new(kv.clone());
        let owner = owner(17);
        let wallet = owner.wallet.to_string();
        let (approval, _) = created(&approvals, &owner.wallet).await;
        let start = kv.now();
        // The index is full of 90-day records, the oldest first...
        for index in 0..history::HISTORY_PER_WALLET - 1 {
            write_ninety_day_record(&kv, &approval, &format!("old{index}"), start + index as u64)
                .await;
        }
        clock.fetch_add(1_000, Ordering::SeqCst);
        // ...and one newer payment filed under the current retention.
        let mut newer = approval.clone();
        newer.id = "newer".to_string();
        history::record(&kv, &newer, kv.now()).await.unwrap();

        history::apply_retention(&kv).await.unwrap();
        clock.fetch_add(1_000, Ordering::SeqCst);
        let mut newest = approval.clone();
        newest.id = "newest".to_string();
        history::record(&kv, &newest, kv.now()).await.unwrap();

        let ids: Vec<String> = approvals
            .paid(&wallet)
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(ids.len(), history::HISTORY_PER_WALLET);
        assert_eq!(&ids[..2], ["newest", "newer"], "the newer payment is kept");
        assert!(
            !ids.contains(&"old0".to_string()),
            "the oldest payment is evicted"
        );
    }

    #[tokio::test]
    async fn the_activity_list_keeps_the_newest_and_forgets_after_retention() {
        let (clock_fn, clock) = manual_clock();
        let kv = Kv::memory_with_clock(clock_fn);
        let approvals = Approvals::new(kv.clone());
        let owner = owner(14);
        let wallet = owner.wallet.to_string();
        let (approval, _) = created(&approvals, &owner.wallet).await;
        let start = kv.now();
        for index in 0..history::HISTORY_PER_WALLET + 3 {
            let mut copy = approval.clone();
            copy.id = format!("copy{index}");
            history::record(&kv, &copy, start + index as u64)
                .await
                .unwrap();
        }
        let paid = approvals.paid(&wallet).await.unwrap();
        assert_eq!(paid.len(), history::HISTORY_PER_WALLET);
        assert_eq!(
            paid[0].id,
            format!("copy{}", history::HISTORY_PER_WALLET + 2)
        );
        assert!(
            paid.iter().all(|p| p.id != "copy0" && p.id != "copy2"),
            "oldest dropped"
        );
        // Evicted records are deleted, not only unlisted.
        assert!(
            kv.read::<history::Paid>("paid:copy0")
                .await
                .unwrap()
                .is_none()
        );

        clock.fetch_add(millis(history::HISTORY_RETENTION) + 1_000, Ordering::SeqCst);
        assert!(approvals.paid(&wallet).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_the_transactions_own_message_can_be_signed_and_only_once() {
        let approvals = Approvals::new(Kv::memory());
        let owner = owner(2);
        let wallet = owner.wallet.to_string();
        let (approval, transaction) = created(&approvals, &owner.wallet).await;

        // The same payment over another blockhash is another message.
        let mut moved = transaction.clone();
        moved
            .message
            .set_recent_blockhash(solana_hash::Hash::new_from_array([2; 32]));
        for other_message in [moved.message.serialize(), b"anything".to_vec()] {
            assert_eq!(
                approvals
                    .sign(&approval.id, &wallet, owner.sign(&other_message))
                    .await,
                Err(StepError::InvalidSignature)
            );
        }
        let signature = owner.sign(&transaction.message.serialize());
        approvals
            .sign(&approval.id, &wallet, signature)
            .await
            .unwrap();
        // Decided once: nothing more is accepted.
        assert_eq!(
            approvals.sign(&approval.id, &wallet, signature).await,
            Err(StepError::NotPending)
        );
        assert_eq!(
            approvals.transaction_to_sign(&approval.id, &wallet).await,
            Err(StepError::NotPending)
        );
        assert_eq!(
            approvals.deny(&approval.id, &wallet).await,
            Err(StepError::NotPending)
        );
    }

    #[tokio::test]
    async fn another_key_or_another_wallet_cannot_sign_or_see_it() {
        let approvals = Approvals::new(Kv::memory());
        let owner = owner(3);
        let intruder = super::tests::owner(4);
        let wallet = owner.wallet.to_string();
        let other = intruder.wallet.to_string();
        let (approval, _) = created(&approvals, &owner.wallet).await;
        let wire = approvals
            .transaction_to_sign(&approval.id, &wallet)
            .await
            .unwrap();
        let message = message_of(&wire);

        // A valid signature, by the wrong key.
        assert_eq!(
            approvals
                .sign(&approval.id, &wallet, intruder.sign(&message))
                .await,
            Err(StepError::InvalidSignature)
        );
        // The right id, asked for by another wallet: it does not exist.
        assert!(approvals.get(&approval.id, &other).await.unwrap().is_none());
        for refused in [
            approvals
                .transaction_to_sign(&approval.id, &other)
                .await
                .map(|_| ()),
            approvals
                .sign(&approval.id, &other, intruder.sign(&message))
                .await,
            approvals.deny(&approval.id, &other).await,
        ] {
            assert_eq!(refused, Err(StepError::Unknown));
        }
        assert!(approvals.pending(&other).await.unwrap().is_empty());
        assert_eq!(
            approvals.deny("no-such-approval", &wallet).await,
            Err(StepError::Unknown)
        );
        // Still the owner's to decide.
        approvals.deny(&approval.id, &wallet).await.unwrap();
        assert_eq!(
            approvals
                .wait(&approval.id, &wallet, Duration::from_secs(1))
                .await
                .unwrap(),
            Outcome::Denied
        );
    }

    #[tokio::test]
    async fn an_expired_approval_cannot_be_signed_and_the_wait_ends() {
        let (clock, now) = manual_clock();
        let approvals = Approvals::new(Kv::memory_with_clock(clock));
        let owner = owner(5);
        let wallet = owner.wallet.to_string();
        let (approval, _) = created(&approvals, &owner.wallet).await;
        let wire = approvals
            .transaction_to_sign(&approval.id, &wallet)
            .await
            .unwrap();

        now.fetch_add(millis(APPROVAL_TTL), Ordering::SeqCst);
        assert_eq!(
            approvals
                .sign(&approval.id, &wallet, owner.sign(&message_of(&wire)))
                .await,
            Err(StepError::NotPending)
        );
        assert!(approvals.pending(&wallet).await.unwrap().is_empty());
        let expired = approvals.get(&approval.id, &wallet).await.unwrap().unwrap();
        assert!(
            expired.is_expired(approvals.kv.now()),
            "still readable, as expired"
        );
        assert_eq!(
            approvals
                .wait(&approval.id, &wallet, Duration::from_secs(60))
                .await
                .unwrap(),
            Outcome::TimedOut
        );
    }

    #[tokio::test]
    async fn a_wait_gives_up_at_its_own_deadline() {
        let approvals = Approvals::new(Kv::memory());
        let owner = owner(6);
        let (approval, _) = created(&approvals, &owner.wallet).await;
        let outcome = approvals
            .wait(
                &approval.id,
                &owner.wallet.to_string(),
                Duration::from_millis(600),
            )
            .await
            .unwrap();
        assert_eq!(outcome, Outcome::TimedOut);
    }

    #[tokio::test]
    async fn a_transaction_that_is_not_a_payment_is_never_stored() {
        let approvals = Approvals::new(Kv::memory());
        let owner = owner(7);
        // The wallet as fee payer: refused by inspection.
        let payee = Pubkey::new_from_array([203; 32]);
        let transaction = unsigned(
            &owner.wallet,
            &[transfer(&owner.wallet, &payee, 1, &TOKEN_PROGRAM)],
        );
        let refused = approvals
            .create(NewApproval {
                wallet: owner.wallet,
                app: app(),
                summary: "x",
                amount_usd_minor: None,
                transaction: &transaction,
            })
            .await;
        assert!(matches!(
            refused,
            Err(CreateError::Refused(Refusal::WalletPaysFee))
        ));
        assert!(
            approvals
                .pending(&owner.wallet.to_string())
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_wallet_holds_a_bounded_number_of_pending_approvals() {
        let approvals = Approvals::new(Kv::memory());
        let owner = owner(8);
        for _ in 0..PENDING_PER_WALLET {
            created(&approvals, &owner.wallet).await;
        }
        let transaction = payment(&owner.wallet);
        let refused = approvals
            .create(NewApproval {
                wallet: owner.wallet,
                app: app(),
                summary: "one too many",
                amount_usd_minor: None,
                transaction: &transaction,
            })
            .await;
        assert!(matches!(refused, Err(CreateError::TooManyPending)));
    }

    fn faulty() -> (Approvals, Arc<crate::store::conformance::Faulty>) {
        let clock = crate::store::system_clock();
        let backend = Arc::new(crate::store::conformance::Faulty::new(clock.clone()));
        let kv = Kv::new(
            backend.clone(),
            Arc::new(crate::store::Sealer::random()),
            clock,
        );
        (Approvals::new(kv), backend)
    }

    /// Once the decision is stored the payment can complete, so a failure
    /// to tidy the pending index must not be reported as a failed approval.
    #[tokio::test]
    async fn a_stored_decision_succeeds_even_when_the_index_cannot_be_tidied() {
        use crate::store::conformance::Op;
        let (approvals, backend) = faulty();
        let owner = owner(11);
        let wallet = owner.wallet.to_string();
        let (signed, _) = created(&approvals, &owner.wallet).await;
        let (denied, _) = created(&approvals, &owner.wallet).await;
        let wire = approvals
            .transaction_to_sign(&signed.id, &wallet)
            .await
            .unwrap();

        // Everything a transition might do after its one write.
        backend.fail(Op::ZsetRemove, "approvals:");
        approvals
            .sign(&signed.id, &wallet, owner.sign(&message_of(&wire)))
            .await
            .expect("the signature is stored");
        backend.fail(Op::Extend, "approval:");
        approvals
            .deny(&denied.id, &wallet)
            .await
            .expect("the refusal is stored");
        backend.heal();

        let outcome = approvals
            .wait(&signed.id, &wallet, Duration::ZERO)
            .await
            .unwrap();
        assert!(matches!(outcome, Outcome::Signed(_)));
        let outcome = approvals
            .wait(&denied.id, &wallet, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(outcome, Outcome::Denied);
        // Still indexed, but decided: nothing is left for the owner to do.
        assert!(approvals.pending(&wallet).await.unwrap().is_empty());
    }

    /// The other half: a decision that was not stored is an error, and the
    /// approval is still the owner's to decide.
    #[tokio::test]
    async fn a_decision_that_cannot_be_stored_fails_and_leaves_it_pending() {
        use crate::store::conformance::Op;
        let (approvals, backend) = faulty();
        let owner = owner(13);
        let wallet = owner.wallet.to_string();
        let (approval, transaction) = created(&approvals, &owner.wallet).await;
        let signature = owner.sign(&transaction.message.serialize());

        backend.fail(Op::Replace, "approval:");
        assert!(matches!(
            approvals.sign(&approval.id, &wallet, signature).await,
            Err(StepError::Store(_))
        ));
        assert!(matches!(
            approvals.deny(&approval.id, &wallet).await,
            Err(StepError::Store(_))
        ));
        backend.heal();

        assert_eq!(approvals.pending(&wallet).await.unwrap().len(), 1);
        approvals
            .sign(&approval.id, &wallet, signature)
            .await
            .unwrap();
    }

    /// A slot reserved for a record that was never stored would count
    /// against the cap while the owner sees nothing to decide.
    #[tokio::test]
    async fn an_approval_that_cannot_be_stored_gives_its_slot_back() {
        use crate::store::conformance::Op;
        let (approvals, backend) = faulty();
        let owner = owner(12);
        let transaction = payment(&owner.wallet);

        backend.fail(Op::SetNew, "approval:");
        for _ in 0..PENDING_PER_WALLET {
            let failed = approvals
                .create(NewApproval {
                    wallet: owner.wallet,
                    app: app(),
                    summary: "never stored",
                    amount_usd_minor: None,
                    transaction: &transaction,
                })
                .await;
            assert!(matches!(failed, Err(CreateError::Store(_))));
        }
        backend.heal();

        for _ in 0..PENDING_PER_WALLET {
            created(&approvals, &owner.wallet).await;
        }
        let pending = approvals.pending(&owner.wallet.to_string()).await.unwrap();
        assert_eq!(pending.len(), PENDING_PER_WALLET);
    }

    /// The last check before a payment leaves must not trust the store.
    #[tokio::test]
    async fn a_signature_is_applied_only_to_the_transaction_it_signs() {
        let owner = owner(9);
        let sign = |transaction: &VersionedTransaction| {
            let message = transaction.message.serialize();
            Signed {
                signature: owner.sign(&message),
                message,
            }
        };
        let genuine = payment(&owner.wallet);
        let signed = sign(&genuine);

        // A different payment (another amount) with the genuine signature.
        let sponsor = Pubkey::new_from_array([201; 32]);
        let payee = Pubkey::new_from_array([202; 32]);
        let mut other = unsigned(
            &sponsor,
            &[transfer(&owner.wallet, &payee, 50_001, &TOKEN_PROGRAM)],
        );
        assert!(apply_signature(&mut other, &owner.wallet, &signed).is_err());
        assert!(other.signatures.iter().all(|s| *s == Signature::default()));

        // The same payment over another blockhash: a payee that pinned the
        // blockhash would refuse it, so it is not the approved transaction.
        let mut moved = genuine.clone();
        moved
            .message
            .set_recent_blockhash(solana_hash::Hash::new_from_array([8; 32]));
        assert!(apply_signature(&mut moved, &owner.wallet, &signed).is_err());
        assert!(apply_signature(&mut moved, &owner.wallet, &sign(&genuine)).is_err());

        // The genuine message with another key's signature.
        let intruder = super::tests::owner(10);
        let forged = Signed {
            signature: intruder.sign(&signed.message),
            message: signed.message.clone(),
        };
        let mut transaction = genuine.clone();
        assert!(apply_signature(&mut transaction, &owner.wallet, &forged).is_err());

        // A message that does not parse.
        let garbage = Signed {
            signature: signed.signature,
            message: vec![1, 2, 3],
        };
        assert!(apply_signature(&mut transaction, &owner.wallet, &garbage).is_err());
        assert_eq!(transaction, genuine, "a refused signature changes nothing");

        apply_signature(&mut transaction, &owner.wallet, &signed).unwrap();
    }
}
