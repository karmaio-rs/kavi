use crate::{
    Error,
    error::ErrorConfig,
    http::{Request, Response},
};

use super::{ErasedController, ErasedMiddleware};

/// The remaining middleware chain and its selected terminal call or failure.
///
/// Each middleware borrows the request, invokes the consuming continuation at
/// most once, and resumes when downstream produces an outcome. The request is
/// available again after that await completes. Returning without calling it
/// short-circuits the remainder.
///
/// Next stores only execution structure. Services are bound to the registered
/// handlers; request metadata remains on the borrowed request.
pub struct Next<'a> {
    middleware: &'a [Box<dyn ErasedMiddleware>],
    chain: &'a [usize],
    terminal: Terminal<'a>,
    errors: &'a ErrorConfig,
}

pub(crate) enum Terminal<'a> {
    Controller(&'a dyn ErasedController),
    /// A response the framework produces itself, such as an automatic `OPTIONS` answer.
    Response(Box<Response>),
    /// A framework rejection, such as an unmatched path or a disallowed method.
    Error(Box<Error>),
}

impl<'a> Next<'a> {
    pub(crate) fn new(
        middleware: &'a [Box<dyn ErasedMiddleware>],
        chain: &'a [usize],
        terminal: Terminal<'a>,
        errors: &'a ErrorConfig,
    ) -> Self {
        Self {
            middleware,
            chain,
            terminal,
            errors,
        }
    }

    /// Runs the remainder and returns its response, rendering any failure.
    ///
    /// A failure from downstream middleware, the controller, or a framework
    /// rejection is reported and rendered by the application's error handler
    /// here, so the caller always receives a response. Response body
    /// transmission occurs later under the serving connection's ownership.
    pub async fn run(self, request: &mut Request) -> Response {
        let errors = self.errors;
        match self.try_run(request).await {
            Ok(response) => response,
            Err(error) => {
                // A rendered failure may flash to the session or redirect
                // back, so it's completed while an enclosing middleware, such
                // as the one saving the session, can still see it.
                let response = errors.respond(error, request);
                match crate::http::response::complete(Ok(response), request).await {
                    Ok(response) => response,
                    Err(error) => errors.respond(error, request),
                }
            }
        }
    }

    /// Runs the remainder and returns its typed failure without rendering it.
    ///
    /// Use this to act on a failure, such as rolling back a transaction or
    /// turning one error into a response. A failure is reported only where it
    /// is finally rendered: returning it renders it further out, while one the
    /// middleware turns into a response is never reported.
    ///
    /// # Errors
    /// Returns the failure of downstream middleware, the controller, or a
    /// framework rejection.
    pub async fn try_run(mut self, request: &mut Request) -> Result<Response, Error> {
        if let Some((&id, remaining)) = self.chain.split_first() {
            let middleware = self.middleware;
            self.chain = remaining;
            return middleware[id].call(request, self).await;
        }
        match self.terminal {
            Terminal::Controller(controller) => controller.call(request).await,
            Terminal::Response(response) => Ok(*response),
            Terminal::Error(error) => Err(*error),
        }
    }
}
