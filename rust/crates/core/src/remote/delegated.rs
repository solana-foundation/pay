//! A signer supplied by the process that embeds pay, for one call.
//!
//! pay-connect hosts wallets it holds no key for: a payment from one is
//! signed by its owner, in their browser, with a passkey. Nothing pay-connect
//! could store as a credential produces that signature. So for each tool
//! call it [`register`]s a signer of its own under a random handle, hands
//! the handle out as the account's only credential, and this provider turns
//! the handle back into the signer.
//!
//! The provider is resolvable by id but is not listed among the backends a
//! user can pick (see [`super::provider`]): an account on it cannot be
//! created from the command line, only handed to pay by its host process.

use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use pay_kit::solana_keychain::{
    SignTransactionResult, SignerError, SolanaSigner, TransactionSigner,
};
use rand::RngCore;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;

use crate::backend::{Approval, Custody, SigningBackend};
use crate::remote::{CredentialField, Credentials, RemoteProvider, RemoteWallet};
use crate::{Error, Result};

/// The credential a delegated account carries: the handle of its signer.
pub const HANDLE_FIELD: &str = "signer_handle";
/// Most signers registered at once. One exists per signing operation in
/// flight, each waiting on a person for minutes at most, so thousands at a
/// time would already be an incident. The cap keeps a leak from growing
/// the table without bound.
const SIGNERS_MAX: usize = 4_096;
/// Bytes of randomness in a handle: unguessable, though a handle never
/// leaves the process.
const HANDLE_BYTES: usize = 32;

static SIGNERS: Mutex<Option<HashMap<String, Arc<dyn TransactionSigner>>>> = Mutex::new(None);

fn signers() -> MutexGuard<'static, Option<HashMap<String, Arc<dyn TransactionSigner>>>> {
    // A panic while the table was locked leaves it consistent: every
    // operation on it is a single insert, remove or lookup.
    SIGNERS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A registered signer. Dropping it unregisters the signer, so a handle
/// cannot outlive the call it was made for.
pub struct Registration {
    handle: String,
}

impl Registration {
    /// The credentials of the account this signer signs for.
    pub fn credentials(&self) -> Credentials {
        let mut credentials = Credentials::new();
        credentials.insert(HANDLE_FIELD.to_string(), self.handle.clone());
        credentials
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        if let Some(table) = signers().as_mut() {
            table.remove(&self.handle);
        }
    }
}

/// Make `signer` reachable through [`Delegated`] until the returned
/// registration is dropped.
pub fn register(signer: Arc<dyn TransactionSigner>) -> Result<Registration> {
    let mut bytes = [0_u8; HANDLE_BYTES];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let handle = bs58::encode(bytes).into_string();
    let mut guard = signers();
    let table = guard.get_or_insert_with(HashMap::new);
    if table.len() >= SIGNERS_MAX {
        return Err(Error::Config(
            "Too many payments are waiting for approval. Try again shortly.".to_string(),
        ));
    }
    let previous = table.insert(handle.clone(), signer);
    assert!(previous.is_none(), "a 256-bit random handle never repeats");
    Ok(Registration { handle })
}

/// The backend of accounts whose signer is supplied by the host process.
pub struct Delegated;

static FIELDS: &[CredentialField] = &[CredentialField {
    key: HANDLE_FIELD,
    label: "signer handle",
    secret: true,
}];

impl SigningBackend for Delegated {
    fn id(&self) -> &'static str {
        "delegated"
    }
    fn display_name(&self) -> &'static str {
        "pay.sh wallet"
    }
    fn description(&self) -> &'static str {
        "each payment is approved and signed by the wallet's owner"
    }
    fn custody(&self) -> Custody {
        Custody::Remote
    }
    fn is_exportable(&self) -> bool {
        false
    }
    /// A delegated signer signs transactions it can show its owner. A raw
    /// message says nothing about what it authorizes, so none is signed.
    fn signs_raw_messages(&self) -> bool {
        false
    }
    fn approval(&self) -> Approval {
        Approval::ProviderPolicy
    }
    fn is_available(&self) -> bool {
        true
    }
    /// Version 0 at most: the host inspects every instruction before it
    /// asks for a signature, and reads the version-0 layout.
    fn max_tx_version(&self) -> Option<pay_kit::core::tx::TxVersion> {
        Some(pay_kit::core::tx::TxVersion::V0)
    }
}

impl RemoteProvider for Delegated {
    fn credential_fields(&self) -> &'static [CredentialField] {
        FIELDS
    }
    fn credentials_hint(&self) -> &'static str {
        "This wallet is managed by pay.sh; it cannot be added by hand."
    }
    fn discover(&self, _credentials: &Credentials) -> Result<Vec<RemoteWallet>> {
        Err(Error::Config(
            "A pay.sh wallet cannot be added from the command line.".to_string(),
        ))
    }
    fn no_wallets_hint(&self) -> &'static str {
        "Connect through pay.sh instead."
    }
    /// The signer registered under the credentials' handle. `wallet_id` is
    /// the wallet's address, and the signer must sign for exactly it.
    fn connect(
        &self,
        credentials: &Credentials,
        wallet_id: &str,
    ) -> Result<Box<dyn TransactionSigner>> {
        let handle = credentials
            .get(HANDLE_FIELD)
            .ok_or_else(|| Error::Config("This wallet has no signer for this call.".to_string()))?;
        let signer = signers()
            .as_ref()
            .and_then(|table| table.get(handle).cloned())
            .ok_or_else(|| {
                Error::Config("This wallet's signer is no longer available.".to_string())
            })?;
        let expected = Pubkey::from_str(wallet_id)
            .map_err(|error| Error::Config(format!("Invalid wallet address: {error}")))?;
        if signer.pubkey() != expected {
            return Err(Error::Config(
                "The signer supplied for this wallet signs for another address.".to_string(),
            ));
        }
        Ok(Box::new(Shared(signer)))
    }
}

/// A registered signer, shared with the table it was looked up in.
struct Shared(Arc<dyn TransactionSigner>);

#[async_trait]
impl SolanaSigner for Shared {
    fn pubkey(&self) -> Pubkey {
        self.0.pubkey()
    }

    async fn sign_message(&self, message: &[u8]) -> std::result::Result<Signature, SignerError> {
        self.0.sign_message(message).await
    }

    async fn is_available(&self) -> bool {
        self.0.is_available().await
    }
}

#[async_trait]
impl TransactionSigner for Shared {
    async fn sign_transaction(
        &self,
        tx: &mut VersionedTransaction,
    ) -> std::result::Result<SignTransactionResult, SignerError> {
        self.0.sign_transaction(tx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(Pubkey);

    #[async_trait]
    impl SolanaSigner for Fixed {
        fn pubkey(&self) -> Pubkey {
            self.0
        }
        async fn sign_message(&self, _: &[u8]) -> std::result::Result<Signature, SignerError> {
            Err(SignerError::SigningFailed(
                "not signed in tests".to_string(),
            ))
        }
        async fn is_available(&self) -> bool {
            true
        }
    }

    #[async_trait]
    impl TransactionSigner for Fixed {
        async fn sign_transaction(
            &self,
            _: &mut VersionedTransaction,
        ) -> std::result::Result<SignTransactionResult, SignerError> {
            Err(SignerError::SigningFailed(
                "not signed in tests".to_string(),
            ))
        }
    }

    #[test]
    fn a_handle_resolves_to_its_signer_until_the_registration_is_dropped() {
        let address = Pubkey::new_unique();
        let registration = register(Arc::new(Fixed(address))).unwrap();
        let credentials = registration.credentials();
        let signer = Delegated
            .connect(&credentials, &address.to_string())
            .expect("a registered signer connects");
        assert_eq!(signer.pubkey(), address);

        drop(registration);
        assert!(
            Delegated
                .connect(&credentials, &address.to_string())
                .is_err(),
            "the handle dies with its registration"
        );
    }

    #[test]
    fn a_signer_for_another_address_is_refused() {
        let registration = register(Arc::new(Fixed(Pubkey::new_unique()))).unwrap();
        let other = Pubkey::new_unique().to_string();
        assert!(
            Delegated
                .connect(&registration.credentials(), &other)
                .is_err()
        );
        assert!(
            Delegated
                .connect(&registration.credentials(), "not an address")
                .is_err()
        );
    }

    #[test]
    fn an_unknown_or_missing_handle_is_refused() {
        let address = Pubkey::new_unique().to_string();
        let mut forged = Credentials::new();
        forged.insert(HANDLE_FIELD.to_string(), "guess".to_string());
        assert!(Delegated.connect(&forged, &address).is_err());
        assert!(Delegated.connect(&Credentials::new(), &address).is_err());
    }

    #[test]
    fn it_can_be_looked_up_but_is_not_offered_to_users() {
        assert!(crate::remote::provider("delegated").is_some());
        assert!(!crate::remote::provider_ids().contains(&"delegated"));
        assert!(Delegated.discover(&Credentials::new()).is_err());
        assert!(!Delegated.signs_raw_messages());
    }
}
