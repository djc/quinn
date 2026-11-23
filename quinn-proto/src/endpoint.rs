use std::{
    collections::{HashMap, hash_map},
    convert::TryFrom,
    fmt, mem,
    net::{IpAddr, SocketAddr},
    ops::{Index, IndexMut},
    sync::Arc,
};

use bytes::{BufMut, Bytes, BytesMut};
use rand::{
    Rng, RngExt, SeedableRng,
    rngs::{StdRng, SysRng},
};
use rustc_hash::FxHashMap;
use slab::Slab;
use thiserror::Error;
use tracing::{debug, error, trace, warn};

use crate::{
    Duration, INITIAL_MTU, Instant, MAX_CID_SIZE, MIN_INITIAL_SIZE, RESET_TOKEN_SIZE, ResetToken,
    Side, Transmit, TransportConfig, TransportError,
    cid_generator::ConnectionIdGenerator,
    coding::BufMutExt,
    config::{ClientConfig, EndpointConfig, ServerConfig},
    connection::{Connection, ConnectionArgs, ConnectionError, SideArgs},
    crypto::{self, Keys},
    frame,
    packet::{
        FixedLengthConnectionIdParser, Header, InitialHeader, InitialPacket, PacketDecodeError,
        PacketNumber, PartialDecode, ProtectedInitialHeader,
    },
    shared::{
        ConnectionEvent, ConnectionEventInner, ConnectionId, DatagramConnectionEvent, EcnCodepoint,
        EndpointEvent, EndpointEventInner, IssuedCid,
    },
    token::{IncomingToken, InvalidRetryTokenError, Token, TokenPayload},
    transport_parameters::{PreferredAddress, TransportParameters},
};

/// The main entry point to the library
///
/// This object performs no I/O whatsoever. Instead, it consumes incoming packets and
/// connection-generated events via `handle` and `handle_event`.
pub struct Endpoint {
    rng: StdRng,
    index: ConnectionIndex,
    connections: Slab<ConnectionMeta>,
    local_cid_generator: Box<dyn ConnectionIdGenerator>,
    config: Arc<EndpointConfig>,
    server_config: Option<Arc<ServerConfig>>,
    /// Whether the underlying UDP socket promises not to fragment packets
    allow_mtud: bool,
    /// Time at which a stateless reset was most recently sent
    last_stateless_reset: Option<Instant>,
    /// Buffered Initial and 0-RTT messages for pending incoming connections
    incoming_buffers: Slab<IncomingBuffer>,
    all_incoming_buffers_total_bytes: u64,
}

impl Endpoint {
    /// Create a new endpoint
    ///
    /// `allow_mtud` enables path MTU detection when requested by `Connection` configuration for
    /// better performance. This requires that outgoing packets are never fragmented, which can be
    /// achieved via e.g. the `IPV6_DONTFRAG` socket option.
    ///
    /// Returns an error if the endpoint cannot be seeded from the operating system random source.
    pub fn new(
        config: Arc<EndpointConfig>,
        server_config: Option<Arc<ServerConfig>>,
        allow_mtud: bool,
    ) -> Self {
        Self {
            rng: match config.rng_seed {
                Some(seed) => StdRng::from_seed(seed),
                None => StdRng::try_from_rng(&mut SysRng)
                    .expect("failed to seed random number generator from system"),
            },
            index: ConnectionIndex::default(),
            connections: Slab::new(),
            local_cid_generator: (config.connection_id_generator_factory.as_ref())(),
            config,
            server_config,
            allow_mtud,
            last_stateless_reset: None,
            incoming_buffers: Slab::new(),
            all_incoming_buffers_total_bytes: 0,
        }
    }

    /// Replace the server configuration, affecting new incoming connections only
    ///
    /// Pending incoming connections retain the configuration active when they first arrived.
    pub fn set_server_config(&mut self, server_config: Option<Arc<ServerConfig>>) {
        self.server_config = server_config;
    }

    /// Process `EndpointEvent`s emitted from related `Connection`s
    ///
    /// In turn, processing this event may return a `ConnectionEvent` for the same `Connection`.
    pub fn handle_event(
        &mut self,
        ch: ConnectionHandle,
        event: EndpointEvent,
    ) -> Option<ConnectionEvent> {
        use EndpointEventInner::*;
        match event.0 {
            NeedIdentifiers(now, n) => {
                return Some(self.send_new_identifiers(now, ch, n));
            }
            ResetToken(remote, token) => {
                if let Some(old) = self.connections[ch].reset_token.replace((remote, token)) {
                    self.index.connection_reset_tokens.remove(old.0, old.1);
                }
                if self.index.connection_reset_tokens.insert(remote, token, ch) {
                    warn!("duplicate reset token");
                }
            }
            RetireConnectionId(now, seq, allow_more_cids) => {
                if let Some(cid) = self.connections[ch].loc_cids.remove(&seq) {
                    trace!("peer retired CID {}: {}", seq, cid);
                    self.index.retire(cid);
                    if allow_more_cids {
                        return Some(self.send_new_identifiers(now, ch, 1));
                    }
                }
            }
            Drained => {
                if let Some(conn) = self.connections.try_remove(ch.0) {
                    self.index.remove(&conn);
                } else {
                    // This indicates a bug in downstream code, which could cause spurious
                    // connection loss instead of this error if the CID was (re)allocated prior to
                    // the illegal call.
                    error!(id = ch.0, "unknown connection drained");
                }
            }
        }
        None
    }

    /// Process an incoming UDP datagram
    pub fn handle(
        &mut self,
        now: Instant,
        remote: SocketAddr,
        local_ip: Option<IpAddr>,
        ecn: Option<EcnCodepoint>,
        data: BytesMut,
        buf: &mut Vec<u8>,
    ) -> Option<DatagramEvent> {
        // Partially decode packet or short-circuit if unable
        let datagram_len = data.len();
        let event = match PartialDecode::new(
            data,
            &FixedLengthConnectionIdParser::new(self.local_cid_generator.cid_len()),
            &self.config.supported_versions,
            self.config.grease_quic_bit,
        ) {
            Ok((first_decode, remaining)) => DatagramConnectionEvent {
                now,
                remote,
                ecn,
                first_decode,
                remaining,
            },
            Err(PacketDecodeError::UnsupportedVersion {
                src_cid,
                dst_cid,
                version,
            }) => {
                if self.server_config.is_none() {
                    debug!("dropping packet with unsupported version");
                    return None;
                }
                // RFC 9000 §5.2.2: "Servers MUST drop smaller packets that specify unsupported
                // versions." Responding to short packets would let a spoofed source elicit a
                // Version Negotiation packet larger than the datagram that triggered it.
                if datagram_len < MIN_INITIAL_SIZE as usize {
                    debug!("dropping short packet with unsupported version");
                    return None;
                }
                trace!("sending version negotiation");
                // Negotiate versions
                Header::VersionNegotiate {
                    random: self.rng.random::<u8>() | 0x40,
                    src_cid: dst_cid,
                    dst_cid: src_cid,
                }
                .encode(buf);
                // Grease with a reserved version
                buf.write::<u32>(match version {
                    0x0a1a_2a3a => 0x0a1a_2a4a,
                    _ => 0x0a1a_2a3a,
                });
                for &version in &self.config.supported_versions {
                    buf.write(version);
                }
                return Some(DatagramEvent::Response(Transmit {
                    destination: remote,
                    ecn: None,
                    size: buf.len(),
                    segment_size: None,
                    src_ip: local_ip,
                }));
            }
            Err(e) => {
                trace!("malformed header: {}", e);
                return None;
            }
        };

        let addresses = FourTuple { remote, local_ip };
        let dst_cid = event.first_decode.dst_cid();

        if let Some(route_to) = self.index.get(&addresses, &event.first_decode) {
            // Handle packet on existing connection
            match route_to {
                RouteDatagramTo::Incoming(incoming_idx) => {
                    let incoming_buffer = &mut self.incoming_buffers[incoming_idx];
                    let config = &incoming_buffer.server_config;

                    if incoming_buffer
                        .total_bytes
                        .checked_add(datagram_len as u64)
                        .is_some_and(|n| n <= config.incoming_buffer_size)
                        && self
                            .all_incoming_buffers_total_bytes
                            .checked_add(datagram_len as u64)
                            .is_some_and(|n| n <= config.incoming_buffer_size_total)
                    {
                        incoming_buffer.datagrams.push(event);
                        incoming_buffer.total_bytes += datagram_len as u64;
                        self.all_incoming_buffers_total_bytes += datagram_len as u64;
                    }

                    None
                }
                RouteDatagramTo::Connection(ch) => Some(DatagramEvent::ConnectionEvent(
                    ch,
                    ConnectionEvent(ConnectionEventInner::Datagram(event)),
                )),
            }
        } else if event.first_decode.initial_header().is_some() {
            // Potentially create a new connection

            self.handle_first_packet(datagram_len, event, addresses, buf)
        } else if event.first_decode.has_long_header() {
            debug!(
                "ignoring non-initial packet for unknown connection {}",
                dst_cid
            );
            None
        } else if !event.first_decode.is_initial()
            && self.local_cid_generator.validate(dst_cid).is_err()
        {
            debug!("dropping packet with invalid CID");
            None
        } else if dst_cid.is_empty() {
            trace!("dropping unrecognized short packet without ID");
            None
        } else {
            // If we got this far, we're receiving a seemingly valid packet for an unknown
            // connection. Send a stateless reset if possible.
            self.stateless_reset(now, datagram_len, addresses, dst_cid, buf)
                .map(DatagramEvent::Response)
        }
    }

    fn stateless_reset(
        &mut self,
        now: Instant,
        inciting_dgram_len: usize,
        addresses: FourTuple,
        dst_cid: ConnectionId,
        buf: &mut Vec<u8>,
    ) -> Option<Transmit> {
        if self
            .last_stateless_reset
            .is_some_and(|last| last + self.config.min_reset_interval > now)
        {
            debug!("ignoring unexpected packet within minimum stateless reset interval");
            return None;
        }

        /// Minimum amount of padding for the stateless reset to look like a short-header packet
        const MIN_PADDING_LEN: usize = 5;

        // Prevent amplification attacks and reset loops by ensuring we pad to at most 1 byte
        // smaller than the inciting packet.
        let max_padding_len = match inciting_dgram_len.checked_sub(RESET_TOKEN_SIZE) {
            Some(headroom) if headroom > MIN_PADDING_LEN => headroom - 1,
            _ => {
                debug!(
                    "ignoring unexpected {} byte packet: not larger than minimum stateless reset size",
                    inciting_dgram_len
                );
                return None;
            }
        };

        debug!(
            "sending stateless reset for {} to {}",
            dst_cid, addresses.remote
        );
        self.last_stateless_reset = Some(now);
        // Resets with at least this much padding can't possibly be distinguished from real packets
        const IDEAL_MIN_PADDING_LEN: usize = MIN_PADDING_LEN + MAX_CID_SIZE;
        let padding_len = if max_padding_len <= IDEAL_MIN_PADDING_LEN {
            max_padding_len
        } else {
            self.rng
                .random_range(IDEAL_MIN_PADDING_LEN..max_padding_len)
        };
        buf.reserve(padding_len + RESET_TOKEN_SIZE);
        buf.resize(padding_len, 0);
        self.rng.fill_bytes(&mut buf[0..padding_len]);
        buf[0] = 0b0100_0000 | (buf[0] >> 2);
        buf.extend_from_slice(&ResetToken::new(&*self.config.reset_key, dst_cid));

        debug_assert!(buf.len() < inciting_dgram_len);

        Some(Transmit {
            destination: addresses.remote,
            ecn: None,
            size: buf.len(),
            segment_size: None,
            src_ip: addresses.local_ip,
        })
    }

    /// Initiate a connection
    pub fn connect(
        &mut self,
        now: Instant,
        config: ClientConfig,
        remote: SocketAddr,
        server_name: &str,
    ) -> Result<(ConnectionHandle, Connection), ConnectError> {
        if self.cids_exhausted() {
            return Err(ConnectError::CidsExhausted);
        }
        if remote.port() == 0 || remote.ip().is_unspecified() {
            return Err(ConnectError::InvalidRemoteAddress(remote));
        }
        if !self.config.supported_versions.contains(&config.version) {
            return Err(ConnectError::UnsupportedVersion);
        }

        let remote_id = (config.initial_dst_cid_provider)();
        trace!(initial_dcid = %remote_id);

        let ch = ConnectionHandle(self.connections.vacant_key());
        let loc_cid = self.new_cid(RouteDatagramTo::Connection(ch));
        let params = TransportParameters::new(
            &config.transport,
            &self.config,
            self.local_cid_generator.as_ref(),
            loc_cid,
            None,
            &mut self.rng,
        );
        let tls = config
            .crypto
            .start_session(config.version, server_name, &params)
            .inspect_err(|_| {
                // Remove just issued connection id
                self.index.connection_ids.remove(&loc_cid);
            })?;

        let conn = self.add_connection(
            ch,
            config.version,
            remote_id,
            loc_cid,
            remote_id,
            FourTuple {
                remote,
                local_ip: None,
            },
            now,
            tls,
            config.transport,
            SideArgs::Client {
                token_store: config.token_store,
                server_name: server_name.into(),
            },
        );
        Ok((ch, conn))
    }

    fn send_new_identifiers(
        &mut self,
        now: Instant,
        ch: ConnectionHandle,
        num: u64,
    ) -> ConnectionEvent {
        let mut ids = vec![];
        for _ in 0..num {
            let id = self.new_cid(RouteDatagramTo::Connection(ch));
            let meta = &mut self.connections[ch];
            let sequence = meta.cids_issued;
            meta.cids_issued += 1;
            meta.loc_cids.insert(sequence, id);
            ids.push(IssuedCid {
                sequence,
                id,
                reset_token: ResetToken::new(&*self.config.reset_key, id),
            });
        }
        ConnectionEvent(ConnectionEventInner::NewIdentifiers(ids, now))
    }

    /// Generate and reserve a local connection ID
    fn new_cid(&mut self, route_to: RouteDatagramTo) -> ConnectionId {
        loop {
            let cid = self.local_cid_generator.generate_cid();
            if cid.is_empty() {
                // Zero-length CID; nothing to track
                debug_assert_eq!(self.local_cid_generator.cid_len(), 0);
                return cid;
            }
            if let hash_map::Entry::Vacant(e) = self.index.connection_ids.entry(cid) {
                e.insert(route_to);
                break cid;
            }
        }
    }

    fn handle_first_packet(
        &mut self,
        datagram_len: usize,
        event: DatagramConnectionEvent,
        addresses: FourTuple,
        buf: &mut Vec<u8>,
    ) -> Option<DatagramEvent> {
        let dst_cid = event.first_decode.dst_cid();
        let header = event.first_decode.initial_header().unwrap();

        let Some(server_config) = &self.server_config else {
            debug!("packet for unrecognized connection {}", dst_cid);
            return self
                .stateless_reset(event.now, datagram_len, addresses, dst_cid, buf)
                .map(DatagramEvent::Response);
        };

        if datagram_len < MIN_INITIAL_SIZE as usize {
            debug!("ignoring short initial for connection {}", dst_cid);
            return None;
        }

        // Saturation only happens under heavy load, where deriving initial keys per Initial just to
        // reply with CONNECTION_REFUSED would starve packet processing for existing connections.
        if self.cids_exhausted() || self.incoming_buffers.len() >= server_config.max_incoming {
            debug!(
                "ignoring initial for connection {} due to saturation",
                dst_cid
            );
            return None;
        }

        if !server_config.crypto.supports_version(header.version) {
            // This probably indicates that the user set supported_versions incorrectly in
            // `EndpointConfig`.
            debug!(
                "ignoring initial packet version {:#x} unsupported by cryptographic layer",
                header.version
            );
            return None;
        }
        let server_config = server_config.clone();

        // Initial keys aren't derived here. That's left until the application accepts or refuses
        // the attempt, as most of the cost of an Initial that is retried or ignored would be in the
        // keys. For the same reason, the Initials turned down below get no close in response:
        // encrypting one takes those keys, and a flood of such packets would starve packet
        // processing for existing connections.
        if !self.is_valid_initial_dst_cid(header) {
            debug!(
                "ignoring initial with invalid DCID length {}",
                header.dst_cid.len()
            );
            return None;
        }

        let (version, src_cid) = (header.version, header.src_cid);
        // Header protection doesn't cover the token
        let token = match IncomingToken::from_header(
            dst_cid,
            event.first_decode.initial_token(),
            &server_config,
            addresses.remote,
        ) {
            Ok(token) => token,
            Err(InvalidRetryTokenError) => {
                // RFC 9000 §8.1.2 recommends closing with INVALID_TOKEN, and allows discarding the
                // packet, which leaves the client to time out
                debug!("ignoring initial with invalid retry token");
                return None;
            }
        };

        let incoming_idx = self.incoming_buffers.insert(IncomingBuffer {
            server_config: server_config.clone(),
            datagrams: Vec::new(),
            total_bytes: 0,
        });
        self.index.insert_initial_incoming(dst_cid, incoming_idx);

        Some(DatagramEvent::NewConnection(Incoming {
            received_at: event.now,
            addresses,
            ecn: event.ecn,
            packet: FirstPacket::Protected(event.first_decode),
            rest: event.remaining,
            server_config,
            version,
            dst_cid,
            src_cid,
            token,
            incoming_idx,
            improper_drop_warner: IncomingImproperDropWarner,
        }))
    }

    /// Attempt to accept this incoming connection (an error may still occur)
    ///
    /// Equivalent to [`start_accept()`](Self::start_accept) followed by [`Accepting::accept()`] and
    /// [`finish_accept()`](Self::finish_accept).
    // box err to avoid clippy::result_large_err
    pub fn accept(
        &mut self,
        incoming: Incoming,
        now: Instant,
        buf: &mut Vec<u8>,
        server_config: Option<Arc<ServerConfig>>,
    ) -> Result<(ConnectionHandle, Connection), Box<AcceptError>> {
        let accepting = self.start_accept(incoming, now, buf, server_config)?;
        self.finish_accept(accepting.accept(), buf)
    }

    /// Begin accepting this incoming connection, reserving endpoint state for it
    ///
    /// This is the first of three phases which together are equivalent to
    /// [`accept()`](Self::accept). It does only the work that needs the endpoint: validating the
    /// attempt, issuing connection IDs, and arranging for datagrams addressed to the connection to
    /// be buffered. TLS session setup, connection construction, and first-packet handling are
    /// deferred to [`Accepting::accept()`], which does not need the endpoint and can therefore run
    /// concurrently with other operations on it, e.g. outside a lock guarding it. The result must
    /// then be passed to [`finish_accept()`](Self::finish_accept) on this endpoint, which registers
    /// the connection and delivers the buffered datagrams to it, or releases the reserved state if
    /// the handshake failed.
    ///
    /// Until `finish_accept`, the attempt counts toward [`ServerConfig::max_incoming()`], and
    /// datagrams buffered for it toward [`ServerConfig::incoming_buffer_size()`] and
    /// [`ServerConfig::incoming_buffer_size_total()`].
    ///
    /// On error, no endpoint state remains reserved for the attempt.
    // box err to avoid clippy::result_large_err
    pub fn start_accept(
        &mut self,
        mut incoming: Incoming,
        now: Instant,
        buf: &mut Vec<u8>,
        server_config: Option<Arc<ServerConfig>>,
    ) -> Result<Accepting, Box<AcceptError>> {
        let remote_address_validated = incoming.remote_address_validated();

        let Incoming {
            src_cid,
            dst_cid,
            version,
            ..
        } = incoming;
        let server_config = server_config.unwrap_or_else(|| incoming.server_config.clone());

        if server_config
            .transport
            .max_idle_timeout
            .is_some_and(|timeout| {
                timeout.into_inner() != 0
                    && incoming.received_at + Duration::from_millis(timeout.into()) <= now
            })
        {
            debug!("abandoning accept of stale initial");
            self.ignore(incoming);
            return Err(Box::new(AcceptError {
                cause: ConnectionError::TimedOut,
                response: None,
            }));
        }

        if self.cids_exhausted() {
            debug!("refusing connection");
            let response = self.refuse(incoming, buf);
            return Err(Box::new(AcceptError {
                cause: ConnectionError::CidsExhausted,
                response: Some(response),
            }));
        }

        if !incoming.decrypt() {
            self.ignore(incoming);
            return Err(Box::new(AcceptError {
                cause: TransportError::PROTOCOL_VIOLATION("authentication failed").into(),
                response: None,
            }));
        };

        let loc_cid = self.new_cid(RouteDatagramTo::Incoming(incoming.incoming_idx));
        let mut params = TransportParameters::new(
            &server_config.transport,
            &self.config,
            self.local_cid_generator.as_ref(),
            loc_cid,
            Some(&server_config),
            &mut self.rng,
        );
        params.stateless_reset_token = Some(ResetToken::new(&*self.config.reset_key, loc_cid));
        params.original_dst_cid = Some(incoming.token.orig_dst_cid);
        params.retry_src_cid = incoming.token.retry_src_cid;
        let mut pref_addr_cid = None;
        if server_config.has_preferred_address() {
            let cid = self.new_cid(RouteDatagramTo::Incoming(incoming.incoming_idx));
            pref_addr_cid = Some(cid);
            params.preferred_address = Some(PreferredAddress {
                address_v4: server_config.preferred_address_v4,
                address_v6: server_config.preferred_address_v6,
                connection_id: cid,
                stateless_reset_token: ResetToken::new(&*self.config.reset_key, cid),
            });
        }

        // The attempt is now committed: the `Incoming` is consumed, and the state reserved above is
        // released only by `finish_accept`.
        let Incoming {
            received_at,
            addresses,
            ecn,
            packet,
            rest,
            incoming_idx,
            improper_drop_warner,
            ..
        } = incoming;
        improper_drop_warner.dismiss();
        let FirstPacket::Decrypted(first) = packet else {
            unreachable!("first packet was decrypted above");
        };
        let DecryptedInitial {
            packet,
            number: packet_number,
            crypto,
        } = *first;

        let mut rng_seed = [0; 32];
        self.rng.fill_bytes(&mut rng_seed);
        let server_crypto = server_config.crypto.clone();
        let args = ConnectionArgs {
            endpoint_config: self.config.clone(),
            transport_config: server_config.transport.clone(),
            init_cid: dst_cid,
            loc_cid,
            rem_cid: src_cid,
            remote: addresses.remote,
            local_ip: addresses.local_ip,
            local_cid_len: self.local_cid_generator.cid_len(),
            local_cid_lifetime: self.local_cid_generator.cid_lifetime(),
            now: received_at,
            version,
            allow_mtud: self.allow_mtud,
            rng_seed,
            side_args: SideArgs::Server {
                server_config,
                pref_addr_cid,
                path_validated: remote_address_validated,
            },
        };

        Ok(Accepting {
            incoming_idx,
            packet_number,
            packet,
            rest,
            ecn,
            crypto,
            server_crypto,
            params,
            args,
            guard: AcceptDropGuard,
        })
    }

    /// Complete acceptance of a connection begun by [`start_accept()`](Self::start_accept)
    ///
    /// Must be called on the same endpoint. On success, the connection is registered with the
    /// endpoint and any datagrams for it that arrived since `start_accept` are delivered to it.
    /// On failure, the state reserved by `start_accept` is released, and `buf` may be populated
    /// with a close packet to send to the peer, as for [`accept()`](Self::accept).
    // box err to avoid clippy::result_large_err
    pub fn finish_accept(
        &mut self,
        accepted: Accepted,
        buf: &mut Vec<u8>,
    ) -> Result<(ConnectionHandle, Connection), Box<AcceptError>> {
        let Accepted {
            incoming_idx,
            init_cid,
            loc_cid,
            pref_addr_cid,
            addresses,
            version,
            src_cid,
            crypto,
            result,
            guard,
        } = accepted;
        guard.dismiss();

        let mut conn = match result {
            Ok(conn) => conn,
            Err(cause) => {
                debug!("handshake failed: {}", cause);
                let response = match &cause {
                    ConnectionError::TransportError(e) => Some(self.initial_close(
                        version,
                        addresses,
                        &crypto,
                        src_cid,
                        e.clone(),
                        buf,
                    )),
                    _ => None,
                };
                // Release the routes and buffer slot reserved by `start_accept`
                self.index.remove_initial(init_cid);
                self.index.retire(loc_cid);
                if let Some(cid) = pref_addr_cid {
                    self.index.retire(cid);
                }
                self.remove_incoming_buffer(incoming_idx);
                return Err(Box::new(AcceptError { cause, response }));
            }
        };

        let incoming_buffer = self.remove_incoming_buffer(incoming_idx);
        let ch = ConnectionHandle(self.connections.vacant_key());
        // Re-points the routes reserved by `start_accept` at the connection
        self.register_connection(
            ch,
            init_cid,
            loc_cid,
            pref_addr_cid,
            addresses,
            Side::Server,
        );
        trace!(id = ch.0, icid = %init_cid, "new connection");

        for event in incoming_buffer.datagrams {
            conn.handle_event(ConnectionEvent(ConnectionEventInner::Datagram(event)))
        }

        Ok((ch, conn))
    }

    /// Check if we should refuse a connection attempt regardless of the packet's contents
    fn is_valid_initial_dst_cid(&self, header: &ProtectedInitialHeader) -> bool {
        // RFC9000 §7.2 dictates that initial (client-chosen) destination CIDs must be at least 8
        // bytes. If this is a Retry packet, then the length must instead match our usual CID
        // length. If we ever issue non-Retry address validation tokens via `NEW_TOKEN`, then we'll
        // also need to validate CID length for those after decoding the token.
        header.dst_cid.len() >= 8
            || (!header.token_pos.is_empty()
                && header.dst_cid.len() == self.local_cid_generator.cid_len())
    }

    /// Reject this incoming connection attempt
    pub fn refuse(&mut self, incoming: Incoming, buf: &mut Vec<u8>) -> Transmit {
        let local_id = self.local_cid_generator.generate_cid();
        let transmit = incoming.refusal(local_id, buf);
        self.ignore(incoming);
        transmit
    }

    /// Respond with a retry packet, requiring the client to retry with address validation
    ///
    /// Errors if `incoming.may_retry()` is false.
    pub fn retry(&mut self, incoming: Incoming, buf: &mut Vec<u8>) -> Result<Transmit, RetryError> {
        if !incoming.may_retry() {
            return Err(RetryError(Box::new(incoming)));
        }

        // The peer will use this as the DCID of its following Initials. Initial DCIDs are
        // looked up separately from Handshake/Data DCIDs, so there is no risk of collision
        // with established connections. In the unlikely event that a collision occurs
        // between two connections in the initial phase, both will fail fast and may be
        // retried by the application layer.
        let loc_cid = self.local_cid_generator.generate_cid();
        let transmit = incoming.retry_packet(loc_cid, &mut self.rng, buf);
        self.ignore(incoming);
        Ok(transmit)
    }

    /// Ignore this incoming connection attempt, not sending any packet in response
    ///
    /// Doing this actively, rather than merely dropping the [`Incoming`], is necessary to prevent
    /// memory leaks due to state within [`Endpoint`] tracking the incoming connection.
    pub fn ignore(&mut self, incoming: Incoming) {
        self.release(incoming.ignore());
    }

    /// Create a [`Responder`] for connection attempts made to this endpoint
    pub fn responder(&mut self) -> Responder {
        let mut seed = [0; 32];
        self.rng.fill_bytes(&mut seed);
        Responder {
            cid_generator: (self.config.connection_id_generator_factory.as_ref())(),
            rng: StdRng::from_seed(seed),
        }
    }

    /// Forget a connection attempt that was answered by a [`Responder`], or ignored
    ///
    /// Until then the attempt counts toward [`ServerConfig::max_incoming()`], and datagrams
    /// addressed to it are buffered.
    pub fn release(&mut self, release: IncomingRelease) {
        self.index.remove_initial(release.dst_cid);
        self.remove_incoming_buffer(release.incoming_idx);
        release.improper_drop_warner.dismiss();
    }

    fn remove_incoming_buffer(&mut self, incoming_idx: usize) -> IncomingBuffer {
        let incoming_buffer = self.incoming_buffers.remove(incoming_idx);
        self.all_incoming_buffers_total_bytes -= incoming_buffer.total_bytes;
        incoming_buffer
    }

    fn add_connection(
        &mut self,
        ch: ConnectionHandle,
        version: u32,
        init_cid: ConnectionId,
        loc_cid: ConnectionId,
        rem_cid: ConnectionId,
        addresses: FourTuple,
        now: Instant,
        tls: Box<dyn crypto::Session>,
        transport_config: Arc<TransportConfig>,
        side_args: SideArgs,
    ) -> Connection {
        let mut rng_seed = [0; 32];
        self.rng.fill_bytes(&mut rng_seed);
        let side = side_args.side();
        let pref_addr_cid = side_args.pref_addr_cid();
        let conn = Connection::new(
            tls,
            ConnectionArgs {
                endpoint_config: self.config.clone(),
                transport_config,
                init_cid,
                loc_cid,
                rem_cid,
                remote: addresses.remote,
                local_ip: addresses.local_ip,
                local_cid_len: self.local_cid_generator.cid_len(),
                local_cid_lifetime: self.local_cid_generator.cid_lifetime(),
                now,
                version,
                allow_mtud: self.allow_mtud,
                rng_seed,
                side_args,
            },
        );

        self.register_connection(ch, init_cid, loc_cid, pref_addr_cid, addresses, side);

        conn
    }

    /// Register endpoint-owned metadata and routes for an active connection.
    fn register_connection(
        &mut self,
        ch: ConnectionHandle,
        init_cid: ConnectionId,
        loc_cid: ConnectionId,
        pref_addr_cid: Option<ConnectionId>,
        addresses: FourTuple,
        side: Side,
    ) {
        let mut cids_issued = 0;
        let mut loc_cids = FxHashMap::default();

        loc_cids.insert(cids_issued, loc_cid);
        cids_issued += 1;

        if let Some(cid) = pref_addr_cid {
            debug_assert_eq!(cids_issued, 1, "preferred address cid seq must be 1");
            loc_cids.insert(cids_issued, cid);
            cids_issued += 1;
        }

        let id = self.connections.insert(ConnectionMeta {
            init_cid,
            cids_issued,
            loc_cids,
            addresses,
            side,
            reset_token: None,
        });
        debug_assert_eq!(id, ch.0, "connection handle allocation out of sync");

        let conn_meta = &self.connections[ch];
        if conn_meta.side.is_server() {
            self.index.insert_initial(conn_meta.init_cid, ch);
        }
        for cid in conn_meta.loc_cids.values() {
            if cid.is_empty() {
                match conn_meta.side {
                    Side::Server => {
                        self.index
                            .incoming_connection_remotes
                            .insert(conn_meta.addresses, ch);
                    }
                    Side::Client => {
                        self.index
                            .outgoing_connection_remotes
                            .insert(conn_meta.addresses.remote, ch);
                    }
                }
            } else {
                self.index
                    .connection_ids
                    .insert(*cid, RouteDatagramTo::Connection(ch));
            }
        }
    }

    fn initial_close(
        &mut self,
        version: u32,
        addresses: FourTuple,
        crypto: &Keys,
        remote_id: ConnectionId,
        reason: TransportError,
        buf: &mut Vec<u8>,
    ) -> Transmit {
        // We don't need to worry about CID collisions in initial closes because the peer
        // shouldn't respond, and if it does, and the CID collides, we'll just drop the
        // unexpected response.
        let local_id = self.local_cid_generator.generate_cid();
        encode_initial_close(version, addresses, crypto, remote_id, local_id, reason, buf)
    }

    /// Access the configuration used by this endpoint
    pub fn config(&self) -> &EndpointConfig {
        &self.config
    }

    /// Number of connections that are currently open
    pub fn open_connections(&self) -> usize {
        self.connections.len()
    }

    /// Counter for the number of bytes currently used
    /// in the buffers for Initial and 0-RTT messages for pending incoming connections
    /// and accepts that are still being finalized
    pub fn incoming_buffer_bytes(&self) -> u64 {
        self.all_incoming_buffers_total_bytes
    }

    #[cfg(test)]
    pub(crate) fn known_connections(&self) -> usize {
        let x = self.connections.len();
        debug_assert_eq!(x, self.index.connection_ids_initial.len());
        // Not all connections have known reset tokens
        debug_assert!(x >= self.index.connection_reset_tokens.0.len());
        // Not all connections have unique remotes, and 0-length CIDs might not be in use.
        debug_assert!(x >= self.index.incoming_connection_remotes.len());
        debug_assert!(x >= self.index.outgoing_connection_remotes.len());
        x
    }

    #[cfg(test)]
    pub(crate) fn known_cids(&self) -> usize {
        self.index.connection_ids.len()
    }

    /// Whether we've used up 3/4 of the available CID space
    ///
    /// We leave some space unused so that `new_cid` can be relied upon to finish quickly. We don't
    /// bother to check when CID longer than 4 bytes are used because 2^40 connections is a lot.
    fn cids_exhausted(&self) -> bool {
        let cid_len = self.local_cid_generator.cid_len();
        if cid_len == 0 || cid_len > 4 {
            return false;
        }

        // Keep this architecture-independent: on 32-bit targets, 2usize.pow(32) overflows.
        let bits = (cid_len * 8) as u32;
        let space = 1u64 << bits;
        let reserve = 1u64 << (bits - 2);
        let len = self.index.connection_ids.len() as u64;

        len > (space - reserve)
    }
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("Endpoint")
            .field("rng", &self.rng)
            .field("index", &self.index)
            .field("connections", &self.connections)
            .field("config", &self.config)
            .field("server_config", &self.server_config)
            // incoming_buffers too large
            .field("incoming_buffers.len", &self.incoming_buffers.len())
            .field(
                "all_incoming_buffers_total_bytes",
                &self.all_incoming_buffers_total_bytes,
            )
            .finish()
    }
}

/// Buffered Initial and 0-RTT messages for a pending incoming connection
struct IncomingBuffer {
    server_config: Arc<ServerConfig>,
    datagrams: Vec<DatagramConnectionEvent>,
    total_bytes: u64,
}

/// Part of protocol state incoming datagrams can be routed to
#[derive(Copy, Clone, Debug)]
enum RouteDatagramTo {
    Incoming(usize),
    Connection(ConnectionHandle),
}

/// Maps packets to existing connections
#[derive(Default, Debug)]
struct ConnectionIndex {
    /// Identifies connections based on the initial DCID the peer utilized
    ///
    /// Uses a standard `HashMap` to protect against hash collision attacks.
    ///
    /// Used by the server, not the client.
    connection_ids_initial: HashMap<ConnectionId, RouteDatagramTo>,
    /// Identifies connections based on locally created CIDs
    ///
    /// Uses a cheaper hash function since keys are locally created
    connection_ids: FxHashMap<ConnectionId, RouteDatagramTo>,
    /// Identifies incoming connections with zero-length CIDs
    ///
    /// Uses a standard `HashMap` to protect against hash collision attacks.
    incoming_connection_remotes: HashMap<FourTuple, ConnectionHandle>,
    /// Identifies outgoing connections with zero-length CIDs
    ///
    /// We don't yet support explicit source addresses for client connections, and zero-length CIDs
    /// require a unique four-tuple, so at most one client connection with zero-length local CIDs
    /// may be established per remote. We must omit the local address from the key because we don't
    /// necessarily know what address we're sending from, and hence receiving at.
    ///
    /// Uses a standard `HashMap` to protect against hash collision attacks.
    outgoing_connection_remotes: HashMap<SocketAddr, ConnectionHandle>,
    /// Reset tokens provided by the peer for the CID each connection is currently sending to
    ///
    /// Incoming stateless resets do not have correct CIDs, so we need this to identify the correct
    /// recipient, if any.
    connection_reset_tokens: ResetTokenTable,
}

impl ConnectionIndex {
    /// Associate an incoming connection with its initial destination CID
    fn insert_initial_incoming(&mut self, dst_cid: ConnectionId, incoming_key: usize) {
        if dst_cid.is_empty() {
            return;
        }
        self.connection_ids_initial
            .insert(dst_cid, RouteDatagramTo::Incoming(incoming_key));
    }

    /// Remove an association with an initial destination CID
    fn remove_initial(&mut self, dst_cid: ConnectionId) {
        if dst_cid.is_empty() {
            return;
        }
        let removed = self.connection_ids_initial.remove(&dst_cid);
        debug_assert!(removed.is_some());
    }

    /// Associate a connection with its initial destination CID
    fn insert_initial(&mut self, dst_cid: ConnectionId, connection: ConnectionHandle) {
        if dst_cid.is_empty() {
            return;
        }
        self.connection_ids_initial
            .insert(dst_cid, RouteDatagramTo::Connection(connection));
    }

    /// Discard a connection ID
    fn retire(&mut self, dst_cid: ConnectionId) {
        self.connection_ids.remove(&dst_cid);
    }

    /// Remove all references to a connection
    fn remove(&mut self, conn: &ConnectionMeta) {
        if conn.side.is_server() {
            self.remove_initial(conn.init_cid);
        }
        for cid in conn.loc_cids.values() {
            self.connection_ids.remove(cid);
        }
        self.incoming_connection_remotes.remove(&conn.addresses);
        self.outgoing_connection_remotes
            .remove(&conn.addresses.remote);
        if let Some((remote, token)) = conn.reset_token {
            self.connection_reset_tokens.remove(remote, token);
        }
    }

    /// Find the existing connection that `datagram` should be routed to, if any
    fn get(&self, addresses: &FourTuple, datagram: &PartialDecode) -> Option<RouteDatagramTo> {
        if !datagram.dst_cid().is_empty()
            && let Some(&route) = self.connection_ids.get(&datagram.dst_cid())
        {
            return Some(route);
        }
        if (datagram.is_initial() || datagram.is_0rtt())
            && let Some(&route) = self.connection_ids_initial.get(&datagram.dst_cid())
        {
            return Some(route);
        }
        if datagram.dst_cid().is_empty() {
            if let Some(&ch) = self.incoming_connection_remotes.get(addresses) {
                return Some(RouteDatagramTo::Connection(ch));
            }
            if let Some(&ch) = self.outgoing_connection_remotes.get(&addresses.remote) {
                return Some(RouteDatagramTo::Connection(ch));
            }
        }
        let data = datagram.data();
        if data.len() < RESET_TOKEN_SIZE {
            return None;
        }
        self.connection_reset_tokens
            .get(addresses.remote, &data[data.len() - RESET_TOKEN_SIZE..])
            .cloned()
            .map(RouteDatagramTo::Connection)
    }
}

#[derive(Debug)]
pub(crate) struct ConnectionMeta {
    init_cid: ConnectionId,
    /// Number of local connection IDs that have been issued in NEW_CONNECTION_ID frames.
    cids_issued: u64,
    loc_cids: FxHashMap<u64, ConnectionId>,
    /// Remote/local addresses the connection began with
    ///
    /// Only needed to support connections with zero-length CIDs, which cannot migrate, so we don't
    /// bother keeping it up to date.
    addresses: FourTuple,
    side: Side,
    /// Reset token provided by the peer for the CID we're currently sending to, and the address
    /// being sent to
    reset_token: Option<(SocketAddr, ResetToken)>,
}

/// Encode a close in an Initial packet sent from `local_id`
fn encode_initial_close(
    version: u32,
    addresses: FourTuple,
    crypto: &Keys,
    remote_id: ConnectionId,
    local_id: ConnectionId,
    reason: TransportError,
    buf: &mut Vec<u8>,
) -> Transmit {
    let number = PacketNumber::U8(0);
    let header = Header::Initial(InitialHeader {
        dst_cid: remote_id,
        src_cid: local_id,
        number,
        token: Bytes::new(),
        version,
    });

    let partial_encode = header.encode(buf);
    let max_len = INITIAL_MTU as usize - partial_encode.header_len - crypto.packet.local.tag_len();
    frame::Close::from(reason).encode(buf, max_len);
    buf.resize(buf.len() + crypto.packet.local.tag_len(), 0);
    partial_encode.finish(buf, &*crypto.header.local, Some((0, &*crypto.packet.local)));
    Transmit {
        destination: addresses.remote,
        ecn: None,
        size: buf.len(),
        segment_size: None,
        src_ip: addresses.local_ip,
    }
}

/// Internal identifier for a `Connection` currently associated with an endpoint
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct ConnectionHandle(pub usize);

impl From<ConnectionHandle> for usize {
    fn from(x: ConnectionHandle) -> Self {
        x.0
    }
}

impl Index<ConnectionHandle> for Slab<ConnectionMeta> {
    type Output = ConnectionMeta;
    fn index(&self, ch: ConnectionHandle) -> &ConnectionMeta {
        &self[ch.0]
    }
}

impl IndexMut<ConnectionHandle> for Slab<ConnectionMeta> {
    fn index_mut(&mut self, ch: ConnectionHandle) -> &mut ConnectionMeta {
        &mut self[ch.0]
    }
}

/// Event resulting from processing a single datagram
pub enum DatagramEvent {
    /// The datagram is redirected to its `Connection`
    ConnectionEvent(ConnectionHandle, ConnectionEvent),
    /// The datagram may result in starting a new `Connection`
    NewConnection(Incoming),
    /// Response generated directly by the endpoint
    Response(Transmit),
}

/// An incoming connection for which the server has not yet begun its part of the handshake.
pub struct Incoming {
    received_at: Instant,
    addresses: FourTuple,
    ecn: Option<EcnCodepoint>,
    packet: FirstPacket,
    rest: Option<BytesMut>,
    /// Configuration in effect when the first packet arrived
    server_config: Arc<ServerConfig>,
    version: u32,
    dst_cid: ConnectionId,
    src_cid: ConnectionId,
    token: IncomingToken,
    incoming_idx: usize,
    improper_drop_warner: IncomingImproperDropWarner,
}

impl Incoming {
    /// The local IP address which was used when the peer established the connection
    ///
    /// This has the same behavior as [`Connection::local_ip`].
    pub fn local_ip(&self) -> Option<IpAddr> {
        self.addresses.local_ip
    }

    /// The peer's UDP address
    pub fn remote_address(&self) -> SocketAddr {
        self.addresses.remote
    }

    /// Whether the socket address that is initiating this connection has been validated
    ///
    /// This means that the sender of the initial packet has proved that they can receive traffic
    /// sent to `self.remote_address()`.
    ///
    /// If `self.remote_address_validated()` is false, `self.may_retry()` is guaranteed to be true.
    /// The inverse is not guaranteed.
    pub fn remote_address_validated(&self) -> bool {
        self.token.validated
    }

    /// Whether it is legal to respond with a retry packet
    ///
    /// If `self.remote_address_validated()` is false, `self.may_retry()` is guaranteed to be true.
    /// The inverse is not guaranteed.
    pub fn may_retry(&self) -> bool {
        self.token.retry_src_cid.is_none()
    }

    /// The original destination connection ID sent by the client
    pub fn orig_dst_cid(&self) -> ConnectionId {
        self.token.orig_dst_cid
    }

    /// Remove packet protection from the first packet, ahead of accepting the attempt
    ///
    /// Accepting does this itself if it wasn't done before, so calling this is optional. It needs
    /// no access to the [`Endpoint`], and can therefore run concurrently with other operations on
    /// it, e.g. outside a lock guarding it. Initial keys are derived here, which is most of what an
    /// endpoint spends on an attempt before its handshake starts.
    ///
    /// Returns whether the packet is a valid Initial. If it isn't, accepting the attempt fails.
    pub fn decrypt(&mut self) -> bool {
        let partial = match mem::replace(&mut self.packet, FirstPacket::Invalid) {
            FirstPacket::Protected(partial) => partial,
            packet => {
                self.packet = packet;
                return matches!(self.packet, FirstPacket::Decrypted(_));
            }
        };

        let Ok(crypto) = self
            .server_config
            .crypto
            .initial_keys(self.version, self.dst_cid)
        else {
            return false;
        };
        let Some(mut packet) = unprotect_initial(partial, &crypto) else {
            return false;
        };
        let number = packet.header.number.expand(0);
        if crypto
            .packet
            .remote
            .decrypt(number, &packet.header_data, &mut packet.payload)
            .is_err()
        {
            debug!(
                packet_number = number,
                "failed to authenticate initial packet"
            );
            return false;
        }

        self.packet = FirstPacket::Decrypted(Box::new(DecryptedInitial {
            packet,
            number,
            crypto,
        }));
        true
    }

    /// Ignore this connection attempt, not sending any packet in response
    ///
    /// Unlike [`Endpoint::ignore()`], this needs no access to the endpoint. The attempt stays known
    /// to it until the result is passed to [`Endpoint::release()`].
    pub fn ignore(self) -> IncomingRelease {
        IncomingRelease {
            dst_cid: self.dst_cid,
            incoming_idx: self.incoming_idx,
            improper_drop_warner: self.improper_drop_warner,
        }
    }

    /// Encode a Retry packet sent from `loc_cid`
    fn retry_packet(&self, loc_cid: ConnectionId, rng: &mut StdRng, buf: &mut Vec<u8>) -> Transmit {
        let payload = TokenPayload::Retry {
            address: self.addresses.remote,
            orig_dst_cid: self.dst_cid,
            issued: self.server_config.time_source.now(),
        };
        let token = Token::new(payload, rng).encode(&*self.server_config.token_key);

        let header = Header::Retry {
            src_cid: loc_cid,
            dst_cid: self.src_cid,
            version: self.version,
        };

        header.encode(buf);
        buf.put_slice(&token);
        buf.extend_from_slice(&self.server_config.crypto.retry_tag(
            self.version,
            self.dst_cid,
            buf,
        ));

        Transmit {
            destination: self.addresses.remote,
            ecn: None,
            size: buf.len(),
            segment_size: None,
            src_ip: self.addresses.local_ip,
        }
    }

    /// Encode a close refusing the attempt, sent from `local_id`
    fn refusal(&self, local_id: ConnectionId, buf: &mut Vec<u8>) -> Transmit {
        let derived;
        let crypto = match &self.packet {
            FirstPacket::Decrypted(first) => &first.crypto,
            FirstPacket::Protected(_) | FirstPacket::Invalid => {
                derived = self
                    .server_config
                    .crypto
                    .initial_keys(self.version, self.dst_cid)
                    .expect("version was accepted when the first packet arrived");
                &derived
            }
        };
        encode_initial_close(
            self.version,
            self.addresses,
            crypto,
            self.src_cid,
            local_id,
            TransportError::CONNECTION_REFUSED(""),
            buf,
        )
    }
}

impl fmt::Debug for Incoming {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Incoming")
            .field("addresses", &self.addresses)
            .field("ecn", &self.ecn)
            // packet doesn't implement debug
            // rest is too big and not meaningful enough
            .field("token", &self.token)
            .field("incoming_idx", &self.incoming_idx)
            // improper drop warner contains no information
            .finish_non_exhaustive()
    }
}

/// Answers connection attempts for an [`Endpoint`], without access to it
///
/// [`Endpoint::retry()`] and [`Endpoint::refuse()`] hold the endpoint for all of their work, most
/// of which is building a packet. A `Responder` builds the same packets on its own, so that this
/// can run concurrently with other operations on the endpoint, e.g. outside a lock guarding it.
/// The endpoint is involved only afterwards, and only to forget the attempt: each response comes
/// with an [`IncomingRelease`] that must be passed to [`Endpoint::release()`].
///
/// Created by [`Endpoint::responder()`].
pub struct Responder {
    cid_generator: Box<dyn ConnectionIdGenerator>,
    rng: StdRng,
}

impl Responder {
    /// Respond with a retry packet, requiring the client to retry with address validation
    ///
    /// Errors if `incoming.may_retry()` is false.
    pub fn retry(
        &mut self,
        incoming: Incoming,
        buf: &mut Vec<u8>,
    ) -> Result<(Transmit, IncomingRelease), RetryError> {
        if !incoming.may_retry() {
            return Err(RetryError(Box::new(incoming)));
        }

        let loc_cid = self.cid_generator.generate_cid();
        let transmit = incoming.retry_packet(loc_cid, &mut self.rng, buf);
        Ok((transmit, incoming.ignore()))
    }

    /// Reject this incoming connection attempt
    pub fn refuse(&mut self, incoming: Incoming, buf: &mut Vec<u8>) -> (Transmit, IncomingRelease) {
        let local_id = self.cid_generator.generate_cid();
        let transmit = incoming.refusal(local_id, buf);
        (transmit, incoming.ignore())
    }
}

impl fmt::Debug for Responder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Responder").finish_non_exhaustive()
    }
}

/// What an [`Endpoint`] still holds for a connection attempt that was answered or ignored without
/// it
///
/// Must be passed to [`Endpoint::release()`], to prevent memory leaks due to state within the
/// endpoint tracking the attempt.
#[must_use = "the endpoint keeps state for the attempt until this is passed to Endpoint::release()"]
pub struct IncomingRelease {
    dst_cid: ConnectionId,
    incoming_idx: usize,
    improper_drop_warner: IncomingImproperDropWarner,
}

impl fmt::Debug for IncomingRelease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IncomingRelease")
            .field("dst_cid", &self.dst_cid)
            .field("incoming_idx", &self.incoming_idx)
            // improper drop warner contains no information
            .finish()
    }
}

/// First packet of an [`Incoming`], from which packet protection is removed only once needed
enum FirstPacket {
    /// As received
    Protected(PartialDecode),
    /// With header protection removed and the payload decrypted
    Decrypted(Box<DecryptedInitial>),
    /// Not a valid Initial packet
    Invalid,
}

struct DecryptedInitial {
    packet: InitialPacket,
    number: u64,
    /// Initial keys, retained to send a close if the connection can't be established
    crypto: Keys,
}

/// Remove header protection from an Initial packet, if it is a valid one
fn unprotect_initial(partial: PartialDecode, crypto: &Keys) -> Option<InitialPacket> {
    let packet = match partial.finish(Some(&*crypto.header.remote)) {
        Ok(packet) => packet,
        Err(e) => {
            trace!("unable to decode initial packet: {}", e);
            return None;
        }
    };

    if !packet.reserved_bits_valid() {
        debug!("dropping connection attempt with invalid reserved bits");
        return None;
    }

    let Header::Initial(header) = packet.header else {
        panic!("non-initial first packet");
    };

    Some(InitialPacket {
        header,
        header_data: packet.header_data,
        payload: packet.payload,
    })
}

struct IncomingImproperDropWarner;

impl IncomingImproperDropWarner {
    fn dismiss(self) {
        mem::forget(self);
    }
}

impl Drop for IncomingImproperDropWarner {
    fn drop(&mut self) {
        warn!(
            "quinn_proto::Incoming dropped without passing to Endpoint::accept/refuse/retry/ignore \
               (may cause memory leak and eventual inability to accept new connections)"
        );
    }
}

/// Warns when an [`Accepting`] or [`Accepted`] is dropped before [`Endpoint::finish_accept()`]
struct AcceptDropGuard;

impl AcceptDropGuard {
    fn dismiss(self) {
        mem::forget(self);
    }
}

impl Drop for AcceptDropGuard {
    fn drop(&mut self) {
        warn!(
            "quinn_proto::Accepting or Accepted dropped before reaching Endpoint::finish_accept \
             (leaks connection IDs and buffered datagrams, and may cause eventual inability to \
             accept new connections)"
        );
    }
}

/// Errors in the parameters being used to create a new connection
///
/// These arise before any I/O has been performed.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ConnectError {
    /// The endpoint can no longer create new connections
    ///
    /// Indicates that a necessary component of the endpoint has been dropped or otherwise disabled.
    #[error("endpoint stopping")]
    EndpointStopping,
    /// The connection could not be created because not enough of the CID space is available
    ///
    /// Try using longer connection IDs
    #[error("CIDs exhausted")]
    CidsExhausted,
    /// The given server name was malformed
    #[error("invalid server name: {0}")]
    InvalidServerName(String),
    /// The remote [`SocketAddr`] supplied was malformed
    ///
    /// Examples include attempting to connect to port 0, or using an inappropriate address family.
    #[error("invalid remote address: {0}")]
    InvalidRemoteAddress(SocketAddr),
    /// No default client configuration was set up
    ///
    /// Use `Endpoint::connect_with` to specify a client configuration.
    #[error("no default client config")]
    NoDefaultClientConfig,
    /// The local endpoint does not support the QUIC version specified in the client configuration
    #[error("unsupported QUIC version")]
    UnsupportedVersion,
}

/// Error type for attempting to accept an [`Incoming`]
#[derive(Debug)]
pub struct AcceptError {
    /// Underlying error describing reason for failure
    pub cause: ConnectionError,
    /// Optional response to transmit back
    pub response: Option<Transmit>,
}

/// An incoming connection whose acceptance has begun, see [`Endpoint::start_accept()`]
///
/// Call [`accept()`](Self::accept) to construct the connection, and pass the result to
/// [`Endpoint::finish_accept()`]. Dropping this instead leaks the endpoint state reserved for the
/// connection, which is reported with a warning.
#[must_use = "must be completed with `Accepting::accept` and `Endpoint::finish_accept`"]
pub struct Accepting {
    incoming_idx: usize,
    // The first packet, processed once the connection is constructed
    packet_number: u64,
    packet: InitialPacket,
    rest: Option<BytesMut>,
    ecn: Option<EcnCodepoint>,
    // Initial keys, retained to send a close if the handshake fails
    crypto: Keys,
    // Inputs to connection construction
    server_crypto: Arc<dyn crypto::ServerConfig>,
    params: TransportParameters,
    args: ConnectionArgs,
    guard: AcceptDropGuard,
}

impl Accepting {
    /// Construct the connection and process its first packet
    ///
    /// This is the computationally expensive part of accepting a connection and requires no
    /// access to the [`Endpoint`]. The result must be passed to [`Endpoint::finish_accept()`]
    /// whether or not the first packet was processed successfully.
    pub fn accept(self) -> Accepted {
        let Self {
            incoming_idx,
            packet_number,
            packet,
            rest,
            ecn,
            crypto,
            server_crypto,
            params,
            args,
            guard,
        } = self;
        // Copy out what `finish_accept` needs before `args` is consumed
        let &ConnectionArgs {
            init_cid,
            loc_cid,
            rem_cid: src_cid,
            remote,
            local_ip,
            now,
            version,
            ..
        } = &args;
        let pref_addr_cid = args.side_args.pref_addr_cid();

        let tls = server_crypto.start_session(version, &params);
        let mut conn = Connection::new(tls, args);
        let result = conn
            .handle_first_packet(now, remote, ecn, packet_number, packet, rest)
            .map(|()| conn);

        Accepted {
            incoming_idx,
            init_cid,
            loc_cid,
            pref_addr_cid,
            addresses: FourTuple { remote, local_ip },
            version,
            src_cid,
            crypto,
            result,
            guard,
        }
    }
}

impl fmt::Debug for Accepting {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Accepting")
            .field("incoming_idx", &self.incoming_idx)
            .field("init_cid", &self.args.init_cid)
            .field("remote", &self.args.remote)
            .finish_non_exhaustive()
    }
}

/// The outcome of [`Accepting::accept()`], to be passed to [`Endpoint::finish_accept()`]
///
/// Dropping this leaks the endpoint state reserved for the connection, which is reported with a
/// warning.
#[must_use = "must be passed to `Endpoint::finish_accept`"]
pub struct Accepted {
    // Endpoint state reserved by `start_accept`, re-pointed at the connection or released by
    // `finish_accept`
    incoming_idx: usize,
    init_cid: ConnectionId,
    loc_cid: ConnectionId,
    pref_addr_cid: Option<ConnectionId>,
    addresses: FourTuple,
    // For the close response if the handshake failed
    version: u32,
    src_cid: ConnectionId,
    crypto: Keys,
    result: Result<Connection, ConnectionError>,
    guard: AcceptDropGuard,
}

impl fmt::Debug for Accepted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Accepted")
            .field("incoming_idx", &self.incoming_idx)
            .field("init_cid", &self.init_cid)
            .field("remote", &self.addresses.remote)
            .field("result", &self.result)
            .finish_non_exhaustive()
    }
}

/// Error for attempting to retry an [`Incoming`] which already bears a token from a previous retry
#[derive(Debug, Error)]
#[error("retry() with validated Incoming")]
pub struct RetryError(Box<Incoming>);

impl RetryError {
    /// Get the [`Incoming`]
    pub fn into_incoming(self) -> Incoming {
        *self.0
    }
}

/// Reset Tokens which are associated with peer socket addresses
///
/// The standard `HashMap` is used since both `SocketAddr` and `ResetToken` are
/// peer generated and might be usable for hash collision attacks.
#[derive(Default, Debug)]
struct ResetTokenTable(HashMap<SocketAddr, HashMap<ResetToken, ConnectionHandle>>);

impl ResetTokenTable {
    fn insert(&mut self, remote: SocketAddr, token: ResetToken, ch: ConnectionHandle) -> bool {
        self.0
            .entry(remote)
            .or_default()
            .insert(token, ch)
            .is_some()
    }

    fn remove(&mut self, remote: SocketAddr, token: ResetToken) {
        use std::collections::hash_map::Entry;
        match self.0.entry(remote) {
            Entry::Vacant(_) => {}
            Entry::Occupied(mut e) => {
                e.get_mut().remove(&token);
                if e.get().is_empty() {
                    e.remove_entry();
                }
            }
        }
    }

    fn get(&self, remote: SocketAddr, token: &[u8]) -> Option<&ConnectionHandle> {
        let token = ResetToken::from(<[u8; RESET_TOKEN_SIZE]>::try_from(token).ok()?);
        self.0.get(&remote)?.get(&token)
    }
}

/// Identifies a connection by the combination of remote and local addresses
///
/// Including the local ensures good behavior when the host has multiple IP addresses on the same
/// subnet and zero-length connection IDs are in use.
#[derive(Hash, Eq, PartialEq, Debug, Copy, Clone)]
struct FourTuple {
    remote: SocketAddr,
    // A single socket can only listen on a single port, so no need to store it explicitly
    local_ip: Option<IpAddr>,
}
