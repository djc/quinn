use std::{any::Any, collections::VecDeque, io, str, sync::Arc};

use bytes::BytesMut;
pub use rustls::Error;
use rustls::crypto::kx::NamedGroup;
use rustls::{
    self, ConnectionOutputs, KeyingMaterialExporter, TlsInputBuffer,
    client::danger::ServerVerifier,
    crypto::{
        CipherSuite, CryptoProvider, Identity,
        cipher::{AeadKey, Iv},
    },
    enums::ProtocolVersion,
    error::AlertDescription,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName},
    quic::{
        ClientHandshake, DirectionalKeys, HeaderProtectionKey, KeyChange, PacketKey, QuicEvent,
        Secrets, ServerHandshake, Side as QuicSide, Space, Suite, Version,
    },
};
#[cfg(feature = "platform-verifier")]
use rustls_platform_verifier::BuilderVerifierExt;

use crate::{
    ConnectError, ConnectionId, Side, TransportError, TransportErrorCode,
    crypto::{
        self, CryptoError, ExportKeyingMaterialError, HeaderKey, KeyPair, Keys, SpaceId,
        UnsupportedVersion,
    },
    transport_parameters::TransportParameters,
};

impl From<Side> for QuicSide {
    fn from(s: Side) -> Self {
        match s {
            Side::Client => Self::Client,
            Side::Server => Self::Server,
        }
    }
}

/// A rustls TLS session
pub struct TlsSession(Session<HandshakeInput>);

struct Session<I> {
    version: Version,
    got_handshake_data: bool,
    next_secrets: Option<Secrets>,
    exporter: Option<KeyingMaterialExporter>,
    inner: QuicConnection,
    input: I,
    pending_events: VecDeque<QuicEvent>,
    suite: Suite,
}

impl<I> Session<I> {
    fn negotiated_handshake_parameters(
        outputs: &ConnectionOutputs,
    ) -> Option<(ProtocolVersion, CipherSuite, NamedGroup)> {
        Some((
            outputs.protocol_version()?,
            outputs.negotiated_cipher_suite()?.suite(),
            outputs.negotiated_key_exchange_group()?.name(),
        ))
    }
}

impl crypto::Session for TlsSession {
    fn initial_keys(&self, dst_cid: ConnectionId, side: Side) -> Keys {
        self.0.initial_keys(dst_cid, side)
    }

    fn handshake_data(&self) -> Option<Box<dyn Any>> {
        self.0.handshake_data()
    }

    /// For the rustls `TlsSession`, the `Any` type is `rustls::crypto::VerifiedIdentity<'static>`.
    fn peer_identity(&self) -> Option<Box<dyn Any>> {
        self.0.peer_identity()
    }

    fn early_crypto(&self) -> Option<(Box<dyn HeaderKey>, Box<dyn crypto::PacketKey>)> {
        self.0.early_crypto()
    }

    fn early_data_accepted(&self) -> Option<bool> {
        self.0.early_data_accepted()
    }

    fn is_handshaking(&self) -> bool {
        self.0.is_handshaking()
    }

    fn read_handshake(&mut self, space: SpaceId, buf: &[u8]) -> Result<bool, TransportError> {
        self.0.read_handshake(space, buf)
    }

    fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
        self.0.transport_parameters()
    }

    fn write_handshake(&mut self, buf: &mut Vec<u8>) -> Option<Keys> {
        self.0.write_handshake(buf)
    }

    fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn crypto::PacketKey>>> {
        self.0.next_1rtt_keys()
    }

    fn is_valid_retry(&self, orig_dst_cid: ConnectionId, header: &[u8], payload: &[u8]) -> bool {
        self.0.is_valid_retry(orig_dst_cid, header, payload)
    }

    fn export_keying_material(
        &self,
        output: &mut [u8],
        label: &[u8],
        context: &[u8],
    ) -> Result<(), ExportKeyingMaterialError> {
        self.0.export_keying_material(output, label, context)
    }
}

impl<I: InputBuffer> crypto::Session for Session<I> {
    fn initial_keys(&self, dst_cid: ConnectionId, side: Side) -> Keys {
        initial_keys(self.version, dst_cid, side, &self.suite)
    }

    fn handshake_data(&self) -> Option<Box<dyn Any>> {
        if !self.got_handshake_data {
            return None;
        }
        let outputs = self.inner.outputs()?;
        let (protocol_version, cipher_suite, key_exchange_group) =
            Self::negotiated_handshake_parameters(outputs)?;
        Some(Box::new(HandshakeData {
            protocol: outputs
                .alpn_protocol()
                .map(|protocol| protocol.as_ref().into()),
            server_name: self.inner.server_name().map(str::to_owned),
            protocol_version,
            cipher_suite,
            key_exchange_group,
        }))
    }

    fn peer_identity(&self) -> Option<Box<dyn Any>> {
        self.inner
            .outputs()?
            .peer_identity()
            .map(|identity| -> Box<dyn Any> { Box::new(identity.clone()) })
    }

    fn early_crypto(&self) -> Option<(Box<dyn HeaderKey>, Box<dyn crypto::PacketKey>)> {
        let keys = self.inner.zero_rtt_keys()?;
        Some((Box::new(keys.header), Box::new(keys.packet)))
    }

    fn early_data_accepted(&self) -> Option<bool> {
        self.inner.is_early_data_accepted()
    }

    fn is_handshaking(&self) -> bool {
        self.inner.is_handshaking()
    }

    fn read_handshake(&mut self, space: SpaceId, buf: &[u8]) -> Result<bool, TransportError> {
        let space = match space {
            SpaceId::Initial => Space::Initial,
            SpaceId::Handshake => Space::Handshake,
            SpaceId::Data => Space::ApplicationData,
        };
        self.input.extend_from_slice(buf);
        loop {
            let before = self.input.len();
            self.inner
                .read_hs(&mut self.input, &mut self.pending_events, space)
                .map_err(|e| {
                    let mut error = match AlertDescription::try_from(&e) {
                        Ok(alert) => TransportError::new(
                            TransportErrorCode::crypto(alert.into()),
                            e.to_string(),
                        ),
                        Err(()) => TransportError::PROTOCOL_VIOLATION(format!("TLS error: {e}")),
                    };
                    error.crypto = Some(Arc::new(e));
                    error
                })?;
            if self.input.is_empty() || self.input.len() == before {
                break;
            }
        }
        if self.exporter.is_none() && !self.inner.is_handshaking() {
            // The completed handshake owns an exporter, which we take exactly once.
            self.exporter = Some(
                self.inner
                    .exporter()
                    .expect("completed handshake has an unused exporter"),
            );
        }
        if !self.got_handshake_data {
            // Hack around the lack of an explicit signal from rustls to reflect ClientHello being
            // ready on incoming connections, or ALPN negotiation completing on outgoing
            // connections.
            if self.inner.outputs().is_some_and(|outputs| {
                (outputs.alpn_protocol().is_some()
                    || self.inner.server_name().is_some()
                    || !self.is_handshaking())
                    && Self::negotiated_handshake_parameters(outputs).is_some()
            }) {
                self.got_handshake_data = true;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
        Ok(match self.inner.quic_transport_parameters() {
            None => None,
            Some(buf) => Some(TransportParameters::read(
                self.inner.side(),
                &mut io::Cursor::new(buf),
            )?),
        })
    }

    fn write_handshake(&mut self, buf: &mut Vec<u8>) -> Option<Keys> {
        let keys = loop {
            match self.pending_events.pop_front()? {
                QuicEvent::Message(message) => buf.extend_from_slice(&message),
                QuicEvent::KeyChange(key_change) => {
                    break match key_change {
                        KeyChange::Handshake { keys } => keys,
                        KeyChange::OneRtt { keys, next } => {
                            self.next_secrets = Some(next);
                            keys
                        }
                    };
                }
                event => unreachable!("unsupported rustls QUIC event: {event:?}"),
            }
        };

        Some(Keys {
            header: KeyPair {
                local: Box::new(keys.local.header),
                remote: Box::new(keys.remote.header),
            },
            packet: KeyPair {
                local: Box::new(keys.local.packet),
                remote: Box::new(keys.remote.packet),
            },
        })
    }

    fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn crypto::PacketKey>>> {
        let secrets = self.next_secrets.as_mut()?;
        let keys = secrets.next_packet_keys();
        Some(KeyPair {
            local: Box::new(keys.local),
            remote: Box::new(keys.remote),
        })
    }

    fn is_valid_retry(&self, orig_dst_cid: ConnectionId, header: &[u8], payload: &[u8]) -> bool {
        let Some(tag_start) = payload.len().checked_sub(16) else {
            return false;
        };

        let mut pseudo_packet =
            Vec::with_capacity(header.len() + payload.len() + orig_dst_cid.len() + 1);
        pseudo_packet.push(orig_dst_cid.len() as u8);
        pseudo_packet.extend_from_slice(&orig_dst_cid);
        pseudo_packet.extend_from_slice(header);
        let tag_start = tag_start + pseudo_packet.len();
        pseudo_packet.extend_from_slice(payload);

        let (aad, tag) = pseudo_packet.split_at_mut(tag_start);
        retry_key_for_version(self.version, &self.suite)
            .decrypt_in_place(0, aad, tag, None)
            .is_ok()
    }

    fn export_keying_material(
        &self,
        output: &mut [u8],
        label: &[u8],
        context: &[u8],
    ) -> Result<(), ExportKeyingMaterialError> {
        self.exporter
            .as_ref()
            .ok_or(ExportKeyingMaterialError)?
            .derive(label, Some(context), output)
            .map_err(|_| ExportKeyingMaterialError)?;
        Ok(())
    }
}

/// Authentication data for (rustls) TLS session
#[non_exhaustive]
pub struct HandshakeData {
    /// The negotiated application protocol, if ALPN is in use
    ///
    /// Guaranteed to be set if a nonempty list of protocols was specified for this connection.
    pub protocol: Option<Vec<u8>>,
    /// The server name specified by the client, if any
    ///
    /// Always `None` for outgoing connections
    pub server_name: Option<String>,
    /// The protocol version negotiated with the peer
    pub protocol_version: ProtocolVersion,
    /// The cipher suite negotiated with the peer
    pub cipher_suite: CipherSuite,
    /// The key exchange group negotiated with the peer
    pub key_exchange_group: NamedGroup,
}

/// A QUIC-compatible TLS client configuration
///
/// Quinn implicitly constructs a `QuicClientConfig` with reasonable defaults within
/// [`ClientConfig::with_root_certificates()`][root_certs] and
/// [`ClientConfig::try_with_platform_verifier()`][platform].
/// Alternatively, `QuicClientConfig`'s [`TryFrom`] implementation can be used to wrap around a
/// custom [`rustls::ClientConfig`], in which case care should be taken around certain points:
///
/// - If `enable_early_data` is not set to true, then sending 0-RTT data will not be possible on
///   outgoing connections.
/// - The [`rustls::ClientConfig`] must have TLS 1.3 support enabled for conversion to succeed.
///
/// The object in the `resumption` field of the inner [`rustls::ClientConfig`] determines whether
/// calling `into_0rtt` on outgoing connections returns `Ok` or `Err`. It typically allows
/// `into_0rtt` to proceed if it recognizes the server name, and defaults to an in-memory cache of
/// 256 server names.
///
/// [root_certs]: crate::config::ClientConfig::with_root_certificates()
/// [platform]: crate::config::ClientConfig::try_with_platform_verifier()
pub struct QuicClientConfig {
    pub(crate) inner: Arc<rustls::ClientConfig>,
    initial: Suite,
}

impl QuicClientConfig {
    #[cfg(feature = "platform-verifier")]
    pub(crate) fn with_platform_verifier() -> Result<Self, Error> {
        let mut inner = rustls::ClientConfig::builder(configured_provider())
            .with_platform_verifier()?
            .with_no_client_auth()
            .expect("default providers are valid for QUIC");

        inner.enable_early_data = true;
        Ok(Self {
            // We're confident that the default providers contain TLS13_AES_128_GCM_SHA256
            initial: initial_suite_from_provider(inner.provider())
                .expect("no initial cipher suite found"),
            inner: Arc::new(inner),
        })
    }

    /// Initialize a sane QUIC-compatible TLS client configuration
    ///
    /// QUIC requires that TLS 1.3 be enabled. Advanced users can use any [`rustls::ClientConfig`] that
    /// satisfies this requirement.
    pub(crate) fn new(verifier: Arc<dyn ServerVerifier>) -> Self {
        let inner = Self::inner(verifier);
        Self {
            // We're confident that the default providers contain TLS13_AES_128_GCM_SHA256
            initial: initial_suite_from_provider(inner.provider())
                .expect("no initial cipher suite found"),
            inner: Arc::new(inner),
        }
    }

    /// Initialize a QUIC-compatible TLS client configuration with a separate initial cipher suite
    ///
    /// This is useful if you want to avoid the initial cipher suite for traffic encryption.
    pub fn with_initial(
        inner: Arc<rustls::ClientConfig>,
        initial: Suite,
    ) -> Result<Self, NoInitialCipherSuite> {
        match initial.inner.common.suite {
            CipherSuite::TLS13_AES_128_GCM_SHA256 => Ok(Self { inner, initial }),
            _ => Err(NoInitialCipherSuite { specific: true }),
        }
    }

    pub(crate) fn inner(verifier: Arc<dyn ServerVerifier>) -> rustls::ClientConfig {
        Self::inner_with_provider(verifier, configured_provider())
    }

    pub(crate) fn inner_with_provider(
        verifier: Arc<dyn ServerVerifier>,
        provider: Arc<CryptoProvider>,
    ) -> rustls::ClientConfig {
        let mut config = rustls::ClientConfig::builder(provider)
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth()
            .expect("default providers are valid for QUIC");

        config.enable_early_data = true;
        config
    }
}

impl crypto::ClientConfig for QuicClientConfig {
    fn start_session(
        self: Arc<Self>,
        version: u32,
        server_name: &str,
        params: &TransportParameters,
    ) -> Result<Box<dyn crypto::Session>, ConnectError> {
        let version = interpret_version(version)?;
        let server_name = ServerName::try_from(server_name)
            .map_err(|_| ConnectError::InvalidServerName(server_name.into()))?
            .to_owned();
        let mut pending_events = Vec::new();
        let session = self
            .inner
            .connect(server_name)
            .start_quic_handshake(version, to_vec(params), &mut pending_events)
            .unwrap();
        Ok(Box::new(TlsSession(Session {
            version,
            got_handshake_data: false,
            next_secrets: None,
            exporter: None,
            inner: QuicConnection::Client(Some(ClientHandshake::NeedsInput(session))),
            input: HandshakeInput::default(),
            pending_events: pending_events.into(),
            suite: self.initial,
        })))
    }
}

impl TryFrom<rustls::ClientConfig> for QuicClientConfig {
    type Error = NoInitialCipherSuite;

    fn try_from(inner: rustls::ClientConfig) -> Result<Self, Self::Error> {
        Arc::new(inner).try_into()
    }
}

impl TryFrom<Arc<rustls::ClientConfig>> for QuicClientConfig {
    type Error = NoInitialCipherSuite;

    fn try_from(inner: Arc<rustls::ClientConfig>) -> Result<Self, Self::Error> {
        Ok(Self {
            initial: initial_suite_from_provider(inner.provider())
                .ok_or(NoInitialCipherSuite { specific: false })?,
            inner,
        })
    }
}

/// The initial cipher suite (AES-128-GCM-SHA256) is not available
///
/// When the cipher suite is supplied `with_initial()`, it must be
/// [`CipherSuite::TLS13_AES_128_GCM_SHA256`]. When the cipher suite is derived from a config's
/// [`CryptoProvider`], that provider must reference a cipher suite with the same ID.
#[derive(Clone, Debug)]
pub struct NoInitialCipherSuite {
    /// Whether the initial cipher suite was supplied by the caller
    specific: bool,
}

impl std::fmt::Display for NoInitialCipherSuite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.specific {
            true => "invalid cipher suite specified",
            false => "no initial cipher suite found",
        })
    }
}

impl std::error::Error for NoInitialCipherSuite {}

/// A QUIC-compatible TLS server configuration
///
/// Quinn implicitly constructs a `QuicServerConfig` with reasonable defaults within
/// [`ServerConfig::with_single_cert()`][single]. Alternatively, `QuicServerConfig`'s [`TryFrom`]
/// implementation or `with_initial` method can be used to wrap around a custom
/// [`rustls::ServerConfig`], in which case care should be taken around certain points:
///
/// - If `max_early_data_size` is not set to `u32::MAX`, the server will not be able to accept
///   incoming 0-RTT data. QUIC prohibits `max_early_data_size` values other than 0 or `u32::MAX`.
/// - The `rustls::ServerConfig` must have TLS 1.3 support enabled for conversion to succeed.
///
/// [single]: crate::config::ServerConfig::with_single_cert()
pub struct QuicServerConfig {
    inner: Arc<rustls::ServerConfig>,
    initial: Suite,
}

impl QuicServerConfig {
    pub(crate) fn new(
        cert_chain: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> Result<Self, Error> {
        let inner = Self::inner(cert_chain, key)?;
        Ok(Self {
            // We're confident that the default providers contain TLS13_AES_128_GCM_SHA256
            initial: initial_suite_from_provider(inner.provider())
                .expect("no initial cipher suite found"),
            inner: Arc::new(inner),
        })
    }

    /// Initialize a QUIC-compatible TLS server configuration with a separate initial cipher suite
    ///
    /// The current rustls server configuration check also requires the Initial cipher suite
    /// to be present in the TLS provider. See [rustls#3480](https://github.com/rustls/rustls/pull/3480).
    pub fn with_initial(
        inner: Arc<rustls::ServerConfig>,
        initial: Suite,
    ) -> Result<Self, NoInitialCipherSuite> {
        match initial.inner.common.suite {
            CipherSuite::TLS13_AES_128_GCM_SHA256 => Ok(Self { inner, initial }),
            _ => Err(NoInitialCipherSuite { specific: true }),
        }
    }

    /// Use `factory` to create an empty input buffer for each new server TLS session.
    ///
    /// Pass the returned config to [`ServerConfig::with_crypto`][crate::ServerConfig::with_crypto].
    /// Other server configs continue to use Quinn's built-in buffer.
    pub fn with_tls_input_buffer<B: QuicInputBuffer>(
        self,
        factory: impl Fn() -> B + Send + Sync + 'static,
    ) -> impl crypto::ServerConfig {
        CustomServerConfig {
            config: self,
            factory,
        }
    }

    /// Initialize a sane QUIC-compatible TLS server configuration
    ///
    /// QUIC requires that TLS 1.3 be enabled, and that the maximum early data size is either 0 or
    /// `u32::MAX`. Advanced users can use any [`rustls::ServerConfig`] that satisfies these
    /// requirements.
    pub(crate) fn inner(
        cert_chain: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
    ) -> Result<rustls::ServerConfig, Error> {
        Self::inner_with_provider(cert_chain, key, configured_provider())
    }

    pub(crate) fn inner_with_provider(
        cert_chain: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
        provider: Arc<CryptoProvider>,
    ) -> Result<rustls::ServerConfig, Error> {
        let mut inner = rustls::ServerConfig::builder(provider)
            .with_no_client_auth()
            .with_single_cert(Arc::new(Identity::from_cert_chain(cert_chain)?), key)?;

        inner.max_early_data_size = u32::MAX;
        Ok(inner)
    }

    fn start_session_with_input<I>(
        &self,
        version: u32,
        params: &TransportParameters,
        input: I,
    ) -> Session<I> {
        // Safe: `start_session()` is never called if `initial_keys()` rejected `version`
        let version = interpret_version(version).unwrap();
        Session {
            version,
            got_handshake_data: false,
            next_secrets: None,
            exporter: None,
            inner: QuicConnection::Server {
                state: Some(ServerHandshake::NeedsInput(ServerHandshake::start(version))),
                config: self.inner.clone(),
                params: to_vec(params),
            },
            input,
            pending_events: VecDeque::new(),
            suite: self.initial,
        }
    }
}

impl TryFrom<rustls::ServerConfig> for QuicServerConfig {
    type Error = NoInitialCipherSuite;

    fn try_from(inner: rustls::ServerConfig) -> Result<Self, Self::Error> {
        Arc::new(inner).try_into()
    }
}

impl TryFrom<Arc<rustls::ServerConfig>> for QuicServerConfig {
    type Error = NoInitialCipherSuite;

    fn try_from(inner: Arc<rustls::ServerConfig>) -> Result<Self, Self::Error> {
        Ok(Self {
            initial: initial_suite_from_provider(inner.provider())
                .ok_or(NoInitialCipherSuite { specific: false })?,
            inner,
        })
    }
}

impl crypto::ServerConfig for QuicServerConfig {
    fn start_session(
        self: Arc<Self>,
        version: u32,
        params: &TransportParameters,
    ) -> Box<dyn crypto::Session> {
        Box::new(TlsSession(self.start_session_with_input(
            version,
            params,
            HandshakeInput::default(),
        )))
    }

    fn initial_keys(
        &self,
        version: u32,
        dst_cid: ConnectionId,
    ) -> Result<Keys, UnsupportedVersion> {
        let version = interpret_version(version)?;
        Ok(initial_keys(version, dst_cid, Side::Server, &self.initial))
    }

    fn retry_tag(&self, version: u32, orig_dst_cid: ConnectionId, packet: &[u8]) -> [u8; 16] {
        // Safe: `start_session()` is never called if `initial_keys()` rejected `version`
        let version = interpret_version(version).unwrap();
        let mut pseudo_packet = Vec::with_capacity(packet.len() + orig_dst_cid.len() + 1);
        pseudo_packet.push(orig_dst_cid.len() as u8);
        pseudo_packet.extend_from_slice(&orig_dst_cid);
        pseudo_packet.extend_from_slice(packet);

        let tag = retry_key_for_version(version, &self.initial)
            .encrypt_in_place(0, &pseudo_packet, &mut [], None)
            .unwrap();
        let mut result = [0; 16];
        result.copy_from_slice(tag.as_ref());
        result
    }
}

/// A rustls input buffer that accepts ordered QUIC CRYPTO data.
pub trait QuicInputBuffer: TlsInputBuffer + Send + Sync + 'static {
    /// Append all of `bytes` after any unread data, preserving that data in order.
    fn extend_from_slice(&mut self, bytes: &[u8]);
}

struct CustomServerConfig<F> {
    config: QuicServerConfig,
    factory: F,
}

impl<B: QuicInputBuffer, F: Fn() -> B + Send + Sync> crypto::ServerConfig
    for CustomServerConfig<F>
{
    fn start_session(
        self: Arc<Self>,
        version: u32,
        params: &TransportParameters,
    ) -> Box<dyn crypto::Session> {
        Box::new(
            self.config
                .start_session_with_input(version, params, (self.factory)()),
        )
    }

    fn initial_keys(
        &self,
        version: u32,
        dst_cid: ConnectionId,
    ) -> Result<Keys, UnsupportedVersion> {
        self.config.initial_keys(version, dst_cid)
    }

    fn retry_tag(&self, version: u32, orig_dst_cid: ConnectionId, packet: &[u8]) -> [u8; 16] {
        self.config.retry_tag(version, orig_dst_cid, packet)
    }
}

enum QuicConnection {
    Client(Option<ClientHandshake>),
    Server {
        state: Option<ServerHandshake>,
        config: Arc<rustls::ServerConfig>,
        params: Vec<u8>,
    },
}

impl QuicConnection {
    fn read_hs(
        &mut self,
        input: &mut dyn TlsInputBuffer,
        pending_events: &mut VecDeque<QuicEvent>,
        space: Space,
    ) -> Result<(), Error> {
        let mut output = Vec::new();
        match self {
            Self::Client(state) => {
                let current = state.take().expect("QUIC client handshake state is set");
                let mut next = match current {
                    ClientHandshake::NeedsInput(session) => {
                        session.process(input, &mut output, space)?
                    }
                    ClientHandshake::Complete(mut session) => {
                        session.read_hs(input, space)?;
                        output.extend(session.events());
                        ClientHandshake::Complete(session)
                    }
                    _ => unreachable!("transient QUIC client handshake state was retained"),
                };
                let mut process_after_transition = false;
                next = loop {
                    next = match next {
                        ClientHandshake::VerifyServerIdentity(verify) => {
                            process_after_transition = true;
                            verify.with_config(&mut output)?
                        }
                        ClientHandshake::NeedsInput(session) if process_after_transition => {
                            process_after_transition = false;
                            session.process(input, &mut output, space)?
                        }
                        next => break next,
                    };
                };
                *state = Some(next);
            }
            Self::Server {
                state,
                config,
                params,
            } => {
                let current = state.take().expect("QUIC server handshake state is set");
                let mut next = match current {
                    ServerHandshake::NeedsInput(session) => {
                        session.process(input, &mut output, space)?
                    }
                    ServerHandshake::Complete(mut session) => {
                        session.read_hs(input, space)?;
                        output.extend(session.events());
                        ServerHandshake::Complete(session)
                    }
                    _ => unreachable!("transient QUIC server handshake state was retained"),
                };
                let mut process_after_transition = false;
                next = loop {
                    next = match next {
                        ServerHandshake::Accepted(accepted) => {
                            process_after_transition = true;
                            accepted.choose_config(config.clone(), params.clone(), &mut output)?
                        }
                        ServerHandshake::VerifyClientIdentity(verify) => {
                            process_after_transition = true;
                            verify.with_config(&mut output)?
                        }
                        ServerHandshake::NeedsInput(session) if process_after_transition => {
                            process_after_transition = false;
                            session.process(input, &mut output, space)?
                        }
                        next => break next,
                    };
                };
                *state = Some(next);
            }
        }
        pending_events.extend(output);
        Ok(())
    }

    fn exporter(&mut self) -> Result<KeyingMaterialExporter, Error> {
        match self {
            Self::Client(Some(ClientHandshake::Complete(session))) => session.exporter(),
            Self::Server {
                state: Some(ServerHandshake::Complete(session)),
                ..
            } => session.exporter(),
            _ => Err(Error::HandshakeNotComplete),
        }
    }

    fn side(&self) -> Side {
        match self {
            Self::Client(_) => Side::Client,
            Self::Server { .. } => Side::Server,
        }
    }

    fn outputs(&self) -> Option<&ConnectionOutputs> {
        Some(match self {
            Self::Client(Some(ClientHandshake::NeedsInput(session))) => session,
            Self::Client(Some(ClientHandshake::Complete(session))) => session,
            Self::Server {
                state: Some(ServerHandshake::NeedsInput(session)),
                ..
            } => session,
            Self::Server {
                state: Some(ServerHandshake::Complete(session)),
                ..
            } => session,
            _ => return None,
        })
    }

    fn zero_rtt_keys(&self) -> Option<DirectionalKeys> {
        match self {
            Self::Client(Some(ClientHandshake::NeedsInput(session))) => session.zero_rtt_keys(),
            Self::Client(Some(ClientHandshake::Complete(session))) => session.zero_rtt_keys(),
            Self::Server {
                state: Some(ServerHandshake::NeedsInput(session)),
                ..
            } => session.zero_rtt_keys(),
            Self::Server {
                state: Some(ServerHandshake::Complete(session)),
                ..
            } => session.zero_rtt_keys(),
            _ => None,
        }
    }

    fn is_early_data_accepted(&self) -> Option<bool> {
        match self {
            Self::Client(Some(ClientHandshake::NeedsInput(session))) => {
                Some(session.side().is_early_data_accepted())
            }
            Self::Client(Some(ClientHandshake::Complete(session))) => {
                Some(session.side().is_early_data_accepted())
            }
            _ => None,
        }
    }

    fn is_handshaking(&self) -> bool {
        !matches!(
            self,
            Self::Client(Some(ClientHandshake::Complete(_)))
                | Self::Server {
                    state: Some(ServerHandshake::Complete(_)),
                    ..
                }
        )
    }

    fn quic_transport_parameters(&self) -> Option<&[u8]> {
        match self {
            Self::Client(Some(ClientHandshake::NeedsInput(session))) => {
                session.quic_transport_parameters()
            }
            Self::Client(Some(ClientHandshake::Complete(session))) => {
                session.quic_transport_parameters()
            }
            Self::Server {
                state: Some(ServerHandshake::NeedsInput(session)),
                ..
            } => session.quic_transport_parameters(),
            Self::Server {
                state: Some(ServerHandshake::Complete(session)),
                ..
            } => session.quic_transport_parameters(),
            _ => None,
        }
    }

    fn server_name(&self) -> Option<&str> {
        match self {
            Self::Client(_) => None,
            Self::Server {
                state: Some(ServerHandshake::NeedsInput(session)),
                ..
            } => session.side().server_name().map(AsRef::as_ref),
            Self::Server {
                state: Some(ServerHandshake::Complete(session)),
                ..
            } => session.side().server_name().map(AsRef::as_ref),
            Self::Server { .. } => None,
        }
    }
}

impl HeaderKey for Box<dyn HeaderProtectionKey> {
    fn decrypt(&self, pn_offset: usize, packet: &mut [u8]) {
        let (header, sample) = packet.split_at_mut(pn_offset + 4);
        let (first, rest) = header.split_at_mut(1);
        let pn_end = Ord::min(pn_offset + 3, rest.len());
        self.decrypt_in_place(
            &sample[..self.sample_size()],
            &mut first[0],
            &mut rest[pn_offset - 1..pn_end],
        )
        .unwrap();
    }

    fn encrypt(&self, pn_offset: usize, packet: &mut [u8]) {
        let (header, sample) = packet.split_at_mut(pn_offset + 4);
        let (first, rest) = header.split_at_mut(1);
        let pn_end = Ord::min(pn_offset + 3, rest.len());
        self.encrypt_in_place(
            &sample[..self.sample_size()],
            &mut first[0],
            &mut rest[pn_offset - 1..pn_end],
        )
        .unwrap();
    }

    fn sample_size(&self) -> usize {
        self.sample_len()
    }
}

trait InputBuffer: TlsInputBuffer + Send + Sync + 'static {
    fn extend_from_slice(&mut self, bytes: &[u8]);

    fn len(&mut self) -> usize;

    fn is_empty(&mut self) -> bool {
        self.len() == 0
    }
}

impl<B: QuicInputBuffer> InputBuffer for B {
    fn extend_from_slice(&mut self, bytes: &[u8]) {
        QuicInputBuffer::extend_from_slice(self, bytes);
    }

    fn len(&mut self) -> usize {
        self.slice_mut().len()
    }
}

#[derive(Default)]
struct HandshakeInput {
    bytes: Vec<u8>,
    offset: usize,
}

impl InputBuffer for HandshakeInput {
    fn extend_from_slice(&mut self, bytes: &[u8]) {
        if self.offset != 0 {
            self.bytes.drain(..self.offset);
            self.offset = 0;
        }
        self.bytes.extend_from_slice(bytes);
    }

    fn len(&mut self) -> usize {
        self.bytes.len() - self.offset
    }
}

impl TlsInputBuffer for HandshakeInput {
    fn slice_mut(&mut self) -> &mut [u8] {
        &mut self.bytes[self.offset..]
    }

    fn discard(&mut self, num_bytes: usize) {
        assert!(num_bytes <= self.len());
        self.offset += num_bytes;
        if self.offset == self.bytes.len() {
            self.bytes.clear();
            self.offset = 0;
        }
    }

    fn received_close_notify(&mut self) {}

    fn has_seen_eof(&self) -> bool {
        false
    }
}

fn retry_key_for_version(version: Version, initial_suite: &Suite) -> Box<dyn PacketKey> {
    let (nonce, key) = match version {
        Version::V1 => (RETRY_INTEGRITY_NONCE_V1, RETRY_INTEGRITY_KEY_V1),
        _ => unreachable!(),
    };

    initial_suite
        .quic
        .packet_key(AeadKey::from(key), Iv::from(nonce))
}

pub(crate) fn initial_suite_from_provider(provider: &Arc<CryptoProvider>) -> Option<Suite> {
    provider
        .tls13_cipher_suites
        .iter()
        .find_map(|&suite| match suite.common.suite {
            CipherSuite::TLS13_AES_128_GCM_SHA256 => Suite::try_from(suite).ok(),
            _ => None,
        })
}

pub(crate) fn configured_provider() -> Arc<CryptoProvider> {
    #[cfg(all(feature = "rustls-aws-lc-rs", not(feature = "rustls-ring")))]
    let provider = rustls_aws_lc_rs::DEFAULT_PROVIDER;
    #[cfg(feature = "rustls-ring")]
    let provider = rustls_ring::DEFAULT_PROVIDER;
    Arc::new(provider)
}

fn to_vec(params: &TransportParameters) -> Vec<u8> {
    let mut bytes = Vec::new();
    params.write(&mut bytes);
    bytes
}

pub(crate) fn initial_keys(
    version: Version,
    dst_cid: ConnectionId,
    side: Side,
    suite: &Suite,
) -> Keys {
    let keys = suite.keys(&dst_cid, side.into(), version);
    Keys {
        header: KeyPair {
            local: Box::new(keys.local.header),
            remote: Box::new(keys.remote.header),
        },
        packet: KeyPair {
            local: Box::new(keys.local.packet),
            remote: Box::new(keys.remote.packet),
        },
    }
}

impl crypto::PacketKey for Box<dyn PacketKey> {
    fn encrypt(&self, packet: u64, buf: &mut [u8], header_len: usize) {
        let (header, payload_tag) = buf.split_at_mut(header_len);
        let (payload, tag_storage) = payload_tag.split_at_mut(payload_tag.len() - self.tag_len());
        let tag = self
            .encrypt_in_place(packet, &*header, payload, None)
            .unwrap();
        tag_storage.copy_from_slice(tag.as_ref());
    }

    fn decrypt(
        &self,
        packet: u64,
        header: &[u8],
        payload: &mut BytesMut,
    ) -> Result<(), CryptoError> {
        let plain = self
            .decrypt_in_place(packet, header, payload.as_mut(), None)
            .map_err(|_| CryptoError)?;
        let plain_len = plain.len();
        payload.truncate(plain_len);
        Ok(())
    }

    fn tag_len(&self) -> usize {
        (**self).tag_len()
    }

    fn confidentiality_limit(&self) -> u64 {
        (**self).confidentiality_limit()
    }

    fn integrity_limit(&self) -> u64 {
        (**self).integrity_limit()
    }
}

fn interpret_version(version: u32) -> Result<Version, UnsupportedVersion> {
    match version {
        0x0000_0001 | 0xff00_0021..=0xff00_0022 => Ok(Version::V1),
        _ => Err(UnsupportedVersion),
    }
}

const RETRY_INTEGRITY_KEY_V1: [u8; 16] = [
    0xbe, 0x0c, 0x69, 0x0b, 0x9f, 0x66, 0x57, 0x5a, 0x1d, 0x76, 0x6b, 0x54, 0xe3, 0x68, 0xc8, 0x4e,
];
const RETRY_INTEGRITY_NONCE_V1: [u8; 12] = [
    0x46, 0x15, 0x99, 0xd3, 0x5d, 0x63, 0x2b, 0xf2, 0x23, 0x98, 0x25, 0xbb,
];
