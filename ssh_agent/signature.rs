//! SSH signature parsing, algorithm validation, and verification.

use alloc::{format, string::String, vec::Vec};
use core::fmt;

use crypto::Hasher;

use crate::{
    error::{Error, ProtocolError},
    identity::{Identity, KeyAlgorithm},
    protocol::{Reader, algorithm_string},
};

/// The algorithm named inside an SSH signature blob.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SignatureAlgorithm {
    /// `ssh-rsa` (RSA/SHA-1, legacy).
    SshRsa,
    /// `ssh-rsa-cert-v01@openssh.com`.
    SshRsaCert,
    /// `rsa-sha2-256`.
    RsaSha256,
    /// `rsa-sha2-256-cert-v01@openssh.com`.
    RsaSha256Cert,
    /// `rsa-sha2-512`.
    RsaSha512,
    /// `rsa-sha2-512-cert-v01@openssh.com`.
    RsaSha512Cert,
    /// `ssh-ed25519`.
    Ed25519,
    /// `ssh-ed25519-cert-v01@openssh.com`.
    Ed25519Cert,
    /// `ecdsa-sha2-nistp256`.
    EcdsaP256,
    /// `ecdsa-sha2-nistp256-cert-v01@openssh.com`.
    EcdsaP256Cert,
    /// `ecdsa-sha2-nistp384`.
    EcdsaP384,
    /// `ecdsa-sha2-nistp384-cert-v01@openssh.com`.
    EcdsaP384Cert,
    /// `ecdsa-sha2-nistp521`.
    EcdsaP521,
    /// `ecdsa-sha2-nistp521-cert-v01@openssh.com`.
    EcdsaP521Cert,
    /// `ssh-ed448`.
    Ed448,
    /// `ssh-ed448-cert-v01@openssh.com`.
    Ed448Cert,
    /// `ssh-mldsa-44`.
    MlDsa44,
    /// `ssh-mldsa-44-cert-v01@openssh.com`.
    MlDsa44Cert,
    /// `ssh-mldsa-65`.
    MlDsa65,
    /// `ssh-mldsa-65-cert-v01@openssh.com`.
    MlDsa65Cert,
    /// `ssh-mldsa-87`.
    MlDsa87,
    /// `ssh-mldsa-87-cert-v01@openssh.com`.
    MlDsa87Cert,
    /// `ssh-mldsa44-ed25519`.
    MlDsa44Ed25519,
    /// `ssh-mldsa44-ed25519-cert`.
    MlDsa44Ed25519Cert,
    /// `ssh-mldsa87-p384`.
    MlDsa87P384,
    /// `ssh-mldsa87-p384-cert`.
    MlDsa87P384Cert,
    /// `sk-ssh-ed25519@openssh.com`.
    SkEd25519,
    /// `sk-ssh-ed25519-cert-v01@openssh.com`.
    SkEd25519Cert,
    /// `sk-ecdsa-sha2-nistp256@openssh.com`.
    SkEcdsaP256,
    /// `sk-ecdsa-sha2-nistp256-cert-v01@openssh.com`.
    SkEcdsaP256Cert,
    /// An algorithm this crate does not know about.
    Unknown(String),
}

impl SignatureAlgorithm {
    /// Maps a wire algorithm name to a [`SignatureAlgorithm`].
    #[must_use]
    pub fn from_name(name: &str) -> Self {
        match name {
            "ssh-rsa" => Self::SshRsa,
            "ssh-rsa-cert-v01@openssh.com" => Self::SshRsaCert,
            "rsa-sha2-256" => Self::RsaSha256,
            "rsa-sha2-256-cert-v01@openssh.com" => Self::RsaSha256Cert,
            "rsa-sha2-512" => Self::RsaSha512,
            "rsa-sha2-512-cert-v01@openssh.com" => Self::RsaSha512Cert,
            "ssh-ed25519" => Self::Ed25519,
            "ssh-ed25519-cert-v01@openssh.com" => Self::Ed25519Cert,
            "ecdsa-sha2-nistp256" => Self::EcdsaP256,
            "ecdsa-sha2-nistp256-cert-v01@openssh.com" => Self::EcdsaP256Cert,
            "ecdsa-sha2-nistp384" => Self::EcdsaP384,
            "ecdsa-sha2-nistp384-cert-v01@openssh.com" => Self::EcdsaP384Cert,
            "ecdsa-sha2-nistp521" => Self::EcdsaP521,
            "ecdsa-sha2-nistp521-cert-v01@openssh.com" => Self::EcdsaP521Cert,
            "ssh-ed448" => Self::Ed448,
            "ssh-ed448-cert" | "ssh-ed448-cert-v01@openssh.com" => Self::Ed448Cert,
            "ssh-mldsa-44" => Self::MlDsa44,
            "ssh-mldsa-44-cert" | "ssh-mldsa-44-cert-v01@openssh.com" => Self::MlDsa44Cert,
            "ssh-mldsa-65" => Self::MlDsa65,
            "ssh-mldsa-65-cert" | "ssh-mldsa-65-cert-v01@openssh.com" => Self::MlDsa65Cert,
            "ssh-mldsa-87" => Self::MlDsa87,
            "ssh-mldsa-87-cert" | "ssh-mldsa-87-cert-v01@openssh.com" => Self::MlDsa87Cert,
            "ssh-mldsa44-ed25519" => Self::MlDsa44Ed25519,
            "ssh-mldsa44-ed25519-cert" | "ssh-mldsa44-ed25519-cert-v01@openssh.com" => Self::MlDsa44Ed25519Cert,
            "ssh-mldsa87-p384" => Self::MlDsa87P384,
            "ssh-mldsa87-p384-cert" | "ssh-mldsa87-p384-cert-v01@openssh.com" => Self::MlDsa87P384Cert,
            "sk-ssh-ed25519@openssh.com" => Self::SkEd25519,
            "sk-ssh-ed25519-cert" | "sk-ssh-ed25519-cert-v01@openssh.com" => Self::SkEd25519Cert,
            "sk-ecdsa-sha2-nistp256@openssh.com" => Self::SkEcdsaP256,
            "sk-ecdsa-sha2-nistp256-cert" | "sk-ecdsa-sha2-nistp256-cert-v01@openssh.com" => Self::SkEcdsaP256Cert,
            other => Self::Unknown(String::from(other)),
        }
    }

    /// Returns the wire name of this algorithm.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::SshRsa => "ssh-rsa",
            Self::SshRsaCert => "ssh-rsa-cert-v01@openssh.com",
            Self::RsaSha256 => "rsa-sha2-256",
            Self::RsaSha256Cert => "rsa-sha2-256-cert-v01@openssh.com",
            Self::RsaSha512 => "rsa-sha2-512",
            Self::RsaSha512Cert => "rsa-sha2-512-cert-v01@openssh.com",
            Self::Ed25519 => "ssh-ed25519",
            Self::Ed25519Cert => "ssh-ed25519-cert-v01@openssh.com",
            Self::EcdsaP256 => "ecdsa-sha2-nistp256",
            Self::EcdsaP256Cert => "ecdsa-sha2-nistp256-cert-v01@openssh.com",
            Self::EcdsaP384 => "ecdsa-sha2-nistp384",
            Self::EcdsaP384Cert => "ecdsa-sha2-nistp384-cert-v01@openssh.com",
            Self::EcdsaP521 => "ecdsa-sha2-nistp521",
            Self::EcdsaP521Cert => "ecdsa-sha2-nistp521-cert-v01@openssh.com",
            Self::Ed448 => "ssh-ed448",
            Self::Ed448Cert => "ssh-ed448-cert-v01@openssh.com",
            Self::MlDsa44 => "ssh-mldsa-44",
            Self::MlDsa44Cert => "ssh-mldsa-44-cert-v01@openssh.com",
            Self::MlDsa65 => "ssh-mldsa-65",
            Self::MlDsa65Cert => "ssh-mldsa-65-cert-v01@openssh.com",
            Self::MlDsa87 => "ssh-mldsa-87",
            Self::MlDsa87Cert => "ssh-mldsa-87-cert-v01@openssh.com",
            Self::MlDsa44Ed25519 => "ssh-mldsa44-ed25519",
            Self::MlDsa44Ed25519Cert => "ssh-mldsa44-ed25519-cert",
            Self::MlDsa87P384 => "ssh-mldsa87-p384",
            Self::MlDsa87P384Cert => "ssh-mldsa87-p384-cert",
            Self::SkEd25519 => "sk-ssh-ed25519@openssh.com",
            Self::SkEd25519Cert => "sk-ssh-ed25519-cert-v01@openssh.com",
            Self::SkEcdsaP256 => "sk-ecdsa-sha2-nistp256@openssh.com",
            Self::SkEcdsaP256Cert => "sk-ecdsa-sha2-nistp256-cert-v01@openssh.com",
            Self::Unknown(name) => name,
        }
    }

    /// Returns `true` for certificate signature algorithm names.
    #[must_use]
    pub fn is_certificate(&self) -> bool {
        match self {
            Self::SshRsaCert
            | Self::RsaSha256Cert
            | Self::RsaSha512Cert
            | Self::Ed25519Cert
            | Self::EcdsaP256Cert
            | Self::EcdsaP384Cert
            | Self::EcdsaP521Cert
            | Self::Ed448Cert
            | Self::MlDsa44Cert
            | Self::MlDsa65Cert
            | Self::MlDsa87Cert
            | Self::MlDsa44Ed25519Cert
            | Self::MlDsa87P384Cert
            | Self::SkEd25519Cert
            | Self::SkEcdsaP256Cert => true,
            Self::Unknown(name) => has_cert_suffix(name),
            _ => false,
        }
    }

    /// Returns `true` for FIDO/U2F security-key signature algorithms.
    #[must_use]
    pub fn is_security_key(&self) -> bool {
        match self {
            Self::SkEd25519 | Self::SkEd25519Cert | Self::SkEcdsaP256 | Self::SkEcdsaP256Cert => true,
            Self::Unknown(name) => name.starts_with("sk-") || name.starts_with("webauthn-sk-"),
            _ => false,
        }
    }

    /// Returns the plain algorithm, stripping a certificate suffix.
    #[must_use]
    pub fn plain(&self) -> Self {
        match self {
            Self::SshRsaCert => Self::SshRsa,
            Self::RsaSha256Cert => Self::RsaSha256,
            Self::RsaSha512Cert => Self::RsaSha512,
            Self::Ed25519Cert => Self::Ed25519,
            Self::EcdsaP256Cert => Self::EcdsaP256,
            Self::EcdsaP384Cert => Self::EcdsaP384,
            Self::EcdsaP521Cert => Self::EcdsaP521,
            Self::Ed448Cert => Self::Ed448,
            Self::MlDsa44Cert => Self::MlDsa44,
            Self::MlDsa65Cert => Self::MlDsa65,
            Self::MlDsa87Cert => Self::MlDsa87,
            Self::MlDsa44Ed25519Cert => Self::MlDsa44Ed25519,
            Self::MlDsa87P384Cert => Self::MlDsa87P384,
            Self::SkEd25519Cert => Self::SkEd25519,
            Self::SkEcdsaP256Cert => Self::SkEcdsaP256,
            Self::Unknown(name) => match strip_cert_suffix(name) {
                Some(base) if base.starts_with("sk-") || base.starts_with("webauthn-sk-") => {
                    Self::Unknown(format!("{base}@openssh.com"))
                }
                Some(base) => Self::Unknown(String::from(base)),
                None => self.clone(),
            },
            other => other.clone(),
        }
    }
}

impl fmt::Display for SignatureAlgorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A signature returned by an SSH agent.
///
/// The raw SSH signature blob is preserved exactly, including the algorithm
/// name and any FIDO-specific trailing fields. This is important because an
/// agent may return a different algorithm than the one that was requested.
#[derive(Clone, PartialEq, Eq)]
pub struct Signature {
    raw: Vec<u8>,
    algorithm: SignatureAlgorithm,
    signature: Vec<u8>,
    trailing: Vec<u8>,
}

impl Signature {
    /// Parses a complete SSH signature blob, as carried inside an
    /// `SSH_AGENT_SIGN_RESPONSE` message.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError`] if the blob is truncated, has an invalid
    /// algorithm name, has an empty signature, or has unexpected trailing
    /// fields for a known algorithm.
    pub fn from_ssh_blob(blob: &[u8]) -> Result<Self, ProtocolError> {
        let mut reader = Reader::new(blob);
        let algorithm = reader.read_string()?;
        let algorithm = SignatureAlgorithm::from_name(&algorithm_string(algorithm)?);
        let signature = reader.read_string()?;
        if signature.is_empty() {
            return Err(ProtocolError::InvalidSignature);
        }

        let trailing = reader.remaining();
        let trailing = blob
            .get(blob.len() - trailing..)
            .ok_or(ProtocolError::Truncated)?
            .to_vec();

        if algorithm.is_security_key() {
            if trailing.len() != 5 {
                return Err(ProtocolError::InvalidSignature);
            }
        } else if !matches!(algorithm, SignatureAlgorithm::Unknown(_)) && !trailing.is_empty() {
            return Err(ProtocolError::TrailingBytes);
        }

        Ok(Self {
            raw: blob.to_vec(),
            algorithm,
            signature: signature.to_vec(),
            trailing,
        })
    }

    /// Returns the algorithm named inside the signature.
    #[must_use]
    pub fn algorithm(&self) -> &SignatureAlgorithm {
        &self.algorithm
    }

    /// Returns the algorithm-specific signature bytes, without the algorithm
    /// name or any FIDO trailing fields.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.signature
    }

    /// Returns the complete SSH signature blob, exactly as returned by the
    /// agent.
    #[must_use]
    pub fn as_ssh_blob(&self) -> &[u8] {
        &self.raw
    }

    /// Returns the trailing FIDO fields, if any.
    #[must_use]
    pub fn trailing(&self) -> &[u8] {
        &self.trailing
    }

    /// Returns the FIDO signature flags, if this is a security-key signature.
    #[must_use]
    pub fn sk_flags(&self) -> Option<u8> {
        if !self.algorithm.is_security_key() {
            return None;
        }
        self.trailing.first().copied()
    }

    /// Returns the FIDO signature counter, if this is a security-key
    /// signature.
    #[must_use]
    pub fn sk_counter(&self) -> Option<u32> {
        if !self.algorithm.is_security_key() {
            return None;
        }
        let bytes = self.trailing.get(1..5)?;
        let mut counter = [0u8; 4];
        counter.copy_from_slice(bytes);
        Some(u32::from_be_bytes(counter))
    }

    /// Verifies this signature against `key` and `data`.
    ///
    /// This verifies the cryptographic signature only. For certificate
    /// identities it verifies against the certificate's public key; it does
    /// not validate the certificate chain, principals, or validity period.
    /// FIDO security-key verification checks the underlying Ed25519/ECDSA
    /// signature but does not validate attestation, user presence, or user
    /// verification. RSA keys must be between 2048 and 8192 bits.
    ///
    /// # Errors
    ///
    /// Returns [`Error::UnsupportedAlgorithm`] for unsupported key or
    /// signature algorithms, [`Error::MalformedKey`] for malformed public
    /// keys, and [`Error::InvalidSignature`] when verification fails.
    pub fn verify(&self, key: &Identity, data: &[u8]) -> Result<(), Error> {
        check_key_signature_compatibility(key.algorithm(), &self.algorithm)?;

        let public_key = PublicKey::parse(key)?;
        match public_key {
            PublicKey::Ed25519(public_key) => {
                let expected = key.algorithm().plain();
                let signature_algorithm = self.algorithm.plain();
                if expected != KeyAlgorithm::Ed25519 || signature_algorithm != SignatureAlgorithm::Ed25519 {
                    return Err(Error::UnsupportedAlgorithm(format!(
                        "{} with {}",
                        key.algorithm(),
                        self.algorithm
                    )));
                }
                let signature: [u8; crypto::curve25519::ed25519::SIGNATURE_SIZE] = self
                    .signature
                    .as_slice()
                    .try_into()
                    .map_err(|_| Error::InvalidSignature)?;
                let key = crypto::curve25519::ed25519::PublicKey::from_bytes(&public_key)
                    .map_err(|_| Error::MalformedKey("invalid Ed25519 public key"))?;
                key.verify(data, &signature).map_err(|_| Error::InvalidSignature)
            }
            PublicKey::Ed448(public_key) => self.verify_ed448(&public_key, data),
            PublicKey::EcdsaP256(public_key) => self.verify_ecdsa_p256(&public_key, data),
            PublicKey::EcdsaP384(public_key) => self.verify_ecdsa_p384(&public_key, data),
            PublicKey::EcdsaP521(public_key) => self.verify_ecdsa_p521(&public_key, data),
            PublicKey::Rsa {
                exponent,
                modulus,
            } => self.verify_rsa(&exponent, &modulus, data),
            PublicKey::MlDsa44(public_key) => self.verify_mldsa44(&public_key, data),
            PublicKey::MlDsa65(public_key) => self.verify_mldsa65(&public_key, data),
            PublicKey::MlDsa87(public_key) => self.verify_mldsa87(&public_key, data),
            PublicKey::MlDsa44Ed25519(public_key) => self.verify_mldsa44_ed25519(&public_key, data),
            PublicKey::MlDsa87P384 {
                mldsa,
                p384,
            } => self.verify_mldsa87_p384(&mldsa, &p384, data),
            PublicKey::SkEd25519(public_key) => self.verify_sk_ed25519(&public_key, data),
            PublicKey::SkEcdsaP256(public_key) => self.verify_sk_ecdsa_p256(&public_key, data),
        }
    }

    fn verify_ed448(&self, public_key: &[u8; 57], data: &[u8]) -> Result<(), Error> {
        if self.algorithm.plain() != SignatureAlgorithm::Ed448 {
            return Err(Error::UnsupportedAlgorithm(format!(
                "{} with {}",
                KeyAlgorithm::Ed448,
                self.algorithm
            )));
        }
        let signature: [u8; crypto::curve448::ed448::SIGNATURE_SIZE] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| Error::InvalidSignature)?;
        let key = crypto::curve448::ed448::PublicKey::from_bytes(public_key)
            .map_err(|_| Error::MalformedKey("invalid Ed448 public key"))?;
        key.verify(data, &signature).map_err(|_| Error::InvalidSignature)
    }

    fn verify_mldsa44(
        &self,
        public_key: &[u8; crypto::mldsa::ML_DSA_44_PUBLIC_KEY_SIZE],
        data: &[u8],
    ) -> Result<(), Error> {
        self.require_algorithm(SignatureAlgorithm::MlDsa44)?;
        let signature: [u8; crypto::mldsa::ML_DSA_44_SIGNATURE_SIZE] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| Error::InvalidSignature)?;
        crypto::mldsa::MlDsa44PublicKey::from_bytes(public_key)
            .verify(data, &signature, &[])
            .map_err(|_| Error::InvalidSignature)
    }

    fn verify_mldsa65(
        &self,
        public_key: &[u8; crypto::mldsa::ML_DSA_65_PUBLIC_KEY_SIZE],
        data: &[u8],
    ) -> Result<(), Error> {
        self.require_algorithm(SignatureAlgorithm::MlDsa65)?;
        let signature: [u8; crypto::mldsa::ML_DSA_65_SIGNATURE_SIZE] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| Error::InvalidSignature)?;
        crypto::mldsa::MlDsa65PublicKey::from_bytes(public_key)
            .verify(data, &signature, &[])
            .map_err(|_| Error::InvalidSignature)
    }

    fn verify_mldsa87(
        &self,
        public_key: &[u8; crypto::mldsa::ML_DSA_87_PUBLIC_KEY_SIZE],
        data: &[u8],
    ) -> Result<(), Error> {
        self.require_algorithm(SignatureAlgorithm::MlDsa87)?;
        let signature: [u8; crypto::mldsa::ML_DSA_87_SIGNATURE_SIZE] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| Error::InvalidSignature)?;
        crypto::mldsa::MlDsa87PublicKey::from_bytes(public_key)
            .verify(data, &signature, &[])
            .map_err(|_| Error::InvalidSignature)
    }

    fn verify_mldsa44_ed25519(
        &self,
        public_key: &[u8; crypto::mldsa::MlDsa44Ed25519Sha512PublicKey::SIZE],
        data: &[u8],
    ) -> Result<(), Error> {
        self.require_algorithm(SignatureAlgorithm::MlDsa44Ed25519)?;
        let signature: [u8; crypto::mldsa::MlDsa44Ed25519Sha512PublicKey::SIGNATURE_SIZE] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| Error::InvalidSignature)?;
        crypto::mldsa::MlDsa44Ed25519Sha512PublicKey::from_bytes(public_key)
            .verify(data, &signature, &[])
            .map_err(|_| Error::InvalidSignature)
    }

    fn verify_mldsa87_p384(
        &self,
        mldsa: &[u8; crypto::mldsa::ML_DSA_87_PUBLIC_KEY_SIZE],
        p384: &[u8; crypto::p384::PUBLIC_KEY_UNCOMPRESSED_SIZE],
        data: &[u8],
    ) -> Result<(), Error> {
        self.require_algorithm(SignatureAlgorithm::MlDsa87P384)?;
        let (mldsa_signature, ecdsa_signature) = parse_mldsa87_p384_signature(&self.signature)?;

        let representative = crypto::mldsa::MlDsa87EcdsaP384Sha512MessageRepresentative::from_message(data, &[])
            .map_err(|_| Error::InvalidSignature)?;
        crypto::mldsa::MlDsa87PublicKey::from_bytes(mldsa)
            .verify(
                representative.as_bytes(),
                &mldsa_signature,
                crypto::mldsa::MlDsa87EcdsaP384Sha512PublicKey::LABEL,
            )
            .map_err(|_| Error::InvalidSignature)?;
        let p384 =
            crypto::p384::PublicKey::from_bytes(p384).map_err(|_| Error::MalformedKey("invalid P-384 public key"))?;
        p384.verify(representative.as_bytes(), &ecdsa_signature)
            .map_err(|_| Error::InvalidSignature)
    }

    fn verify_sk_ed25519(&self, public_key: &[u8; 32], data: &[u8]) -> Result<(), Error> {
        self.require_algorithm(SignatureAlgorithm::SkEd25519)?;
        let signature: [u8; crypto::curve25519::ed25519::SIGNATURE_SIZE] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| Error::InvalidSignature)?;
        let key = crypto::curve25519::ed25519::PublicKey::from_bytes(public_key)
            .map_err(|_| Error::MalformedKey("invalid FIDO Ed25519 public key"))?;
        key.verify(data, &signature).map_err(|_| Error::InvalidSignature)
    }

    fn verify_sk_ecdsa_p256(&self, public_key: &[u8; 65], data: &[u8]) -> Result<(), Error> {
        self.require_algorithm(SignatureAlgorithm::SkEcdsaP256)?;
        let signature = parse_ecdsa_signature::<{ crypto::p256::SIGNATURE_SIZE }>(&self.signature)?;
        let key = crypto::p256::PublicKey::from_bytes(public_key)
            .map_err(|_| Error::MalformedKey("invalid FIDO P-256 public key"))?;
        key.verify(data, &signature).map_err(|_| Error::InvalidSignature)
    }

    fn require_algorithm(&self, expected: SignatureAlgorithm) -> Result<(), Error> {
        if self.algorithm.plain() == expected {
            Ok(())
        } else {
            Err(Error::UnsupportedAlgorithm(format!("signature algorithm {}", self.algorithm)))
        }
    }

    fn verify_ecdsa_p256(&self, public_key: &[u8; 65], data: &[u8]) -> Result<(), Error> {
        if self.algorithm.plain() != SignatureAlgorithm::EcdsaP256 {
            return Err(Error::UnsupportedAlgorithm(format!(
                "{} with {}",
                KeyAlgorithm::EcdsaP256,
                self.algorithm
            )));
        }
        let signature = parse_ecdsa_signature::<{ crypto::p256::SIGNATURE_SIZE }>(&self.signature)?;
        let key = crypto::p256::PublicKey::from_bytes(public_key)
            .map_err(|_| Error::MalformedKey("invalid P-256 public key"))?;
        key.verify(data, &signature).map_err(|_| Error::InvalidSignature)
    }

    fn verify_ecdsa_p384(&self, public_key: &[u8; 97], data: &[u8]) -> Result<(), Error> {
        if self.algorithm.plain() != SignatureAlgorithm::EcdsaP384 {
            return Err(Error::UnsupportedAlgorithm(format!(
                "{} with {}",
                KeyAlgorithm::EcdsaP384,
                self.algorithm
            )));
        }
        let signature = parse_ecdsa_signature::<{ crypto::p384::SIGNATURE_SIZE }>(&self.signature)?;
        let key = crypto::p384::PublicKey::from_bytes(public_key)
            .map_err(|_| Error::MalformedKey("invalid P-384 public key"))?;
        key.verify(data, &signature).map_err(|_| Error::InvalidSignature)
    }

    fn verify_ecdsa_p521(&self, public_key: &[u8; 133], data: &[u8]) -> Result<(), Error> {
        if self.algorithm.plain() != SignatureAlgorithm::EcdsaP521 {
            return Err(Error::UnsupportedAlgorithm(format!(
                "{} with {}",
                KeyAlgorithm::EcdsaP521,
                self.algorithm
            )));
        }
        let signature = parse_ecdsa_signature::<{ crypto::p521::SIGNATURE_SIZE }>(&self.signature)?;
        let key = crypto::p521::PublicKey::from_bytes(public_key)
            .map_err(|_| Error::MalformedKey("invalid P-521 public key"))?;
        key.verify(data, &signature).map_err(|_| Error::InvalidSignature)
    }

    fn verify_rsa(&self, exponent: &[u8], modulus: &[u8], data: &[u8]) -> Result<(), Error> {
        let algorithm = self.algorithm.plain();
        let key = crypto::rsa::PublicKey::from_n_e(modulus, exponent)
            .map_err(|_| Error::MalformedKey("invalid RSA public key"))?;
        match algorithm {
            SignatureAlgorithm::SshRsa => {
                let digest = crypto::sha1::Sha1::hash(data);
                key.verify_pkcs1_v1_5(self.as_bytes(), digest.as_ref(), DIGEST_INFO_SHA1_PREFIX)
                    .map_err(|_| Error::InvalidSignature)
            }
            SignatureAlgorithm::RsaSha256 => key
                .verify_pkcs1_sha256(self.as_bytes(), data)
                .map_err(|_| Error::InvalidSignature),
            SignatureAlgorithm::RsaSha512 => key
                .verify_pkcs1_sha512(self.as_bytes(), data)
                .map_err(|_| Error::InvalidSignature),
            other => Err(Error::UnsupportedAlgorithm(format!("RSA signature algorithm {other}"))),
        }
    }
}

impl fmt::Debug for Signature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Signature")
            .field("algorithm", &self.algorithm)
            .field("signature_len", &self.signature.len())
            .field("trailing_len", &self.trailing.len())
            .finish()
    }
}

/// DigestInfo prefix for RSA PKCS#1 v1.5 with SHA-1.
const DIGEST_INFO_SHA1_PREFIX: &[u8] = &[
    0x30, 0x21, 0x30, 0x09, 0x06, 0x05, 0x2b, 0x0e, 0x03, 0x02, 0x1a, 0x05, 0x00, 0x04, 0x14,
];

enum PublicKey {
    Ed25519([u8; 32]),
    Ed448([u8; 57]),
    EcdsaP256([u8; 65]),
    EcdsaP384([u8; 97]),
    EcdsaP521([u8; 133]),
    Rsa {
        exponent: Vec<u8>,
        modulus: Vec<u8>,
    },
    MlDsa44([u8; crypto::mldsa::ML_DSA_44_PUBLIC_KEY_SIZE]),
    MlDsa65([u8; crypto::mldsa::ML_DSA_65_PUBLIC_KEY_SIZE]),
    MlDsa87([u8; crypto::mldsa::ML_DSA_87_PUBLIC_KEY_SIZE]),
    MlDsa44Ed25519([u8; crypto::mldsa::MlDsa44Ed25519Sha512PublicKey::SIZE]),
    MlDsa87P384 {
        mldsa: [u8; crypto::mldsa::ML_DSA_87_PUBLIC_KEY_SIZE],
        p384: [u8; crypto::p384::PUBLIC_KEY_UNCOMPRESSED_SIZE],
    },
    SkEd25519([u8; 32]),
    SkEcdsaP256([u8; 65]),
}

impl PublicKey {
    fn parse(identity: &Identity) -> Result<Self, Error> {
        let mut reader = Reader::new(identity.key_blob());
        let algorithm = reader.read_string().map_err(Error::Protocol)?;
        let algorithm = algorithm_string(algorithm).map_err(Error::Protocol)?;
        if KeyAlgorithm::from_name(&algorithm) != *identity.algorithm() {
            return Err(Error::MalformedKey("key blob algorithm does not match identity"));
        }

        let certificate = identity.algorithm().is_certificate();
        if certificate {
            // Certificates carry a nonce before the public key fields.
            let _nonce = reader.read_string().map_err(Error::Protocol)?;
        }

        let key = match identity.algorithm().plain() {
            KeyAlgorithm::Ed25519 => Self::Ed25519(read_fixed(&mut reader)?),
            KeyAlgorithm::Ed448 => Self::Ed448(read_fixed(&mut reader)?),
            KeyAlgorithm::EcdsaP256 => Self::EcdsaP256(parse_ecdsa_public_key(&mut reader, "nistp256")?),
            KeyAlgorithm::EcdsaP384 => Self::EcdsaP384(parse_ecdsa_public_key(&mut reader, "nistp384")?),
            KeyAlgorithm::EcdsaP521 => Self::EcdsaP521(parse_ecdsa_public_key(&mut reader, "nistp521")?),
            KeyAlgorithm::Rsa => {
                let exponent = reader.read_mpint().map_err(Error::Protocol)?.to_vec();
                let modulus = reader.read_mpint().map_err(Error::Protocol)?.to_vec();
                Self::Rsa {
                    exponent,
                    modulus,
                }
            }
            KeyAlgorithm::MlDsa44 => Self::MlDsa44(read_fixed(&mut reader)?),
            KeyAlgorithm::MlDsa65 => Self::MlDsa65(read_fixed(&mut reader)?),
            KeyAlgorithm::MlDsa87 => Self::MlDsa87(read_fixed(&mut reader)?),
            KeyAlgorithm::MlDsa44Ed25519 => Self::MlDsa44Ed25519(read_fixed(&mut reader)?),
            KeyAlgorithm::MlDsa87P384 => {
                let inner = reader.read_string().map_err(Error::Protocol)?;
                let mut inner = Reader::new(inner);
                let mldsa = inner
                    .read_bytes(crypto::mldsa::ML_DSA_87_PUBLIC_KEY_SIZE)
                    .map_err(Error::Protocol)?;
                let p384 = inner.read_string().map_err(Error::Protocol)?;
                inner.finish().map_err(Error::Protocol)?;
                let mldsa: [u8; crypto::mldsa::ML_DSA_87_PUBLIC_KEY_SIZE] = mldsa
                    .try_into()
                    .map_err(|_| Error::MalformedKey("invalid ML-DSA-87 public key length"))?;
                let p384: [u8; crypto::p384::PUBLIC_KEY_UNCOMPRESSED_SIZE] = p384
                    .try_into()
                    .map_err(|_| Error::MalformedKey("invalid P-384 public key length"))?;
                Self::MlDsa87P384 {
                    mldsa,
                    p384,
                }
            }
            KeyAlgorithm::SkEd25519 => {
                let _application = reader.read_string().map_err(Error::Protocol)?;
                Self::SkEd25519(read_fixed(&mut reader)?)
            }
            KeyAlgorithm::SkEcdsaP256 => {
                let _application = reader.read_string().map_err(Error::Protocol)?;
                Self::SkEcdsaP256(parse_ecdsa_public_key(&mut reader, "nistp256")?)
            }
            other => {
                return Err(Error::UnsupportedAlgorithm(format!("public key algorithm {other}")));
            }
        };
        if !certificate {
            reader.finish().map_err(Error::Protocol)?;
        }
        Ok(key)
    }
}

fn read_fixed<const N: usize>(reader: &mut Reader<'_>) -> Result<[u8; N], Error> {
    let value = reader.read_string().map_err(Error::Protocol)?;
    value
        .try_into()
        .map_err(|_| Error::MalformedKey("invalid public key length"))
}

fn parse_ecdsa_public_key<const N: usize>(reader: &mut Reader<'_>, expected_curve: &str) -> Result<[u8; N], Error> {
    let curve = reader.read_string().map_err(Error::Protocol)?;
    if curve != expected_curve.as_bytes() {
        return Err(Error::MalformedKey("ECDSA curve does not match key algorithm"));
    }
    let public_key = reader.read_string().map_err(Error::Protocol)?;
    public_key
        .try_into()
        .map_err(|_| Error::MalformedKey("invalid ECDSA public key length"))
}

fn parse_ecdsa_signature<const N: usize>(signature: &[u8]) -> Result<[u8; N], Error> {
    let mut reader = Reader::new(signature);
    let r = reader.read_mpint().map_err(Error::Protocol)?;
    let s = reader.read_mpint().map_err(Error::Protocol)?;
    reader.finish().map_err(Error::Protocol)?;
    let mut out = [0u8; N];
    let half = N / 2;
    copy_mpint(r, &mut out[..half])?;
    copy_mpint(s, &mut out[half..])?;
    Ok(out)
}

fn parse_mldsa87_p384_signature(
    signature: &[u8],
) -> Result<([u8; crypto::mldsa::ML_DSA_87_SIGNATURE_SIZE], [u8; 96]), Error> {
    let (mldsa, rest) = signature
        .split_at_checked(crypto::mldsa::ML_DSA_87_SIGNATURE_SIZE)
        .ok_or(Error::InvalidSignature)?;
    let mut reader = Reader::new(rest);
    let r = reader.read_mpint().map_err(Error::Protocol)?;
    let s = reader.read_mpint().map_err(Error::Protocol)?;
    reader.finish().map_err(Error::Protocol)?;
    let mut ecdsa = [0u8; 96];
    copy_mpint(r, &mut ecdsa[..48])?;
    copy_mpint(s, &mut ecdsa[48..])?;
    let mldsa = mldsa.try_into().map_err(|_| Error::InvalidSignature)?;
    Ok((mldsa, ecdsa))
}

fn copy_mpint(mut value: &[u8], output: &mut [u8]) -> Result<(), Error> {
    while value.len() > output.len() && value.first() == Some(&0) {
        value = &value[1..];
    }
    if value.len() > output.len() {
        return Err(Error::InvalidSignature);
    }
    let start = output.len() - value.len();
    output[start..].copy_from_slice(value);
    Ok(())
}

fn check_key_signature_compatibility(key: &KeyAlgorithm, signature: &SignatureAlgorithm) -> Result<(), Error> {
    if key.is_rsa() {
        let is_rsa_signature = matches!(
            signature.plain(),
            SignatureAlgorithm::SshRsa | SignatureAlgorithm::RsaSha256 | SignatureAlgorithm::RsaSha512
        );
        if !is_rsa_signature || (!key.is_certificate() && signature.is_certificate()) {
            return Err(Error::UnsupportedAlgorithm(format!("{key} with {signature}")));
        }
        return Ok(());
    }

    let expected = match key.plain() {
        KeyAlgorithm::Ed25519 => SignatureAlgorithm::Ed25519,
        KeyAlgorithm::Ed448 => SignatureAlgorithm::Ed448,
        KeyAlgorithm::EcdsaP256 => SignatureAlgorithm::EcdsaP256,
        KeyAlgorithm::EcdsaP384 => SignatureAlgorithm::EcdsaP384,
        KeyAlgorithm::EcdsaP521 => SignatureAlgorithm::EcdsaP521,
        KeyAlgorithm::MlDsa44 => SignatureAlgorithm::MlDsa44,
        KeyAlgorithm::MlDsa65 => SignatureAlgorithm::MlDsa65,
        KeyAlgorithm::MlDsa87 => SignatureAlgorithm::MlDsa87,
        KeyAlgorithm::MlDsa44Ed25519 => SignatureAlgorithm::MlDsa44Ed25519,
        KeyAlgorithm::MlDsa87P384 => SignatureAlgorithm::MlDsa87P384,
        KeyAlgorithm::SkEd25519 => SignatureAlgorithm::SkEd25519,
        KeyAlgorithm::SkEcdsaP256 => SignatureAlgorithm::SkEcdsaP256,
        KeyAlgorithm::Unknown(name) => SignatureAlgorithm::Unknown(name),
        other => {
            return Err(Error::UnsupportedAlgorithm(format!("public key algorithm {other}")));
        }
    };
    if signature.plain() != expected {
        return Err(Error::UnsupportedAlgorithm(format!("{key} with {signature}")));
    }
    if !key.is_certificate() && signature.is_certificate() {
        return Err(Error::UnsupportedAlgorithm(format!("{key} with {signature}")));
    }
    Ok(())
}

/// Validates that the signature algorithm returned by the agent matches the
/// key and the RSA flags that were requested.
pub(crate) fn validate_algorithm(
    key: &KeyAlgorithm,
    flags: u32,
    signature: &SignatureAlgorithm,
    allow_mismatch: bool,
) -> Result<(), Error> {
    if allow_mismatch {
        return Ok(());
    }

    let expected = if key.is_rsa() {
        match (key.is_certificate(), flags) {
            (false, crate::protocol::SSH_AGENT_RSA_SHA2_256) => SignatureAlgorithm::RsaSha256,
            (false, crate::protocol::SSH_AGENT_RSA_SHA2_512) => SignatureAlgorithm::RsaSha512,
            (false, 0) => SignatureAlgorithm::SshRsa,
            (true, crate::protocol::SSH_AGENT_RSA_SHA2_256) => SignatureAlgorithm::RsaSha256Cert,
            (true, crate::protocol::SSH_AGENT_RSA_SHA2_512) => SignatureAlgorithm::RsaSha512Cert,
            (true, 0) => SignatureAlgorithm::SshRsaCert,
            _ => {
                return Err(Error::InvalidInput("invalid RSA signature flags"));
            }
        }
    } else {
        let plain = key.plain();
        match plain {
            KeyAlgorithm::Ed25519 => SignatureAlgorithm::Ed25519,
            KeyAlgorithm::Ed448 => SignatureAlgorithm::Ed448,
            KeyAlgorithm::EcdsaP256 => SignatureAlgorithm::EcdsaP256,
            KeyAlgorithm::EcdsaP384 => SignatureAlgorithm::EcdsaP384,
            KeyAlgorithm::EcdsaP521 => SignatureAlgorithm::EcdsaP521,
            KeyAlgorithm::MlDsa44 => SignatureAlgorithm::MlDsa44,
            KeyAlgorithm::MlDsa65 => SignatureAlgorithm::MlDsa65,
            KeyAlgorithm::MlDsa87 => SignatureAlgorithm::MlDsa87,
            KeyAlgorithm::MlDsa44Ed25519 => SignatureAlgorithm::MlDsa44Ed25519,
            KeyAlgorithm::MlDsa87P384 => SignatureAlgorithm::MlDsa87P384,
            KeyAlgorithm::SkEd25519 => SignatureAlgorithm::SkEd25519,
            KeyAlgorithm::SkEcdsaP256 => SignatureAlgorithm::SkEcdsaP256,
            KeyAlgorithm::Unknown(name) => SignatureAlgorithm::Unknown(name),
            _ => {
                return Err(Error::UnsupportedAlgorithm(format!("public key algorithm {key}")));
            }
        }
    };

    let matches = signature == &expected
        || (key.is_certificate() && !key.is_rsa() && signature == &expected.clone().into_certificate())
        || (key.is_rsa() && key.is_certificate() && signature == &expected.clone().into_plain_rsa());
    if matches {
        Ok(())
    } else {
        Err(Error::AlgorithmMismatch {
            expected: expected_name(&expected),
            returned: String::from(signature.as_str()),
        })
    }
}

impl SignatureAlgorithm {
    fn into_certificate(self) -> Self {
        match self {
            Self::Ed25519 => Self::Ed25519Cert,
            Self::Ed448 => Self::Ed448Cert,
            Self::EcdsaP256 => Self::EcdsaP256Cert,
            Self::EcdsaP384 => Self::EcdsaP384Cert,
            Self::EcdsaP521 => Self::EcdsaP521Cert,
            Self::MlDsa44 => Self::MlDsa44Cert,
            Self::MlDsa65 => Self::MlDsa65Cert,
            Self::MlDsa87 => Self::MlDsa87Cert,
            Self::MlDsa44Ed25519 => Self::MlDsa44Ed25519Cert,
            Self::MlDsa87P384 => Self::MlDsa87P384Cert,
            Self::SkEd25519 => Self::SkEd25519Cert,
            Self::SkEcdsaP256 => Self::SkEcdsaP256Cert,
            other => other,
        }
    }

    fn into_plain_rsa(self) -> Self {
        match self {
            Self::SshRsaCert => Self::SshRsa,
            Self::RsaSha256Cert => Self::RsaSha256,
            Self::RsaSha512Cert => Self::RsaSha512,
            other => other,
        }
    }
}

fn has_cert_suffix(name: &str) -> bool {
    strip_cert_suffix(name).is_some()
}

fn strip_cert_suffix(name: &str) -> Option<&str> {
    name.strip_suffix("-cert-v01@openssh.com")
        .or_else(|| name.strip_suffix("-cert"))
}

fn expected_name(algorithm: &SignatureAlgorithm) -> String {
    match algorithm {
        SignatureAlgorithm::SshRsa => String::from("ssh-rsa"),
        SignatureAlgorithm::SshRsaCert => String::from("ssh-rsa-cert-v01@openssh.com"),
        SignatureAlgorithm::RsaSha256 => String::from("rsa-sha2-256"),
        SignatureAlgorithm::RsaSha256Cert => String::from("rsa-sha2-256-cert-v01@openssh.com"),
        SignatureAlgorithm::RsaSha512 => String::from("rsa-sha2-512"),
        SignatureAlgorithm::RsaSha512Cert => String::from("rsa-sha2-512-cert-v01@openssh.com"),
        SignatureAlgorithm::Ed25519 => String::from("ssh-ed25519"),
        SignatureAlgorithm::Ed25519Cert => String::from("ssh-ed25519-cert-v01@openssh.com"),
        SignatureAlgorithm::Ed448 => String::from("ssh-ed448"),
        SignatureAlgorithm::Ed448Cert => String::from("ssh-ed448-cert-v01@openssh.com"),
        SignatureAlgorithm::MlDsa44 => String::from("ssh-mldsa-44"),
        SignatureAlgorithm::MlDsa44Cert => String::from("ssh-mldsa-44-cert-v01@openssh.com"),
        SignatureAlgorithm::MlDsa65 => String::from("ssh-mldsa-65"),
        SignatureAlgorithm::MlDsa65Cert => String::from("ssh-mldsa-65-cert-v01@openssh.com"),
        SignatureAlgorithm::MlDsa87 => String::from("ssh-mldsa-87"),
        SignatureAlgorithm::MlDsa87Cert => String::from("ssh-mldsa-87-cert-v01@openssh.com"),
        SignatureAlgorithm::MlDsa44Ed25519 => String::from("ssh-mldsa44-ed25519"),
        SignatureAlgorithm::MlDsa44Ed25519Cert => String::from("ssh-mldsa44-ed25519-cert"),
        SignatureAlgorithm::MlDsa87P384 => String::from("ssh-mldsa87-p384"),
        SignatureAlgorithm::MlDsa87P384Cert => String::from("ssh-mldsa87-p384-cert"),
        SignatureAlgorithm::EcdsaP256 => String::from("ecdsa-sha2-nistp256"),
        SignatureAlgorithm::EcdsaP256Cert => String::from("ecdsa-sha2-nistp256-cert-v01@openssh.com"),
        SignatureAlgorithm::EcdsaP384 => String::from("ecdsa-sha2-nistp384"),
        SignatureAlgorithm::EcdsaP384Cert => String::from("ecdsa-sha2-nistp384-cert-v01@openssh.com"),
        SignatureAlgorithm::EcdsaP521 => String::from("ecdsa-sha2-nistp521"),
        SignatureAlgorithm::EcdsaP521Cert => String::from("ecdsa-sha2-nistp521-cert-v01@openssh.com"),
        SignatureAlgorithm::SkEd25519 => String::from("sk-ssh-ed25519@openssh.com"),
        SignatureAlgorithm::SkEd25519Cert => String::from("sk-ssh-ed25519-cert-v01@openssh.com"),
        SignatureAlgorithm::SkEcdsaP256 => String::from("sk-ecdsa-sha2-nistp256@openssh.com"),
        SignatureAlgorithm::SkEcdsaP256Cert => String::from("sk-ecdsa-sha2-nistp256-cert-v01@openssh.com"),
        SignatureAlgorithm::Unknown(name) => name.clone(),
    }
}

/// Parses an `SSH_AGENT_SIGN_RESPONSE` body.
pub(crate) fn parse_sign_response(body: &[u8]) -> Result<Signature, ProtocolError> {
    let mut reader = Reader::new(body);
    let signature = reader.read_string()?;
    reader.finish()?;
    Signature::from_ssh_blob(signature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{identity::Identity, protocol::encode_string};

    fn signature_blob(algorithm: &str, signature: &[u8], trailing: &[u8]) -> Vec<u8> {
        let mut blob = Vec::new();
        encode_string(&mut blob, algorithm.as_bytes()).unwrap();
        encode_string(&mut blob, signature).unwrap();
        blob.extend_from_slice(trailing);
        blob
    }

    fn key_blob(algorithm: &str, fields: &[&[u8]]) -> Vec<u8> {
        let mut blob = Vec::new();
        encode_string(&mut blob, algorithm.as_bytes()).unwrap();
        for field in fields {
            encode_string(&mut blob, field).unwrap();
        }
        blob
    }

    #[test]
    fn parses_ed25519_signature() {
        let blob = signature_blob("ssh-ed25519", &[7; 64], &[]);
        let signature = Signature::from_ssh_blob(&blob).unwrap();
        assert_eq!(signature.algorithm(), &SignatureAlgorithm::Ed25519);
        assert_eq!(signature.as_bytes(), &[7; 64]);
        assert_eq!(signature.as_ssh_blob(), blob);
    }

    #[test]
    fn preserves_fido_trailing_fields() {
        let blob = signature_blob("sk-ssh-ed25519@openssh.com", &[7; 64], &[1, 0, 0, 0, 9]);
        let signature = Signature::from_ssh_blob(&blob).unwrap();
        assert_eq!(signature.sk_flags(), Some(1));
        assert_eq!(signature.sk_counter(), Some(9));
    }

    #[test]
    fn rejects_empty_signature() {
        let blob = signature_blob("ssh-ed25519", &[], &[]);
        assert_eq!(Signature::from_ssh_blob(&blob), Err(ProtocolError::InvalidSignature));
    }

    #[test]
    fn rejects_trailing_fields_for_plain_signature() {
        let blob = signature_blob("ssh-ed25519", &[7; 64], &[0]);
        assert_eq!(Signature::from_ssh_blob(&blob), Err(ProtocolError::TrailingBytes));
    }

    #[test]
    fn validates_rsa_flags() {
        let key = KeyAlgorithm::Rsa;
        assert!(
            validate_algorithm(
                &key,
                crate::protocol::SSH_AGENT_RSA_SHA2_512,
                &SignatureAlgorithm::RsaSha512,
                false
            )
            .is_ok()
        );
        assert!(
            validate_algorithm(
                &key,
                crate::protocol::SSH_AGENT_RSA_SHA2_512,
                &SignatureAlgorithm::SshRsa,
                false
            )
            .is_err()
        );
        assert!(
            validate_algorithm(
                &KeyAlgorithm::RsaCert,
                crate::protocol::SSH_AGENT_RSA_SHA2_512,
                &SignatureAlgorithm::RsaSha512,
                false
            )
            .is_ok()
        );
        assert!(
            validate_algorithm(
                &KeyAlgorithm::RsaCert,
                crate::protocol::SSH_AGENT_RSA_SHA2_512,
                &SignatureAlgorithm::RsaSha512Cert,
                false
            )
            .is_ok()
        );
        assert!(
            validate_algorithm(
                &KeyAlgorithm::RsaCert,
                crate::protocol::SSH_AGENT_RSA_SHA2_512,
                &SignatureAlgorithm::SshRsa,
                false
            )
            .is_err()
        );
    }

    #[test]
    fn validates_certificate_alias() {
        assert!(validate_algorithm(&KeyAlgorithm::Ed25519Cert, 0, &SignatureAlgorithm::Ed25519, false).is_ok());
        assert!(validate_algorithm(&KeyAlgorithm::Ed25519Cert, 0, &SignatureAlgorithm::Ed25519Cert, false).is_ok());
    }

    #[test]
    fn verifies_ed25519_signature() {
        let secret = crypto::curve25519::ed25519::SecretKey::from_bytes(&[7u8; 32]);
        let public = secret.public_key();
        let data = b"hello, agent";
        let signature = secret.sign(data);
        let mut key = Vec::new();
        encode_string(&mut key, b"ssh-ed25519").unwrap();
        encode_string(&mut key, &public.to_bytes()).unwrap();
        let identity = Identity::new(key, Vec::new()).unwrap();
        let ssh_signature = Signature::from_ssh_blob(&signature_blob("ssh-ed25519", &signature, &[])).unwrap();
        ssh_signature.verify(&identity, data).unwrap();
        assert!(ssh_signature.verify(&identity, b"different").is_err());
    }

    #[test]
    fn verifies_ed448_signature() {
        let secret = crypto::curve448::ed448::SecretKey::from_bytes(&[7u8; 57]);
        let public = secret.public_key();
        let data = b"ed448 data";
        let signature = secret.sign(data);
        let identity = Identity::new(key_blob("ssh-ed448", &[&public.to_bytes()]), Vec::new()).unwrap();
        let ssh_signature = Signature::from_ssh_blob(&signature_blob("ssh-ed448", &signature, &[])).unwrap();
        ssh_signature.verify(&identity, data).unwrap();
        assert!(ssh_signature.verify(&identity, b"different").is_err());
    }

    #[test]
    fn verifies_mldsa44_signature() {
        let secret = crypto::mldsa::MlDsa44SecretKey::new(&[7u8; 32]);
        let public = secret.public_key();
        let data = b"mldsa data";
        let signature = secret.sign_derand(data, &[], &[0u8; 32]).unwrap();
        let identity = Identity::new(key_blob("ssh-mldsa-44", &[&public.to_bytes()]), Vec::new()).unwrap();
        let ssh_signature = Signature::from_ssh_blob(&signature_blob("ssh-mldsa-44", &signature, &[])).unwrap();
        ssh_signature.verify(&identity, data).unwrap();
        assert!(ssh_signature.verify(&identity, b"different").is_err());
    }

    #[test]
    fn verifies_mldsa44_certificate_signature() {
        let secret = crypto::mldsa::MlDsa44SecretKey::new(&[8u8; 32]);
        let public = secret.public_key();
        let data = b"mldsa certificate data";
        let signature = secret.sign_derand(data, &[], &[0u8; 32]).unwrap();
        let identity = Identity::new(
            key_blob("ssh-mldsa-44-cert-v01@openssh.com", &[b"nonce", &public.to_bytes()]),
            Vec::new(),
        )
        .unwrap();
        let ssh_signature = Signature::from_ssh_blob(&signature_blob("ssh-mldsa-44", &signature, &[])).unwrap();
        ssh_signature.verify(&identity, data).unwrap();
    }

    #[test]
    fn verifies_mldsa87_signature() {
        let secret = crypto::mldsa::MlDsa87SecretKey::new(&[7u8; 32]);
        let public = secret.public_key();
        let data = b"mldsa87 data";
        let signature = secret.sign_derand(data, &[], &[0u8; 32]).unwrap();
        let identity = Identity::new(key_blob("ssh-mldsa-87", &[&public.to_bytes()]), Vec::new()).unwrap();
        let ssh_signature = Signature::from_ssh_blob(&signature_blob("ssh-mldsa-87", &signature, &[])).unwrap();
        ssh_signature.verify(&identity, data).unwrap();
        assert!(ssh_signature.verify(&identity, b"different").is_err());
    }

    #[test]
    fn verifies_mldsa44_ed25519_signature() {
        let secret = crypto::mldsa::MlDsa44Ed25519Sha512SecretKey::from_seeds(&[7u8; 32], &[9u8; 32]);
        let public = secret.public_key();
        let data = b"composite data";
        let signature = secret.sign_derand(data, &[], &[0u8; 32]).unwrap();
        let identity = Identity::new(key_blob("ssh-mldsa44-ed25519", &[&public.to_bytes()]), Vec::new()).unwrap();
        let ssh_signature = Signature::from_ssh_blob(&signature_blob("ssh-mldsa44-ed25519", &signature, &[])).unwrap();
        ssh_signature.verify(&identity, data).unwrap();
        assert!(ssh_signature.verify(&identity, b"different").is_err());
    }

    #[test]
    fn verifies_mldsa87_p384_signature() {
        let secret = crypto::mldsa::MlDsa87EcdsaP384Sha512SecretKey::from_seeds(&[7u8; 32], &[9u8; 48]).unwrap();
        let public = secret.public_key();
        let data = b"composite p384 data";
        let signature = secret.sign_derand(data, &[], &[0u8; 32]).unwrap();
        let (mldsa_signature, ecdsa_der) = signature.to_parts();
        let (r, s) = der_signature_rs(ecdsa_der);

        let public = public.to_bytes();
        let mut public_inner = Vec::new();
        public_inner.extend_from_slice(&public[..crypto::mldsa::ML_DSA_87_PUBLIC_KEY_SIZE]);
        encode_string(&mut public_inner, &public[crypto::mldsa::ML_DSA_87_PUBLIC_KEY_SIZE..]).unwrap();

        let mut signature_inner = Vec::new();
        signature_inner.extend_from_slice(mldsa_signature);
        encode_string(&mut signature_inner, &mpint(r)).unwrap();
        encode_string(&mut signature_inner, &mpint(s)).unwrap();

        let identity = Identity::new(key_blob("ssh-mldsa87-p384", &[&public_inner]), Vec::new()).unwrap();
        let ssh_signature =
            Signature::from_ssh_blob(&signature_blob("ssh-mldsa87-p384", &signature_inner, &[])).unwrap();
        ssh_signature.verify(&identity, data).unwrap();
        assert!(ssh_signature.verify(&identity, b"different").is_err());
    }

    #[test]
    fn verifies_fido_ed25519_signature() {
        let secret = crypto::curve25519::ed25519::SecretKey::from_bytes(&[7u8; 32]);
        let public = secret.public_key();
        let data = b"fido data";
        let signature = secret.sign(data);
        let identity = Identity::new(
            key_blob("sk-ssh-ed25519@openssh.com", &[b"ssh:", &public.to_bytes()]),
            Vec::new(),
        )
        .unwrap();
        let ssh_signature =
            Signature::from_ssh_blob(&signature_blob("sk-ssh-ed25519@openssh.com", &signature, &[1, 0, 0, 0, 9]))
                .unwrap();
        ssh_signature.verify(&identity, data).unwrap();
        assert_eq!(ssh_signature.sk_flags(), Some(1));
        assert_eq!(ssh_signature.sk_counter(), Some(9));
    }

    #[test]
    fn verifies_fido_ecdsa_signature() {
        let secret = crypto::p256::SecretKey::from_bytes(&[7u8; 32]).unwrap();
        let public = secret.public_key();
        let data = b"fido ecdsa data";
        let signature = secret.sign(data).unwrap();
        let mut inner = Vec::new();
        encode_string(&mut inner, &mpint(&signature[..32])).unwrap();
        encode_string(&mut inner, &mpint(&signature[32..])).unwrap();
        let identity = Identity::new(
            key_blob(
                "sk-ecdsa-sha2-nistp256@openssh.com",
                &[b"ssh:", b"nistp256", &public.to_bytes()],
            ),
            Vec::new(),
        )
        .unwrap();
        let ssh_signature =
            Signature::from_ssh_blob(&signature_blob("sk-ecdsa-sha2-nistp256@openssh.com", &inner, &[1, 0, 0, 0, 9]))
                .unwrap();
        ssh_signature.verify(&identity, data).unwrap();
        assert!(ssh_signature.verify(&identity, b"different").is_err());
    }

    #[test]
    fn verifies_ed25519_certificate_signature() {
        let secret = crypto::curve25519::ed25519::SecretKey::from_bytes(&[9u8; 32]);
        let public = secret.public_key();
        let data = b"certificate data";
        let signature = secret.sign(data);

        let mut key = Vec::new();
        encode_string(&mut key, b"ssh-ed25519-cert-v01@openssh.com").unwrap();
        encode_string(&mut key, b"nonce").unwrap();
        encode_string(&mut key, &public.to_bytes()).unwrap();
        let identity = Identity::new(key, Vec::new()).unwrap();
        let ssh_signature = Signature::from_ssh_blob(&signature_blob("ssh-ed25519", &signature, &[])).unwrap();
        ssh_signature.verify(&identity, data).unwrap();
    }

    fn der_length(der: &[u8], position: &mut usize) -> usize {
        let byte = der[*position];
        *position += 1;
        if byte & 0x80 == 0 {
            byte as usize
        } else {
            let bytes = (byte & 0x7f) as usize;
            let mut length = 0usize;
            for _ in 0..bytes {
                length = (length << 8) | der[*position] as usize;
                *position += 1;
            }
            length
        }
    }

    fn der_integer<'a>(der: &'a [u8], position: &mut usize) -> &'a [u8] {
        assert_eq!(der[*position], 0x02);
        *position += 1;
        let length = der_length(der, position);
        let end = *position + length;
        let value = &der[*position..end];
        *position = end;
        value
    }

    fn der_signature_rs(der: &[u8]) -> (&[u8], &[u8]) {
        assert_eq!(der[0], 0x30);
        let mut position = 1;
        let length = der_length(der, &mut position);
        assert_eq!(position + length, der.len());
        let r = der_integer(der, &mut position);
        let s = der_integer(der, &mut position);
        assert_eq!(position, der.len());
        (r, s)
    }

    fn mpint(mut value: &[u8]) -> Vec<u8> {
        while value.len() > 1 && value[0] == 0 {
            value = &value[1..];
        }
        let mut encoded = Vec::new();
        if value.first().is_some_and(|byte| byte & 0x80 != 0) {
            encoded.push(0);
        }
        encoded.extend_from_slice(value);
        encoded
    }

    #[test]
    fn verifies_ecdsa_p256_signature() {
        let secret = crypto::p256::SecretKey::from_bytes(&[7u8; 32]).unwrap();
        let public = secret.public_key();
        let data = b"ecdsa data";
        let signature = secret.sign(data).unwrap();

        let mut key = Vec::new();
        encode_string(&mut key, b"ecdsa-sha2-nistp256").unwrap();
        encode_string(&mut key, b"nistp256").unwrap();
        encode_string(&mut key, &public.to_bytes()).unwrap();
        let identity = Identity::new(key, Vec::new()).unwrap();

        let mut inner = Vec::new();
        encode_string(&mut inner, &mpint(&signature[..32])).unwrap();
        encode_string(&mut inner, &mpint(&signature[32..])).unwrap();
        let ssh_signature = Signature::from_ssh_blob(&signature_blob("ecdsa-sha2-nistp256", &inner, &[])).unwrap();
        ssh_signature.verify(&identity, data).unwrap();
        assert!(ssh_signature.verify(&identity, b"different").is_err());
    }
}
