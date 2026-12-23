//! A wallet hosted by pay-connect, signed for by its owner.
//!
//! pay-connect holds no key for the wallet. When this CLI needs a payment
//! signed, pay-connect stores it and answers with a page on connect.pay.sh
//! where the wallet's owner approves it with a passkey. The CLI prints the
//! link and polls until the owner has signed, then checks the signature
//! itself before using it.

use std::str::FromStr;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use pay_kit::solana_keychain::transaction_util::TransactionUtil;
use pay_kit::solana_keychain::{
    SignTransactionResult, SignerError, SolanaSigner, TransactionSigner,
};
use serde::{Deserialize, Serialize};
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;

use crate::backend::{Approval, Custody, SigningBackend};
use crate::remote::{CredentialField, Credentials, RemoteProvider, RemoteWallet};
use crate::{Error, Result};

pub const API_TOKEN_FIELD: &str = "api_token";
const URL_ENV: &str = "PAY_CONNECT_URL";
const DEFAULT_URL: &str = "https://mcp.pay.sh";

pub struct PayConnect;

static FIELDS: &[CredentialField] = &[CredentialField {
    key: API_TOKEN_FIELD,
    label: "pay-connect API token",
    secret: true,
}];

impl SigningBackend for PayConnect {
    fn id(&self) -> &'static str {
        "payconnect"
    }
    fn display_name(&self) -> &'static str {
        "pay.sh Cloud wallet"
    }
    fn description(&self) -> &'static str {
        "each payment is approved with your passkey on connect.pay.sh"
    }
    fn custody(&self) -> Custody {
        Custody::Remote
    }
    fn is_exportable(&self) -> bool {
        false
    }
    /// The owner approves transactions they can read. A raw message says
    /// nothing about what it authorizes, so pay-connect signs none.
    fn signs_raw_messages(&self) -> bool {
        false
    }
    fn approval(&self) -> Approval {
        Approval::ProviderPolicy
    }
    fn is_available(&self) -> bool {
        true
    }
    /// Version 0 at most: pay-connect and the approval page read every
    /// instruction before the owner signs, in the version-0 layout.
    fn max_tx_version(&self) -> Option<pay_kit::core::tx::TxVersion> {
        Some(pay_kit::core::tx::TxVersion::V0)
    }
}

fn base_url() -> String {
    std::env::var(URL_ENV)
        .ok()
        .map(|value| value.trim().trim_end_matches('/').to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_URL.to_string())
}

fn token(credentials: &Credentials) -> Result<&str> {
    credentials
        .get(API_TOKEN_FIELD)
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| Error::Config("Missing the pay-connect API token.".to_string()))
}

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .use_rustls_tls()
        .https_only(!base_url().starts_with("http://"))
        .timeout(std::time::Duration::from_secs(30))
        .connect_timeout(std::time::Duration::from_secs(5))
        .build()
        .map_err(|error| Error::Config(format!("Failed to build pay-connect client: {error}")))
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| Error::Config(format!("Failed to create runtime: {error}")))
}

impl RemoteProvider for PayConnect {
    fn credential_fields(&self) -> &'static [CredentialField] {
        FIELDS
    }
    fn credentials_hint(&self) -> &'static str {
        "Run `pay setup` and choose Cloud wallet."
    }
    fn discover(&self, credentials: &Credentials) -> Result<Vec<RemoteWallet>> {
        let token = token(credentials)?.to_string();
        let wallets: Vec<WalletResponse> = runtime()?.block_on(async {
            json_request::<(), _>(client()?, reqwest::Method::GET, "/v1/wallets", &token, None)
                .await
        })?;
        Ok(wallets
            .into_iter()
            .map(|wallet| RemoteWallet {
                id: wallet.id,
                address: wallet.address,
            })
            .collect())
    }
    fn no_wallets_hint(&self) -> &'static str {
        "Run `pay setup` again to restore your cloud wallet."
    }
    fn connect(
        &self,
        credentials: &Credentials,
        wallet_id: &str,
    ) -> Result<Box<dyn TransactionSigner>> {
        let wallets = self.discover(credentials)?;
        let wallet = wallets
            .into_iter()
            .find(|wallet| wallet.id == wallet_id)
            .ok_or_else(|| {
                Error::Config(format!(
                    "pay-connect token cannot access wallet `{wallet_id}`."
                ))
            })?;
        let pubkey = Pubkey::from_str(&wallet.address).map_err(|error| {
            Error::Config(format!("pay-connect returned an invalid address: {error}"))
        })?;
        Ok(Box::new(PayConnectSigner {
            client: client()?,
            token: token(credentials)?.to_string(),
            wallet_id: wallet_id.to_string(),
            pubkey,
        }))
    }
}

struct PayConnectSigner {
    client: reqwest::Client,
    token: String,
    wallet_id: String,
    pubkey: Pubkey,
}

#[derive(Deserialize)]
struct WalletResponse {
    id: String,
    address: String,
}

#[derive(Serialize)]
struct SignTransactionRequest {
    transaction_b64: String,
}

/// Where the owner approves a payment this CLI asked for.
#[derive(Deserialize)]
struct ApprovalRequested {
    approval_id: String,
    approval_url: String,
    /// Unix seconds.
    expires_at: u64,
}

/// Where that approval stands.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case", tag = "status")]
enum ApprovalState {
    Pending,
    Signed {
        transaction_b64: String,
        signature: String,
        complete: bool,
    },
    Denied,
    Expired,
}

/// How often the CLI asks whether the owner has decided. A person takes
/// seconds at least; once a second is prompt without being a burden.
const APPROVAL_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
/// Polls made at most: an approval lives 50 seconds at pay-connect (as
/// long as its blockhash can still land), and this allows a minute more
/// for clock skew before giving up.
const APPROVAL_POLLS_MAX: u32 = 110;

#[async_trait]
impl SolanaSigner for PayConnectSigner {
    fn pubkey(&self) -> Pubkey {
        self.pubkey
    }

    /// Never signed: see [`PayConnect::signs_raw_messages`].
    async fn sign_message(&self, _message: &[u8]) -> std::result::Result<Signature, SignerError> {
        Err(SignerError::SigningFailed(
            "A pay.sh wallet signs payments only, each approved by its owner.".to_string(),
        ))
    }

    async fn is_available(&self) -> bool {
        json_request::<(), Vec<WalletResponse>>(
            self.client.clone(),
            reqwest::Method::GET,
            "/v1/wallets",
            &self.token,
            None,
        )
        .await
        .is_ok()
    }
}

#[async_trait]
impl TransactionSigner for PayConnectSigner {
    async fn sign_transaction(
        &self,
        tx: &mut VersionedTransaction,
    ) -> std::result::Result<SignTransactionResult, SignerError> {
        let request = SignTransactionRequest {
            transaction_b64: TransactionUtil::serialize_transaction(tx)?,
        };
        let requested: ApprovalRequested = json_request(
            self.client.clone(),
            reqwest::Method::POST,
            &format!("/v1/wallets/{}/sign-transaction", self.wallet_id),
            &self.token,
            Some(&request),
        )
        .await
        .map_err(to_signer_error)?;
        eprintln!(
            "Approve this payment with your passkey:\n  {}",
            requested.approval_url
        );
        let (transaction_b64, signature, complete) = self.owner_decision(&requested).await?;
        let signed = owner_signed(tx, &self.pubkey, &transaction_b64, &signature)?;
        *tx = signed;
        let result = (transaction_b64, signature);
        Ok(if complete {
            SignTransactionResult::Complete(result)
        } else {
            SignTransactionResult::Partial(result)
        })
    }
}

impl PayConnectSigner {
    /// Poll until the owner has signed. A denial, an expiry, or no decision
    /// within the approval's lifetime is an error.
    async fn owner_decision(
        &self,
        requested: &ApprovalRequested,
    ) -> std::result::Result<(String, Signature, bool), SignerError> {
        let path = format!(
            "/v1/wallets/{}/approvals/{}",
            self.wallet_id, requested.approval_id
        );
        for _ in 0..APPROVAL_POLLS_MAX {
            let state: ApprovalState = json_request::<(), _>(
                self.client.clone(),
                reqwest::Method::GET,
                &path,
                &self.token,
                None,
            )
            .await
            .map_err(to_signer_error)?;
            match state {
                ApprovalState::Signed {
                    transaction_b64,
                    signature,
                    complete,
                } => {
                    let signature = Signature::from_str(&signature)
                        .map_err(|error| SignerError::SerializationError(error.to_string()))?;
                    return Ok((transaction_b64, signature, complete));
                }
                ApprovalState::Denied => {
                    return Err(SignerError::SigningFailed(
                        "The payment was declined on connect.pay.sh.".to_string(),
                    ));
                }
                ApprovalState::Expired => break,
                ApprovalState::Pending => {
                    if unix_now() > requested.expires_at.saturating_add(60) {
                        break;
                    }
                    tokio::time::sleep(APPROVAL_POLL_INTERVAL).await;
                }
            }
        }
        Err(SignerError::SigningFailed(format!(
            "The payment was not approved in time at {}. Run the command again.",
            requested.approval_url
        )))
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// The transaction pay-connect returned, after checking that the owner
/// signed *this* payment: its message must be `original`'s, byte for byte
/// (a payee may refuse any blockhash but the one it challenged with), and
/// the signature must verify over it under the wallet's key. pay-connect
/// could otherwise hand back a signature over a different payment.
fn owner_signed(
    original: &VersionedTransaction,
    wallet: &Pubkey,
    transaction_b64: &str,
    signature: &Signature,
) -> std::result::Result<VersionedTransaction, SignerError> {
    let bytes = STANDARD
        .decode(transaction_b64)
        .map_err(|error| SignerError::SerializationError(error.to_string()))?;
    let signed: VersionedTransaction = bincode::deserialize(&bytes)
        .map_err(|error| SignerError::SerializationError(error.to_string()))?;
    let message = signed.message.serialize();
    if original.message.serialize() != message {
        return Err(SignerError::SigningFailed(
            "pay-connect returned a different transaction than the one sent".to_string(),
        ));
    }
    if !signature.verify(&wallet.to_bytes(), &message) {
        return Err(SignerError::SigningFailed(
            "pay-connect returned a signature that is not the wallet's".to_string(),
        ));
    }
    let index = signed
        .message
        .static_account_keys()
        .iter()
        .position(|key| key == wallet)
        .ok_or_else(|| {
            SignerError::SigningFailed("the wallet is not in the transaction".to_string())
        })?;
    if signed.signatures.get(index) != Some(signature) {
        return Err(SignerError::SigningFailed(
            "pay-connect did not place the wallet's signature in the transaction".to_string(),
        ));
    }
    Ok(signed)
}

async fn json_request<B: Serialize + ?Sized, R: for<'de> Deserialize<'de>>(
    client: reqwest::Client,
    method: reqwest::Method,
    path: &str,
    token: &str,
    body: Option<&B>,
) -> Result<R> {
    let mut request = client
        .request(method, format!("{}{path}", base_url()))
        .bearer_auth(token);
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request
        .send()
        .await
        .map_err(|error| Error::Config(format!("Could not reach pay-connect: {error}")))?;
    let status = response.status();
    if !status.is_success() {
        let detail = response.text().await.unwrap_or_default();
        return Err(Error::Config(format!(
            "pay-connect rejected the request ({status}): {detail}"
        )));
    }
    response
        .json()
        .await
        .map_err(|error| Error::Config(format!("Invalid pay-connect response: {error}")))
}

fn to_signer_error(error: Error) -> SignerError {
    SignerError::remote_api(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use solana_hash::Hash;
    use solana_message::{Message, VersionedMessage};
    use solana_system_interface::instruction as system_instruction;

    struct Owner {
        key: SigningKey,
        wallet: Pubkey,
    }

    fn owner(seed: u8) -> Owner {
        let key = SigningKey::from_bytes(&[seed; 32]);
        let wallet = Pubkey::new_from_array(key.verifying_key().to_bytes());
        Owner { key, wallet }
    }

    /// An unsigned payment of `lamports` from the wallet, fee paid by a sponsor.
    fn payment(wallet: &Pubkey, lamports: u64) -> VersionedTransaction {
        let sponsor = Pubkey::new_from_array([201; 32]);
        let payee = Pubkey::new_from_array([202; 32]);
        let message = Message::new(
            &[system_instruction::transfer(wallet, &payee, lamports)],
            Some(&sponsor),
        );
        let signatures =
            vec![Signature::default(); usize::from(message.header.num_required_signatures)];
        VersionedTransaction {
            signatures,
            message: VersionedMessage::Legacy(message),
        }
    }

    /// What pay-connect returns once the owner signed `transaction`.
    fn approved(owner: &Owner, transaction: &VersionedTransaction) -> (String, Signature) {
        let mut signed = transaction.clone();
        let signature = Signature::from(owner.key.sign(&signed.message.serialize()).to_bytes());
        let index = signed
            .message
            .static_account_keys()
            .iter()
            .position(|key| *key == owner.wallet)
            .unwrap();
        signed.signatures[index] = signature;
        (
            STANDARD.encode(bincode::serialize(&signed).unwrap()),
            signature,
        )
    }

    #[test]
    fn the_owners_signature_of_the_payment_as_sent_is_accepted() {
        let owner = owner(1);
        let original = payment(&owner.wallet, 1_000);
        let (transaction_b64, signature) = approved(&owner, &original);
        let signed = owner_signed(&original, &owner.wallet, &transaction_b64, &signature).unwrap();
        assert_eq!(signed.message, original.message);
    }

    /// pay-connect must not be able to swap in another payment, another
    /// signer, or a signature that is not in the transaction.
    #[test]
    fn anything_but_the_owners_signature_of_this_payment_is_refused() {
        let owner = owner(1);
        let original = payment(&owner.wallet, 1_000);

        // A different payment, validly signed by the owner.
        let (other_b64, other_signature) = approved(&owner, &payment(&owner.wallet, 9_000));
        assert!(owner_signed(&original, &owner.wallet, &other_b64, &other_signature).is_err());

        // This payment over another blockhash, validly signed by the owner:
        // not what was sent, and not what its payee challenged for.
        let mut moved = original.clone();
        moved
            .message
            .set_recent_blockhash(Hash::new_from_array([7; 32]));
        let (moved_b64, moved_signature) = approved(&owner, &moved);
        assert!(owner_signed(&original, &owner.wallet, &moved_b64, &moved_signature).is_err());

        // This payment, signed by another key.
        let intruder = super::tests::owner(2);
        let (transaction_b64, signature) = approved(&owner, &original);
        let forged = {
            let signed: VersionedTransaction =
                bincode::deserialize(&STANDARD.decode(&transaction_b64).unwrap()).unwrap();
            Signature::from(intruder.key.sign(&signed.message.serialize()).to_bytes())
        };
        assert!(owner_signed(&original, &owner.wallet, &transaction_b64, &forged).is_err());

        // The right signature reported, but not placed in the transaction.
        let unplaced = {
            let mut signed: VersionedTransaction =
                bincode::deserialize(&STANDARD.decode(&transaction_b64).unwrap()).unwrap();
            signed
                .signatures
                .iter_mut()
                .for_each(|s| *s = Signature::default());
            STANDARD.encode(bincode::serialize(&signed).unwrap())
        };
        assert!(owner_signed(&original, &owner.wallet, &unplaced, &signature).is_err());

        // Not a transaction at all.
        assert!(owner_signed(&original, &owner.wallet, "AAAA", &signature).is_err());
        assert!(owner_signed(&original, &owner.wallet, "not base64", &signature).is_err());

        owner_signed(&original, &owner.wallet, &transaction_b64, &signature).unwrap();
    }
}
