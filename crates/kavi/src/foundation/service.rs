//! The contract between Vakya connection drivers and an application.
//!
//! Kavi owns no listeners. Whatever accepts connections (Kavi's optional
//! bundled server, a TLS terminator, a gateway, or a test harness) drives each
//! one with a Vakya connection driver and hands it the application's
//! [`ConnectionService`]:
//!
//! ```rust,ignore
//! let info = ConnectionInfo::tcp(stream.peer_addr()?, stream.local_addr()?);
//! vakya::server::conn::http1::Builder::new()
//!     .serve_connection(stream, application.http_service(info))
//!     .await?;
//! ```
//!
//! The embedder owns accepting, connection limits, transport timeouts, TLS,
//! and an accurate [`ConnectionInfo`]. The application owns everything about
//! each exchange: the request's context, body limits through middleware,
//! abort-safe request bodies, error rendering, and `HEAD` responses.
//!
//! An [`Application`] never leaves its worker, so build one per runtime thread
//! from the shared [`super::Blueprint`] and serve that worker's connections
//! with it.

use bytes::Bytes;
use std::{convert::Infallible, rc::Rc};

use crate::{
    Application,
    http::{
        Body, ConnectionInfo, RequestContext,
        body::{Frame, HttpBody, IncomingAbort, SizeHint, TrailerHint},
    },
};

use super::application::HeadRepresentation;

impl Application {
    /// Returns a Vakya [`HttpService`](vakya::server::HttpService) for one connection.
    ///
    /// Pass it to any Vakya connection driver, such as
    /// `vakya::server::conn::http1::Builder::serve_connection`. `info` must
    /// describe the actual transport; every request on the connection carries
    /// it. Each request runs through [`Self::handle`] with Vakya's
    /// [`RequestContext`] kept in the request's context, where
    /// [`crate::context::Context::take_request_context`] reaches it.
    pub fn http_service(self: &Rc<Self>, info: ConnectionInfo) -> ConnectionService {
        ConnectionService {
            application: Rc::clone(self),
            info,
        }
    }
}

/// An application serving one connection, created by [`Application::http_service`].
///
/// It implements Vakya's [`HttpService`](vakya::server::HttpService). It holds
/// the worker's application, so it is neither `Send` nor `Sync`.
pub struct ConnectionService {
    application: Rc<Application>,
    info: ConnectionInfo,
}

impl vakya::server::HttpService for ConnectionService {
    type ResBody = ConnectionBody;
    type Error = Infallible;

    async fn call(
        &self,
        request: vakya::Request<vakya::body::Incoming>,
        connection: RequestContext,
    ) -> Result<vakya::Response<ConnectionBody>, Infallible> {
        let head = request.method() == http::Method::HEAD;
        let (parts, incoming) = request.into_parts();
        let control = IncomingAbort::default();
        let body = Body::from_incoming(incoming, control.clone());
        let mut request = http::Request::from_parts(parts, body);
        request.extensions_mut().insert(self.info.clone());
        request.extensions_mut().insert(control);
        let response = self.application.respond(request, Some(connection)).await;
        let representation = if head {
            response.extensions().get::<HeadRepresentation>().copied()
        } else {
            None
        };
        Ok(response.map(|body| ConnectionBody { body, representation }))
    }
}

/// The body of a response sent by a [`ConnectionService`].
///
/// It carries the representation hints of a `HEAD` response, whose payload
/// was removed, so the connection driver still sends the right framing
/// headers. Vakya's metadata-only `HEAD` path never polls it.
pub struct ConnectionBody {
    body: Body,
    representation: Option<HeadRepresentation>,
}

impl HttpBody for ConnectionBody {
    type Data = Bytes;
    type Error = vakya::error::Error;

    async fn next_frame(&mut self) -> Result<Option<Frame<Bytes>>, Self::Error> {
        self.body.next_frame().await
    }

    fn size_hint(&self) -> SizeHint {
        self.representation
            .map_or_else(|| self.body.size_hint(), |value| value.size)
    }

    fn trailer_hint(&self) -> TrailerHint {
        self.representation
            .map_or_else(|| self.body.trailer_hint(), |value| value.trailers)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn recycle(&mut self, data: Bytes) {
        self.body.recycle(data);
    }
}
