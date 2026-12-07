//! TLS 1.3 AEAD implementations for rustls.
//!
//! Maps the crate's in-place AEAD constructions
//! ([`crypto::aes::Aes128Gcm`], [`crypto::aes::Aes256Gcm`] and
//! [`crypto::chacha::ChaCha20Poly1305`]) onto rustls'
//! [`Tls13AeadAlgorithm`] / [`MessageEncrypter`] / [`MessageDecrypter`]
//! interfaces.
//!
//! TLS 1.3 records are encrypted with a nonce derived from the write IV and
//! the record sequence number, an additional-data value constructed from the
//! record header, and the inner plaintext's content-type byte. The 16-byte
//! authentication tag is appended to the ciphertext on the wire.

use crypto::Aead;
use rustls::{
    ConnectionTrafficSecrets, ContentType, Error, ProtocolVersion,
    crypto::cipher::{
        AeadKey, InboundOpaqueMessage, InboundPlainMessage, Iv, MessageDecrypter, MessageEncrypter, Nonce,
        OutboundOpaqueMessage, OutboundPlainMessage, PrefixedPayload, Tls13AeadAlgorithm, UnsupportedOperationError,
        make_tls13_aad,
    },
};

/// The TLS 1.3 AEAD construction for `TLS_AES_128_GCM_SHA256`.
#[derive(Debug)]
pub(crate) struct Aes128Gcm;

impl Tls13AeadAlgorithm for Aes128Gcm {
    fn encrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageEncrypter> {
        let key: [u8; crypto::aes::Aes128Gcm::KEY_SIZE] = key
            .as_ref()
            .try_into()
            .expect("rustls supplies a key of the length reported by key_len()");
        Box::new(Tls13Encrypter {
            aead: crypto::aes::Aes128Gcm::new(&key),
            iv,
        })
    }

    fn decrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageDecrypter> {
        let key: [u8; crypto::aes::Aes128Gcm::KEY_SIZE] = key
            .as_ref()
            .try_into()
            .expect("rustls supplies a key of the length reported by key_len()");
        Box::new(Tls13Decrypter {
            aead: crypto::aes::Aes128Gcm::new(&key),
            iv,
        })
    }

    fn key_len(&self) -> usize {
        crypto::aes::Aes128Gcm::KEY_SIZE
    }

    fn extract_keys(&self, key: AeadKey, iv: Iv) -> Result<ConnectionTrafficSecrets, UnsupportedOperationError> {
        Ok(ConnectionTrafficSecrets::Aes128Gcm {
            key,
            iv,
        })
    }
}

/// The TLS 1.3 AEAD construction for `TLS_AES_256_GCM_SHA384`.
#[derive(Debug)]
pub(crate) struct Aes256Gcm;

impl Tls13AeadAlgorithm for Aes256Gcm {
    fn encrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageEncrypter> {
        let key: [u8; crypto::aes::Aes256Gcm::KEY_SIZE] = key
            .as_ref()
            .try_into()
            .expect("rustls supplies a key of the length reported by key_len()");
        Box::new(Tls13Encrypter {
            aead: crypto::aes::Aes256Gcm::new(&key),
            iv,
        })
    }

    fn decrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageDecrypter> {
        let key: [u8; crypto::aes::Aes256Gcm::KEY_SIZE] = key
            .as_ref()
            .try_into()
            .expect("rustls supplies a key of the length reported by key_len()");
        Box::new(Tls13Decrypter {
            aead: crypto::aes::Aes256Gcm::new(&key),
            iv,
        })
    }

    fn key_len(&self) -> usize {
        crypto::aes::Aes256Gcm::KEY_SIZE
    }

    fn extract_keys(&self, key: AeadKey, iv: Iv) -> Result<ConnectionTrafficSecrets, UnsupportedOperationError> {
        Ok(ConnectionTrafficSecrets::Aes256Gcm {
            key,
            iv,
        })
    }
}

/// The TLS 1.3 AEAD construction for `TLS_CHACHA20_POLY1305_SHA256`.
#[derive(Debug)]
pub(crate) struct ChaCha20Poly1305;

impl Tls13AeadAlgorithm for ChaCha20Poly1305 {
    fn encrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageEncrypter> {
        let key: [u8; 32] = key
            .as_ref()
            .try_into()
            .expect("rustls supplies a key of the length reported by key_len()");
        Box::new(Tls13Encrypter {
            aead: crypto::chacha::ChaCha20Poly1305::new(&key),
            iv,
        })
    }

    fn decrypter(&self, key: AeadKey, iv: Iv) -> Box<dyn MessageDecrypter> {
        let key: [u8; 32] = key
            .as_ref()
            .try_into()
            .expect("rustls supplies a key of the length reported by key_len()");
        Box::new(Tls13Decrypter {
            aead: crypto::chacha::ChaCha20Poly1305::new(&key),
            iv,
        })
    }

    fn key_len(&self) -> usize {
        32
    }

    fn extract_keys(&self, key: AeadKey, iv: Iv) -> Result<ConnectionTrafficSecrets, UnsupportedOperationError> {
        Ok(ConnectionTrafficSecrets::Chacha20Poly1305 {
            key,
            iv,
        })
    }
}

struct Tls13Encrypter<A> {
    aead: A,
    iv: Iv,
}

impl<A: Aead + Send + Sync> MessageEncrypter for Tls13Encrypter<A> {
    fn encrypt(&mut self, msg: OutboundPlainMessage<'_>, seq: u64) -> Result<OutboundOpaqueMessage, Error> {
        let total_len = self.encrypted_payload_len(msg.payload.len());

        // Reserve the record header and lay out the inner plaintext:
        // content || content_type.
        let mut payload = PrefixedPayload::with_capacity(total_len);
        payload.extend_from_chunks(&msg.payload);
        payload.extend_from_slice(&msg.typ.to_array());

        // The additional data covers the whole ciphertext, including the tag.
        let aad = make_tls13_aad(total_len);
        let nonce = Nonce::new(&self.iv, seq);
        let tag = self
            .aead
            .encrypt_in_place(payload.as_mut(), &nonce.0, &aad)
            .map_err(|_| Error::EncryptError)?;
        payload.extend_from_slice(tag.as_ref());

        Ok(OutboundOpaqueMessage::new(
            ContentType::ApplicationData,
            ProtocolVersion::TLSv1_2,
            payload,
        ))
    }

    fn encrypted_payload_len(&self, payload_len: usize) -> usize {
        payload_len + 1 + A::TAG_SIZE
    }
}

struct Tls13Decrypter<A> {
    aead: A,
    iv: Iv,
}

impl<A: Aead + Send + Sync> MessageDecrypter for Tls13Decrypter<A> {
    fn decrypt<'a>(&mut self, mut msg: InboundOpaqueMessage<'a>, seq: u64) -> Result<InboundPlainMessage<'a>, Error> {
        if msg.payload.len() < A::TAG_SIZE + 1 {
            return Err(Error::DecryptError);
        }

        let aad = make_tls13_aad(msg.payload.len());
        let nonce = Nonce::new(&self.iv, seq);

        let cipher_len = msg.payload.len() - A::TAG_SIZE;
        let (ciphertext, tag) = msg.payload.split_at_mut(cipher_len);

        self.aead
            .decrypt_in_place(ciphertext, &nonce.0, &aad, tag)
            .map_err(|_| Error::DecryptError)?;

        msg.payload.truncate(cipher_len);
        msg.into_tls13_unpadded_message()
    }
}

#[cfg(test)]
mod tests {
    use rustls::crypto::cipher::OutboundChunks;

    use super::*;

    const IV_BYTES: [u8; 12] = [0x11; 12];

    fn round_trip<A: Aead + Send + Sync>(make: impl Fn() -> A) {
        let mut enc = Tls13Encrypter {
            aead: make(),
            iv: Iv::from(IV_BYTES),
        };
        let mut dec = Tls13Decrypter {
            aead: make(),
            iv: Iv::from(IV_BYTES),
        };

        let plaintext = b"hello tls 1.3 record";
        let chunks = [&plaintext[..]];
        let msg = OutboundPlainMessage {
            typ: ContentType::ApplicationData,
            version: ProtocolVersion::TLSv1_3,
            payload: OutboundChunks::new(&chunks),
        };
        let opaque = enc.encrypt(msg, 7).unwrap();
        let mut buf = opaque.payload.as_ref().to_vec();
        assert_eq!(buf.len(), plaintext.len() + 1 + A::TAG_SIZE);

        let inbound = InboundOpaqueMessage::new(ContentType::ApplicationData, ProtocolVersion::TLSv1_2, &mut buf);
        let decrypted = dec.decrypt(inbound, 7).unwrap();
        assert_eq!(decrypted.payload, plaintext);
        assert_eq!(decrypted.typ, ContentType::ApplicationData);
    }

    fn rejects_tampering<A: Aead + Send + Sync>(make: impl FnOnce() -> A) {
        let mut dec = Tls13Decrypter {
            aead: make(),
            iv: Iv::from(IV_BYTES),
        };
        let mut buf = vec![0u8; 32];
        buf[0] ^= 0xff;
        let inbound = InboundOpaqueMessage::new(ContentType::ApplicationData, ProtocolVersion::TLSv1_2, &mut buf);
        assert!(matches!(dec.decrypt(inbound, 1), Err(Error::DecryptError)));
    }

    #[test]
    fn aes128gcm_round_trip() {
        round_trip(|| crypto::aes::Aes128Gcm::new(&[0x24; 16]));
        rejects_tampering(|| crypto::aes::Aes128Gcm::new(&[0x24; 16]));
    }

    #[test]
    fn aes256gcm_round_trip() {
        round_trip(|| crypto::aes::Aes256Gcm::new(&[0x24; 32]));
        rejects_tampering(|| crypto::aes::Aes256Gcm::new(&[0x24; 32]));
    }

    #[test]
    fn chacha20poly1305_round_trip() {
        round_trip(|| crypto::chacha::ChaCha20Poly1305::new(&[0x24; 32]));
        rejects_tampering(|| crypto::chacha::ChaCha20Poly1305::new(&[0x24; 32]));
    }

    // RFC 8448 §3, Simple 1-RTT Handshake. These are the exact server
    // handshake traffic key, IV, and protected records from the trace.
    const RFC8448_SERVER_HANDSHAKE_KEY: &str = "3fce516009c21727d0f2e4e86ee403bc";
    const RFC8448_SERVER_HANDSHAKE_IV: &str = "5d313eb2671276ee13000b30";
    const RFC8448_SERVER_HANDSHAKE_RECORD: &str = concat!(
        "17030302a2d1ff334a56f5bff6594a07cc87b580233f500f45e489e7f33af35e",
        "df7869fcf40aa40aa2b8ea73f848a7ca07612ef9f945cb960b4068905123ea78",
        "b111b429ba9191cd05d2a389280f526134aadc7fc78c4b729df828b5ecf7b13b",
        "d9aefb0e57f271585b8ea9bb355c7c79020716cfb9b1183ef3ab20e37d57a6b9",
        "d7477609aee6e122a4cf51427325250c7d0e509289444c9b3a648f1d71035d2e",
        "d65b0e3cdd0cbae8bf2d0b227812cbb360987255cc744110c453baa4fcd61092",
        "8d809810e4b7ed1a8fd991f06aa6248204797e36a6a73b70a2559c09ead68694",
        "5ba246ab66e5edd8044b4c6de3fcf2a89441ac66272fd8fb330ef8190579b368",
        "4596c960bd596eea520a56a8d650f563aad27409960dca63d3e688611ea5e22f",
        "4415cf9538d51a200c27034272968a264ed6540c84838d89f72c24461aad6d26",
        "f59ecaba9acbbb317b66d902f4f292a36ac1b639c637ce343117b65962224531",
        "7b49eeda0c6258f100d7d961ffb138647e92ea330faeea6dfa31c7a84dc3bd7e",
        "1b7a6c7178af36879018e3f252107f243d243dc7339d5684c8b0378bf30244da",
        "8c87c843f5e56eb4c5e8280a2b48052cf93b16499a66db7cca71e4599426f7d4",
        "61e66f99882bd89fc50800becca62d6c74116dbd2972fda1fa80f85df881edbe",
        "5a37668936b335583b599186dc5c6918a396fa48a181d6b6fa4f9d62d513afbb",
        "992f2b992f67f8afe67f76913fa388cb5630c8ca01e0c65d11c66a1e2ac4c859",
        "77b7c7a6999bbf10dc35ae69f5515614636c0b9b68c19ed2e31c0b3b66763038",
        "ebba42f3b38edc0399f3a9f23faa63978c317fc9fa66a73f60f0504de93b5b84",
        "5e275592c12335ee340bbc4fddd502784016e4b3be7ef04dda49f4b440a30cb5",
        "d2af939828fd4ae3794e44f94df5a631ede42c1719bfdabf0253fe5175be898e",
        "750edc53370d2b",
    );
    const RFC8448_SERVER_HANDSHAKE_PAYLOAD: &str = concat!(
        "080000240022000a00140012001d00170018001901000101010201030104001c",
        "00024001000000000b0001b9000001b50001b0308201ac30820115a003020102",
        "020102300d06092a864886f70d01010b0500300e310c300a0603550403130372",
        "7361301e170d3136303733303031323335395a170d3236303733303031323335",
        "395a300e310c300a0603550403130372736130819f300d06092a864886f70d01",
        "0101050003818d0030818902818100b4bb498f8279303d980836399b36c6988c",
        "0c68de55e1bdb826d3901a2461eafd2de49a91d015abbc9a95137ace6c1af19e",
        "aa6af98c7ced43120998e187a80ee0ccb0524b1b018c3e0b63264d449a6d38e2",
        "2a5fda430846748030530ef0461c8ca9d9efbfae8ea6d1d03e2bd193eff0ab9a",
        "8002c47428a6d35a8d88d79f7f1e3f0203010001a31a301830090603551d1304",
        "023000300b0603551d0f0404030205a0300d06092a864886f70d01010b050003",
        "81810085aad2a0e5b9276b908c65f73a7267170618a54c5f8a7b337d2df7a594",
        "365417f2eae8f8a58c8f8172f9319cf36b7fd6c55b80f21a03015156726096fd",
        "335e5e67f2dbf102702e608ccae6bec1fc63a42a99be5c3eb7107c3c54e9b9eb",
        "2bd5203b1c3b84e0a8b2f759409ba3eac9d91d402dcc0cc8f8961229ac9187b4",
        "2b4de100000f000084080400805a747c5d88fa9bd2e55ab085a61015b7211f82",
        "4cd484145ab3ff52f1fda8477b0b7abc90db78e2d33a5c141a078653fa6bef78",
        "0c5ea248eeaaa785c4f394cab6d30bbe8d4859ee511f602957b15411ac027671",
        "459e46445c9ea58c181e818e95b8c3fb0bf3278409d3be152a3da5043e063dda",
        "65cdf5aea20d53dfacd42f74f3140000209b9b141d906337fbd2cbdce71df4de",
        "da4ab42c309572cb7fffee5454b78f0718",
    );

    // RFC 8448 §3, client Finished record.
    const RFC8448_CLIENT_HANDSHAKE_KEY: &str = "dbfaa693d1762c5b666af5d950258d01";
    const RFC8448_CLIENT_HANDSHAKE_IV: &str = "5bd3c71b836e0b76bb73265f";
    const RFC8448_CLIENT_HANDSHAKE_RECORD: &str = concat!(
        "170303003575ec4dc238cce60b298044a71e219c56cc77b0517fe9b93c7a4bfc",
        "44d87f38f80338ac98fc46deb384bd1caeacab6867d726c40546",
    );
    const RFC8448_CLIENT_HANDSHAKE_PAYLOAD: &str =
        concat!("14000020a8ec436d677634ae525ac1fcebe11a039ec17694fac6e98527b642f2", "edd5ce61",);

    // RFC 8448 §3, application-data records.
    const RFC8448_CLIENT_APP_KEY: &str = "17422dda596ed5d9acd890e3c63f5051";
    const RFC8448_CLIENT_APP_IV: &str = "5b78923dee08579033e523d9";
    const RFC8448_CLIENT_APP_RECORD: &str = concat!(
        "1703030043a23f7054b62c94d0affafe8228ba55cbefacea42f914aa66bcab3f",
        "2b9819a8a5b46b395bd54a9a20441e2b62974e1f5a6292a2977014bd1e3deae6",
        "3aeebb21694915e4",
    );
    const RFC8448_SERVER_APP_KEY: &str = "9f02283b6c9c07efc26bb9f2ac92e356";
    const RFC8448_SERVER_APP_IV: &str = "cf782b88dd83549aadf1e984";
    const RFC8448_SERVER_APP_RECORD: &str = concat!(
        "17030300432e937e11ef4ac740e538ad36005fc4a46932fc3225d05f82aa1b36",
        "e30efaf97d90e6dffc602dcb501a59a8fcc49c4bf2e5f0a21c0047c2abf33254",
        "0dd032e167c2955d",
    );

    // RFC 8448 §4, 0-RTT early data record.
    const RFC8448_EARLY_KEY: &str = "920205a5b7bf2115e6fc5c2942834f54";
    const RFC8448_EARLY_IV: &str = "6d475f0993c8e564610db2b9";
    const RFC8448_EARLY_RECORD: &str = "1703030017ab1df420e75c457a7cc5d2844f76d5aee4b4edbf049be0";

    fn key16(hex_key: &str) -> [u8; 16] {
        hex::decode(hex_key).unwrap().try_into().unwrap()
    }

    fn iv(hex_iv: &str) -> Iv {
        let bytes: [u8; 12] = hex::decode(hex_iv).unwrap().try_into().unwrap();
        Iv::from(bytes)
    }

    fn decrypt_record(key: [u8; 16], iv: Iv, record_hex: &str, seq: u64) -> (ContentType, Vec<u8>) {
        let record = hex::decode(record_hex).unwrap();
        let mut fragment = record[5..].to_vec();
        let mut dec = Tls13Decrypter {
            aead: crypto::aes::Aes128Gcm::new(&key),
            iv,
        };
        let inbound = InboundOpaqueMessage::new(ContentType::ApplicationData, ProtocolVersion::TLSv1_2, &mut fragment);
        let msg = dec.decrypt(inbound, seq).unwrap();
        (msg.typ, msg.payload.to_vec())
    }

    #[test]
    fn rfc8448_server_handshake_record() {
        let (typ, payload) = decrypt_record(
            key16(RFC8448_SERVER_HANDSHAKE_KEY),
            iv(RFC8448_SERVER_HANDSHAKE_IV),
            RFC8448_SERVER_HANDSHAKE_RECORD,
            0,
        );
        assert_eq!(typ, ContentType::Handshake);
        assert_eq!(payload, hex::decode(RFC8448_SERVER_HANDSHAKE_PAYLOAD).unwrap());
        // Re-encrypting the recovered plaintext must reproduce the trace.
        let mut enc = Tls13Encrypter {
            aead: crypto::aes::Aes128Gcm::new(&key16(RFC8448_SERVER_HANDSHAKE_KEY)),
            iv: iv(RFC8448_SERVER_HANDSHAKE_IV),
        };
        let chunks = [payload.as_slice()];
        let outbound = OutboundPlainMessage {
            typ: ContentType::Handshake,
            version: ProtocolVersion::TLSv1_3,
            payload: OutboundChunks::new(&chunks),
        };
        let opaque = enc.encrypt(outbound, 0).unwrap();
        assert_eq!(
            opaque.payload.as_ref(),
            &hex::decode(RFC8448_SERVER_HANDSHAKE_RECORD).unwrap()[5..]
        );
    }

    #[test]
    fn rfc8448_client_finished_record() {
        let (typ, payload) = decrypt_record(
            key16(RFC8448_CLIENT_HANDSHAKE_KEY),
            iv(RFC8448_CLIENT_HANDSHAKE_IV),
            RFC8448_CLIENT_HANDSHAKE_RECORD,
            0,
        );
        assert_eq!(typ, ContentType::Handshake);
        assert_eq!(payload, hex::decode(RFC8448_CLIENT_HANDSHAKE_PAYLOAD).unwrap());
    }

    #[test]
    fn rfc8448_application_data_records() {
        let plaintext: Vec<u8> = (0..50).collect();

        let mut enc = Tls13Encrypter {
            aead: crypto::aes::Aes128Gcm::new(&key16(RFC8448_CLIENT_APP_KEY)),
            iv: iv(RFC8448_CLIENT_APP_IV),
        };
        let chunks = [plaintext.as_slice()];
        let outbound = OutboundPlainMessage {
            typ: ContentType::ApplicationData,
            version: ProtocolVersion::TLSv1_3,
            payload: OutboundChunks::new(&chunks),
        };
        let opaque = enc.encrypt(outbound, 0).unwrap();
        assert_eq!(opaque.payload.as_ref(), &hex::decode(RFC8448_CLIENT_APP_RECORD).unwrap()[5..]);

        // The server sent a NewSessionTicket under the application keys
        // before this record, so the application-data sequence number is 1.
        let (typ, payload) = decrypt_record(
            key16(RFC8448_SERVER_APP_KEY),
            iv(RFC8448_SERVER_APP_IV),
            RFC8448_SERVER_APP_RECORD,
            1,
        );
        assert_eq!(typ, ContentType::ApplicationData);
        assert_eq!(payload, plaintext);
    }

    #[test]
    fn rfc8448_early_data_record() {
        let plaintext = b"ABCDEF";
        let mut enc = Tls13Encrypter {
            aead: crypto::aes::Aes128Gcm::new(&key16(RFC8448_EARLY_KEY)),
            iv: iv(RFC8448_EARLY_IV),
        };
        let chunks = [&plaintext[..]];
        let outbound = OutboundPlainMessage {
            typ: ContentType::ApplicationData,
            version: ProtocolVersion::TLSv1_3,
            payload: OutboundChunks::new(&chunks),
        };
        let opaque = enc.encrypt(outbound, 0).unwrap();
        assert_eq!(opaque.payload.as_ref(), &hex::decode(RFC8448_EARLY_RECORD).unwrap()[5..]);

        let (typ, payload) = decrypt_record(key16(RFC8448_EARLY_KEY), iv(RFC8448_EARLY_IV), RFC8448_EARLY_RECORD, 0);
        assert_eq!(typ, ContentType::ApplicationData);
        assert_eq!(payload, plaintext);
    }

    #[test]
    fn decrypter_rejects_short_record() {
        let mut dec = Tls13Decrypter {
            aead: crypto::aes::Aes128Gcm::new(&[0x24; 16]),
            iv: Iv::from(IV_BYTES),
        };
        let mut buf = [0u8; 8];
        let inbound = InboundOpaqueMessage::new(ContentType::ApplicationData, ProtocolVersion::TLSv1_2, &mut buf);
        assert!(matches!(dec.decrypt(inbound, 1), Err(Error::DecryptError)));
    }
}
