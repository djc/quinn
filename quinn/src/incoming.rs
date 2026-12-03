use std::{
    future::{Future, IntoFuture},
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use proto::{ConnectionError, ConnectionId, ServerConfig};
use thiserror::Error;

#[cfg(feature = "rustls-aws-lc-rs")]
use crate::{
    Instant,
    runtime::{AsyncTimer, Runtime},
};

use crate::{
    connection::{Connecting, Connection},
    endpoint::EndpointRef,
};

/// An incoming connection for which the server has not yet begun its part of the handshake
#[derive(Debug)]
pub struct Incoming(Option<State>);

impl Incoming {
    pub(crate) fn new(inner: proto::Incoming, endpoint: EndpointRef) -> Self {
        Self(Some(State { inner, endpoint }))
    }

    /// Attempt to accept this incoming connection (an error may still occur)
    pub fn accept(mut self) -> Result<Connecting, ConnectionError> {
        let state = self.0.take().unwrap();
        state.endpoint.accept(state.inner, None)
    }

    /// Accept this incoming connection using a custom configuration
    ///
    /// See [`accept()`][Incoming::accept] for more details.
    pub fn accept_with(
        mut self,
        server_config: Arc<ServerConfig>,
    ) -> Result<Connecting, ConnectionError> {
        let state = self.0.take().unwrap();
        state.endpoint.accept(state.inner, Some(server_config))
    }

    /// Start reading this connection's rustls ClientHello before choosing a server config.
    ///
    /// Initial and 0-RTT datagrams are buffered while the ClientHello is being read.
    /// The initial configuration bounds this buffering. Dropping the future or the resulting
    /// [`Accepted`] refuses the attempt and releases its buffered state.
    ///
    /// ```no_run
    /// # use std::{collections::HashMap, sync::Arc};
    /// # use quinn::{ConnectionError, Connecting, Incoming, ServerConfig};
    /// # async fn select(incoming: Incoming, configs: &HashMap<String, Arc<ServerConfig>>)
    /// #     -> Result<Connecting, ConnectionError> {
    /// let accepted = incoming.acceptor()?.await?;
    /// let hello = accepted.client_hello();
    /// match hello.server_name().and_then(|name| configs.get(name.as_ref())) {
    ///     Some(config) => accepted.accept_with(config.clone()),
    ///     None => accepted.accept(),
    /// }
    /// # }
    /// ```
    #[cfg(feature = "rustls-aws-lc-rs")]
    pub fn acceptor(mut self) -> Result<Acceptor, ConnectionError> {
        let State { inner, endpoint } = self.0.take().unwrap();
        let Ok(acceptor) = proto::RustlsAcceptor::new(&inner) else {
            endpoint.ignore(inner);
            return Err(ConnectionError::VersionMismatch);
        };
        let (accepting, runtime) = endpoint.start_rustls_accept(inner)?;
        Ok(Acceptor {
            state: Some(AcceptorState {
                accepting,
                acceptor,
                endpoint,
                runtime,
                timer: None,
            }),
        })
    }

    /// Reject this incoming connection attempt
    pub fn refuse(mut self) {
        let state = self.0.take().unwrap();
        state.endpoint.refuse(state.inner);
    }

    /// Respond with a retry packet, requiring the client to retry with address validation
    ///
    /// Errors if `may_retry()` is false.
    pub fn retry(mut self) -> Result<(), RetryError> {
        let state = self.0.take().unwrap();
        state.endpoint.retry(state.inner).map_err(|e| {
            RetryError(Box::new(Self(Some(State {
                inner: e.into_incoming(),
                endpoint: state.endpoint,
            }))))
        })
    }

    /// Ignore this incoming connection attempt, not sending any packet in response
    pub fn ignore(mut self) {
        let state = self.0.take().unwrap();
        state.endpoint.ignore(state.inner);
    }

    /// The local IP address which was used when the peer established the connection
    pub fn local_ip(&self) -> Option<IpAddr> {
        self.0.as_ref().unwrap().inner.local_ip()
    }

    /// The peer's UDP address
    pub fn remote_address(&self) -> SocketAddr {
        self.0.as_ref().unwrap().inner.remote_address()
    }

    /// Whether the socket address that is initiating this connection has been validated
    ///
    /// This means that the sender of the initial packet has proved that they can receive traffic
    /// sent to `self.remote_address()`.
    ///
    /// If `self.remote_address_validated()` is false, `self.may_retry()` is guaranteed to be true.
    /// The inverse is not guaranteed.
    pub fn remote_address_validated(&self) -> bool {
        self.0.as_ref().unwrap().inner.remote_address_validated()
    }

    /// Whether it is legal to respond with a retry packet
    ///
    /// If `self.remote_address_validated()` is false, `self.may_retry()` is guaranteed to be true.
    /// The inverse is not guaranteed.
    pub fn may_retry(&self) -> bool {
        self.0.as_ref().unwrap().inner.may_retry()
    }

    /// The original destination CID when initiating the connection
    pub fn orig_dst_cid(&self) -> ConnectionId {
        self.0.as_ref().unwrap().inner.orig_dst_cid()
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        // Implicit reject, similar to Connection's implicit close
        if let Some(state) = self.0.take() {
            state.endpoint.refuse(state.inner);
        }
    }
}

/// Future that resolves once rustls has read the incoming ClientHello.
///
/// Creating an `Acceptor` reserves one pending incoming-connection slot. Initial and 0-RTT
/// datagrams received while it is pending are buffered. The future observes the server's idle
/// timeout, and dropping it refuses the attempt and releases the reservation.
#[cfg(feature = "rustls-aws-lc-rs")]
pub struct Acceptor {
    state: Option<AcceptorState>,
}

#[cfg(feature = "rustls-aws-lc-rs")]
impl Future for Acceptor {
    type Output = Result<Accepted, ConnectionError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let state = self.state.as_mut().expect("polled after completion");
        let result =
            state
                .endpoint
                .poll_rustls_acceptor(cx, &mut state.accepting, &mut state.acceptor);
        let result = match result {
            Ok(ref accepted) if state.expired(cx, accepted.is_none()) => {
                Err(ConnectionError::TimedOut)
            }
            Ok(None) => return Poll::Pending,
            Ok(Some(accepted)) => Ok(accepted),
            Err(error) => Err(error),
        };
        let state = self.state.take().unwrap();
        Poll::Ready(match result {
            Ok(accepted) => Ok(Accepted {
                state: Some(AcceptedState {
                    accepting: state.accepting,
                    endpoint: state.endpoint,
                    accepted,
                }),
            }),
            Err(error) => {
                state
                    .endpoint
                    .fail_rustls_accepting(state.accepting, error.clone());
                Err(error)
            }
        })
    }
}

#[cfg(feature = "rustls-aws-lc-rs")]
impl Drop for Acceptor {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            state.endpoint.refuse_rustls_accepting(state.accepting);
        }
    }
}

/// An incoming connection whose ClientHello has been read.
///
/// Inspect [`client_hello()`](Self::client_hello), asynchronously choose a [`ServerConfig`], then
/// call [`accept_with()`](Self::accept_with) to continue the same TLS and QUIC handshake. Incoming
/// datagrams remain buffered during selection. Holding this value also keeps one pending incoming
/// slot reserved, so applications should bound slow configuration lookups and drop or refuse the
/// attempt if selection takes too long. Dropping this value refuses the connection and releases
/// all reserved state.
#[cfg(feature = "rustls-aws-lc-rs")]
pub struct Accepted {
    state: Option<AcceptedState>,
}

#[cfg(feature = "rustls-aws-lc-rs")]
impl Accepted {
    /// Get the rustls ClientHello for this connection.
    pub fn client_hello(&self) -> rustls::server::ClientHello<'_> {
        self.state.as_ref().unwrap().accepted.client_hello()
    }

    /// Continue the QUIC handshake using the endpoint's configured server configuration.
    ///
    /// The configuration's cryptographic implementation must support continuing a staged rustls
    /// handshake, as Quinn's rustls-backed configurations do.
    pub fn accept(mut self) -> Result<Connecting, ConnectionError> {
        let state = self.state.take().unwrap();
        state
            .endpoint
            .accept_rustls(state.accepting, state.accepted, None)
    }

    /// Continue the QUIC handshake using a custom server configuration.
    ///
    /// This selects the complete Quinn configuration, including both TLS and transport policy.
    /// Its cryptographic implementation must support continuing a staged rustls handshake, as
    /// Quinn's rustls-backed configurations do.
    pub fn accept_with(
        mut self,
        server_config: Arc<ServerConfig>,
    ) -> Result<Connecting, ConnectionError> {
        let state = self.state.take().unwrap();
        state
            .endpoint
            .accept_rustls(state.accepting, state.accepted, Some(server_config))
    }

    /// Reject this incoming connection attempt.
    pub fn refuse(mut self) {
        let state = self.state.take().unwrap();
        state.endpoint.refuse_rustls_accepting(state.accepting);
    }
}

#[cfg(feature = "rustls-aws-lc-rs")]
impl Drop for Accepted {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            state.endpoint.refuse_rustls_accepting(state.accepting);
        }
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

/// Basic adapter to let [`Incoming`] be `await`-ed like a [`Connecting`]
#[derive(Debug)]
pub struct IncomingFuture(Result<Connecting, ConnectionError>);

impl Future for IncomingFuture {
    type Output = Result<Connection, ConnectionError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match &mut self.0 {
            Ok(connecting) => Pin::new(connecting).poll(cx),
            Err(e) => Poll::Ready(Err(e.clone())),
        }
    }
}

impl IntoFuture for Incoming {
    type Output = Result<Connection, ConnectionError>;
    type IntoFuture = IncomingFuture;

    fn into_future(self) -> Self::IntoFuture {
        IncomingFuture(self.accept())
    }
}

#[derive(Debug)]
struct State {
    inner: proto::Incoming,
    endpoint: EndpointRef,
}

#[cfg(feature = "rustls-aws-lc-rs")]
struct AcceptorState {
    accepting: proto::Accepting,
    endpoint: EndpointRef,
    acceptor: proto::RustlsAcceptor,
    runtime: Arc<dyn Runtime>,
    timer: Option<(Instant, Pin<Box<dyn AsyncTimer>>)>,
}

#[cfg(feature = "rustls-aws-lc-rs")]
impl AcceptorState {
    fn expired(&mut self, cx: &mut Context<'_>, waiting_for_input: bool) -> bool {
        let Some(deadline) = self.accepting.idle_timeout_deadline() else {
            return false;
        };
        if self.runtime.now() >= deadline {
            return true;
        }
        if !waiting_for_input {
            return false;
        }
        let (previous, timer) = self
            .timer
            .get_or_insert_with(|| (deadline, self.runtime.new_timer(deadline)));
        if *previous != deadline {
            timer.as_mut().reset(deadline);
            *previous = deadline;
        }
        timer.as_mut().poll(cx).is_ready()
    }
}

#[cfg(feature = "rustls-aws-lc-rs")]
struct AcceptedState {
    accepting: proto::Accepting,
    endpoint: EndpointRef,
    accepted: proto::RustlsAccepted,
}
