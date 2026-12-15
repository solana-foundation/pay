//! Authenticated encryption for stored records.
//!
//! A sealed record is `version (1) ‖ key id (1) ‖ nonce (12) ‖ ciphertext ‖
//! tag (16)`, AES-256-GCM with the record's storage key name as associated
//! data: a record copied under another key fails to open.
//!
//! Keys are derived with HKDF-SHA256 from `PAY_CONNECT_SECRET`. A rotation
//! sets the new secret and moves the old one to `PAY_CONNECT_SECRET_PREVIOUS`:
//! records are written with the current key and read with either. Records
//! are not rewritten by being used, and some live for more than a year, so
//! every start with a previous secret reseals the whole store
//! ([`super::Kv::reseal`]). A process still on the old secret keeps
//! sealing with it, so the previous secret can be dropped only after a pass
//! that started once every process was on the new one: in practice, the
//! pass of the first restart after the rotation has fully rolled out.

use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::hkdf;
use ring::rand::{SecureRandom, SystemRandom};

const FORMAT_VERSION: u8 = 1;
const HEADER_LEN: usize = 2 + NONCE_LEN;
/// HKDF info for the storage key; another purpose derives another key.
const STORAGE_INFO: &[u8] = b"pay-connect storage v1";
/// HKDF info for the browser cookie MAC key.
const COOKIE_INFO: &[u8] = b"pay-connect cookies v1";
/// Fixed HKDF salt: the secret is already uniformly random.
const SALT: &[u8] = b"pay-connect";
/// Shortest secret accepted: 256 bits.
pub const MIN_SECRET_BYTES: usize = 32;

/// Seals and opens records with the current key, and opens with the
/// previous one during a rotation.
pub struct Sealer {
    current: (u8, LessSafeKey),
    previous: Option<(u8, LessSafeKey)>,
    random: SystemRandom,
}

impl Sealer {
    /// Keys from the current secret and, during a rotation, the previous
    /// one. Each must be at least [`MIN_SECRET_BYTES`] long.
    pub fn from_secrets(current: &[u8], previous: Option<&[u8]>) -> Result<Self, String> {
        let current = (key_id(current), derive(current)?);
        let previous = match previous {
            Some(secret) => {
                // A key's id follows its secret, so a record sealed while a
                // secret was current still opens once it is the previous one.
                let id = key_id(secret);
                if id == current.0 {
                    return Err(
                        "PAY_CONNECT_SECRET_PREVIOUS must be a different secret whose \
                         fingerprint differs from PAY_CONNECT_SECRET's; generate another"
                            .to_string(),
                    );
                }
                Some((id, derive(secret)?))
            }
            None => None,
        };
        Ok(Self {
            current,
            previous,
            random: SystemRandom::new(),
        })
    }

    /// A sealer with a random key, for process-local state.
    pub fn random() -> Self {
        let mut secret = [0_u8; MIN_SECRET_BYTES];
        SystemRandom::new()
            .fill(&mut secret)
            .expect("the operating system's random source works");
        Self::from_secrets(&secret, None).expect("a random 32-byte secret is valid")
    }

    pub fn seal(&self, associated: &[u8], plain: &[u8]) -> Vec<u8> {
        let (id, key) = &self.current;
        let mut nonce = [0_u8; NONCE_LEN];
        self.random
            .fill(&mut nonce)
            .expect("the operating system's random source works");
        let mut body = plain.to_vec();
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(associated),
            &mut body,
        )
        .expect("AES-GCM seals any record under 64 GiB");
        let mut sealed = Vec::with_capacity(HEADER_LEN + body.len());
        sealed.push(FORMAT_VERSION);
        sealed.push(*id);
        sealed.extend_from_slice(&nonce);
        sealed.extend_from_slice(&body);
        debug_assert_eq!(
            sealed.len(),
            HEADER_LEN + plain.len() + AES_256_GCM.tag_len()
        );
        sealed
    }

    /// Whether a previous secret is configured.
    pub fn has_previous(&self) -> bool {
        self.previous.is_some()
    }

    /// The plaintext, or `None` when the record does not authenticate.
    pub fn open(&self, associated: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
        self.open_by(associated, sealed).map(|(_, plain)| plain)
    }

    /// The plaintext and which secret sealed it, or `None` when the record
    /// does not authenticate.
    pub fn open_by(&self, associated: &[u8], sealed: &[u8]) -> Option<(SealedBy, Vec<u8>)> {
        if sealed.len() < HEADER_LEN + AES_256_GCM.tag_len() || sealed[0] != FORMAT_VERSION {
            return None;
        }
        let (by, key) = match sealed[1] {
            id if id == self.current.0 => (SealedBy::Current, &self.current.1),
            id if self.previous.as_ref().is_some_and(|(p, _)| *p == id) => {
                (SealedBy::Previous, &self.previous.as_ref()?.1)
            }
            _ => return None,
        };
        let nonce = Nonce::try_assume_unique_for_key(&sealed[2..HEADER_LEN]).ok()?;
        let mut body = sealed[HEADER_LEN..].to_vec();
        let plain = key
            .open_in_place(nonce, Aad::from(associated), &mut body)
            .ok()?;
        Some((by, plain.to_vec()))
    }
}

/// Which configured secret sealed a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SealedBy {
    Current,
    Previous,
}

/// MAC keys for browser cookies: cookies are signed with the current key
/// and accepted under either during a rotation, as records are.
#[derive(Clone)]
pub struct CookieKeys {
    current: [u8; 32],
    previous: Option<[u8; 32]>,
}

impl CookieKeys {
    pub fn from_secrets(current: &[u8], previous: Option<&[u8]>) -> Result<Self, String> {
        Ok(Self {
            current: expand(current, COOKIE_INFO)?,
            previous: previous
                .map(|secret| expand(secret, COOKIE_INFO))
                .transpose()?,
        })
    }

    /// Keys for process-local state: cookies die with the process.
    pub fn random() -> Self {
        let mut current = [0_u8; 32];
        SystemRandom::new()
            .fill(&mut current)
            .expect("the operating system's random source works");
        Self {
            current,
            previous: None,
        }
    }

    /// The key new cookies are signed with.
    pub fn signing(&self) -> &[u8; 32] {
        &self.current
    }

    /// Every key a cookie may have been signed with, current first.
    pub fn verifying(&self) -> impl Iterator<Item = &[u8; 32]> {
        std::iter::once(&self.current).chain(self.previous.as_ref())
    }
}

/// One byte naming which secret sealed a record: the first byte of the
/// secret's SHA-256. It identifies, it does not authenticate.
fn key_id(secret: &[u8]) -> u8 {
    use sha2::{Digest, Sha256};
    Sha256::digest(secret)[0]
}

/// 32 bytes for `info`, from a secret of at least [`MIN_SECRET_BYTES`].
fn expand(secret: &[u8], info: &[u8]) -> Result<[u8; 32], String> {
    if secret.len() < MIN_SECRET_BYTES {
        return Err(format!(
            "PAY_CONNECT_SECRET must be at least {MIN_SECRET_BYTES} bytes"
        ));
    }
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, SALT).extract(secret);
    let mut key = [0_u8; 32];
    prk.expand(&[info], &AES_256_GCM)
        .and_then(|okm| okm.fill(&mut key))
        .map_err(|_| "HKDF could not derive a key".to_string())?;
    Ok(key)
}

fn derive(secret: &[u8]) -> Result<LessSafeKey, String> {
    let key = expand(secret, STORAGE_INFO)?;
    let unbound = UnboundKey::new(&AES_256_GCM, &key).map_err(|_| "invalid AES key".to_string())?;
    Ok(LessSafeKey::new(unbound))
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &[u8] = b"an old secret of at least thirty-two bytes!!";
    const NEW: &[u8] = b"a new secret, also thirty-two bytes or longer";

    #[test]
    fn a_record_opens_only_under_its_own_key_name() {
        let sealer = Sealer::from_secrets(NEW, None).unwrap();
        let sealed = sealer.seal(b"oauth:token:aa", b"record");
        assert_eq!(sealer.open(b"oauth:token:aa", &sealed).unwrap(), b"record");
        assert!(sealer.open(b"oauth:token:bb", &sealed).is_none());
    }

    #[test]
    fn any_tampered_byte_is_refused() {
        let sealer = Sealer::from_secrets(NEW, None).unwrap();
        let sealed = sealer.seal(b"k", b"record");
        for index in 0..sealed.len() {
            let mut tampered = sealed.clone();
            tampered[index] ^= 0x01;
            assert!(sealer.open(b"k", &tampered).is_none(), "byte {index}");
        }
        assert!(sealer.open(b"k", &sealed[..sealed.len() - 1]).is_none());
        assert!(sealer.open(b"k", &[]).is_none());
    }

    #[test]
    fn a_rotation_reads_old_records_and_writes_new_ones() {
        let before = Sealer::from_secrets(OLD, None).unwrap();
        let old_record = before.seal(b"k", b"old");
        let rotated = Sealer::from_secrets(NEW, Some(OLD)).unwrap();
        assert_eq!(rotated.open(b"k", &old_record).unwrap(), b"old");
        let new_record = rotated.seal(b"k", b"new");
        assert!(before.open(b"k", &new_record).is_none());
        let after = Sealer::from_secrets(NEW, None).unwrap();
        assert_eq!(after.open(b"k", &new_record).unwrap(), b"new");
        assert!(
            after.open(b"k", &old_record).is_none(),
            "the dropped secret opens nothing"
        );
    }

    #[test]
    fn weak_or_duplicate_secrets_are_refused() {
        assert!(Sealer::from_secrets(b"too short", None).is_err());
        assert!(Sealer::from_secrets(NEW, Some(b"too short")).is_err());
        assert!(Sealer::from_secrets(NEW, Some(NEW)).is_err());
    }

    #[test]
    fn cookie_and_storage_keys_differ_and_rotate() {
        let keys = CookieKeys::from_secrets(NEW, Some(OLD)).unwrap();
        let old = CookieKeys::from_secrets(OLD, None).unwrap();
        assert_ne!(keys.signing(), old.signing());
        assert!(keys.verifying().any(|key| key == old.signing()));
        assert!(CookieKeys::from_secrets(b"short", None).is_err());
    }

    #[test]
    fn two_seals_of_one_record_differ() {
        let sealer = Sealer::random();
        assert_ne!(sealer.seal(b"k", b"same"), sealer.seal(b"k", b"same"));
    }
}
