//! Public identities returned by an SSH agent.

use alloc::{format, string::String, vec::Vec};
use core::fmt;

use base64::{Alphabet, encode};
use crypto::{Hasher, sha2::Sha256};

use crate::{
    error::ProtocolError,
    protocol::{MAX_ALGORITHM_NAME_LEN, Reader, algorithm_string},
};

/// The algorithm of a public key stored in an SSH agent.
///
/// The agent protocol is extensible, so unknown and future algorithms are
/// preserved in [`KeyAlgorithm::Unknown`] instead of being rejected. This lets
/// callers list and sign with post-quantum or vendor-specific keys even when
/// this crate does not know their structure.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum KeyAlgorithm {
    /// `ssh-rsa`.
    Rsa,
    /// `ssh-rsa-cert-v01@openssh.com`.
    RsaCert,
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

impl KeyAlgorithm {
    /// Maps a wire algorithm name to a [`KeyAlgorithm`].
    #[must_use]
    pub fn from_name(name: &str) -> Self {
        match name {
            "ssh-rsa" => Self::Rsa,
            "ssh-rsa-cert-v01@openssh.com" => Self::RsaCert,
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
            Self::Rsa => "ssh-rsa",
            Self::RsaCert => "ssh-rsa-cert-v01@openssh.com",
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

    /// Returns `true` for OpenSSH certificate key types.
    #[must_use]
    pub fn is_certificate(&self) -> bool {
        match self {
            Self::RsaCert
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

    /// Returns `true` for RSA keys, including RSA certificates.
    #[must_use]
    pub fn is_rsa(&self) -> bool {
        matches!(self, Self::Rsa | Self::RsaCert)
    }

    /// Returns `true` for FIDO/U2F security-key algorithms.
    #[must_use]
    pub fn is_security_key(&self) -> bool {
        match self {
            Self::SkEd25519 | Self::SkEd25519Cert | Self::SkEcdsaP256 | Self::SkEcdsaP256Cert => true,
            Self::Unknown(name) => name.starts_with("sk-") || name.starts_with("webauthn-sk-"),
            _ => false,
        }
    }

    /// Returns the plain key algorithm, stripping a certificate suffix.
    #[must_use]
    pub fn plain(&self) -> Self {
        match self {
            Self::RsaCert => Self::Rsa,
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

impl fmt::Display for KeyAlgorithm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn has_cert_suffix(name: &str) -> bool {
    strip_cert_suffix(name).is_some()
}

fn strip_cert_suffix(name: &str) -> Option<&str> {
    name.strip_suffix("-cert-v01@openssh.com")
        .or_else(|| name.strip_suffix("-cert"))
}

/// A public identity advertised by an SSH agent.
///
/// The private key never leaves the agent. The identity contains the public
/// key blob and the agent-supplied comment.
#[derive(Clone, PartialEq, Eq)]
pub struct Identity {
    key_blob: Vec<u8>,
    algorithm: KeyAlgorithm,
    comment: Vec<u8>,
}

impl Identity {
    /// Builds an identity from a public key blob and a comment.
    ///
    /// # Errors
    ///
    /// Returns [`ProtocolError`] if the key blob does not start with a valid,
    /// bounded SSH algorithm name.
    pub fn new(key_blob: Vec<u8>, comment: Vec<u8>) -> Result<Self, ProtocolError> {
        let algorithm = parse_key_algorithm(&key_blob)?;
        Ok(Self {
            key_blob,
            algorithm,
            comment,
        })
    }

    /// Returns the exact public key blob that the agent expects in a sign
    /// request.
    #[must_use]
    pub fn key_blob(&self) -> &[u8] {
        &self.key_blob
    }

    /// Returns the key algorithm.
    #[must_use]
    pub fn algorithm(&self) -> &KeyAlgorithm {
        &self.algorithm
    }

    /// Returns the agent-supplied comment as raw bytes.
    ///
    /// The protocol calls this field a string, but it is not guaranteed to be
    /// UTF-8. Use [`Self::comment_str`] or [`Self::comment_lossy`] when a
    /// textual representation is needed.
    #[must_use]
    pub fn comment(&self) -> &[u8] {
        &self.comment
    }

    /// Returns the comment as UTF-8, or `None` if it is not valid UTF-8.
    #[must_use]
    pub fn comment_str(&self) -> Option<&str> {
        core::str::from_utf8(&self.comment).ok()
    }

    /// Returns the comment with invalid UTF-8 replaced.
    #[must_use]
    pub fn comment_lossy(&self) -> alloc::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.comment)
    }

    /// Returns `true` when this identity is an OpenSSH certificate.
    #[must_use]
    pub fn is_certificate(&self) -> bool {
        self.algorithm.is_certificate()
    }

    /// Computes the OpenSSH SHA-256 fingerprint of the key blob.
    #[must_use]
    pub fn fingerprint_sha256(&self) -> [u8; 32] {
        let digest = Sha256::hash(&self.key_blob);
        let mut fingerprint = [0u8; 32];
        fingerprint.copy_from_slice(digest.as_ref());
        fingerprint
    }

    /// Returns the OpenSSH-style fingerprint, for example
    /// `SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU`.
    #[must_use]
    pub fn fingerprint_openssh(&self) -> String {
        format!("SHA256:{}", encode(self.fingerprint_sha256(), Alphabet::StandardNoPadding))
    }

    /// Returns the identity in `authorized_keys` form: algorithm, base64 key
    /// blob, and comment.
    ///
    /// This is intended for display and configuration output, not for
    /// authentication decisions.
    #[must_use]
    pub fn to_openssh(&self) -> String {
        let key = encode(&self.key_blob, Alphabet::StandardNoPadding);
        let comment = self.comment_lossy();
        if comment.is_empty() {
            format!("{} {}", self.algorithm, key)
        } else {
            format!("{} {} {}", self.algorithm, key, comment)
        }
    }
}

impl fmt::Debug for Identity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Identity")
            .field("algorithm", &self.algorithm)
            .field("key_blob_len", &self.key_blob.len())
            .field("comment_len", &self.comment.len())
            .finish()
    }
}

pub(crate) fn parse_key_algorithm(key_blob: &[u8]) -> Result<KeyAlgorithm, ProtocolError> {
    let mut reader = Reader::new(key_blob);
    let name = reader.read_string()?;
    let name = algorithm_string(name)?;
    if name.len() > MAX_ALGORITHM_NAME_LEN {
        return Err(ProtocolError::AlgorithmTooLong);
    }
    Ok(KeyAlgorithm::from_name(&name))
}

/// Parses an `SSH_AGENT_IDENTITIES_ANSWER` body.
///
/// The body starts after the message type byte. `max_identities` bounds the
/// number of entries; the parser additionally rejects counts that cannot fit
/// in the remaining bytes before allocating.
pub(crate) fn parse_identities(body: &[u8], max_identities: usize) -> Result<Vec<Identity>, ProtocolError> {
    let mut reader = Reader::new(body);
    let count = reader.read_u32()? as usize;

    // Each identity needs at least two empty strings: 4 + 4 bytes.
    let by_bytes = reader.remaining() / 8;
    let limit = max_identities.min(by_bytes);
    if count > limit {
        return Err(ProtocolError::TooManyIdentities(count));
    }

    let mut identities = Vec::with_capacity(count);
    for _ in 0..count {
        let key_blob = reader.read_string()?;
        let comment = reader.read_string()?;
        identities.push(Identity::new(key_blob.to_vec(), comment.to_vec())?);
    }
    reader.finish()?;
    Ok(identities)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::encode_string;

    fn key_blob(algorithm: &str, tail: &[u8]) -> Vec<u8> {
        let mut blob = Vec::new();
        encode_string(&mut blob, algorithm.as_bytes()).unwrap();
        blob.extend_from_slice(tail);
        blob
    }

    #[test]
    fn parses_known_and_unknown_algorithms() {
        assert_eq!(
            parse_key_algorithm(&key_blob("ssh-ed25519", &[0; 32])).unwrap(),
            KeyAlgorithm::Ed25519
        );
        assert_eq!(parse_key_algorithm(&key_blob("ssh-rsa", &[])).unwrap(), KeyAlgorithm::Rsa);
        assert_eq!(
            parse_key_algorithm(&key_blob("ml-dsa-44", &[])).unwrap(),
            KeyAlgorithm::Unknown(String::from("ml-dsa-44"))
        );
    }

    #[test]
    fn certificate_plain_key_roundtrips() {
        assert_eq!(KeyAlgorithm::RsaCert.plain(), KeyAlgorithm::Rsa);
        assert_eq!(KeyAlgorithm::Ed25519Cert.plain(), KeyAlgorithm::Ed25519);
        assert_eq!(KeyAlgorithm::EcdsaP521Cert.plain(), KeyAlgorithm::EcdsaP521);
    }

    #[test]
    fn parses_post_quantum_algorithm_names() {
        assert_eq!(KeyAlgorithm::from_name("ssh-ed448"), KeyAlgorithm::Ed448);
        assert_eq!(KeyAlgorithm::from_name("ssh-mldsa-44"), KeyAlgorithm::MlDsa44);
        assert_eq!(KeyAlgorithm::from_name("ssh-mldsa-65"), KeyAlgorithm::MlDsa65);
        assert_eq!(KeyAlgorithm::from_name("ssh-mldsa-87"), KeyAlgorithm::MlDsa87);
        assert_eq!(KeyAlgorithm::from_name("ssh-mldsa44-ed25519"), KeyAlgorithm::MlDsa44Ed25519);
        assert_eq!(KeyAlgorithm::from_name("ssh-mldsa87-p384"), KeyAlgorithm::MlDsa87P384);
        assert_eq!(
            KeyAlgorithm::from_name("ssh-mldsa44-ed25519-cert"),
            KeyAlgorithm::MlDsa44Ed25519Cert
        );
        assert_eq!(KeyAlgorithm::from_name("ssh-mldsa87-p384-cert"), KeyAlgorithm::MlDsa87P384Cert);
        assert!(KeyAlgorithm::from_name("ssh-mldsa44-ed25519-cert").is_certificate());
        assert_eq!(
            KeyAlgorithm::from_name("ssh-mldsa44-ed25519-cert").plain(),
            KeyAlgorithm::MlDsa44Ed25519
        );
    }

    #[test]
    fn accepts_non_utf8_comments() {
        let mut body = Vec::new();
        body.extend_from_slice(&1u32.to_be_bytes());
        encode_string(&mut body, &key_blob("ssh-ed25519", &[0; 32])).unwrap();
        encode_string(&mut body, &[0xff, 0xfe]).unwrap();
        let identities = parse_identities(&body, 2048).unwrap();
        assert_eq!(identities.len(), 1);
        assert_eq!(identities[0].comment(), &[0xff, 0xfe]);
        assert!(identities[0].comment_str().is_none());
    }

    #[test]
    fn rejects_huge_identity_count_before_allocating() {
        let mut body = Vec::new();
        body.extend_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(
            parse_identities(&body, 2048),
            Err(ProtocolError::TooManyIdentities(u32::MAX as usize))
        );
    }

    #[test]
    fn rejects_truncated_identity_fields() {
        let mut body = Vec::new();
        body.extend_from_slice(&1u32.to_be_bytes());
        encode_string(&mut body, &key_blob("ssh-ed25519", &[0; 32])).unwrap();
        body.extend_from_slice(&5u32.to_be_bytes());
        assert_eq!(parse_identities(&body, 2048), Err(ProtocolError::InvalidStringLength));
    }

    #[test]
    fn fingerprint_is_sha256_of_key_blob() {
        let identity = Identity::new(key_blob("ssh-ed25519", &[7; 32]), Vec::new()).unwrap();
        let expected = Sha256::hash(identity.key_blob());
        assert_eq!(identity.fingerprint_sha256(), expected.as_ref());
        assert!(identity.fingerprint_openssh().starts_with("SHA256:"));
    }
}
