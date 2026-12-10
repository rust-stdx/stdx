//! A small, secure TPM 2.0 SDK for Linux.
//!
//! This crate exposes the TPM 2.0 operations that are useful to applications:
//! random numbers, PCR reads and extensions, sealing and unsealing, signing,
//! and remote attestation quotes. It talks to `/dev/tpmrm0` by default and
//! never shells out to `tpm2-tools`.
//!
//! # Overview
//!
//! ## What is TPM 2.0?
//!
//! A Trusted Platform Module (TPM) 2.0 is the current version of the TPM
//! standard: a small security device, implemented as a discrete chip,
//! firmware, or emulator, that stores keys and secrets and performs
//! cryptographic operations for the rest of the system. It also records
//! platform state in Platform Configuration Registers (PCRs) and provides
//! non-volatile storage and remote-attestation primitives.
//!
//! A TPM is stateful and sharply resource constrained. It has a limited number
//! of transient object slots and authorization sessions, persistent handles,
//! and NV indices, and its hierarchies have separate authorization values.
//! Applications therefore have to decide which keys are transient, which are
//! stored as blobs, and which (if any) become global persistent objects.
//!
//! A TPM protects keys and secrets from software extraction, but it is not a
//! replacement for operating-system security. It does not protect against a
//! compromised OS or a determined physical attacker, and it cannot by itself
//! prove that the machine booted trustworthy software.
//!
//! ## What you can build with it
//!
//! - **Sealed secrets:** release a disk-encryption key or application secret
//!   only when PCRs match a known boot state, and optionally require an
//!   authorization value.
//! - **Hardware-backed identities:** create a TPM-resident ECDSA key and use it
//!   for signing without exporting the private key.
//! - **Key agreement:** derive a shared secret with ECDH, so the TPM's private
//!   key never leaves the device.
//! - **Remote attestation:** quote PCR values with an attestation key, verify
//!   the quote, and read endorsement-key certificates.
//! - **Persistent application keys:** store keys as opaque [`KeyBlob`]s or,
//!   when a global handle is required, as explicit persistent objects.
//! - **Provisioning and monotonic state:** inspect dictionary-attack lockout
//!   status and read or increment existing NV counters.
//! - **Legacy RSA workflows:** decrypt RSAES-OAEP ciphertexts, while preferring
//!   ECDH for new designs.
//!
//! ## What this crate provides
//!
//! - Pure Rust with no C TSS dependency and no subprocess calls to
//!   `tpm2-tools`.
//! - Linux transports for `/dev/tpmrm0` (the default), `/dev/tpm0`, and a TCP
//!   simulator such as `swtpm`.
//! - Salted HMAC sessions and TPM parameter encryption for secret-bearing
//!   commands.
//! - Owner- and endorsement-hierarchy authorization.
//! - ECDSA P-256, P-384, and P-521 signing; P-384 and P-521 ECDH; and
//!   RSA-2048/3072 OAEP-SHA256 decryption.
//! - PCR- and auth-protected sealing with optional dictionary-attack
//!   protection.
//! - Remote-attestation quotes, quote verification, and endorsement-key
//!   certificate retrieval.
//! - Opaque [`KeyBlob`]s plus opt-in persistent handles.
//! - Lockout reporting and read/increment access to existing NV counters.
//! - Typed errors and bounds-checked response parsing.
//!
//! ## Limitations
//!
//! - This crate supports Linux and TPM 2.0 only.
//! - The owner and endorsement hierarchy authorization values are configured
//!   with [`Tpm::with_owner_auth`] and [`Tpm::with_endorsement_auth`]. The first
//!   endorsement-hierarchy primary, which is used to salt later sessions, has
//!   no key to salt with, so a non-empty endorsement auth is sent in an
//!   unsalted HMAC exchange and an observer can guess it offline. Keep the
//!   endorsement auth empty or use a trusted transport when that matters. The
//!   lockout hierarchy auth is not used.
//! - Persistent objects are global TPM resources. This crate accepts only
//!   handles in `0x81000000..=0x81FFFFFF`, refuses to overwrite an occupied
//!   handle, and does not treat persistent keys as a backup.
//! - NV support is limited to reading and incrementing existing counters. The
//!   crate never defines, undefines, or writes arbitrary NV indices, and the
//!   counter index must already exist with `TPM_NT_COUNTER`.
//! - The crate never sends `TPM2_Startup` or `TPM2_Shutdown`. On Linux the
//!   kernel owns the TPM startup/shutdown lifecycle.
//! - Reopen the [`Tpm`] after a TPM reset. Transient handles and session state
//!   do not survive a reset.
//! - Sealed blobs and key blobs are bound to the TPM's storage seed and to the
//!   owner-hierarchy primary key. `TPM2_Clear`, a firmware update, or moving a
//!   blob to another TPM makes it unusable. Back up the plaintext or provide a
//!   migration path before clearing the TPM.
//! - Endorsement key certificates are returned as raw DER. The crate does not
//!   build or validate X.509 chains, and a certificate alone does not prove
//!   that the TPM holds the corresponding private key.
//! - The crate protects against passive bus snooping by using salted sessions
//!   and parameter encryption. It does not detect an active interposer that
//!   resets the TPM and replays a trusted boot; that requires null-seed
//!   certification or an additional PIN.
//! - Dictionary-attack protection is disabled for sealed objects by default so
//!   that repeated failed unseal attempts cannot lock the TPM. Enable
//!   [`SealOptions::da_protection`] when the authorization value has enough
//!   entropy.
//! - This crate has not been independently audited.
//!
//! # Using swtpm without a TPM
//!
//! `swtpm` is a software TPM 2.0 emulator. It is useful for development, CI,
//! and learning the API on a machine without a hardware TPM.
//!
//! Start a temporary emulator:
//!
//! ```sh
//! mkdir -p /tmp/stdx-swtpm
//! swtpm socket \
//!     --tpm2 \
//!     --tpmstate dir=/tmp/stdx-swtpm \
//!     --server type=tcp,port=2321 \
//!     --ctrl type=tcp,port=2322 \
//!     --flags not-need-init,startup-clear
//! ```
//!
//! Then connect to it:
//!
//! ```no_run
//! # #[cfg(all(target_os = "linux", feature = "std"))]
//! # fn main() -> Result<(), tpm::Error> {
//! let mut tpm = tpm::Tpm::open_tcp("127.0.0.1", 2321)?;
//! let mut random = [0u8; 32];
//! tpm.fill_random(&mut random)?;
//! # let _ = random;
//! # Ok(())
//! # }
//! # #[cfg(not(all(target_os = "linux", feature = "std")))]
//! # fn main() {}
//! ```
//!
//! The TCP transport is unauthenticated and unencrypted: use it only for a
//! simulator on a trusted local link. `swtpm_setup --tpm2 --create-ek-cert`
//! can provision EK certificates for testing [`Tpm::ek_certificate`].
//!
//! # Deriving a shared secret with a TPM ECDH key
//!
//! ECDH is the preferred way to establish a secret with a TPM. The TPM holds
//! one private key; the other side uses a normal software key:
//!
//! ```no_run
//! # #[cfg(all(target_os = "linux", feature = "std"))]
//! # fn main() -> Result<(), tpm::Error> {
//! use tpm::{KeyTemplate, PublicKey, Tpm};
//!
//! let mut tpm = Tpm::open()?;
//! let alice = tpm.create_key(KeyTemplate::EcdhP521)?;
//!
//! let bob = crypto::p521::SecretKey::generate().unwrap();
//! let bob_public = bob.public_key();
//!
//! // Bob computes Z from Alice's TPM public key.
//! let bob_secret = bob.ecdh(&alice.public_key().to_p521()?).unwrap();
//!
//! // The TPM computes the same Z from Alice's private key and Bob's public key.
//! let alice_secret = tpm.ecdh_zgen(&alice, &PublicKey::from_p521(&bob_public))?;
//! assert_eq!(&*alice_secret, &bob_secret);
//! # Ok(())
//! # }
//! # #[cfg(not(all(target_os = "linux", feature = "std")))]
//! # fn main() {}
//! ```
//!
//! The result is the raw x-coordinate of the shared point. Run it through a
//! KDF such as HKDF before using it as an encryption key. For P-384, use
//! [`KeyTemplate::EcdhP384`], `crypto::p384::SecretKey`, and
//! [`PublicKey::to_p384`]/[`PublicKey::from_p384`].
//!
//! # Signing and verifying with P-521
//!
//! ```no_run
//! # #[cfg(all(target_os = "linux", feature = "std"))]
//! # fn main() -> Result<(), tpm::Error> {
//! use tpm::{KeyTemplate, Tpm};
//!
//! let mut tpm = Tpm::open()?;
//! let key = tpm.create_key(KeyTemplate::EcdsaP521)?;
//! let digest = tpm::Hash::Sha512.hash(b"message");
//! let signature = tpm.sign(&key, tpm::Hash::Sha512, &digest)?;
//! signature.verify(key.public_key(), &digest)?;
//! # Ok(())
//! # }
//! # #[cfg(not(all(target_os = "linux", feature = "std")))]
//! # fn main() {}
//! ```
//!
//! Use [`PublicKey::to_p521`] to move the public key into `crypto` for
//! verification outside the TPM.
//!
//! # Encrypting data with an RSA public key
//!
//! ECDH is generally preferred: ECC keys are smaller and faster than RSA.
//! RSAES-OAEP is still supported for compatibility with existing RSA
//! provisioning workflows. A TPM can hold an RSA decryption key whose private
//! part never leaves the TPM; encrypt to its public key in software, then ask
//! the TPM to decrypt:
//!
//! ```no_run
//! # #[cfg(all(target_os = "linux", feature = "std"))]
//! # fn main() -> Result<(), tpm::Error> {
//! use tpm::{KeyTemplate, Tpm};
//!
//! let mut tpm = Tpm::open()?;
//! let key = tpm.create_key(KeyTemplate::Rsa2048)?;
//!
//! // RSAES-OAEP with SHA-256. The label is usually empty.
//! let ciphertext = key.public_key().encrypt_oaep(b"secret", b"")?;
//! let plaintext = tpm.rsa_decrypt(&key, &ciphertext)?;
//! assert_eq!(&*plaintext, b"secret");
//! # Ok(())
//! # }
//! # #[cfg(not(all(target_os = "linux", feature = "std")))]
//! # fn main() {}
//! ```
//!
//! The maximum plaintext length is `modulus_len - 66` bytes: 190 bytes for
//! RSA-2048 and 318 bytes for RSA-3072. The TPM decrypts with its private key;
//! the response is protected by TPM parameter encryption. This is a
//! TPM-resident decryption key, not the endorsement key. Encrypting a
//! credential to the EK and proving possession with `TPM2_ActivateCredential`
//! is a separate workflow that is not exposed yet.
//!
//! # Persistent keys and key blobs
//!
//! Prefer [`KeyBlob`]: it keeps no global TPM state and lets you store as many
//! keys as you want. The auth value is **not** part of the blob. Use
//! [`KeyBlob::public_key`] to inspect the public key without loading the blob.
//!
//! ```no_run
//! # #[cfg(all(target_os = "linux", feature = "std"))]
//! # fn main() -> Result<(), tpm::Error> {
//! use tpm::{Auth, KeyBlob, KeyTemplate, Tpm};
//!
//! let mut tpm = Tpm::open()?;
//! let blob = tpm.create_key_blob(KeyTemplate::EcdsaP521, Auth::new(b"key-pin")?)?;
//! let bytes = blob.to_bytes()?;
//!
//! let blob = KeyBlob::from_bytes(&bytes)?;
//! let key = tpm.load_key_blob(&blob, Auth::new(b"key-pin")?)?;
//! # let _ = key;
//! # Ok(())
//! # }
//! # #[cfg(not(all(target_os = "linux", feature = "std")))]
//! # fn main() {}
//! ```
//!
//! Persistent handles are a global TPM resource. They are caller-provided and
//! require the owner auth:
//!
//! ```no_run
//! # #[cfg(all(target_os = "linux", feature = "std"))]
//! # fn main() -> Result<(), tpm::Error> {
//! use tpm::{Auth, KeyTemplate, PersistentHandle, Tpm};
//!
//! let mut tpm = Tpm::open()?.with_owner_auth(Auth::new(b"owner-pin")?);
//! let key = tpm.create_key_with_auth(KeyTemplate::EcdsaP521, Auth::new(b"key-pin")?)?;
//! let handle = PersistentHandle::new(0x8100_0001)?;
//! tpm.persist(&key, handle)?;
//!
//! let key = tpm.load_persistent(handle, Auth::new(b"key-pin")?)?;
//! # let _ = key;
//! tpm.evict(handle)?;
//! # Ok(())
//! # }
//! # #[cfg(not(all(target_os = "linux", feature = "std")))]
//! # fn main() {}
//! ```
//!
//! Persistent objects survive reboots but are not a backup: `TPM2_Clear`,
//! firmware updates, or moving the TPM can destroy them.
//!
//! # Lockout status and NV counters
//!
//! ```no_run
//! # #[cfg(all(target_os = "linux", feature = "std"))]
//! # fn main() -> Result<(), tpm::Error> {
//! use tpm::{CounterIndex, Tpm};
//!
//! let mut tpm = Tpm::open()?;
//! let status = tpm.lockout_status()?;
//! # let _ = status;
//!
//! // The counter index must already exist and have TPM_NT_COUNTER.
//! let index = CounterIndex::new(0x0150_0016)?;
//! let value = tpm.nv_counter_read(index)?;
//! tpm.nv_counter_increment(index)?;
//! # let _ = value;
//! # Ok(())
//! # }
//! # #[cfg(not(all(target_os = "linux", feature = "std")))]
//! # fn main() {}
//! ```
//!
//! NV counters are owner-authorized by default. This crate does not define,
//! undefine, or write arbitrary NV indices.
//!
//! # Security
//!
//! - Secret-bearing commands use salted HMAC sessions and TPM parameter
//!   encryption. The session salt is established with ECDH against a volatile
//!   endorsement-hierarchy primary key, so a passive bus sniffer cannot derive
//!   the session key.
//! - Response parsing is bounds checked and rejects trailing bytes. Malformed
//!   TPM responses are reported as errors, never panics.
//! - Sealed objects are policy-only: a password alone cannot bypass the PCR
//!   policy.
//! - `TPM2_Clear`, `TPM2_HierarchyChangeAuth`, `TPM2_Shutdown`, and
//!   DA-lockout reset are not exposed. `TPM2_EvictControl` is only used by
//!   [`Tpm::persist`] and [`Tpm::evict`] with caller-provided handles.
//!
//! The TPM is not a silver bullet. It does not protect against a compromised
//! operating system, cold-boot attacks, or a determined physical attacker who
//! can reset the TPM and replay a trusted boot. See the individual type
//! documentation for the exact guarantees.
//!
//! # Example
//!
//! ```no_run
//! # #[cfg(all(target_os = "linux", feature = "std"))]
//! # fn main() -> Result<(), tpm::Error> {
//! use tpm::{Auth, Pcr, SealOptions, Tpm};
//!
//! let mut tpm = Tpm::open()?;
//! let sealed = tpm.seal(
//!     b"secret",
//!     SealOptions::new()
//!         .pcr(Pcr::sha256(0))
//!         .auth(Auth::new(b"passphrase")?),
//! )?;
//! let secret = tpm.unseal(&sealed, Auth::new(b"passphrase")?)?;
//! # let _ = secret;
//! # Ok(())
//! # }
//! # #[cfg(not(all(target_os = "linux", feature = "std")))]
//! # fn main() {}
//! ```
//!
//! # Warning
//!
//! This crate has not undergone a third-party security audit yet. Use it at
//! your own risk.

#![cfg(all(target_os = "linux", feature = "std"))]
#![allow(clippy::needless_return)]

use std::{fmt, io, time::Duration};

use crypto::Hasher;
use zeroize::Zeroizing;

mod attest;
mod commands;
mod key_blob;
mod protocol;
mod seal;
mod session;
mod transport;

pub use key_blob::{KeyBlob, KeyParent};
use protocol::TpmRc;
use transport::Transport;

/// Default timeout for a TPM command.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard cap for TPM responses, independent of what the device advertises.
const MAX_RESPONSE_SIZE: usize = 64 * 1024;

////////////////////////////////////////////////////////////////////////////////////////////////////
// Errors
////////////////////////////////////////////////////////////////////////////////////////////////////

/// Errors returned by this crate.
#[derive(Debug)]
pub enum Error {
    /// An operating-system I/O error.
    Io(io::Error),
    /// The TPM returned an error response.
    Tpm {
        /// Raw `TPM_RC` value.
        rc: u32,
        /// Command code that failed.
        command: u32,
    },
    /// The TPM is in dictionary-attack lockout.
    Lockout,
    /// Authentication failed.
    AuthFailed,
    /// A policy check failed (for example, PCR values changed).
    PolicyFailed,
    /// The TPM did not answer within the configured timeout.
    Timeout,
    /// No usable TPM device was found.
    DeviceNotFound,
    /// The requested operation is not supported by this TPM.
    Unsupported(&'static str),
    /// The caller supplied an invalid argument.
    InvalidArgument(&'static str),
    /// A malformed TPM response or structure was received.
    Protocol(&'static str),
    /// The TPM ran out of transient objects or sessions.
    ResourceExhausted,
    /// The requested persistent handle is already occupied.
    PersistentHandleInUse,
    /// A secure session could not be established.
    InsecureTransport,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::Tpm {
                rc,
                command,
            } => {
                write!(f, "TPM command 0x{command:08x} failed: {}", TpmRc(*rc))
            }
            Self::Lockout => write!(f, "the TPM is in dictionary-attack lockout"),
            Self::AuthFailed => write!(f, "TPM authentication failed"),
            Self::PolicyFailed => write!(f, "TPM policy check failed"),
            Self::Timeout => write!(f, "the TPM did not answer in time"),
            Self::DeviceNotFound => write!(f, "no TPM device found (expected /dev/tpmrm0)"),
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
            Self::InvalidArgument(what) => write!(f, "invalid argument: {what}"),
            Self::Protocol(what) => write!(f, "malformed TPM response: {what}"),
            Self::ResourceExhausted => write!(f, "the TPM is out of transient objects or sessions"),
            Self::PersistentHandleInUse => write!(f, "persistent handle is already in use"),
            Self::InsecureTransport => write!(f, "could not establish a secure TPM session"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Result type used by this crate.
pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn tpm_error(command: u32, rc: TpmRc) -> Error {
    if rc.is_lockout() {
        Error::Lockout
    } else if rc.is_auth_fail() {
        Error::AuthFailed
    } else if rc.is_policy_fail() {
        Error::PolicyFailed
    } else if rc.0 == 0x901 || rc.0 == 0x902 || rc.0 == 0x903 {
        Error::ResourceExhausted
    } else {
        Error::Tpm {
            rc: rc.0,
            command,
        }
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// Hashing
////////////////////////////////////////////////////////////////////////////////////////////////////

/// A hash algorithm supported by the TPM.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Hash {
    /// SHA-1. Supported for compatibility with old PCR banks; avoid it for new
    /// policies.
    Sha1,
    /// SHA-256.
    Sha256,
    /// SHA-384.
    Sha384,
    /// SHA-512.
    Sha512,
}

impl Hash {
    pub(crate) fn tpm_algorithm(self) -> u16 {
        match self {
            Self::Sha1 => protocol::TPM_ALG_SHA1,
            Self::Sha256 => protocol::TPM_ALG_SHA256,
            Self::Sha384 => protocol::TPM_ALG_SHA384,
            Self::Sha512 => protocol::TPM_ALG_SHA512,
        }
    }

    pub(crate) fn from_tpm_algorithm(algorithm: u16) -> Result<Self> {
        match algorithm {
            protocol::TPM_ALG_SHA1 => Ok(Self::Sha1),
            protocol::TPM_ALG_SHA256 => Ok(Self::Sha256),
            protocol::TPM_ALG_SHA384 => Ok(Self::Sha384),
            protocol::TPM_ALG_SHA512 => Ok(Self::Sha512),
            _ => Err(Error::Unsupported("hash algorithm")),
        }
    }

    /// Output size in bytes.
    pub const fn output_size(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }

    /// Hashes `data`.
    pub fn hash(self, data: &[u8]) -> Vec<u8> {
        match self {
            Self::Sha1 => crypto::sha1::Sha1::hash(data).as_ref().to_vec(),
            Self::Sha256 => crypto::sha2::Sha256::hash(data).as_ref().to_vec(),
            Self::Sha384 => crypto::sha2::Sha384::hash(data).as_ref().to_vec(),
            Self::Sha512 => crypto::sha2::Sha512::hash(data).as_ref().to_vec(),
        }
    }
}

pub(crate) fn hash(algorithm: u16, data: &[u8]) -> Result<Vec<u8>> {
    Ok(Hash::from_tpm_algorithm(algorithm)?.hash(data))
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// Authentication
////////////////////////////////////////////////////////////////////////////////////////////////////

/// A TPM authorization value.
///
/// The bytes are zeroized when the value is dropped. `Debug` never prints the
/// secret.
#[derive(Clone)]
pub struct Auth {
    value: Zeroizing<Vec<u8>>,
}

impl Auth {
    /// Creates an authorization value.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidArgument`] if the value is longer than 64 bytes.
    pub fn new(value: impl AsRef<[u8]>) -> Result<Self> {
        let value = value.as_ref();
        if value.len() > 64 {
            return Err(Error::InvalidArgument("authorization value is too long"));
        }
        Ok(Self {
            value: Zeroizing::new(value.to_vec()),
        })
    }

    /// An empty authorization value.
    pub fn empty() -> Self {
        Self {
            value: Zeroizing::new(Vec::new()),
        }
    }

    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.value
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.value.is_empty()
    }
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Auth").finish_non_exhaustive()
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// PCRs
////////////////////////////////////////////////////////////////////////////////////////////////////

/// A PCR bank and index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pcr {
    /// PCR bank.
    pub bank: Hash,
    /// PCR index.
    pub index: u8,
}

impl Pcr {
    /// A SHA-256 PCR.
    pub const fn sha256(index: u8) -> Self {
        Self {
            bank: Hash::Sha256,
            index,
        }
    }

    /// A SHA-384 PCR.
    pub const fn sha384(index: u8) -> Self {
        Self {
            bank: Hash::Sha384,
            index,
        }
    }

    /// A SHA-512 PCR.
    pub const fn sha512(index: u8) -> Self {
        Self {
            bank: Hash::Sha512,
            index,
        }
    }

    /// A SHA-1 PCR. Prefer SHA-256.
    pub const fn sha1(index: u8) -> Self {
        Self {
            bank: Hash::Sha1,
            index,
        }
    }
}

/// A PCR value read from the TPM.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PcrValue {
    /// The PCR.
    pub pcr: Pcr,
    /// The digest.
    pub digest: Vec<u8>,
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// Public keys and signatures
////////////////////////////////////////////////////////////////////////////////////////////////////

/// A TPM public key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PublicKey {
    /// An RSA key.
    Rsa {
        /// Modulus, big-endian, without leading zeroes.
        n: Vec<u8>,
        /// Public exponent, big-endian.
        e: Vec<u8>,
    },
    /// A NIST P-256 key.
    EccP256 {
        /// X coordinate.
        x: [u8; 32],
        /// Y coordinate.
        y: [u8; 32],
    },
    /// A NIST P-384 key.
    EccP384 {
        /// X coordinate.
        x: [u8; 48],
        /// Y coordinate.
        y: [u8; 48],
    },
    /// A NIST P-521 key.
    EccP521 {
        /// X coordinate.
        x: [u8; 66],
        /// Y coordinate.
        y: [u8; 66],
    },
    /// A keyed-hash or sealed object. This is not an asymmetric public key.
    KeyedHash,
}

impl PublicKey {
    pub(crate) fn from_protocol(public: &protocol::Public) -> Result<Self> {
        match (&public.parameters, &public.unique) {
            (
                protocol::PublicParameters::Rsa {
                    ..
                },
                protocol::PublicId::Rsa(n),
            ) => {
                let exponent = match &public.parameters {
                    protocol::PublicParameters::Rsa {
                        exponent, ..
                    } => *exponent,
                    _ => unreachable!(),
                };
                let e = if exponent == 0 {
                    vec![0x01, 0x00, 0x01]
                } else {
                    let bytes = exponent.to_be_bytes();
                    let first = bytes.iter().position(|&b| b != 0).unwrap_or(3);
                    bytes[first..].to_vec()
                };
                Ok(Self::Rsa {
                    n: n.clone(),
                    e,
                })
            }
            (
                protocol::PublicParameters::Ecc {
                    curve, ..
                },
                protocol::PublicId::Ecc {
                    x,
                    y,
                },
            ) => match *curve {
                protocol::TPM_ECC_NIST_P256 => {
                    let x: [u8; 32] = x
                        .as_slice()
                        .try_into()
                        .map_err(|_| Error::Protocol("invalid P-256 X coordinate"))?;
                    let y: [u8; 32] = y
                        .as_slice()
                        .try_into()
                        .map_err(|_| Error::Protocol("invalid P-256 Y coordinate"))?;
                    Ok(Self::EccP256 {
                        x,
                        y,
                    })
                }
                protocol::TPM_ECC_NIST_P384 => {
                    let x: [u8; 48] = x
                        .as_slice()
                        .try_into()
                        .map_err(|_| Error::Protocol("invalid P-384 X coordinate"))?;
                    let y: [u8; 48] = y
                        .as_slice()
                        .try_into()
                        .map_err(|_| Error::Protocol("invalid P-384 Y coordinate"))?;
                    Ok(Self::EccP384 {
                        x,
                        y,
                    })
                }
                protocol::TPM_ECC_NIST_P521 => {
                    let x: [u8; 66] = x
                        .as_slice()
                        .try_into()
                        .map_err(|_| Error::Protocol("invalid P-521 X coordinate"))?;
                    let y: [u8; 66] = y
                        .as_slice()
                        .try_into()
                        .map_err(|_| Error::Protocol("invalid P-521 Y coordinate"))?;
                    Ok(Self::EccP521 {
                        x,
                        y,
                    })
                }
                _ => Err(Error::Unsupported("ECC curve")),
            },
            (
                protocol::PublicParameters::KeyedHash {
                    ..
                },
                _,
            ) => Ok(Self::KeyedHash),
            _ => Err(Error::Unsupported("public key type")),
        }
    }

    /// Encrypts `message` to this public key with RSAES-OAEP and SHA-256.
    ///
    /// `label` is the OAEP label; pass an empty slice for the common case.
    /// The message length is limited to `modulus_len - 66` bytes. To decrypt
    /// with the TPM, use [`Tpm::rsa_decrypt`] for an empty label or
    /// [`Tpm::rsa_decrypt_with_label`] otherwise; TPM labels are
    /// NUL-terminated.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidArgument`] for a non-RSA key or a message that
    /// is too long, and [`Error::Unsupported`] if encryption fails.
    pub fn encrypt_oaep(&self, message: &[u8], label: &[u8]) -> Result<Vec<u8>> {
        match self {
            Self::Rsa {
                n,
                e,
            } => {
                let key = crypto::rsa::PublicKey::from_n_e(n, e)
                    .map_err(|_| Error::InvalidArgument("invalid RSA public key"))?;
                key.encrypt_oaep::<crypto::sha2::Sha256>(message, label)
                    .map_err(|_| Error::InvalidArgument("RSA OAEP encryption failed"))
            }
            _ => Err(Error::InvalidArgument("not an RSA public key")),
        }
    }

    /// Converts a P-384 key to a `crypto` public key.
    pub fn to_p384(&self) -> Result<crypto::p384::PublicKey> {
        match self {
            Self::EccP384 {
                x,
                y,
            } => {
                crypto::p384::PublicKey::from_x_y(x, y).map_err(|_| Error::InvalidArgument("invalid P-384 public key"))
            }
            _ => Err(Error::InvalidArgument("not a P-384 key")),
        }
    }

    /// Converts a P-521 key to a `crypto` public key.
    pub fn to_p521(&self) -> Result<crypto::p521::PublicKey> {
        match self {
            Self::EccP521 {
                x,
                y,
            } => {
                crypto::p521::PublicKey::from_x_y(x, y).map_err(|_| Error::InvalidArgument("invalid P-521 public key"))
            }
            _ => Err(Error::InvalidArgument("not a P-521 key")),
        }
    }

    /// Builds a TPM public key from a `crypto` P-384 public key.
    pub fn from_p384(key: &crypto::p384::PublicKey) -> Self {
        let (x, y) = key.x_y();
        Self::EccP384 {
            x,
            y,
        }
    }

    /// Builds a TPM public key from a `crypto` P-521 public key.
    pub fn from_p521(key: &crypto::p521::PublicKey) -> Self {
        let (x, y) = key.x_y();
        Self::EccP521 {
            x,
            y,
        }
    }
}

/// A TPM signature.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Signature {
    /// RSA PKCS#1 v1.5.
    Rsassa {
        /// Hash algorithm.
        hash: Hash,
        /// Signature bytes.
        signature: Vec<u8>,
    },
    /// RSA-PSS.
    Rsapss {
        /// Hash algorithm.
        hash: Hash,
        /// Signature bytes.
        signature: Vec<u8>,
    },
    /// ECDSA.
    Ecdsa {
        /// Hash algorithm.
        hash: Hash,
        /// `r` component, big-endian.
        r: Vec<u8>,
        /// `s` component, big-endian.
        s: Vec<u8>,
    },
}

impl Signature {
    pub(crate) fn from_protocol(signature: &protocol::Signature) -> Result<Self> {
        match signature {
            protocol::Signature::Rsassa {
                hash,
                signature,
            } => Ok(Self::Rsassa {
                hash: Hash::from_tpm_algorithm(*hash)?,
                signature: signature.clone(),
            }),
            protocol::Signature::Rsapss {
                hash,
                signature,
            } => Ok(Self::Rsapss {
                hash: Hash::from_tpm_algorithm(*hash)?,
                signature: signature.clone(),
            }),
            protocol::Signature::Ecdsa {
                hash,
                r,
                s,
            } => Ok(Self::Ecdsa {
                hash: Hash::from_tpm_algorithm(*hash)?,
                r: r.clone(),
                s: s.clone(),
            }),
            protocol::Signature::Hmac {
                ..
            } => Err(Error::Unsupported("HMAC signature")),
        }
    }

    /// Verifies this signature over `digest` with `public`.
    ///
    /// `digest` must be the raw digest that the TPM signed, not the message.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidArgument`] for a digest length that does not
    /// match the signature hash, and [`Error::AuthFailed`] when the signature
    /// is invalid.
    pub fn verify(&self, public: &PublicKey, digest: &[u8]) -> Result<()> {
        match (self, public) {
            (
                Self::Rsassa {
                    hash,
                    signature,
                },
                PublicKey::Rsa {
                    n,
                    e,
                },
            ) => {
                if digest.len() != hash.output_size() {
                    return Err(Error::InvalidArgument("digest length does not match hash"));
                }
                let key = crypto::rsa::PublicKey::from_n_e(n, e)
                    .map_err(|_| Error::InvalidArgument("invalid RSA public key"))?;
                let prefix = match hash {
                    Hash::Sha1 => return Err(Error::Unsupported("SHA-1 RSA signatures")),
                    Hash::Sha256 => crypto::rsa::DIGEST_INFO_SHA256_PREFIX,
                    Hash::Sha384 => crypto::rsa::DIGEST_INFO_SHA384_PREFIX,
                    Hash::Sha512 => crypto::rsa::DIGEST_INFO_SHA512_PREFIX,
                };
                key.verify_pkcs1_v1_5(signature, digest, prefix)
                    .map_err(|_| Error::AuthFailed)
            }
            (
                Self::Rsapss {
                    hash,
                    signature,
                },
                PublicKey::Rsa {
                    n,
                    e,
                },
            ) => {
                if digest.len() != hash.output_size() {
                    return Err(Error::InvalidArgument("digest length does not match hash"));
                }
                let key = crypto::rsa::PublicKey::from_n_e(n, e)
                    .map_err(|_| Error::InvalidArgument("invalid RSA public key"))?;
                match hash {
                    Hash::Sha1 => return Err(Error::Unsupported("SHA-1 RSA-PSS signatures")),
                    Hash::Sha256 => {
                        key.verify_pss_digest::<crypto::sha2::Sha256>(signature, digest, hash.output_size())
                    }
                    Hash::Sha384 => {
                        key.verify_pss_digest::<crypto::sha2::Sha384>(signature, digest, hash.output_size())
                    }
                    Hash::Sha512 => {
                        key.verify_pss_digest::<crypto::sha2::Sha512>(signature, digest, hash.output_size())
                    }
                }
                .map_err(|_| Error::AuthFailed)
            }
            (
                Self::Ecdsa {
                    hash,
                    r,
                    s,
                },
                PublicKey::EccP256 {
                    x,
                    y,
                },
            ) => {
                if *hash != Hash::Sha256 || digest.len() != 32 {
                    return Err(Error::InvalidArgument("ECDSA P-256 requires SHA-256"));
                }
                let key = crypto::p256::PublicKey::from_x_y(x, y)
                    .map_err(|_| Error::InvalidArgument("invalid P-256 public key"))?;
                let signature = ecdsa_signature(r, s)?;
                key.verify_digest(
                    digest.try_into().map_err(|_| Error::InvalidArgument("digest length"))?,
                    &signature,
                )
                .map_err(|_| Error::AuthFailed)
            }
            (
                Self::Ecdsa {
                    hash,
                    r,
                    s,
                },
                PublicKey::EccP384 {
                    x,
                    y,
                },
            ) => {
                if *hash != Hash::Sha384 || digest.len() != 48 {
                    return Err(Error::InvalidArgument("ECDSA P-384 requires SHA-384"));
                }
                let key = crypto::p384::PublicKey::from_x_y(x, y)
                    .map_err(|_| Error::InvalidArgument("invalid P-384 public key"))?;
                let signature = ecdsa_signature_p384(r, s)?;
                key.verify_digest(
                    digest.try_into().map_err(|_| Error::InvalidArgument("digest length"))?,
                    &signature,
                )
                .map_err(|_| Error::AuthFailed)
            }
            (
                Self::Ecdsa {
                    hash,
                    r,
                    s,
                },
                PublicKey::EccP521 {
                    x,
                    y,
                },
            ) => {
                if *hash != Hash::Sha512 || digest.len() != 64 {
                    return Err(Error::InvalidArgument("ECDSA P-521 requires SHA-512"));
                }
                let key = crypto::p521::PublicKey::from_x_y(x, y)
                    .map_err(|_| Error::InvalidArgument("invalid P-521 public key"))?;
                let signature = ecdsa_signature_p521(r, s)?;
                key.verify_digest(
                    digest.try_into().map_err(|_| Error::InvalidArgument("digest length"))?,
                    &signature,
                )
                .map_err(|_| Error::AuthFailed)
            }
            _ => Err(Error::InvalidArgument("signature does not match public key")),
        }
    }
}

fn ecdsa_signature(r: &[u8], s: &[u8]) -> Result<[u8; 64]> {
    // P-256 and P-384 share the same conversion helper for P-256; P-384 has a
    // separate path below. The caller checks the curve first.
    let mut signature = [0u8; 64];
    if r.len() > 32 || s.len() > 32 {
        return Err(Error::InvalidArgument("ECDSA component is too long"));
    }
    signature[32 - r.len()..32].copy_from_slice(r);
    signature[64 - s.len()..64].copy_from_slice(s);
    Ok(signature)
}

fn ecdsa_signature_p384(r: &[u8], s: &[u8]) -> Result<[u8; 96]> {
    let mut signature = [0u8; 96];
    if r.len() > 48 || s.len() > 48 {
        return Err(Error::InvalidArgument("ECDSA component is too long"));
    }
    signature[48 - r.len()..48].copy_from_slice(r);
    signature[96 - s.len()..96].copy_from_slice(s);
    Ok(signature)
}

fn ecdsa_signature_p521(r: &[u8], s: &[u8]) -> Result<[u8; 132]> {
    let mut signature = [0u8; 132];
    if r.len() > 66 || s.len() > 66 {
        return Err(Error::InvalidArgument("ECDSA component is too long"));
    }
    signature[66 - r.len()..66].copy_from_slice(r);
    signature[132 - s.len()..132].copy_from_slice(s);
    Ok(signature)
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// Keys
////////////////////////////////////////////////////////////////////////////////////////////////////

/// A key template.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyTemplate {
    /// An unrestricted ECDSA P-256 signing key.
    EcdsaP256,
    /// An unrestricted ECDSA P-384 signing key.
    EcdsaP384,
    /// An unrestricted ECDSA P-521 signing key.
    EcdsaP521,
    /// A P-384 ECDH key.
    EcdhP384,
    /// A P-521 ECDH key.
    EcdhP521,
    /// An RSA-2048 key that can decrypt OAEP-SHA256 ciphertexts.
    Rsa2048,
    /// An RSA-3072 key that can decrypt OAEP-SHA256 ciphertexts.
    Rsa3072,
}

impl KeyTemplate {
    /// An ECDSA P-256 signing key.
    pub const fn ecdsa_p256() -> Self {
        Self::EcdsaP256
    }

    /// An ECDSA P-384 signing key.
    pub const fn ecdsa_p384() -> Self {
        Self::EcdsaP384
    }

    /// An ECDSA P-521 signing key.
    pub const fn ecdsa_p521() -> Self {
        Self::EcdsaP521
    }

    /// A P-384 ECDH key.
    pub const fn ecdh_p384() -> Self {
        Self::EcdhP384
    }

    /// A P-521 ECDH key.
    pub const fn ecdh_p521() -> Self {
        Self::EcdhP521
    }

    /// An RSA-2048 decryption key.
    pub const fn rsa2048() -> Self {
        Self::Rsa2048
    }

    /// An RSA-3072 decryption key.
    pub const fn rsa3072() -> Self {
        Self::Rsa3072
    }
}

/// A loaded TPM key.
#[derive(Clone, Debug)]
pub struct Key {
    pub(crate) handle: u32,
    pub(crate) public_area: Vec<u8>,
    pub(crate) public: PublicKey,
    pub(crate) name: Vec<u8>,
    pub(crate) qualified_name: Vec<u8>,
    pub(crate) auth: Auth,
    pub(crate) persistent: bool,
}

impl Key {
    /// The public key.
    pub fn public_key(&self) -> &PublicKey {
        &self.public
    }

    /// The marshalled `TPMT_PUBLIC` of the key.
    pub fn public_area(&self) -> &[u8] {
        &self.public_area
    }

    /// The TPM Name of the key.
    pub fn name(&self) -> &[u8] {
        &self.name
    }

    /// The qualified name of the key.
    pub fn qualified_name(&self) -> &[u8] {
        &self.qualified_name
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// Attestation
////////////////////////////////////////////////////////////////////////////////////////////////////

/// A TPM quote.
#[derive(Clone, Debug)]
pub struct Quote {
    pub(crate) attest: protocol::Attest,
    pub(crate) signature: Signature,
    pub(crate) signature_bytes: Vec<u8>,
    pub(crate) ak_public: PublicKey,
    pub(crate) ak_qualified_name: Vec<u8>,
}

impl Quote {
    /// The raw `TPMS_ATTEST` bytes that the TPM signed.
    pub fn attestation(&self) -> &[u8] {
        &self.attest.raw
    }

    /// The signature over [`attestation`](Self::attestation).
    pub fn signature(&self) -> &Signature {
        &self.signature
    }

    /// The marshalled `TPMT_SIGNATURE` over [`attestation`](Self::attestation).
    pub fn signature_bytes(&self) -> &[u8] {
        &self.signature_bytes
    }

    /// The TPM firmware version reported in the quote.
    pub fn firmware_version(&self) -> u64 {
        self.attest.firmware_version
    }

    /// Verifies the quote.
    ///
    /// This checks the TPM signature and the attested state. It does **not**
    /// establish that the AK belongs to a genuine TPM: the caller must trust
    /// `ak_public`/`ak_qualified_name` through an EK certificate and credential
    /// activation, or through a previously provisioned AK.
    ///
    /// `selection` is the PCR selection that the verifier expects, `nonce` is
    /// the value that was supplied to the TPM, and `pcrs` are the PCR values
    /// that the verifier expects. The quote's selection must match `selection`
    /// exactly and its `pcrDigest` must match the digest of `pcrs`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::PolicyFailed`] when the quote is validly signed but
    /// does not attest the expected state, and [`Error::AuthFailed`] when the
    /// signature is invalid.
    pub fn verify(&self, selection: &[Pcr], nonce: &[u8], pcrs: &[PcrValue]) -> Result<()> {
        attest::verify_quote(self, selection, nonce, pcrs)
    }
}

/// An endorsement key certificate.
#[derive(Clone, Debug)]
pub struct EkCertificate {
    /// The NV index that contained the certificate.
    pub index: u32,
    /// DER-encoded X.509 certificate.
    pub der: Vec<u8>,
}

/// The endorsement key algorithm to read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EkAlgorithm {
    /// RSA 2048 EK certificate.
    Rsa2048,
    /// ECC NIST P-256 EK certificate.
    EccP256,
    /// ECC NIST P-384 EK certificate.
    EccP384,
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// Sealing
////////////////////////////////////////////////////////////////////////////////////////////////////

/// Options for [`Tpm::seal`].
#[derive(Clone, Debug)]
pub struct SealOptions {
    pub(crate) pcrs: Vec<Pcr>,
    pub(crate) auth: Auth,
    pub(crate) da_protection: bool,
}

impl Default for SealOptions {
    fn default() -> Self {
        Self {
            pcrs: Vec::new(),
            auth: Auth::empty(),
            da_protection: false,
        }
    }
}

impl SealOptions {
    /// Creates default options: no PCR policy, empty auth, no DA protection.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a PCR to the policy.
    pub fn pcr(mut self, pcr: Pcr) -> Self {
        self.pcrs.push(pcr);
        self
    }

    /// Sets the authorization value.
    pub fn auth(mut self, auth: Auth) -> Self {
        self.auth = auth;
        self
    }

    /// Enables dictionary-attack protection for unseal attempts.
    ///
    /// Disabled by default to avoid locking the TPM after repeated failed
    /// unseal attempts. Enable it when the auth value has enough entropy.
    pub fn da_protection(mut self, enabled: bool) -> Self {
        self.da_protection = enabled;
        self
    }
}

/// A sealed object.
///
/// The blob contains the TPM-protected public/private areas plus the policy
/// metadata needed to unseal it. It is not secret, but it is integrity
/// sensitive: the TPM rejects a modified blob.
#[derive(Clone, Debug)]
pub struct SealedBlob {
    pub(crate) pcrs: Vec<Pcr>,
    pub(crate) pcr_digest: Vec<u8>,
    pub(crate) policy_digest: Vec<u8>,
    pub(crate) public: Vec<u8>,
    pub(crate) private: Vec<u8>,
    pub(crate) has_auth: bool,
    pub(crate) da_protection: bool,
}

impl SealedBlob {
    /// Serializes the blob to a stable, versioned byte format.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        seal::encode(self)
    }

    /// Parses a blob produced by [`to_bytes`](Self::to_bytes).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Protocol`] for truncated, corrupted, or unknown-version
    /// blobs.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        seal::decode(bytes)
    }
}

////////////////////////////////////////////////////////////////////////////////////////////////////
// TPM
////////////////////////////////////////////////////////////////////////////////////////////////////

/// A TPM persistent object handle in the `0x81000000..=0x81FFFFFF` range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PersistentHandle(u32);

impl PersistentHandle {
    /// Validates and wraps a persistent handle.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidArgument`] outside `0x81000000..=0x81FFFFFF`.
    pub fn new(handle: u32) -> Result<Self> {
        if !(0x8100_0000..=0x81FF_FFFF).contains(&handle) {
            return Err(Error::InvalidArgument("persistent handle is out of range"));
        }
        Ok(Self(handle))
    }

    /// The raw handle value.
    pub const fn get(self) -> u32 {
        self.0
    }
}

/// Dictionary-attack lockout status read from the TPM.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LockoutStatus {
    /// Current failed-authorization counter.
    pub counter: u32,
    /// Maximum failures before lockout.
    pub max_auth_fail: u32,
    /// Lockout interval in seconds.
    pub interval: u32,
    /// Recovery time in seconds.
    pub recovery: u32,
}

/// A caller-provided NV counter index.
///
/// The index must already exist and have `TPM_NT_COUNTER`; this crate never
/// defines or removes NV indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CounterIndex(u32);

impl CounterIndex {
    /// Validates and wraps an NV index handle.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidArgument`] outside the NV-index handle range.
    pub fn new(index: u32) -> Result<Self> {
        if !(0x0100_0000..=0x01FF_FFFF).contains(&index) {
            return Err(Error::InvalidArgument("NV index is out of range"));
        }
        Ok(Self(index))
    }

    /// The raw NV index handle.
    pub const fn get(self) -> u32 {
        self.0
    }
}

pub(crate) struct SaltKey {
    pub(crate) handle: u32,
    pub(crate) public: protocol::Public,
}

/// An open TPM.
pub struct Tpm {
    pub(crate) transport: Transport,
    pub(crate) max_command_size: usize,
    pub(crate) max_response_size: usize,
    pub(crate) pcr_count: usize,
    pub(crate) nv_buffer_max: usize,
    pub(crate) owner_auth: Auth,
    pub(crate) endorsement_auth: Auth,
    pub(crate) timeout: Duration,
    pub(crate) salt_key: Option<SaltKey>,
    pub(crate) parent: Option<Key>,
    pub(crate) handles: Vec<u32>,
}

impl fmt::Debug for Tpm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Tpm")
            .field("max_command_size", &self.max_command_size)
            .field("max_response_size", &self.max_response_size)
            .field("pcr_count", &self.pcr_count)
            .finish_non_exhaustive()
    }
}

impl Tpm {
    /// Opens the system TPM through the in-kernel resource manager
    /// (`/dev/tpmrm0`).
    ///
    /// # Errors
    ///
    /// Returns [`Error::DeviceNotFound`] when `/dev/tpmrm0` is not available,
    /// and other I/O errors when the device cannot be opened.
    pub fn open() -> Result<Self> {
        Self::open_path("/dev/tpmrm0")
    }

    /// Opens a raw TPM device (`/dev/tpm0`).
    ///
    /// The raw device has no resource manager: only one process may use it at a
    /// time and transient objects are not flushed automatically. Prefer
    /// [`open`](Self::open).
    pub fn open_raw() -> Result<Self> {
        Self::open_path("/dev/tpm0")
    }

    /// Opens a TPM character device.
    pub fn open_path(path: &str) -> Result<Self> {
        let transport = Transport::open_device(path).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                Error::DeviceNotFound
            } else {
                Error::Io(error)
            }
        })?;
        Self::from_transport(transport)
    }

    /// Connects to a TPM simulator over TCP (for example `swtpm`).
    ///
    /// The TCP transport is unauthenticated and unencrypted. Use it only for a
    /// simulator on a trusted local link, never for a remote TPM.
    pub fn open_tcp(host: &str, port: u16) -> Result<Self> {
        let transport = Transport::open_tcp(host, port).map_err(Error::Io)?;
        Self::from_transport(transport)
    }

    fn from_transport(transport: Transport) -> Result<Self> {
        let mut tpm = Self {
            transport,
            max_command_size: 4096,
            max_response_size: 4096,
            pcr_count: 24,
            nv_buffer_max: 1024,
            owner_auth: Auth::empty(),
            endorsement_auth: Auth::empty(),
            timeout: DEFAULT_TIMEOUT,
            salt_key: None,
            parent: None,
            handles: Vec::new(),
        };
        tpm.transport.set_timeout(tpm.timeout)?;
        tpm.refresh_capabilities()?;
        Ok(tpm)
    }

    /// Sets the owner-hierarchy authorization value used by this handle.
    ///
    /// Call this before the first operation that needs the owner hierarchy.
    /// Persistent-handle management, owner-authorized NV reads, and creation of
    /// the owner-hierarchy primary key use this value.
    pub fn with_owner_auth(mut self, auth: Auth) -> Self {
        self.owner_auth = auth;
        self
    }

    /// Sets the endorsement-hierarchy authorization value used by this handle.
    pub fn with_endorsement_auth(mut self, auth: Auth) -> Self {
        self.endorsement_auth = auth;
        self
    }

    /// Sets the timeout used for TPM commands.
    pub fn set_timeout(&mut self, timeout: Duration) -> Result<()> {
        self.timeout = timeout;
        self.transport.set_timeout(timeout)?;
        Ok(())
    }

    fn refresh_capabilities(&mut self) -> Result<()> {
        let properties = commands::get_capability_properties(self)?;
        for (property, value) in properties {
            match property {
                protocol::TPM_PT_MAX_COMMAND_SIZE => {
                    self.max_command_size = (value as usize).clamp(1024, MAX_RESPONSE_SIZE)
                }
                protocol::TPM_PT_MAX_RESPONSE_SIZE => {
                    self.max_response_size = (value as usize).clamp(1024, MAX_RESPONSE_SIZE)
                }
                protocol::TPM_PT_PCR_COUNT => self.pcr_count = (value as usize).clamp(1, protocol::TPM2_MAX_PCRS),
                protocol::TPM_PT_NV_BUFFER_MAX => self.nv_buffer_max = (value as usize).clamp(64, 4096),
                _ => {}
            }
        }
        Ok(())
    }

    /// Returns the number of implemented PCRs.
    pub fn pcr_count(&self) -> usize {
        self.pcr_count
    }

    /// Fills `output` with TPM random bytes.
    ///
    /// The TPM may return fewer bytes than requested; this method loops until
    /// the buffer is full.
    pub fn fill_random(&mut self, output: &mut [u8]) -> Result<()> {
        commands::fill_random(self, output)
    }

    /// Reads the requested PCRs.
    pub fn pcr_read(&mut self, pcrs: &[Pcr]) -> Result<Vec<PcrValue>> {
        commands::pcr_read(self, pcrs)
    }

    /// Extends a PCR with `digest`.
    ///
    /// The digest algorithm must match the PCR bank.
    pub fn pcr_extend(&mut self, pcr: Pcr, digest: &[u8]) -> Result<()> {
        commands::pcr_extend(self, pcr, digest)
    }

    /// Creates a key under the owner hierarchy with an empty auth value.
    ///
    /// ECDSA templates are unrestricted signing keys; ECDH templates are key
    /// agreement keys; RSA templates are OAEP-SHA256 decryption keys.
    pub fn create_key(&mut self, template: KeyTemplate) -> Result<Key> {
        self.create_key_with_auth(template, Auth::empty())
    }

    /// Creates a key under the owner hierarchy with the given auth value.
    pub fn create_key_with_auth(&mut self, template: KeyTemplate, auth: Auth) -> Result<Key> {
        commands::create_key_with_auth(self, template, auth)
    }

    /// Creates a key and returns its opaque blob without loading it.
    ///
    /// The blob can be stored externally and loaded later with
    /// [`load_key_blob`](Self::load_key_blob).
    pub fn create_key_blob(&mut self, template: KeyTemplate, auth: Auth) -> Result<KeyBlob> {
        commands::create_key_blob(self, template, auth)
    }

    /// Loads a key from an opaque blob.
    ///
    /// The auth value is not stored in the blob and must be supplied again.
    pub fn load_key_blob(&mut self, blob: &KeyBlob, auth: Auth) -> Result<Key> {
        commands::load_key_blob(self, blob, auth)
    }

    /// Signs `digest` with `key`.
    pub fn sign(&mut self, key: &Key, hash: Hash, digest: &[u8]) -> Result<Signature> {
        commands::sign(self, key, hash, digest)
    }

    /// Decrypts an RSAES-OAEP (SHA-256) ciphertext with a TPM RSA key.
    ///
    /// The response is protected by TPM parameter encryption.
    pub fn rsa_decrypt(&mut self, key: &Key, ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        commands::rsa_decrypt(self, key, ciphertext, b"")
    }

    /// Decrypts an RSAES-OAEP ciphertext with an explicit OAEP label.
    ///
    /// The label must match the one used during encryption. TPM labels are
    /// NUL-terminated, so pass e.g. `b"ctx\0"`.
    pub fn rsa_decrypt_with_label(&mut self, key: &Key, ciphertext: &[u8], label: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        commands::rsa_decrypt(self, key, ciphertext, label)
    }

    /// Computes an ECDH shared secret with a P-384 or P-521 TPM key.
    ///
    /// `peer_public` must use the same curve as `key`. The returned bytes are
    /// the raw x-coordinate of the shared point. Run the result through a KDF
    /// (for example HKDF) before using it as an encryption key.
    pub fn ecdh_zgen(&mut self, key: &Key, peer_public: &PublicKey) -> Result<Zeroizing<Vec<u8>>> {
        commands::ecdh_zgen(self, key, peer_public)
    }

    /// Reads the TPM dictionary-attack lockout counters.
    ///
    /// The values are the current failure counter, the threshold, the lockout
    /// interval, and the recovery time.
    pub fn lockout_status(&mut self) -> Result<LockoutStatus> {
        commands::lockout_status(self)
    }

    /// Reads an existing NV counter.
    ///
    /// Uses the owner-hierarchy auth from [`with_owner_auth`](Self::with_owner_auth).
    /// The index must grant owner read access and have `TPM_NT_COUNTER`. A
    /// counter that has never been incremented reads as zero.
    pub fn nv_counter_read(&mut self, index: CounterIndex) -> Result<u64> {
        commands::nv_counter_read(self, index)
    }

    /// Increments an existing NV counter.
    ///
    /// Uses the owner-hierarchy auth from [`with_owner_auth`](Self::with_owner_auth).
    /// The index must grant owner write access and have `TPM_NT_COUNTER`.
    pub fn nv_counter_increment(&mut self, index: CounterIndex) -> Result<()> {
        commands::nv_counter_increment(self, index)
    }

    /// Seals `data` according to `options`.
    pub fn seal(&mut self, data: &[u8], options: SealOptions) -> Result<SealedBlob> {
        seal::seal(self, data, options)
    }

    /// Unseals a blob.
    ///
    /// The returned data is zeroized when dropped.
    pub fn unseal(&mut self, blob: &SealedBlob, auth: Auth) -> Result<Zeroizing<Vec<u8>>> {
        seal::unseal(self, blob, auth)
    }

    /// Creates an endorsement-hierarchy primary and an ephemeral attestation key.
    ///
    /// This does not certify the AK against an endorsement key certificate or
    /// perform credential activation. A remote verifier must establish that
    /// trust separately before accepting quotes from this AK.
    pub fn create_attestation_key(&mut self) -> Result<Key> {
        attest::create_attestation_key(self)
    }

    /// Produces a quote over `pcrs` with `nonce`.
    pub fn quote(&mut self, ak: &Key, pcrs: &[Pcr], nonce: &[u8]) -> Result<Quote> {
        attest::quote(self, ak, pcrs, nonce)
    }

    /// Reads the endorsement key certificate for `algorithm`.
    ///
    /// Returns `Ok(None)` when the TPM does not store a certificate at the
    /// standard NV index. The returned DER is not validated; the caller must
    /// verify the certificate chain and prove that the TPM holds the private
    /// key.
    pub fn ek_certificate(&mut self, algorithm: EkAlgorithm) -> Result<Option<EkCertificate>> {
        attest::read_ek_certificate(self, algorithm)
    }

    /// Flushes a transient key.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidArgument`] for a persistent key; remove that
    /// object with [`evict`](Self::evict) instead.
    pub fn flush(&mut self, key: &Key) -> Result<()> {
        if key.persistent {
            return Err(Error::InvalidArgument("persistent keys must be removed with evict"));
        }
        self.flush_handle(key.handle)
    }

    /// Makes a transient key persistent at `handle`.
    ///
    /// The owner-hierarchy auth configured with
    /// [`with_owner_auth`](Self::with_owner_auth) is used. The handle is
    /// caller-provided; the SDK refuses to overwrite an existing object.
    pub fn persist(&mut self, key: &Key, handle: PersistentHandle) -> Result<()> {
        if key.persistent {
            return Err(Error::InvalidArgument("key is already persistent"));
        }
        commands::persist(self, key, handle)
    }

    /// Loads a persistent key descriptor without loading the object again.
    ///
    /// The TPM may need a free transient object slot to read the persistent
    /// object. Flush loaded keys first if the TPM reports resource exhaustion.
    pub fn load_persistent(&mut self, handle: PersistentHandle, auth: Auth) -> Result<Key> {
        commands::load_persistent(self, handle, auth)
    }

    /// Removes a persistent object.
    ///
    /// A [`Key`] previously returned by [`load_persistent`](Self::load_persistent)
    /// becomes unusable. The TPM may need a free transient object slot to read the object before
    /// it can be evicted. Flush loaded keys first if the TPM reports resource
    /// exhaustion.
    pub fn evict(&mut self, handle: PersistentHandle) -> Result<()> {
        commands::evict(self, handle)
    }

    pub(crate) fn flush_handle(&mut self, handle: u32) -> Result<()> {
        commands::flush_context(self, handle)?;
        self.handles.retain(|candidate| *candidate != handle);
        Ok(())
    }

    pub(crate) fn track_handle(&mut self, handle: u32) {
        if !self.handles.contains(&handle) {
            self.handles.push(handle);
        }
    }
}

impl Drop for Tpm {
    fn drop(&mut self) {
        let handles = std::mem::take(&mut self.handles);
        for handle in handles {
            let _ = commands::flush_context(self, handle);
        }
        if let Some(salt_key) = self.salt_key.take() {
            let _ = commands::flush_context(self, salt_key.handle);
        }
        if let Some(parent) = self.parent.take() {
            let _ = commands::flush_context(self, parent.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persistent_handle_range() {
        assert_eq!(PersistentHandle::new(0x8100_0000).unwrap().get(), 0x8100_0000);
        assert_eq!(PersistentHandle::new(0x81FF_FFFF).unwrap().get(), 0x81FF_FFFF);
        assert!(PersistentHandle::new(0x80FF_FFFF).is_err());
        assert!(PersistentHandle::new(0x8200_0000).is_err());
    }

    #[test]
    fn counter_index_range() {
        assert_eq!(CounterIndex::new(0x0100_0000).unwrap().get(), 0x0100_0000);
        assert_eq!(CounterIndex::new(0x01FF_FFFF).unwrap().get(), 0x01FF_FFFF);
        assert!(CounterIndex::new(0x00FF_FFFF).is_err());
        assert!(CounterIndex::new(0x0200_0000).is_err());
    }

    #[test]
    fn auth_length_is_limited() {
        assert!(Auth::new([0u8; 64]).is_ok());
        assert!(Auth::new([0u8; 65]).is_err());
    }
}
