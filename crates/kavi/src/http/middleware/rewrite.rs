use crate::{
    Error,
    dispatch::Next,
    http::{Method, Request, Response, StatusCode, header::HeaderName},
};

/// Removes trailing slashes before routing, preserving the root and query string.
///
/// This rewrites rather than redirects. Interior repeated slashes and encoded
/// path bytes are preserved. Register it on the application stack, before
/// route selection.
#[crate::dispatch::middleware(crate = "crate")]
pub async fn normalize_path(request: &mut Request, next: Next<'_>) -> Result<Response, Error> {
    normalize(request)?;
    Ok(next.run(request).await)
}

fn normalize(request: &mut Request) -> Result<(), Error> {
    let path = request.uri().path();
    let normalized = path.trim_end_matches('/');
    let normalized = if normalized.is_empty() { "/" } else { normalized };
    if path.starts_with('/') && normalized != path {
        let mut target = normalized.to_owned();
        if let Some(query) = request.uri().query() {
            target.push('?');
            target.push_str(query);
        }
        let mut parts = request.uri().clone().into_parts();
        parts.path_and_query = Some(target.parse().map_err(Error::internal)?);
        *request.uri_mut() = crate::http::Uri::from_parts(parts).map_err(Error::internal)?;
    }
    Ok(())
}

/// The header [`method_override`] reads in Kavi's default stack.
pub const METHOD_OVERRIDE: HeaderName = HeaderName::from_static("x-http-method-override");

/// Overrides POST routing from one explicit header, without reading the body.
///
/// Only PUT, PATCH, and DELETE are accepted. Other incoming methods are
/// unchanged. Ambiguous or invalid override values fail with 400. Browser
/// form-body overrides are excluded because they require bounded buffering and
/// replay. The default stack reads [`METHOD_OVERRIDE`].
#[crate::dispatch::middleware(crate = "crate")]
pub async fn method_override(request: &mut Request, next: Next<'_>, header: &HeaderName) -> Result<Response, Error> {
    if request.method() == Method::POST {
        let mut values = request.headers().get_all(header).iter();
        if let Some(value) = values.next() {
            if values.next().is_some() {
                return Err(Error::status(StatusCode::BAD_REQUEST));
            }
            let method = Method::from_bytes(value.as_bytes())
                .map_err(|error| Error::with_status(StatusCode::BAD_REQUEST, error))?;
            if !matches!(method, Method::PUT | Method::PATCH | Method::DELETE) {
                return Err(Error::status(StatusCode::BAD_REQUEST));
            }
            *request.method_mut() = method;
        }
    }
    Ok(next.run(request).await)
}
