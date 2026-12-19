//! Handlers, resource routes, service factories, configuration sections, and handler adapters for Kavi.

#![forbid(unsafe_code)]

use proc_macro::TokenStream;
use syn::{DeriveInput, ItemFn, parse_macro_input};

mod attributes;
mod cookie;
mod generics;
mod handler;
mod http_status;
mod input;
mod provider;
mod resource;
mod section;
mod service;
mod view;

/// Implements `kavi::service::Provider`, registering each field as an instance.
///
/// Every field is cloned into the application's services when they are
/// registered, so field types must be `Clone + Send + Sync + 'static`, and are
/// then injected as `&T`. Skip a field with `#[provider(skip)]`. Fields may be
/// conditionally compiled. `#[provider(crate = "framework_alias")]` supports a
/// renamed Kavi crate. Implement `kavi::service::Provider` by hand to register
/// factories, routes, or boot work.
#[proc_macro_derive(Provider, attributes(provider))]
pub fn derive_provider(input: TokenStream) -> TokenStream {
    provider::expand(parse_macro_input!(input as DeriveInput))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Declares a service built once per worker, eagerly at startup.
///
/// The function's parameters are its dependencies: `&T` borrows a registered
/// service for the call, and `#[dependency(clone)] value: T` clones one. It may
/// be async, and returns the service or a `Result` holding it whose error
/// converts into `kavi::Error`. The function's name becomes a factory to
/// register: `services.add(stripe())`. The factory's `call` method invokes the
/// original function directly with explicit arguments.
///
/// Options: `lazy` builds on first use instead of at startup; `shutdown` calls
/// the service's `kavi::service::Shutdown` implementation when its worker
/// shuts down; `as = dyn Trait`, repeatable, also registers the service as that
/// contract; `crate = "framework_alias"` supports a renamed Kavi crate.
///
/// A worker service may depend on config sections, instances, shared services,
/// and other worker services. The application checks this, along with
/// missing dependencies and cycles, before anything is built.
#[proc_macro_attribute]
pub fn worker(args: TokenStream, input: TokenStream) -> TokenStream {
    service::expand(
        args.into(),
        parse_macro_input!(input as ItemFn),
        service::Lifetime::Worker,
    )
    .unwrap_or_else(syn::Error::into_compile_error)
    .into()
}

/// Declares a service built once per unit of work, such as a request, on first use.
///
/// Parameters, return values, and the generated factory follow
/// [`macro@worker`]. A scoped factory may also take `&Request`, which is
/// the current request; resolving such a service outside a request fails.
/// Options: `as = dyn Trait` and `crate = "framework_alias"`. A scoped service
/// may depend on every other kind of service.
#[proc_macro_attribute]
pub fn scoped(args: TokenStream, input: TokenStream) -> TokenStream {
    service::expand(
        args.into(),
        parse_macro_input!(input as ItemFn),
        service::Lifetime::Scoped,
    )
    .unwrap_or_else(syn::Error::into_compile_error)
    .into()
}

/// Declares a service built once per process, before the workers start, and shared by all of them.
///
/// The service must be `Send + Sync`. Parameters, return values, and the
/// generated factory follow [`macro@worker`]. Options: `shutdown`,
/// `as = dyn Trait`, and `crate = "framework_alias"`. A shared service may depend
/// only on config sections, instances, and other shared services.
#[proc_macro_attribute]
pub fn shared(args: TokenStream, input: TokenStream) -> TokenStream {
    service::expand(
        args.into(),
        parse_macro_input!(input as ItemFn),
        service::Lifetime::Shared,
    )
    .unwrap_or_else(syn::Error::into_compile_error)
    .into()
}

/// Turns an async function into a controller type of the same name.
///
/// Parameters are classified by position. Services come first: `&T` borrows a
/// registered service, and `#[dependency(clone)] value: T` takes an owned
/// handle, such as `Rc<T>` for a worker service or `Arc<T>` for a shared service.
/// The request comes last, as `request: &mut Request`.
///
/// ```rust,ignore
/// #[controller]
/// pub async fn show(posts: &PostRepository, request: &mut Request) -> Result<Json<Post>, Error> { todo!() }
///
/// route.get("/posts/{id}", posts::show);
/// ```
///
/// The function becomes a unit struct named after it, so its name is both the
/// value you register and the type that identifies the route, as in
/// `kavi::routing::url::route(posts::show, ..)`, including inside the function itself.
/// The function is nested, unchanged apart from its name, inside the
/// generated `Controller::handle`.
///
/// `#[controller(params = T)]` declares the route parameters as a struct `T`
/// whose fields name them, deriving `Serialize` and `Deserialize`. Links to
/// the controller's route then take a `T`, checked at compile time, and the
/// application fails to start when the route's parameters and `T`'s fields
/// differ. Read them with `request.params::<T>()`. Without `params`, links
/// take untyped forms: a value, a tuple, or `(name, value)` pairs.
///
/// The return value converts through `IntoResponse`, including `Result<T, E>`
/// when both branches do; a returned `kavi::Error` reaches the application's
/// error handler, so `?` works on any standard error. The services become the
/// controller's requirements, which the application checks against the
/// registered services when it is built.
///
/// Handlers can't be generic; lifetime parameters are allowed. Service
/// parameters may be conditionally compiled. Service types must be concrete:
/// `impl Trait`, inferred types, and unbound lifetimes are rejected.
/// Documentation, deprecation, and lint attributes apply to the generated type.
/// `#[controller(crate = "framework_alias")]` supports a renamed Kavi crate.
#[proc_macro_attribute]
pub fn controller(args: TokenStream, input: TokenStream) -> TokenStream {
    handler::expand(
        args.into(),
        parse_macro_input!(input as ItemFn),
        handler::Kind::Controller,
    )
    .unwrap_or_else(syn::Error::into_compile_error)
    .into()
}

/// Turns an async function into a middleware type of the same name.
///
/// Parameters are classified by position around `request: &mut Request,
/// next: Next<'_>`: services come before them, as for [`macro@controller`],
/// and registration parameters come after them, each taken as `&T`.
///
/// ```rust,ignore
/// #[middleware]
/// pub async fn ensure_role(auth: &Auth, request: &mut Request, next: Next<'_>, role: &Role) -> Result<Response, Error> {
///     auth.require(request, role).await?;
///     Ok(next.run(request).await)
/// }
///
/// route.middleware(ensure_role(Role::Admin));
/// ```
///
/// Without parameters the function becomes a unit struct, registered by name.
/// With parameters it becomes a tuple struct whose fields hold them, so its
/// constructor is the registration call. Each call borrows the parameters
/// from the registered middleware; they need not be `Clone`. Either way the
/// name is also the type that identifies the middleware, as in
/// `stack.remove::<ensure_role>()`.
///
/// `#[middleware(exclusive)]` keeps only the instance closest to the route
/// when a chain contains several, so a route's limit replaces a global one.
/// The return contract, requirement checks, and other rules match
/// [`macro@controller`]. `#[middleware(crate = "framework_alias")]` supports a
/// renamed Kavi crate.
#[proc_macro_attribute]
pub fn middleware(args: TokenStream, input: TokenStream) -> TokenStream {
    handler::expand(
        args.into(),
        parse_macro_input!(input as ItemFn),
        handler::Kind::Middleware,
    )
    .unwrap_or_else(syn::Error::into_compile_error)
    .into()
}

/// Registers a resource's routes from a module's controllers named after the
/// resource actions: `index`, `create`, `store`, `show`, `edit`, `update`,
/// and `destroy`.
///
/// `resource!(photos)` registers each of those controllers that `photos`
/// defines and the route file can see, under the resource name `photos`. A
/// controller the route file can't see, such as one that isn't `pub` in a
/// child module, is left out silently; list the actions, as below, to have a
/// missing or hidden controller fail to compile. A nested module names a nested
/// resource, so `resource!(photos::comments)` registers `photos.comments`,
/// with paths such as `/photos/{photo}/comments`. Modules up to and including
/// a `controllers` module are left out of the name, and underscores become
/// hyphens. List the actions to register only some of them, as in
/// `resource!(photos::{index, show})`.
///
/// The macro calls `route.resource(..)`, so it expects the router to be named
/// `route`, as in `fn routes(route: &mut Router)`. It returns the
/// `ResourceRoutes`, for configuring the routes further.
#[proc_macro]
pub fn resource(input: TokenStream) -> TokenStream {
    resource::expand(parse_macro_input!(input as syn::UseTree))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Implements `HttpStatus`, giving an error type the HTTP status it responds with.
///
/// Put `#[status(..)]` on a struct, or on each variant of an enum. An enum may
/// also carry a `#[status(..)]` that applies to every variant without its own.
/// Every variant must end up with a status. The status is an integer literal,
/// checked to be from 100 to 999 during expansion, or any expression producing
/// a `StatusCode`, such as `StatusCode::CONFLICT`.
///
/// Register the type with `ErrorConfig::status` so failures it
/// causes respond with its status. Variants may be conditionally compiled.
/// `#[http_status(crate = "framework_alias")]` supports a renamed Kavi crate.
#[proc_macro_derive(HttpStatus, attributes(status, http_status))]
pub fn derive_http_status(input: TokenStream) -> TokenStream {
    http_status::expand(parse_macro_input!(input as DeriveInput))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Implements `kavi::http::cookie::TypedCookie`, making a type a cookie read
/// with `request.cookie::<T>()` and sent with `with_cookie(value)`.
///
/// `#[cookie(name = "theme")]` names the cookie; the name is required, so
/// renaming the type never changes it. The other options declare the cookie's
/// attributes: `path = "/admin"`, `domain = "example.com"`, `secure`,
/// `http_only = false`, `same_site = "lax"`, `"strict"`, or `"none"`, and
/// either `max_age = "30d"` (a jiff duration) or `forever` (400 days).
/// Attributes left out take the application's defaults when the cookie is
/// sent. `same_site = "none"` and names prefixed `__Secure-` need `secure`,
/// and names prefixed `__Host-` also need `path = "/"` and no `domain`, since
/// browsers drop such cookies otherwise.
///
/// The cookie is encrypted with the application's `APP_KEY` on every route,
/// and a value a visitor changed reads as `None`. `plain` sends it
/// unencrypted, for a cookie scripts read. `crate = "framework_alias"`
/// supports a renamed Kavi crate.
///
/// The type also derives `Serialize` and `Deserialize`, and its shape picks
/// the value's format: a fieldless enum or a one-field tuple struct is sent
/// as plain text, such as `dark`, and a struct with named fields, a tuple
/// struct with more fields, or an enum with data is sent as JSON. Plain text
/// holds strings, numbers, bools, chars, unit variants, and `Option`s of
/// them; a one-field tuple struct around anything else fails the response
/// when it's sent. Typed cookies take no lifetimes or type parameters, and
/// unit structs aren't cookies, because they carry no value.
#[proc_macro_derive(Cookie, attributes(cookie))]
pub fn derive_cookie(input: TokenStream) -> TokenStream {
    cookie::expand(parse_macro_input!(input as DeriveInput))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Implements `Deserialize` and `kavi::http::input::Input` for a struct with named fields.
///
/// `Input` marks a struct as something a request can be read into with
/// `request.parse()`, `request.json()`, or `request.query()`. Reading collects
/// every problem at once: each field that doesn't fit its type and each rule
/// it fails. The derive writes the `Deserialize` implementation too, so don't
/// derive both. Input structs take no lifetimes or type parameters, because
/// input is owned and has one shape.
///
/// Every field's type implements `Decode`: the scalars, `String`, the jiff
/// date and time types, `UploadedFile`, `uuid::Uuid` with Kavi's `uuid`
/// feature, `Option`, `Sometimes`, `Vec`, sets,
/// maps with text keys, other `Input` structs, and types deriving
/// `InputField`. Mark a field `#[input(leaf)]` to decode any other
/// `Deserialize` type whole.
///
/// The `#[serde(..)]` options that name and default fields work as they do
/// for serde: `rename`, `rename_all`, `alias`, `default`, `skip`,
/// `deserialize_with`, `with`, and `deny_unknown_fields`. `flatten` and the
/// container options `from`, `try_from`, and `remote` are refused.
///
/// `#[validate(..)]` on a field lists its rules, such as
/// `#[validate(min_length(3), max_length(40))]`, and its messages:
/// `label = ".."` names the field, `invalid = ".."` replaces the message for a
/// value of the wrong type, `.message("..")` after a rule replaces its
/// message, and `bail` stops at the field's first failure. Any expression
/// implementing `kavi::validation::Rule` is a rule too.
///
/// `#[transform(..)]` on a field lists changes made to its value after it
/// decodes and before any rule runs, applied left to right:
/// `#[transform(trim, lowercase)]`. The built-ins are `lowercase`,
/// `uppercase`, `trim`, and `squish`, and any expression implementing
/// `kavi::validation::transforms::Transform` is a transform too, such as a
/// function taking `&mut String`. A field with `confirmed` and transforms
/// needs the same transforms on its `_confirmation` field.
///
/// On the struct, `#[input(check = Self::check)]` names an async hook run once
/// every field is valid, `#[input(form = "login")]` names the form its errors
/// are flashed under, `#[input(lenient)]` drops fields that fail and uses
/// their defaults, and `#[input(crate = "framework_alias")]` supports a
/// renamed Kavi crate.
#[proc_macro_derive(Input, attributes(serde, input, validate, transform))]
pub fn derive_input(input: TokenStream) -> TokenStream {
    input::expand(parse_macro_input!(input as DeriveInput))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Lets an enum or a one-field struct be a field of an `Input` struct.
///
/// The type decodes whole through its own `Deserialize`, so derive that too.
/// An enum's value is checked by rules such as `one_of`, and a one-field
/// struct is checked by the rules of the type it wraps. A transform changes
/// the type as a whole, so it's a function taking `&mut` the type.
/// `#[input(crate = "framework_alias")]` supports a renamed Kavi crate.
#[proc_macro_derive(InputField, attributes(input))]
pub fn derive_input_field(input: TokenStream) -> TokenStream {
    input::expand_field(parse_macro_input!(input as DeriveInput))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Implements `kavi::config::Section`, loading a struct's fields from environment variables.
///
/// Every field takes one of:
///
/// - `#[env("VARIABLE", "FALLBACK", default = "text", separator = ";")]`:
///   the first set variable, else the default text parsed the same way.
///   Fallbacks, `default`, and `separator` (for `Vec` fields) are optional.
/// - `#[section(default = expr)]` or `#[section(default)]`: a value no
///   variable sets.
/// - `#[section(with = function)]`: a `fn(&mut kavi::config::Loader<'_>) ->
///   Option<T>` that loads the field.
///
/// `#[env]` fields have any type implementing `kavi::config::FromEnv`, a
/// `Vec` of one, or an `Option` or `Secret` of a field type. Fields may be
/// conditionally compiled. `#[section(crate = "framework_alias")]` on the
/// struct supports a renamed Kavi crate.
#[proc_macro_derive(Section, attributes(env, section))]
pub fn derive_section(input: TokenStream) -> TokenStream {
    section::expand(parse_macro_input!(input as DeriveInput))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Implements `kavi::view::IntoView` and `IntoResponse`, making a struct a
/// view rendered from the template `#[view("users.index")]` names.
///
/// Every field becomes a template variable, so a handler returning the struct
/// is checked by the compiler to supply them all. The struct must derive
/// `serde::Serialize` as well, `#[derive(Serialize, View)]`, and its field
/// options such as `rename` and `skip` apply. A generic struct is a view when
/// it serializes. `#[view(name = "users.index", crate = "framework_alias")]`
/// supports a renamed Kavi crate.
#[proc_macro_derive(View, attributes(view))]
pub fn derive_view(input: TokenStream) -> TokenStream {
    view::expand(parse_macro_input!(input as DeriveInput))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Compiles the files under a directory, relative to the crate's manifest,
/// into the binary, as a `kavi::support::embed::Embedded`.
///
/// A package embeds the views it ships, so a deployed application has them
/// without the package's sources: `views.namespace("billing",
/// kavi::embed!("resources/views"))`. Hidden files are left out. Editing an
/// embedded file rebuilds the crate; adding one needs a rebuild of its own.
/// `kavi::embed!("resources/views", crate = "framework_alias")` supports a
/// renamed Kavi crate.
#[proc_macro]
pub fn embed(input: TokenStream) -> TokenStream {
    view::embed(input.into())
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}
