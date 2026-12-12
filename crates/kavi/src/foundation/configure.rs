use std::{error::Error as StdError, panic::Location, sync::Arc};

use http::StatusCode;

use crate::{
    Error, ErrorHandler, HttpStatus,
    config::{AppConfig, Config, Environment, Sections, default_base_path},
    routing::Routing,
    services::{__private::LocalFuture, ErasedProvider, Pending, Provider, Registrar, Services, Table},
};

use super::{Blueprint, Errors, Host, MiddlewareStack, blueprint::Hooks};

/// An application's configuration, prepared once per process.
///
/// Created by [`super::Application::configure`]. Hooks run in a fixed order:
/// providers first, in the order they were added, then the application's own.
/// [`Self::prepare`] loads config, registers and checks services, and builds
/// the shared services; each worker then builds its application from the
/// returned [`Blueprint`].
///
/// ```rust
/// use kavi::{Application, Error, controller};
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
    hooks: Hooks,
    errors: Errors,
    environment: Option<Environment>,
}

/// Declares config sections, once per process.
type SectionsHook = Box<dyn FnOnce(&mut Sections) + Send>;
/// Registers services, once per process.
type RegisterHook = Box<dyn FnOnce(&mut Registrar<'_>) + Send>;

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
            hooks: Hooks::default(),
            errors: Errors::default(),
            environment: None,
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

    /// Builds the application middleware, which runs before routing, on every worker.
    ///
    /// Only the application adds middleware to this stack; packages export
    /// theirs for the application to place. Several hooks run in order. The
    /// hook receives the loaded configuration, so it can add middleware only in
    /// some environments.
    ///
    /// # Errors
    /// A failure returned by the hook, such as an invalid options builder or
    /// a [`super::StackError`], stops the worker's build.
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

    /// Replaces the handler that reports and renders failures.
    ///
    /// It receives returned [`Error`] values, framework rejections such as
    /// `404` and `405`, and caught panics. The default handler reports nothing
    /// and renders the standard JSON body. The handler is shared by every
    /// worker, so it must be `Send + Sync`; reach worker services from it
    /// through [`crate::context::current`].
    pub fn error_handler(mut self, handler: impl ErrorHandler + Send + Sync + 'static) -> Self {
        self.errors.set_handler(Arc::new(handler));
        self
    }

    /// Gives failures caused by `E` the status `E` reports through [`HttpStatus`].
    ///
    /// The application searches each failure's source chain, so a wrapped `E`
    /// also matches. A status chosen explicitly when the [`Error`] was built is
    /// never replaced. Later registrations take precedence over earlier ones and
    /// over the framework's own statuses.
    pub fn error_status<E: HttpStatus>(mut self) -> Self {
        self.errors.register::<E>();
        self
    }

    /// Gives failures caused by `E` a fixed status.
    ///
    /// Use this for error types from other crates, which cannot implement
    /// [`HttpStatus`] here, such as a database driver's error that should
    /// respond with `503 Service Unavailable`. Matching and precedence follow
    /// [`Self::error_status`].
    pub fn map_error_status<E: StdError + 'static>(mut self, status: StatusCode) -> Self {
        self.errors.map::<E>(status);
        self
    }

    /// Loads config sections from `environment` instead of the process environment and `.env`.
    ///
    /// No `.env` file is read when an environment is given.
    pub fn environment(mut self, environment: Environment) -> Self {
        self.environment = Some(environment);
        self
    }

    /// Returns the environment given with [`Self::environment`], if any.
    pub(super) fn environment_ref(&self) -> Option<&Environment> {
        self.environment.as_ref()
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
    /// or the first shared service that fails to build. Shared services built
    /// before a failure are shut down first.
    pub async fn prepare(self) -> Result<Blueprint, Error> {
        let environment = match self.environment {
            Some(environment) => environment,
            None => process_environment()?,
        };
        let mut sections = Sections::new();
        sections.add::<AppConfig>();
        for provider in &self.providers {
            provider.config(&mut sections);
        }
        for host in &self.hooks.hosts {
            host.config(&mut sections);
        }
        for declare in self.sections {
            declare(&mut sections);
        }
        let config = Arc::new(Config::load(&sections, &environment)?);

        let mut pending: Vec<Pending> = Vec::new();
        {
            let mut registrar = Registrar::new(&config, &mut pending, "the configuration");
            for descriptor in config.descriptors() {
                registrar.push(descriptor);
            }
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
            self.errors,
        ))
    }
}

/// Reads the process environment with the base directory's `.env` file beneath it.
///
/// The base directory comes from `APP_BASE_PATH` in the process environment,
/// because `.env` can't name the directory it is read from.
pub(super) fn process_environment() -> Result<Environment, Error> {
    let process = Environment::process();
    let base = process
        .get("APP_BASE_PATH")
        .filter(|path| !path.trim().is_empty())
        .map_or_else(default_base_path, std::path::PathBuf::from);
    Ok(process.dotenv(base.join(".env"))?)
}
