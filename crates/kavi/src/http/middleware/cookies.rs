use crate::{
    Error,
    dispatch::{Middleware, Next},
    http::{
        Request, Response,
        cookies::{self, Processor},
    },
    services::{Dependencies, Requirement},
};

/// Emits queued response cookies for one scope.
///
/// The [`crate::http::cookies::Processor`] comes from the application's
/// services, so register one, for example with
/// `services.instance(Processor::from(config))`. The application reports a
/// missing processor when it is built. Register this outside every component
/// that queues cookies in the scope. Nested registration emits once: the inner
/// middleware consumes the queue, and the outer one finds nothing left. An
/// invalid generated header discards that queue and returns an empty 500.
///
/// Handlers obtain a [`crate::http::cookies::CookieJar`] through
/// [`crate::http::RequestExt::cookies`].
#[derive(Clone, Copy, Debug, Default)]
pub struct CookieMiddleware;

impl Middleware for CookieMiddleware {
    const REQUIREMENTS: &'static [Requirement] = &[Requirement::of::<Processor>()];

    async fn handle(
        &self,
        request: &mut Request,
        next: Next<'_>,
        dependencies: Dependencies<'_>,
    ) -> Result<Response, Error> {
        let processor = dependencies.injector(request).get::<Processor>(0).await?;
        cookies::mark_enabled(request);
        let mut response = next.run(request).await;
        if let Err(error) = cookies::emit_cookies(&mut response, &processor) {
            return Err(Error::internal(error));
        }
        Ok(response)
    }
}
