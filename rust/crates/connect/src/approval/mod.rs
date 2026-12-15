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
//! - the owner signs the message [`Approvals::prepare`] last produced: the
//!   stored transaction with a fresh recent blockhash and nothing else
//!   changed, because a person takes longer to approve than a blockhash
//!   lives;
//! - a signature is accepted only if it verifies over that message under
//!   the wallet's key, and whoever uses it checks both again.
//!
//! Approvals live in the durable store, so the instance that receives the
//! signature need not be the one whose tool call waits for it.

pub mod inspect;
#[cfg(feature = "privy")]
pub mod routes;
pub mod signer;

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use solana_hash::Hash;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;

use crate::grants::GrantKind;
use crate::protocol::random_token;
use crate::store::{Admitted, Kv, StoreError, WhenFull, ZsetAdmit, millis};
use inspect::{Inspected, Payment, Refusal, inspect, parse_address};

/// How long an owner has to approve. Long enough to find the tab, read the
/// payment and use a passkey; short enough that an app's request is still
/// what the owner remembers asking for.
pub const APPROVAL_TTL: Duration = Duration::from_secs(5 * 60);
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
    /// Signed by the owner: the signature, base58, over `prepared_message`.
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
    /// The unsigned transaction as it was built, base64.
    transaction: String,
    /// The message the owner is asked to sign: `transaction`'s, with the
    /// recent blockhash [`Approvals::prepare`] last put in. Base64.
    prepared_message: Option<String>,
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
            message: prepared_message(self).ok_or("the approval was never prepared")?,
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
    /// [`Approvals::sign`] before any [`Approvals::prepare`].
    #[error("this payment has not been prepared for signing")]
    NotPrepared,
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
            prepared_message: None,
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

    /// Ready `id` for signing: its transaction with `blockhash` as the
    /// recent blockhash, unsigned, as wire bytes. The owner signs this
    /// message; a later call replaces it, and only the latest can be signed.
    pub async fn prepare(
        &self,
        id: &str,
        wallet: &str,
        blockhash: Hash,
    ) -> Result<Vec<u8>, StepError> {
        let now = self.kv.now();
        let prepared = self
            .transition(id, wallet, |approval| {
                if !approval.is_open(now) {
                    return Err(StepError::NotPending);
                }
                let mut transaction = stored_transaction(approval);
                transaction.message.set_recent_blockhash(blockhash);
                let mut next = approval.clone();
                next.prepared_message = Some(STANDARD.encode(transaction.message.serialize()));
                let wire = bincode::serialize(&transaction)
                    .expect("an in-memory transaction always serializes");
                Ok((Some(next), wire))
            })
            .await?;
        Ok(prepared)
    }

    /// Record the owner's signature over the prepared message. Refused
    /// unless it verifies under the wallet's key.
    pub async fn sign(
        &self,
        id: &str,
        wallet: &str,
        signature: Signature,
    ) -> Result<(), StepError> {
        let now = self.kv.now();
        self.transition(id, wallet, |approval| {
            if !approval.is_open(now) {
                return Err(StepError::NotPending);
            }
            let message = prepared_message(approval).ok_or(StepError::NotPrepared)?;
            let key = parse_address(&approval.wallet).expect("a stored wallet is an address");
            if !signature.verify(key.as_ref(), &message) {
                return Err(StepError::InvalidSignature);
            }
            let mut next = approval.clone();
            next.status = Status::Signed {
                signature: signature.to_string(),
            };
            Ok((Some(next), ()))
        })
        .await?;
        self.unlist(id, wallet).await;
        Ok(())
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
                    let message =
                        prepared_message(&approval).expect("a signed approval was prepared");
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
    async fn transition<R>(
        &self,
        id: &str,
        wallet: &str,
        step: impl Fn(&Approval) -> Result<(Option<Approval>, R), StepError>,
    ) -> Result<R, StepError> {
        // Past the record's own expiry the write below only has to outlive
        // the retention window.
        let retain_until = self
            .kv
            .now()
            .saturating_add(millis(APPROVAL_TTL))
            .saturating_add(millis(RETAIN_AFTER_EXPIRY));
        self.kv
            .update_with::<Approval, _, _>(&approval_key(id), retain_until, |stored| {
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

fn prepared_message(approval: &Approval) -> Option<Vec<u8>> {
    approval.prepared_message.as_ref().map(|message| {
        STANDARD
            .decode(message)
            .expect("a prepared message was encoded here")
    })
}

/// Put the owner's signature on `transaction`, after checking, here and
/// again, that it signs this transaction and nothing else: `signed.message`
/// must be `transaction`'s own message with only the recent blockhash
/// replaced, and the signature must verify over it under `wallet`.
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
    let approved: solana_message::VersionedMessage =
        bincode::deserialize(&signed.message).map_err(|_| "the approved message does not parse")?;
    let mut expected = transaction.message.clone();
    expected.set_recent_blockhash(*approved.recent_blockhash());
    if expected.serialize() != signed.message {
        return Err("the approved message is not this transaction");
    }
    if !signed.signature.verify(wallet.as_ref(), &signed.message) {
        return Err("the signature is not the wallet's signature of this transaction");
    }
    transaction.message = expected;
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
    async fn an_owner_signs_the_prepared_payment_and_the_waiter_gets_it() {
        let approvals = Approvals::new(Kv::memory());
        let owner = owner(1);
        let wallet = owner.wallet.to_string();
        let (approval, mut transaction) = created(&approvals, &owner.wallet).await;
        assert_eq!(approval.payments.len(), 1);
        assert_eq!(approval.payments[0].amount, 50_000);
        assert_eq!(approvals.pending(&wallet).await.unwrap().len(), 1);

        let blockhash = Hash::new_from_array([9; 32]);
        let wire = approvals
            .prepare(&approval.id, &wallet, blockhash)
            .await
            .unwrap();
        let prepared: VersionedTransaction = bincode::deserialize(&wire).unwrap();
        assert_eq!(*prepared.message.recent_blockhash(), blockhash);
        assert!(
            prepared
                .signatures
                .iter()
                .all(|s| *s == Signature::default())
        );

        let signature = owner.sign(&prepared.message.serialize());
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
        apply_signature(&mut transaction, &owner.wallet, &signed).unwrap();
        assert_eq!(*transaction.message.recent_blockhash(), blockhash);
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

    #[tokio::test]
    async fn only_the_latest_prepared_message_can_be_signed() {
        let approvals = Approvals::new(Kv::memory());
        let owner = owner(2);
        let wallet = owner.wallet.to_string();
        let (approval, _) = created(&approvals, &owner.wallet).await;

        let unprepared = owner.sign(b"anything");
        assert_eq!(
            approvals.sign(&approval.id, &wallet, unprepared).await,
            Err(StepError::NotPrepared)
        );
        let first = approvals
            .prepare(&approval.id, &wallet, Hash::new_from_array([1; 32]))
            .await
            .unwrap();
        let second = approvals
            .prepare(&approval.id, &wallet, Hash::new_from_array([2; 32]))
            .await
            .unwrap();
        let stale = owner.sign(&message_of(&first));
        assert_eq!(
            approvals.sign(&approval.id, &wallet, stale).await,
            Err(StepError::InvalidSignature)
        );
        approvals
            .sign(&approval.id, &wallet, owner.sign(&message_of(&second)))
            .await
            .unwrap();
        // Decided once: nothing more is accepted.
        assert_eq!(
            approvals
                .sign(&approval.id, &wallet, owner.sign(&message_of(&second)))
                .await,
            Err(StepError::NotPending)
        );
        assert_eq!(
            approvals
                .prepare(&approval.id, &wallet, Hash::new_from_array([3; 32]))
                .await,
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
            .prepare(&approval.id, &wallet, Hash::new_from_array([5; 32]))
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
                .prepare(&approval.id, &other, Hash::new_from_array([6; 32]))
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
            .prepare(&approval.id, &wallet, Hash::new_from_array([7; 32]))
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
            .prepare(&signed.id, &wallet, Hash::new_from_array([7; 32]))
            .await
            .unwrap();

        backend.fail(Op::ZsetRemove, "approvals:");
        approvals
            .sign(&signed.id, &wallet, owner.sign(&message_of(&wire)))
            .await
            .expect("the signature is stored");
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
        let blockhash = Hash::new_from_array([8; 32]);
        let sign = |transaction: &VersionedTransaction| {
            let mut prepared = transaction.clone();
            prepared.message.set_recent_blockhash(blockhash);
            let message = prepared.message.serialize();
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
