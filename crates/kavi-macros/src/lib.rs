//! Typed routes, service factories, configuration sections, and handler adapters for Kavi.

#![forbid(unsafe_code)]

use proc_macro::TokenStream;
use syn::{DeriveInput, ItemFn, parse_macro_input};

mod attributes;
mod generics;
mod handler;
mod http_status;
mod provider;
mod return_type;
mod section;
mod service;
mod typed_path;

/// Implements `kavi::Provider`, registering each field as an instance.
///
/// Every field is cloned into the application's services when they are
/// registered, so field types must be `Clone + Send + Sync + 'static`, and are
/// then injected as `&T`. Skip a field with `#[provider(skip)]`. Fields may be
/// conditionally compiled. `#[provider(crate = "framework_alias")]` supports a
/// renamed Kavi crate. Implement `kavi::Provider` by hand to register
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
/// the service's `kavi::services::Shutdown` implementation when its worker
/// shuts down; `as = dyn Trait`, repeatable, also registers the service as that
/// contract; `crate = "framework_alias"` supports a renamed Kavi crate.
///
/// A singleton may depend on config sections, instances, shared services, and
/// other singletons. The application checks this, along with missing
/// dependencies and cycles, before anything is built.
#[proc_macro_attribute]
pub fn singleton(args: TokenStream, input: TokenStream) -> TokenStream {
    service::expand(
        args.into(),
        parse_macro_input!(input as ItemFn),
        service::Lifetime::Singleton,
    )
    .unwrap_or_else(syn::Error::into_compile_error)
    .into()
}

/// Declares a service built once per unit of work, such as a request, on first use.
///
/// Parameters, return values, and the generated factory follow
/// [`macro@singleton`]. A scoped factory may also take `&Request`, which is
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
/// generated factory follow [`macro@singleton`]. Options: `shutdown`,
/// `as = dyn Trait`, and `crate = "framework_alias"`. A shared service may
/// depend only on config sections, instances, and other shared services.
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

/// Generates a controller from a free async function, resolving its services for each call.
///
/// The first parameter is a mutable Request reference; subsequent parameters are
/// shared references to registered services, or owned services annotated with
/// `#[dependency(clone)]`, such as `Rc<T>` for a singleton or `Arc<T>` for a
/// shared service. Each owned binding requires `Clone` and clones the resolved
/// value once per invocation. Mutable service references and cloning borrowed
/// parameters are rejected. The function must return a response or a value
/// implementing `IntoResponse`, including `Result<T, E>` when both branches
/// implement it. A returned `kavi::Error` reaches the application's error
/// handler, so `?` works on any standard error. The original name becomes a
/// zero-argument factory returning a zero-sized controller: register it with
/// `router.get(path, show())`. The returned controller's `call` method accepts
/// the original arguments for direct invocation as
/// `show().call(request, &service).await`, returning `Result<Response, Error>`
/// without involving an error handler. Calling the factory does not execute
/// the handler or allocate.
///
/// The service parameters become the controller's `REQUIREMENTS`, which the
/// application checks against the registered services when it is built, with
/// the route's source location. A failing lazy or scoped factory reaches the
/// error handler. Services are never stored in the request. Direct `call`
/// invocations receive services from the caller. The adapter's generated type
/// name is an implementation detail; use the factory rather than naming or
/// constructing that type.
///
/// A returned response may be any value that converts into one, such as a
/// `String`, a `StatusCode`, or a `response::JsonResponse` value. A returned
/// `Result<T, E>` separates the selected branch through `IntoResponse::into_outcome`
/// before returning to middleware.
///
/// Type and const parameters belong to the factory and adapter; select them with
/// the factory's turbofish when they cannot be inferred. Borrow lifetimes belong
/// to `call`, which preserves lifetime-outlives bounds. Type and const declaration
/// bounds, and type-directed predicates, cannot depend on these free borrow
/// lifetimes; explicitly higher-ranked predicates are supported. Retained type
/// parameters must be `'static` when the adapter is registered. No `Send`, `Sync`,
/// or implicit `Clone` bounds are imposed.
/// Generic parameters cannot be conditionally removed; conditionally compile the
/// entire function instead.
///
/// Service parameters support `cfg` and `cfg_attr`; the Request parameter must
/// always be present. Disabled services are omitted from both resolution and `call`.
/// The clone directive itself must be unconditional; conditional directives
/// inside `cfg_attr` are rejected.
/// Service types must be concrete. `impl Trait`, inferred types, and inferred
/// lifetimes within service types are rejected; nested references require
/// explicit lifetimes, except where Rust permits higher-ranked function elision.
/// A service's outer shared reference may use a named call-borrow lifetime;
/// the service type cannot contain that free lifetime.
/// Documentation and deprecation attributes, including through `cfg_attr`, apply
/// to the public factory and `call` method. Lint levels also apply to those public
/// functions; `expect` and other behavior attributes remain on the original
/// nested function. Its body retains the original parameter patterns, generics,
/// lexical module, and bare recursive calls. Function availability propagates to
/// every generated item, including through nested `cfg_attr`.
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

/// Generates middleware from a free async function, resolving its services for each call.
///
/// Parameters begin with a mutable Request reference and a consuming Next,
/// followed by shared references or explicitly cloned owned services.
/// The return contract, requirement checks, generic support, generated factory,
/// and `call` method match [`controller`]. Register the returned
/// middleware with `router.middleware(authenticate())`. Services may remain
/// borrowed across downstream execution. Service parameters may be conditionally compiled;
/// Request and Next must always be present. `#[middleware(crate = "framework_alias")]`
/// supports a renamed Kavi crate.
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

/// Derives a typed route pattern, encoded path formatting, and metadata extraction.
///
/// Declare the path with `#[typed_path("/users/{id}")]`. Named fields must match
/// captures exactly; tuple fields follow capture order; unit structs have no
/// captures. An optional `crate = "framework_alias"` selects a renamed Kavi crate.
///
/// Malformed captures, duplicate names, mismatched fields, multiple captures
/// within a segment, and nonterminal catch-alls produce compilation errors.
/// Field constraints use `#[typed_path(constraint = r"[0-9]+")]`; invalid regexes
/// also produce compilation errors. Literal Unicode and escaped braces are encoded
/// during expansion; captured values are encoded when formatted.
/// The generated head extractor ignores its supplied options and works with any
/// extraction call. Captures remain owned values.
#[proc_macro_derive(TypedPath, attributes(typed_path))]
pub fn derive_typed_path(input: TokenStream) -> TokenStream {
    typed_path::expand(parse_macro_input!(input as DeriveInput))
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
/// Register the type with `Configuration::error_status` so failures it
/// causes respond with its status. Variants may be conditionally compiled.
/// `#[http_status(crate = "framework_alias")]` supports a renamed Kavi crate.
#[proc_macro_derive(HttpStatus, attributes(status, http_status))]
pub fn derive_http_status(input: TokenStream) -> TokenStream {
    http_status::expand(parse_macro_input!(input as DeriveInput))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

/// Implements `kavi::config::Section`, loading a struct's fields from environment variables.
///
/// Every field takes `#[env("VARIABLE")]`. Add `default = "text"` to use that
/// text when the variable is unset, parsed exactly like the variable would be,
/// and `separator = ";"` to split a `Vec` field on something other than `,`.
/// Fields have any type implementing `kavi::config::FromEnv`, or an `Option`,
/// `Vec`, or `Secret` of one. Fields may be conditionally compiled.
/// `#[section(crate = "framework_alias")]` supports a renamed Kavi crate.
#[proc_macro_derive(Section, attributes(env, section))]
pub fn derive_section(input: TokenStream) -> TokenStream {
    section::expand(parse_macro_input!(input as DeriveInput))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}
