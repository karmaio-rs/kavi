use std::any::type_name;

use crate::{
    Error,
    config::{Config, Sections},
    logging::LogLayers,
    routing::Router,
};

use super::{Registrar, Services, value::LocalFuture};

/// A package's contribution to an application: its configuration, services, routes, and boot work.
///
/// The application runs every provider's hooks in order, framework first,
/// then packages in the order they were added, then the application's own:
///
/// 1. [`Self::config`] declares the config sections the package reads. Once
///    per process, before anything else.
/// 2. [`Self::register`] registers services. Once per process, after config
///    loads, so registration may read it.
/// 3. [`Self::routes`] adds routes and router middleware. On every worker.
/// 4. [`Self::boot`] runs on every worker after its worker services are built and
///    its router is checked, inside a context of its own.
///
/// A provider is shared by every worker, so it must be `Send + Sync`. Derive
/// it with `#[derive(Provider)]` to register a struct's fields as instances.
///
/// ```rust
/// use kavi::{Error, config::Sections, service::{Provider, Registrar, Services}};
///
/// # #[derive(kavi::config::Section)] struct MailConfig { #[env("MAIL_HOST")] host: String }
/// # struct Mailer;
/// # #[kavi::service::worker] async fn mailer(_: &MailConfig) -> Result<Mailer, Error> { Ok(Mailer) }
/// struct MailProvider;
///
/// impl Provider for MailProvider {
///     fn config(&self, sections: &mut Sections) {
///         sections.add::<MailConfig>();
///     }
///
///     fn register(&self, services: &mut Registrar<'_>) {
///         services.add(mailer());
///     }
///
///     async fn boot(&self, services: &Services) -> Result<(), Error> {
///         let _mailer = services.get::<Mailer>().await?;
///         Ok(())
///     }
/// }
/// ```
#[allow(async_fn_in_trait)]
pub trait Provider: Send + Sync + 'static {
    /// Declares the config sections this provider reads.
    fn config(&self, sections: &mut Sections) {
        let _ = sections;
    }

    /// Registers this provider's services.
    fn register(&self, services: &mut Registrar<'_>) {
        let _ = services;
    }

    /// Adds log layers, such as an error tracker's, alongside the configured channels.
    ///
    /// It runs once per process, when [`crate::foundation::Configuration::run`]
    /// installs logging, after config loads and before anything is
    /// registered. Applications embedding Kavi without `run` install their own
    /// subscriber, and this hook doesn't run.
    fn logging(&self, logging: &mut LogLayers, config: &Config) {
        let _ = (logging, config);
    }

    /// Configures views: a namespace for the views this package ships, data
    /// shared with every view, and template filters and functions.
    ///
    /// It runs once per process, after config loads, before the
    /// application's own [`with_views`](crate::foundation::Configuration::with_views).
    /// Available with the `views` feature.
    ///
    /// ```rust,ignore
    /// fn views(&self, views: &mut ViewConfig, _config: &Config) {
    ///     views.namespace("billing", kavi::embed!("resources/views"));
    /// }
    /// ```
    #[cfg(feature = "views")]
    fn views(&self, views: &mut crate::view::ViewConfig, config: &Config) {
        let _ = (views, config);
    }

    /// Sets the package's head metadata defaults, such as a `generator` tag.
    ///
    /// It runs once per process, after config loads, before the
    /// application's own [`with_head`](crate::foundation::Configuration::with_head),
    /// so the application's settings win. Available with the `views` feature.
    ///
    /// ```rust,ignore
    /// fn head(&self, head: &mut HeadConfig, _config: &Config) {
    ///     head.defaults(Head::new().meta("generator", "Billing"));
    /// }
    /// ```
    #[cfg(feature = "views")]
    fn head(&self, head: &mut crate::view::head::HeadConfig, config: &Config) {
        let _ = (head, config);
    }

    /// Adds this provider's routes to a worker's router, before the
    /// application's route files. A package's fallback is replaced by an
    /// application fallback for the same domain and prefix.
    ///
    /// # Errors
    /// Returns a failure that stops the worker's build.
    fn routes(&self, route: &mut Router) -> Result<(), Error> {
        let _ = route;
        Ok(())
    }

    /// Runs on each worker once its services are built.
    ///
    /// # Errors
    /// Returns a failure that stops startup.
    async fn boot(&self, services: &Services) -> Result<(), Error> {
        let _ = services;
        Ok(())
    }
}

/// A provider stored alongside providers of other types.
pub(crate) trait ErasedProvider: Send + Sync {
    fn name(&self) -> &'static str;
    fn config(&self, sections: &mut Sections);
    fn register(&self, services: &mut Registrar<'_>);
    fn logging(&self, logging: &mut LogLayers, config: &Config);
    #[cfg(feature = "views")]
    fn views(&self, views: &mut crate::view::ViewConfig, config: &Config);
    #[cfg(feature = "views")]
    fn head(&self, head: &mut crate::view::head::HeadConfig, config: &Config);
    fn routes(&self, router: &mut Router) -> Result<(), Error>;
    fn boot<'a>(&'a self, services: &'a Services) -> LocalFuture<'a, Result<(), Error>>;
}

impl<P: Provider> ErasedProvider for P {
    #[inline]
    fn name(&self) -> &'static str {
        type_name::<P>()
    }

    #[inline]
    fn config(&self, sections: &mut Sections) {
        Provider::config(self, sections);
    }

    #[inline]
    fn register(&self, services: &mut Registrar<'_>) {
        Provider::register(self, services);
    }

    #[inline]
    fn logging(&self, logging: &mut LogLayers, config: &Config) {
        Provider::logging(self, logging, config);
    }

    #[cfg(feature = "views")]
    #[inline]
    fn views(&self, views: &mut crate::view::ViewConfig, config: &Config) {
        Provider::views(self, views, config);
    }

    #[cfg(feature = "views")]
    #[inline]
    fn head(&self, head: &mut crate::view::head::HeadConfig, config: &Config) {
        Provider::head(self, head, config);
    }

    #[inline]
    fn routes(&self, router: &mut Router) -> Result<(), Error> {
        Provider::routes(self, router)
    }

    #[inline]
    fn boot<'a>(&'a self, services: &'a Services) -> LocalFuture<'a, Result<(), Error>> {
        Box::pin(Provider::boot(self, services))
    }
}
