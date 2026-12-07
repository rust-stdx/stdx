//! HMAC implementations for rustls.
//!
//! Provides the [`rustls::crypto::hmac::Hmac`] implementations used by the
//! TLS 1.3 key schedule (via `HkdfUsingHmac`): HMAC-SHA256 and HMAC-SHA384,
//! backed by [`crypto::hmac`].

use rustls::crypto::hmac::{Hmac as HmacTrait, Key, Tag};

const SHA256_OUTPUT: usize = 32;
const SHA384_OUTPUT: usize = 48;

/// HMAC-SHA256.
#[derive(Debug)]
pub(crate) struct Sha256Hmac;

impl HmacTrait for Sha256Hmac {
    fn with_key(&self, key: &[u8]) -> Box<dyn Key> {
        Box::new(Sha256HmacKey(crypto::hmac::Hmac::<crypto::sha2::Sha256>::new(key)))
    }

    fn hash_output_len(&self) -> usize {
        SHA256_OUTPUT
    }
}

struct Sha256HmacKey(crypto::hmac::Hmac<crypto::sha2::Sha256>);

impl Key for Sha256HmacKey {
    fn sign_concat(&self, first: &[u8], middle: &[&[u8]], last: &[u8]) -> Tag {
        let mut ctx = self.0.clone();
        ctx.update(first);
        for chunk in middle {
            ctx.update(chunk);
        }
        ctx.update(last);
        Tag::new(ctx.finalize().as_ref())
    }

    fn tag_len(&self) -> usize {
        SHA256_OUTPUT
    }
}

/// HMAC-SHA384.
#[derive(Debug)]
pub(crate) struct Sha384Hmac;

impl HmacTrait for Sha384Hmac {
    fn with_key(&self, key: &[u8]) -> Box<dyn Key> {
        Box::new(Sha384HmacKey(crypto::hmac::Hmac::<crypto::sha2::Sha384>::new(key)))
    }

    fn hash_output_len(&self) -> usize {
        SHA384_OUTPUT
    }
}

struct Sha384HmacKey(crypto::hmac::Hmac<crypto::sha2::Sha384>);

impl Key for Sha384HmacKey {
    fn sign_concat(&self, first: &[u8], middle: &[&[u8]], last: &[u8]) -> Tag {
        let mut ctx = self.0.clone();
        ctx.update(first);
        for chunk in middle {
            ctx.update(chunk);
        }
        ctx.update(last);
        Tag::new(ctx.finalize().as_ref())
    }

    fn tag_len(&self) -> usize {
        SHA384_OUTPUT
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_sha256(key: &[u8], data: &[u8], expected: &str) {
        let tag = Sha256Hmac.with_key(key).sign(&[data]);
        assert_eq!(hex::encode(tag.as_ref()), expected);
    }

    fn assert_sha384(key: &[u8], data: &[u8], expected: &str) {
        let tag = Sha384Hmac.with_key(key).sign(&[data]);
        assert_eq!(hex::encode(tag.as_ref()), expected);
    }

    /// All seven test cases from RFC 4231 section 4, for both hashes used by
    /// the TLS 1.3 cipher suites.
    #[test]
    fn hmac_rfc4231_test_cases() {
        // RFC 4231 §4.2: key = 20 x 0x0b, data = "Hi There".
        let key = [0x0b; 20];
        assert_sha256(
            &key,
            b"Hi There",
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7",
        );
        assert_sha384(
            &key,
            b"Hi There",
            "afd03944d84895626b0825f4ab46907f15f9dadbe4101ec682aa034c7cebc59c\
             faea9ea9076ede7f4af152e8b2fa9cb6",
        );

        // RFC 4231 §4.3: short key, "what do ya want for nothing?".
        assert_sha256(
            b"Jefe",
            b"what do ya want for nothing?",
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843",
        );
        assert_sha384(
            b"Jefe",
            b"what do ya want for nothing?",
            "af45d2e376484031617f78d2b58a6b1b9c7ef464f5a01b47e42ec3736322445e\
             8e2240ca5e69e2c78b3239ecfab21649",
        );

        // RFC 4231 §4.4: 20-byte key and 50-byte data.
        let key = [0xaa; 20];
        let data = [0xdd; 50];
        assert_sha256(&key, &data, "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe");
        assert_sha384(
            &key,
            &data,
            "88062608d3e6ad8a0aa2ace014c8a86f0aa635d947ac9febe83ef4e55966144b\
             2a5ab39dc13814b94e3ab6e101a34f27",
        );

        // RFC 4231 §4.5: key 0x01..0x19 and 50-byte data.
        let key: Vec<u8> = (1..=25).collect();
        let data = [0xcd; 50];
        assert_sha256(&key, &data, "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b");
        assert_sha384(
            &key,
            &data,
            "3e8a69b7783c25851933ab6290af6ca77a9981480850009cc5577c6e1f573b4e\
             6801dd23c4a7d679ccf8a386c674cffb",
        );

        // RFC 4231 §4.6: truncation of output to 128 bits. Compare the
        // prefix because the provider returns the full HMAC tag.
        let key = [0x0c; 20];
        let tag = Sha256Hmac.with_key(&key).sign(&[b"Test With Truncation"]);
        assert_eq!(
            &tag.as_ref()[..16],
            &hex::decode("a3b6167473100ee06e0c796c2955552b").unwrap()[..]
        );
        let tag = Sha384Hmac.with_key(&key).sign(&[b"Test With Truncation"]);
        assert_eq!(
            &tag.as_ref()[..16],
            &hex::decode("3abf34c3503b2a23a46efc619baef897").unwrap()[..]
        );

        // RFC 4231 §4.7: 131-byte key, message shorter than a block.
        let key = [0xaa; 131];
        let data = b"Test Using Larger Than Block-Size Key - Hash Key First";
        assert_sha256(&key, data, "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54");
        assert_sha384(
            &key,
            data,
            "4ece084485813e9088d2c63a041bc5b44f9ef1012a2b588f3cd11f05033ac4c6\
             0c2ef6ab4030fe8296248df163f44952",
        );

        // RFC 4231 §4.8: 131-byte key and a long message.
        let data = b"This is a test using a larger than block-size key and a larger \
                     than block-size data. The key needs to be hashed before being used \
                     by the HMAC algorithm.";
        assert_sha256(&key, data, "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2");
        assert_sha384(
            &key,
            data,
            "6617178e941f020d351e2f254e8fd32c602420feb0b8fb9adccebb82461e99c5\
             a678cc31e799176d3860e6110c46523e",
        );
    }

    #[test]
    fn sign_concat_matches_sign() {
        let key = b"some key";
        let parts: [&[u8]; 3] = [b"hello", b" ", b"world"];
        let concat = Sha256Hmac.with_key(key).sign(&parts);
        // `sign` delegates to `sign_concat`; check a manual join agrees.
        let joined = [parts[0], parts[1], parts[2]].concat();
        assert_eq!(concat.as_ref(), Sha256Hmac.with_key(key).sign(&[&joined]).as_ref());
    }
}
