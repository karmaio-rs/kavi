use proc_macro2::TokenStream;
use quote::{quote, quote_spanned};
use syn::{
    FnArg, GenericArgument, ItemFn, LitStr, PathArguments, ReturnType, Type, parse::Parser, parse_quote,
    spanned::Spanned, visit::Visit,
};

use crate::{attributes, generics, handler};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Lifetime {
    Shared,
    Singleton,
    Scoped,
}

impl Lifetime {
    fn attribute(self) -> &'static str {
        match self {
            Self::Shared => "shared",
            Self::Singleton => "singleton",
            Self::Scoped => "scoped",
        }
    }
}

struct Options {
    path: syn::Path,
    contracts: Vec<Type>,
    lazy: bool,
    shutdown: bool,
}

fn options(args: TokenStream, lifetime: Lifetime) -> syn::Result<Options> {
    let mut path = None;
    let mut contracts = Vec::new();
    let mut lazy = false;
    let mut shutdown = false;
    syn::meta::parser(|meta| {
        if meta.path.is_ident("crate") {
            if path.is_some() {
                return Err(meta.error("crate may only be specified once"));
            }
            path = Some(meta.value()?.parse::<LitStr>()?.parse()?);
        } else if meta.path.is_ident("as") {
            contracts.push(meta.value()?.parse::<Type>()?);
        } else if meta.path.is_ident("lazy") {
            if lifetime != Lifetime::Singleton {
                return Err(meta.error("only singletons can be lazy; shared services are built before the workers start, and scoped services are always built on first use"));
            }
            if lazy {
                return Err(meta.error("lazy may only be specified once"));
            }
            lazy = true;
        } else if meta.path.is_ident("shutdown") {
            if lifetime == Lifetime::Scoped {
                return Err(meta.error("scoped services are dropped with their unit of work and can't register a shutdown"));
            }
            if shutdown {
                return Err(meta.error("shutdown may only be specified once"));
            }
            shutdown = true;
        } else {
            return Err(meta.error(match lifetime {
                Lifetime::Singleton => "expected `as = dyn Trait`, `lazy`, `shutdown`, or `crate = \"framework_alias\"`",
                Lifetime::Shared => "expected `as = dyn Trait`, `shutdown`, or `crate = \"framework_alias\"`",
                Lifetime::Scoped => "expected `as = dyn Trait` or `crate = \"framework_alias\"`",
            }));
        }
        Ok(())
    })
    .parse2(args)?;
    Ok(Options {
        path: path.unwrap_or_else(|| parse_quote!(::kavi)),
        contracts,
        lazy,
        shutdown,
    })
}

/// The service a factory returns, and whether it returns it through a `Result`.
fn service_type(output: &ReturnType) -> syn::Result<(Type, bool)> {
    let ReturnType::Type(_, ty) = output else {
        return Err(syn::Error::new_spanned(
            output,
            "a service factory must return its service, or a `Result` holding it",
        ));
    };
    if let Type::Path(path) = handler::ungroup_type(ty)
        && path.qself.is_none()
        && let Some(segment) = path.path.segments.last()
        && segment.ident == "Result"
        && let PathArguments::AngleBracketed(arguments) = &segment.arguments
        && let Some(GenericArgument::Type(service)) = arguments.args.first()
    {
        return Ok((service.clone(), true));
    }
    Ok((ty.as_ref().clone(), false))
}

/// Whether a parameter is `&Request`, which scoped factories may take.
fn is_request(ty: &Type) -> bool {
    let Type::Reference(reference) = handler::ungroup_type(ty) else {
        return false;
    };
    if reference.mutability.is_some() {
        return false;
    }
    let Type::Path(path) = handler::ungroup_type(&reference.elem) else {
        return false;
    };
    path.qself.is_none()
        && path
            .path
            .segments
            .last()
            .is_some_and(|segment| segment.ident == "Request" && segment.arguments.is_empty())
}

pub(super) fn expand(args: TokenStream, mut function: ItemFn, lifetime: Lifetime) -> syn::Result<TokenStream> {
    let Options {
        path,
        contracts,
        lazy,
        shutdown,
    } = options(args, lifetime)?;
    let signature = &function.sig;
    if let Some(qualifier) = signature.constness {
        return Err(syn::Error::new_spanned(qualifier, "service factories cannot be const"));
    }
    if let Some(qualifier) = signature.unsafety {
        return Err(syn::Error::new_spanned(qualifier, "service factories must be safe"));
    }
    if let Some(abi) = &signature.abi {
        return Err(syn::Error::new_spanned(
            abi,
            "service factories cannot declare an extern ABI",
        ));
    }
    if signature.variadic.is_some() {
        return Err(syn::Error::new_spanned(
            signature,
            "service factories cannot be variadic",
        ));
    }
    if signature.generics.lifetimes().next().is_some() {
        return Err(syn::Error::new_spanned(
            &signature.generics,
            "service factories cannot declare lifetime parameters; dependencies are borrowed for the call",
        ));
    }
    let asynchronous = signature.asyncness.is_some();
    let (service, fallible) = service_type(&signature.output)?;
    let mut validation = handler::DependencyType::default();
    validation.visit_type(&service);
    if let Some(error) = validation.error {
        return Err(error);
    }

    let mut names = generics::Names::new(&function);
    let name = signature.ident.clone();
    let encoded_name = name
        .to_string()
        .bytes()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let adapter = names.fresh(&format!("__KaviFactoryF{encoded_name}"));
    let injector = names.fresh(&format!("__kavi_f{encoded_name}_injector"));
    let invoke_name = names.fresh(&format!("__kavi_f{encoded_name}_call"));
    let build_name = names.fresh(&format!("__kavi_f{encoded_name}_build"));
    let value = names.fresh(&format!("__kavi_f{encoded_name}_value"));
    let (retained, _) = generics::split(&signature.generics)?;
    let type_parameters: Vec<syn::Ident> = retained
        .type_params()
        .map(|parameter| parameter.ident.clone())
        .collect();

    let mut requirements = Vec::new();
    let mut resolutions = Vec::new();
    let mut arguments = Vec::new();
    let mut bounds = Vec::new();
    let mut takes_request = false;
    for (index, argument) in signature.inputs.iter().enumerate() {
        let FnArg::Typed(argument) = argument else {
            return Err(syn::Error::new_spanned(
                argument,
                "apply this attribute to a function without a self parameter",
            ));
        };
        if !attributes::configuration(&argument.attrs)?.is_empty() {
            return Err(syn::Error::new_spanned(
                argument,
                "service factory parameters cannot be conditionally compiled; conditionally compile the entire factory instead",
            ));
        }
        let clone = handler::clone_dependency(&argument.attrs)?;
        let resolved = names.fresh(&format!("__kavi_f{encoded_name}_argument_{index}"));
        if is_request(&argument.ty) && !clone {
            if lifetime != Lifetime::Scoped {
                return Err(syn::Error::new_spanned(
                    argument,
                    "only scoped services can take the request; a singleton or shared service outlives it",
                ));
            }
            if takes_request {
                return Err(syn::Error::new_spanned(argument, "the request may only be taken once"));
            }
            takes_request = true;
            resolutions.push(quote_spanned!(argument.span()=> let #resolved = #injector.request()?;));
            arguments.push(quote!(#resolved));
            continue;
        }
        let ty = handler::dependency_type(argument, clone)?;
        let position = requirements.len();
        requirements.push(quote_spanned!(ty.span()=> #path::services::Requirement::of::<#ty>()));
        resolutions.push(quote_spanned!(ty.span()=>
            let #resolved = #injector.get::<#ty>(#position).await?;
        ));
        if clone {
            bounds.push(quote_spanned!(ty.span()=> #ty: ::core::clone::Clone));
            arguments.push(quote_spanned!(ty.span()=> ::core::clone::Clone::clone(&*#resolved)));
        } else {
            arguments.push(quote_spanned!(ty.span()=> &*#resolved));
        }
    }

    let visibility = function.vis.clone();
    let configuration = attributes::configuration(&function.attrs)?;
    let public_attributes = attributes::take_matching(&mut function.attrs, &["doc", "deprecated"])?;
    let lint_attributes = attributes::take_matching(&mut function.attrs.clone(), &["allow", "warn", "deny", "forbid"])?;
    for argument in &mut function.sig.inputs {
        let FnArg::Typed(argument) = argument else {
            unreachable!("validated function parameter")
        };
        argument
            .attrs
            .retain(|attribute| !attribute.path().is_ident("dependency"));
    }

    // The direct call keeps the author's signature, renamed and taking `&self`.
    let mut call = function.sig.clone();
    call.ident = parse_quote!(call);
    call.generics = syn::Generics::default();
    let mut parameters = Vec::new();
    for (index, argument) in call.inputs.iter_mut().enumerate() {
        let FnArg::Typed(argument) = argument else {
            unreachable!("validated function parameter")
        };
        let parameter = names.fresh(&format!("__kavi_f{encoded_name}_parameter_{index}"));
        argument.pat = parse_quote!(#parameter);
        parameters.push(parameter);
    }
    call.inputs.insert(0, parse_quote!(&self));
    let mut invoke = call.clone();
    invoke.ident = invoke_name.clone();
    function.vis = syn::Visibility::Inherited;
    let forwarded: Vec<_> = retained
        .params
        .iter()
        .filter_map(|parameter| match parameter {
            syn::GenericParam::Type(parameter) => Some(&parameter.ident),
            syn::GenericParam::Const(parameter) => Some(&parameter.ident),
            syn::GenericParam::Lifetime(_) => None,
        })
        .collect();
    let turbofish = (!forwarded.is_empty()).then(|| quote!(::<#(#forwarded),*>));
    let awaited = asynchronous.then(|| quote!(.await));

    let (impl_generics, type_generics, where_clause) = retained.split_for_impl();
    let mut factory_generics = retained.clone();
    for parameter in &type_parameters {
        factory_generics
            .make_where_clause()
            .predicates
            .push(parse_quote!(#parameter: 'static));
    }
    for bound in bounds {
        factory_generics
            .make_where_clause()
            .predicates
            .push(syn::parse2(bound)?);
    }
    let wrap = if fallible {
        quote!(#path::services::__private::IntoService::<#service>::into_service(#value)?)
    } else {
        quote!(#value)
    };
    let shutdown_function = if shutdown {
        quote!(::core::option::Option::Some(#path::services::__private::shutdown::<#service>))
    } else {
        quote!(::core::option::Option::None)
    };
    let label = quote!(::core::concat!(::core::module_path!(), "::", ::core::stringify!(#name)));

    let (build, descriptor) = match lifetime {
        Lifetime::Shared => {
            factory_generics
                .make_where_clause()
                .predicates
                .push(parse_quote!(#service: ::core::marker::Send + ::core::marker::Sync + 'static));
            let keys = quote!(#path::services::__private::Keys::shared::<#service>()
                #(.shared_contract::<#contracts>())*);
            let build = quote! {
                fn #build_name<'a>(
                    #injector: #path::services::Injector<'a, 'a>,
                ) -> #path::services::__private::LocalFuture<
                    'a,
                    ::core::result::Result<
                        ::std::sync::Arc<dyn #path::services::__private::SharedValue>,
                        #path::Error,
                    >,
                > {
                    ::std::boxed::Box::pin(async move {
                        #(#resolutions)*
                        let #value = Self::#invoke_name(&Self { _private: ::core::marker::PhantomData }, #(#arguments),*)#awaited;
                        ::core::result::Result::Ok(#path::services::__private::SharedHolder::share(
                            #wrap,
                            |#value: &::std::sync::Arc<#service>, exposed: #path::services::__private::Exposed| {
                                exposed #(.shared_contract::<#contracts>({
                                    let contract: ::std::sync::Arc<#service> = ::std::sync::Arc::clone(#value);
                                    contract
                                }))*
                            },
                            #shutdown_function,
                        ))
                    })
                }
            };
            let descriptor =
                quote!(#path::services::Descriptor::shared(#label, #keys, Self::REQUIREMENTS, Self::#build_name));
            (build, descriptor)
        }
        Lifetime::Singleton | Lifetime::Scoped => {
            factory_generics
                .make_where_clause()
                .predicates
                .push(parse_quote!(#service: 'static));
            let keys = quote!(#path::services::__private::Keys::local::<#service>()
                #(.local_contract::<#contracts>())*);
            let build = quote! {
                fn #build_name<'a>(
                    #injector: #path::services::Injector<'a, 'a>,
                ) -> #path::services::__private::LocalFuture<
                    'a,
                    ::core::result::Result<#path::services::__private::Built, #path::Error>,
                > {
                    ::std::boxed::Box::pin(async move {
                        #(#resolutions)*
                        let #value = Self::#invoke_name(&Self { _private: ::core::marker::PhantomData }, #(#arguments),*)#awaited;
                        ::core::result::Result::Ok(#path::services::__private::Built::local(
                            ::std::rc::Rc::new(#wrap),
                            |#value: &::std::rc::Rc<#service>, exposed: #path::services::__private::Exposed| {
                                exposed #(.local_contract::<#contracts>({
                                    let contract: ::std::rc::Rc<#service> = ::std::rc::Rc::clone(#value);
                                    contract
                                }))*
                            },
                            #shutdown_function,
                        ))
                    })
                }
            };
            let descriptor = if lifetime == Lifetime::Singleton {
                quote!(#path::services::Descriptor::singleton(#label, #keys, Self::REQUIREMENTS, #lazy, Self::#build_name))
            } else {
                quote!(#path::services::Descriptor::scoped(#label, #keys, Self::REQUIREMENTS, #takes_request, Self::#build_name))
            };
            (build, descriptor)
        }
    };
    if shutdown {
        factory_generics
            .make_where_clause()
            .predicates
            .push(parse_quote!(#service: #path::services::Shutdown));
    }
    let (factory_impl, _, factory_where) = factory_generics.split_for_impl();
    let attribute = lifetime.attribute();
    let documentation = format!("Registers the `{name}` {attribute} factory: pass `{name}()` to `Registrar::add`.");

    Ok(quote! {
        #(#configuration)*
        #(#lint_attributes)*
        #[doc(hidden)]
        #visibility struct #adapter #retained #where_clause {
            _private: ::core::marker::PhantomData<fn() -> (#(*const #type_parameters,)*)>,
        }

        #(#configuration)*
        #(#lint_attributes)*
        #(#public_attributes)*
        #[doc = ""]
        #[doc = #documentation]
        #[inline]
        #[must_use]
        #visibility const fn #name #retained () -> #adapter #type_generics #where_clause {
            #adapter { _private: ::core::marker::PhantomData }
        }

        #(#configuration)*
        impl #impl_generics #adapter #type_generics #where_clause {
            /// Calls the factory directly with explicit dependencies, without registering it.
            #(#lint_attributes)*
            #visibility #call {
                self.#invoke_name(#(#parameters),*)#awaited
            }

            #invoke {
                // Preserve the original function's parameter patterns and attributes.
                #function
                #name #turbofish (#(#parameters),*)#awaited
            }
        }

        #(#configuration)*
        impl #factory_impl #adapter #type_generics #factory_where {
            const REQUIREMENTS: &'static [#path::services::Requirement] = &[#(#requirements),*];

            #build
        }

        #(#configuration)*
        #[automatically_derived]
        impl #factory_impl #path::services::Factory for #adapter #type_generics #factory_where {
            type Service = #service;

            fn descriptor(self) -> #path::services::Descriptor {
                #descriptor
            }
        }
    })
}
