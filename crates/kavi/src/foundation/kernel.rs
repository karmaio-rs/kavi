//! The process kernel: [`Configuration::run`] and the worker threads it supervises.
//!
//! `run` owns the process. In order, it reads the environment (the process
//! environment over `.env`), installs logging, reads the command line,
//! prepares the application on the main thread, prepares each host, starts
//! the workers, and waits until every worker has built its application before
//! any host starts serving. It then runs every host on every worker until
//! SIGTERM or Ctrl+C, a host failure, or a worker failure starts stopping.
//! Each worker drains its hosts and its background work, then shuts its own
//! services down; the main
//! thread then shuts the shared services down and returns the exit code.

use std::{
    ffi::OsString,
    io,
    process::ExitCode,
    rc::Rc,
    sync::Arc,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use karmaio::{
    RuntimeBuilder,
    sync::shared::{
        mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
        watch,
    },
};

use crate::{Error, config::AppConfig};

use super::{
    Blueprint, Configuration,
    host::{HostProcess, Phase, Stop, Worker},
};

/// Worker threads get the main thread's usual stack, which unoptimized
/// connection drivers need.
const WORKER_STACK: usize = 8 * 1024 * 1024;

/// What the kernel was asked to do.
enum Command {
    Serve,
    Help,
}

impl Configuration {
    /// Runs the command on the process command line; with none, serves the application.
    ///
    /// Call it from a synchronous `main`, outside any runtime:
    ///
    /// ```rust,no_run
    /// use std::process::ExitCode;
    ///
    /// fn main() -> ExitCode {
    ///     kavi::Application::configure().run()
    /// }
    /// ```
    ///
    /// `serve` runs every registered [`super::Host`] on `APP_WORKERS` worker
    /// threads (one per core by default). The main thread prepares the
    /// application and is worker `0`. No host serves until every worker has
    /// built its application, and a worker that fails to build stops them all.
    /// SIGTERM or Ctrl+C starts stopping: hosts stop admitting work and get up
    /// to `APP_SHUTDOWN_TIMEOUT` to drain, each worker shuts its services down,
    /// and then the process's shared services shut down. A second signal exits
    /// at once.
    ///
    /// `run` installs a `tracing` subscriber writing to standard error at
    /// `LOG_LEVEL` (`info` by default, in `EnvFilter` syntax), unless the
    /// process already installed one. Startup failures are printed and exit
    /// with status 1.
    #[must_use = "return the exit code from `main`"]
    pub fn run(self) -> ExitCode {
        self.run_with(std::env::args_os().skip(1))
    }

    /// Runs with explicit command-line arguments, excluding the program name.
    #[must_use = "return the exit code from `main`"]
    pub fn run_with(mut self, arguments: impl IntoIterator<Item = OsString>) -> ExitCode {
        let level = match self.resolve_environment() {
            Ok(environment) => environment.get("LOG_LEVEL").unwrap_or("info").to_owned(),
            Err(error) => return fail(&error),
        };
        install_logging(&level);

        match parse(arguments) {
            Ok(Command::Serve) => serve(self),
            Ok(Command::Help) => {
                println!("{USAGE}");
                ExitCode::SUCCESS
            }
            Err(message) => {
                eprintln!("error: {message}\n\n{USAGE}");
                ExitCode::FAILURE
            }
        }
    }
}

const USAGE: &str = "Usage: <app> [COMMAND]

Commands:
  serve   Serve the application with its registered hosts (the default)
  help    Show this message";

fn parse(arguments: impl IntoIterator<Item = OsString>) -> Result<Command, String> {
    let arguments: Vec<OsString> = arguments.into_iter().collect();
    let Some(first) = arguments.first() else {
        return Ok(Command::Serve);
    };
    let command = match first.to_str() {
        Some("serve") => Command::Serve,
        Some("help" | "-h" | "--help") => return Ok(Command::Help),
        Some(other) => return Err(format!("unknown command `{other}`")),
        None => return Err("the command isn't valid UTF-8".to_owned()),
    };
    match arguments.get(1) {
        None => Ok(command),
        Some(extra) => Err(format!("unexpected argument `{}`", extra.to_string_lossy())),
    }
}

/// Installs the default subscriber, keeping one the process already installed.
fn install_logging(level: &str) {
    let filter = tracing_subscriber::EnvFilter::try_new(level).unwrap_or_else(|error| {
        eprintln!("warning: `LOG_LEVEL={level}` is invalid ({error}); logging at `info`");
        tracing_subscriber::EnvFilter::new("info")
    });
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(io::IsTerminal::is_terminal(&io::stderr()))
        .with_writer(io::stderr)
        .try_init();
}

/// Prints a startup failure with its causes and returns the failure status.
fn fail(error: &Error) -> ExitCode {
    eprintln!("error: {}", describe(error));
    ExitCode::FAILURE
}

/// Formats an error with every cause below its top-level message.
fn describe(error: &Error) -> String {
    let mut text = error.to_string();
    for cause in error.chain().skip(1) {
        text.push_str("\n  caused by: ");
        text.push_str(&cause.to_string());
    }
    text
}

/// A worker's message to the kernel.
enum Report {
    Built,
    BuildFailed {
        worker: usize,
        message: String,
    },
    HostFailed {
        worker: usize,
        host: String,
        message: String,
    },
    Finished,
}

/// Everything a worker needs, shared by every worker.
#[derive(Clone)]
struct Shared {
    blueprint: Blueprint,
    processes: Arc<Vec<HostProcess>>,
    phase: watch::Receiver<Phase>,
    reports: UnboundedSender<Report>,
    grace: Duration,
    count: usize,
}

fn serve(configuration: Configuration) -> ExitCode {
    let mut runtime = match RuntimeBuilder::new().build() {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: the main runtime can't start: {error}");
            return ExitCode::FAILURE;
        }
    };
    let blueprint = match runtime.block_on(configuration.prepare()) {
        Ok(blueprint) => blueprint,
        Err(error) => return fail(&error),
    };
    let processes = match prepare_hosts(&blueprint) {
        Ok(processes) => processes,
        Err(error) => {
            runtime.block_on(blueprint.shutdown());
            return fail(&error);
        }
    };
    let app = blueprint
        .config()
        .get::<AppConfig>()
        .expect("the app section is always loaded");
    let count = app.worker_count().get();
    let (phase_sender, phase) = watch::channel(Phase::Building);
    let (reports, mut inbox) = unbounded_channel();
    let shared = Shared {
        blueprint: blueprint.clone(),
        processes: Arc::new(processes),
        phase,
        reports,
        grace: crate::support::duration::to_std(app.shutdown_timeout),
        count,
    };
    tracing::info!(workers = count, environment = %app.env, "Starting {}", app.name);

    let mut threads = Vec::with_capacity(count - 1);
    let mut failed = false;
    for index in 1..count {
        match spawn_worker(index, shared.clone()) {
            Ok(handle) => threads.push(handle),
            Err(error) => {
                eprintln!("error: worker {index} can't start: {error}");
                failed = true;
                break;
            }
        }
    }
    let started = threads.len() + 1;
    if failed {
        // Workers that did start see the abort and report as they finish.
        phase_sender.send_replace(Phase::Stopping);
    }

    let supervised = runtime.block_on(async {
        let main = karmaio::runtime::spawn_local(work(0, shared.clone()));
        drop(shared);
        let failed = supervise(started, &phase_sender, &mut inbox).await;
        let _ = main.await;
        failed
    });
    failed |= supervised;
    for handle in threads {
        if handle.join().is_err() {
            failed = true;
        }
    }
    runtime.block_on(blueprint.shutdown());
    if failed {
        ExitCode::FAILURE
    } else {
        tracing::info!("Stopped");
        ExitCode::SUCCESS
    }
}

/// Prepares every host once, before any worker starts.
fn prepare_hosts(blueprint: &Blueprint) -> Result<Vec<HostProcess>, Error> {
    let hosts = blueprint.hosts();
    if hosts.is_empty() {
        return Err(Error::internal(io::Error::other(
            "no host is registered to serve the application; add one with `Configuration::host`, such as \
             `kavi::support::server::http()` from the `server` feature",
        )));
    }
    hosts
        .iter()
        .map(|host| {
            host.prepare(blueprint.config())
                .map_err(|error| error.context(format_args!("preparing the `{}` host", host.name())))
        })
        .collect()
}

fn spawn_worker(index: usize, shared: Shared) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name(format!("kavi-worker-{index}"))
        .stack_size(WORKER_STACK)
        .spawn(move || match RuntimeBuilder::new().build() {
            Ok(mut runtime) => runtime.block_on(work(index, shared)),
            Err(error) => {
                let _ = shared.reports.send(Report::BuildFailed {
                    worker: index,
                    message: format!("its runtime can't start: {error}"),
                });
                let _ = shared.reports.send(Report::Finished);
            }
        })
}

/// Sends `Finished` when a worker ends, including by panic, so the kernel never waits forever.
struct Finish {
    worker: usize,
    reports: UnboundedSender<Report>,
}

impl Drop for Finish {
    fn drop(&mut self) {
        if thread::panicking() {
            let _ = self.reports.send(Report::HostFailed {
                worker: self.worker,
                host: "worker".to_owned(),
                message: "the worker panicked".to_owned(),
            });
        }
        let _ = self.reports.send(Report::Finished);
    }
}

/// One worker: build the application, wait for every worker, run the hosts, shut down.
async fn work(index: usize, shared: Shared) {
    let _finish = Finish {
        worker: index,
        reports: shared.reports.clone(),
    };
    let application = match shared.blueprint.build().await {
        Ok(application) => Rc::new(application),
        Err(error) => {
            let _ = shared.reports.send(Report::BuildFailed {
                worker: index,
                message: describe(&error),
            });
            return;
        }
    };
    let _ = shared.reports.send(Report::Built);

    let mut phase = shared.phase.clone();
    let running = matches!(
        phase.wait_for(|phase| *phase != Phase::Building).await.as_deref(),
        Ok(Phase::Running)
    );
    if running {
        let worker = Worker::new(index, shared.count);
        let stop = Stop::new(shared.phase.clone(), shared.grace);
        let hosts = shared.blueprint.hosts();
        let runs = hosts.iter().zip(shared.processes.iter()).map(|(host, process)| {
            let stop = stop.clone();
            let application = Rc::clone(&application);
            let reports = shared.reports.clone();
            let worker = &worker;
            async move {
                if let Err(error) = host.run(process, worker, application, stop).await {
                    let _ = reports.send(Report::HostFailed {
                        worker: index,
                        host: host.name().to_owned(),
                        message: describe(&error),
                    });
                }
            }
        });
        // Background work stops being admitted as soon as stopping starts,
        // and may use what remains of the grace period once hosts drain.
        let stopped_at = std::cell::Cell::new(None);
        let watch_stop = async {
            stop.requested().await;
            application.close_background();
            stopped_at.set(Some(Instant::now()));
            std::future::pending::<()>().await;
        };
        karmaio::select! {
            biased;
            () = join_all(runs.collect()) => {},
            () = watch_stop => {},
        }
        let deadline = stopped_at.get().unwrap_or_else(Instant::now) + shared.grace;
        application
            .drain_background(
                jiff::SignedDuration::try_from(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or(jiff::SignedDuration::MAX),
            )
            .await;
    }
    application.shutdown().await;
}

/// Waits for `count` workers to finish, starting and stopping them as reports and signals arrive.
///
/// Returns whether anything failed.
async fn supervise(count: usize, phase: &watch::Sender<Phase>, inbox: &mut UnboundedReceiver<Report>) -> bool {
    let mut signals = match Signals::new() {
        Ok(signals) => Some(signals),
        Err(error) => {
            tracing::warn!("stop signals can't be observed: {error}");
            None
        }
    };
    let mut built = 0;
    let mut finished = 0;
    let mut failed = false;
    while finished < count {
        let event = match signals.as_mut() {
            Some(signals) => karmaio::select! {
                biased;
                report = inbox.recv() => Event::Report(report),
                () = signals.next() => Event::Signal,
            },
            None => Event::Report(inbox.recv().await),
        };
        match event {
            Event::Report(Some(Report::Built)) => {
                built += 1;
                if built == count && *phase.borrow() == Phase::Building {
                    phase.send_replace(Phase::Running);
                    tracing::info!("Ready: every worker built its application");
                }
            }
            Event::Report(Some(Report::BuildFailed { worker, message })) => {
                built += 1;
                failed = true;
                eprintln!("error: worker {worker} failed to build the application: {message}");
                phase.send_replace(Phase::Stopping);
            }
            Event::Report(Some(Report::HostFailed { worker, host, message })) => {
                failed = true;
                tracing::error!(worker, host, "The host failed: {message}");
                phase.send_replace(Phase::Stopping);
            }
            Event::Report(Some(Report::Finished)) => finished += 1,
            Event::Report(None) => break,
            Event::Signal => {
                if *phase.borrow() == Phase::Stopping {
                    eprintln!("Stopping now, without waiting for work in progress.");
                    std::process::exit(130);
                }
                tracing::info!("Stopping; press Ctrl+C again to stop at once");
                phase.send_replace(Phase::Stopping);
            }
        }
    }
    failed
}

enum Event {
    Report(Option<Report>),
    Signal,
}

/// SIGTERM and Ctrl+C, observed repeatedly.
struct Signals {
    #[cfg(unix)]
    interrupt: karmaio::signal::Signal,
    #[cfg(unix)]
    terminate: karmaio::signal::Signal,
}

impl Signals {
    fn new() -> io::Result<Self> {
        #[cfg(unix)]
        {
            use karmaio::signal::{SignalKind, signal};
            Ok(Self {
                interrupt: signal(SignalKind::interrupt())?,
                terminate: signal(SignalKind::terminate())?,
            })
        }
        #[cfg(not(unix))]
        Ok(Self {})
    }

    /// Completes on the next signal. A failure to observe one counts as one.
    async fn next(&mut self) {
        #[cfg(unix)]
        {
            let _ = karmaio::select! {
                biased;
                result = self.interrupt.recv() => result,
                result = self.terminate.recv() => result,
            };
        }
        #[cfg(not(unix))]
        if let Ok(ctrl_c) = karmaio::signal::ctrl_c() {
            let _ = ctrl_c.await;
        }
    }
}

/// Polls every future to completion on the current task.
async fn join_all<F: Future<Output = ()>>(futures: Vec<F>) {
    let mut futures: Vec<_> = futures.into_iter().map(|future| Some(Box::pin(future))).collect();
    std::future::poll_fn(|context| {
        let mut pending = false;
        for slot in &mut futures {
            if let Some(future) = slot {
                if future.as_mut().poll(context).is_ready() {
                    *slot = None;
                } else {
                    pending = true;
                }
            }
        }
        if pending {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
}
