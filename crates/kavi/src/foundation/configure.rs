use std::{
    panic::Location,
    path::{Path, PathBuf},
    sync::Arc,
};

#[cfg(feature = "views")]
use http::StatusCode;

use crate::{
    Error,
    config::{AppConfig, Config, Environment, Sections, default_base_path},
    dispatch::MiddlewareStack,
    error::ErrorConfig,
    logging::{LogGuard, LogLayers, LoggingError},
    routing::Routing,
    service::{ErasedProvider, Pending, Provider, Registrar, Services, Table, generated::LocalFuture},
};

use super::{Blueprint, Host, blueprint::Hooks};

/// An application's configuration, prepared once per process.
///
/// Created by [`super::Application::configure`]. Hooks run in a fixed order:
/// providers first, in the order they were added, then the application's own.
/// [`Self::prepare`] loads config, registers and checks services, and builds
/// the shared services; each worker then builds its application from the
/// returned [`Blueprint`].
///
/// ```rust
/// use kavi::{Application, Error, dispatch::controller};
/// use kavi::http::Request;
///
/// pub struct Greeting(&'static str);
///
/// #[controller]
/// async fn home(greeting: &Greeting, _request: &mut Request) -> String {
///     greeting.0.to_owned()
/// }
///
/// # async fn run() -> Result<(), Error> {
/// let blueprint = Application::configure()
///     .with_services(|services| {
///         services.instance(Greeting("Hello"));
///     })
///     .with_routing(|routing, _config| {
///         routing.web(|route| {
///             route.get("/", home);
///         });
///         Ok(())
///     })
///     .prepare()
///     .await?;
///
/// // On each worker:
/// let application = blueprint.build().await?;
/// # Ok(())
/// # }
/// ```
#[must_use]
pub struct Configuration {
    providers: Vec<Box<dyn ErasedProvider>>,
    sections: Vec<SectionsHook>,
    services: Vec<RegisterHook>,
    swaps: Vec<RegisterHook>,
    logging: Vec<LoggingHook>,
    #[cfg(feature = "views")]
    views: Vec<ViewsHook>,
    #[cfg(feature = "views")]
    heads: Vec<HeadHook>,
    hooks: Hooks,
    errors: Vec<ErrorsHook>,
    environment: Option<Environment>,
    /// Variables set on top of whichever environment is used.
    overrides: Vec<(String, String)>,
    /// The base directory of a test run, set by [`Self::for_testing`].
    testing: Option<PathBuf>,
    /// The configuration, once loaded ahead of [`Self::prepare`].
    config: Option<Arc<Config>>,
}

/// Declares config sections, once per process.
type SectionsHook = Box<dyn FnOnce(&mut Sections) + Send>;
/// Registers services, once per process.
type RegisterHook = Box<dyn FnOnce(&mut Registrar<'_>) + Send>;
/// Adds log layers, once per process.
type LoggingHook = Box<dyn FnOnce(&mut LogLayers, &Config) + Send>;
/// Configures views, once per process.
#[cfg(feature = "views")]
type ViewsHook = Box<dyn FnOnce(&mut crate::view::ViewConfig, &Config) + Send>;
/// Configures head metadata, once per process.
#[cfg(feature = "views")]
type HeadHook = Box<dyn FnOnce(&mut crate::view::head::HeadConfig, &Config) + Send>;

/// Configures the failure policy, once per process.
type ErrorsHook = Box<dyn FnOnce(&mut ErrorConfig, &Config) + Send>;

/// An application hook run on every worker after the providers boot.
pub(super) trait Booted: Send + Sync {
    fn call<'a>(&'a self, services: &'a Services) -> LocalFuture<'a, Result<(), Error>>;
}

impl<F> Booted for F
where
    F: for<'s> AsyncFn(&'s Services) -> Result<(), Error> + Send + Sync,
{
    fn call<'a>(&'a self, services: &'a Services) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(self(services))
    }
}

impl Configuration {
    pub(super) fn new() -> Self {
        Self {
            providers: Vec::new(),
            sections: Vec::new(),
            services: Vec::new(),
            swaps: Vec::new(),
            logging: Vec::new(),
            #[cfg(feature = "views")]
            views: Vec::new(),
            #[cfg(feature = "views")]
            heads: Vec::new(),
            hooks: Hooks::default(),
            errors: Vec::new(),
            environment: None,
            overrides: Vec::new(),
            testing: None,
            config: None,
        }
    }

    /// Adds a package's provider.
    ///
    /// Providers run in the order they are added, before the application's
    /// own hooks, so the application can replace anything they register.
    pub fn provider(mut self, provider: impl Provider) -> Self {
        self.providers.push(Box::new(provider));
        self
    }

    /// Adds a host that [`Self::run`] runs on every worker, such as an HTTP server.
    ///
    /// Hosts declare their config sections with the application's. Several
    /// hosts may run in one process; `serve` fails at startup when none is
    /// registered.
    pub fn host(mut self, host: impl Host) -> Self {
        self.hooks.hosts.push(Arc::new(host));
        self
    }

    /// Declares the application's own config sections.
    pub fn with_config(mut self, declare: impl FnOnce(&mut Sections) + Send + 'static) -> Self {
        self.sections.push(Box::new(declare));
        self
    }

    /// Registers the application's own services, after every provider's.
    ///
    /// The closure runs once per process.
    pub fn with_services(mut self, register: impl FnOnce(&mut Registrar<'_>) + Send + 'static) -> Self {
        self.services.push(Box::new(register));
        self
    }

    /// Sends log lines to more destinations than the configured channels, such as an error tracker.
    ///
    /// The hook runs once, when [`Self::run`] installs logging, after every
    /// provider's [`Provider::logging`], with the loaded configuration. Each
    /// layer it adds receives events at every level, so give it a filter:
    ///
    /// ```rust
    /// # fn tracker_layer() -> impl tracing_subscriber::Layer<tracing_subscriber::Registry> + Send + Sync {
    /// #     tracing_subscriber::layer::Identity::new()
    /// # }
    /// use tracing_subscriber::Layer;
    /// use tracing_subscriber::filter::LevelFilter;
    ///
    /// let configuration = kavi::Application::configure().with_logging(|logging, _config| {
    ///     logging.layer(tracker_layer().with_filter(LevelFilter::WARN));
    /// });
    /// ```
    pub fn with_logging(mut self, add: impl FnOnce(&mut LogLayers, &Config) + Send + 'static) -> Self {
        self.logging.push(Box::new(add));
        self
    }

    /// Configures views: namespaces, data shared with every view, and
    /// template filters and functions. Available with the `views` feature.
    ///
    /// It runs once per process, after every provider's
    /// [`views`](crate::service::Provider::views). Several hooks run in order.
    ///
    /// ```rust
    /// let configuration = kavi::Application::configure().with_views(|views, config| {
    ///     views
    ///         .share("app_env", config.get::<kavi::config::AppConfig>().map(|app| app.env.as_str()))
    ///         .minijinja(|environment| {
    ///             environment.add_function("year", || jiff::ZonedDateTime::now().year());
    ///         });
    /// });
    /// ```
    #[cfg(feature = "views")]
    pub fn with_views(
        mut self,
        configure: impl FnOnce(&mut crate::view::ViewConfig, &Config) + Send + 'static,
    ) -> Self {
        self.views.push(Box::new(configure));
        self
    }

    /// Configures head metadata: the defaults every page starts from, and the
    /// metadata of error pages. Available with the `views` feature.
    ///
    /// It runs once per process, after every provider's
    /// [`head`](crate::service::Provider::head). Several hooks run in order.
    ///
    /// ```rust
    /// use kavi::view::head::{Head, OgType, Robots, TwitterCard};
    /// use kavi::http::StatusCode;
    ///
    /// let configuration = kavi::Application::configure().with_head(|head, _config| {
    ///     head.defaults(
    ///         Head::new()
    ///             .description("Build something great.")
    ///             .canonical()
    ///             .og_type(OgType::Website)
    ///             .twitter_card(TwitterCard::SummaryLargeImage),
    ///     );
    ///     head.errors(Head::new().robots([Robots::NoIndex, Robots::Follow]));
    ///     head.error(
    ///         StatusCode::NOT_FOUND,
    ///         Head::new().description("The page you are looking for could not be found."),
    ///     );
    /// });
    /// ```
    #[cfg(feature = "views")]
    pub fn with_head(
        mut self,
        configure: impl FnOnce(&mut crate::view::head::HeadConfig, &Config) + Send + 'static,
    ) -> Self {
        self.heads.push(Box::new(configure));
        self
    }

    /// Builds the application middleware, which runs before routing, on every worker.
    ///
    /// Only the application adds middleware to this stack; packages export
    /// theirs for the application to place. Several hooks run in order. The
    /// hook receives the loaded configuration, so it can add middleware only in
    /// some environments.
    ///
    /// # Errors
    /// A failure returned by the hook, such as an invalid options builder or
    /// a [`crate::dispatch::StackError`], stops the worker's build.
    pub fn with_middleware(
        mut self,
        add: impl Fn(&mut MiddlewareStack, &Config) -> Result<(), Error> + Send + Sync + 'static,
    ) -> Self {
        self.hooks.middleware.push(Box::new(add));
        self
    }

    /// Registers the application's route files on every worker, after every
    /// provider's routes: web routes, API routes under `/api`, and plain ones.
    ///
    /// ```rust,ignore
    /// Application::configure().with_routing(|routing, _config| {
    ///     routing.web(web::routes).api(api::routes);
    ///     Ok(())
    /// })
    /// ```
    ///
    /// Several hooks add to the same [`Routing`]. The hook receives the loaded
    /// configuration, so it can register some routes only in some environments.
    ///
    /// # Errors
    /// A failure returned by the hook stops the worker's build.
    pub fn with_routing(
        mut self,
        add: impl Fn(&mut Routing, &Config) -> Result<(), Error> + Send + Sync + 'static,
    ) -> Self {
        self.hooks.routes.push(Box::new(add));
        self
    }

    /// Runs work on every worker after the providers boot, inside a context.
    ///
    /// # Errors
    /// A failure returned by the hook stops startup.
    pub fn booted(
        mut self,
        hook: impl for<'s> AsyncFn(&'s Services) -> Result<(), Error> + Send + Sync + 'static,
    ) -> Self {
        self.hooks.booted.push(Box::new(hook));
        self
    }

    /// Configures how failures are reported and rendered: the error
    /// handler, the statuses of error types, and the input never flashed.
    ///
    /// Several hooks run in order, once per process, after the configuration
    /// loads.
    ///
    /// ```rust
    /// use kavi::{Application, error::DefaultErrorHandler};
    ///
    /// let configuration = Application::configure().with_errors(|errors, _config| {
    ///     errors.handler(DefaultErrorHandler);
    /// });
    /// ```
    pub fn with_errors(mut self, configure: impl FnOnce(&mut ErrorConfig, &Config) + Send + 'static) -> Self {
        self.errors.push(Box::new(configure));
        self
    }

    /// Loads config sections from `environment` instead of the process environment and `.env`.
    ///
    /// No `.env` file is read when an environment is given.
    pub fn environment(mut self, environment: Environment) -> Self {
        self.environment = Some(environment);
        self
    }

    /// Sets one variable on top of the environment, for tests and one-off runs.
    ///
    /// It applies whichever environment is used: the process environment and
    /// `.env`, an explicit [`Self::environment`], or [`Self::for_testing`]'s.
    /// It is set before `.env` is read, so the file can't replace it and
    /// `${NAME}` in the file sees it. Later calls for the same variable win.
    ///
    /// ```rust
    /// let configuration = kavi::Application::configure().with_env("SESSION_LIFETIME", "5");
    /// ```
    pub fn with_env(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.overrides.push((name.into(), value.into()));
        self
    }

    /// Sets several variables on top of the environment, as [`Self::with_env`] does.
    pub fn with_envs<K: Into<String>, V: Into<String>>(mut self, variables: impl IntoIterator<Item = (K, V)>) -> Self {
        self.overrides
            .extend(variables.into_iter().map(|(name, value)| (name.into(), value.into())));
        self
    }

    /// Configures the application for a test run rooted at `base_path`.
    ///
    /// The environment becomes the process environment over `.env.testing` in
    /// `base_path`, or over `.env` when there is no `.env.testing`. `APP_ENV`
    /// is `testing` and `APP_BASE_PATH` is `base_path`, whatever the files say.
    /// Variables from [`Self::with_env`] still apply on top. Pass the crate's
    /// directory, as `src/testing.rs` does:
    ///
    /// ```rust
    /// let configuration = kavi::Application::configure().for_testing(env!("CARGO_MANIFEST_DIR"));
    /// ```
    pub fn for_testing(mut self, base_path: impl Into<PathBuf>) -> Self {
        self.testing = Some(base_path.into());
        self
    }

    /// Resolves the environment once: the explicit one or the loaded one, with the overrides.
    pub(super) fn resolve_environment(&mut self) -> Result<&Environment, Error> {
        let overrides = std::mem::take(&mut self.overrides);
        let environment = match self.environment.take() {
            Some(environment) => with_overrides(environment, overrides),
            None => match &self.testing {
                Some(base) => testing_environment(base, overrides)?,
                None => process_environment(overrides)?,
            },
        };
        Ok(self.environment.insert(environment))
    }

    /// Prepares the application and builds it on the current worker, for tests.
    ///
    /// Call it inside a Karmaio runtime. The application runs no hosts; send
    /// it requests with [`super::Application::handle`]. The process's shared
    /// services are not shut down when it drops.
    ///
    /// # Panics
    /// Panics with the startup failure, as a test should.
    pub async fn create(self) -> super::Application {
        match self.try_create().await {
            Ok(application) => application,
            Err(error) => panic!("the application can't start: {error}"),
        }
    }

    /// Prepares the application and builds it on the current worker, or returns why it can't start.
    ///
    /// Use it in tests that check a startup failure, such as an invalid
    /// variable or a missing service.
    ///
    /// # Errors
    /// Returns the first failure from [`Self::prepare`] or [`Blueprint::build`].
    pub async fn try_create(self) -> Result<super::Application, Error> {
        self.prepare().await?.build().await
    }

    /// Replaces the binding for `T` with a value `make` builds on each worker.
    ///
    /// Swaps register after everything else, so they replace any binding.
    /// Use them in tests: `.swap::<Stripe>(Stripe::fake)`.
    #[track_caller]
    pub fn swap<T: 'static>(mut self, make: impl Fn() -> T + Send + Sync + 'static) -> Self {
        let location = Location::caller();
        self.swaps.push(Box::new(move |services| {
            services.swap_at::<T>(make, location);
        }));
        self
    }

    /// Replaces whatever implements the contract `K` with a value `make` builds on each worker.
    ///
    /// `.swap_as::<dyn Geocoder>(|| Box::new(FakeGeocoder))`.
    #[track_caller]
    pub fn swap_as<K: ?Sized + 'static>(mut self, make: impl Fn() -> Box<K> + Send + Sync + 'static) -> Self {
        let location = Location::caller();
        self.swaps.push(Box::new(move |services| {
            services.swap_as_at::<K>(make, location);
        }));
        self
    }

    /// Replaces the binding for `T` with one value shared by every worker.
    ///
    /// Use it for a shared service, an instance, or a config section that a
    /// shared service depends on: `.swap_shared(StripeConfig::test())`.
    #[track_caller]
    pub fn swap_shared<T: Send + Sync + 'static>(mut self, value: T) -> Self {
        let location = Location::caller();
        self.swaps.push(Box::new(move |services| {
            services.swap_shared_at::<T>(value, location);
        }));
        self
    }

    /// Replaces whatever implements the contract `K` with one value shared by every worker.
    ///
    /// `.swap_shared_as::<dyn Geocoder>(Arc::new(FakeGeocoder))`.
    #[track_caller]
    pub fn swap_shared_as<K: ?Sized + Send + Sync + 'static>(mut self, value: Arc<K>) -> Self {
        let location = Location::caller();
        self.swaps.push(Box::new(move |services| {
            services.swap_shared_as_at::<K>(value, location);
        }));
        self
    }

    /// Prepares the application once per process.
    ///
    /// In order: the process environment is read, with the `.env` file in the
    /// base directory beneath it (`APP_BASE_PATH`, or the working directory),
    /// every declared config section is loaded, every service is
    /// registered, the binding table is checked for missing dependencies,
    /// captive dependencies, and cycles, and the shared services are built.
    /// Call it inside a Karmaio runtime, then build each worker's application
    /// from the returned [`Blueprint`].
    ///
    /// # Errors
    /// Returns every config problem together, every service problem together,
    /// or the first shared service that fails to build. Shared services built before a
    /// failure are shut down first.
    pub async fn prepare(mut self) -> Result<Blueprint, Error> {
        let config = match self.config.take() {
            Some(config) => config,
            None => self.load_config()?,
        };

        let mut pending: Vec<Pending> = Vec::new();
        {
            let mut registrar = Registrar::new(&config, &mut pending, "the configuration");
            for descriptor in config.descriptors() {
                registrar.push(descriptor);
            }
        }
        register_framework(&mut Registrar::new(&config, &mut pending, "the framework"));
        #[cfg(feature = "views")]
        {
            let views = self.views(&config)?;
            let heads = self.heads(&config)?;
            let mut registrar = Registrar::new(&config, &mut pending, "the framework");
            register_views(&mut registrar, views);
            registrar.instance(heads);
        }
        for provider in &self.providers {
            provider.register(&mut Registrar::new(&config, &mut pending, provider.name()));
        }
        for register in self.services {
            register(&mut Registrar::new(&config, &mut pending, "the application"));
        }
        for swap in self.swaps {
            swap(&mut Registrar::new(&config, &mut pending, "a swap"));
        }
        let table = Arc::new(Table::assemble(pending)?);
        let mut errors = ErrorConfig::default();
        for configure in self.errors {
            configure(&mut errors, &config);
        }

        let process = Services::process(Arc::clone(&table), Arc::clone(&config));
        let built = process.build_shared().await;
        let (shared, order) = process.into_shared();
        if let Err(error) = built {
            super::blueprint::shut_down_shared(&shared, &order).await;
            return Err(error);
        }
        Ok(Blueprint::new(
            config,
            table,
            shared,
            order,
            self.providers,
            self.hooks,
            errors,
        ))
    }
}

impl Configuration {
    /// Runs every provider's and the application's view hooks.
    #[cfg(feature = "views")]
    fn views(&mut self, config: &Config) -> Result<crate::view::Views, Error> {
        let app = config.get::<AppConfig>().ok_or_else(|| {
            Error::message(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the `app` config section isn't loaded",
            )
        })?;
        let mut views = crate::view::ViewConfig::new(app.base_path(""));
        for provider in &self.providers {
            provider.views(&mut views, config);
        }
        for configure in std::mem::take(&mut self.views) {
            configure(&mut views, config);
        }
        views.finish(app)
    }

    #[cfg(feature = "views")]
    fn heads(&mut self, config: &Config) -> Result<crate::view::head::Heads, Error> {
        let app = config.get::<AppConfig>().ok_or_else(|| {
            Error::message(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the `app` config section isn't loaded",
            )
        })?;
        let mut head = crate::view::head::HeadConfig::new();
        for provider in &self.providers {
            provider.head(&mut head, config);
        }
        for configure in std::mem::take(&mut self.heads) {
            configure(&mut head, config);
        }
        head.finish(app)
    }

    /// Resolves the environment and loads every declared section, once.
    pub(super) fn load_config(&mut self) -> Result<Arc<Config>, Error> {
        if let Some(config) = &self.config {
            return Ok(Arc::clone(config));
        }
        self.resolve_environment()?;
        let environment = self.environment.take().expect("resolved above");
        let mut sections = Sections::new();
        sections.add::<AppConfig>();
        sections.add::<crate::logging::Logging>();
        sections.add::<crate::http::input::InputConfig>();
        #[cfg(feature = "session")]
        sections.add::<crate::http::session::SessionConfig>();
        for provider in &self.providers {
            provider.config(&mut sections);
        }
        for host in &self.hooks.hosts {
            host.config(&mut sections);
        }
        for declare in std::mem::take(&mut self.sections) {
            declare(&mut sections);
        }
        let config = Arc::new(Config::load(&sections, &environment)?);
        self.config = Some(Arc::clone(&config));
        Ok(config)
    }

    /// Installs logging from the loaded configuration, with every provider's and the application's layers.
    pub(super) fn install_logging(&mut self, config: &Config) -> Result<Option<LogGuard>, LoggingError> {
        let mut layers = LogLayers::default();
        for provider in &self.providers {
            provider.logging(&mut layers, config);
        }
        for add in std::mem::take(&mut self.logging) {
            add(&mut layers, config);
        }
        crate::logging::install(config, layers)
    }
}

/// Registers the services the framework provides, before every provider's.
fn register_framework(services: &mut Registrar<'_>) {
    #[cfg(feature = "crypt")]
    if let Some(encrypter) = services
        .config()
        .get::<AppConfig>()
        .and_then(|app| crate::crypt::Encrypter::from_config(app).ok())
    {
        services.instance(encrypter);
    }
    #[cfg(feature = "session")]
    crate::http::session::drivers::register(services);
    let _ = services;
}

/// Registers the views' configuration, and each worker's template environments.
#[cfg(feature = "views")]
fn register_views(services: &mut Registrar<'_>, views: crate::view::Views) {
    services.instance(views);
    services.worker_with::<crate::view::Environments>(async |resolver| {
        let views = resolver.owned::<crate::view::Views>().await?;
        Ok(crate::view::Environments::new(views))
    });
}

/// Sets each override on top of `environment`, later ones winning.
fn with_overrides(environment: Environment, overrides: Vec<(String, String)>) -> Environment {
    overrides
        .into_iter()
        .fold(environment, |environment, (name, value)| environment.set(name, value))
}

/// Reads the process environment and the overrides, with the base directory's `.env` file beneath them.
///
/// The base directory comes from `APP_BASE_PATH` in the process environment
/// or an override, because `.env` can't name the directory it is read from.
/// The overrides are set before `.env` is read, so they win over the file and
/// its `${NAME}` references see them.
fn process_environment(overrides: Vec<(String, String)>) -> Result<Environment, Error> {
    let process = with_overrides(Environment::process(), overrides);
    let base = process
        .get("APP_BASE_PATH")
        .filter(|path| !path.trim().is_empty())
        .map_or_else(default_base_path, PathBuf::from);
    Ok(process.dotenv(base.join(".env"))?)
}

/// Reads a test run's environment: the process and the overrides over `.env.testing`, or `.env` without one.
fn testing_environment(base: &Path, overrides: Vec<(String, String)>) -> Result<Environment, Error> {
    let testing = base.join(".env.testing");
    let file = if testing.is_file() { testing } else { base.join(".env") };
    let environment = Environment::process()
        .set("APP_ENV", "testing")
        .set("APP_BASE_PATH", base.to_string_lossy());
    Ok(with_overrides(environment, overrides).dotenv(file)?)
}
