use super::{Middleware, MiddlewareFactory, defer_middleware};

/// A value that registers one or more middleware, in order.
///
/// Implemented for every [`Middleware`], for [`MiddlewareGroup`], and for
/// tuples of up to twelve of them, so `.middleware((authenticate, verified))`
/// registers both. Router and stack methods accept any of these.
pub trait IntoMiddleware {
    /// Collects the middleware this value registers.
    #[track_caller]
    fn into_group(self) -> MiddlewareGroup;
}

/// An ordered bundle of middleware, registered like a single one.
///
/// ```rust
/// use kavi::dispatch::MiddlewareGroup;
/// use kavi::http::middleware::{METHOD_OVERRIDE, method_override, request_id, RequestIdOptions};
///
/// pub fn edge() -> MiddlewareGroup {
///     MiddlewareGroup::new()
///         .with(request_id(RequestIdOptions::default()))
///         .with(method_override(METHOD_OVERRIDE))
/// }
/// ```
///
/// A group has no type of its own to exclude or replace; target the
/// middleware inside it instead.
#[derive(Default)]
#[must_use]
pub struct MiddlewareGroup {
    entries: Vec<MiddlewareFactory>,
}

impl MiddlewareGroup {
    /// Creates an empty group.
    #[inline]
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends middleware, or the members of another group, in order.
    #[track_caller]
    pub fn with(mut self, middleware: impl IntoMiddleware) -> Self {
        self.entries.extend(middleware.into_group().entries);
        self
    }

    pub(crate) fn into_entries(self) -> Vec<MiddlewareFactory> {
        self.entries
    }
}

impl<M: Middleware> IntoMiddleware for M {
    #[inline]
    #[track_caller]
    fn into_group(self) -> MiddlewareGroup {
        MiddlewareGroup {
            entries: vec![defer_middleware(self)],
        }
    }
}

impl IntoMiddleware for MiddlewareGroup {
    #[inline]
    fn into_group(self) -> MiddlewareGroup {
        self
    }
}

macro_rules! tuples {
    ($($name:ident),+) => {
        impl<$($name: IntoMiddleware),+> IntoMiddleware for ($($name,)+) {
            #[track_caller]
            fn into_group(self) -> MiddlewareGroup {
                #[allow(non_snake_case)]
                let ($($name,)+) = self;
                MiddlewareGroup::new()$(.with($name))+
            }
        }
    };
}

tuples!(A);
tuples!(A, B);
tuples!(A, B, C);
tuples!(A, B, C, D);
tuples!(A, B, C, D, E);
tuples!(A, B, C, D, E, F);
tuples!(A, B, C, D, E, F, G);
tuples!(A, B, C, D, E, F, G, H);
tuples!(A, B, C, D, E, F, G, H, I);
tuples!(A, B, C, D, E, F, G, H, I, J);
tuples!(A, B, C, D, E, F, G, H, I, J, K);
tuples!(A, B, C, D, E, F, G, H, I, J, K, L);
