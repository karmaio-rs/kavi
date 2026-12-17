//! Route-model binding: finding the record a route parameter names, such as
//! the post in `/posts/{post}`.

use std::{any::type_name, ops::Deref, rc::Rc};

use serde::{Deserialize, de::DeserializeOwned};

use super::{CurrentRoute, ScopedBindings};
use crate::{
    Error,
    context::{self, Context},
    http::{
        Request,
        extract::{FromRequestHead, ParamError},
    },
    support::serde::{ErrorKind, Scalar},
};

/// A record that a route parameter names, such as the post in `/posts/{post}`.
///
/// Implement it to take the record as a controller argument with [`Bound`],
/// or to find it with [`crate::http::RequestExt::model`]. The ORM implements
/// it for its models; for other types, implement it yourself:
///
/// ```rust
/// use kavi::{Error, routing::RouteModel};
///
/// pub struct Post {
///     pub id: u64,
///     pub title: String,
/// }
///
/// impl RouteModel for Post {
///     const PARAMETER: &'static str = "post";
///     type Key = u64;
///
///     async fn find(id: u64) -> Result<Option<Self>, Error> {
///         Ok((id == 1).then(|| Post { id, title: "Hello".to_owned() }))
///     }
/// }
/// ```
///
/// A request finds each record once: every [`Bound`] and `model` call for it
/// shares the record whichever runs first finds. Records are worker-local and
/// need not be `Send`, `Sync`, or `Clone`.
#[allow(async_fn_in_trait)]
pub trait RouteModel: Sized + 'static {
    /// The route parameter that names the record, such as `"post"`.
    const PARAMETER: &'static str;

    /// The type of the parameter's value, such as `u64` or `String`.
    type Key: DeserializeOwned;

    /// Returns the record with this key, or `None` when there is none.
    ///
    /// # Errors
    /// Returns an error when the record can't be looked up, such as when the
    /// database is unavailable.
    async fn find(key: Self::Key) -> Result<Option<Self>, Error>;

    /// Returns the record that `parameter` names among the records its
    /// `parents` name, which are the parameters before it when the route
    /// scopes the binding.
    ///
    /// By default, this parses the key and calls [`Self::find`], ignoring
    /// parents. A model the ORM implements finds the record by the field the
    /// route names, as `{post:slug}` does, and through its parents'
    /// relationships.
    ///
    /// # Errors
    /// Returns a `404` when the key doesn't parse, and an error when the route
    /// names a field this type can't be found by.
    #[doc(hidden)]
    async fn __find_in_route(parameter: &BindingParam, parents: &[BindingParam]) -> Result<Option<Self>, Error> {
        let _ = parents;
        if let Some(field) = &parameter.field {
            return Err(Error::internal(BindingError::UnsupportedField {
                model: type_name::<Self>(),
                field: field.clone(),
            }));
        }
        let key = Self::Key::deserialize(Scalar(&parameter.value)).map_err(|error| match error.kind() {
            ErrorKind::Value => Error::from(ParamError::Invalid {
                name: parameter.name.clone(),
                message: error.to_string(),
            }),
            ErrorKind::Shape => Error::from(ParamError::Mismatch {
                name: parameter.name.clone(),
                ty: type_name::<Self::Key>(),
                message: error.to_string(),
            }),
        })?;
        Self::find(key).await
    }
}

/// A route parameter as route-model binding sees it.
#[doc(hidden)]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BindingParam {
    /// The parameter's name, such as `post`.
    pub name: String,
    /// The decoded value from the request.
    pub value: String,
    /// The field the route finds the record by, as `slug` in `{post:slug}`.
    pub field: Option<String>,
}

/// Route-model binding failures that are mistakes in the code.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BindingError {
    /// The request has no route, so no parameter names a record.
    #[error("`{model}` can only be bound on a routed request")]
    Unrouted {
        /// The model's type.
        model: &'static str,
    },
    /// The route has no parameter the model names.
    #[error("the route has no `{parameter}` parameter for `{model}`")]
    MissingParameter {
        /// The model's type.
        model: &'static str,
        /// The parameter the model names.
        parameter: &'static str,
    },
    /// The route names a field the model can't be found by.
    #[error(
        "`{model}` can't be found by `{field}`: only a model the ORM implements is found by the field a route names, as in `{{post:slug}}`"
    )]
    UnsupportedField {
        /// The model's type.
        model: &'static str,
        /// The field the route names.
        field: String,
    },
}

/// A controller argument holding the record named by the route's
/// [`RouteModel::PARAMETER`]. It dereferences to the record.
///
/// A key that doesn't parse, or names no record, responds with a `404`. An
/// error from [`RouteModel::find`] becomes the response.
#[derive(Debug)]
pub struct Bound<T>(pub Rc<T>);

impl<T> Deref for Bound<T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<'r, 'o, T: RouteModel, O: ?Sized> FromRequestHead<'r, 'o, O> for Bound<T> {
    type Error = Error;

    #[inline]
    async fn from_head(_: &'r Request, _: &'o O) -> Result<Self, Self::Error> {
        find::<T>().await.map(Bound)
    }
}

/// Finds the current request's record for `T`, once per request.
///
/// # Errors
/// Returns a `404` when the key doesn't parse or names no record, the error
/// from [`RouteModel::find`], or an error when the request has no route or the
/// route has no parameter for `T`.
pub(crate) async fn find<T: RouteModel>() -> Result<Rc<T>, Error> {
    let context = context::current()?;
    let (parameter, parents) = locate::<T>(&context)?;
    context
        .once_for::<T, Error, _>(parameter.clone(), async || {
            T::__find_in_route(&parameter, &parents)
                .await?
                .ok_or_else(Error::not_found)
        })
        .await
}

/// The parameter that names `T`'s record, and the parents it is scoped to.
fn locate<T: RouteModel>(context: &Context) -> Result<(BindingParam, Vec<BindingParam>), Error> {
    let model = type_name::<T>();
    let route = context
        .route()
        .ok_or_else(|| Error::internal(BindingError::Unrouted { model }))?;
    let mut parameters = parameters(&route);
    let position = parameters
        .iter()
        .position(|parameter| parameter.name == T::PARAMETER)
        .ok_or_else(|| {
            Error::internal(BindingError::MissingParameter {
                model,
                parameter: T::PARAMETER,
            })
        })?;
    let parameter = parameters.remove(position);
    parameters.truncate(position);
    let scoped = match route.info().scoped_bindings() {
        ScopedBindings::All => true,
        ScopedBindings::CustomKeys => parameter.field.is_some(),
        ScopedBindings::None => false,
    };
    if !scoped {
        parameters.clear();
    }
    Ok((parameter, parameters))
}

/// The route's parameters with the fields their captures name.
fn parameters(route: &CurrentRoute<'_>) -> Vec<BindingParam> {
    let info = route.info();
    let fields = info
        .domain()
        .into_iter()
        .flat_map(|domain| &domain.captures)
        .chain(&info.pattern().captures)
        .map(|capture| capture.field.clone());
    route
        .params()
        .zip(fields)
        .map(|((name, value), field)| BindingParam {
            name: name.to_owned(),
            value: value.to_owned(),
            field,
        })
        .collect()
}
