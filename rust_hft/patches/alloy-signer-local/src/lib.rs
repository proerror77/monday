#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/alloy-rs/core/main/assets/alloy.jpg",
    html_favicon_url = "https://raw.githubusercontent.com/alloy-rs/core/main/assets/favicon.ico"
)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

use alloy_primitives::{Address, ChainId, Signature, B256};
use alloy_signer::{Result, Signer, SignerSync};
use async_trait::async_trait;
use k256::ecdsa::{self, signature::hazmat::PrehashSigner, RecoveryId};
use std::fmt;

mod error;
pub use error::LocalSignerError;

#[cfg(feature = "mnemonic")]
mod mnemonic;
#[cfg(feature = "mnemonic")]
pub use mnemonic::{MnemonicBuilder, MnemonicBuilderError, MnemonicSignerIter};

mod private_key;

#[cfg(feature = "secp256k1")]
mod secp256k1;

#[cfg(feature = "yubihsm")]
mod yubi;

#[cfg(feature = "yubihsm")]
pub use yubihsm;

#[cfg(feature = "mnemonic")]
pub use coins_bip39;

#[cfg(feature = "secp256k1")]
pub use self::secp256k1::Secp256k1Credential;

/// A signer instantiated with a locally stored private key.
pub type PrivateKeySigner = LocalSigner<k256::ecdsa::SigningKey>;

/// A signer instantiated with a locally stored private key, using the `secp256k1` crate.
#[cfg(feature = "secp256k1")]
pub type Secp256k1Signer = LocalSigner<Secp256k1Credential>;
/// A signer instantiated with a YubiHSM.
#[cfg(feature = "yubihsm")]
pub type YubiSigner = LocalSigner<yubihsm::ecdsa::Signer<k256::Secp256k1>>;

/// An Ethereum private-public key pair which can be used for signing messages.
///
/// # Examples
///
/// ## Signing and Verifying a message
///
/// The signer can be used to produce ECDSA [`Signature`] objects, which can be
/// then verified. Note that this uses
/// [`eip191_hash_message`](alloy_primitives::eip191_hash_message) under the hood which will
/// prefix the message being hashed with the `Ethereum Signed Message` domain separator.
///
/// ```
/// use alloy_signer::{Signer, SignerSync};
/// use alloy_signer_local::PrivateKeySigner;
///
/// let signer = PrivateKeySigner::random();
///
/// // Optionally, the signer's chain id can be set, in order to use EIP-155
/// // replay protection with different chains
/// let signer = signer.with_chain_id(Some(1337));
///
/// // The signer can be used to sign messages
/// let message = b"hello";
/// let signature = signer.sign_message_sync(message)?;
/// assert_eq!(signature.recover_address_from_msg(&message[..]).unwrap(), signer.address());
///
/// // LocalSigner is cloneable:
/// let signer_clone = signer.clone();
/// let signature2 = signer_clone.sign_message_sync(message)?;
/// assert_eq!(signature, signature2);
/// # Ok::<_, Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone)]
pub struct LocalSigner<C> {
    /// The signer's credential.
    pub(crate) credential: C,
    /// The signer's address.
    pub(crate) address: Address,
    /// The signer's chain ID (for EIP-155).
    pub(crate) chain_id: Option<ChainId>,
}

#[cfg_attr(target_family = "wasm", async_trait(?Send))]
#[cfg_attr(not(target_family = "wasm"), async_trait)]
impl<C: PrehashSigner<(ecdsa::Signature, RecoveryId)> + Send + Sync> Signer for LocalSigner<C> {
    #[inline]
    async fn sign_hash(&self, hash: &B256) -> Result<Signature> {
        self.sign_hash_sync(hash)
    }

    #[inline]
    fn address(&self) -> Address {
        self.address
    }

    #[inline]
    fn chain_id(&self) -> Option<ChainId> {
        self.chain_id
    }

    #[inline]
    fn set_chain_id(&mut self, chain_id: Option<ChainId>) {
        self.chain_id = chain_id;
    }
}

impl<C: PrehashSigner<(ecdsa::Signature, RecoveryId)>> SignerSync for LocalSigner<C> {
    #[inline]
    fn sign_hash_sync(&self, hash: &B256) -> Result<Signature> {
        let (sig, recid) = self.credential.sign_prehash(hash.as_ref())?;
        Ok(Signature::from_bytes_and_parity(&sig.to_bytes(), recid.is_y_odd()))
    }

    #[inline]
    fn chain_id_sync(&self) -> Option<ChainId> {
        self.chain_id
    }
}

impl<C: PrehashSigner<(ecdsa::Signature, RecoveryId)>> LocalSigner<C> {
    /// Construct a new credential with an external [`PrehashSigner`].
    #[inline]
    pub const fn new_with_credential(
        credential: C,
        address: Address,
        chain_id: Option<ChainId>,
    ) -> Self {
        Self { credential, address, chain_id }
    }

    /// Returns this signer's credential.
    #[inline]
    pub const fn credential(&self) -> &C {
        &self.credential
    }

    /// Consumes this signer and returns its credential.
    #[inline]
    pub fn into_credential(self) -> C {
        self.credential
    }

    /// Returns this signer's address.
    #[inline]
    pub const fn address(&self) -> Address {
        self.address
    }

    /// Returns this signer's chain ID.
    #[inline]
    pub const fn chain_id(&self) -> Option<ChainId> {
        self.chain_id
    }
}

// do not log the signer
impl<C: PrehashSigner<(ecdsa::Signature, RecoveryId)>> fmt::Debug for LocalSigner<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalSigner")
            .field("address", &self.address)
            .field("chain_id", &self.chain_id)
            .finish()
    }
}

#[cfg(test)]
pub(crate) mod test {
    use super::*;
    use alloy_primitives::b256;

    pub(crate) fn recover_address_from_prehash(sig: &Signature, prehash: &B256) -> Address {
        sig.recover_address_from_prehash(prehash).expect("recover address from prehash")
    }

    #[tokio::test]
    async fn signs_hash_sync_and_async_with_recovery() {
        let mut signer: PrivateKeySigner =
            "4c0883a69102937d6231471b5dbb6204fe5129617082792ae468d01a3f362318".parse().unwrap();
        signer.set_chain_id(Some(137));

        let hash = b256!("1c8aff950685c2ed4bc3174f3472287b56d9517b9c948127319a09a7a36deac8");
        let sig = signer.sign_hash_sync(&hash).unwrap();
        assert_eq!(recover_address_from_prehash(&sig, &hash), signer.address());

        let sig_async = signer.sign_hash(&hash).await.unwrap();
        assert_eq!(sig_async, sig);
    }

    // <https://github.com/alloy-rs/core/issues/705>
    #[test]
    fn test_parity() {
        let signer = PrivateKeySigner::random();
        let message = b"hello";
        let signature = signer.sign_message_sync(message).unwrap();
        let value = signature.as_bytes().to_vec();
        let recovered_signature: Signature = value.as_slice().try_into().unwrap();
        assert_eq!(signature, recovered_signature);
        assert_eq!(signature.recover_address_from_msg(message).unwrap(), signer.address());
    }
}
