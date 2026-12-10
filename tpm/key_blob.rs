//! Opaque key blobs for loading TPM keys transiently.

use crate::{
    Error, PublicKey, Result,
    protocol::{self, Reader, Writer},
};

const MAGIC: &[u8; 8] = b"STDXTPK\0";
const VERSION: u8 = 1;

/// The hierarchy that protects a [`KeyBlob`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyParent {
    /// The owner-hierarchy storage primary.
    Owner,
    /// The endorsement-hierarchy storage primary.
    ///
    /// Reserved for future use; this crate currently creates key blobs only
    /// under the owner hierarchy.
    Endorsement,
}

impl KeyParent {
    fn as_u8(self) -> u8 {
        match self {
            Self::Owner => 0,
            Self::Endorsement => 1,
        }
    }

    fn from_u8(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::Owner),
            1 => Ok(Self::Endorsement),
            _ => Err(Error::Protocol("unknown key blob parent")),
        }
    }
}

/// A TPM key stored outside the TPM.
///
/// The blob contains the TPM-protected public and private areas. It does **not**
/// contain the key's authorization value; pass that separately when loading or
/// using the key. The blob is tied to the TPM's parent seed: `TPM2_Clear`, a
/// firmware update, or another TPM makes it unusable.
#[derive(Clone, Debug)]
pub struct KeyBlob {
    pub(crate) parent: KeyParent,
    pub(crate) public: Vec<u8>,
    pub(crate) private: Vec<u8>,
}

impl KeyBlob {
    /// The hierarchy that protects this blob.
    pub fn parent(&self) -> KeyParent {
        self.parent
    }

    /// The marshalled `TPMT_PUBLIC` of the key.
    pub fn public_area(&self) -> &[u8] {
        &self.public
    }

    /// Parses the public key stored in the blob.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Protocol`] if the blob does not contain a valid
    /// `TPMT_PUBLIC`, and [`Error::Unsupported`] for an unsupported key type.
    pub fn public_key(&self) -> Result<PublicKey> {
        PublicKey::from_protocol(&protocol::Public::parse(&self.public)?)
    }

    /// Serializes the blob to a stable, versioned byte format.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut writer = Writer::new();
        writer.bytes(MAGIC);
        writer.u8(VERSION);
        writer.u8(self.parent.as_u8());
        writer.u16(0);
        writer.tpm2b(&self.public)?;
        writer.tpm2b(&self.private)?;
        Ok(writer.into_vec())
    }

    /// Parses a blob produced by [`to_bytes`](Self::to_bytes).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Protocol`] for truncated, corrupted, or unknown-version
    /// blobs.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() > 64 * 1024 {
            return Err(Error::Protocol("key blob is too large"));
        }
        let mut reader = Reader::new(bytes);
        if reader.bytes(8)? != MAGIC {
            return Err(Error::Protocol("invalid key blob magic"));
        }
        if reader.u8()? != VERSION {
            return Err(Error::Protocol("unsupported key blob version"));
        }
        let parent = KeyParent::from_u8(reader.u8()?)?;
        let _reserved = reader.u16()?;
        let public = reader.tpm2b()?.to_vec();
        let private = reader.tpm2b()?.to_vec();
        reader.finish()?;
        Ok(Self {
            parent,
            public,
            private,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> KeyBlob {
        KeyBlob {
            parent: KeyParent::Owner,
            public: vec![1, 2, 3],
            private: vec![4, 5, 6],
        }
    }

    #[test]
    fn round_trip() {
        let blob = sample();
        let bytes = blob.to_bytes().unwrap();
        let parsed = KeyBlob::from_bytes(&bytes).unwrap();
        assert_eq!(parsed.parent(), KeyParent::Owner);
        assert_eq!(parsed.public, blob.public);
        assert_eq!(parsed.private, blob.private);
    }

    #[test]
    fn endorsement_parent_round_trips() {
        let mut blob = sample();
        blob.parent = KeyParent::Endorsement;
        let parsed = KeyBlob::from_bytes(&blob.to_bytes().unwrap()).unwrap();
        assert_eq!(parsed.parent(), KeyParent::Endorsement);
    }

    #[test]
    fn rejects_bad_magic_and_version() {
        let mut bytes = sample().to_bytes().unwrap();
        bytes[0] ^= 1;
        assert!(KeyBlob::from_bytes(&bytes).is_err());

        let mut bytes = sample().to_bytes().unwrap();
        bytes[8] = 2;
        assert!(KeyBlob::from_bytes(&bytes).is_err());
    }

    #[test]
    fn rejects_truncated_and_trailing_bytes() {
        let bytes = sample().to_bytes().unwrap();
        assert!(KeyBlob::from_bytes(&bytes[..bytes.len() - 1]).is_err());

        let mut extended = bytes;
        extended.push(0);
        assert!(KeyBlob::from_bytes(&extended).is_err());
    }

    #[test]
    fn public_key_is_parsed_from_the_public_area() {
        let mut template = protocol::Public::signing_template(
            protocol::TPM_ECC_NIST_P256,
            protocol::TPM_ALG_SHA256,
            protocol::TPM_ALG_SHA256,
        )
        .unwrap();
        if let protocol::PublicId::Ecc {
            x,
            y,
        } = &mut template.unique
        {
            *x = vec![1; 32];
            *y = vec![2; 32];
        }
        let public = template.to_bytes().unwrap();
        let blob = KeyBlob {
            parent: KeyParent::Owner,
            public: public.clone(),
            private: Vec::new(),
        };
        assert_eq!(blob.public_area(), public.as_slice());
        assert!(matches!(blob.public_key().unwrap(), PublicKey::EccP256 { .. }));
    }

    #[test]
    fn rejects_oversized_blobs() {
        let bytes = vec![0u8; 64 * 1024 + 1];
        assert!(KeyBlob::from_bytes(&bytes).is_err());
    }
}
