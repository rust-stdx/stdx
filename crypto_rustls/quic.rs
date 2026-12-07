//! QUIC (RFC 9001) packet protection for this provider.
//!
//! Each offered TLS 1.3 cipher suite exposes a [`KeyBuilder`] implementing
//! [`rustls::quic::Algorithm`], which rustls uses to derive QUIC packet
//! protection keys from the connection traffic secrets. The packet keys
//! perform AEAD protection of packet payloads; the header protection keys
//! apply the AES-ECB or ChaCha20 mask defined in RFC 9001 §5.4.
//!
//! [`AES_128_GCM`] is also used for Initial packets, which RFC 9001
//! requires to use AES-128-GCM regardless of the negotiated TLS cipher suite.

use crypto::{
    Aead, StreamCipher,
    aes::{Aes128Block, Aes256Block},
    chacha::ChaCha20Ietf,
};
use rustls::{
    Error,
    crypto::cipher::{AeadKey, Iv, Nonce},
    quic::{Algorithm, HeaderProtectionKey, PacketKey, Tag},
};

/// QUIC HP sample length for all supported cipher suites (RFC 9001 §5.4.2).
const SAMPLE_LEN: usize = 16;

/// AEAD construction used for packet protection.
#[derive(Debug, Clone, Copy)]
pub(crate) enum PacketAlgorithm {
    Aes128Gcm,
    Aes256Gcm,
    ChaCha20Poly1305,
}

/// Header protection construction (RFC 9001 §5.4.3 and §5.4.4).
#[derive(Debug, Clone, Copy)]
pub(crate) enum HeaderAlgorithm {
    Aes128,
    Aes256,
    ChaCha20,
}

/// The QUIC key derivation and protection algorithms for one cipher suite.
#[derive(Debug)]
pub(crate) struct KeyBuilder {
    pub(crate) packet: PacketAlgorithm,
    pub(crate) header: HeaderAlgorithm,
    pub(crate) confidentiality_limit: u64,
    pub(crate) integrity_limit: u64,
}

impl Algorithm for KeyBuilder {
    fn packet_key(&self, key: AeadKey, iv: Iv) -> Box<dyn PacketKey> {
        Box::new(QuicPacketKey {
            cipher: self.packet.build(key.as_ref()),
            iv,
            confidentiality_limit: self.confidentiality_limit,
            integrity_limit: self.integrity_limit,
        })
    }

    fn header_protection_key(&self, key: AeadKey) -> Box<dyn HeaderProtectionKey> {
        // The AES key schedule is derived once here, not per packet: header
        // protection is on the per-packet hot path.
        let cipher = match self.header {
            HeaderAlgorithm::Aes128 => {
                let key: [u8; 16] = key.as_ref().try_into().expect("rustls supplies 16-byte AES-128 keys");
                HeaderCipher::Aes128(Aes128Block::new(&key))
            }
            HeaderAlgorithm::Aes256 => {
                let key: [u8; 32] = key.as_ref().try_into().expect("rustls supplies 32-byte AES-256 keys");
                HeaderCipher::Aes256(Aes256Block::new(&key))
            }
            HeaderAlgorithm::ChaCha20 => {
                let mut key_bytes = [0u8; 32];
                key_bytes.copy_from_slice(key.as_ref());
                HeaderCipher::ChaCha20(key_bytes)
            }
        };
        Box::new(QuicHeaderProtectionKey {
            cipher,
        })
    }

    fn aead_key_len(&self) -> usize {
        match self.packet {
            PacketAlgorithm::Aes128Gcm => 16,
            PacketAlgorithm::Aes256Gcm | PacketAlgorithm::ChaCha20Poly1305 => 32,
        }
    }
}

/// QUIC Initial packet protection parameters.
///
/// RFC 9001 section 5.2 fixes Initial keys to AES-128-GCM, so this is used even
/// when the negotiated TLS record cipher suite is AES-256-GCM or
/// ChaCha20-Poly1305.
pub(crate) static AES_128_GCM: KeyBuilder = KeyBuilder {
    packet: PacketAlgorithm::Aes128Gcm,
    header: HeaderAlgorithm::Aes128,
    // ref: RFC 9001, appendix B.1.1 and B.1.2.
    confidentiality_limit: 1 << 23,
    integrity_limit: 1 << 52,
};

/// TLS 1.3 `TLS_AES_256_GCM_SHA384` QUIC parameters.
pub(crate) static AES_256_GCM: KeyBuilder = KeyBuilder {
    packet: PacketAlgorithm::Aes256Gcm,
    header: HeaderAlgorithm::Aes256,
    // ref: RFC 9001, appendix B.1.1 and B.1.2.
    confidentiality_limit: 1 << 23,
    integrity_limit: 1 << 52,
};

/// TLS 1.3 `TLS_CHACHA20_POLY1305_SHA256` QUIC parameters.
pub(crate) static CHACHA20_POLY1305: KeyBuilder = KeyBuilder {
    packet: PacketAlgorithm::ChaCha20Poly1305,
    header: HeaderAlgorithm::ChaCha20,
    // ref: RFC 9001, section 6.6.
    confidentiality_limit: u64::MAX,
    integrity_limit: 1 << 36,
};

enum PacketCipher {
    Aes128(crypto::aes::Aes128Gcm),
    Aes256(crypto::aes::Aes256Gcm),
    ChaCha20Poly1305(crypto::chacha::ChaCha20Poly1305),
}

impl PacketAlgorithm {
    fn build(&self, key: &[u8]) -> PacketCipher {
        match self {
            PacketAlgorithm::Aes128Gcm => {
                let key: [u8; 16] = key.try_into().expect("rustls supplies 16-byte AES-128 keys");
                PacketCipher::Aes128(crypto::aes::Aes128Gcm::new(&key))
            }
            PacketAlgorithm::Aes256Gcm => {
                let key: [u8; 32] = key.try_into().expect("rustls supplies 32-byte AES-256 keys");
                PacketCipher::Aes256(crypto::aes::Aes256Gcm::new(&key))
            }
            PacketAlgorithm::ChaCha20Poly1305 => {
                let key: [u8; 32] = key.try_into().expect("rustls supplies 32-byte ChaCha20 keys");
                PacketCipher::ChaCha20Poly1305(crypto::chacha::ChaCha20Poly1305::new(&key))
            }
        }
    }
}

impl PacketCipher {
    fn encrypt(&self, in_out: &mut [u8], nonce: &[u8], aad: &[u8]) -> Result<[u8; 16], Error> {
        let tag = match self {
            PacketCipher::Aes128(cipher) => cipher.encrypt_in_place(in_out, nonce, aad),
            PacketCipher::Aes256(cipher) => cipher.encrypt_in_place(in_out, nonce, aad),
            PacketCipher::ChaCha20Poly1305(cipher) => cipher.encrypt_in_place(in_out, nonce, aad),
        }
        .map_err(|_| Error::EncryptError)?;
        Ok(tag.as_ref().try_into().expect("AEAD tag is 16 bytes"))
    }

    fn decrypt(&self, in_out: &mut [u8], nonce: &[u8], aad: &[u8], tag: &[u8]) -> Result<(), Error> {
        let result = match self {
            PacketCipher::Aes128(cipher) => cipher.decrypt_in_place(in_out, nonce, aad, tag),
            PacketCipher::Aes256(cipher) => cipher.decrypt_in_place(in_out, nonce, aad, tag),
            PacketCipher::ChaCha20Poly1305(cipher) => cipher.decrypt_in_place(in_out, nonce, aad, tag),
        };
        result.map_err(|_| Error::DecryptError)
    }
}

struct QuicPacketKey {
    cipher: PacketCipher,
    iv: Iv,
    confidentiality_limit: u64,
    integrity_limit: u64,
}

impl PacketKey for QuicPacketKey {
    fn encrypt_in_place(&self, packet_number: u64, header: &[u8], payload: &mut [u8]) -> Result<Tag, Error> {
        let nonce = Nonce::new(&self.iv, packet_number);
        let tag = self.cipher.encrypt(payload, &nonce.0, header)?;
        Ok(Tag::from(&tag[..]))
    }

    fn encrypt_in_place_for_path(
        &self,
        path_id: u32,
        packet_number: u64,
        header: &[u8],
        payload: &mut [u8],
    ) -> Result<Tag, Error> {
        let nonce = Nonce::for_path(path_id, &self.iv, packet_number);
        let tag = self.cipher.encrypt(payload, &nonce.0, header)?;
        Ok(Tag::from(&tag[..]))
    }

    fn decrypt_in_place<'a>(
        &self,
        packet_number: u64,
        header: &[u8],
        payload: &'a mut [u8],
    ) -> Result<&'a [u8], Error> {
        if payload.len() < 16 {
            return Err(Error::DecryptError);
        }

        let nonce = Nonce::new(&self.iv, packet_number);
        let split = payload.len() - 16;
        let (data, tag) = payload.split_at_mut(split);
        self.cipher.decrypt(data, &nonce.0, header, tag)?;
        Ok(&payload[..split])
    }

    fn decrypt_in_place_for_path<'a>(
        &self,
        path_id: u32,
        packet_number: u64,
        header: &[u8],
        payload: &'a mut [u8],
    ) -> Result<&'a [u8], Error> {
        if payload.len() < 16 {
            return Err(Error::DecryptError);
        }

        let nonce = Nonce::for_path(path_id, &self.iv, packet_number);
        let split = payload.len() - 16;
        let (data, tag) = payload.split_at_mut(split);
        self.cipher.decrypt(data, &nonce.0, header, tag)?;
        Ok(&payload[..split])
    }

    fn tag_len(&self) -> usize {
        16
    }

    fn confidentiality_limit(&self) -> u64 {
        self.confidentiality_limit
    }

    fn integrity_limit(&self) -> u64 {
        self.integrity_limit
    }
}

/// The keyed header-protection primitive for one algorithm.
enum HeaderCipher {
    Aes128(Aes128Block),
    Aes256(Aes256Block),
    ChaCha20([u8; 32]),
}

struct QuicHeaderProtectionKey {
    cipher: HeaderCipher,
}

impl QuicHeaderProtectionKey {
    fn mask(&self, sample: &[u8]) -> Result<[u8; 5], Error> {
        let sample: [u8; SAMPLE_LEN] = sample
            .try_into()
            .map_err(|_| Error::General("invalid QUIC header protection sample length".into()))?;

        let mut mask = [0u8; 5];
        match &self.cipher {
            HeaderCipher::Aes128(cipher) => {
                mask.copy_from_slice(&cipher.encrypt_block(&sample)[..5]);
            }
            HeaderCipher::Aes256(cipher) => {
                mask.copy_from_slice(&cipher.encrypt_block(&sample)[..5]);
            }
            HeaderCipher::ChaCha20(key) => {
                // RFC 9001 §5.4.4: the first four bytes of the sample are the
                // block counter (little-endian), the rest is the nonce.
                let counter = u32::from_le_bytes(sample[..4].try_into().expect("four bytes"));
                let nonce: &[u8; 12] = sample[4..].try_into().expect("twelve bytes");
                let mut cipher = ChaCha20Ietf::new(key, nonce);
                cipher.set_counter(counter);
                cipher
                    .xor_keystream(&mut mask)
                    .map_err(|_| Error::General("stream cipher counter exhausted".into()))?;
            }
        }
        Ok(mask)
    }

    /// Applies or removes the header protection mask (RFC 9001 §5.4.1).
    fn xor_in_place(&self, sample: &[u8], first: &mut u8, packet_number: &mut [u8], masked: bool) -> Result<(), Error> {
        let mask = self.mask(sample)?;
        let (first_mask, pn_mask) = mask.split_first().expect("mask is non-empty");

        if packet_number.len() > pn_mask.len() {
            return Err(Error::General("QUIC packet number is too long".into()));
        }

        const LONG_HEADER_FORM: u8 = 0x80;
        let bits = if *first & LONG_HEADER_FORM == LONG_HEADER_FORM {
            0x0f
        } else {
            0x1f
        };

        let first_plain = if masked { *first ^ (first_mask & bits) } else { *first };
        let pn_len = (first_plain & 0x03) as usize + 1;

        *first ^= first_mask & bits;
        for (dst, m) in packet_number.iter_mut().zip(pn_mask).take(pn_len) {
            *dst ^= m;
        }

        Ok(())
    }
}

impl HeaderProtectionKey for QuicHeaderProtectionKey {
    fn encrypt_in_place(&self, sample: &[u8], first: &mut u8, packet_number: &mut [u8]) -> Result<(), Error> {
        self.xor_in_place(sample, first, packet_number, false)
    }

    fn decrypt_in_place(&self, sample: &[u8], first: &mut u8, packet_number: &mut [u8]) -> Result<(), Error> {
        self.xor_in_place(sample, first, packet_number, true)
    }

    fn sample_len(&self) -> usize {
        SAMPLE_LEN
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_to<const N: usize>(s: &str) -> [u8; N] {
        let bytes = hex::decode(s).unwrap();
        bytes.try_into().unwrap()
    }

    #[test]
    fn aes128_header_protection_rfc9001_a3() {
        // RFC 9001, appendix A.3.
        let key: [u8; 16] = hex_to("9f50449e04a0e810283a1e9933adedd2");
        let sample: [u8; 16] = hex_to("d1b1c98dd7689fb8ec11d242b123dc9b");
        let key = QuicHeaderProtectionKey {
            cipher: HeaderCipher::Aes128(Aes128Block::new(&key)),
        };
        assert_eq!(hex::encode(key.mask(&sample).unwrap()), "437b9aec36");
    }

    #[test]
    fn chacha20_header_protection_rfc9001_a5() {
        // RFC 9001, appendix A.5.
        let key: [u8; 32] = hex_to("25a282b9e82f06f21f488917a4fc8f1b73573685608597d0efcb076b0ab7a7a4");
        let sample: [u8; 16] = hex_to("5e5cd55c41f69080575d7999c25a5bfb");
        let key = QuicHeaderProtectionKey {
            cipher: HeaderCipher::ChaCha20(key),
        };
        assert_eq!(hex::encode(key.mask(&sample).unwrap()), "aefefe7d03");
    }

    #[test]
    fn chacha20_packet_key_rfc9001_a5() {
        // RFC 9001, appendix A.5: a minimal short-header packet.
        let key: [u8; 32] = hex_to("c6d98ff3441c3fe1b2182094f69caa2ed4b716b65488960a7a984979fb23e1c8");
        let iv = Iv::from(hex_to::<12>("e0459b3474bdd0e44a41c144"));
        let packet = QuicPacketKey {
            cipher: PacketCipher::ChaCha20Poly1305(crypto::chacha::ChaCha20Poly1305::new(&key)),
            iv,
            confidentiality_limit: u64::MAX,
            integrity_limit: 1 << 36,
        };

        let header = hex_to::<4>("4200bff4");
        let mut payload = [0x01u8];
        let tag = packet.encrypt_in_place(654_360_564, &header, &mut payload).unwrap();

        let mut expected = hex_to::<17>("655e5cd55c41f69080575d7999c25a5bfb");
        assert_eq!(payload[0], expected[0]);
        assert_eq!(tag.as_ref(), &expected[1..]);
        expected[1..].copy_from_slice(tag.as_ref());

        // Decryption returns the original plaintext.
        let decrypted = packet.decrypt_in_place(654_360_564, &header, &mut expected).unwrap();
        assert_eq!(decrypted, [0x01]);
    }

    #[test]
    fn aes128_client_initial_packet_rfc9001_a1_a2() {
        // RFC 9001 Appendix A.1: client Initial keys derived from the
        // connection ID in A.2. A.2 uses packet number 2 and a 4-byte packet
        // number encoding.
        let key: [u8; 16] = hex_to("1f369613dd76d5467730efcbe3b1a22d");
        let iv = Iv::from(hex_to::<12>("fa044b2f42a3fd3b46fb255c"));
        let hp_key: [u8; 16] = hex_to("9f50449e04a0e810283a1e9933adedd2");
        let unprotected_header = hex::decode("c300000001088394c8f03e5157080000449e00000002").unwrap();
        let protected = hex::decode(concat!(
            "c000000001088394c8f03e5157080000449e7b9aec34d1b1c98dd7689fb8ec11",
            "d242b123dc9bd8bab936b47d92ec356c0bab7df5976d27cd449f63300099f399",
            "1c260ec4c60d17b31f8429157bb35a1282a643a8d2262cad67500cadb8e7378c",
            "8eb7539ec4d4905fed1bee1fc8aafba17c750e2c7ace01e6005f80fcb7df6212",
            "30c83711b39343fa028cea7f7fb5ff89eac2308249a02252155e2347b63d58c5",
            "457afd84d05dfffdb20392844ae812154682e9cf012f9021a6f0be17ddd0c208",
            "4dce25ff9b06cde535d0f920a2db1bf362c23e596d11a4f5a6cf3948838a3aec",
            "4e15daf8500a6ef69ec4e3feb6b1d98e610ac8b7ec3faf6ad760b7bad1db4ba3",
            "485e8a94dc250ae3fdb41ed15fb6a8e5eba0fc3dd60bc8e30c5c4287e53805db",
            "059ae0648db2f64264ed5e39be2e20d82df566da8dd5998ccabdae053060ae6c",
            "7b4378e846d29f37ed7b4ea9ec5d82e7961b7f25a9323851f681d582363aa5f8",
            "9937f5a67258bf63ad6f1a0b1d96dbd4faddfcefc5266ba6611722395c906556",
            "be52afe3f565636ad1b17d508b73d8743eeb524be22b3dcbc2c7468d54119c74",
            "68449a13d8e3b95811a198f3491de3e7fe942b330407abf82a4ed7c1b311663a",
            "c69890f4157015853d91e923037c227a33cdd5ec281ca3f79c44546b9d90ca00",
            "f064c99e3dd97911d39fe9c5d0b23a229a234cb36186c4819e8b9c5927726632",
            "291d6a418211cc2962e20fe47feb3edf330f2c603a9d48c0fcb5699dbfe58964",
            "25c5bac4aee82e57a85aaf4e2513e4f05796b07ba2ee47d80506f8d2c25e50fd",
            "14de71e6c418559302f939b0e1abd576f279c4b2e0feb85c1f28ff18f58891ff",
            "ef132eef2fa09346aee33c28eb130ff28f5b766953334113211996d20011a198",
            "e3fc433f9f2541010ae17c1bf202580f6047472fb36857fe843b19f5984009dd",
            "c324044e847a4f4a0ab34f719595de37252d6235365e9b84392b061085349d73",
            "203a4a13e96f5432ec0fd4a1ee65accdd5e3904df54c1da510b0ff20dcc0c77f",
            "cb2c0e0eb605cb0504db87632cf3d8b4dae6e705769d1de354270123cb11450e",
            "fc60ac47683d7b8d0f811365565fd98c4c8eb936bcab8d069fc33bd801b03ade",
            "a2e1fbc5aa463d08ca19896d2bf59a071b851e6c239052172f296bfb5e724047",
            "90a2181014f3b94a4e97d117b438130368cc39dbb2d198065ae3986547926cd2",
            "162f40a29f0c3c8745c0f50fba3852e566d44575c29d39a03f0cda721984b6f4",
            "40591f355e12d439ff150aab7613499dbd49adabc8676eef023b15b65bfc5ca0",
            "6948109f23f350db82123535eb8a7433bdabcb909271a6ecbcb58b936a88cd4e",
            "8f2e6ff5800175f113253d8fa9ca8885c2f552e657dc603f252e1a8e308f76f0",
            "be79e2fb8f5d5fbbe2e30ecadd220723c8c0aea8078cdfcb3868263ff8f09400",
            "54da48781893a7e49ad5aff4af300cd804a6b6279ab3ff3afb64491c85194aab",
            "760d58a606654f9f4400e8b38591356fbf6425aca26dc85244259ff2b19c41b9",
            "f96f3ca9ec1dde434da7d2d392b905ddf3d1f9af93d1af5950bd493f5aa731b4",
            "056df31bd267b6b90a079831aaf579be0a39013137aac6d404f518cfd4684064",
            "7e78bfe706ca4cf5e9c5453e9f7cfd2b8b4c8d169a44e55c88d4a9a7f9474241",
            "e221af44860018ab0856972e194cd934",
        ))
        .unwrap();
        assert_eq!(protected.len(), 1_200);

        // The CRYPTO frame plus PADDING zeros to the 1162-byte payload.
        let mut plaintext = hex::decode(concat!(
            "060040f1010000ed0303ebf8fa56f12939b9584a3896472ec40bb863cfd3e868",
            "04fe3a47f06a2b69484c00000413011302010000c000000010000e00000b6578",
            "616d706c652e636f6dff01000100000a00080006001d00170018001000070005",
            "04616c706e000500050100000000003300260024001d00209370b2c9caa47fba",
            "baf4559fedba753de171fa71f50f1ce15d43e994ec74d748002b000302030400",
            "0d0010000e0403050306030203080408050806002d00020101001c0002400100",
            "3900320408ffffffffffffffff05048000ffff07048000ffff08011001048000",
            "75300901100f088394c8f03e51570806048000ffff",
        ))
        .unwrap();
        plaintext.resize(1_162, 0);

        let packet_key = QuicPacketKey {
            cipher: PacketAlgorithm::Aes128Gcm.build(&key),
            iv,
            confidentiality_limit: u64::MAX,
            integrity_limit: u64::MAX,
        };
        let header_protection = QuicHeaderProtectionKey {
            cipher: HeaderCipher::Aes128(Aes128Block::new(&hp_key)),
        };

        // AEAD protection.
        let mut payload = plaintext.clone();
        let tag = packet_key
            .encrypt_in_place(2, &unprotected_header, &mut payload)
            .unwrap();
        let mut ciphertext = payload;
        ciphertext.extend_from_slice(tag.as_ref());
        assert_eq!(ciphertext.as_slice(), &protected[22..]);

        // Header protection, using the first 16 bytes of the protected
        // payload as the sample.
        let mut first = unprotected_header[0];
        let mut packet_number = unprotected_header[18..22].to_vec();
        header_protection
            .encrypt_in_place(&ciphertext[..16], &mut first, &mut packet_number)
            .unwrap();
        let mut protected_header = unprotected_header.clone();
        protected_header[0] = first;
        protected_header[18..22].copy_from_slice(&packet_number);
        assert_eq!(protected_header.as_slice(), &protected[..22]);

        // A full decrypt of the RFC packet must recover the plaintext.
        let mut first = protected[0];
        let mut packet_number = protected[18..22].to_vec();
        let mut payload = protected[22..].to_vec();
        header_protection
            .decrypt_in_place(&payload[..16], &mut first, &mut packet_number)
            .unwrap();
        let mut header = protected[..22].to_vec();
        header[0] = first;
        header[18..22].copy_from_slice(&packet_number);
        assert_eq!(header, unprotected_header);
        assert_eq!(
            packet_key.decrypt_in_place(2, &header, &mut payload).unwrap(),
            plaintext.as_slice()
        );
    }

    #[test]
    fn aes128_server_initial_packet_rfc9001_a1_a3() {
        // RFC 9001 Appendix A.3: server Initial packet with packet number 1
        // and a 2-byte packet number encoding.
        let key: [u8; 16] = hex_to("cf3a5331653c364c88f0f379b6067e37");
        let iv = Iv::from(hex_to::<12>("0ac1493ca1905853b0bba03e"));
        let hp_key: [u8; 16] = hex_to("c206b8d9b9f0f37644430b490eeaa314");
        let unprotected_header = hex::decode("c1000000010008f067a5502a4262b50040750001").unwrap();
        let plaintext = hex::decode(concat!(
            "02000000000600405a020000560303eefce7f7b37ba1d1632e96677825ddf739",
            "88cfc79825df566dc5430b9a045a1200130100002e00330024001d00209d3c94",
            "0d89690b84d08a60993c144eca684d1081287c834d5311bcf32bb9da1a002b00",
            "020304",
        ))
        .unwrap();
        let protected = hex::decode(concat!(
            "cf000000010008f067a5502a4262b5004075c0d95a482cd0991cd25b0aac406a",
            "5816b6394100f37a1c69797554780bb38cc5a99f5ede4cf73c3ec2493a1839b3",
            "dbcba3f6ea46c5b7684df3548e7ddeb9c3bf9c73cc3f3bded74b562bfb19fb84",
            "022f8ef4cdd93795d77d06edbb7aaf2f58891850abbdca3d20398c276456cbc4",
            "2158407dd074ee",
        ))
        .unwrap();
        assert_eq!(protected.len(), 135);

        let packet_key = QuicPacketKey {
            cipher: PacketAlgorithm::Aes128Gcm.build(&key),
            iv,
            confidentiality_limit: u64::MAX,
            integrity_limit: u64::MAX,
        };
        let header_protection = QuicHeaderProtectionKey {
            cipher: HeaderCipher::Aes128(Aes128Block::new(&hp_key)),
        };

        let mut payload = plaintext.clone();
        let tag = packet_key
            .encrypt_in_place(1, &unprotected_header, &mut payload)
            .unwrap();
        let mut ciphertext = payload;
        ciphertext.extend_from_slice(tag.as_ref());
        assert_eq!(ciphertext.as_slice(), &protected[20..]);

        // With a 2-byte packet number, the sample starts at byte 2.
        let mut first = unprotected_header[0];
        let mut packet_number = unprotected_header[18..20].to_vec();
        header_protection
            .encrypt_in_place(&ciphertext[2..18], &mut first, &mut packet_number)
            .unwrap();
        let mut protected_header = unprotected_header.clone();
        protected_header[0] = first;
        protected_header[18..20].copy_from_slice(&packet_number);
        assert_eq!(protected_header.as_slice(), &protected[..20]);

        let mut first = protected[0];
        let mut packet_number = protected[18..20].to_vec();
        let mut payload = protected[20..].to_vec();
        header_protection
            .decrypt_in_place(&payload[2..18], &mut first, &mut packet_number)
            .unwrap();
        let mut header = protected[..20].to_vec();
        header[0] = first;
        header[18..20].copy_from_slice(&packet_number);
        assert_eq!(header, unprotected_header);
        assert_eq!(
            packet_key.decrypt_in_place(1, &header, &mut payload).unwrap(),
            plaintext.as_slice()
        );
    }

    #[test]
    fn header_protection_round_trip() {
        for algorithm in [
            HeaderAlgorithm::Aes128,
            HeaderAlgorithm::Aes256,
            HeaderAlgorithm::ChaCha20,
        ] {
            let cipher = match algorithm {
                HeaderAlgorithm::Aes128 => HeaderCipher::Aes128(Aes128Block::new(&[0x42; 16])),
                HeaderAlgorithm::Aes256 => HeaderCipher::Aes256(Aes256Block::new(&[0x42; 32])),
                HeaderAlgorithm::ChaCha20 => HeaderCipher::ChaCha20([0x42; 32]),
            };
            let key = QuicHeaderProtectionKey {
                cipher,
            };
            let sample = [0x24u8; 16];

            let mut first = 0xc3;
            let mut packet_number = [0x01, 0x02, 0x03, 0x04];
            let protected_first = first;
            let protected_pn = packet_number;

            key.encrypt_in_place(&sample, &mut first, &mut packet_number).unwrap();
            key.decrypt_in_place(&sample, &mut first, &mut packet_number).unwrap();

            assert_eq!(first, protected_first, "{algorithm:?}");
            assert_eq!(packet_number, protected_pn, "{algorithm:?}");
        }
    }

    #[test]
    fn packet_key_round_trip() {
        for packet in [
            PacketAlgorithm::Aes128Gcm,
            PacketAlgorithm::Aes256Gcm,
            PacketAlgorithm::ChaCha20Poly1305,
        ] {
            let key_len = match packet {
                PacketAlgorithm::Aes128Gcm => 16,
                PacketAlgorithm::Aes256Gcm | PacketAlgorithm::ChaCha20Poly1305 => 32,
            };
            let key = vec![0x11u8; key_len];
            let cipher = packet.build(&key);
            let packet_key = QuicPacketKey {
                cipher,
                iv: Iv::from([0x22u8; 12]),
                confidentiality_limit: u64::MAX,
                integrity_limit: u64::MAX,
            };

            let header = [0x40, 0x00, 0x11, 0x22];
            let mut payload = *b"quic payload";
            let tag = packet_key.encrypt_in_place(9, &header, &mut payload).unwrap();

            let mut packet = payload.to_vec();
            packet.extend_from_slice(tag.as_ref());
            let decrypted = packet_key.decrypt_in_place(9, &header, &mut packet).unwrap();
            assert_eq!(decrypted, b"quic payload");
        }
    }

    #[test]
    fn packet_key_multipath_round_trip() {
        for packet in [
            PacketAlgorithm::Aes128Gcm,
            PacketAlgorithm::Aes256Gcm,
            PacketAlgorithm::ChaCha20Poly1305,
        ] {
            let key_len = match packet {
                PacketAlgorithm::Aes128Gcm => 16,
                PacketAlgorithm::Aes256Gcm | PacketAlgorithm::ChaCha20Poly1305 => 32,
            };
            let packet_key = QuicPacketKey {
                cipher: packet.build(&vec![0x11u8; key_len]),
                iv: Iv::from([0x22u8; 12]),
                confidentiality_limit: u64::MAX,
                integrity_limit: u64::MAX,
            };

            let header = [0x40, 0x00, 0x11, 0x22];
            let plaintext = *b"quic multipath payload";

            for path_id in [0u32, 1, 2, 0xdead_beef] {
                let mut payload = plaintext;
                let tag = packet_key
                    .encrypt_in_place_for_path(path_id, 9, &header, &mut payload)
                    .unwrap();

                let mut packet = payload.to_vec();
                packet.extend_from_slice(tag.as_ref());
                let decrypted = packet_key
                    .decrypt_in_place_for_path(path_id, 9, &header, &mut packet)
                    .unwrap();
                assert_eq!(decrypted, &plaintext, "path {path_id}");
            }

            // A non-zero path id changes the nonce, so the ciphertext changes.
            let mut path0 = plaintext;
            let mut path1 = plaintext;
            packet_key.encrypt_in_place_for_path(0, 9, &header, &mut path0).unwrap();
            packet_key.encrypt_in_place_for_path(1, 9, &header, &mut path1).unwrap();
            assert_ne!(path0, path1, "path id must change the nonce");
        }
    }

    #[test]
    fn sample_len_is_16() {
        let key = QuicHeaderProtectionKey {
            cipher: HeaderCipher::Aes128(Aes128Block::new(&[0; 16])),
        };
        assert_eq!(key.sample_len(), 16);
    }
}
