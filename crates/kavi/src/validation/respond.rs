//! Responding to input that failed validation.

use crate::{
    Error,
    http::{Request, Response, input::InvalidInput},
};

/// The form the request's last `parse` read, from `#[input(form = "..")]`.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(not(feature = "session"), allow(dead_code))]
pub(crate) struct ReadForm(pub(crate) Option<&'static str>);

/// Records the form a request was read as, so its errors are flashed under it.
pub(crate) fn record_form(form: Option<&'static str>) {
    if let Ok(context) = crate::context::current() {
        context.insert(ReadForm(form));
    }
}

/// The session key flashed errors are kept under.
#[cfg(feature = "session")]
pub(crate) const ERRORS: &str = "_errors";

/// Turns failed validation into a redirect back to the form, for a browser
/// with a session.
///
/// It returns a redirect back to the previous page, flashing the errors and
/// the request's input to the session, when all of these hold:
///
/// - the error is [`InvalidInput`] with a `422` status, which reading a form
///   or JSON body returns;
/// - the request has a session, started by
///   [`start_session`](crate::http::session::start_session);
/// - the request doesn't [expect JSON](crate::http::RequestExt::expects_json).
///
/// It returns `None` otherwise, and the error renders as usual: an API
/// client gets the `422` JSON body. The errors are flashed under the form
/// the request was read as, from `#[input(form = "..")]`, so a page with two
/// forms shows each its own errors through
/// [`Session::errors`](crate::http::session::Session::errors).
///
/// The default error handler calls it. An application's own handler that
/// replaces [`render`](crate::error::ErrorHandler::render) calls it to
/// keep the behavior:
///
/// ```rust,ignore
/// fn render(&self, error: Error, request: &Request) -> Response {
///     kavi::validation::respond(&error, request).unwrap_or_else(|| error.into_response())
/// }
/// ```
#[must_use]
pub fn respond(error: &Error, request: &Request) -> Option<Response> {
    let errors = error.downcast_ref::<InvalidInput>()?;
    if error.status_code() != http::StatusCode::UNPROCESSABLE_ENTITY {
        return None;
    }
    redirect(errors, request)
}

#[cfg(feature = "session")]
fn redirect(errors: &InvalidInput, request: &Request) -> Option<Response> {
    use crate::http::{IntoResponse, Redirect, RequestExt};

    crate::http::session::Session::current()?;
    if request.expects_json() {
        return None;
    }
    let form = errors.form().or_else(|| {
        crate::context::current()
            .ok()
            .and_then(|context| context.get::<ReadForm>())
            .and_then(|read| read.0)
    });
    let flashed = crate::validation::FlashedErrors {
        form: form.map(str::to_owned),
        errors: errors.clone(),
    };
    Some(Redirect::back().with(ERRORS, flashed).with_input().into_response())
}

#[cfg(not(feature = "session"))]
fn redirect(_: &InvalidInput, _: &Request) -> Option<Response> {
    None
}
