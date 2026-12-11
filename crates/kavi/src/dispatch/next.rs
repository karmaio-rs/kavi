use crate::{
    Error,
    foundation::Errors,
    http::{Request, Response},
};

use super::{ErasedController, ErasedMiddleware};

/// The remaining middleware chain and its selected terminal call or failure.
///
/// Each middleware borrows the request, invokes the consuming continuation at
/// most once, and resumes when downstream produces an owned response. The
/// request is available again after that await completes. Returning without
/// calling run short-circuits the remainder.
///
/// A downstream [`Error`] never escapes [`Self::run`]: the application's
/// [`crate::ErrorHandler`] reports and renders it first, so the awaiting
/// middleware receives an ordinary response.
///
/// Next stores only execution structure. Application services are bound to the
/// registered handlers; request metadata remains on the borrowed request.
pub struct Next<'a> {
    middleware: &'a [Box<dyn ErasedMiddleware>],
    chain: &'a [usize],
    terminal: Terminal<'a>,
    errors: &'a Errors,
}

pub(crate) enum Terminal<'a> {
    Controller(&'a dyn ErasedController),
    /// A framework rejection, such as an unmatched path or a disallowed method.
    Error(Box<Error>),
}

impl<'a> Next<'a> {
    pub(crate) fn new(
        middleware: &'a [Box<dyn ErasedMiddleware>],
        chain: &'a [usize],
        terminal: Terminal<'a>,
        errors: &'a Errors,
    ) -> Self {
        Self {
            middleware,
            chain,
            terminal,
            errors,
        }
    }

    /// Executes the remainder once with a temporary mutable request borrow.
    ///
    /// Returns a response for every completed call. A failure from the next
    /// middleware, the controller, or a framework rejection is reported and
    /// rendered by the application's error handler before it is returned.
    /// Response body transmission occurs later under the serving connection's
    /// ownership.
    pub async fn run(mut self, request: &mut Request) -> Response {
        let errors = self.errors;
        let outcome = if let Some((&id, remaining)) = self.chain.split_first() {
            let middleware = self.middleware;
            self.chain = remaining;
            middleware[id].call(request, self).await
        } else {
            match self.terminal {
                Terminal::Controller(controller) => controller.call(request).await,
                Terminal::Error(error) => Err(*error),
            }
        };
        outcome.unwrap_or_else(|error| errors.respond(error, request))
    }
}
