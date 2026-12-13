//! Datagram processing, TLS driving, ACK handling, and packet transmission.
//!
//! This is a child module of [`super`] so it can operate directly on the
//! connection state without exposing internals.

use alloc::vec::Vec;

use bytes::{Bytes, BytesMut};

use super::*;
use crate::protocol::{normalize_addr, varint::VarInt};

/// Rotate keys this many packets before the AEAD confidentiality limit.
const KEY_UPDATE_MARGIN: u64 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyChoice {
    Current,
    Previous,
    Next,
}

impl Connection {
    /// Processes one incoming UDP datagram.
    ///
    /// Parse and authentication failures are dropped, as required by QUIC;
    /// protocol violations close the connection.
    pub fn on_datagram(&mut self, now: Instant, remote: SocketAddr, datagram: Bytes) {
        self.on_datagram_mut(now, remote, BytesMut::from(&datagram[..]));
    }

    /// Processes one incoming UDP datagram without copying it.
    ///
    /// The datagram must be uniquely owned so packets can be decrypted in
    /// place. Callers that only have a shared `Bytes` use [`Self::on_datagram`].
    pub fn on_datagram_mut(&mut self, now: Instant, remote: SocketAddr, datagram: BytesMut) {
        let remote = normalize_addr(remote);
        if self.is_closed() {
            return;
        }
        if remote != self.remote {
            if self
                .candidate
                .as_ref()
                .is_some_and(|candidate| candidate.remote == remote)
            {
                // A packet on the path under validation. It does not count
                // toward the active path's anti-amplification budget.
            } else if self.side == Side::Server
                && self.config.enable_migration
                && self.handshake_confirmed
                && self.candidate.is_none()
            {
                // Defer starting path validation until a packet from this
                // address authenticates. Starting it here would let a spoofer
                // trigger PATH_CHALLENGEs to arbitrary addresses with garbage.
            } else {
                return;
            }
        }
        if remote == self.remote {
            self.anti_amp.on_received(datagram.len());
        }
        if datagram.len() >= 21 {
            let token = &datagram[datagram.len() - 16..];
            if self
                .peer_reset_tokens
                .iter()
                .any(|expected| constant_time_eq::constant_time_eq(expected, token))
            {
                self.state = State::Draining;
                self.draining_until = Some(now + Duration::from_secs(3));
                self.close = Some(CloseState {
                    code: TransportErrorCode::NO_ERROR.into_inner(),
                    reason: Bytes::from_static(b"stateless reset"),
                    frame_type: None,
                    application: false,
                });
                return;
            }
        }
        let datagram_len = datagram.len();
        let mut rest = datagram;
        while !rest.is_empty() {
            let Ok((header, consumed)) =
                packet::parse_invariant(&rest, self.local_cid.len(), self.config.grease_quic_bit)
            else {
                break;
            };
            if self.side == Side::Server && header.is_initial() && datagram_len < 1200 {
                // Servers MUST discard Initial datagrams smaller than 1200
                // bytes (RFC 9000 §14.1).
                break;
            }
            let packet = rest.split_to(consumed);
            match header {
                PacketHeader::VersionNegotiate {
                    ..
                } => {
                    // A connection is created with a fixed version. Version
                    // negotiation is handled by the endpoint before a
                    // connection exists.
                }
                PacketHeader::Retry {
                    ..
                } => self.handle_retry(now, &header, &packet),
                PacketHeader::Long {
                    ..
                }
                | PacketHeader::Short {
                    ..
                } => {
                    if let Err(error) = self.process_packet(now, remote, &header, packet, consumed) {
                        self.transport_error(error);
                        return;
                    }
                }
            }
            if self.is_closed() {
                return;
            }
        }
    }

    fn process_packet(
        &mut self,
        now: Instant,
        from: SocketAddr,
        header: &PacketHeader,
        packet: BytesMut,
        received: usize,
    ) -> Result<(), TransportError> {
        if header.is_0rtt() {
            // 0-RTT is deliberately unsupported.
            return Ok(());
        }
        let Some(space) = header.space() else {
            return Ok(());
        };
        if self.side == Side::Client
            && let Some(src_cid) = header.src_cid()
            && !src_cid.is_empty()
        {
            self.remote_cid = src_cid.clone();
        }
        let index = space.index();
        if self.spaces[index].keys.is_none() {
            // Packet arrived before keys. Keep a small bounded queue so
            // reordering around the handshake still works.
            let queue = &mut self.deferred[index];
            if queue.len() < 8 && queue.iter().map(|(_, data)| data.len()).sum::<usize>() + packet.len() <= 64 * 1024 {
                queue.push_back((now, packet.freeze()));
            }
            return Ok(());
        }

        let pn_offset = header
            .pn_offset()
            .ok_or_else(|| protocol("protected packet has no packet number"))?;
        let mut buf = packet;
        let sample_len = self.spaces[index]
            .keys
            .as_ref()
            .map(|keys| keys.header.remote.sample_len())
            .unwrap_or(0);
        let Some(_) = packet::header_protection_sample(&buf, pn_offset, sample_len) else {
            return Ok(());
        };
        {
            let keys = self.spaces[index].keys.as_ref().expect("checked above");
            if keys.header.remote.decrypt(pn_offset, &mut buf).is_err() {
                return Ok(());
            }
        }

        let first = buf[0];
        let mask = if header.is_short() { 0x18 } else { 0x0c };
        // Header protection is an unauthenticated XOR. Defer the connection
        // error until AEAD succeeds; otherwise any on-path attacker who knows
        // the connection ID can close the connection with a random packet.
        let reserved_bits_set = first & mask != 0;
        let is_short = header.is_short();
        let pn_len = packet::packet_number_length(first);
        let Some(pn_truncated) = packet::PacketNumber::decode(&buf[pn_offset..], pn_len) else {
            return Ok(());
        };
        let largest = self.spaces[index].ack.largest_received().unwrap_or(0);
        let pn = pn_truncated.expand(largest);
        // The packet number is not authenticated yet. Remember the violation
        // and only fail the connection once AEAD has proven the header was
        // sent by the peer.
        let pn_out_of_range = pn > crate::protocol::varint::MAX;
        let header_len = pn_offset + pn_len;

        let packet_key_phase = is_short && first & 0x04 != 0;
        let key_choice = if !is_short || space != SpaceId::Data || packet_key_phase == self.key_phase {
            KeyChoice::Current
        } else if self
            .prev_crypto
            .as_ref()
            .is_some_and(|prev| prev.end_packet.is_none_or(|end| pn < end))
        {
            KeyChoice::Previous
        } else {
            KeyChoice::Next
        };
        let crypto_update = matches!(key_choice, KeyChoice::Next);
        if crypto_update && self.next_crypto.is_none() {
            return Ok(());
        }

        let (plaintext_len, integrity_limit) = {
            let keys = self.spaces[index].keys.as_ref().expect("checked above");
            let key: &dyn crate::protocol::crypto::PacketKey = match key_choice {
                KeyChoice::Current => keys.packet.remote.as_ref(),
                KeyChoice::Previous => self.prev_crypto.as_ref().expect("checked").crypto.remote.as_ref(),
                KeyChoice::Next => self.next_crypto.as_ref().expect("checked").remote.as_ref(),
            };
            let tag_len = key.tag_len();
            if buf.len() < header_len + tag_len {
                return Ok(());
            }
            let (aad, payload) = buf.split_at_mut(header_len);
            (key.decrypt(pn, aad, payload), key.integrity_limit())
        };
        let plaintext_len = match plaintext_len {
            Ok(len) => len,
            Err(_) => {
                self.failed_decrypts = self.failed_decrypts.saturating_add(1);
                if self.failed_decrypts >= integrity_limit.max(1) {
                    return Err(TransportError::new(
                        TransportErrorCode::AEAD_LIMIT_REACHED,
                        "packet integrity limit reached",
                    ));
                }
                return Ok(());
            }
        };
        buf.truncate(header_len + plaintext_len);
        if reserved_bits_set {
            return Err(TransportError::new(
                TransportErrorCode::PROTOCOL_VIOLATION,
                alloc::format!("reserved bits are non-zero: {first:#x} side {:?}", self.side),
            ));
        }
        if pn_out_of_range {
            return Err(TransportError::new(
                TransportErrorCode::PROTOCOL_VIOLATION,
                "packet number exceeds 2^62-1",
            ));
        }
        // Only a successfully authenticated packet restarts the idle timer
        // (RFC 9000 §10.1). Restarting on unauthenticated datagrams lets a
        // spoofer keep dead state alive forever.
        self.last_activity = now;
        self.refresh_idle_deadline();
        if self.side == Side::Server
            && from != self.remote
            && self.candidate.is_none()
            && self.config.enable_migration
            && self.handshake_confirmed
        {
            // Only an authenticated packet can trigger validation of a new
            // path. This prevents reflection from spoofed source addresses.
            self.start_server_path_validation(now, from, received);
        }
        if self.spaces[index].ack.contains_pn(pn) {
            return Ok(());
        }
        if crypto_update {
            if let Some(largest) = self.spaces[index].ack.largest_received()
                && pn <= largest
            {
                return Err(TransportError::new(
                    TransportErrorCode::KEY_UPDATE_ERROR,
                    "key update reuses a packet number",
                ));
            }
            self.rotate_keys();
        } else if key_choice == KeyChoice::Current
            && let Some(prev) = self.prev_crypto.as_mut()
            && prev.end_packet.is_none()
        {
            prev.end_packet = Some(pn);
        }
        let payload = buf.split_off(header_len).freeze();

        let mut iter = FrameIter::new(payload)?;
        let mut ack_eliciting = false;
        while let Some(frame) = iter.next_frame()? {
            if frame.is_ack_eliciting() {
                ack_eliciting = true;
            }
            self.handle_frame(now, from, space, frame)?;
            if self.is_closed() {
                return Ok(());
            }
        }

        let max_ack_delay = if space == SpaceId::Data {
            self.config.max_ack_delay
        } else {
            Duration::ZERO
        };
        self.spaces[index]
            .ack
            .on_packet_received(now, pn, ack_eliciting, max_ack_delay);
        if self.side == Side::Server && space == SpaceId::Handshake {
            self.anti_amp.validate();
        }
        if self.side == Side::Server {
            self.anti_amp.on_sent(0);
        }
        Ok(())
    }

    fn handle_frame(
        &mut self,
        now: Instant,
        from: SocketAddr,
        space: SpaceId,
        frame: Frame,
    ) -> Result<(), TransportError> {
        if let Some(frame_type) = frame.frame_type() {
            let allowed = match space {
                SpaceId::Initial | SpaceId::Handshake => {
                    matches!(frame_type, 0x00 | 0x01 | 0x02 | 0x03 | 0x06 | 0x1c | 0x1d)
                }
                SpaceId::Data => true,
            };
            if !allowed {
                return Err(TransportError::new(
                    TransportErrorCode::PROTOCOL_VIOLATION,
                    "frame is not permitted in this packet number space",
                )
                .with_frame(frame_type));
            }
        }
        let index = space.index();
        match frame {
            Frame::Padding => {}
            Frame::Ping => {
                self.loss[index].probe_required = false;
            }
            Frame::Ack(ack) => self.on_ack(now, space, ack)?,
            Frame::Crypto {
                offset,
                data,
            } => self.on_crypto(space, offset, data)?,
            Frame::Stream {
                stream_id,
                offset,
                fin,
                data,
            } => self.on_stream_frame(stream_id, offset, fin, data)?,
            Frame::ResetStream {
                stream_id,
                error_code,
                final_size,
            } => self.on_reset_stream(stream_id, error_code, final_size)?,
            Frame::StopSending {
                stream_id,
                error_code,
            } => {
                if !self.streams.contains_key(&stream_id) && self.valid_remote_stream_id(stream_id) {
                    self.create_remote_stream(stream_id)?;
                }
                if let Some(stream) = self.streams.get_mut(&stream_id)
                    && let Some(send) = stream.send.as_mut()
                {
                    send.stop(error_code);
                }
            }
            Frame::MaxData(limit) => {
                self.conn_send.increase(limit);
            }
            Frame::MaxStreamData {
                stream_id,
                maximum,
            } => {
                if self.valid_remote_stream_id(stream_id) {
                    if let Some(stream) = self.streams.get_mut(&stream_id)
                        && let Some(send) = stream.send.as_mut()
                    {
                        send.increase_limit(maximum);
                    }
                } else {
                    return Err(transport(
                        TransportErrorCode::STREAM_LIMIT_ERROR,
                        "MAX_STREAM_DATA beyond stream limit",
                    ));
                }
            }
            Frame::MaxStreams {
                bidi,
                maximum,
            } => {
                if maximum > (1 << 60) {
                    return Err(frame_error(0x12, "MAX_STREAMS exceeds 2^60"));
                }
                if bidi {
                    self.peer_max_bidi = self.peer_max_bidi.max(maximum);
                } else {
                    self.peer_max_uni = self.peer_max_uni.max(maximum);
                }
            }
            Frame::DataBlocked(_)
            | Frame::StreamDataBlocked {
                ..
            }
            | Frame::StreamsBlocked {
                ..
            } => {}
            Frame::NewConnectionId {
                sequence,
                retire_prior_to,
                connection_id,
                reset_token,
            } => self.on_new_connection_id(sequence, retire_prior_to, connection_id, reset_token)?,
            Frame::RetireConnectionId {
                sequence,
            } => self.on_retire_connection_id(sequence)?,
            Frame::PathChallenge(data) => {
                if self.pending_path_frames.len() >= self.config.max_path_challenges.max(1) {
                    return Err(transport(TransportErrorCode::PROTOCOL_VIOLATION, "too many PATH_CHALLENGEs"));
                }
                self.pending_path_frames.push_back(PendingPathFrame {
                    destination: from,
                    data,
                    kind: PathFrameKind::Response,
                });
            }
            Frame::PathResponse(data) => {
                self.on_path_response(now, from, data);
            }
            Frame::ConnectionClose {
                error_code,
                frame_type,
                reason,
            } => {
                self.close = Some(CloseState {
                    code: error_code,
                    reason: reason.slice(..reason.len().min(MAX_REASON_LEN)),
                    frame_type,
                    application: false,
                });
                self.state = State::Draining;
                self.draining_until = Some(now + Duration::from_secs(3));
            }
            Frame::ApplicationClose {
                error_code,
                reason,
            } => {
                self.close = Some(CloseState {
                    code: error_code,
                    reason: reason.slice(..reason.len().min(MAX_REASON_LEN)),
                    frame_type: None,
                    application: true,
                });
                self.state = State::Draining;
                self.draining_until = Some(now + Duration::from_secs(3));
            }
            Frame::HandshakeDone => {
                // A malicious server can send HANDSHAKE_DONE early. Only
                // confirm once TLS has actually completed; never drop the
                // Handshake keys on an unauthenticated early signal.
                if self.side == Side::Client && !self.session.is_handshaking() {
                    self.handshake_confirmed = true;
                    self.state = State::Established;
                    self.spaces[SpaceId::Initial.index()].keys = None;
                    self.spaces[SpaceId::Handshake.index()].keys = None;
                }
            }
            Frame::Datagram(data) => self.on_datagram_frame(data),
            Frame::NewToken(token) => {
                if token.len() <= MAX_TOKEN_LEN {
                    // NEW_TOKEN tokens are only useful to the endpoint's token
                    // cache. The core exposes them through a callback in a
                    // later revision; dropping them is safe.
                }
            }
            Frame::AckFrequency | Frame::ImmediateAck => {}
        }
        Ok(())
    }

    fn on_crypto(&mut self, space: SpaceId, offset: u64, data: Bytes) -> Result<(), TransportError> {
        let index = space.index();
        self.spaces[index]
            .crypto_recv
            .insert(offset, data)
            .map_err(|error| match error {
                CryptoBufferError::OffsetOverflow => {
                    transport(TransportErrorCode::FRAME_ENCODING_ERROR, "CRYPTO offset overflow")
                }
                CryptoBufferError::TooLarge => {
                    transport(TransportErrorCode::CRYPTO_BUFFER_EXCEEDED, "CRYPTO buffer exceeded")
                }
            })?;
        loop {
            let chunk = self.spaces[index].crypto_recv.take_contiguous();
            let Some(chunk) = chunk else {
                break;
            };
            if self.session.read_handshake(space, &chunk)? {
                self.handshake_data = self.session.handshake_data();
                self.handshake_data_ready = true;
            }
        }
        self.update_peer_params()?;
        self.write_crypto()?;
        Ok(())
    }

    fn update_peer_params(&mut self) -> Result<(), TransportError> {
        if self.peer_params.is_some() {
            return Ok(());
        }
        let Some(params) = self.session.transport_parameters()? else {
            return Ok(());
        };
        if self.side == Side::Client && self.session.is_handshaking() {
            return Ok(());
        }
        let peer_side = self.side.peer();
        params.validate(peer_side)?;
        if let Some(info) = &params.version_information {
            if info.chosen != self.version.to_u32() {
                return Err(transport(
                    TransportErrorCode::TRANSPORT_PARAMETER_ERROR,
                    "version_information selects a version that is not in use",
                ));
            }
            if let Some(local) = self.local_params.version_information.as_ref()
                && !local.available.contains(&info.chosen)
            {
                return Err(transport(
                    TransportErrorCode::TRANSPORT_PARAMETER_ERROR,
                    "version_information selects an unsupported version",
                ));
            }
        }
        if params.initial_source_connection_id.as_ref() != Some(&self.remote_cid) {
            return Err(TransportError::new(
                TransportErrorCode::TRANSPORT_PARAMETER_ERROR,
                alloc::format!(
                    "initial_source_connection_id mismatch ({:?}): got {:?}, expected {:?}",
                    self.side,
                    params.initial_source_connection_id,
                    self.remote_cid
                ),
            ));
        }
        if self.side == Side::Client {
            if params.original_destination_connection_id.as_ref() != self.original_dcid.as_ref() {
                return Err(transport(
                    TransportErrorCode::TRANSPORT_PARAMETER_ERROR,
                    "original_destination_connection_id mismatch",
                ));
            }
            if params.retry_source_connection_id != self.retry_scid {
                return Err(transport(
                    TransportErrorCode::TRANSPORT_PARAMETER_ERROR,
                    "retry_source_connection_id mismatch",
                ));
            }
        }
        self.peer_max_bidi = params.initial_max_streams_bidi;
        self.peer_max_uni = params.initial_max_streams_uni;
        self.conn_send.increase(params.initial_max_data);
        self.datagram_max_peer = params
            .max_datagram_frame_size
            .and_then(|size| usize::try_from(size).ok())
            .unwrap_or(0)
            .min(self.config.datagram_send_buffer_size)
            .min(usize::from(self.config.max_udp_payload_size.max(1200)));
        if let Some(token) = params.stateless_reset_token {
            if let Some(first) = self.peer_cids.first_mut() {
                first.reset_token = token;
            }
            if !self.peer_reset_tokens.contains(&token) {
                self.peer_reset_tokens.push(token);
            }
        }
        self.peer_disable_migration = params.disable_active_migration;
        self.preferred_address = params.preferred_address.clone();
        if let Some(preferred) = &params.preferred_address
            && !self.peer_cids.iter().any(|cid| cid.cid == preferred.connection_id)
            && self.peer_cids.len() < MAX_ACTIVE_PEER_CIDS
        {
            let sequence = self.peer_cids.iter().map(|cid| cid.sequence).max().unwrap_or(0) + 1;
            self.peer_cids.push(PeerCid {
                sequence,
                cid: preferred.connection_id.clone(),
                reset_token: preferred.reset_token,
            });
            if !self.peer_reset_tokens.contains(&preferred.reset_token) {
                self.peer_reset_tokens.push(preferred.reset_token);
            }
        }
        let local_idle = self.local_params.max_idle_timeout;
        let peer_idle = params.max_idle_timeout;
        let idle = match (local_idle, peer_idle) {
            (Some(a), Some(b)) if a != 0 && b != 0 => Some(Duration::from_millis(a.min(b))),
            (Some(a), _) if a != 0 => Some(Duration::from_millis(a)),
            (_, Some(b)) if b != 0 => Some(Duration::from_millis(b)),
            _ => None,
        };
        self.idle_timeout = idle;
        self.idle_deadline = idle.map(|timeout| self.last_activity + timeout);
        self.peer_params = Some(params);
        self.maybe_issue_local_cids();
        Ok(())
    }

    pub(crate) fn write_crypto(&mut self) -> Result<(), TransportError> {
        for _ in 0..4 {
            let space = self.highest_space;
            let index = space.index();
            let mut out = Vec::new();
            let change = self.session.write_handshake(space, &mut out)?;
            if let Some(change) = change {
                self.install_keys(space, change)?;
            }
            let empty = out.is_empty();
            if !empty {
                let offset = self.spaces[index].crypto_next_offset;
                self.spaces[index].crypto_next_offset += out.len() as u64;
                let data = Bytes::from(out);
                if self.side == Side::Client && space == SpaceId::Initial && offset == 0 {
                    self.client_hello = Some(data.clone());
                }
                self.spaces[index].crypto_send.push_back((offset, data));
            }
            if self.highest_space == space && empty {
                break;
            }
        }
        if self.session.handshake_data().is_some() && self.handshake_data.is_none() {
            self.handshake_data = self.session.handshake_data();
            self.handshake_data_ready = true;
        }
        if self.side == Side::Server && !self.session.is_handshaking() && !self.handshake_confirmed {
            self.handshake_confirmed = true;
            self.state = State::Established;
            self.spaces[SpaceId::Initial.index()].keys = None;
        }
        Ok(())
    }

    fn install_keys(
        &mut self,
        space: SpaceId,
        change: crate::protocol::crypto::KeyChange,
    ) -> Result<(), TransportError> {
        let next = match space {
            SpaceId::Initial => SpaceId::Handshake,
            SpaceId::Handshake => SpaceId::Data,
            SpaceId::Data => SpaceId::Data,
        };
        self.spaces[next.index()].keys = Some(change.keys);
        if next == SpaceId::Data {
            // Precompute the keys for the first update so both sides can
            // rotate without another round trip through TLS.
            self.derive_next_keys();
        }
        self.highest_space = next;
        Ok(())
    }

    /// Derives the packet keys for the next key phase, if they are not
    /// already available. Does nothing before 1-RTT keys exist.
    fn derive_next_keys(&mut self) {
        if self.next_crypto.is_none() {
            self.next_crypto = self.session.next_1rtt_keys();
            if let Some(keys) = &self.next_crypto {
                self.key_update_size = keys
                    .local
                    .confidentiality_limit()
                    .saturating_sub(KEY_UPDATE_MARGIN)
                    .max(1);
            }
        }
    }

    /// Initiates a 1-RTT key update.
    ///
    /// Ignored unless the handshake is confirmed and the previous update has
    /// been confirmed by the peer. Applications mainly call this in tests or
    /// after a policy decision; the transport also rotates automatically
    /// before the AEAD confidentiality limit.
    pub fn initiate_key_update(&mut self) {
        if !self.handshake_confirmed || self.state != State::Established {
            return;
        }
        if self.prev_crypto.as_ref().is_some_and(|prev| prev.end_packet.is_none()) {
            return;
        }
        self.derive_next_keys();
        if self.next_crypto.is_none() {
            return;
        }
        self.rotate_keys();
    }

    fn rotate_keys(&mut self) {
        let index = SpaceId::Data.index();
        let Some(next) = self.next_crypto.take() else {
            return;
        };
        let Some(keys) = self.spaces[index].keys.as_mut() else {
            self.next_crypto = Some(next);
            return;
        };
        let old = core::mem::replace(&mut keys.packet, next);
        self.prev_crypto = Some(PrevCrypto {
            crypto: old,
            end_packet: None,
        });
        self.key_phase = !self.key_phase;
        self.sent_since_key_update = 0;
        // The AEAD integrity limit is per key, so a new key phase starts with
        // a fresh failure budget (RFC 9001 §6.6).
        self.failed_decrypts = 0;
        self.derive_next_keys();
    }

    fn on_ack(&mut self, now: Instant, space: SpaceId, ack: crate::protocol::frame::Ack) -> Result<(), TransportError> {
        let index = space.index();
        let Some(largest_sent) = self.spaces[index].largest_sent else {
            return Err(protocol("ACK received before any packet was sent"));
        };
        if ack.largest > largest_sent {
            return Err(protocol("ACK for an unsent packet"));
        }
        let largest_acked = ack.largest;
        self.spaces[index].largest_acked = Some(largest_acked);
        let ack_delay = Duration::from_micros(ack.delay.saturating_mul(1u64 << self.config.ack_delay_exponent.min(20)));
        let mut largest_newly_acked = None;
        let mut acked_pns: SmallVec<u64, 64> = SmallVec::new();
        for packet in self.spaces[index].sent.iter() {
            if ack.ranges.iter().any(|range| range.contains(&packet.pn)) {
                acked_pns.push(packet.pn);
            }
        }
        acked_pns.sort_unstable();
        for pn in acked_pns {
            let Some(packet) = self.spaces[index].sent.remove(pn) else {
                continue;
            };
            if packet.ack_eliciting
                && largest_newly_acked
                    .as_ref()
                    .is_none_or(|largest: &SentPacket| packet.pn > largest.pn)
            {
                largest_newly_acked = Some(packet.clone());
            }
            for meta in &packet.stream_frames {
                if let Some(stream) = self.streams.get_mut(&meta.stream_id)
                    && let Some(send) = stream.send.as_mut()
                {
                    send.on_ack(meta.offset, meta.len, meta.fin);
                }
            }
            if let Some((offset, len)) = packet.crypto_offset {
                self.advance_crypto_acked(index, offset, offset.saturating_add(len));
            }
            if packet.in_flight {
                self.cc
                    .on_packet_acked(packet.size as u64, self.rtt.smoothed(), largest_sent);
            }
        }
        if let Some(packet) = largest_newly_acked {
            let rtt = now.saturating_sub(packet.time_sent);
            self.rtt.on_sample(rtt, ack_delay, self.config.max_ack_delay);
        }

        self.loss[index].on_ack();
        self.loss[index].probe_required = false;
        self.detect_lost(now, space, largest_acked);
        self.cleanup_crypto(space);
        if !self.spaces[index].sent.iter().any(|packet| packet.ack_eliciting) {
            self.loss[index].last_ack_eliciting = None;
        }
        Ok(())
    }

    /// Advances the contiguous CRYPTO ACK offset. A later packet can be
    /// acknowledged before an earlier one is; only advancing on contiguity
    /// prevents `cleanup_crypto` from forgetting CRYPTO data that may still be
    /// lost and need retransmission.
    fn advance_crypto_acked(&mut self, index: usize, start: u64, end: u64) {
        let space = &mut self.spaces[index];
        if start <= space.crypto_acked {
            space.crypto_acked = space.crypto_acked.max(end);
        } else {
            space.crypto_acked_extra.push((start, end));
        }
        loop {
            let mut merged = false;
            let mut position = 0;
            while position < space.crypto_acked_extra.len() {
                let (range_start, range_end) = space.crypto_acked_extra[position];
                if range_start <= space.crypto_acked {
                    space.crypto_acked = space.crypto_acked.max(range_end);
                    space.crypto_acked_extra.remove(position);
                    merged = true;
                } else {
                    position += 1;
                }
            }
            if !merged {
                break;
            }
        }
    }

    fn cleanup_crypto(&mut self, space: SpaceId) {
        let index = space.index();
        let acked = self.spaces[index].crypto_acked;
        self.spaces[index]
            .crypto_in_flight
            .retain(|(offset, data)| offset.saturating_add(data.len() as u64) > acked);
    }

    fn detect_lost(&mut self, now: Instant, space: SpaceId, largest_acked: u64) {
        let index = space.index();
        let lost = crate::protocol::loss::detect_lost(
            now,
            &self.spaces[index].sent,
            space,
            largest_acked,
            self.rtt.loss_delay(),
        );
        for pn in lost {
            let Some(packet) = self.spaces[index].sent.remove(pn) else {
                continue;
            };
            for meta in &packet.stream_frames {
                if let Some(stream) = self.streams.get_mut(&meta.stream_id)
                    && let Some(send) = stream.send.as_mut()
                {
                    send.on_lost(meta.offset);
                }
            }
            for stream_id in &packet.reset_streams {
                if let Some(stream) = self.streams.get_mut(stream_id)
                    && let Some(send) = stream.send.as_mut()
                {
                    send.requeue_reset();
                }
            }
            for stream_id in &packet.stop_sending {
                if let Some(stream) = self.streams.get_mut(stream_id)
                    && let Some(recv) = stream.recv.as_mut()
                {
                    recv.requeue_stop();
                }
            }
            if let Some((lost_offset, _)) = packet.crypto_offset {
                let mut requeue = Vec::new();
                while let Some((offset, data)) = self.spaces[index].crypto_in_flight.pop_front() {
                    if offset.saturating_add(data.len() as u64) > lost_offset {
                        requeue.push((offset, data));
                    }
                }
                for entry in requeue.into_iter().rev() {
                    self.spaces[index].crypto_send.push_front(entry);
                }
                self.spaces[index].crypto_next_offset = self.spaces[index].crypto_next_offset.min(lost_offset);
            }
            if packet.in_flight {
                self.cc.on_packet_lost(packet.size as u64, largest_acked);
            }
        }
    }

    /// Requeues the oldest ack-eliciting packets in `space` after a PTO.
    pub(crate) fn pto_retransmit(&mut self, space: SpaceId) {
        let index = space.index();
        let pns: Vec<u64> = self.spaces[index]
            .sent
            .iter()
            .filter(|packet| packet.space == space && packet.ack_eliciting)
            .map(|packet| packet.pn)
            .take(2)
            .collect();
        for pn in pns {
            let Some(packet) = self.spaces[index].sent.remove(pn) else {
                continue;
            };
            for meta in &packet.stream_frames {
                if let Some(stream) = self.streams.get_mut(&meta.stream_id)
                    && let Some(send) = stream.send.as_mut()
                {
                    send.on_lost(meta.offset);
                }
            }
            for stream_id in &packet.reset_streams {
                if let Some(stream) = self.streams.get_mut(stream_id)
                    && let Some(send) = stream.send.as_mut()
                {
                    send.requeue_reset();
                }
            }
            for stream_id in &packet.stop_sending {
                if let Some(stream) = self.streams.get_mut(stream_id)
                    && let Some(recv) = stream.recv.as_mut()
                {
                    recv.requeue_stop();
                }
            }
            if let Some((lost_offset, _)) = packet.crypto_offset {
                let mut requeue = Vec::new();
                while let Some((offset, data)) = self.spaces[index].crypto_in_flight.pop_front() {
                    if offset.saturating_add(data.len() as u64) > lost_offset {
                        requeue.push((offset, data));
                    }
                }
                for entry in requeue.into_iter().rev() {
                    self.spaces[index].crypto_send.push_front(entry);
                }
                self.spaces[index].crypto_next_offset = self.spaces[index].crypto_next_offset.min(lost_offset);
            }
            if packet.in_flight {
                // A PTO is not a congestion signal: drop the packet from the
                // in-flight count without reducing the congestion window.
                self.cc.on_packet_discarded(packet.size as u64);
            }
        }
    }

    fn on_stream_frame(&mut self, stream_id: u64, offset: u64, fin: bool, data: Bytes) -> Result<(), TransportError> {
        let Some(stream) = self.streams.get_mut(&stream_id) else {
            self.create_remote_stream(stream_id)?;
            return self.on_stream_frame(stream_id, offset, fin, data);
        };
        let Some(recv) = stream.recv.as_mut() else {
            return Err(transport(TransportErrorCode::STREAM_STATE_ERROR, "STREAM on send-only stream"));
        };
        let end = offset.saturating_add(data.len() as u64);
        if end > crate::protocol::varint::MAX {
            return Err(transport(TransportErrorCode::FRAME_ENCODING_ERROR, "stream offset overflow"));
        }
        let previous = recv.highest_received();
        let delta = end.saturating_sub(previous);
        if !self.conn_recv.can_receive(delta) {
            return Err(transport(
                TransportErrorCode::FLOW_CONTROL_ERROR,
                "connection flow control exceeded",
            ));
        }
        recv.on_stream(offset, data, fin).map_err(|error| match error {
            crate::protocol::stream::StreamError::FlowControl => {
                transport(TransportErrorCode::FLOW_CONTROL_ERROR, "stream flow control exceeded")
            }
            crate::protocol::stream::StreamError::FinalSize => {
                transport(TransportErrorCode::FINAL_SIZE_ERROR, "final size changed")
            }
            _ => transport(TransportErrorCode::FRAME_ENCODING_ERROR, "invalid STREAM frame"),
        })?;
        self.conn_recv.on_received(delta);
        Ok(())
    }

    fn on_reset_stream(&mut self, stream_id: u64, code: u64, final_size: u64) -> Result<(), TransportError> {
        if !self.streams.contains_key(&stream_id) {
            self.create_remote_stream(stream_id)?;
        }
        let stream = self.streams.get_mut(&stream_id).expect("created above");
        let Some(recv) = stream.recv.as_mut() else {
            return Err(transport(
                TransportErrorCode::STREAM_STATE_ERROR,
                "RESET_STREAM on send-only stream",
            ));
        };
        let was_reset = recv.is_reset();
        let previous = recv.highest_received();
        let delta = final_size.saturating_sub(previous);
        if !self.conn_recv.can_receive(delta) {
            return Err(transport(
                TransportErrorCode::FLOW_CONTROL_ERROR,
                "connection flow control exceeded",
            ));
        }
        let read_offset = recv.read_offset();
        let result = recv.on_reset(code, final_size);
        result.map_err(|error| match error {
            crate::protocol::stream::StreamError::FlowControl => {
                transport(TransportErrorCode::FLOW_CONTROL_ERROR, "RESET_STREAM flow control")
            }
            crate::protocol::stream::StreamError::FinalSize => {
                transport(TransportErrorCode::FINAL_SIZE_ERROR, "RESET_STREAM final size")
            }
            _ => transport(TransportErrorCode::PROTOCOL_VIOLATION, "invalid RESET_STREAM"),
        })?;
        self.conn_recv.on_received(delta);
        if !was_reset {
            // The application will never read data buffered on a reset stream.
            // Credit the discarded bytes so the connection window does not
            // shrink permanently after a series of resets.
            let unread = final_size.saturating_sub(read_offset);
            self.conn_recv.on_consumed(unread);
        }
        Ok(())
    }

    fn create_remote_stream(&mut self, stream_id: u64) -> Result<(), TransportError> {
        let id = StreamId::from_u64(stream_id);
        if id.initiator() == self.side {
            return Err(transport(TransportErrorCode::STREAM_STATE_ERROR, "peer used a local stream ID"));
        }
        let limit = if id.is_bidi() {
            self.local_max_bidi
        } else {
            self.local_max_uni
        };
        if id.index() >= limit {
            return Err(transport(TransportErrorCode::STREAM_LIMIT_ERROR, "peer exceeded stream limit"));
        }
        let (send_limit, recv_limit) = match self.peer_params.as_ref() {
            Some(params) if id.is_bidi() => {
                (params.initial_max_stream_data_bidi_remote, self.config.stream_receive_window)
            }
            Some(params) => (params.initial_max_stream_data_uni, self.config.stream_receive_window),
            None => (0, self.config.stream_receive_window),
        };
        let stream = Stream::remote(
            id,
            send_limit,
            recv_limit,
            self.config.stream_receive_window,
            self.config.stream_reassembly_chunks,
            self.config.send_buffer_size,
        );
        self.streams.insert(stream_id, stream);
        if id.is_bidi() {
            self.peer_opened_bidi = self.peer_opened_bidi.saturating_add(1);
            self.accept_bi.push_back(stream_id);
        } else {
            self.peer_opened_uni = self.peer_opened_uni.saturating_add(1);
            self.accept_uni.push_back(stream_id);
        }
        Ok(())
    }

    fn valid_remote_stream_id(&self, stream_id: u64) -> bool {
        let id = StreamId::from_u64(stream_id);
        if id.initiator() == self.side {
            return true;
        }
        let limit = if id.is_bidi() {
            self.local_max_bidi
        } else {
            self.local_max_uni
        };
        id.index() < limit
    }

    fn on_new_connection_id(
        &mut self,
        sequence: u64,
        retire_prior_to: u64,
        connection_id: ConnectionId,
        reset_token: [u8; 16],
    ) -> Result<(), TransportError> {
        if connection_id.is_empty() {
            return Err(transport(
                TransportErrorCode::PROTOCOL_VIOLATION,
                "NEW_CONNECTION_ID with zero-length CID",
            ));
        }
        if retire_prior_to > sequence {
            return Err(transport(
                TransportErrorCode::PROTOCOL_VIOLATION,
                "NEW_CONNECTION_ID retire_prior_to exceeds sequence",
            ));
        }
        if let Some(existing) = self.peer_cids.iter().find(|cid| cid.sequence == sequence) {
            if existing.cid != connection_id || existing.reset_token != reset_token {
                return Err(transport(
                    TransportErrorCode::PROTOCOL_VIOLATION,
                    "NEW_CONNECTION_ID changed an existing CID",
                ));
            }
            return Ok(());
        }
        if sequence < self.retired_cid_watermark {
            // Already retired by a previous retire_prior_to; acknowledge.
            self.queue_retire_cid(sequence)?;
            return Ok(());
        }
        let limit = usize::try_from(self.config.active_connection_id_limit)
            .unwrap_or(2)
            .clamp(2, MAX_ACTIVE_PEER_CIDS);
        let staying = self
            .peer_cids
            .iter()
            .filter(|cid| cid.sequence >= retire_prior_to)
            .count();
        if staying >= limit && sequence >= retire_prior_to {
            return Err(transport(
                TransportErrorCode::CONNECTION_ID_LIMIT_ERROR,
                "too many peer connection IDs",
            ));
        }
        if !self.peer_reset_tokens.contains(&reset_token) {
            if self.peer_reset_tokens.len() >= MAX_ACTIVE_PEER_CIDS {
                return Err(transport(
                    TransportErrorCode::CONNECTION_ID_LIMIT_ERROR,
                    "too many peer reset tokens",
                ));
            }
            self.peer_reset_tokens.push(reset_token);
        }
        self.peer_cids.push(PeerCid {
            sequence,
            cid: connection_id,
            reset_token,
        });
        if retire_prior_to > self.retired_cid_watermark {
            let retired: SmallVec<u64, 8> = self
                .peer_cids
                .iter()
                .filter(|cid| cid.sequence < retire_prior_to)
                .map(|cid| cid.sequence)
                .collect();
            for sequence in retired {
                self.queue_retire_cid(sequence)?;
            }
            self.peer_cids.retain(|cid| cid.sequence >= retire_prior_to);
            self.retired_cid_watermark = retire_prior_to;
        }
        Ok(())
    }

    fn queue_retire_cid(&mut self, sequence: u64) -> Result<(), TransportError> {
        if self.pending_retire_cids.contains(&sequence) {
            return Ok(());
        }
        if self.pending_retire_cids.len() >= MAX_PENDING_RETIRED_CIDS {
            return Err(transport(
                TransportErrorCode::CONNECTION_ID_LIMIT_ERROR,
                "too many retired CIDs",
            ));
        }
        self.pending_retire_cids.push(sequence);
        Ok(())
    }

    fn on_retire_connection_id(&mut self, sequence: u64) -> Result<(), TransportError> {
        let Some(index) = self.local_cids.iter().position(|cid| cid.sequence == sequence) else {
            // Retiring an unknown or already-retired sequence is harmless.
            return Ok(());
        };
        if self.local_cids.len() == 1 {
            return Err(transport(
                TransportErrorCode::PROTOCOL_VIOLATION,
                "RETIRE_CONNECTION_ID for the last active CID",
            ));
        }
        self.local_cids.remove(index);
        self.maybe_issue_local_cids();
        Ok(())
    }

    fn on_datagram_frame(&mut self, data: Bytes) {
        if self.datagram_max_local == 0 {
            return;
        }
        let limit = self.config.datagram_receive_buffer_size.unwrap_or(0);
        if self.datagrams_recv.len() >= 1024 || self.datagrams_recv_bytes + data.len() > limit {
            return;
        }
        self.datagrams_recv_bytes += data.len();
        self.datagrams_recv.push_back(data);
    }

    fn handle_retry(&mut self, _now: Instant, header: &PacketHeader, packet: &[u8]) {
        if self.side != Side::Client || self.handshake_confirmed || self.retry_received {
            return;
        }
        let PacketHeader::Retry {
            version,
            dst_cid,
            src_cid,
            token,
            ..
        } = header
        else {
            return;
        };
        if *version != self.version || *dst_cid != self.local_cid {
            return;
        }
        if self.spaces[SpaceId::Initial.index()].ack.largest_received().is_some() {
            // A Retry must be discarded after any Initial packet from the
            // server has been processed (RFC 9000 §17.2.5.2).
            return;
        }
        let Some(original) = self.original_dcid.as_ref() else {
            return;
        };
        let tag_start = packet.len().saturating_sub(16);
        if tag_start < 1 {
            return;
        }
        let header_len = packet.len().saturating_sub(token.len() + 16);
        if !self
            .session
            .is_valid_retry(original, &packet[..header_len], &packet[header_len..])
        {
            return;
        }
        if token.is_empty() || token.len() > MAX_TOKEN_LEN {
            return;
        }
        self.retry_received = true;
        self.remote_cid = src_cid.clone();
        self.retry_scid = Some(src_cid.clone());
        self.retry_token = Some(token.clone());
        self.spaces[SpaceId::Initial.index()].keys = Some(self.session.initial_keys(&self.remote_cid, Side::Client));
        self.spaces[SpaceId::Initial.index()].next_pn = 0;
        self.spaces[SpaceId::Initial.index()].crypto_send.clear();
        self.spaces[SpaceId::Initial.index()].crypto_in_flight.clear();
        self.spaces[SpaceId::Initial.index()].crypto_next_offset = 0;
        self.spaces[SpaceId::Initial.index()].crypto_acked = 0;
        self.spaces[SpaceId::Initial.index()].crypto_acked_extra.clear();
        self.spaces[SpaceId::Initial.index()].ack = Default::default();
        if let Some(hello) = self.client_hello.clone() {
            self.spaces[SpaceId::Initial.index()].crypto_next_offset = hello.len() as u64;
            self.spaces[SpaceId::Initial.index()].crypto_send.push_back((0, hello));
        } else {
            let _ = self.write_crypto();
        }
    }

    fn next_challenge(&mut self, now: Instant) -> [u8; 8] {
        // SplitMix64 over the clock, a counter, and the local CID. The value
        // is encrypted on the wire; this avoids needing an RNG in the
        // datagram path while keeping challenges distinct.
        self.path_challenge_counter = self.path_challenge_counter.wrapping_add(1);
        let mut seed = now.to_micros() ^ self.path_challenge_counter.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        for (index, byte) in self.path_challenge_seed.iter().enumerate() {
            seed ^= u64::from(*byte) << ((index & 7) * 8);
        }
        for (index, byte) in self.local_cid.as_bytes().iter().take(8).enumerate() {
            seed ^= u64::from(*byte) << (index * 8);
        }
        seed = (seed ^ (seed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        seed = (seed ^ (seed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        seed ^= seed >> 31;
        seed.to_be_bytes()
    }

    fn start_server_path_validation(&mut self, now: Instant, remote: SocketAddr, received: usize) {
        if self.candidate.is_some() || self.side != Side::Server || !self.config.enable_migration {
            return;
        }
        let challenge = self.next_challenge(now);
        let mut anti_amp = AntiAmplification::new();
        anti_amp.on_received(received);
        self.candidate = Some(CandidatePath {
            remote,
            peer_cid: self.remote_cid.clone(),
            previous_peer_cid: self.remote_cid.clone(),
            challenge,
            last_sent: now,
            retries: 0,
            anti_amp,
        });
        self.pending_path_frames.push_back(PendingPathFrame {
            destination: remote,
            data: challenge,
            kind: PathFrameKind::Challenge,
        });
    }

    fn start_pending_migration(&mut self, now: Instant) {
        let Some(remote) = self.pending_migration.take() else {
            return;
        };
        if self.candidate.is_some() {
            self.pending_migration = Some(remote);
            return;
        }
        let Some(peer_cid) = self
            .peer_cids
            .iter()
            .find(|cid| cid.sequence != self.active_peer_cid_seq)
            .or_else(|| self.peer_cids.first())
            .map(|cid| cid.cid.clone())
        else {
            return;
        };
        let challenge = self.next_challenge(now);
        let mut anti_amp = AntiAmplification::new();
        anti_amp.validate();
        self.candidate = Some(CandidatePath {
            remote,
            peer_cid: peer_cid.clone(),
            previous_peer_cid: self.remote_cid.clone(),
            challenge,
            last_sent: now,
            retries: 0,
            anti_amp,
        });
        self.remote_cid = peer_cid;
        self.pending_path_frames.push_back(PendingPathFrame {
            destination: remote,
            data: challenge,
            kind: PathFrameKind::Challenge,
        });
    }

    fn abort_candidate(&mut self) {
        if let Some(candidate) = self.candidate.take() {
            self.remote_cid = candidate.previous_peer_cid;
        }
    }

    fn on_path_response(&mut self, now: Instant, from: SocketAddr, data: [u8; 8]) {
        let Some(candidate) = self.candidate.as_ref() else {
            return;
        };
        // The response must arrive on the path being validated. Accepting a
        // response from the old path would let a peer redirect traffic to an
        // address it never validated.
        if candidate.remote != from {
            return;
        }
        if candidate.challenge != data {
            return;
        }
        self.activate_candidate(now);
    }

    fn activate_candidate(&mut self, _now: Instant) {
        let Some(candidate) = self.candidate.take() else {
            return;
        };
        if candidate.previous_peer_cid != candidate.peer_cid
            && let Some(index) = self
                .peer_cids
                .iter()
                .position(|cid| cid.cid == candidate.previous_peer_cid)
        {
            let sequence = self.peer_cids[index].sequence;
            self.peer_cids.remove(index);
            let _ = self.queue_retire_cid(sequence);
        }
        self.remote = candidate.remote;
        self.remote_cid = candidate.peer_cid;
        self.active_peer_cid_seq = self
            .peer_cids
            .iter()
            .find(|cid| cid.cid == self.remote_cid)
            .map(|cid| cid.sequence)
            .unwrap_or(0);
        self.path = PathState::new(self.remote, true);
        self.path.validated = true;
        self.anti_amp = candidate.anti_amp;
        self.anti_amp.validate();
        self.rtt = RttEstimator::new(self.config.max_ack_delay);
        self.cc = match self.config.congestion {
            CongestionAlgorithm::NewReno => Box::new(NewReno::new(u64::from(self.config.max_udp_payload_size))),
            CongestionAlgorithm::Cubic => Box::new(Cubic::new(u64::from(self.config.max_udp_payload_size))),
            CongestionAlgorithm::FixedWindow => Box::new(FixedWindow::new(u64::from(self.config.max_udp_payload_size))),
        };
    }

    fn prepare_path_frames(&mut self, now: Instant) {
        if let Some(candidate) = &mut self.candidate
            && now.saturating_sub(candidate.last_sent) >= Duration::from_millis(300)
        {
            if candidate.retries >= 2 {
                self.abort_candidate();
            } else {
                candidate.retries = candidate.retries.saturating_add(1);
                candidate.last_sent = now;
                self.pending_path_frames.push_back(PendingPathFrame {
                    destination: candidate.remote,
                    data: candidate.challenge,
                    kind: PathFrameKind::Challenge,
                });
            }
        }
        self.start_pending_migration(now);
        self.maybe_start_preferred(now);
    }

    fn maybe_start_preferred(&mut self, now: Instant) {
        if self.preferred_tried
            || self.side != Side::Client
            || !self.handshake_confirmed
            || !self.config.use_preferred_address
        {
            return;
        }
        if self.peer_disable_migration {
            self.preferred_tried = true;
            return;
        }
        let Some(preferred) = self.preferred_address.clone() else {
            return;
        };
        self.preferred_tried = true;
        let remote = preferred
            .ipv4
            .map(SocketAddr::V4)
            .or_else(|| preferred.ipv6.map(SocketAddr::V6));
        let Some(remote) = remote else {
            return;
        };
        if !self.peer_cids.iter().any(|cid| cid.cid == preferred.connection_id) {
            let sequence = self.peer_cids.iter().map(|cid| cid.sequence).max().unwrap_or(0) + 1;
            if self.peer_cids.len() < MAX_ACTIVE_PEER_CIDS {
                self.peer_cids.push(PeerCid {
                    sequence,
                    cid: preferred.connection_id.clone(),
                    reset_token: preferred.reset_token,
                });
            }
        }
        let _ = now;
        self.pending_migration = Some(remote);
    }

    fn maybe_issue_local_cids(&mut self) {
        let Some(peer) = &self.peer_params else {
            return;
        };
        let target = usize::try_from(peer.active_connection_id_limit)
            .unwrap_or(2)
            .clamp(1, MAX_ACTIVE_PEER_CIDS + 1);
        while self.local_cids.len() < target && !self.pregen_local_cids.is_empty() {
            let cid = self.pregen_local_cids.remove(0);
            self.pending_new_cids.push_back(cid.sequence);
            self.local_cids.push(cid);
        }
    }

    fn refresh_idle_deadline(&mut self) {
        self.idle_deadline = self.idle_timeout.map(|timeout| self.last_activity + timeout);
    }

    /// Installs Initial keys before processing the first client packet.
    pub fn install_initial_keys(&mut self, keys: crate::protocol::crypto::Keys) {
        self.spaces[SpaceId::Initial.index()].keys = Some(keys);
    }
}

fn protocol(reason: &'static str) -> TransportError {
    TransportError::new(TransportErrorCode::PROTOCOL_VIOLATION, reason)
}

fn transport(code: TransportErrorCode, reason: &'static str) -> TransportError {
    TransportError::new(code, reason)
}

fn frame_error(frame_type: u64, reason: &'static str) -> TransportError {
    TransportError::new(TransportErrorCode::FRAME_ENCODING_ERROR, reason).with_frame(frame_type)
}

impl Connection {
    /// Builds the next outgoing packet into `buf`.
    ///
    /// Returns the number of bytes written, or `None` if there is nothing to
    /// send. The caller is responsible for sending the datagram to
    /// [`Connection::remote_address`].
    pub fn poll_transmit(&mut self, now: Instant, buf: &mut [u8]) -> Option<CoreTransmit> {
        if self.is_closed() {
            return None;
        }
        if let Err(error) = self.write_crypto() {
            self.transport_error(error);
            return None;
        }
        self.reap_streams();
        self.refresh_idle_deadline();
        self.prepare_path_frames(now);

        let mut out = core::mem::take(&mut self.send_buf);
        out.clear();
        out.reserve(self.config.max_udp_payload_size as usize);
        let mut result = None;
        if let Some(frame) = self.pending_path_frames.pop_front() {
            if let Some(len) = self.build_path_packet(now, &mut out, buf, frame) {
                result = Some(CoreTransmit {
                    len,
                    destination: frame.destination,
                });
            } else {
                self.pending_path_frames.push_front(frame);
            }
        }
        if result.is_none()
            && let Some(len) = self.poll_transmit_inner(now, &mut out, buf)
        {
            result = Some(CoreTransmit {
                len,
                destination: self.remote,
            });
        }
        self.send_buf = out;
        result
    }

    fn build_path_packet(
        &mut self,
        now: Instant,
        out: &mut Vec<u8>,
        buf: &mut [u8],
        frame: PendingPathFrame,
    ) -> Option<usize> {
        let index = SpaceId::Data.index();
        self.spaces[index].keys.as_ref()?;
        let tag_len = self.spaces[index].keys.as_ref()?.packet.local.tag_len();
        let pn = self.spaces[index].next_pn;
        if !self.spaces[index].sent.can_insert(pn) {
            return None;
        }
        let largest_acked = self.spaces[index].largest_acked.unwrap_or(0);
        let pn_enc = PacketNumber::new(pn, largest_acked);
        let pn_len = pn_enc.len();
        out.clear();
        out.push(0x40 | ((self.key_phase as u8) << 2) | (pn_len as u8 - 1));
        out.extend_from_slice(self.remote_cid.as_bytes());
        let pn_offset = out.len();
        pn_enc.encode(out);
        let header_len = out.len();
        match frame.kind {
            PathFrameKind::Challenge => {
                VarInt::from_u64_saturating(0x1a).encode(out);
            }
            PathFrameKind::Response => {
                VarInt::from_u64_saturating(0x1b).encode(out);
            }
        }
        out.extend_from_slice(&frame.data);
        // RFC 9000 §8.2.1 recommends padding PATH_CHALLENGE datagrams to the
        // maximum payload size so path MTU problems surface during validation.
        // An unvalidated path may not have enough anti-amplification credit
        // for a padded datagram, so fall back to the smallest valid probe.
        let minimum = out.len() + tag_len;
        let allowance = self
            .candidate
            .as_ref()
            .filter(|c| c.remote == frame.destination && !c.anti_amp.is_validated())
            .map(|c| usize::try_from(c.anti_amp.allowance()).unwrap_or(usize::MAX))
            .unwrap_or(usize::MAX);
        let target = usize::from(self.config.max_udp_payload_size.max(1200))
            .min(allowance)
            .max(minimum);
        if target > allowance || minimum > allowance {
            return None;
        }
        if out.len() + tag_len < target {
            out.resize(target - tag_len, 0);
        }
        let total_len = out.len() + tag_len;
        // PATH_RESPONSE is not ack-eliciting and therefore not in flight; it
        // must not be blocked by the congestion window (RFC 9000 Table 3).
        let ack_eliciting = frame.kind == PathFrameKind::Challenge;
        if total_len > buf.len()
            || total_len > usize::from(self.config.max_udp_payload_size.max(1200))
            || (ack_eliciting && !self.cc.can_send(total_len as u64))
        {
            return None;
        }
        let (tag, hp) = {
            let keys = self.spaces[index].keys.as_ref()?;
            let (header, payload) = out.split_at_mut(header_len);
            let tag = keys.packet.local.encrypt(pn, header, payload).ok()?;
            (tag, &keys.header.local)
        };
        out.extend_from_slice(&tag);
        hp.encrypt(pn_offset, out).ok()?;
        let total_len = out.len();
        if total_len > buf.len() {
            return None;
        }
        buf[..total_len].copy_from_slice(out);
        // A lost PATH_RESPONSE is recovered by the peer retransmitting its
        // challenge.
        let sent = SentPacket {
            pn,
            time_sent: now,
            size: total_len,
            ack_eliciting,
            in_flight: ack_eliciting,
            space: SpaceId::Data,
            stream_frames: SmallVec::new(),
            reset_streams: SmallVec::new(),
            stop_sending: SmallVec::new(),
            crypto_offset: None,
            path_response: frame.kind == PathFrameKind::Response,
            control: true,
        };
        let mut evicted = Vec::new();
        self.spaces[index].sent.insert(sent, &mut evicted);
        self.spaces[index].next_pn = pn.saturating_add(1);
        self.spaces[index].largest_sent = Some(pn);
        self.loss[index].on_packet_sent(now, ack_eliciting);
        if ack_eliciting {
            self.cc.on_packet_sent(total_len as u64);
        }
        // Packets that stopped being tracked must leave the in-flight count,
        // or the congestion window stays blocked forever.
        for packet in evicted {
            if packet.in_flight {
                self.cc.on_packet_discarded(packet.size as u64);
            }
        }
        self.sent_since_key_update = self.sent_since_key_update.saturating_add(1);
        if let Some(candidate) = self.candidate.as_mut().filter(|c| c.remote == frame.destination) {
            candidate.anti_amp.on_sent(total_len);
        } else {
            self.anti_amp.on_sent(total_len);
        }
        Some(total_len)
    }

    fn poll_transmit_inner(&mut self, now: Instant, out: &mut Vec<u8>, buf: &mut [u8]) -> Option<usize> {
        for space in [SpaceId::Initial, SpaceId::Handshake, SpaceId::Data] {
            let index = space.index();
            if self.spaces[index].keys.is_none() {
                continue;
            }
            if !self.space_has_data(now, space) {
                continue;
            }
            if let Some(len) = self.build_packet(now, space, out, buf) {
                return Some(len);
            }
        }
        None
    }

    fn space_has_data(&self, now: Instant, space: SpaceId) -> bool {
        let index = space.index();
        if self.close.is_some() && !self.close_sent && self.highest_space == space {
            return true;
        }
        if !self.spaces[index].crypto_send.is_empty() {
            return true;
        }
        if self.spaces[index].ack.should_ack(now) || (space != SpaceId::Data && self.spaces[index].ack.ack_pending()) {
            return true;
        }
        if self.loss[index].probe_required || self.spaces[index].pending_ping {
            return true;
        }
        if space != SpaceId::Data {
            return false;
        }
        if self.pending_max_streams_bidi
            || self.pending_max_streams_uni
            || !self.pending_new_cids.is_empty()
            || !self.pending_retire_cids.is_empty()
        {
            return true;
        }
        if self.conn_recv.update_pending() {
            return true;
        }
        if self.streams.values().any(|stream| {
            stream
                .recv
                .as_ref()
                .is_some_and(|recv| recv.flow_update_pending() || recv.has_pending_stop())
        }) {
            return true;
        }
        if self
            .streams
            .values()
            .any(|stream| stream.send.as_ref().is_some_and(|send| send.has_pending()))
        {
            return true;
        }
        if !self.datagrams_send.is_empty() {
            return true;
        }
        if self.side == Side::Server && !self.handshake_done_sent && self.handshake_confirmed {
            return true;
        }
        false
    }

    #[allow(clippy::needless_late_init)]
    fn build_packet(&mut self, now: Instant, space: SpaceId, out: &mut Vec<u8>, buf: &mut [u8]) -> Option<usize> {
        out.clear();
        if space == SpaceId::Data
            && self.state == State::Established
            && self.sent_since_key_update >= self.key_update_size
            && self.prev_crypto.as_ref().is_none_or(|prev| prev.end_packet.is_some())
        {
            self.initiate_key_update();
        }
        let index = space.index();
        let tag_len = self.spaces[index].keys.as_ref()?.packet.local.tag_len();
        let peer_max = self
            .peer_params
            .as_ref()
            .map(|params| params.effective_max_udp_payload_size())
            .unwrap_or(usize::from(self.config.max_udp_payload_size.max(1200)));
        let send_max = (self.config.max_udp_payload_size as usize)
            .min(peer_max)
            .clamp(1200, (1 << 14) - 1);
        let pn = self.spaces[index].next_pn;
        if !self.spaces[index].sent.can_insert(pn) {
            return None;
        }
        let largest_acked = self.spaces[index].largest_acked.unwrap_or(0);
        let pn_enc = PacketNumber::new(pn, largest_acked);
        let pn_len = pn_enc.len();
        let is_initial = space == SpaceId::Initial;
        let is_short = space == SpaceId::Data;
        let header_len;
        let mut length_offset = None;
        let pn_offset;

        if is_short {
            out.push(0x40 | ((self.key_phase as u8) << 2) | (pn_len as u8 - 1));
            out.extend_from_slice(self.remote_cid.as_bytes());
            pn_offset = out.len();
            pn_enc.encode(out);
            header_len = out.len();
        } else {
            let packet_type = match space {
                SpaceId::Initial => PacketType::Initial,
                SpaceId::Handshake => PacketType::Handshake,
                SpaceId::Data => unreachable!(),
            };
            out.push(0xc0 | (self.version.packet_type_bits(packet_type) << 4) | (pn_len as u8 - 1));
            out.extend_from_slice(&self.version.to_u32().to_be_bytes());
            self.remote_cid.encode_long(out);
            self.local_cid.encode_long(out);
            if is_initial {
                if let Some(token) = &self.retry_token {
                    VarInt::from_u64_saturating(token.len() as u64).encode(out);
                    out.extend_from_slice(token);
                } else {
                    VarInt::from_u64_saturating(0).encode(out);
                }
            }
            length_offset = Some(out.len());
            out.extend_from_slice(&[0x40, 0x00]);
            pn_offset = out.len();
            pn_enc.encode(out);
            header_len = out.len();
        }

        let payload_start = out.len();
        // Anti-amplification: until the peer address is validated, never send
        // more than three times the bytes received on this path. This cap must
        // include the header and AEAD tag, not just the frame payload.
        let wire_limit = usize::try_from(self.anti_amp.allowance()).unwrap_or(usize::MAX);
        let max_wire = send_max.min(wire_limit);
        let cwnd_available = self.cc.cwnd().saturating_sub(self.cc.bytes_in_flight());
        let cwnd_payload = usize::try_from(cwnd_available)
            .unwrap_or(usize::MAX)
            .saturating_sub(header_len + tag_len);
        let wire_payload_cap = max_wire.saturating_sub(header_len + tag_len);
        // ACK-only packets are not in flight and must bypass congestion
        // control; otherwise a full window could prevent the ACK that frees
        // the peer's window and deadlock both directions. When the window has
        // room, data is still capped by it.
        let congestion_blocked = cwnd_payload == 0;
        let payload_cap = if congestion_blocked {
            wire_payload_cap
        } else {
            wire_payload_cap.min(cwnd_payload)
        };
        let remaining = |used: usize| payload_cap.saturating_sub(used);
        let mut stream_frames: SmallVec<StreamFrameMeta, 2> = SmallVec::new();
        let mut reset_streams: SmallVec<u64, 2> = SmallVec::new();
        let mut stop_sending: SmallVec<u64, 2> = SmallVec::new();
        let mut crypto_offset: Option<(u64, u64)> = None;
        let mut control = false;
        let mut ack_eliciting = false;
        let mut close_frame = false;

        if let Some(close) = self.close.clone()
            && !self.close_sent
        {
            if close.application {
                frame::encode_application_close(out, close.code, &close.reason);
            } else {
                frame::encode_connection_close(out, close.code, close.frame_type, &close.reason);
            }
            // Mark the close as sent only after the whole packet is built. A
            // later anti-amplification/congestion failure must leave it
            // pending so the actor retries instead of exiting without sending.
            close_frame = true;
        }

        if let Some(ack) = self.spaces[index].ack.take_ack(now, self.config.ack_delay_exponent) {
            encode_ack(out, &ack);
        }

        if !congestion_blocked {
            loop {
                let Some((offset, data)) = self.spaces[index].crypto_send.front().cloned() else {
                    break;
                };
                let available = remaining(out.len());
                if available < 4 {
                    break;
                }
                let header = 1 + VarInt::size_of(offset) + VarInt::size_of(data.len() as u64);
                if header + 1 > available {
                    break;
                }
                let take = data.len().min(available.saturating_sub(header));
                if take == 0 {
                    break;
                }
                frame::encode_crypto(out, offset, &data[..take]);
                match &mut crypto_offset {
                    Some((_, len)) => *len = len.saturating_add(take as u64),
                    None => crypto_offset = Some((offset, take as u64)),
                }
                control = true;
                ack_eliciting = true;
                if take == data.len() {
                    self.spaces[index].crypto_send.pop_front();
                } else {
                    self.spaces[index].crypto_send[0] = (offset + take as u64, data.slice(take..));
                }
                self.spaces[index]
                    .crypto_in_flight
                    .push_back((offset, data.slice(..take)));
            }
        }

        if space == SpaceId::Data && !congestion_blocked {
            if self.side == Side::Server
                && !self.handshake_done_sent
                && self.handshake_confirmed
                && remaining(out.len()) >= 1
            {
                VarInt::from_u64_saturating(0x1e).encode(out);
                self.handshake_done_sent = true;
                control = true;
                ack_eliciting = true;
            }

            if self.pending_max_streams_bidi && remaining(out.len()) >= 9 {
                VarInt::from_u64_saturating(0x12).encode(out);
                VarInt::from_u64_saturating(self.local_max_bidi).encode(out);
                self.pending_max_streams_bidi = false;
                control = true;
                ack_eliciting = true;
            }
            if self.pending_max_streams_uni && remaining(out.len()) >= 9 {
                VarInt::from_u64_saturating(0x13).encode(out);
                VarInt::from_u64_saturating(self.local_max_uni).encode(out);
                self.pending_max_streams_uni = false;
                control = true;
                ack_eliciting = true;
            }

            while let Some(sequence) = self.pending_new_cids.front().copied() {
                let Some(cid) = self.local_cids.iter().find(|cid| cid.sequence == sequence) else {
                    self.pending_new_cids.pop_front();
                    continue;
                };
                let needed = 1 + VarInt::size_of(sequence) + VarInt::size_of(0) + 1 + cid.cid.len() + 16;
                if needed > remaining(out.len()) {
                    break;
                }
                VarInt::from_u64_saturating(0x18).encode(out);
                VarInt::from_u64_saturating(sequence).encode(out);
                VarInt::from_u64_saturating(0).encode(out);
                out.push(cid.cid.len() as u8);
                out.extend_from_slice(cid.cid.as_bytes());
                out.extend_from_slice(&cid.reset_token);
                self.pending_new_cids.pop_front();
                control = true;
                ack_eliciting = true;
            }
            while let Some(sequence) = self.pending_retire_cids.first().copied() {
                if remaining(out.len()) < 1 + VarInt::size_of(sequence) {
                    break;
                }
                VarInt::from_u64_saturating(0x19).encode(out);
                VarInt::from_u64_saturating(sequence).encode(out);
                self.pending_retire_cids.remove(0);
                control = true;
                ack_eliciting = true;
            }

            if let Some(limit) = self.conn_recv.take_update() {
                if remaining(out.len()) < 9 {
                    self.conn_recv.force_update();
                } else {
                    VarInt::from_u64_saturating(0x10).encode(out);
                    VarInt::from_u64_saturating(limit).encode(out);
                    control = true;
                    ack_eliciting = true;
                }
            }

            for stream in self.streams.values_mut() {
                let Some(recv) = stream.recv.as_mut() else {
                    continue;
                };
                if let Some(limit) = recv.take_flow_update() {
                    if remaining(out.len()) < 16 {
                        recv.force_flow_update();
                        break;
                    }
                    VarInt::from_u64_saturating(0x11).encode(out);
                    VarInt::from_u64_saturating(stream.id.into_inner()).encode(out);
                    VarInt::from_u64_saturating(limit).encode(out);
                    control = true;
                    ack_eliciting = true;
                }
            }

            if remaining(out.len()) >= 2 && !self.datagrams_send.is_empty() {
                while let Some(data) = self.datagrams_send.front() {
                    let needed = 1 + VarInt::size_of(data.len() as u64) + data.len();
                    if needed > remaining(out.len()) {
                        break;
                    }
                    let data = self.datagrams_send.pop_front().expect("front checked");
                    self.datagrams_send_bytes = self.datagrams_send_bytes.saturating_sub(data.len());
                    frame::encode_datagram(out, &data);
                    control = true;
                    ack_eliciting = true;
                    if remaining(out.len()) < 2 {
                        break;
                    }
                }
            }

            let conn_available = self.conn_send.available();
            if conn_available > 0 {
                for stream in self.streams.values_mut() {
                    let Some(send) = stream.send.as_mut() else {
                        continue;
                    };
                    while remaining(out.len()) >= 12 {
                        let available = usize::try_from(conn_available).unwrap_or(usize::MAX);
                        let max = remaining(out.len()).min(available).min(16 * 1024);
                        if max == 0 {
                            break;
                        }
                        let previous_next = send.next_offset();
                        let Some((offset, data, fin)) = send.poll_send(max) else {
                            break;
                        };
                        if data.is_empty() && !fin {
                            break;
                        }
                        let len: usize = data.iter().map(Bytes::len).sum();
                        frame::encode_stream_parts(out, stream.id.into_inner(), offset, &data, fin);
                        let newly_sent = (offset.saturating_add(len as u64)).saturating_sub(previous_next);
                        if newly_sent > 0 {
                            self.conn_send.on_sent(newly_sent);
                        }
                        stream_frames.push(StreamFrameMeta {
                            stream_id: stream.id.into_inner(),
                            offset,
                            len: len as u64,
                            fin,
                        });
                        ack_eliciting = true;
                        if data.is_empty() {
                            break;
                        }
                    }
                }
            }

            for stream in self.streams.values_mut() {
                let id = stream.id.into_inner();
                if let Some(send) = stream.send.as_mut()
                    && let Some((code, final_size)) = send.take_reset()
                {
                    let needed = 1 + VarInt::size_of(id) + VarInt::size_of(code) + VarInt::size_of(final_size);
                    if needed > remaining(out.len()) {
                        send.requeue_reset();
                        break;
                    }
                    VarInt::from_u64_saturating(0x04).encode(out);
                    VarInt::from_u64_saturating(id).encode(out);
                    VarInt::from_u64_saturating(code).encode(out);
                    VarInt::from_u64_saturating(final_size).encode(out);
                    reset_streams.push(id);
                    control = true;
                    ack_eliciting = true;
                }
                if let Some(recv) = stream.recv.as_mut()
                    && let Some(code) = recv.take_stop()
                {
                    let needed = 1 + VarInt::size_of(id) + VarInt::size_of(code);
                    if needed > remaining(out.len()) {
                        recv.requeue_stop();
                        break;
                    }
                    VarInt::from_u64_saturating(0x05).encode(out);
                    VarInt::from_u64_saturating(id).encode(out);
                    VarInt::from_u64_saturating(code).encode(out);
                    stop_sending.push(id);
                    control = true;
                    ack_eliciting = true;
                }
            }

            if ack_eliciting {
                control = true;
            }
        }

        // A PTO probe or keep-alive PING must go out even when the congestion
        // window is full (RFC 9002 §7.5): suppressing the probe would leave
        // the connection with no armed retransmission timer, because
        // `poll_timeout` does not return the PTO deadline while a probe is
        // pending. The probe still counts toward the in-flight bytes.
        if (self.loss[index].probe_required || self.spaces[index].pending_ping) && remaining(out.len()) >= 1 {
            VarInt::from_u64_saturating(0x01).encode(out);
            self.spaces[index].pending_ping = false;
            self.loss[index].probe_required = false;
            control = true;
            ack_eliciting = true;
        }

        if out.len() == payload_start && !close_frame {
            return None;
        }

        // Initial datagrams must be at least 1200 bytes.
        if is_initial {
            let total = out.len() + tag_len;
            if total < 1200 {
                let padding = 1200 - total;
                if out.len() + padding > send_max || out.len() + padding + tag_len > wire_limit {
                    return None;
                }
                out.resize(out.len() + padding, 0);
            }
        }

        // Header protection samples 16 bytes starting four bytes after the
        // packet number. A short packet (for example a lone PING probe) must
        // be padded or the sample runs past the end and the packet cannot be
        // protected (RFC 9001 §5.4.2).
        let sample_len = self.spaces[index].keys.as_ref()?.header.local.sample_len();
        let minimum_len = pn_offset
            .saturating_add(4)
            .saturating_add(sample_len)
            .saturating_sub(tag_len);
        if out.len() < minimum_len {
            let padding = minimum_len - out.len();
            if remaining(out.len()) < padding {
                return None;
            }
            out.resize(minimum_len, 0);
        }

        let payload_len_plain = out.len() - payload_start;
        let total_len = out.len() + tag_len;
        if total_len > buf.len() || total_len > send_max || total_len > wire_limit {
            return None;
        }

        if let Some(length_offset) = length_offset {
            let payload_len = pn_len + payload_len_plain + tag_len;
            if payload_len >= (1 << 14) {
                return None;
            }
            let encoded = 0x4000u16 | payload_len as u16;
            out[length_offset..length_offset + 2].copy_from_slice(&encoded.to_be_bytes());
        }

        let (tag, hp) = {
            let keys = self.spaces[index].keys.as_ref()?;
            let (header, payload) = out.split_at_mut(header_len);
            let tag = match keys.packet.local.encrypt(pn, header, payload) {
                Ok(tag) => tag,
                Err(_error) => {
                    return None;
                }
            };
            (tag, &keys.header.local)
        };
        out.extend_from_slice(&tag);
        if let Err(_error) = hp.encrypt(pn_offset, out) {
            return None;
        }

        let total_len = out.len();
        if total_len > buf.len() {
            return None;
        }
        buf[..total_len].copy_from_slice(out);

        let ack_eliciting = ack_eliciting && !close_frame;
        if ack_eliciting {
            self.last_keep_alive = now;
        }
        let in_flight = ack_eliciting;
        let sent = SentPacket {
            pn,
            time_sent: now,
            size: total_len,
            ack_eliciting,
            in_flight,
            space,
            stream_frames,
            reset_streams,
            stop_sending,
            crypto_offset,
            path_response: false,
            control,
        };
        if is_short {
            self.sent_since_key_update = self.sent_since_key_update.saturating_add(1);
        }
        let mut evicted = Vec::new();
        self.spaces[index].sent.insert(sent, &mut evicted);
        self.spaces[index].next_pn = pn.saturating_add(1);
        self.spaces[index].largest_sent = Some(pn);
        self.loss[index].on_packet_sent(now, ack_eliciting);
        if in_flight {
            self.cc.on_packet_sent(total_len as u64);
        }
        // Packets that stopped being tracked must leave the in-flight count,
        // or the congestion window stays blocked forever.
        for packet in evicted {
            if packet.in_flight {
                self.cc.on_packet_discarded(packet.size as u64);
            }
        }
        self.anti_amp.on_sent(total_len);
        if close_frame {
            self.close_sent = true;
            self.state = State::Closing;
            self.draining_until = Some(now + Duration::from_secs(3));
        }
        Some(total_len)
    }
}

fn encode_ack(out: &mut Vec<u8>, ack: &AckToSend) {
    let ty = if ack.ecn.is_some() { 0x03 } else { 0x02 };
    VarInt::from_u64_saturating(ty).encode(out);
    VarInt::from_u64_saturating(ack.largest).encode(out);
    VarInt::from_u64_saturating(ack.delay).encode(out);
    let extra = ack.ranges.len().saturating_sub(1) as u64;
    VarInt::from_u64_saturating(extra).encode(out);
    let Some(first) = ack.ranges.first() else {
        VarInt::from_u64_saturating(0).encode(out);
        return;
    };
    VarInt::from_u64_saturating(first.end().saturating_sub(*first.start())).encode(out);
    let mut previous_start = *first.start();
    for range in ack.ranges.iter().skip(1) {
        let gap = previous_start.saturating_sub(*range.end()).saturating_sub(2);
        VarInt::from_u64_saturating(gap).encode(out);
        VarInt::from_u64_saturating(range.end().saturating_sub(*range.start())).encode(out);
        previous_start = *range.start();
    }
    if let Some(ecn) = ack.ecn {
        VarInt::from_u64_saturating(ecn.ect0).encode(out);
        VarInt::from_u64_saturating(ecn.ect1).encode(out);
        VarInt::from_u64_saturating(ecn.ce).encode(out);
    }
}
