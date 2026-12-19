use crate::{
    Error, context,
    crypt::Encrypter,
    dispatch::Next,
    http::{Request, Response},
};

use super::{Decrypter, Defaults, Sealer, has_pending, send};

/// Which cookies [`encrypt_cookies`] leaves unencrypted.
#[derive(Clone, Debug, Default)]
#[must_use]
pub struct CookieOptions {
    except: Vec<String>,
}

impl CookieOptions {
    /// Starts from the default settings, which encrypt every cookie.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Leaves the cookies with these names unencrypted, such as one that
    /// JavaScript reads. Their values reach the browser as they are, so treat
    /// what comes back as untrusted input.
    pub fn except<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.except = self
            .except
            .iter()
            .cloned()
            .chain(names.into_iter().map(Into::into))
            .collect();
        self
    }
}

/// Encrypts the cookies that responses in its scope send, and decrypts the
/// cookies the browser sends back, except the ones the options name.
///
/// [`RequestExt::cookie`](crate::http::RequestExt::cookie) then returns the
/// decrypted value, and `None` for a value that fails to decrypt, such as
/// one a visitor changed. Each value is bound to its cookie's name, so it
/// can't be moved to another cookie. It encrypts with the application's
/// [`Encrypter`], which `APP_KEY` sets up; the application doesn't start
/// without it. The [`web`](crate::http::middleware::web) group starts with this middleware.
///
/// Only cookies queued inside it are encrypted: cookies that middleware
/// further out queue are sent as they are. The session and `XSRF-TOKEN`
/// cookies protect themselves and pass through unchanged. A cookie that
/// can't be encrypted or sent fails the request with a `500`.
#[crate::dispatch::middleware(crate = "crate")]
pub async fn encrypt_cookies(
    encrypter: &Encrypter,
    request: &mut Request,
    next: Next<'_>,
    options: &CookieOptions,
) -> Result<Response, Error> {
    // The injected `encrypter` keeps the startup check; the context holds a
    // handle to the same service, which costs a reference count.
    let handle = crate::service::<Encrypter>().await?;
    context::current()?.insert(Decrypter::new(handle, options.except.clone()));
    let mut response = next.run(request).await;
    if has_pending(&response) {
        let sealer = Sealer {
            encrypter: Some(encrypter),
            except: Some(&options.except),
        };
        send(&mut response, &Defaults::current().await, &sealer)?;
    }
    Ok(response)
}
