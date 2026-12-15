//! Encrypting values with the application's key.
//!
//! The [`Encrypter`] encrypts with AES-256-GCM, so every payload is also
//! authenticated: a payload that was changed, or encrypted with another key,
//! fails to decrypt instead of producing garbage. It encrypts with
//! [`AppConfig::key`] and decrypts with that key or any of
//! [`AppConfig::previous_keys`], so a new key can replace an old one without
//! losing what the old one encrypted.
//!
//! The application registers an [`Encrypter`] when `APP_KEY` is set. Inject
//! it as `&Encrypter`, or use the ambient [`encrypt_string`],
//! [`decrypt_string`], [`encrypt`], and [`decrypt`]:
//!
//! ```rust,no_run
//! use kavi::Error;
//!
//! async fn remember(card_last_four: &str) -> Result<String, Error> {
//!     Ok(kavi::crypt::encrypt_string(card_last_four).await?)
//! }
//! ```
//!
//! A payload is URL-safe base64 without padding, holding the 12-byte nonce,
//! the ciphertext, and the 16-byte tag, so it fits in cookies, headers, and
//! URLs as it is. Generate a key with [`Encrypter::generate_key`].

use aes_gcm::{
    Aes256Gcm, KeyInit,
    aead::{Aead, Nonce, Payload},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use serde::{Serialize, de::DeserializeOwned};

use crate::{
    Error,
    config::{AppConfig, AppKey},
};

/// The bytes of an AES-256-GCM nonce.
const NONCE_LENGTH: usize = 12;

/// The bytes of an AES-256-GCM tag.
const TAG_LENGTH: usize = 16;

/// Encrypts and decrypts values with the application's keys.
///
/// It encrypts with its current key and decrypts with the current key or any
/// previous one. Cloning it is cheap enough for occasional use; inject the
/// registered one instead of building another.
#[derive(Clone)]
pub struct Encrypter {
    /// The current cipher first, then each previous one.
    ciphers: Vec<Aes256Gcm>,
}

impl Encrypter {
    /// Creates an encrypter for one key.
    #[inline]
    pub fn new(key: &AppKey) -> Self {
        Self::with_previous(key, [])
    }

    /// Creates an encrypter that encrypts with `key` and also decrypts with `previous`.
    pub fn with_previous<'k>(key: &'k AppKey, previous: impl IntoIterator<Item = &'k AppKey>) -> Self {
        let ciphers = std::iter::once(key)
            .chain(previous)
            .map(|key| Aes256Gcm::new(&(*key.expose()).into()))
            .collect();
        Self { ciphers }
    }

    /// Creates the encrypter for [`AppConfig::key`] and [`AppConfig::previous_keys`].
    ///
    /// # Errors
    /// Returns [`KeyError::Missing`] when `APP_KEY` isn't set.
    pub fn from_config(app: &AppConfig) -> Result<Self, KeyError> {
        let key = app.key.as_ref().ok_or(KeyError::Missing)?;
        Ok(Self::with_previous(key, &app.previous_keys))
    }

    /// Generates a random key, written as `APP_KEY` expects it.
    ///
    /// # Errors
    /// Returns [`RandomError`] when the operating system can't provide random bytes.
    pub fn generate_key() -> Result<String, RandomError> {
        let mut bytes = [0; AppKey::LENGTH];
        fill(&mut bytes)?;
        Ok(format!("base64:{}", STANDARD.encode(bytes)))
    }

    /// Encrypts a string.
    ///
    /// # Errors
    /// Returns [`EncryptError::Random`] when the operating system can't
    /// provide random bytes for the nonce.
    pub fn encrypt_string(&self, value: &str) -> Result<String, EncryptError> {
        self.seal(b"", value.as_bytes())
    }

    /// Decrypts a string encrypted with [`Self::encrypt_string`].
    ///
    /// # Errors
    /// Returns [`DecryptError`] when the payload isn't an encrypted payload,
    /// was changed, was encrypted with a key this encrypter doesn't hold, or
    /// isn't UTF-8 text.
    pub fn decrypt_string(&self, payload: &str) -> Result<String, DecryptError> {
        String::from_utf8(self.open(b"", payload)?).map_err(|_| DecryptError::Failed)
    }

    /// Encrypts a value as JSON.
    ///
    /// # Errors
    /// Returns [`EncryptError::Serialize`] when the value can't be serialized,
    /// and [`EncryptError::Random`] when the operating system can't provide
    /// random bytes.
    pub fn encrypt<T: Serialize>(&self, value: &T) -> Result<String, EncryptError> {
        self.seal(b"", &serde_json::to_vec(value)?)
    }

    /// Decrypts a value encrypted with [`Self::encrypt`].
    ///
    /// # Errors
    /// Returns [`DecryptError`] for the reasons [`Self::decrypt_string`] does,
    /// and when the value isn't a `T`.
    pub fn decrypt<T: DeserializeOwned>(&self, payload: &str) -> Result<T, DecryptError> {
        serde_json::from_slice(&self.open(b"", payload)?).map_err(|_| DecryptError::Failed)
    }

    /// Encrypts bytes bound to `purpose`, so the payload decrypts only for the same purpose.
    pub(crate) fn seal(&self, purpose: &[u8], plaintext: &[u8]) -> Result<String, EncryptError> {
        let mut nonce = [0; NONCE_LENGTH];
        fill(&mut nonce).map_err(EncryptError::Random)?;
        let sealed = self.ciphers[0]
            .encrypt(
                &Nonce::<Aes256Gcm>::from(nonce),
                Payload {
                    msg: plaintext,
                    aad: purpose,
                },
            )
            .map_err(|_| EncryptError::TooLong)?;
        let mut payload = Vec::with_capacity(NONCE_LENGTH + sealed.len());
        payload.extend_from_slice(&nonce);
        payload.extend_from_slice(&sealed);
        Ok(URL_SAFE_NO_PAD.encode(payload))
    }

    /// Decrypts a payload sealed for `purpose`, with the current key or a previous one.
    pub(crate) fn open(&self, purpose: &[u8], payload: &str) -> Result<Vec<u8>, DecryptError> {
        let payload = URL_SAFE_NO_PAD
            .decode(payload.trim())
            .map_err(|_| DecryptError::InvalidPayload)?;
        if payload.len() < NONCE_LENGTH + TAG_LENGTH {
            return Err(DecryptError::InvalidPayload);
        }
        let (nonce, sealed) = payload.split_at(NONCE_LENGTH);
        let nonce = Nonce::<Aes256Gcm>::try_from(nonce).map_err(|_| DecryptError::InvalidPayload)?;
        self.ciphers
            .iter()
            .find_map(|cipher| {
                cipher
                    .decrypt(
                        &nonce,
                        Payload {
                            msg: sealed,
                            aad: purpose,
                        },
                    )
                    .ok()
            })
            .ok_or(DecryptError::Failed)
    }
}

impl std::fmt::Debug for Encrypter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Encrypter")
            .field("keys", &self.ciphers.len())
            .finish_non_exhaustive()
    }
}

/// Encrypts a string with the application's encrypter.
///
/// # Errors
/// Returns an error outside every unit of work, a [`KeyError::Missing`] when
/// `APP_KEY` isn't set, or the [`EncryptError`].
pub async fn encrypt_string(value: &str) -> Result<String, Error> {
    Ok(current().await?.encrypt_string(value)?)
}

/// Decrypts a string encrypted with [`encrypt_string`].
///
/// # Errors
/// Returns an error outside every unit of work, a [`KeyError::Missing`] when
/// `APP_KEY` isn't set, or the [`DecryptError`].
pub async fn decrypt_string(payload: &str) -> Result<String, Error> {
    Ok(current().await?.decrypt_string(payload)?)
}

/// Encrypts a value as JSON with the application's encrypter.
///
/// # Errors
/// Returns an error outside every unit of work, a [`KeyError::Missing`] when
/// `APP_KEY` isn't set, or the [`EncryptError`].
pub async fn encrypt<T: Serialize>(value: &T) -> Result<String, Error> {
    Ok(current().await?.encrypt(value)?)
}

/// Decrypts a value encrypted with [`encrypt`].
///
/// # Errors
/// Returns an error outside every unit of work, a [`KeyError::Missing`] when
/// `APP_KEY` isn't set, or the [`DecryptError`].
pub async fn decrypt<T: DeserializeOwned>(payload: &str) -> Result<T, Error> {
    Ok(current().await?.decrypt(payload)?)
}

/// Returns the application's encrypter through the current unit of work.
async fn current() -> Result<crate::services::ServiceRef<Encrypter>, Error> {
    let context = crate::context::current()?;
    if !context.app().services.contains::<Encrypter>() {
        return Err(Error::internal(KeyError::Missing));
    }
    crate::service::<Encrypter>().await
}

/// Fills `bytes` from the operating system's secure random source.
///
/// # Errors
/// Returns [`RandomError`] when the operating system can't provide random bytes.
pub(crate) fn fill(bytes: &mut [u8]) -> Result<(), RandomError> {
    getrandom::fill(bytes).map_err(RandomError)
}

/// Returns `length` random ASCII letters and digits, for identifiers and tokens.
///
/// # Errors
/// Returns [`RandomError`] when the operating system can't provide random bytes.
#[cfg(feature = "session")]
pub(crate) fn random_alphanumeric(length: usize) -> Result<String, RandomError> {
    const ALPHABET: &[u8; 62] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    // 248 is the largest multiple of 62 a byte holds, so accepted bytes are uniform.
    const ACCEPTED: u8 = 248;
    let mut text = String::with_capacity(length);
    let mut bytes = [0; 64];
    while text.len() < length {
        fill(&mut bytes)?;
        for byte in bytes.into_iter().filter(|byte| *byte < ACCEPTED) {
            if text.len() == length {
                break;
            }
            text.push(char::from(ALPHABET[usize::from(byte % 62)]));
        }
    }
    Ok(text)
}

/// The application has no encryption key.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum KeyError {
    /// `APP_KEY` isn't set.
    #[error("`APP_KEY` isn't set; set it to a key from `Encrypter::generate_key()`")]
    Missing,
}

/// The operating system couldn't provide random bytes.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error("the operating system couldn't provide random bytes: {0}")]
pub struct RandomError(getrandom::Error);

/// A value couldn't be encrypted.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum EncryptError {
    /// The value couldn't be serialized as JSON.
    #[error("the value can't be serialized for encryption")]
    Serialize(#[from] serde_json::Error),
    /// The operating system couldn't provide random bytes for the nonce.
    #[error(transparent)]
    Random(RandomError),
    /// The value is longer than AES-256-GCM can encrypt at once.
    #[error("the value is too long to encrypt")]
    TooLong,
}

/// A payload couldn't be decrypted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DecryptError {
    /// The payload isn't an encrypted payload.
    #[error("the payload isn't an encrypted payload")]
    InvalidPayload,
    /// The payload was changed, was encrypted with another key, or doesn't
    /// hold the expected text or type.
    #[error("the payload can't be decrypted")]
    Failed,
}
