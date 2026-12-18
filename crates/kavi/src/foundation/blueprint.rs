use std::{
    fmt,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::{
    Error,
    config::Config,
    dispatch::MiddlewareStack,
    error::ErrorConfig,
    routing::{BuildError, RouteCache, RouteProblem, Router, Routing},
    service::{ErasedProvider, Services, SharedValue, Table},
};

use super::{Application, Background, application::AppParts, configure::Booted, host::ErasedHost};

/// A prepared application, shared by every worker of the process.
///
/// [`super::Configuration::prepare`] returns it once per process with config
/// loaded, services registered and checked, and shared services built. Each
/// worker thread then calls [`Self::build`] on its own Karmaio runtime to get
/// its [`Application`]. The blueprint is `Send + Sync` and cheap to clone.
///
/// At shutdown, stop serving, call [`Application::shutdown`] on every worker,
/// and then [`Self::shutdown`] once.
#[derive(Clone)]
pub struct Blueprint(Arc<Inner>);

struct Inner {
    config: Arc<Config>,
    table: Arc<Table>,
    /// Each binding's value, when the process built it.
    shared: Vec<Option<Arc<dyn SharedValue>>>,
    /// The bindings the process built, in build order.
    order: Vec<usize>,
    providers: Vec<Box<dyn ErasedProvider>>,
    hooks: Hooks,
    errors: Arc<ErrorConfig>,
    /// Route patterns and matchers compiled once and shared by the workers.
    routes: RouteCache,
    shut_down: AtomicBool,
}

/// The application's per-worker hooks.
#[derive(Default)]
pub(super) struct Hooks {
    pub(super) middleware: Vec<MiddlewareHook>,
    pub(super) routes: Vec<RoutesHook>,
    pub(super) booted: Vec<Box<dyn Booted>>,
    /// The hosts the kernel runs on every worker.
    pub(super) hosts: Vec<Arc<dyn ErasedHost>>,
}

/// Adds application middleware on a worker.
pub(super) type MiddlewareHook = Box<dyn Fn(&mut MiddlewareStack, &Config) -> Result<(), Error> + Send + Sync>;
/// Registers the application's route files on a worker.
pub(super) type RoutesHook = Box<dyn Fn(&mut Routing, &Config) -> Result<(), Error> + Send + Sync>;

const _: () = {
    const fn shareable<T: Send + Sync>() {}
    shareable::<Blueprint>();
};

impl Blueprint {
    pub(super) fn new(
        config: Arc<Config>,
        table: Arc<Table>,
        shared: Vec<Option<Arc<dyn SharedValue>>>,
        order: Vec<usize>,
        providers: Vec<Box<dyn ErasedProvider>>,
        hooks: Hooks,
        errors: ErrorConfig,
    ) -> Self {
        Self(Arc::new(Inner {
            config,
            table,
            shared,
            order,
            providers,
            hooks,
            errors: Arc::new(errors),
            routes: RouteCache::default(),
            shut_down: AtomicBool::new(false),
        }))
    }

    /// Returns the loaded configuration.
    #[inline]
    pub fn config(&self) -> &Config {
        &self.0.config
    }

    /// Returns the hosts the application registered, in registration order.
    pub(super) fn hosts(&self) -> &[Arc<dyn ErasedHost>] {
        &self.0.hooks.hosts
    }

    /// Builds this worker's application.
    ///
    /// In order: each provider's and the application's routes and middleware
    /// are compiled and every service they declare is checked, the worker's
    /// worker services are built eagerly, each factory inside a context of its
    /// own, and then each provider's `boot` and the application's `booted`
    /// hooks run inside a context. Call it once on each worker, inside that
    /// worker's Karmaio runtime.
    ///
    /// # Errors
    /// Returns invalid routes, every handler whose services aren't
    /// registered, the first worker service that fails to build, or a failed boot
    /// hook. The worker's services built before a failure are shut down first.
    pub async fn build(&self) -> Result<Application, Error> {
        let inner = &*self.0;
        let services = Rc::new(Services::worker(
            Arc::clone(&inner.table),
            Arc::clone(&inner.config),
            &inner.shared,
        ));
        // Routes only need the binding table, so they are checked before
        // anything is built, and the worker services' factories can run in
        // contexts of the assembled application.
        let application = self.assemble(&services)?;
        if let Err(error) = services.build_workers().await {
            application.shutdown().await;
            return Err(error);
        }
        if let Err(error) = application.scope(self.boot(&services)).await {
            application.shutdown().await;
            return Err(error);
        }
        Ok(application)
    }

    /// Compiles this worker's middleware and routes against its services.
    fn assemble(&self, services: &Rc<Services>) -> Result<Application, Error> {
        let inner = &*self.0;
        let mut stack = MiddlewareStack::default();
        for add in &inner.hooks.middleware {
            add(&mut stack, &inner.config).map_err(|error| error.context("building the application middleware"))?;
        }
        let mut router = Router::new();
        for provider in &inner.providers {
            provider
                .routes(&mut router)
                .map_err(|error| error.context(format_args!("adding the routes of {}", provider.name())))?;
        }
        let mut routing = Routing::default();
        for add in &inner.hooks.routes {
            add(&mut routing, &inner.config).map_err(|error| error.context("adding the application's routes"))?;
        }
        routing.register(&mut router);

        // Exclusive middleware on the stack become defaults for every route
        // chain, where a route's own instance can replace them.
        let (defaults, stack): (Vec<_>, Vec<_>) = stack.entries.into_iter().partition(|entry| entry.exclusive());
        let mut missing = Vec::new();
        let middleware: Vec<_> = stack
            .into_iter()
            .filter_map(|middleware| middleware.bind(services, &mut missing))
            .collect();
        // Report the stack's missing services with the routes' problems.
        let routes = match router.compile(services, defaults, &inner.routes) {
            Ok(routes) if missing.is_empty() => routes,
            compiled => {
                let mut problems: Vec<_> = missing.into_iter().map(RouteProblem::MissingService).collect();
                if let Err(error) = compiled {
                    problems.extend(error.into_problems());
                }
                return Err(BuildError::from_problems(problems)
                    .expect("a failed build has problems")
                    .into());
            }
        };
        Ok(Application::new(
            AppParts {
                routes,
                errors: Arc::clone(&inner.errors),
                services: Rc::clone(services),
                background: Background::default(),
                quiet_requests: !inner
                    .config
                    .get::<crate::config::AppConfig>()
                    .is_some_and(|app| app.env.is_local()),
            },
            middleware,
        ))
    }

    async fn boot(&self, services: &Services) -> Result<(), Error> {
        let inner = &*self.0;
        for provider in &inner.providers {
            provider
                .boot(services)
                .await
                .map_err(|error| error.context(format_args!("booting {}", provider.name())))?;
        }
        for hook in &inner.hooks.booted {
            hook.call(services)
                .await
                .map_err(|error| error.context("running the application's booted hook"))?;
        }
        Ok(())
    }

    /// Shuts down the shared services that registered a shutdown, newest first.
    ///
    /// Call it once every worker has shut its own services down. Calling it
    /// again does nothing.
    pub async fn shutdown(&self) {
        let inner = &*self.0;
        if !inner.shut_down.swap(true, Ordering::AcqRel) {
            shut_down_shared(&inner.shared, &inner.order).await;
        }
    }
}

impl fmt::Debug for Blueprint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Blueprint")
            .field("config", &self.0.config)
            .finish_non_exhaustive()
    }
}

/// Shuts down shared services in reverse build order.
pub(super) async fn shut_down_shared(shared: &[Option<Arc<dyn SharedValue>>], order: &[usize]) {
    for &binding in order.iter().rev() {
        if let Some(value) = &shared[binding]
            && let Some(shutdown) = value.shutdown()
        {
            shutdown.await;
        }
    }
}
