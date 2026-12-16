//! Kavi's bundled HTTP/1 server, available with the `server` feature.
//!
//! The framework itself binds no sockets: applications receive requests from
//! any Vakya connection driver through [`crate::Application::http_service`].
//! This module is one such front end, built only from Kavi's public API, so it
//! is also a reference for writing your own [`crate::foundation::Host`].
//!
//! Register it in `src/app.rs`, and [`crate::foundation::Configuration::run`]
//! serves on every worker:
//!
//! ```rust,no_run
//! use std::process::ExitCode;
//! use kavi::{Application, support::server};
//!
//! fn main() -> ExitCode {
//!     Application::configure().host(server::http()).run()
//! }
//! ```
//!
//! It serves plain HTTP/1 and is supported in production behind a reverse
//! proxy that owns public connections, TLS termination, and client-facing
//! HTTP/2. Its settings come from [`ServerConfig`].
//!
//! Custom accept loops can drive individual [`Connection`]s with
//! [`Http1Server`], or supervise a listener with [`Http1Server::serve`]. Await
//! [`Serve::run_until`] before shutting the application down.

mod connections;
pub mod http1;
mod serve;

use std::{
    net::{SocketAddr, TcpListener as StdListener, ToSocketAddrs},
    num::NonZeroUsize,
    rc::Rc,
    time::Duration,
};

use jiff::SignedDuration;
use karmaio::net::tcp::TcpListener;

use crate::{
    Application, Error,
    config::{Config, FieldSpec, Loader, Section, Sections},
    foundation::{Host, Stop, Worker},
};

pub use connections::Completion;
pub use http1::Http1Server;
pub use serve::{ConnectionResult, Serve};
pub use vakya::connection::{Connection, ConnectionControl, ConnectionOutcome, GracefulShutdown, Watcher};
pub use vakya::error::Error as ConnectionError;

/// The bundled server's settings, read from `SERVER_*` variables.
///
/// | Field | Variable | Default |
/// | --- | --- | --- |
/// | [`host`](Self::host) | `SERVER_HOST` | `127.0.0.1` |
/// | [`port`](Self::port) | `SERVER_PORT` | `8000` |
/// | [`max_connections`](Self::max_connections) | `SERVER_MAX_CONNECTIONS` | `8192` |
/// | [`idle_timeout`](Self::idle_timeout) | `SERVER_IDLE_TIMEOUT` | `75s` |
/// | [`body_timeout`](Self::body_timeout) | `SERVER_BODY_TIMEOUT` | `60s` |
///
/// A zero `SERVER_MAX_CONNECTIONS` removes the limit, and a zero timeout
/// disables it.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ServerConfig {
    /// The address or host name to listen on. Use `0.0.0.0` or `::` to listen
    /// on every interface, as containers need.
    pub host: String,
    /// The port to listen on.
    pub port: u16,
    /// How many connections the process holds open at once, divided evenly
    /// across workers, or `0` for no limit. Past the limit, new connections
    /// wait to be accepted.
    pub max_connections: usize,
    /// How long a connection may wait for a request before it closes. Keep it
    /// above the idle timeout of the proxy in front of the server.
    pub idle_timeout: SignedDuration,
    /// How long a request body may go without sending bytes before reading it fails.
    pub body_timeout: SignedDuration,
}

impl Section for ServerConfig {
    fn load(loader: &mut Loader<'_>) -> Option<Self> {
        let host = loader.field::<String>(FieldSpec::new("SERVER_HOST").default("127.0.0.1"));
        let port = loader.field::<u16>(FieldSpec::new("SERVER_PORT").default("8000"));
        let max_connections = loader.field::<usize>(FieldSpec::new("SERVER_MAX_CONNECTIONS").default("8192"));
        let idle_timeout = loader.field::<SignedDuration>(FieldSpec::new("SERVER_IDLE_TIMEOUT").default("75s"));
        let body_timeout = loader.field::<SignedDuration>(FieldSpec::new("SERVER_BODY_TIMEOUT").default("60s"));
        Some(Self {
            host: host?,
            port: port?,
            max_connections: max_connections?,
            idle_timeout: idle_timeout?,
            body_timeout: body_timeout?,
        })
    }
}

/// Returns the bundled HTTP/1 host, configured by [`ServerConfig`].
#[inline]
pub fn http() -> Http {
    Http { address: None }
}

/// The bundled HTTP/1 [`Host`], created by [`http()`].
///
/// [`Host::prepare`] binds the listener once, so an address that can't be
/// bound stops startup. Every worker then accepts on its own handle to that
/// listener and serves its connections with its own application.
#[derive(Clone, Debug)]
pub struct Http {
    address: Option<SocketAddr>,
}

impl Http {
    /// Listens on `address` instead of `SERVER_HOST` and `SERVER_PORT`.
    ///
    /// Use it for a second listener, such as an admin port, next to the main one.
    #[must_use]
    pub fn address(mut self, address: SocketAddr) -> Self {
        self.address = Some(address);
        self
    }
}

/// What [`Http`] prepares once per process and shares with every worker.
#[derive(Debug)]
pub struct HttpProcess {
    listener: StdListener,
    address: SocketAddr,
    max_connections: usize,
    idle_timeout: Option<Duration>,
    body_timeout: Option<Duration>,
}

impl HttpProcess {
    /// Returns the address the listener is bound to.
    #[inline]
    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }
}

impl Host for Http {
    type Process = HttpProcess;

    fn name(&self) -> &str {
        "http"
    }

    fn config(&self, sections: &mut Sections) {
        sections.add::<ServerConfig>();
    }

    fn prepare(&self, config: &Config) -> Result<HttpProcess, Error> {
        let server = config
            .get::<ServerConfig>()
            .expect("the http host declares its section");
        let address = match self.address {
            Some(address) => address,
            None => (server.host.as_str(), server.port)
                .to_socket_addrs()
                .map_err(|error| Error::from(error).context(format_args!("resolving `{}`", server.host)))?
                .next()
                .ok_or_else(|| Error::internal(std::io::Error::other(format!("`{}` has no address", server.host))))?,
        };
        let listener = StdListener::bind(address)
            .map_err(|error| Error::from(error).context(format_args!("binding {address}")))?;
        // Karmaio adopts the socket as it is, and an accept loop over a
        // blocking listener never yields to the connections it accepted.
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let workers = config
            .get::<crate::config::AppConfig>()
            .map_or(1, |app| app.worker_count().get());
        let max_connections = match server.max_connections {
            0 => usize::MAX,
            total => total.div_ceil(workers),
        };
        tracing::info!(target: "kavi::server", "Listening on http://{address}");
        Ok(HttpProcess {
            listener,
            address,
            max_connections,
            idle_timeout: nonzero(server.idle_timeout),
            body_timeout: nonzero(server.body_timeout),
        })
    }

    async fn run(
        &self,
        process: &HttpProcess,
        _worker: &Worker,
        application: Rc<Application>,
        stop: Stop,
    ) -> Result<(), Error> {
        let listener = TcpListener::from_std(process.listener.try_clone()?)?;
        let mut server = Http1Server::new();
        server.protocol().idle_timeout(process.idle_timeout);
        server.protocol().body_progress_timeout(process.body_timeout);
        let limit = NonZeroUsize::new(process.max_connections).unwrap_or(NonZeroUsize::MIN);
        server
            .serve(listener, application)
            .max_connections(limit)
            .grace_period(stop.grace())
            .on_connection(|completion: Completion<ConnectionResult>| {
                if let Err(error) = &completion.result {
                    tracing::debug!(target: "kavi::server", "A connection ended with an error: {error}");
                }
            })
            .run_until(async {
                stop.requested().await;
                Ok(())
            })
            .await?;
        Ok(())
    }
}

fn nonzero(duration: SignedDuration) -> Option<Duration> {
    let duration = crate::support::duration::to_std(duration);
    (!duration.is_zero()).then_some(duration)
}
