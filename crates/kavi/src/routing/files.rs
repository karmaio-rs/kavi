//! The application's route files, registered with
//! [`crate::foundation::Configuration::with_routing`].

use super::{Router, pattern::join};
use crate::{
    Error,
    dispatch::{IntoMiddleware, MiddlewareGroup},
    http::Request,
};

/// A route file: a function that registers routes, such as `web::routes`.
type FileRoutes = Box<dyn FnOnce(&mut Router)>;

/// The route file a route was declared in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RouteFile {
    /// The `web` file, wrapped in the `web` middleware group.
    Web,
    /// The `api` file, wrapped in the `api` middleware group and prefix.
    Api,
}

/// The application's route files, which
/// [`crate::foundation::Configuration::with_routing`] passes to its closure.
///
/// ```rust,no_run
/// use kavi::{Application, routing::Router};
///
/// mod web {
///     pub fn routes(route: &mut kavi::routing::Router) {}
/// }
/// mod api {
///     pub fn routes(route: &mut kavi::routing::Router) {}
/// }
///
/// # async fn configure() -> Result<(), kavi::Error> {
/// let blueprint = Application::configure()
///     .with_routing(|routing, _config| {
///         routing.web(web::routes).api(api::routes);
///         Ok(())
///     })
///     .prepare()
///     .await?;
/// # Ok(())
/// # }
/// ```
///
/// Each worker runs the closure, so the route files and middleware groups are
/// built on every worker and need not be `Send`.
pub struct Routing {
    web: Vec<FileRoutes>,
    api: Vec<FileRoutes>,
    plain: Vec<FileRoutes>,
    web_middleware: MiddlewareGroup,
    api_middleware: MiddlewareGroup,
    api_prefix: String,
}

impl Default for Routing {
    fn default() -> Self {
        Self {
            web: Vec::new(),
            api: Vec::new(),
            plain: Vec::new(),
            web_middleware: MiddlewareGroup::new(),
            api_middleware: MiddlewareGroup::new(),
            api_prefix: "/api".to_owned(),
        }
    }
}

impl Routing {
    /// Registers web routes, such as pages and forms, which run within the
    /// `web` middleware group.
    pub fn web(&mut self, routes: impl FnOnce(&mut Router) + 'static) -> &mut Self {
        self.web.push(Box::new(routes));
        self
    }

    /// Registers API routes, which are prefixed with `/api` and run within the
    /// `api` middleware group.
    ///
    /// A `GET` or `HEAD` request under the prefix that matches no route gets
    /// a `404` from the error handler, rather than reaching a web fallback. A
    /// fallback in an API route file replaces it.
    pub fn api(&mut self, routes: impl FnOnce(&mut Router) + 'static) -> &mut Self {
        self.api.push(Box::new(routes));
        self
    }

    /// Registers routes without a middleware group or prefix.
    pub fn routes(&mut self, routes: impl FnOnce(&mut Router) + 'static) -> &mut Self {
        self.plain.push(Box::new(routes));
        self
    }

    /// Adds middleware to the `web` group, which wraps every web route.
    #[track_caller]
    pub fn web_middleware(&mut self, middleware: impl IntoMiddleware) -> &mut Self {
        self.web_middleware = std::mem::take(&mut self.web_middleware).with(middleware);
        self
    }

    /// Adds middleware to the `api` group, which wraps every API route.
    #[track_caller]
    pub fn api_middleware(&mut self, middleware: impl IntoMiddleware) -> &mut Self {
        self.api_middleware = std::mem::take(&mut self.api_middleware).with(middleware);
        self
    }

    /// Changes the prefix of API routes. The default prefix is `/api`.
    pub fn api_prefix(&mut self, prefix: &str) -> &mut Self {
        self.api_prefix = join("", prefix);
        self
    }

    /// Registers the route files on a worker's router.
    ///
    /// Each kind of file shares one instance of its middleware group.
    pub(crate) fn register(self, router: &mut Router) {
        let Self {
            web,
            api,
            plain,
            web_middleware,
            api_middleware,
            api_prefix,
        } = self;
        if !web.is_empty() {
            router.middleware(web_middleware).file(RouteFile::Web).group(|route| {
                for file in web {
                    file(route);
                }
            });
        }
        if !api.is_empty() {
            router
                .prefix(&api_prefix)
                .middleware(api_middleware)
                .file(RouteFile::Api)
                .group(|route| {
                    // A later fallback for the same prefix replaces this one.
                    route.fallback(api_not_found);
                    for file in api {
                        file(route);
                    }
                });
        }
        for file in plain {
            file(router);
        }
    }
}

impl std::fmt::Debug for Routing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Routing")
            .field("web", &self.web.len())
            .field("api", &self.api.len())
            .field("routes", &self.plain.len())
            .field("api_prefix", &self.api_prefix)
            .finish_non_exhaustive()
    }
}

/// Answers an unmatched path under the API prefix with a `404`.
#[crate::dispatch::controller(crate = "crate")]
async fn api_not_found(_request: &mut Request) -> Result<(), Error> {
    Err(Error::not_found())
}
