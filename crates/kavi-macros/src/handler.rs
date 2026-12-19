use proc_macro2::TokenStream;
use quote::{ToTokens, quote, quote_spanned};
use syn::{
    Attribute, BoundLifetimes, FnArg, GenericParam, ItemFn, Lifetime, LitStr, ParenthesizedGenericArguments, PatType,
    Path, TraitBound, Type, TypeFnPtr, TypeImplTrait, TypeInfer, TypeReference,
    parse::Parser,
    parse_quote,
    spanned::Spanned,
    visit::{self, Visit},
};

use crate::{attributes, generics};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Controller,
    Middleware,
}

impl Kind {
    fn attribute(self) -> &'static str {
        match self {
            Self::Controller => "controller",
            Self::Middleware => "middleware",
        }
    }

    fn layout(self) -> &'static str {
        match self {
            Self::Controller => "a controller takes its services, then `request: &mut Request` last",
            Self::Middleware => {
                "middleware take their services, then `request: &mut Request, next: Next<'_>`, then their parameters as `&T`"
            }
        }
    }
}

struct Options {
    path: Path,
    exclusive: bool,
    /// A controller's route parameter type, from `params = T`.
    params: Option<Type>,
}

fn options(args: TokenStream, kind: Kind) -> syn::Result<Options> {
    let mut path = None;
    let mut exclusive = false;
    let mut params = None;
    syn::meta::parser(|meta| {
        if meta.path.is_ident("crate") {
            if path.is_some() {
                return Err(meta.error("crate may only be specified once"));
            }
            path = Some(meta.value()?.parse::<LitStr>()?.parse()?);
        } else if meta.path.is_ident("exclusive") && kind == Kind::Middleware {
            if exclusive {
                return Err(meta.error("exclusive may only be specified once"));
            }
            exclusive = true;
        } else if meta.path.is_ident("params") && kind == Kind::Controller {
            if params.is_some() {
                return Err(meta.error("params may only be specified once"));
            }
            params = Some(meta.value()?.parse::<Type>()?);
        } else if kind == Kind::Middleware {
            return Err(meta.error("expected `exclusive` or `crate = \"framework_alias\"`"));
        } else {
            return Err(meta.error("expected `params = Type` or `crate = \"framework_alias\"`"));
        }
        Ok(())
    })
    .parse2(args)?;
    Ok(Options {
        path: path.unwrap_or_else(|| parse_quote!(::kavi)),
        exclusive,
        params,
    })
}

/// Expands a controller or middleware function into a type named after it.
///
/// Parameters are classified by position around `request` (and `next`):
/// services before it, registration parameters after `next`. The function is
/// nested, unchanged, inside the generated `handle`, which resolves the
/// services, borrows the parameters from `self`, and converts the result.
pub(super) fn expand(args: TokenStream, mut function: ItemFn, kind: Kind) -> syn::Result<TokenStream> {
    let Options {
        path,
        exclusive,
        params,
    } = options(args, kind)?;
    let signature = &function.sig;
    if signature.asyncness.is_none() {
        return Err(syn::Error::new_spanned(signature, "handler functions must be async"));
    }
    if let Some(qualifier) = signature.constness {
        return Err(syn::Error::new_spanned(qualifier, "handler functions cannot be const"));
    }
    if let syn::Safety::Unsafe(qualifier) = &signature.safety {
        return Err(syn::Error::new_spanned(qualifier, "handler functions must be safe"));
    }
    if let Some(abi) = &signature.abi {
        return Err(syn::Error::new_spanned(
            abi,
            "handler functions cannot declare an extern ABI",
        ));
    }
    if signature.variadic.is_some() {
        return Err(syn::Error::new_spanned(
            signature,
            "handler functions cannot be variadic",
        ));
    }
    if let Some(parameter) = signature
        .generics
        .params
        .iter()
        .find(|parameter| !matches!(parameter, GenericParam::Lifetime(_)))
    {
        return Err(syn::Error::new_spanned(
            parameter,
            "handler functions cannot be generic; call a generic function from the handler instead",
        ));
    }

    let mut arguments = Vec::with_capacity(signature.inputs.len());
    for argument in &signature.inputs {
        let FnArg::Typed(argument) = argument else {
            return Err(syn::Error::new_spanned(
                argument,
                "apply this attribute to a function without a self parameter",
            ));
        };
        arguments.push(argument);
    }
    let Some(request) = arguments.iter().position(|argument| is_request(&argument.ty)) else {
        return Err(syn::Error::new_spanned(&signature.inputs, kind.layout()));
    };
    let parameters = match kind {
        Kind::Controller => {
            if let Some(argument) = arguments.get(request + 1) {
                return Err(syn::Error::new_spanned(argument, kind.layout()));
            }
            request + 1
        }
        Kind::Middleware => {
            if !arguments.get(request + 1).is_some_and(|argument| is_next(&argument.ty)) {
                return Err(syn::Error::new_spanned(arguments[request], kind.layout()));
            }
            request + 2
        }
    };

    for (index, argument) in arguments.iter().enumerate() {
        let fixed = index >= request && index < parameters;
        if index >= request && clone_dependency(&argument.attrs)? {
            return Err(syn::Error::new_spanned(
                argument,
                "`dependency(clone)` applies to services, which come before `request`",
            ));
        }
        if fixed && !attributes::configuration(&argument.attrs)?.is_empty() {
            return Err(syn::Error::new_spanned(
                argument,
                "`request` and `next` cannot be conditionally compiled",
            ));
        }
    }

    // A conditional parameter splits the function into one expansion per
    // branch, so each branch sees a plain signature.
    for (index, argument) in arguments.iter().enumerate() {
        let mut attrs = argument.attrs.clone();
        let Some(condition) = attributes::take_configuration(&mut attrs)? else {
            continue;
        };
        let mut enabled = function.clone();
        let FnArg::Typed(argument) = &mut enabled.sig.inputs[index] else {
            unreachable!("validated typed parameter")
        };
        argument.attrs = attrs;
        let mut disabled = function.clone();
        disabled.sig.inputs = disabled
            .sig
            .inputs
            .into_iter()
            .enumerate()
            .filter_map(|(position, argument)| (position != index).then_some(argument))
            .collect();
        let attribute = syn::Ident::new(kind.attribute(), proc_macro2::Span::call_site());
        let crate_name = path.to_token_stream().to_string();
        let exclusive = exclusive.then(|| quote!(exclusive,));
        return Ok(quote! {
            #[cfg(#condition)]
            #[#path::dispatch::#attribute(#exclusive crate = #crate_name)]
            #enabled

            #[cfg(not(#condition))]
            #[#path::dispatch::#attribute(#exclusive crate = #crate_name)]
            #disabled
        });
    }

    let mut names = generics::Names::new(&function);
    let name = signature.ident.clone();
    let encoded = name
        .to_string()
        .bytes()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let request_name = names.fresh(&format!("__kavi_f{encoded}_request"));
    let next_name = names.fresh(&format!("__kavi_f{encoded}_next"));
    let dependencies = names.fresh(&format!("__kavi_f{encoded}_dependencies"));
    let injector = names.fresh(&format!("__kavi_f{encoded}_injector"));

    let mut requirements = Vec::new();
    let mut resolutions = Vec::new();
    let mut services = Vec::new();
    for argument in &arguments[..request] {
        let clone = clone_dependency(&argument.attrs)?;
        let ty = dependency_type(argument, clone)?;
        let position = requirements.len();
        let resolved = names.fresh(&format!("__kavi_f{encoded}_service_{position}"));
        requirements.push(quote_spanned!(ty.span()=> #path::service::Requirement::of::<#ty>()));
        resolutions.push(quote_spanned!(ty.span()=> let #resolved = #injector.get::<#ty>(#position).await?;));
        services.push(if clone {
            quote_spanned!(ty.span()=> <#ty as ::core::clone::Clone>::clone(&*#resolved))
        } else {
            quote_spanned!(ty.span()=> &*#resolved)
        });
    }

    let visibility = function.vis.clone();
    let mut fields = Vec::new();
    let mut borrowed = Vec::new();
    for (index, argument) in arguments[parameters..].iter().enumerate() {
        let Type::Reference(reference) = ungroup_type(&argument.ty) else {
            return Err(syn::Error::new_spanned(
                &argument.ty,
                "middleware parameters are borrowed from the registered middleware; take them as `&T`",
            ));
        };
        if reference.mutability.is_some() {
            return Err(syn::Error::new_spanned(
                reference,
                "middleware parameters cannot be mutable references",
            ));
        }
        let ty = &reference.elem;
        let mut validation = DependencyType::default();
        validation.visit_type(ty);
        if let Some(error) = validation.error {
            return Err(error);
        }
        fields.push(quote_spanned!(ty.span()=> #[doc(hidden)] #visibility #ty));
        let index = syn::Index::from(index);
        borrowed.push(quote!(&self.#index));
    }

    let configuration = attributes::configuration(&function.attrs)?;
    let public_attributes = attributes::take_matching(&mut function.attrs, &["doc", "deprecated"])?;
    let lint_attributes = attributes::take_matching(&mut function.attrs.clone(), &["allow", "warn", "deny", "forbid"])?;
    for argument in &mut function.sig.inputs {
        let FnArg::Typed(argument) = argument else {
            unreachable!("validated typed parameter")
        };
        argument
            .attrs
            .retain(|attribute| !attribute.path().is_ident("dependency"));
    }
    function.vis = syn::Visibility::Inherited;
    // The function is nested inside `handle` under a name of its own, so in
    // its body the handler's name still means the generated type, as in
    // `url::route(show, ..)` linking to its own route.
    let inner = syn::Ident::new("__kavi_handler", proc_macro2::Span::mixed_site());
    function.sig.ident = inner.clone();

    let definition = if fields.is_empty() {
        quote! {
            #[derive(::core::clone::Clone, ::core::marker::Copy, ::core::fmt::Debug, ::core::default::Default)]
            #visibility struct #name;
        }
    } else {
        quote!(#visibility struct #name(#(#fields),*);)
    };
    let (handler_trait, next_parameter, next_argument) = match kind {
        Kind::Controller => (quote!(Controller), quote!(), quote!()),
        Kind::Middleware => (
            quote!(Middleware),
            quote!(#next_name: #path::dispatch::Next<'_>,),
            quote!(#next_name,),
        ),
    };
    let exclusive = exclusive.then(|| {
        quote!(
            const EXCLUSIVE: bool = true;
        )
    });
    let params = (kind == Kind::Controller).then(|| match &params {
        Some(params) => quote!(type Params = #path::routing::Typed<#params>;),
        None => quote!(type Params = #path::routing::Untyped;),
    });

    Ok(quote! {
        #(#configuration)*
        #(#lint_attributes)*
        #(#public_attributes)*
        #[allow(non_camel_case_types)]
        #definition

        #(#configuration)*
        #(#lint_attributes)*
        #[automatically_derived]
        impl #path::dispatch::#handler_trait for #name {
            const REQUIREMENTS: &'static [#path::service::Requirement] = &[#(#requirements),*];
            #exclusive
            #params

            #[inline]
            fn name(&self) -> &'static str {
                ::core::concat!(::core::module_path!(), "::", ::core::stringify!(#name))
            }

            async fn handle(
                &self,
                #request_name: &mut #path::http::Request,
                #next_parameter
                #dependencies: #path::service::Dependencies<'_>,
            ) -> ::core::result::Result<#path::http::Response, #path::Error> {
                #function

                let #injector = #dependencies.injector(#request_name);
                #(#resolutions)*
                #path::http::IntoResponse::into_outcome(
                    #inner(#(#services,)* #request_name, #next_argument #(#borrowed),*).await
                )
            }
        }
    })
}

/// Whether a parameter is the request: the only mutable reference a handler takes.
fn is_request(ty: &Type) -> bool {
    matches!(ungroup_type(ty), Type::Reference(reference) if reference.mutability.is_some())
}

fn is_next(ty: &Type) -> bool {
    matches!(ungroup_type(ty), Type::Path(path) if path.path.segments.last().is_some_and(|segment| segment.ident == "Next"))
}

/// Returns the service type a parameter resolves: `T` for `&T`, or the owned
/// type for a `#[dependency(clone)]` parameter.
pub(super) fn dependency_type(argument: &PatType, clone: bool) -> syn::Result<&Type> {
    let ty = match ungroup_type(&argument.ty) {
        Type::Reference(reference) => {
            if reference.mutability.is_some() {
                return Err(syn::Error::new_spanned(
                    reference,
                    "services cannot be mutable references",
                ));
            }
            if clone {
                return Err(syn::Error::new_spanned(
                    argument,
                    "`dependency(clone)` requires an owned parameter; borrow with &T without this directive",
                ));
            }
            reference.elem.as_ref()
        }
        _ if clone => argument.ty.as_ref(),
        ty => {
            return Err(syn::Error::new_spanned(
                ty,
                "owned services require `#[dependency(clone)]`; otherwise borrow as &T",
            ));
        }
    };
    let mut validation = DependencyType::default();
    validation.visit_type(ty);
    match validation.error {
        Some(error) => Err(error),
        None => Ok(ty),
    }
}

pub(super) fn ungroup_type(ty: &Type) -> &Type {
    match ty {
        Type::Group(group) => ungroup_type(&group.elem),
        Type::Paren(paren) => ungroup_type(&paren.elem),
        _ => ty,
    }
}

/// Clone mode must be unconditional even when the parameter itself is conditional.
pub(super) fn clone_dependency(attrs: &[Attribute]) -> syn::Result<bool> {
    let mut conditional = attrs.to_vec();
    let directives = attributes::take_matching(&mut conditional, &["dependency"])?;
    let mut clone = false;
    for directive in directives {
        if !directive.path().is_ident("dependency") {
            return Err(syn::Error::new_spanned(
                directive,
                "dependency directives cannot be conditional; conditionally compile the entire parameter instead",
            ));
        }
        if clone {
            return Err(syn::Error::new_spanned(
                directive,
                "dependency may only be specified once",
            ));
        }
        directive.parse_nested_meta(|meta| {
            if !meta.path.is_ident("clone") {
                return Err(meta.error("expected `clone`"));
            }
            clone = true;
            Ok(())
        })?;
        if !clone {
            return Err(syn::Error::new_spanned(directive, "expected `dependency(clone)`"));
        }
    }
    Ok(clone)
}

/// Checks types copied out of the function, into requirement lists and fields.
#[derive(Default)]
pub(super) struct DependencyType {
    pub(super) error: Option<syn::Error>,
    lifetimes: Vec<String>,
    elision: usize,
}

impl DependencyType {
    fn bind_lifetimes(&mut self, lifetimes: &Option<BoundLifetimes>) -> usize {
        let previous = self.lifetimes.len();
        if let Some(lifetimes) = lifetimes {
            self.lifetimes
                .extend(lifetimes.lifetimes.iter().filter_map(|parameter| match parameter {
                    GenericParam::Lifetime(parameter) => Some(parameter.lifetime.ident.to_string()),
                    _ => None,
                }));
        }
        previous
    }

    fn reject(&mut self, tokens: impl ToTokens, message: &str) {
        if self.error.is_none() {
            self.error = Some(syn::Error::new_spanned(tokens, message));
        }
    }
}

impl<'a> Visit<'a> for DependencyType {
    fn visit_type_impl_trait(&mut self, ty: &'a TypeImplTrait) {
        self.reject(ty, "use a named type or dyn Trait instead of impl Trait");
    }

    fn visit_type_infer(&mut self, ty: &'a TypeInfer) {
        self.reject(ty, "inferred types aren't allowed here; specify a concrete type");
    }

    fn visit_lifetime(&mut self, lifetime: &'a Lifetime) {
        if lifetime.ident != "static" && !self.lifetimes.iter().any(|name| lifetime.ident == name) {
            self.reject(lifetime, "use 'static or a higher-ranked lifetime here");
        }
    }

    fn visit_type_reference(&mut self, ty: &'a TypeReference) {
        if ty.lifetime.is_none() && self.elision == 0 {
            self.reject(
                ty,
                "nested references require an explicit 'static or higher-ranked lifetime",
            );
        }
        visit::visit_type_reference(self, ty);
    }

    fn visit_type_fn_ptr(&mut self, ty: &'a TypeFnPtr) {
        let previous = self.bind_lifetimes(&ty.lifetimes);
        self.elision += 1;
        visit::visit_type_fn_ptr(self, ty);
        self.elision -= 1;
        self.lifetimes.truncate(previous);
    }

    fn visit_trait_bound(&mut self, bound: &'a TraitBound) {
        let previous = self.bind_lifetimes(&bound.lifetimes);
        visit::visit_trait_bound(self, bound);
        self.lifetimes.truncate(previous);
    }

    fn visit_parenthesized_generic_arguments(&mut self, arguments: &'a ParenthesizedGenericArguments) {
        self.elision += 1;
        visit::visit_parenthesized_generic_arguments(self, arguments);
        self.elision -= 1;
    }
}
