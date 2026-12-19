use crate::{
    Error,
    dispatch::Next,
    http::{
        Method, Request, Response, StatusCode,
        body::DEFAULT_BODY_LIMIT,
        header::{CONTENT_LENGTH, HeaderName},
        input::{self, BodyFormat},
        multipart,
    },
};

/// The header [`method_override`] reads in Kavi's default stack.
pub const METHOD_OVERRIDE: HeaderName = HeaderName::from_static("x-http-method-override");

/// Lets a POST request ask to be routed as PUT, PATCH, or DELETE, which
/// HTML forms can't send.
///
/// A JavaScript client sends the header, [`METHOD_OVERRIDE`] in the default
/// stack. A form sends a hidden `_method` field:
///
/// ```html
/// <form method="POST" action="/posts/1">
///     <input type="hidden" name="_method" value="DELETE">
/// </form>
/// ```
///
/// The header wins over the field. Only a POST request changes, and only into
/// PUT, PATCH, or DELETE. A header with another value, or sent twice, fails
/// with a `400`; a field with another value, in any letter case, is ignored.
///
/// The field is read before routing. A URL-encoded body is loaded to read
/// it, and only when its `Content-Length` fits the body's ceiling, 2 MiB
/// unless an earlier [`body_limit`](super::body_limit) set another; the loaded
/// body is still checked against the route's own limit. A multipart body is
/// only peeked at, up to its first file and at most 16 KiB, and replayed in
/// full for the route, so put `_method` before the form's file inputs.
#[crate::dispatch::middleware(crate = "crate")]
pub async fn method_override(request: &mut Request, next: Next<'_>, header: &HeaderName) -> Result<Response, Error> {
    if request.method() == Method::POST
        && let Some(method) = requested_method(request, header).await?
    {
        *request.method_mut() = method;
    }
    Ok(next.run(request).await)
}

/// Returns the method a POST request asks for, from the header or the `_method` field.
async fn requested_method(request: &mut Request, header: &HeaderName) -> Result<Option<Method>, Error> {
    let mut values = request.headers().get_all(header).iter();
    if let Some(value) = values.next() {
        if values.next().is_some() {
            return Err(Error::status(StatusCode::BAD_REQUEST));
        }
        let method =
            Method::from_bytes(value.as_bytes()).map_err(|error| Error::with_status(StatusCode::BAD_REQUEST, error))?;
        if !overridable(&method) {
            return Err(Error::status(StatusCode::BAD_REQUEST));
        }
        return Ok(Some(method));
    }
    let field = match BodyFormat::of(request.headers()) {
        BodyFormat::UrlEncoded if fits_ceiling(request) => {
            input::load(request).await?.form_text("_method").map(str::to_owned)
        }
        BodyFormat::Multipart => {
            let headers = request.headers().clone();
            multipart::peek_field(request.body_mut(), &headers, "_method").await?
        }
        _ => None,
    };
    Ok(field
        .and_then(|field| Method::from_bytes(field.trim().to_ascii_uppercase().as_bytes()).ok())
        .filter(overridable))
}

/// Returns whether a request declares a length within its body's ceiling.
fn fits_ceiling(request: &Request) -> bool {
    let ceiling = request.body().ceiling().unwrap_or(DEFAULT_BODY_LIMIT);
    request
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|length| length.to_str().ok()?.parse::<u64>().ok())
        .is_some_and(|length| length <= ceiling as u64)
}

fn overridable(method: &Method) -> bool {
    matches!(*method, Method::PUT | Method::PATCH | Method::DELETE)
}
