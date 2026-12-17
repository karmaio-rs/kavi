//! A plain HTTP/1 connection driver for an assembled application.

use std::{future::Future, rc::Rc};

use karmaio::{
    io::IntoOwnedSplit,
    net::tcp::{TcpListener, TcpStream},
};

use super::{Connection, ConnectionError, ConnectionOutcome, Serve};
use crate::{Application, http::ConnectionInfo};

/// Configures plain HTTP/1 connection drivers for an assembled application.
///
/// Deploy behind a reverse proxy that owns public connections, TLS termination,
/// and client-facing protocol negotiation.
///
/// The caller can supply accepted I/O and drive individual connections, or use
/// [`Self::serve`] to supervise an already-bound listener. No socket is bound and
/// no runtime is created. Requests with unread bodies are abandoned
/// safely using Vakya's close policy; this server never performs an unbounded
/// drain to preserve keep-alive. Protocol errors and late body/write errors are
/// connection results. Application dispatch always returns a Response.
#[derive(Clone, Default)]
pub struct Http1Server {
    protocol: vakya::server::conn::http1::Builder,
}

impl Http1Server {
    /// Creates an HTTP/1 server using Vakya's protocol defaults.
    pub fn new() -> Self {
        Self::default()
    }

    /// Configures bounded TCP serving on the caller's Karmaio runtime.
    ///
    /// Accepts an owned application or an existing worker-local `Rc<Application>`.
    /// The runner shares the application with its connection tasks internally.
    /// It owns the supplied listener and application handle and does
    /// nothing until [`Serve::run_until`] is awaited. Protocol configuration is
    /// copied from this server; subsequent changes do not affect the runner.
    pub fn serve(&self, listener: TcpListener, application: impl Into<Rc<Application>>) -> Serve {
        Serve::new(self.clone(), listener, application.into())
    }

    /// Sets how long an idle connection may wait for the first byte of a request.
    ///
    /// Covers both a new connection and keep-alive waits between requests; when
    /// it expires the connection closes cleanly. Once a request starts, the
    /// protocol's `head_timeout` applies instead, and an expired head wait is
    /// answered with 408. Defaults to 60 seconds; `None` disables it.
    pub fn idle_timeout(&mut self, timeout: Option<jiff::SignedDuration>) -> &mut Self {
        self.protocol
            .idle_timeout(timeout.map(crate::support::duration::to_std));
        self
    }

    /// Chooses whether idle connections wait with Karmaio managed receives.
    ///
    /// On Linux 6.12+ with io_uring, idle TCP connections then hold no receive
    /// buffer until data arrives, drawing one from the runtime's pool instead.
    /// Other platforms always use ordinary reads. Defaults to `true`; disable it
    /// when the runtime pool is sized for the application's own receives.
    pub fn managed_receive(&mut self, enabled: bool) -> &mut Self {
        self.protocol.managed_receive(enabled);
        self
    }

    /// Configures head/body framing limits, buffering, and progress deadlines.
    ///
    /// These transport controls are independent of middleware payload limits and
    /// dispatch deadlines. Settings are copied into each constructed connection.
    pub fn protocol(&mut self) -> &mut vakya::server::conn::http1::Builder {
        &mut self.protocol
    }

    /// Constructs a plain HTTP/1 driver for independently splittable I/O.
    ///
    /// The supplied metadata must describe the actual transport. Transports with
    /// a Karmaio managed receive path, such as TCP on Linux, use it while idle
    /// unless the protocol builder's `managed_receive` setting disables it.
    /// Supply a plaintext transport with an HTTP connection scheme. Client-facing
    /// HTTPS origins are established separately by trusted proxy middleware.
    #[allow(clippy::type_complexity)]
    pub fn connection<I: IntoOwnedSplit>(
        &self,
        io: I,
        info: ConnectionInfo,
        application: Rc<Application>,
    ) -> Connection<impl Future<Output = Result<ConnectionOutcome<I::ReadHalf, I::WriteHalf>, ConnectionError>> + use<I>>
    {
        self.protocol.serve_connection(io, application.http_service(info))
    }

    /// Constructs a native TCP driver and reads actual socket addresses.
    ///
    /// # Errors
    /// Returns socket metadata errors before constructing the connection.
    #[allow(clippy::type_complexity)]
    pub fn tcp(
        &self,
        io: TcpStream,
        application: Rc<Application>,
    ) -> std::io::Result<
        Connection<
            impl Future<
                Output = Result<
                    ConnectionOutcome<
                        <TcpStream as IntoOwnedSplit>::ReadHalf,
                        <TcpStream as IntoOwnedSplit>::WriteHalf,
                    >,
                    ConnectionError,
                >,
            > + use<>,
        >,
    > {
        let info = ConnectionInfo::tcp(io.peer_addr()?, io.local_addr()?);
        Ok(self.tcp_with_info(io, info, application))
    }

    // The listener runner reads metadata before transferring ownership so it
    // can explicitly close an accepted socket if metadata lookup fails.
    pub(super) fn tcp_with_info(
        &self,
        io: TcpStream,
        info: ConnectionInfo,
        application: Rc<Application>,
    ) -> Connection<impl Future<Output = TcpOutcome> + use<>> {
        self.protocol.serve_connection(io, application.http_service(info))
    }
}

pub(super) type TcpOutcome = Result<
    ConnectionOutcome<<TcpStream as IntoOwnedSplit>::ReadHalf, <TcpStream as IntoOwnedSplit>::WriteHalf>,
    ConnectionError,
>;
