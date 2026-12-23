//! The signer of a hosted wallet: its owner, asked through connect.pay.sh.
//!
//! pay-connect has no key for the wallets it hosts. When a tool call needs
//! a payment signed, [`OwnerSigner`] stores it as an approval, shows the
//! owner where to approve it (an MCP URL elicitation when the app supports
//! one), and waits. The signature the owner makes in their browser is
//! checked against the transaction before it is used
//! ([`super::apply_signature`]).
//!
//! Two objects are made for each tool call and share one [`Call`]:
//! [`OwnerApproval`] is the gate pay runs before it signs, which is told
//! what the payment is and which client is asking; [`OwnerSigner`] is the
//! signer pay then hands the transaction to.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use pay_core::keystore::{AuthGate, AuthIntent};
use pay_core::signer::AuthOverride;
use pay_mcp::{ApprovalPolicy, EarlyAnswer, PendingApproval};
use rmcp::model::{ElicitRequestParams, ElicitationAction};
use rmcp::service::{ElicitationMode, Peer, RoleServer};
use solana_keychain::{SignTransactionResult, SignerError, SolanaSigner, TransactionSigner};
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;

use super::{APPROVAL_TTL, App, Approvals, CreateError, NewApproval, Outcome, apply_signature};

/// What the owner is told when a wallet is asked for anything but a payment.
const PAYMENTS_ONLY: &str = "A pay.sh wallet signs one payment at a time, each approved by its \
     owner on connect.pay.sh. This request is not a single payment, so it cannot be approved.";

/// What one tool call has announced about the payment it is about to sign.
#[derive(Default)]
pub struct Call {
    announced: Mutex<Option<Announced>>,
    /// Why the signature did not happen, for the user. A signer's error
    /// type carries no detail, so the reason travels here and
    /// [`OwnerApproval::failure_note`] hands it to the tool.
    failure: Mutex<Option<String>>,
    /// Where to tell the tool that the payment waits on a link the client
    /// cannot show, so it can answer the agent before the owner decides.
    early: Mutex<Option<tokio::sync::oneshot::Sender<PendingApproval>>>,
}

struct Announced {
    summary: String,
    amount_usd_minor: Option<u64>,
    peer: Option<Peer<RoleServer>>,
}

impl Call {
    fn announce(&self, announced: Announced) {
        *self.slot() = Some(announced);
    }

    /// The announcement, once: a second signature needs a second gate.
    fn take(&self) -> Option<Announced> {
        self.slot().take()
    }

    /// Record why no signature was made, and return the signer's error.
    fn fail(&self, why: String) -> SignerError {
        *self
            .failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(why.clone());
        SignerError::SigningFailed(why)
    }

    /// Tell the tool, once, that the payment waits on `pending`'s link.
    /// Nothing happens when the tool did not ask, or was already told.
    fn announce_pending(&self, pending: PendingApproval) {
        let sender = self
            .early
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(sender) = sender {
            // The tool may have finished already; then there is nobody to tell.
            let _ = sender.send(pending);
        }
    }

    fn take_failure(&self) -> Option<String> {
        self.failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Option<Announced>> {
        // A panic while this was held leaves an `Option`, which is valid
        // whatever was being stored.
        self.announced
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// The approval policy of a hosted wallet: no limit to check, because the
/// owner decides each payment. The gate only records what is being asked.
pub struct OwnerApproval {
    pub call: Arc<Call>,
    /// The wallet that pays: only its own calls collect a detached result.
    pub wallet: Pubkey,
}

impl ApprovalPolicy for OwnerApproval {
    fn gate(&self, peer: Option<&Peer<RoleServer>>) -> AuthOverride {
        Some(Box::new(Announce {
            call: self.call.clone(),
            peer: peer.cloned(),
        }))
    }

    fn failure_note(&self) -> Option<String> {
        self.call.take_failure()
    }

    fn early_answer(&self) -> Option<EarlyAnswer> {
        let (sender, pending) = tokio::sync::oneshot::channel();
        *self
            .call
            .early
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(sender);
        Some(EarlyAnswer {
            payer: self.wallet.to_string(),
            pending,
        })
    }

    fn payer(&self) -> Option<String> {
        Some(self.wallet.to_string())
    }
}

struct Announce {
    call: Arc<Call>,
    peer: Option<Peer<RoleServer>>,
}

impl AuthGate for Announce {
    /// Accept a single payment and remember it for the signer. Everything
    /// else a wallet can be asked for (a recurring authority, a session, a
    /// sign-in proof) is refused here, before anything is built.
    fn authenticate(&self, intent: &AuthIntent) -> pay_core::keystore::Result<()> {
        let AuthIntent::AuthorizePayment {
            message,
            amount_minor_units,
            recurring: false,
            ..
        } = intent
        else {
            return Err(pay_core::keystore::Error::AuthDenied(
                PAYMENTS_ONLY.to_string(),
            ));
        };
        self.call.announce(Announced {
            summary: message.clone(),
            amount_usd_minor: *amount_minor_units,
            peer: self.peer.clone(),
        });
        Ok(())
    }

    fn is_available(&self) -> bool {
        true
    }
}

/// Signs for a hosted wallet by asking its owner.
pub struct OwnerSigner {
    pub approvals: Approvals,
    pub wallet: Pubkey,
    /// The connection the payment is for, as the owner knows it.
    pub app: App,
    /// connect.pay.sh, without a trailing slash.
    pub pages_url: String,
    pub call: Arc<Call>,
}

impl OwnerSigner {
    fn approval_url(&self, id: &str) -> String {
        format!("{}/a/{id}", self.pages_url)
    }

    /// Wait for the owner, showing them the link through the client when it
    /// can. A client that declines the link has refused the payment.
    async fn decided(
        &self,
        id: &str,
        summary: &str,
        peer: Option<Peer<RoleServer>>,
    ) -> Result<Outcome, SignerError> {
        let wallet = self.wallet.to_string();
        let wait = self.approvals.wait(id, &wallet, APPROVAL_TTL);
        tokio::pin!(wait);
        let Some(peer) = peer.filter(|peer| {
            peer.supported_elicitation_modes()
                .contains(&ElicitationMode::Url)
        }) else {
            // The client cannot be sent the link while the call waits: hand
            // it to the tool, which answers the agent with it now and lets
            // this call finish in the background. The owner can also find
            // the payment on connect.pay.sh, which lists what is waiting.
            self.call.announce_pending(PendingApproval {
                id: id.to_string(),
                message: pending_message(summary, &self.approval_url(id)),
            });
            return wait.await.map_err(|error| self.store_failed(error));
        };
        let asked = peer.create_elicitation(ElicitRequestParams::UrlElicitationParams {
            meta: None,
            message: format!("Approve this payment with your passkey: {summary}"),
            url: self.approval_url(id),
            elicitation_id: id.to_string(),
        });
        tokio::pin!(asked);
        tokio::select! {
            outcome = &mut wait => outcome.map_err(|error| self.store_failed(error)),
            answer = &mut asked => match answer.map(|answer| answer.action) {
                // The owner is on their way to the page, or the client could
                // not show the link at all: either way the page decides.
                Ok(ElicitationAction::Accept) | Err(_) => wait.await.map_err(|error| self.store_failed(error)),
                Ok(_) => {
                    // Best effort: the approval also expires by itself.
                    if let Err(error) = self.approvals.deny(id, &wallet).await {
                        tracing::warn!(%error, "could not record a declined approval");
                    }
                    Ok(Outcome::Denied)
                }
            },
        }
    }
}

/// What the agent shows the user when its client cannot show the link: a
/// Markdown link, which hosts render as a card, and the deadline.
fn pending_message(summary: &str, url: &str) -> String {
    format!(
        "This payment waits for the wallet owner's approval: {summary}. Show the user this link \
         now; they approve it with their passkey within {} seconds, or it is cancelled: \
         [Approve the payment]({url})",
        APPROVAL_TTL.as_secs()
    )
}

impl OwnerSigner {
    fn store_failed(&self, error: crate::store::StoreError) -> SignerError {
        tracing::error!(%error, "an approval could not be read or written");
        self.call.fail(
            "pay.sh could not reach its state store, so the payment was not approved. Try again \
             in a moment."
                .to_string(),
        )
    }
}

#[async_trait]
impl SolanaSigner for OwnerSigner {
    fn pubkey(&self) -> Pubkey {
        self.wallet
    }

    /// Never signed: bytes that are not a transaction cannot be shown to
    /// the owner as what they are.
    async fn sign_message(&self, _message: &[u8]) -> Result<Signature, SignerError> {
        Err(self.call.fail(PAYMENTS_ONLY.to_string()))
    }

    async fn is_available(&self) -> bool {
        true
    }
}

#[async_trait]
impl TransactionSigner for OwnerSigner {
    async fn sign_transaction(
        &self,
        tx: &mut VersionedTransaction,
    ) -> Result<SignTransactionResult, SignerError> {
        let announced = self.call.take().ok_or_else(|| {
            self.call.fail(
                "No payment was announced for this signature, so it was not requested.".to_string(),
            )
        })?;
        let approval = self
            .approvals
            .create(NewApproval {
                wallet: self.wallet,
                app: self.app.clone(),
                summary: &announced.summary,
                amount_usd_minor: announced.amount_usd_minor,
                transaction: tx,
            })
            .await
            .map_err(|error| match error {
                CreateError::Refused(why) => self.call.fail(format!(
                    "This payment cannot be approved from a pay.sh wallet: {why}."
                )),
                CreateError::TooManyPending => self.call.fail(format!(
                    "Too many payments are waiting for approval at {}. Approve or deny them \
                     first.",
                    self.pages_url
                )),
                CreateError::Store(error) => self.store_failed(error),
            })?;
        let url = self.approval_url(&approval.id);
        tracing::info!(
            wallet = %self.wallet,
            app = %self.app.name,
            "payment waiting for its owner's approval"
        );
        match self
            .decided(&approval.id, &announced.summary, announced.peer)
            .await?
        {
            Outcome::Signed(signed) => {
                apply_signature(tx, &self.wallet, &signed).map_err(|why| {
                    tracing::error!(why, "an approval's signature did not match its payment");
                    self.call
                        .fail(format!("The approval could not be used: {why}."))
                })?;
                let wire = bincode::serialize(tx)
                    .map_err(|error| SignerError::SerializationError(error.to_string()))?;
                let result = (STANDARD.encode(wire), signed.signature);
                let complete = tx.signatures.iter().all(|s| *s != Signature::default());
                Ok(if complete {
                    SignTransactionResult::Complete(result)
                } else {
                    SignTransactionResult::Partial(result)
                })
            }
            Outcome::Denied => Err(self
                .call
                .fail("The payment was declined by the wallet's owner.".to_string())),
            Outcome::TimedOut => Err(self.call.fail(format!(
                "This payment was not approved in time. It needs the wallet owner's passkey at \
                 {url}; ask again to get a new link."
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::inspect::tests::{transfer, unsigned};
    use super::*;
    use crate::grants::GrantKind;
    use crate::store::Kv;
    use ed25519_dalek::{Signer, SigningKey};
    use pay_core::keystore::{PaymentAmount, UsdAmount};

    const TOKEN_PROGRAM: Pubkey =
        Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");

    fn payment_intent() -> AuthIntent {
        AuthIntent::authorize_payment_details(
            &PaymentAmount::Usd(UsdAmount::from_minor_units(500)),
            "search",
            "api.example.com",
        )
    }

    struct Fixture {
        key: SigningKey,
        signer: Arc<OwnerSigner>,
        gate: OwnerApproval,
        approvals: Approvals,
    }

    fn fixture() -> Fixture {
        let key = SigningKey::from_bytes(&[42; 32]);
        let wallet = Pubkey::new_from_array(key.verifying_key().to_bytes());
        let approvals = Approvals::new(Kv::memory());
        let call = Arc::new(Call::default());
        Fixture {
            key,
            signer: Arc::new(OwnerSigner {
                approvals: approvals.clone(),
                wallet,
                app: App {
                    name: "Claude".to_string(),
                    host: "claude".to_string(),
                    kind: GrantKind::McpHost,
                },
                pages_url: "https://connect.test".to_string(),
                call: call.clone(),
            }),
            gate: OwnerApproval { call, wallet },
            approvals,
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

    fn announce(fixture: &Fixture, intent: &AuthIntent) -> pay_core::keystore::Result<()> {
        fixture
            .gate
            .gate(None)
            .expect("a hosted wallet always gates")
            .authenticate(intent)
    }

    /// Stand in for the owner's browser: wait for the approval to appear,
    /// then read and sign its transaction (or deny it).
    async fn owner_decides(fixture: &Fixture, approve: bool) {
        let wallet = fixture.signer.wallet.to_string();
        // The signer creates the approval a moment after the test starts
        // waiting; two seconds is far beyond that.
        for _ in 0..200 {
            if let Some(approval) = fixture.approvals.pending(&wallet).await.unwrap().first() {
                if !approve {
                    fixture.approvals.deny(&approval.id, &wallet).await.unwrap();
                    return;
                }
                let wire = fixture
                    .approvals
                    .transaction_to_sign(&approval.id, &wallet)
                    .await
                    .unwrap();
                let prepared: VersionedTransaction = bincode::deserialize(&wire).unwrap();
                let signature =
                    Signature::from(fixture.key.sign(&prepared.message.serialize()).to_bytes());
                fixture
                    .approvals
                    .sign(&approval.id, &wallet, signature)
                    .await
                    .unwrap();
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("the signer never asked for approval");
    }

    #[tokio::test]
    async fn a_payment_is_signed_by_its_owner_and_by_nobody_else() {
        let fixture = fixture();
        announce(&fixture, &payment_intent()).unwrap();
        let mut tx = payment(&fixture.signer.wallet);
        let built = tx.message.clone();
        let (signed, ()) = tokio::join!(
            fixture.signer.sign_transaction(&mut tx),
            owner_decides(&fixture, true)
        );
        let SignTransactionResult::Partial((_, signature)) = signed.expect("the owner approved")
        else {
            panic!("the sponsor has not signed yet, so the transaction is partial");
        };
        assert!(signature.verify(fixture.signer.wallet.as_ref(), &tx.message.serialize()));
        assert_eq!(
            tx.message, built,
            "the owner signs the payment as built, its blockhash included"
        );
    }

    #[tokio::test]
    async fn a_client_without_url_elicitation_gets_the_link_before_the_owner_decides() {
        let fixture = fixture();
        let early = fixture
            .gate
            .early_answer()
            .expect("hosted calls can answer early");
        assert_eq!(early.payer, fixture.signer.wallet.to_string());
        assert_eq!(fixture.gate.payer().as_deref(), Some(early.payer.as_str()));
        // No peer: the client cannot be sent a URL elicitation.
        announce(&fixture, &payment_intent()).unwrap();
        let mut tx = payment(&fixture.signer.wallet);
        let link_then_decide = async {
            let pending = early
                .pending
                .await
                .expect("the link is announced while waiting");
            // The approval exists and is still undecided when the link goes out.
            let listed = fixture
                .approvals
                .pending(&fixture.signer.wallet.to_string())
                .await
                .expect("store");
            assert!(listed.iter().any(|a| a.id == pending.id), "{listed:?}");
            owner_decides(&fixture, true).await;
            pending
        };
        let (signed, pending) =
            tokio::join!(fixture.signer.sign_transaction(&mut tx), link_then_decide);
        assert!(signed.is_ok(), "the owner approved after seeing the link");
        let url = format!("https://connect.test/a/{}", pending.id);
        assert!(
            pending
                .message
                .contains(&format!("[Approve the payment]({url})")),
            "{}",
            pending.message
        );
        assert!(
            pending.message.contains("50 seconds"),
            "{}",
            pending.message
        );
    }

    #[tokio::test]
    async fn the_link_is_announced_at_most_once_and_only_when_asked() {
        let fixture = fixture();
        // Without early_answer the signer has nobody to tell and still works.
        announce(&fixture, &payment_intent()).unwrap();
        let mut tx = payment(&fixture.signer.wallet);
        let (signed, ()) = tokio::join!(
            fixture.signer.sign_transaction(&mut tx),
            owner_decides(&fixture, true)
        );
        assert!(signed.is_ok());

        let early = fixture.gate.early_answer().expect("asked");
        let pending = PendingApproval {
            id: "first".to_string(),
            message: "m".to_string(),
        };
        fixture.signer.call.announce_pending(pending.clone());
        fixture.signer.call.announce_pending(PendingApproval {
            id: "second".to_string(),
            message: "m".to_string(),
        });
        assert_eq!(early.pending.await.expect("sent"), pending);
    }

    #[tokio::test]
    async fn a_denied_payment_is_not_signed() {
        let fixture = fixture();
        announce(&fixture, &payment_intent()).unwrap();
        let mut tx = payment(&fixture.signer.wallet);
        let untouched = tx.clone();
        let (signed, ()) = tokio::join!(
            fixture.signer.sign_transaction(&mut tx),
            owner_decides(&fixture, false)
        );
        assert!(signed.is_err());
        assert_eq!(tx, untouched);
        assert_eq!(
            fixture.gate.failure_note().as_deref(),
            Some("The payment was declined by the wallet's owner.")
        );
    }

    #[tokio::test]
    async fn nothing_is_asked_without_an_announced_single_payment() {
        let fixture = fixture();
        let wallet = fixture.signer.wallet.to_string();
        let mut tx = payment(&fixture.signer.wallet);

        // No gate ran: the signer was not reached through pay's payment path.
        assert!(fixture.signer.sign_transaction(&mut tx).await.is_err());

        // Everything that is not one payment is refused at the gate.
        for (kind, intent) in [
            (
                "sign-in",
                AuthIntent::SignIn("sign in to api.example.com".to_string()),
            ),
            (
                "session",
                AuthIntent::OpenSession("open a session".to_string()),
            ),
            (
                "account use",
                AuthIntent::UseAccount("use the account".to_string()),
            ),
            (
                "subscription",
                AuthIntent::authorize_subscription(
                    &PaymentAmount::Usd(UsdAmount::from_minor_units(50_000)),
                    "plan",
                    "api.example.com",
                ),
            ),
        ] {
            assert!(announce(&fixture, &intent).is_err(), "{kind}");
            assert!(fixture.signer.sign_transaction(&mut tx).await.is_err());
        }
        assert!(fixture.approvals.pending(&wallet).await.unwrap().is_empty());
        assert!(fixture.signer.sign_message(b"sign in").await.is_err());

        // An announcement covers one signature, not two.
        announce(&fixture, &payment_intent()).unwrap();
        let (first, ()) = tokio::join!(
            fixture.signer.sign_transaction(&mut tx),
            owner_decides(&fixture, true)
        );
        first.unwrap();
        let mut again = payment(&fixture.signer.wallet);
        assert!(fixture.signer.sign_transaction(&mut again).await.is_err());
    }

    #[tokio::test]
    async fn a_transaction_that_is_not_a_plain_payment_is_never_shown_to_the_owner() {
        let fixture = fixture();
        let wallet = fixture.signer.wallet;
        announce(&fixture, &payment_intent()).unwrap();
        // The wallet pays the fee: refused before any approval exists.
        let payee = Pubkey::new_from_array([202; 32]);
        let mut tx = unsigned(&wallet, &[transfer(&wallet, &payee, 1, &TOKEN_PROGRAM)]);
        assert!(fixture.signer.sign_transaction(&mut tx).await.is_err());
        let note = fixture
            .gate
            .failure_note()
            .expect("the refusal is explained");
        assert!(note.contains("cannot be approved"), "{note}");
        assert!(note.contains("network fee"), "{note}");
        assert!(fixture.gate.failure_note().is_none(), "a note is read once");
        assert!(
            fixture
                .approvals
                .pending(&wallet.to_string())
                .await
                .unwrap()
                .is_empty()
        );
    }
}
