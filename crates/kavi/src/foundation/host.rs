//! Long-running front ends that the process kernel runs on every worker.

use std::{any::Any, fmt, rc::Rc, sync::Arc, time::Duration};

use jiff::SignedDuration;
use karmaio::sync::shared::watch;

use crate::{
    Application, Error,
    config::{Config, Sections},
    services::__private::LocalFuture,
};

/// A long-running front end, such as an HTTP server, that feeds work to the application.
///
/// [`super::Configuration::run`] runs every registered host on every worker.
/// Kavi's bundled HTTP/1 server (`kavi::support::server`, behind the `server`
/// feature) is one; a TLS terminator, a gateway, an admin port, or a raw TCP
/// protocol can be others, and several can run in one process. Hosts reach the
/// application through its public API, usually
/// [`Application::http_service`].
///
/// A host runs in two steps:
///
/// 1. [`Self::prepare`] runs once per process, after configuration loads and
///    before any worker starts, so a socket that can't be bound stops startup.
///    Its result is shared by every worker.
/// 2. [`Self::run`] runs on each worker once every worker has built its
///    application. It serves until [`Stop::requested`] completes, then stops
///    admitting work and returns once in-flight work settles or
///    [`Stop::grace`] passes.
///
/// ```rust
/// use std::rc::Rc;
/// use kavi::{Application, Error};
/// use kavi::config::Config;
/// use kavi::foundation::{Host, Stop, Worker};
///
/// struct Heartbeat;
///
/// impl Host for Heartbeat {
///     type Process = ();
///
///     fn name(&self) -> &str {
///         "heartbeat"
///     }
///
///     fn prepare(&self, _config: &Config) -> Result<(), Error> {
///         Ok(())
///     }
///
///     async fn run(&self, _: &(), worker: &Worker, _: Rc<Application>, stop: Stop) -> Result<(), Error> {
///         println!("worker {} is up", worker.index());
///         stop.requested().await;
///         Ok(())
///     }
/// }
///
/// let configuration = Application::configure().host(Heartbeat);
/// ```
#[allow(async_fn_in_trait)]
pub trait Host: Send + Sync + 'static {
    /// The process-wide state [`Self::prepare`] returns, such as a bound listener.
    type Process: Send + Sync + 'static;

    /// Names the host in log lines and startup errors, such as `http`.
    fn name(&self) -> &str;

    /// Declares the config sections this host reads, such as its listen address.
    fn config(&self, sections: &mut Sections) {
        let _ = sections;
    }

    /// Prepares the host once per process, before any worker starts.
    ///
    /// # Errors
    /// Returns a failure, such as an address that can't be bound, that stops startup.
    fn prepare(&self, config: &Config) -> Result<Self::Process, Error>;

    /// Serves on one worker until `stop` is requested, then drains.
    ///
    /// # Errors
    /// Returns a failure that stops every host on every worker.
    async fn run(
        &self,
        process: &Self::Process,
        worker: &Worker,
        application: Rc<Application>,
        stop: Stop,
    ) -> Result<(), Error>;
}

/// The worker thread a host runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Worker {
    index: usize,
    count: usize,
}

impl Worker {
    pub(crate) fn new(index: usize, count: usize) -> Self {
        Self { index, count }
    }

    /// Returns this worker's index, from `0`. Worker `0` runs on the main thread.
    #[inline]
    pub fn index(&self) -> usize {
        self.index
    }

    /// Returns how many workers the process runs.
    #[inline]
    pub fn count(&self) -> usize {
        self.count
    }
}

/// Where the process is in its lifecycle, shared by the kernel and every worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Phase {
    /// Workers are building their applications.
    Building,
    /// Every worker built; hosts serve.
    Running,
    /// Stopping was requested, or startup failed.
    Stopping,
}

/// Tells a host when to stop admitting work and how long it may drain.
#[derive(Clone)]
pub struct Stop {
    phase: watch::Receiver<Phase>,
    grace: Duration,
}

impl Stop {
    pub(crate) fn new(phase: watch::Receiver<Phase>, grace: Duration) -> Self {
        Self { phase, grace }
    }

    /// Completes once the process starts stopping.
    ///
    /// Stopping starts on SIGTERM or Ctrl+C, or when another host or worker
    /// fails. It is cancel safe; await it as often as needed.
    pub async fn requested(&self) {
        let mut phase = self.phase.clone();
        // A closed channel means the kernel is gone, which also means stop.
        let _ = phase.wait_for(|phase| *phase == Phase::Stopping).await;
    }

    /// Returns whether the process has started stopping.
    pub fn is_requested(&self) -> bool {
        *self.phase.borrow() == Phase::Stopping
    }

    /// Returns how long in-flight work may take to finish after stopping starts.
    ///
    /// This is `APP_SHUTDOWN_TIMEOUT`, 20 seconds by default.
    #[inline]
    pub fn grace(&self) -> SignedDuration {
        SignedDuration::try_from(self.grace).unwrap_or(SignedDuration::MAX)
    }
}

impl fmt::Debug for Stop {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Stop")
            .field("requested", &self.is_requested())
            .field("grace", &self.grace)
            .finish()
    }
}

/// A prepared host's shared state.
pub(crate) type HostProcess = Arc<dyn Any + Send + Sync>;

/// A host stored alongside hosts of other types.
pub(crate) trait ErasedHost: Send + Sync {
    fn name(&self) -> &str;
    fn config(&self, sections: &mut Sections);
    fn prepare(&self, config: &Config) -> Result<HostProcess, Error>;
    fn run<'a>(
        &'a self,
        process: &'a HostProcess,
        worker: &'a Worker,
        application: Rc<Application>,
        stop: Stop,
    ) -> LocalFuture<'a, Result<(), Error>>;
}

impl<H: Host> ErasedHost for H {
    fn name(&self) -> &str {
        Host::name(self)
    }

    fn config(&self, sections: &mut Sections) {
        Host::config(self, sections);
    }

    fn prepare(&self, config: &Config) -> Result<HostProcess, Error> {
        Ok(Arc::new(Host::prepare(self, config)?))
    }

    fn run<'a>(
        &'a self,
        process: &'a HostProcess,
        worker: &'a Worker,
        application: Rc<Application>,
        stop: Stop,
    ) -> LocalFuture<'a, Result<(), Error>> {
        let process = process
            .downcast_ref::<H::Process>()
            .expect("a host's process is the one it prepared");
        Box::pin(Host::run(self, process, worker, application, stop))
    }
}
