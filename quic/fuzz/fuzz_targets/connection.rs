#![no_main]

use std::{net::SocketAddr, sync::Arc, time::Duration};

use bytes::Bytes;
use libfuzzer_sys::fuzz_target;
use quic::{
    SystemRandom, TransportConfig,
    protocol::{
        ConnectionId, Side,
        connection::Connection,
        crypto::{CryptoError, HandshakeData, HeaderKey, KeyChange, KeyPair, Keys, PacketKey, Session},
        error::TransportError,
        packet::SpaceId,
        time::Instant,
        transport_params::TransportParameters,
        version::Version,
    },
};

/// Header protection is intentionally absent: fuzzed bytes are treated as
/// authenticated so the state machine sees arbitrary frame sequences.
struct NoHeaderProtection;

impl HeaderKey for NoHeaderProtection {
    fn decrypt(&self, _pn_offset: usize, _packet: &mut [u8]) -> Result<(), CryptoError> {
        Ok(())
    }

    fn encrypt(&self, _pn_offset: usize, _packet: &mut [u8]) -> Result<(), CryptoError> {
        Ok(())
    }

    fn sample_len(&self) -> usize {
        16
    }
}

struct IdentityPacketKey;

impl PacketKey for IdentityPacketKey {
    fn encrypt(&self, _packet_number: u64, _header: &[u8], _payload: &mut [u8]) -> Result<[u8; 16], CryptoError> {
        Ok([0; 16])
    }

    fn decrypt(&self, _packet_number: u64, _header: &[u8], payload: &mut [u8]) -> Result<usize, CryptoError> {
        Ok(payload.len().saturating_sub(16))
    }

    fn tag_len(&self) -> usize {
        16
    }

    fn confidentiality_limit(&self) -> u64 {
        u64::MAX
    }

    fn integrity_limit(&self) -> u64 {
        u64::MAX
    }
}

fn keys() -> Keys {
    Keys {
        header: KeyPair {
            local: Box::new(NoHeaderProtection),
            remote: Box::new(NoHeaderProtection),
        },
        packet: KeyPair {
            local: Box::new(IdentityPacketKey),
            remote: Box::new(IdentityPacketKey),
        },
    }
}

/// Advances through Initial -> Handshake -> Data key changes so the fuzzer can
/// reach every packet number space.
struct FuzzSession {
    initial_written: bool,
    handshake_written: bool,
}

impl Session for FuzzSession {
    fn initial_keys(&self, _dst_cid: &ConnectionId, _side: Side) -> Keys {
        keys()
    }

    fn handshake_data(&self) -> Option<HandshakeData> {
        None
    }

    fn is_handshaking(&self) -> bool {
        true
    }

    fn read_handshake(&mut self, _space: SpaceId, _data: &[u8]) -> Result<bool, TransportError> {
        Ok(false)
    }

    fn write_handshake(&mut self, space: SpaceId, out: &mut Vec<u8>) -> Result<Option<KeyChange>, TransportError> {
        match space {
            SpaceId::Initial if !self.initial_written => {
                self.initial_written = true;
                out.push(0);
                Ok(Some(KeyChange {
                    keys: keys(),
                    next: None,
                }))
            }
            SpaceId::Handshake if !self.handshake_written => {
                self.handshake_written = true;
                Ok(Some(KeyChange {
                    keys: keys(),
                    next: None,
                }))
            }
            _ => Ok(None),
        }
    }

    fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
        Ok(Some(TransportParameters::default()))
    }

    fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn PacketKey>>> {
        None
    }

    fn is_valid_retry(&self, _orig_dst_cid: &ConnectionId, _header: &[u8], _payload: &[u8]) -> bool {
        true
    }

    fn export_keying_material(&self, _out: &mut [u8], _label: &[u8], _context: &[u8]) -> Result<(), TransportError> {
        Ok(())
    }
}

fn cid(byte: u8) -> ConnectionId {
    ConnectionId::new(&[byte; 8]).expect("valid connection ID")
}

fuzz_target!(|data: &[u8]| {
    if data.len() > 64 * 1024 {
        return;
    }
    let remote: SocketAddr = "127.0.0.1:4433".parse().expect("valid address");
    let mut connection = Connection::new_server(
        Instant::ZERO,
        remote,
        Version::V1,
        cid(1),
        cid(2),
        cid(1),
        Box::new(FuzzSession {
            initial_written: false,
            handshake_written: false,
        }),
        Arc::new(TransportConfig::default()),
        None,
        true,
        [0; 16],
        &mut SystemRandom::new(),
    )
    .expect("server connection");
    connection.install_initial_keys(keys());

    let mut now = Instant::ZERO;
    let mut rest = data;
    let mut steps = 0usize;
    let mut buf = vec![0u8; 1500];
    while !rest.is_empty() && steps < 512 {
        steps += 1;
        let length = usize::from(rest[0]) + 1;
        rest = &rest[1..];
        let take = length.min(rest.len());
        connection.on_datagram(now, remote, Bytes::copy_from_slice(&rest[..take]));
        rest = &rest[take..];
        if connection.is_closed() {
            break;
        }

        now = now.saturating_add(Duration::from_millis(u64::from(rest.first().copied().unwrap_or(1) % 32) + 1));
        connection.handle_timeout(now);
        let mut sent = 0usize;
        while sent < 16 && connection.poll_transmit(now, &mut buf).is_some() {
            sent += 1;
        }
        if connection.is_closed() {
            break;
        }
    }
});
