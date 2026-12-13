//! Key exchange groups for this provider.
//!
//! Post-quantum hybrids are offered first:
//!
//! * `X25519MLKEM768` (preferred), combining X25519 with ML-KEM-768.
//! * `SecP384r1MLKEM1024`, combining secp384r1 with ML-KEM-1024.
//! * `MLKEM1024X448`, combining X448 with ML-KEM-1024. This group is defined
//!   by `draft-preussmattsson-tls-mlkem1024-x448-01`, an individual
//!   Informational draft, and is **not** an RFC.
//!
//! The first two are standardized in RFC 10024. They are followed by two
//! classical fallbacks: `X448` (RFC 7748), offered just before the final
//! `secp521r1` (NIST P-521) group. `X448` is also the classical half of
//! `MLKEM1024X448`; `X25519` and `secp384r1` remain internal components of the
//! other hybrids and are deliberately **not** offered as standalone TLS
//! groups. A peer that supports none of the five offered groups cannot
//! complete a handshake with [`crate::default_provider`].
//!
//! `secp256r1` (NIST P-256) is implemented here but is not part of the default
//! list. It is only added by [`crate::p256_provider`], a compatibility profile
//! for peers that support no stronger group.

use core::marker::PhantomData;

use crypto::{
    curve448::x448,
    curve25519::x25519,
    mlkem::{
        CIPHERTEXT_SIZE_768, CIPHERTEXT_SIZE_1024, PUBLIC_KEY_SIZE_768, PUBLIC_KEY_SIZE_1024, PublicKey768,
        PublicKey1024, SecretKey768, SecretKey1024,
    },
};
use rustls::{
    Error, NamedGroup, PeerMisbehaved, ProtocolVersion,
    crypto::{ActiveKeyExchange, CompletedKeyExchange, SharedSecret, SupportedKxGroup},
    ffdhe_groups::FfdheGroup,
};

const INVALID_KEY_SHARE: Error = Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare);
const RANDOM_FAILURE: Error = Error::FailedToGetRandomBytes;

/// All key exchange groups supported by this provider, in preference order.
///
/// `X25519MLKEM768` comes first, so a key share for it is sent by default in
/// the client hello. The post-quantum hybrids are preferred; `X448` is offered
/// next as the first classical fallback, and `secp521r1` is offered last for
/// peers that support neither a hybrid nor X448.
pub(crate) static KX_GROUPS: &[&dyn SupportedKxGroup] =
    &[X25519MLKEM768, SECP384R1MLKEM1024, MLKEM1024X448, &X448, &SECP521R1];

/// X25519 (RFC 7748) Diffie-Hellman key exchange.
#[derive(Debug)]
pub(crate) struct X25519;

impl SupportedKxGroup for X25519 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let secret = x25519::SecretKey::generate().map_err(|_| RANDOM_FAILURE)?;
        let pub_key = secret.public_key().to_bytes();
        Ok(Box::new(ActiveX25519 {
            secret,
            pub_key,
        }))
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X25519
    }
}

struct ActiveX25519 {
    secret: x25519::SecretKey,
    pub_key: [u8; 32],
}

impl ActiveKeyExchange for ActiveX25519 {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, Error> {
        let peer_pub_key: [u8; 32] = peer_pub_key.try_into().map_err(|_| INVALID_KEY_SHARE)?;
        let peer = x25519::PublicKey::from_bytes(&peer_pub_key);
        let secret = self.secret.ecdh(&peer).map_err(|_| INVALID_KEY_SHARE)?;
        Ok(SharedSecret::from(&secret[..]))
    }

    fn pub_key(&self) -> &[u8] {
        &self.pub_key
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X25519
    }
}

/// X448 (RFC 7748) Diffie-Hellman key exchange.
///
/// Offered as a standalone classical group just before [`SECP521R1`], and used
/// as the classical half of [`MLKEM1024X448`].
#[derive(Debug)]
pub(crate) struct X448;

impl SupportedKxGroup for X448 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let secret = x448::SecretKey::generate().map_err(|_| RANDOM_FAILURE)?;
        let pub_key = secret.public_key().to_bytes();
        Ok(Box::new(ActiveX448 {
            secret,
            pub_key,
        }))
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::X448
    }
}

struct ActiveX448 {
    secret: x448::SecretKey,
    pub_key: [u8; 56],
}

impl ActiveKeyExchange for ActiveX448 {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, Error> {
        let peer_pub_key: [u8; 56] = peer_pub_key.try_into().map_err(|_| INVALID_KEY_SHARE)?;
        let peer = x448::PublicKey::from_bytes(&peer_pub_key);
        let secret = self.secret.ecdh(&peer).map_err(|_| INVALID_KEY_SHARE)?;
        Ok(SharedSecret::from(&secret[..]))
    }

    fn pub_key(&self) -> &[u8] {
        &self.pub_key
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::X448
    }
}

/// A NIST (short Weierstrass) curve usable as an ECDHE group.
///
/// This is a local trait, so it can be implemented directly on the (foreign)
/// `crypto` secret-key types; [`NistGroup`] is the rustls `SupportedKxGroup`.
pub(crate) trait NistCurve: Send + Sync + Sized + 'static {
    /// The parsed peer public key.
    type PublicKey;
    /// The uncompressed SEC1 public-key encoding.
    type PublicBytes: AsRef<[u8]> + Send + Sync + 'static;
    /// A raw ECDH shared secret.
    type SharedSecret: AsRef<[u8]> + Send + Sync + 'static;

    /// The TLS `NamedGroup`.
    const NAME: NamedGroup;
    /// Length of the uncompressed SEC1 public key (`65`, `97`, or `133`).
    const PUBLIC_KEY_LEN: usize;

    /// Generates a fresh ephemeral secret key.
    fn generate() -> Result<Self, Error>;

    /// Returns the uncompressed SEC1 public-key encoding.
    fn public_bytes(&self) -> Self::PublicBytes;

    /// Parses a peer's SEC1 public key.
    fn parse_public(bytes: &[u8]) -> Result<Self::PublicKey, Error>;

    /// Computes the ECDH shared secret with `peer`.
    fn ecdh(&self, peer: &Self::PublicKey) -> Result<Self::SharedSecret, Error>;
}

impl NistCurve for crypto::p384::SecretKey {
    type PublicKey = crypto::p384::PublicKey;
    type PublicBytes = [u8; 97];
    type SharedSecret = [u8; 48];

    const NAME: NamedGroup = NamedGroup::secp384r1;
    const PUBLIC_KEY_LEN: usize = 97;

    fn generate() -> Result<Self, Error> {
        crypto::p384::SecretKey::generate().map_err(|_| RANDOM_FAILURE)
    }

    fn public_bytes(&self) -> [u8; 97] {
        self.public_key().to_bytes()
    }

    fn parse_public(bytes: &[u8]) -> Result<Self::PublicKey, Error> {
        crypto::p384::PublicKey::from_bytes(bytes).map_err(|_| INVALID_KEY_SHARE)
    }

    fn ecdh(&self, peer: &Self::PublicKey) -> Result<[u8; 48], Error> {
        crypto::p384::SecretKey::ecdh(self, peer).map_err(|_| INVALID_KEY_SHARE)
    }
}

impl NistCurve for crypto::p256::SecretKey {
    type PublicKey = crypto::p256::PublicKey;
    type PublicBytes = [u8; 65];
    type SharedSecret = [u8; 32];

    const NAME: NamedGroup = NamedGroup::secp256r1;
    const PUBLIC_KEY_LEN: usize = 65;

    fn generate() -> Result<Self, Error> {
        crypto::p256::SecretKey::generate().map_err(|_| RANDOM_FAILURE)
    }

    fn public_bytes(&self) -> [u8; 65] {
        self.public_key().to_bytes()
    }

    fn parse_public(bytes: &[u8]) -> Result<Self::PublicKey, Error> {
        crypto::p256::PublicKey::from_bytes(bytes).map_err(|_| INVALID_KEY_SHARE)
    }

    fn ecdh(&self, peer: &Self::PublicKey) -> Result<[u8; 32], Error> {
        crypto::p256::SecretKey::ecdh(self, peer).map_err(|_| INVALID_KEY_SHARE)
    }
}

impl NistCurve for crypto::p521::SecretKey {
    type PublicKey = crypto::p521::PublicKey;
    type PublicBytes = [u8; 133];
    type SharedSecret = [u8; 66];

    const NAME: NamedGroup = NamedGroup::secp521r1;
    const PUBLIC_KEY_LEN: usize = 133;

    fn generate() -> Result<Self, Error> {
        crypto::p521::SecretKey::generate().map_err(|_| RANDOM_FAILURE)
    }

    fn public_bytes(&self) -> [u8; 133] {
        self.public_key().to_bytes()
    }

    fn parse_public(bytes: &[u8]) -> Result<Self::PublicKey, Error> {
        crypto::p521::PublicKey::from_bytes(bytes).map_err(|_| INVALID_KEY_SHARE)
    }

    fn ecdh(&self, peer: &Self::PublicKey) -> Result<[u8; 66], Error> {
        crypto::p521::SecretKey::ecdh(self, peer).map_err(|_| INVALID_KEY_SHARE)
    }
}

/// A NIST ECDHE `SupportedKxGroup` for a curve `K`.
pub(crate) struct NistGroup<K: NistCurve>(PhantomData<K>);

impl<K: NistCurve> SupportedKxGroup for NistGroup<K> {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let secret = K::generate()?;
        let pub_key = secret.public_bytes();
        Ok(Box::new(ActiveNist {
            secret,
            pub_key,
        }))
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn name(&self) -> NamedGroup {
        K::NAME
    }
}

impl<K: NistCurve> core::fmt::Debug for NistGroup<K> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(core::any::type_name::<K>())
    }
}

struct ActiveNist<K: NistCurve> {
    secret: K,
    pub_key: K::PublicBytes,
}

impl<K: NistCurve> ActiveKeyExchange for ActiveNist<K> {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, Error> {
        // TLS 1.3 (RFC 8446 section 4.2.8.2) requires the uncompressed
        // SEC1 point encoding for NIST curves. The underlying parser
        // also accepts the compressed form, so reject it explicitly to
        // match rustls' own providers.
        if peer_pub_key.len() != K::PUBLIC_KEY_LEN || peer_pub_key.first() != Some(&0x04) {
            return Err(INVALID_KEY_SHARE);
        }
        let peer = K::parse_public(peer_pub_key)?;
        let secret = self.secret.ecdh(&peer)?;
        Ok(SharedSecret::from(secret.as_ref()))
    }

    fn pub_key(&self) -> &[u8] {
        self.pub_key.as_ref()
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn group(&self) -> NamedGroup {
        K::NAME
    }
}

/// secp384r1 (NIST P-384) ECDHE, used as the classical half of
/// [`SECP384R1MLKEM1024`].
///
/// It is not offered as a standalone TLS group.
pub(crate) static SECP384R1: NistGroup<crypto::p384::SecretKey> = NistGroup(PhantomData);

/// secp521r1 (NIST P-521) ECDHE, offered last as the classical fallback for
/// peers that support none of the post-quantum hybrids or X448.
pub(crate) static SECP521R1: NistGroup<crypto::p521::SecretKey> = NistGroup(PhantomData);

/// secp256r1 (NIST P-256) ECDHE.
///
/// Not offered by [`crate::default_provider`]; only
/// [`crate::p256_provider`] appends it, as a last-resort compatibility
/// fallback.
pub(crate) static SECP256R1: NistGroup<crypto::p256::SecretKey> = NistGroup(PhantomData);

/// ML-KEM-768 (FIPS 203) as a key-encapsulation component.
///
/// This is not offered as a standalone TLS group; it is only used as the
/// post-quantum half of [`X25519MLKEM768`].
#[derive(Debug)]
struct MlKem768;

impl SupportedKxGroup for MlKem768 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let (secret, public) = SecretKey768::generate().map_err(|_| RANDOM_FAILURE)?;
        let pub_key = public.to_bytes();
        Ok(Box::new(ActiveMlKem768 {
            secret,
            pub_key,
        }))
    }

    fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
        let client_share: [u8; PUBLIC_KEY_SIZE_768] = client_share.try_into().map_err(|_| INVALID_KEY_SHARE)?;
        // FIPS 203 section 7.2: an encapsulation key whose `t̂` is not canonical is a peer misbehaviour.
        let public = PublicKey768::from_bytes(&client_share).map_err(|_| INVALID_KEY_SHARE)?;
        let (secret, ciphertext) = public.encapsulate().map_err(|_| RANDOM_FAILURE)?;

        Ok(CompletedKeyExchange {
            group: self.name(),
            pub_key: ciphertext.to_vec(),
            secret: SharedSecret::from(&secret[..]),
        })
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::MLKEM768
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

struct ActiveMlKem768 {
    secret: SecretKey768,
    pub_key: [u8; PUBLIC_KEY_SIZE_768],
}

impl ActiveKeyExchange for ActiveMlKem768 {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, Error> {
        let ciphertext: [u8; CIPHERTEXT_SIZE_768] = peer_pub_key.try_into().map_err(|_| INVALID_KEY_SHARE)?;
        let secret = self.secret.decapsulate(&ciphertext).map_err(|_| INVALID_KEY_SHARE)?;
        Ok(SharedSecret::from(&secret[..]))
    }

    fn pub_key(&self) -> &[u8] {
        &self.pub_key
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::MLKEM768
    }
}

/// ML-KEM-1024 (FIPS 203) as a key-encapsulation component.
///
/// This is not offered as a standalone TLS group; it is only used as the
/// post-quantum half of [`SECP384R1MLKEM1024`].
#[derive(Debug)]
struct MlKem1024;

impl SupportedKxGroup for MlKem1024 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let (secret, public) = SecretKey1024::generate().map_err(|_| RANDOM_FAILURE)?;
        let pub_key = public.to_bytes();
        Ok(Box::new(ActiveMlKem1024 {
            secret,
            pub_key,
        }))
    }

    fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
        let client_share: [u8; PUBLIC_KEY_SIZE_1024] = client_share.try_into().map_err(|_| INVALID_KEY_SHARE)?;
        // FIPS 203 section 7.2: an encapsulation key whose `t̂` is not canonical is a peer misbehaviour.
        let public = PublicKey1024::from_bytes(&client_share).map_err(|_| INVALID_KEY_SHARE)?;
        let (secret, ciphertext) = public.encapsulate().map_err(|_| RANDOM_FAILURE)?;

        Ok(CompletedKeyExchange {
            group: self.name(),
            pub_key: ciphertext.to_vec(),
            secret: SharedSecret::from(&secret[..]),
        })
    }

    fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
        None
    }

    fn name(&self) -> NamedGroup {
        NamedGroup::MLKEM1024
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

struct ActiveMlKem1024 {
    secret: SecretKey1024,
    pub_key: [u8; PUBLIC_KEY_SIZE_1024],
}

impl ActiveKeyExchange for ActiveMlKem1024 {
    fn complete(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, Error> {
        let ciphertext: [u8; CIPHERTEXT_SIZE_1024] = peer_pub_key.try_into().map_err(|_| INVALID_KEY_SHARE)?;
        let secret = self.secret.decapsulate(&ciphertext).map_err(|_| INVALID_KEY_SHARE)?;
        Ok(SharedSecret::from(&secret[..]))
    }

    fn pub_key(&self) -> &[u8] {
        &self.pub_key
    }

    fn group(&self) -> NamedGroup {
        NamedGroup::MLKEM1024
    }
}

/// The `X25519MLKEM768` post-quantum hybrid group.
///
/// The client share is `ML-KEM-768 encapsulation key || X25519 public key`
/// and the server share is `ML-KEM-768 ciphertext || X25519 public key`. The
/// combined shared secret is `ML-KEM-768 shared secret || X25519 shared
/// secret`.
pub(crate) static X25519MLKEM768: &dyn SupportedKxGroup = &crate::hybrid_key_exchange::Hybrid {
    classical: &X25519,
    post_quantum: &MlKem768,
    name: NamedGroup::X25519MLKEM768,
    layout: crate::hybrid_key_exchange::Layout {
        classical_share_len: 32,
        post_quantum_client_share_len: PUBLIC_KEY_SIZE_768,
        post_quantum_server_share_len: CIPHERTEXT_SIZE_768,
        post_quantum_first: true,
    },
};

/// The `SecP384r1MLKEM1024` post-quantum hybrid group (RFC 10024).
///
/// `NamedGroup::secp384r1MLKEM1024` requires rustls 0.23.49 or later. Do not
/// spell the name as `NamedGroup::Unknown(0x11ed)` instead: rustls matches
/// groups by `NamedGroup` equality against the variant its parser produces
/// from the wire, and `Unknown(0x11ed)` never equals
/// `NamedGroup::secp384r1MLKEM1024`. The handshake would fail with
/// `NoKxGroupsInCommon` (server) or `WrongGroupForKeyShare` (client).
///
/// The client share is `secp384r1 public key || ML-KEM-1024 encapsulation
/// key` and the server share is `secp384r1 public key || ML-KEM-1024
/// ciphertext`. The combined shared secret is `ECDHE shared secret ||
/// ML-KEM-1024 shared secret`.
pub(crate) static SECP384R1MLKEM1024: &dyn SupportedKxGroup = &crate::hybrid_key_exchange::Hybrid {
    classical: &SECP384R1,
    post_quantum: &MlKem1024,
    name: NamedGroup::secp384r1MLKEM1024,
    layout: crate::hybrid_key_exchange::Layout {
        classical_share_len: 97,
        post_quantum_client_share_len: PUBLIC_KEY_SIZE_1024,
        post_quantum_server_share_len: CIPHERTEXT_SIZE_1024,
        post_quantum_first: false,
    },
};

/// TLS `NamedGroup` code point for `MLKEM1024X448`
/// (`draft-preussmattsson-tls-mlkem1024-x448-01`, IANA value 4591/0x11EF).
///
/// rustls does not name this code point yet, so it is reported as
/// `NamedGroup::Unknown`. The `advertised_group_names_decode_to_themselves`
/// test guards against a future rustls release naming it without this crate
/// being updated to the named variant.
const MLKEM1024X448_GROUP: NamedGroup = NamedGroup::Unknown(0x11ef);

/// The `MLKEM1024X448` post-quantum hybrid group.
///
/// This group is defined by `draft-preussmattsson-tls-mlkem1024-x448-01`, an
/// individual Informational draft. It is not standardized in an RFC and is
/// not on the IETF Recommended list. The client share is `ML-KEM-1024
/// encapsulation key || X448 public key`; the server share is `ML-KEM-1024
/// ciphertext || X448 public key`; the combined shared secret is `ML-KEM-1024
/// shared secret || X448 shared secret`.
pub(crate) static MLKEM1024X448: &dyn SupportedKxGroup = &crate::hybrid_key_exchange::Hybrid {
    classical: &X448,
    post_quantum: &MlKem1024,
    name: MLKEM1024X448_GROUP,
    layout: crate::hybrid_key_exchange::Layout {
        classical_share_len: 56,
        post_quantum_client_share_len: PUBLIC_KEY_SIZE_1024,
        post_quantum_server_share_len: CIPHERTEXT_SIZE_1024,
        post_quantum_first: true,
    },
};

#[cfg(test)]
mod tests {
    use super::*;

    fn exercise(group: &'static dyn SupportedKxGroup) {
        let client = group.start().unwrap();
        let client_pub = client.pub_key().to_vec();

        let server = group.start_and_complete(&client_pub).unwrap();
        let client_secret = client.complete(&server.pub_key).unwrap();

        assert_eq!(client_secret.secret_bytes(), server.secret.secret_bytes());
        assert_eq!(group.name(), server.group);
    }

    #[test]
    fn x25519_round_trip() {
        exercise(&X25519);
        assert_eq!(X25519.start().unwrap().pub_key().len(), 32);
    }

    #[test]
    fn secp384r1_round_trip() {
        exercise(&SECP384R1);
        assert_eq!(SECP384R1.start().unwrap().pub_key().len(), 97);
    }

    #[test]
    fn secp521r1_round_trip() {
        exercise(&SECP521R1);

        let active = SECP521R1.start().unwrap();
        assert_eq!(active.pub_key().len(), 133);

        let peer = SECP521R1.start().unwrap();
        let shared = active.complete(peer.pub_key()).unwrap();
        assert_eq!(shared.secret_bytes().len(), 66);
    }

    #[test]
    fn x448_round_trip() {
        exercise(&X448);

        let active = X448.start().unwrap();
        assert_eq!(active.pub_key().len(), 56);
        assert_eq!(u16::from(X448.name()), 0x001e);

        let peer = X448.start().unwrap();
        let shared = active.complete(peer.pub_key()).unwrap();
        assert_eq!(shared.secret_bytes().len(), 56);
    }

    #[test]
    fn x448_rejects_malformed_shares() {
        for len in [0usize, 1, 55, 57, 112] {
            let active = X448.start().unwrap();
            let share = vec![0x01; len];
            assert!(
                matches!(
                    active.complete(&share),
                    Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
                ),
                "length {len} was not rejected as peer misbehaviour"
            );
        }
    }

    #[test]
    fn x448_rejects_low_order_peers() {
        let zero = [0u8; 56];
        let mut one = [0u8; 56];
        one[0] = 1;

        for peer in [zero, one] {
            let active = X448.start().unwrap();
            assert!(
                matches!(
                    active.complete(&peer),
                    Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
                ),
                "low-order X448 peer {peer:02x?} was not rejected"
            );
        }
    }

    #[test]
    fn mlkem1024_x448_round_trip() {
        exercise(MLKEM1024X448);

        // Draft layout: client share = ML-KEM-1024 ek (1568) || X448 pk (56).
        let client = MLKEM1024X448.start().unwrap();
        assert_eq!(client.pub_key().len(), 1624);

        // Server share = ML-KEM-1024 ct (1568) || X448 pk (56).
        let server = MLKEM1024X448.start_and_complete(client.pub_key()).unwrap();
        assert_eq!(server.pub_key.len(), 1624);

        // Shared secret = ML-KEM (32) || X448 (56).
        assert_eq!(server.secret.secret_bytes().len(), 88);
        assert_eq!(client.complete(&server.pub_key).unwrap().secret_bytes().len(), 88);
    }

    #[test]
    fn mlkem1024_x448_uses_iana_code_point() {
        assert_eq!(u16::from(MLKEM1024X448.name()), 0x11ef);
    }

    #[test]
    fn mlkem1024_x448_rejects_low_order_classical_share() {
        let active = MLKEM1024X448.start().unwrap();
        let mut combined = active.pub_key().to_vec();
        combined[PUBLIC_KEY_SIZE_1024..].fill(0);
        assert!(matches!(
            MLKEM1024X448.start_and_complete(&combined),
            Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
        ));
    }

    #[test]
    fn nist_group_rejects_compressed_points() {
        // TLS 1.3 requires the uncompressed point encoding. The underlying
        // parser also accepts compressed points, so the key exchange must
        // reject them explicitly.
        let active = SECP384R1.start().unwrap();
        let public = crypto::p384::PublicKey::from_bytes(active.pub_key()).unwrap();
        let compressed = public.to_compressed_bytes();
        assert!(active.complete(&compressed).is_err());

        // A correctly sized share with the wrong SEC1 prefix is also rejected.
        let active = SECP384R1.start().unwrap();
        let mut wrong_prefix = active.pub_key().to_vec();
        wrong_prefix[0] = 0x02;
        assert!(active.complete(&wrong_prefix).is_err());
    }

    #[test]
    fn secp521r1_rejects_compressed_points() {
        // As for P-384, TLS 1.3 requires the uncompressed SEC1 encoding even
        // though the underlying parser accepts the compressed form.
        let active = SECP521R1.start().unwrap();
        let public = crypto::p521::PublicKey::from_bytes(active.pub_key()).unwrap();
        let compressed = public.to_compressed_bytes();
        assert!(active.complete(&compressed).is_err());

        let active = SECP521R1.start().unwrap();
        let mut wrong_prefix = active.pub_key().to_vec();
        wrong_prefix[0] = 0x02;
        assert!(active.complete(&wrong_prefix).is_err());
    }

    #[test]
    fn secp521r1_matches_rfc5903_section_8_3() {
        // RFC 5903 Section 8.3 — 521-Bit Random ECP Group test vector.
        let i_priv = hex::decode_array::<66>(
            ("0037ade9319a89f4dabdb3ef411aaccca5123c61acab57b5393dce47608172a0\
              95aa85a30fe1c2952c6771d937ba9777f5957b2639bab072462f68c27a57382d\
              4a52")
                .as_bytes(),
        )
        .unwrap();
        let i_pub = hex::decode_array::<133>(
            ("040015417e84dbf28c0ad3c278713349dc7df153c897a1891bd98bab4357c9ecbe\
              e1e3bf42e00b8e380aeae57c2d107564941885942af5a7f4601723c4195d176c\
              ed3e017cae20b6641d2eeb695786d8c946146239d099e18e1d5a514c739d7cb4\
              a10ad8a788015ac405d7799dc75e7b7d5b6cf2261a6a7f1507438bf01beb6ca3\
              926f9582")
                .as_bytes(),
        )
        .unwrap();
        let r_priv = hex::decode_array::<66>(
            ("0145ba99a847af43793fdd0e872e7cdfa16be30fdc780f97bccc3f078380201e\
              9c677d600b343757a3bdbf2a3163e4c2f869cca7458aa4a4effc311f5cb15168\
              5eb9")
                .as_bytes(),
        )
        .unwrap();
        let r_pub = hex::decode_array::<133>(
            ("0400d0b3975ac4b799f5bea16d5e13e9af971d5e9b984c9f39728b5e5739735a21\
              9b97c356436adc6e95bb0352f6be64a6c2912d4ef2d0433ced2b6171640012d9\
              460f015c68226383956e3bd066e797b623c27ce0eac2f551a10c2c724d985207\
              7b87220b6536c5c408a1d2aebb8e86d678ae49cb57091f4732296579ab44fcd1\
              7f0fc56a")
                .as_bytes(),
        )
        .unwrap();
        let expected_shared = hex::decode_array::<66>(
            ("01144c7d79ae6956bc8edb8e7c787c4521cb086fa64407f97894e5e6b2d79b04\
              d1427e73ca4baa240a34786859810c06b3c715a3a8cc3151f2bee417996d19f3\
              ddea")
                .as_bytes(),
        )
        .unwrap();

        let i_key = crypto::p521::SecretKey::from_bytes(&i_priv).unwrap();
        let r_key = crypto::p521::SecretKey::from_bytes(&r_priv).unwrap();
        assert_eq!(i_key.public_key().to_bytes(), i_pub);
        assert_eq!(r_key.public_key().to_bytes(), r_pub);

        // Exercise the provider's TLS key-exchange path, including the
        // uncompressed SEC1 length and prefix validation.
        let i_active = ActiveNist {
            secret: i_key,
            pub_key: i_pub,
        };
        let shared = Box::new(i_active).complete(&r_pub).unwrap();
        assert_eq!(shared.secret_bytes(), expected_shared.as_slice());

        let r_active = ActiveNist {
            secret: r_key,
            pub_key: r_pub,
        };
        let shared = Box::new(r_active).complete(&i_pub).unwrap();
        assert_eq!(shared.secret_bytes(), expected_shared.as_slice());
    }

    #[test]
    fn secp521r1_wycheproof_ecdh_ecpoint() {
        // Google Wycheproof ECDH secp521r1 vectors, exercised through the
        // provider's key-exchange implementation rather than the raw curve.
        let data: json::Value<'_> = json::from_str(include_str!(
            "../crypto/testdata/wycheproof/testvectors_v1/ecdh_secp521r1_ecpoint_test.json"
        ))
        .unwrap();

        let mut valid_tested = 0u64;
        let mut invalid_tested = 0u64;
        let mut acceptable_tested = 0u64;

        for group in data["testGroups"].as_array().unwrap() {
            if group["curve"].as_str() != Some("secp521r1") {
                continue;
            }

            for test in group["tests"].as_array().unwrap() {
                let public = hex::decode(test["public"].as_str().unwrap()).unwrap();
                let private = hex::decode(test["private"].as_str().unwrap()).unwrap();
                let expected_shared = hex::decode(test["shared"].as_str().unwrap()).unwrap();
                let result = test["result"].as_str().unwrap();

                // Wycheproof may use shorter scalars; left-pad them to the
                // 66-byte P-521 field width.
                let mut private_key = [0u8; crypto::p521::SECRET_KEY_SIZE];
                let width = private_key.len();
                let effective_len = private.len().min(width);
                let skip = private.len().saturating_sub(effective_len);
                private_key[width - effective_len..].copy_from_slice(&private[skip..]);

                let shared = crypto::p521::SecretKey::from_bytes(&private_key)
                    .map_err(|_| INVALID_KEY_SHARE)
                    .and_then(|secret| {
                        let active = ActiveNist {
                            pub_key: secret.public_key().to_bytes(),
                            secret,
                        };
                        Box::new(active).complete(&public)
                    });

                match result {
                    "valid" => {
                        let shared = shared.unwrap_or_else(|_| {
                            panic!("wycheproof ECDH P-521 tcId={} expected valid but failed", test["tcId"])
                        });
                        assert_eq!(
                            shared.secret_bytes(),
                            expected_shared.as_slice(),
                            "wycheproof ECDH P-521 tcId={}",
                            test["tcId"]
                        );
                        valid_tested += 1;
                    }
                    "invalid" => {
                        assert!(
                            shared.is_err(),
                            "wycheproof ECDH P-521 tcId={} expected invalid but passed",
                            test["tcId"]
                        );
                        invalid_tested += 1;
                    }
                    _ => acceptable_tested += 1,
                }
            }
        }

        assert!(valid_tested > 0, "no valid ECDH P-521 wycheproof tests were run");
        assert!(invalid_tested > 0, "no invalid ECDH P-521 wycheproof tests were run");
        assert!(acceptable_tested > 0, "no acceptable ECDH P-521 wycheproof tests were run");
    }

    #[test]
    fn x25519_mlkem768_round_trip() {
        exercise(X25519MLKEM768);

        // Client share: ML-KEM-768 encapsulation key (1184) + X25519 public key (32).
        let client = X25519MLKEM768.start().unwrap();
        assert_eq!(client.pub_key().len(), 1216);

        // Server share: ML-KEM-768 ciphertext (1088) + X25519 public key (32).
        let server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
        assert_eq!(server.pub_key.len(), 1120);
    }

    #[test]
    fn secp384r1_mlkem1024_round_trip() {
        exercise(SECP384R1MLKEM1024);

        // RFC 10024: client share = secp384r1 (97) || ML-KEM-1024 ek (1568).
        let client = SECP384R1MLKEM1024.start().unwrap();
        assert_eq!(client.pub_key().len(), 1665);
        assert!(crypto::p384::PublicKey::from_bytes(&client.pub_key()[..97]).is_ok());

        // Server share = secp384r1 (97) || ML-KEM-1024 ct (1568).
        let server = SECP384R1MLKEM1024.start_and_complete(client.pub_key()).unwrap();
        assert_eq!(server.pub_key.len(), 1665);
        assert!(crypto::p384::PublicKey::from_bytes(&server.pub_key[..97]).is_ok());

        // Shared secret = ECDHE (48) || ML-KEM (32).
        assert_eq!(server.secret.secret_bytes().len(), 80);
        assert_eq!(client.complete(&server.pub_key).unwrap().secret_bytes().len(), 80);
    }

    #[test]
    fn secp384r1_mlkem1024_uses_rfc10024_code_point() {
        assert_eq!(u16::from(SECP384R1MLKEM1024.name()), 0x11ed);
    }

    /// rustls matches key exchange groups by `NamedGroup` equality and decodes
    /// the peer's code points with `NamedGroup::from`, which returns a named
    /// variant for every group the rustls version in use knows about. A group
    /// that reports `NamedGroup::Unknown(x)` for a code point rustls has named
    /// never matches, and the handshake fails with
    /// `PeerIncompatible::NoKxGroupsInCommon`. Every advertised name must
    /// therefore decode to itself; this fails when a rustls update names a
    /// code point that this crate still spells as `NamedGroup::Unknown`.
    #[test]
    fn advertised_group_names_decode_to_themselves() {
        let all: [&dyn SupportedKxGroup; 6] = [
            X25519MLKEM768,
            SECP384R1MLKEM1024,
            MLKEM1024X448,
            &X448,
            &SECP521R1,
            &SECP256R1,
        ];
        for group in all {
            let name = group.name();
            assert_eq!(
                NamedGroup::from(u16::from(name)),
                name,
                "{name:?} (0x{:04x}) is not the variant rustls decodes for this code point",
                u16::from(name),
            );
        }
    }

    #[test]
    fn kx_groups_are_pq_first_then_x448_then_p521_fallback() {
        let names: Vec<u16> = KX_GROUPS.iter().map(|group| u16::from(group.name())).collect();
        assert_eq!(names, [0x11ec, 0x11ed, 0x11ef, 0x001e, 0x0019]);
        assert_eq!(names.last(), Some(&0x0019), "secp521r1 must be offered last");
        assert!(names.contains(&0x001e), "X448 must be offered standalone");

        // P-256, P-384 and X25519 remain internal hybrid components only.
        assert!(!names.contains(&0x0017), "secp256r1 must not be offered standalone");
        assert!(!names.contains(&0x0018), "secp384r1 must not be offered standalone");
        assert!(!names.contains(&0x001d), "X25519 must not be offered standalone");

        for group in KX_GROUPS {
            assert!(group.usable_for_version(ProtocolVersion::TLSv1_3), "{:?}", group.name());
        }

        // The hybrids are TLS 1.3-only; the classical fallbacks are also usable
        // with TLS 1.2 at the algorithm level (the provider itself is TLS 1.3
        // only, so they are never negotiated there).
        assert!(!X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_2));
        assert!(!SECP384R1MLKEM1024.usable_for_version(ProtocolVersion::TLSv1_2));
        assert!(!MLKEM1024X448.usable_for_version(ProtocolVersion::TLSv1_2));
        assert!(X448.usable_for_version(ProtocolVersion::TLSv1_2));
        assert!(SECP521R1.usable_for_version(ProtocolVersion::TLSv1_2));
    }

    #[test]
    fn invalid_shares_are_rejected() {
        for group in KX_GROUPS {
            let active = group.start().unwrap();
            assert!(active.complete(&[0u8]).is_err(), "{:?}", group.name());
            assert!(group.start_and_complete(&[0u8]).is_err(), "{:?}", group.name());
        }
    }

    #[test]
    fn mlkem_rejects_non_canonical_encapsulation_key() {
        // A 12-bit coefficient equal to q (3329) is not a canonical `t̂` and
        // must be reported as peer misbehaviour, not accepted.
        let mut share = [0u8; PUBLIC_KEY_SIZE_768];
        share[0] = 0x01;
        share[1] = 0x0d; // first coefficient = 0x0d01 = 3329
        assert!(matches!(
            MlKem768.start_and_complete(&share),
            Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
        ));
    }

    #[test]
    fn hybrid_rejects_non_canonical_mlkem_share() {
        let active = X25519MLKEM768.start().unwrap();
        let mut combined = active.pub_key().to_vec();
        assert_eq!(combined.len(), 1216);
        combined[0] = 0x01;
        combined[1] = (combined[1] & 0xf0) | 0x0d;
        assert!(matches!(
            X25519MLKEM768.start_and_complete(&combined),
            Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
        ));
    }

    #[test]
    fn mlkem1024_matches_nist_fips203_vector() {
        // Official NIST FIPS 203 intermediate vector for ML-KEM-1024.
        let vector = include_str!("tests/assets/mlkem1024-nist-vector.txt");
        let field = |name: &str| -> Vec<u8> {
            vector
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(" = "))
                .map(|hex| hex::decode(hex).unwrap())
                .unwrap()
        };

        let dk: [u8; crypto::mlkem::SECRET_KEY_SIZE_1024] = field("dk").try_into().unwrap();
        let ek: [u8; PUBLIC_KEY_SIZE_1024] = field("ek").try_into().unwrap();
        let ct: [u8; CIPHERTEXT_SIZE_1024] = field("c").try_into().unwrap();
        let expected: [u8; crypto::mlkem::SHARED_SECRET_SIZE] = field("K").try_into().unwrap();

        let active = ActiveMlKem1024 {
            secret: SecretKey1024::from_bytes(&dk),
            pub_key: [0u8; PUBLIC_KEY_SIZE_1024],
        };
        let shared = Box::new(active).complete(&ct).unwrap();
        assert_eq!(shared.secret_bytes(), expected);

        // Server-side encapsulation against the NIST encapsulation key must
        // round-trip through the component's decapsulation path.
        let encapsulated = MlKem1024.start_and_complete(&ek).unwrap();
        assert_eq!(encapsulated.pub_key.len(), CIPHERTEXT_SIZE_1024);
        let active = ActiveMlKem1024 {
            secret: SecretKey1024::from_bytes(&dk),
            pub_key: [0u8; PUBLIC_KEY_SIZE_1024],
        };
        let decapsulated = Box::new(active).complete(&encapsulated.pub_key).unwrap();
        assert_eq!(encapsulated.secret.secret_bytes(), decapsulated.secret_bytes());
    }

    #[test]
    fn mlkem1024_rejects_non_canonical_encapsulation_key() {
        let mut share = [0u8; PUBLIC_KEY_SIZE_1024];
        share[0] = 0x01;
        share[1] = 0x0d; // first coefficient = 0x0d01 = 3329
        assert!(matches!(
            MlKem1024.start_and_complete(&share),
            Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
        ));
    }

    #[test]
    fn secp384r1_mlkem1024_rejects_non_canonical_mlkem_share() {
        let active = SECP384R1MLKEM1024.start().unwrap();
        let mut combined = active.pub_key().to_vec();
        assert_eq!(combined.len(), 1665);
        // The classical secp384r1 share occupies the first 97 bytes; the
        // ML-KEM-1024 encapsulation key follows.
        combined[97] = 0x01;
        combined[98] = (combined[98] & 0xf0) | 0x0d;
        assert!(matches!(
            SECP384R1MLKEM1024.start_and_complete(&combined),
            Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))
        ));
    }

    fn x25519_active(private: &[u8; 32]) -> ActiveX25519 {
        let secret = x25519::SecretKey::from_bytes(private);
        ActiveX25519 {
            pub_key: secret.public_key().to_bytes(),
            secret,
        }
    }

    fn x448_active(private: &[u8; 56]) -> ActiveX448 {
        let secret = x448::SecretKey::from_bytes(private);
        ActiveX448 {
            pub_key: secret.public_key().to_bytes(),
            secret,
        }
    }

    #[test]
    fn x25519_rfc7748_section_5_2() {
        // RFC 7748 §5.2 single-call test vectors.
        let vectors: [(&str, &str, &str); 2] = [
            (
                "a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4",
                "e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c",
                "c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552",
            ),
            (
                "4b66e9d4d1b4673c5ad22691957d6af5c11b6421e0ea01d42ca4169e7918ba0d",
                "e5210f12786811d3f4b7959d0538ae2c31dbe7106fc03c3efc4cd549c715a493",
                "95cbde9476e8907d7aade45cb4b873f88b595a68799fa152e6f8f7647aac7957",
            ),
        ];

        for (scalar, u, expected) in vectors {
            let scalar = hex::decode_array::<32>(scalar.as_bytes()).unwrap();
            let u = hex::decode_array::<32>(u.as_bytes()).unwrap();
            let expected = hex::decode_array::<32>(expected.as_bytes()).unwrap();
            let shared = Box::new(x25519_active(&scalar)).complete(&u).unwrap();
            assert_eq!(shared.secret_bytes(), expected);
        }
    }

    #[test]
    fn x448_rfc7748_section_5_2() {
        // RFC 7748 §5.2 single-call test vectors.
        let vectors: [(&[u8], &[u8], &[u8]); 2] = [
            (
                b"3d262fddf9ec8e88495266fea19a34d28882acef045104d0d1aae121\
                  700a779c984c24f8cdd78fbff44943eba368f54b29259a4f1c600ad3",
                b"06fce640fa3487bfda5f6cf2d5263f8aad88334cbd07437f020f08f9\
                  814dc031ddbdc38c19c6da2583fa5429db94ada18aa7a7fb4ef8a086",
                b"ce3e4ff95a60dc6697da1db1d85e6afbdf79b50a2412d7546d5f239f\
                  e14fbaadeb445fc66a01b0779d98223961111e21766282f73dd96b6f",
            ),
            (
                b"203d494428b8399352665ddca42f9de8fef600908e0d461cb021f8c5\
                  38345dd77c3e4806e25f46d3315c44e0a5b4371282dd2c8d5be3095f",
                b"0fbcc2f993cd56d3305b0b7d9e55d4c1a8fb5dbb52f8e9a1e9b6201b\
                  165d015894e56c4d3570bee52fe205e28a78b91cdfbde71ce8d157db",
                b"884a02576239ff7a2f2f63b2db6a9ff37047ac13568e1e30fe63c4a7\
                  ad1b3ee3a5700df34321d62077e63633c575c1c954514e99da7c179d",
            ),
        ];

        for (scalar, u, expected) in vectors {
            let scalar = hex::decode_array::<56>(scalar).unwrap();
            let u = hex::decode_array::<56>(u).unwrap();
            let expected = hex::decode_array::<56>(expected).unwrap();
            let shared = Box::new(x448_active(&scalar)).complete(&u).unwrap();
            assert_eq!(shared.secret_bytes(), expected);
        }
    }

    #[test]
    fn x448_rfc7748_iterative_1_and_1000() {
        // RFC 7748 §5.2 iterative test vectors. The million-iteration vector
        // is covered separately and ignored by default.
        let initial = hex::decode_array::<56>(
            b"050000000000000000000000000000000000000000000000000000000\
              0000000000000000000000000000000000000000000000000000000",
        )
        .unwrap();

        let mut k = initial;
        let mut u = k;
        let shared = Box::new(x448_active(&k)).complete(&u).unwrap();
        assert_eq!(
            shared.secret_bytes(),
            hex::decode_array::<56>(
                b"3f482c8a9f19b01e6c46ee9711d9dc14fd4bf67af30765c2ae2b846a\
                  4d23a8cd0db897086239492caf350b51f833868b9bc2b3bca9cf4113",
            )
            .unwrap()
        );

        k = initial;
        u = k;
        for _ in 0..1000 {
            let next: [u8; 56] = Box::new(x448_active(&k))
                .complete(&u)
                .unwrap()
                .secret_bytes()
                .try_into()
                .unwrap();
            u = k;
            k = next;
        }
        assert_eq!(
            k,
            hex::decode_array::<56>(
                b"aa3b4749d55b9daf1e5b00288826c467274ce3ebbdd5c17b975e09d\
                  4af6c67cf10d087202db88286e2b79fceea3ec353ef54faa26e219f38",
            )
            .unwrap()
        );
    }

    #[test]
    #[ignore = "takes about 10 minutes in release mode; run with --release -- --ignored"]
    fn x448_rfc7748_iterative_1000000() {
        let initial = hex::decode_array::<56>(
            b"050000000000000000000000000000000000000000000000000000000\
              0000000000000000000000000000000000000000000000000000000",
        )
        .unwrap();

        let mut k = initial;
        let mut u = k;
        for _ in 0..1_000_000 {
            let next: [u8; 56] = Box::new(x448_active(&k))
                .complete(&u)
                .unwrap()
                .secret_bytes()
                .try_into()
                .unwrap();
            u = k;
            k = next;
        }
        assert_eq!(
            k,
            hex::decode_array::<56>(
                b"077f453681caca3693198420bbe515cae0002472519b3e67661a7e89c\
                  ab94695c8f4bcd66e61b9b9c946da8d524de3d69bd9d9d66b997e37",
            )
            .unwrap()
        );
    }

    #[test]
    fn x448_matches_openssl_non_canonical_vector() {
        // OpenSSL's X448 known-answer vector for a non-canonical public key.
        // RFC 7748 requires non-canonical u-coordinates to be reduced modulo
        // the field prime, not rejected.
        let private = hex::decode_array::<56>(
            b"9a8f4925d1519f5775cf46b04b5800d4ee9ee8bae8bc5565d498c28dd\
              9c9baf574a9419744897391006382a6f127ab1d9ac2d8c0a598726b",
        )
        .unwrap();
        let shared = Box::new(x448_active(&private)).complete(&[0xff; 56]).unwrap();
        assert_eq!(
            hex::encode(shared.secret_bytes()),
            "66e2e682b1f8e68c809f1bb3e406bd826921d9c1a5bfbfcbab7ae72feecee63660eabd54934f3382061d17607f581a90bdac917a064959fb"
        );
    }

    #[test]
    fn x25519_rfc7748_section_6_1() {
        // RFC 7748 §6.1 Diffie-Hellman test vector.
        let a = hex::decode_array::<32>(b"77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a").unwrap();
        let a_pub =
            hex::decode_array::<32>(b"8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a").unwrap();
        let b = hex::decode_array::<32>(b"5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb").unwrap();
        let b_pub =
            hex::decode_array::<32>(b"de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f").unwrap();
        let expected =
            hex::decode_array::<32>(b"4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742").unwrap();

        let alice = x25519_active(&a);
        assert_eq!(alice.pub_key, a_pub);
        assert_eq!(Box::new(alice).complete(&b_pub).unwrap().secret_bytes(), expected);

        let bob = x25519_active(&b);
        assert_eq!(bob.pub_key, b_pub);
        assert_eq!(Box::new(bob).complete(&a_pub).unwrap().secret_bytes(), expected);
    }

    #[test]
    fn x448_rfc7748_section_6_2() {
        // RFC 7748 §6.2 Diffie-Hellman test vector.
        let a = hex::decode_array::<56>(
            b"9a8f4925d1519f5775cf46b04b5800d4ee9ee8bae8bc5565d498c28dd\
              9c9baf574a9419744897391006382a6f127ab1d9ac2d8c0a598726b",
        )
        .unwrap();
        let a_pub = hex::decode_array::<56>(
            b"9b08f7cc31b7e3e67d22d5aea121074a273bd2b83de09c63faa73d2c\
              22c5d9bbc836647241d953d40c5b12da88120d53177f80e532c41fa0",
        )
        .unwrap();
        let b = hex::decode_array::<56>(
            b"1c306a7ac2a0e2e0990b294470cba339e6453772b075811d8fad0d1d\
              6927c120bb5ee8972b0d3e21374c9c921b09d1b0366f10b65173992d",
        )
        .unwrap();
        let b_pub = hex::decode_array::<56>(
            b"3eb7a829b0cd20f5bcfc0b599b6feccf6da4627107bdb0d4f345b430\
              27d8b972fc3e34fb4232a13ca706dcb57aec3dae07bdc1c67bf33609",
        )
        .unwrap();
        let expected = hex::decode_array::<56>(
            b"07fff4181ac6cc95ec1c16a94a0f74d12da232ce40a77552281d282b\
              b60c0b56fd2464c335543936521c24403085d59a449a5037514a879d",
        )
        .unwrap();

        let alice = x448_active(&a);
        assert_eq!(alice.pub_key, a_pub);
        assert_eq!(Box::new(alice).complete(&b_pub).unwrap().secret_bytes(), expected);

        let bob = x448_active(&b);
        assert_eq!(bob.pub_key, b_pub);
        assert_eq!(Box::new(bob).complete(&a_pub).unwrap().secret_bytes(), expected);
    }

    #[test]
    fn secp384r1_matches_rfc5903_section_8_2() {
        // RFC 5903 §8.2 — 384-Bit Random ECP Group test vector.
        let i_priv = hex::decode_array::<48>(
            b"099f3c7034d4a2c699884d73a375a67f7624ef7c6b3c0f160647b67414dce655\
              e35b538041e649ee3faef896783ab194",
        )
        .unwrap();
        let i_pub = hex::decode_array::<97>(
            b"04667842d7d180ac2cde6f74f37551f55755c7645c20ef73e31634fe72b4c55ee6\
              de3ac808acb4bdb4c88732aee95f41aa9482ed1fc0eeb9cafc4984625ccfc23f\
              65032149e0e144ada024181535a0f38eeb9fcff3c2c947dae69b4c634573a81c",
        )
        .unwrap();
        let r_priv = hex::decode_array::<48>(
            b"41cb0779b4bdb85d47846725fbec3c9430fab46cc8dc5060855cc9bda0aa2942\
              e0308312916b8ed2960e4bd55a7448fc",
        )
        .unwrap();
        let r_pub = hex::decode_array::<97>(
            b"04e558dbef53eecde3d3fccfc1aea08a89a987475d12fd950d83cfa41732bc509d\
              0d1ac43a0336def96fda41d0774a3571dcfbec7aacf3196472169e838430367f\
              66eebe3c6e70c416dd5f0c68759dd1fff83fa40142209dff5eaad96db9e6386c",
        )
        .unwrap();
        let expected = hex::decode_array::<48>(
            b"11187331c279962d93d604243fd592cb9d0a926f422e47187521287e7156c5c4\
              d603135569b9e9d09cf5d4a270f59746",
        )
        .unwrap();

        let i_key = crypto::p384::SecretKey::from_bytes(&i_priv).unwrap();
        let r_key = crypto::p384::SecretKey::from_bytes(&r_priv).unwrap();
        assert_eq!(i_key.public_key().to_bytes(), i_pub);
        assert_eq!(r_key.public_key().to_bytes(), r_pub);

        let shared = Box::new(ActiveNist {
            secret: i_key,
            pub_key: i_pub,
        })
        .complete(&r_pub)
        .unwrap();
        assert_eq!(shared.secret_bytes(), expected);

        let shared = Box::new(ActiveNist {
            secret: r_key,
            pub_key: r_pub,
        })
        .complete(&i_pub)
        .unwrap();
        assert_eq!(shared.secret_bytes(), expected);
    }

    #[test]
    fn x25519_wycheproof() {
        let data: json::Value<'_> =
            json::from_str(include_str!("../crypto/testdata/wycheproof/testvectors_v1/x25519_test.json")).unwrap();
        let mut valid_tested = 0u64;
        let mut acceptable_tested = 0u64;

        for group in data["testGroups"].as_array().unwrap() {
            if group["curve"].as_str() != Some("curve25519") {
                continue;
            }
            for test in group["tests"].as_array().unwrap() {
                let private = hex::decode_array::<32>(test["private"].as_str().unwrap().as_bytes()).unwrap();
                let public = hex::decode(test["public"].as_str().unwrap()).unwrap();
                let expected = test["shared"].as_str().unwrap();
                let shared = Box::new(x25519_active(&private)).complete(&public);

                match test["result"].as_str().unwrap() {
                    "valid" => {
                        assert_eq!(hex::encode(shared.unwrap().secret_bytes()), expected);
                        valid_tested += 1;
                    }
                    _ => {
                        if let Ok(shared) = shared {
                            assert_eq!(hex::encode(shared.secret_bytes()), expected);
                        }
                        acceptable_tested += 1;
                    }
                }
            }
        }
        assert!(valid_tested > 0, "no valid X25519 wycheproof tests were run");
        assert!(acceptable_tested > 0, "no acceptable X25519 wycheproof tests were run");
    }

    #[test]
    fn x448_wycheproof() {
        let data: json::Value<'_> =
            json::from_str(include_str!("../crypto/testdata/wycheproof/testvectors_v1/x448_test.json")).unwrap();
        let mut valid_tested = 0u64;
        let mut invalid_tested = 0u64;
        let mut acceptable_tested = 0u64;

        for group in data["testGroups"].as_array().unwrap() {
            if group["curve"].as_str() != Some("curve448") {
                continue;
            }
            for test in group["tests"].as_array().unwrap() {
                let private_bytes = hex::decode(test["private"].as_str().unwrap()).unwrap();
                let public = hex::decode(test["public"].as_str().unwrap()).unwrap();
                let result = test["result"].as_str().unwrap();

                if private_bytes.len() != 56 {
                    assert_eq!(result, "invalid");
                    invalid_tested += 1;
                    continue;
                }
                let private: [u8; 56] = private_bytes.try_into().unwrap();
                let shared = Box::new(x448_active(&private)).complete(&public);

                match result {
                    "valid" => {
                        let shared = shared.unwrap();
                        assert_eq!(hex::encode(shared.secret_bytes()), test["shared"].as_str().unwrap());
                        valid_tested += 1;
                    }
                    "invalid" => {
                        assert!(matches!(shared, Err(Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare))));
                        invalid_tested += 1;
                    }
                    "acceptable" => {
                        if let Ok(shared) = shared {
                            assert_eq!(hex::encode(shared.secret_bytes()), test["shared"].as_str().unwrap());
                        }
                        acceptable_tested += 1;
                    }
                    other => panic!("wycheproof x448: unexpected result {other}"),
                }
            }
        }
        assert!(valid_tested > 0, "no valid X448 wycheproof tests were run");
        assert!(invalid_tested > 0, "no invalid X448 wycheproof tests were run");
        assert!(acceptable_tested > 0, "no acceptable X448 wycheproof tests were run");
    }

    #[test]
    fn secp384r1_wycheproof_ecdh_ecpoint() {
        let data: json::Value<'_> = json::from_str(include_str!(
            "../crypto/testdata/wycheproof/testvectors_v1/ecdh_secp384r1_ecpoint_test.json"
        ))
        .unwrap();
        let mut valid_tested = 0u64;
        let mut invalid_tested = 0u64;
        let mut acceptable_tested = 0u64;

        for group in data["testGroups"].as_array().unwrap() {
            if group["curve"].as_str() != Some("secp384r1") {
                continue;
            }
            for test in group["tests"].as_array().unwrap() {
                let public = hex::decode(test["public"].as_str().unwrap()).unwrap();
                let private = hex::decode(test["private"].as_str().unwrap()).unwrap();
                let expected = test["shared"].as_str().unwrap();

                let mut private_key = [0u8; crypto::p384::SECRET_KEY_SIZE];
                let width = private_key.len();
                let effective_len = private.len().min(width);
                let skip = private.len().saturating_sub(effective_len);
                private_key[width - effective_len..].copy_from_slice(&private[skip..]);

                let shared = crypto::p384::SecretKey::from_bytes(&private_key)
                    .map_err(|_| INVALID_KEY_SHARE)
                    .and_then(|secret| {
                        let active = ActiveNist {
                            pub_key: secret.public_key().to_bytes(),
                            secret,
                        };
                        Box::new(active).complete(&public)
                    });

                match test["result"].as_str().unwrap() {
                    "valid" => {
                        assert_eq!(hex::encode(shared.unwrap().secret_bytes()), expected);
                        valid_tested += 1;
                    }
                    "invalid" => {
                        assert!(shared.is_err());
                        invalid_tested += 1;
                    }
                    "acceptable" => acceptable_tested += 1,
                    other => panic!("wycheproof ECDH P-384: unexpected result {other}"),
                }
            }
        }
        assert!(valid_tested > 0, "no valid ECDH P-384 wycheproof tests were run");
        assert!(invalid_tested > 0, "no invalid ECDH P-384 wycheproof tests were run");
        assert!(acceptable_tested > 0, "no acceptable ECDH P-384 wycheproof tests were run");
    }

    #[test]
    fn mlkem768_wycheproof_kem() {
        let data: json::Value<'_> =
            json::from_str(include_str!("../crypto/testdata/wycheproof/testvectors_v1/mlkem_768_test.json")).unwrap();
        let mut valid_tested = 0u64;
        let mut skipped = 0u64;

        for group in data["testGroups"].as_array().unwrap() {
            if group["parameterSet"].as_str() != Some("ML-KEM-768") {
                continue;
            }
            for test in group["tests"].as_array().unwrap() {
                let seed = hex::decode(test["seed"].as_str().unwrap()).unwrap();
                let ciphertext = hex::decode(test["c"].as_str().unwrap()).unwrap();
                if seed.len() != 64 || ciphertext.len() != CIPHERTEXT_SIZE_768 {
                    assert_eq!(test["result"].as_str().unwrap(), "invalid");
                    skipped += 1;
                    continue;
                }
                assert_eq!(test["result"].as_str().unwrap(), "valid");

                let seed: [u8; 64] = seed.try_into().unwrap();
                let ciphertext: [u8; CIPHERTEXT_SIZE_768] = ciphertext.try_into().unwrap();
                let (secret, public) = SecretKey768::generate_derand(&seed);
                assert_eq!(
                    hex::encode(public.to_bytes()),
                    test["ek"].as_str().unwrap(),
                    "wycheproof ML-KEM-768 keygen tcId={}",
                    test["tcId"]
                );
                let active = ActiveMlKem768 {
                    secret,
                    pub_key: public.to_bytes(),
                };
                let shared = Box::new(active).complete(&ciphertext).unwrap();
                assert_eq!(
                    hex::encode(shared.secret_bytes()),
                    test["K"].as_str().unwrap(),
                    "wycheproof ML-KEM-768 decaps tcId={}",
                    test["tcId"]
                );
                valid_tested += 1;
            }
        }
        assert!(valid_tested > 0, "no valid ML-KEM-768 wycheproof tests were run");
        assert!(skipped > 0, "expected wrong-length ML-KEM-768 vectors to be skipped");
    }

    #[test]
    fn mlkem1024_wycheproof_kem() {
        let data: json::Value<'_> = json::from_str(include_str!(
            "../crypto/testdata/wycheproof/testvectors_v1/mlkem_1024_test.json"
        ))
        .unwrap();
        let mut valid_tested = 0u64;
        let mut skipped = 0u64;

        for group in data["testGroups"].as_array().unwrap() {
            if group["parameterSet"].as_str() != Some("ML-KEM-1024") {
                continue;
            }
            for test in group["tests"].as_array().unwrap() {
                let seed = hex::decode(test["seed"].as_str().unwrap()).unwrap();
                let ciphertext = hex::decode(test["c"].as_str().unwrap()).unwrap();
                if seed.len() != 64 || ciphertext.len() != CIPHERTEXT_SIZE_1024 {
                    assert_eq!(test["result"].as_str().unwrap(), "invalid");
                    skipped += 1;
                    continue;
                }
                assert_eq!(test["result"].as_str().unwrap(), "valid");

                let seed: [u8; 64] = seed.try_into().unwrap();
                let ciphertext: [u8; CIPHERTEXT_SIZE_1024] = ciphertext.try_into().unwrap();
                let (secret, public) = SecretKey1024::generate_derand(&seed);
                assert_eq!(
                    hex::encode(public.to_bytes()),
                    test["ek"].as_str().unwrap(),
                    "wycheproof ML-KEM-1024 keygen tcId={}",
                    test["tcId"]
                );
                let active = ActiveMlKem1024 {
                    secret,
                    pub_key: public.to_bytes(),
                };
                let shared = Box::new(active).complete(&ciphertext).unwrap();
                assert_eq!(
                    hex::encode(shared.secret_bytes()),
                    test["K"].as_str().unwrap(),
                    "wycheproof ML-KEM-1024 decaps tcId={}",
                    test["tcId"]
                );
                valid_tested += 1;
            }
        }
        assert!(valid_tested > 0, "no valid ML-KEM-1024 wycheproof tests were run");
        assert!(skipped > 0, "expected wrong-length ML-KEM-1024 vectors to be skipped");
    }

    #[test]
    fn mlkem768_wycheproof_encaps() {
        let data: json::Value<'_> = json::from_str(include_str!(
            "../crypto/testdata/wycheproof/testvectors_v1/mlkem_768_encaps_test.json"
        ))
        .unwrap();
        let mut valid_tested = 0u64;
        let mut invalid_tested = 0u64;

        for group in data["testGroups"].as_array().unwrap() {
            if group["parameterSet"].as_str() != Some("ML-KEM-768") {
                continue;
            }
            for test in group["tests"].as_array().unwrap() {
                let ek = hex::decode(test["ek"].as_str().unwrap()).unwrap();
                let result = MlKem768.start_and_complete(&ek);
                match test["result"].as_str().unwrap() {
                    "valid" => {
                        let completed = result.unwrap();
                        assert_eq!(completed.pub_key.len(), CIPHERTEXT_SIZE_768);
                        assert_eq!(completed.secret.secret_bytes().len(), 32);
                        valid_tested += 1;
                    }
                    "invalid" => {
                        assert!(result.is_err(), "wycheproof ML-KEM-768 encaps tcId={} accepted", test["tcId"]);
                        invalid_tested += 1;
                    }
                    other => panic!("wycheproof ML-KEM-768 encaps: unexpected result {other}"),
                }
            }
        }
        assert!(valid_tested > 0, "no valid ML-KEM-768 encaps tests were run");
        assert!(invalid_tested > 0, "no invalid ML-KEM-768 encaps tests were run");
    }

    #[test]
    fn mlkem1024_wycheproof_encaps() {
        let data: json::Value<'_> = json::from_str(include_str!(
            "../crypto/testdata/wycheproof/testvectors_v1/mlkem_1024_encaps_test.json"
        ))
        .unwrap();
        let mut valid_tested = 0u64;
        let mut invalid_tested = 0u64;

        for group in data["testGroups"].as_array().unwrap() {
            if group["parameterSet"].as_str() != Some("ML-KEM-1024") {
                continue;
            }
            for test in group["tests"].as_array().unwrap() {
                let ek = hex::decode(test["ek"].as_str().unwrap()).unwrap();
                let result = MlKem1024.start_and_complete(&ek);
                match test["result"].as_str().unwrap() {
                    "valid" => {
                        let completed = result.unwrap();
                        assert_eq!(completed.pub_key.len(), CIPHERTEXT_SIZE_1024);
                        assert_eq!(completed.secret.secret_bytes().len(), 32);
                        valid_tested += 1;
                    }
                    "invalid" => {
                        assert!(result.is_err(), "wycheproof ML-KEM-1024 encaps tcId={} accepted", test["tcId"]);
                        invalid_tested += 1;
                    }
                    other => panic!("wycheproof ML-KEM-1024 encaps: unexpected result {other}"),
                }
            }
        }
        assert!(valid_tested > 0, "no valid ML-KEM-1024 encaps tests were run");
        assert!(invalid_tested > 0, "no invalid ML-KEM-1024 encaps tests were run");
    }

    #[test]
    fn mlkem_pqcrypto_decapsulation_vectors() {
        let vectors_768: json::Value<'_> =
            json::from_str(include_str!("../crypto/testdata/mlkem/pqcrypto_768_vectors.json")).unwrap();
        for test in vectors_768.as_array().unwrap() {
            let sk: [u8; crypto::mlkem::SECRET_KEY_SIZE_768] =
                hex::decode(test["sk"].as_str().unwrap()).unwrap().try_into().unwrap();
            let ciphertext: [u8; CIPHERTEXT_SIZE_768] =
                hex::decode(test["ct"].as_str().unwrap()).unwrap().try_into().unwrap();
            let secret = SecretKey768::from_bytes(&sk);
            let active = ActiveMlKem768 {
                pub_key: secret.public_key().to_bytes(),
                secret,
            };
            let shared = Box::new(active).complete(&ciphertext).unwrap();
            assert_eq!(hex::encode(shared.secret_bytes()), test["ss"].as_str().unwrap());
        }

        let vectors_1024: json::Value<'_> =
            json::from_str(include_str!("../crypto/testdata/mlkem/pqcrypto_1024_vectors.json")).unwrap();
        for test in vectors_1024.as_array().unwrap() {
            let sk: [u8; crypto::mlkem::SECRET_KEY_SIZE_1024] =
                hex::decode(test["sk"].as_str().unwrap()).unwrap().try_into().unwrap();
            let ciphertext: [u8; CIPHERTEXT_SIZE_1024] =
                hex::decode(test["ct"].as_str().unwrap()).unwrap().try_into().unwrap();
            let secret = SecretKey1024::from_bytes(&sk);
            let active = ActiveMlKem1024 {
                pub_key: secret.public_key().to_bytes(),
                secret,
            };
            let shared = Box::new(active).complete(&ciphertext).unwrap();
            assert_eq!(hex::encode(shared.secret_bytes()), test["ss"].as_str().unwrap());
        }
    }

    #[test]
    fn groups_are_tls13_only_for_hybrid() {
        assert!(X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_3));
        assert!(!X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_2));
        assert!(SECP384R1MLKEM1024.usable_for_version(ProtocolVersion::TLSv1_3));
        assert!(!SECP384R1MLKEM1024.usable_for_version(ProtocolVersion::TLSv1_2));
        assert!(X25519.usable_for_version(ProtocolVersion::TLSv1_2));
        assert!(SECP384R1.usable_for_version(ProtocolVersion::TLSv1_2));
        assert!(X448.usable_for_version(ProtocolVersion::TLSv1_2));
        assert!(SECP521R1.usable_for_version(ProtocolVersion::TLSv1_2));
    }
}
