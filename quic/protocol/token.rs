//! Address-validation tokens and stateless-reset keys.

use alloc::vec::Vec;
use core::net::{IpAddr, SocketAddr};

use ::crypto::{Aead, aes::Aes128Gcm, hmac::Hmac, sha2::Sha256};

use crate::protocol::{cid::ConnectionId, random::RandomSource, version::Version};

/// Maximum length of an address-validation token.
pub const MAX_TOKEN_LEN: usize = 1024;

/// A key used to derive stateless-reset tokens.
#[derive(Clone)]
pub struct ResetKey {
    key: [u8; 32],
}

impl core::fmt::Debug for ResetKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("ResetKey(..)")
    }
}

impl ResetKey {
    /// Creates a key from raw bytes.
    pub const fn from_bytes(key: [u8; 32]) -> Self {
        Self {
            key,
        }
    }

    /// Creates a random key.
    pub fn new(rng: &mut dyn RandomSource) -> Result<Self, crate::protocol::random::RandomError> {
        let mut key = [0u8; 32];
        rng.fill(&mut key)?;
        Ok(Self {
            key,
        })
    }

    /// Derives the 16-byte stateless reset token for a connection ID.
    pub fn token(&self, cid: &ConnectionId) -> [u8; 16] {
        let tag = Hmac::<Sha256>::mac(&self.key, cid.as_bytes());
        let mut token = [0u8; 16];
        token.copy_from_slice(&tag.as_ref()[..16]);
        token
    }

    /// Verifies a stateless reset token in constant time.
    pub fn verify(&self, cid: &ConnectionId, token: &[u8]) -> bool {
        if token.len() != 16 {
            return false;
        }
        constant_time_eq::constant_time_eq(&self.token(cid), token)
    }
}

/// The kind of address-validation token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    /// A token returned in a Retry packet.
    Retry,
    /// A token returned in a NEW_TOKEN frame.
    NewToken,
}

/// Decoded contents of a validated token.
#[derive(Debug, Clone)]
pub struct Token {
    /// The QUIC version the token was issued for.
    pub version: Version,
    /// The token kind.
    pub kind: TokenKind,
    /// Issue time in microseconds.
    pub issued_at: u64,
    /// The address the token is bound to.
    pub address: SocketAddr,
    /// The original destination connection ID.
    pub original_destination_connection_id: ConnectionId,
    /// Per-token random bytes.
    pub nonce: [u8; 12],
}

/// A key used to seal and open address-validation tokens.
#[derive(Clone)]
pub struct TokenKey {
    key: [u8; 32],
}

impl core::fmt::Debug for TokenKey {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("TokenKey(..)")
    }
}

impl TokenKey {
    /// Creates a key from raw bytes.
    pub const fn from_bytes(key: [u8; 32]) -> Self {
        Self {
            key,
        }
    }

    /// Creates a random key.
    pub fn new(rng: &mut dyn RandomSource) -> Result<Self, crate::protocol::random::RandomError> {
        let mut key = [0u8; 32];
        rng.fill(&mut key)?;
        Ok(Self {
            key,
        })
    }

    /// Seals a token. Returns `None` if the encoded token would exceed
    /// [`MAX_TOKEN_LEN`].
    pub fn seal(
        &self,
        rng: &mut dyn RandomSource,
        version: Version,
        kind: TokenKind,
        issued_at: u64,
        address: SocketAddr,
        original_destination_connection_id: ConnectionId,
    ) -> Result<Option<Vec<u8>>, crate::protocol::random::RandomError> {
        let mut nonce = [0u8; 12];
        rng.fill(&mut nonce)?;
        let mut plaintext = Vec::with_capacity(68);
        plaintext.extend_from_slice(&version.to_u32().to_be_bytes());
        plaintext.push(match kind {
            TokenKind::Retry => 0,
            TokenKind::NewToken => 1,
        });
        plaintext.extend_from_slice(&issued_at.to_be_bytes());
        match address.ip() {
            IpAddr::V4(ip) => {
                plaintext.push(4);
                plaintext.extend_from_slice(&ip.octets());
            }
            IpAddr::V6(ip) => {
                plaintext.push(6);
                plaintext.extend_from_slice(&ip.octets());
            }
        }
        plaintext.extend_from_slice(&address.port().to_be_bytes());
        plaintext.push(original_destination_connection_id.len() as u8);
        plaintext.extend_from_slice(original_destination_connection_id.as_bytes());
        plaintext.extend_from_slice(&nonce);

        let key = self.aead_key();
        let mut ciphertext = plaintext;
        let tag = Aes128Gcm::new(&key)
            .encrypt_in_place(&mut ciphertext, &nonce, &[])
            .expect("AES-GCM encryption cannot fail for a bounded buffer");
        let mut token = Vec::with_capacity(12 + ciphertext.len() + 16);
        token.extend_from_slice(&nonce);
        token.extend_from_slice(&ciphertext);
        token.extend_from_slice(tag.as_ref());
        if token.len() > MAX_TOKEN_LEN {
            return Ok(None);
        }
        Ok(Some(token))
    }

    /// Opens and validates a token. Returns `None` for any malformed or
    /// unauthenticated token.
    pub fn open(&self, token: &[u8]) -> Option<Token> {
        if token.len() < 12 + 16 || token.len() > MAX_TOKEN_LEN {
            return None;
        }
        let (nonce, rest) = token.split_at(12);
        let (ciphertext, tag) = rest.split_at(rest.len().checked_sub(16)?);
        let key = self.aead_key();
        let mut plaintext = ciphertext.to_vec();
        Aes128Gcm::new(&key)
            .decrypt_in_place(&mut plaintext, nonce, &[], tag)
            .ok()?;
        let mut cursor = 0usize;
        let version = u32::from_be_bytes(plaintext.get(cursor..cursor + 4)?.try_into().ok()?);
        cursor += 4;
        let version = Version::from_u32(version)?;
        let kind = match *plaintext.get(cursor)? {
            0 => TokenKind::Retry,
            1 => TokenKind::NewToken,
            _ => return None,
        };
        cursor += 1;
        let issued_at = u64::from_be_bytes(plaintext.get(cursor..cursor + 8)?.try_into().ok()?);
        cursor += 8;
        let family = *plaintext.get(cursor)?;
        cursor += 1;
        let ip = match family {
            4 => {
                let octets: [u8; 4] = plaintext.get(cursor..cursor + 4)?.try_into().ok()?;
                cursor += 4;
                IpAddr::from(octets)
            }
            6 => {
                let octets: [u8; 16] = plaintext.get(cursor..cursor + 16)?.try_into().ok()?;
                cursor += 16;
                IpAddr::from(octets)
            }
            _ => return None,
        };
        let port = u16::from_be_bytes(plaintext.get(cursor..cursor + 2)?.try_into().ok()?);
        cursor += 2;
        let cid_len = *plaintext.get(cursor)? as usize;
        cursor += 1;
        if cid_len > crate::protocol::cid::MAX_CID_LEN {
            return None;
        }
        let original_destination_connection_id = ConnectionId::new(plaintext.get(cursor..cursor + cid_len)?)?;
        cursor += cid_len;
        let nonce_bytes: [u8; 12] = plaintext.get(cursor..cursor + 12)?.try_into().ok()?;
        cursor += 12;
        if cursor != plaintext.len() {
            return None;
        }
        Some(Token {
            version,
            kind,
            issued_at,
            address: SocketAddr::new(ip, port),
            original_destination_connection_id,
            nonce: nonce_bytes,
        })
    }

    fn aead_key(&self) -> [u8; 16] {
        let mut key = [0u8; 16];
        key.copy_from_slice(&self.key[..16]);
        key
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::random::TestRandom;

    #[test]
    fn token_round_trip() {
        let mut rng = TestRandom::new(7);
        let key = TokenKey::new(&mut rng).unwrap();
        let cid = ConnectionId::new(&[1, 2, 3, 4]).unwrap();
        let addr = "127.0.0.1:4433".parse().unwrap();
        for version in [Version::V1, Version::V2] {
            let token = key
                .seal(&mut rng, version, TokenKind::Retry, 123, addr, cid.clone())
                .unwrap()
                .unwrap();
            let opened = key.open(&token).unwrap();
            assert_eq!(opened.version, version);
            assert_eq!(opened.kind, TokenKind::Retry);
            assert_eq!(opened.address, addr);
            assert_eq!(opened.original_destination_connection_id, cid);
        }
    }

    #[test]
    fn tampered_token_is_rejected() {
        let mut rng = TestRandom::new(9);
        let key = TokenKey::new(&mut rng).unwrap();
        let cid = ConnectionId::new(&[1, 2, 3, 4]).unwrap();
        let addr = "127.0.0.1:4433".parse().unwrap();
        let mut token = key
            .seal(&mut rng, Version::V1, TokenKind::Retry, 123, addr, cid)
            .unwrap()
            .unwrap();
        token[13] ^= 1;
        assert!(key.open(&token).is_none());
    }

    #[test]
    fn reset_token_verifies() {
        let mut rng = TestRandom::new(11);
        let key = ResetKey::new(&mut rng).unwrap();
        let cid = ConnectionId::new(&[1, 2, 3, 4]).unwrap();
        let token = key.token(&cid);
        assert!(key.verify(&cid, &token));
        let mut bad = token;
        bad[0] ^= 1;
        assert!(!key.verify(&cid, &bad));
    }
}
