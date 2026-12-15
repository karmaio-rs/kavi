//! Data a response flashes to the session, applied where the response is returned.

use serde_json::{Map, Value};

use super::{NoSession, OLD_INPUT, Session, path};
use crate::{Error, context, http::Response};

/// Values a response flashes to the session for the next request.
///
/// `Redirect::with` and `ResponseExt::with` attach it, and the controller or
/// middleware boundary flashes it to the request's session.
#[derive(Clone, Debug, Default)]
pub(crate) struct Flash(pub(crate) Vec<(String, Value)>);

/// Asks the boundary to flash the request's loaded body as old input.
#[derive(Clone, Copy, Debug)]
pub(crate) struct FlashInput;

/// Flashes what the response carries to the request's session.
///
/// # Errors
/// Returns a `500` with a [`NoSession`] source when the response flashes
/// something and the request has no session, or its session was already
/// saved, as when middleware outside `start_session` returns the response.
pub(crate) fn complete(response: &mut Response) -> Result<(), Error> {
    let flash = response.extensions_mut().remove::<Flash>();
    let input = response.extensions_mut().remove::<FlashInput>().is_some();
    if flash.is_none() && !input {
        return Ok(());
    }
    let session = Session::current().ok_or_else(|| Error::internal(NoSession))?;
    for (key, value) in flash.map(|flash| flash.0).unwrap_or_default() {
        session.flash(&key, value)?;
    }
    if input && let Some(old) = old_input() {
        session.flash(OLD_INPUT, Value::Object(old))?;
    }
    Ok(())
}

/// Returns the request's loaded body as old input, without the fields that are never flashed.
fn old_input() -> Option<Map<String, Value>> {
    let mut input = crate::http::input::loaded()?.old_input()?;
    for name in crate::http::middleware::PASSWORDS {
        input.remove(name);
    }
    if let Some(context) = context::installed() {
        for field in context.app().errors.dont_flash() {
            path::forget(&mut input, field);
        }
    }
    Some(input)
}
