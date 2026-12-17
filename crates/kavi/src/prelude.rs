//! The types and traits most controllers and middleware use, in one import.
//!
//! ```rust
//! use kavi::prelude::*;
//!
//! #[controller]
//! async fn show(request: &mut Request) -> Result<Json<u64>, Error> {
//!     let id = request.param::<u64>("id")?;
//!     Ok(Json(id))
//! }
//! ```

pub use crate::{
    Error, ErrorContext, OrAbort, abort, controller,
    dispatch::Next,
    http::{
        Created, Download, File, Html, IntoResponse, Json, JsonStream, Method, NoContent, Redirect, Request,
        RequestExt, Response, ResponseExt, StatusCode, Streamed, Text, header,
        input::{Input, UploadedFile},
        sse::EventStream,
    },
    middleware,
    routing::Router,
};

#[cfg(feature = "views")]
pub use crate::{
    head::Head,
    view::{IntoView, View, data, view},
};
