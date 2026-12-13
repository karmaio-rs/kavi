//! Starting a request's session before it is handled and saving it afterward.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use http::{
    HeaderValue, Method,
    header::{COOKIE, SET_COOKIE, USER_AGENT},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::{
    ID_LENGTH, Saved, Session, SessionConfig, Write,
    drivers::{BackendKind, SessionBackend},
    store::Identity,
};
use crate::{
    Error,
    config::AppConfig,
    context,
    crypt::Encrypter,
    dispatch::Next,
    http::{Request, RequestExt, Response},
};

/// The longest cookie browsers keep, counting its name and value together.
const BROWSER_COOKIE_LIMIT: usize = 4096;

/// The longest `User-Agent` an [`Identity`] keeps, in characters.
const USER_AGENT_LENGTH: usize = 500;

/// What a stored session's encryption is bound to, so its payload can't be used as anything else.
const STORE_PURPOSE: &[u8] = b"kavi.session";

/// Starts the request's session before the request is handled, and saves it
/// once the response is ready, with the configured driver.
///
/// It reads the session ID, or with the `cookie` driver the whole session,
/// from the session cookie, and starts a new session when there is none or it
/// has expired. Read the session with
/// [`RequestExt::session`](crate::http::RequestExt::session).
///
/// For a routed `GET` request that isn't an `XMLHttpRequest` or a prefetch,
/// it records the URL as the session's previous URL. With a store, the
/// session config's lottery decides whether the request also removes expired
/// sessions, in the background.
///
/// The session is saved before the response body is sent, so changes made
/// while a streamed body is sent are lost. Browsers ignore cookies larger than
/// 4 KB: when the `cookie` driver's session is larger, the request fails in
/// debug mode and in tests, and elsewhere the failure is reported and the
/// browser keeps its previous session.
#[crate::dispatch::middleware(crate = "crate")]
pub async fn start_session(
    backend: &SessionBackend,
    config: &SessionConfig,
    app: &AppConfig,
    request: &mut Request,
    next: Next<'_>,
) -> Result<Response, Error> {
    let incoming = read_cookie(request, &config.cookie);
    let session = backend.start(incoming, config).await?;
    let context = context::current()?;
    context.insert(session.clone());

    let remember = *request.method() == Method::GET
        && context.route().is_some()
        && !request.ajax()
        && !request.prefetch();
    let current_url = remember.then(|| request.full_url()).flatten();
    let identity = identity(request);

    let mut response = next.run(request).await;

    if let Some(url) = current_url {
        session.set_previous_url(&url.to_string());
    }
    let value = backend.save(session.save(), identity, config, app).await?;
    let cookie = session_cookie(config, app, &config.cookie, &value, config.http_only)?;
    response.headers_mut().append(SET_COOKIE, cookie);
    Ok(response)
}

/// The session as the `cookie` driver keeps it.
#[derive(Serialize, Deserialize)]
struct CookiePayload {
    id: String,
    data: Map<String, Value>,
    /// When the session expires, in seconds since the Unix epoch.
    expires: u64,
}

impl SessionBackend {
    /// Starts the session from the incoming cookie's value.
    async fn start(&self, incoming: Option<String>, config: &SessionConfig) -> Result<Session, Error> {
        match &self.kind {
            BackendKind::Store(store) => {
                let stored = match incoming.filter(|id| is_valid_id(id)) {
                    Some(id) => store
                        .read(&id, config.lifetime)
                        .await?
                        .map(|payload| (id, payload)),
                    None => None,
                };
                Ok(match stored {
                    Some((id, payload)) => {
                        Session::start(id, decode(&payload, self.encrypter.as_ref()), Write::Existing)?
                    }
                    None => Session::start(new_id()?, Map::new(), Write::New)?,
                })
            }
            BackendKind::Cookie => {
                let payload = incoming
                    .zip(self.encrypter.as_ref())
                    .and_then(|(cookie, encrypter)| encrypter.open(config.cookie.as_bytes(), &cookie).ok())
                    .and_then(|plaintext| serde_json::from_slice::<CookiePayload>(&plaintext).ok())
                    .filter(|payload| payload.expires > now() && is_valid_id(&payload.id));
                Ok(match payload {
                    Some(payload) => Session::start(payload.id, payload.data, Write::New)?,
                    None => Session::start(new_id()?, Map::new(), Write::New)?,
                })
            }
        }
    }

    /// Saves the session and returns the session cookie's value.
    async fn save(
        &self,
        saved: Saved,
        identity: Identity,
        config: &SessionConfig,
        app: &AppConfig,
    ) -> Result<String, Error> {
        match &self.kind {
            BackendKind::Store(store) => {
                if let Some(old) = &saved.destroy {
                    store.destroy(old).await?;
                }
                let payload = encode(&saved.values, self.encrypter.as_ref())?;
                store
                    .write(&saved.id, payload, config.lifetime, &identity, saved.write)
                    .await?;
                if config.lottery.draw() {
                    let store = std::rc::Rc::clone(store);
                    let lifetime = config.lifetime;
                    crate::task::background(async move { store.collect_garbage(lifetime).await })?;
                }
                Ok(saved.id)
            }
            BackendKind::Cookie => {
                let encrypter = self
                    .encrypter
                    .as_ref()
                    .ok_or_else(|| Error::internal(crate::crypt::KeyError::Missing))?;
                let payload = CookiePayload {
                    id: saved.id,
                    data: saved.values,
                    expires: now().saturating_add(config.lifetime.as_secs()),
                };
                let value = encrypter.seal(config.cookie.as_bytes(), &serde_json::to_vec(&payload)?)?;
                let size = config.cookie.len() + 1 + value.len();
                if size > BROWSER_COOKIE_LIMIT {
                    let error = Error::internal(CookieTooLarge { size });
                    if app.debug || app.env.is_testing() {
                        return Err(error);
                    }
                    crate::report(error);
                }
                Ok(value)
            }
        }
    }
}

/// The `cookie` driver's encrypted session is larger than browsers keep.
#[derive(Clone, Copy, Debug, thiserror::Error)]
#[error(
    "the encrypted session cookie is {size} bytes, and browsers ignore cookies over 4096 bytes, so they won't keep \
     this session; store less in it, or choose another session driver"
)]
pub struct CookieTooLarge {
    size: usize,
}

/// Builds a `Set-Cookie` value with the session cookie's attributes.
pub(crate) fn session_cookie(
    config: &SessionConfig,
    app: &AppConfig,
    name: &str,
    value: &str,
    http_only: bool,
) -> Result<HeaderValue, Error> {
    let mut cookie = format!("{name}={value}; Path={}", config.path);
    if !config.expire_on_close {
        cookie.push_str(&format!("; Max-Age={}", config.lifetime.as_secs()));
    }
    if let Some(domain) = &config.domain {
        cookie.push_str(&format!("; Domain={domain}"));
    }
    if config.is_secure(app) {
        cookie.push_str("; Secure");
    }
    if http_only {
        cookie.push_str("; HttpOnly");
    }
    cookie.push_str("; SameSite=");
    cookie.push_str(&config.same_site.to_string());
    HeaderValue::from_str(&cookie).map_err(Error::internal)
}

/// Returns the value of the request cookie `name`, as the browser sent it.
pub(crate) fn read_cookie(request: &Request, name: &str) -> Option<String> {
    request
        .headers()
        .get_all(COOKIE)
        .into_iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(|header| header.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.trim_matches('"').to_owned())
}

fn identity(request: &Request) -> Identity {
    let user_agent = request.headers().get(USER_AGENT).map(|value| {
        String::from_utf8_lossy(value.as_bytes())
            .chars()
            .take(USER_AGENT_LENGTH)
            .collect()
    });
    Identity {
        ip_address: request.ip(),
        user_agent,
        user_id: None,
    }
}

/// Decodes a stored payload, starting an empty session when it can't be read.
fn decode(payload: &str, encrypter: Option<&Encrypter>) -> Map<String, Value> {
    let json = match encrypter {
        Some(encrypter) => match encrypter.open(STORE_PURPOSE, payload) {
            Ok(json) => json,
            Err(_) => return Map::new(),
        },
        None => payload.as_bytes().to_vec(),
    };
    serde_json::from_slice(&json).unwrap_or_default()
}

fn encode(values: &Map<String, Value>, encrypter: Option<&Encrypter>) -> Result<String, Error> {
    let json = serde_json::to_vec(values)?;
    match encrypter {
        Some(encrypter) => Ok(encrypter.seal(STORE_PURPOSE, &json)?),
        None => Ok(String::from_utf8(json).map_err(Error::internal)?),
    }
}

fn new_id() -> Result<String, Error> {
    Ok(crate::crypt::random_alphanumeric(ID_LENGTH)?)
}

/// Returns whether `id` is one this framework could have made: 40 ASCII letters and digits.
fn is_valid_id(id: &str) -> bool {
    id.len() == ID_LENGTH && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}
