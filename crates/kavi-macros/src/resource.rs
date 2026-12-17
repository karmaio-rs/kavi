//! `resource!(photos)`: registers a module's controllers named after the
//! resource actions.

use proc_macro2::{Span, TokenStream};
use quote::{format_ident, quote, quote_spanned};
use syn::{Ident, UseTree, ext::IdentExt};

const ACTIONS: [&str; 7] = ["index", "create", "store", "show", "edit", "update", "destroy"];

pub(crate) fn expand(tree: UseTree) -> syn::Result<TokenStream> {
    let mut path = Vec::new();
    let mut tree = &tree;
    let listed: Option<Vec<&Ident>> = loop {
        match tree {
            UseTree::Path(segment) => {
                path.push(&segment.ident);
                tree = &segment.tree;
            }
            UseTree::Name(name) => {
                path.push(&name.ident);
                break None;
            }
            UseTree::Group(group) => {
                break Some(
                    group
                        .items
                        .iter()
                        .map(|item| match item {
                            UseTree::Name(name) => Ok(&name.ident),
                            other => Err(syn::Error::new_spanned(
                                other,
                                "list the module's controllers by their action names, such as `photos::{index, show}`",
                            )),
                        })
                        .collect::<syn::Result<_>>()?,
                );
            }
            other => {
                return Err(syn::Error::new_spanned(
                    other,
                    "name the controllers' module, such as `resource!(photos)`, or list its actions, such as `resource!(photos::{index, show})`",
                ));
            }
        }
    };
    let name = name(&path).ok_or_else(|| {
        syn::Error::new_spanned(
            path.last().expect("a use tree names at least one segment"),
            "name the controllers' module, such as `resource!(photos)`",
        )
    })?;
    let resource = match listed {
        Some(controllers) => listed_actions(&path, controllers)?,
        None => found_actions(&path),
    };
    // Route files name their router `route`, as in `fn routes(route: &mut Router)`.
    let route = Ident::new("route", Span::call_site());
    Ok(quote! {
        #route.resource(#name, #resource)
    })
}

/// The resource's name: the module path after any `controllers` module, with
/// `crate`, `self`, and `super` left out, segments joined by `.` and
/// underscores written as hyphens.
fn name(path: &[&Ident]) -> Option<String> {
    let segments: Vec<String> = path.iter().map(|segment| segment.unraw().to_string()).collect();
    let start = segments
        .iter()
        .rposition(|segment| segment == "controllers")
        .map_or(0, |controllers| controllers + 1);
    let segments: Vec<String> = segments[start..]
        .iter()
        .skip_while(|segment| ["crate", "self", "super"].contains(&segment.as_str()))
        .map(|segment| segment.replace('_', "-"))
        .collect();
    let invalid = segments.is_empty()
        || segments
            .iter()
            .any(|segment| ["crate", "self", "super"].contains(&segment.as_str()));
    (!invalid).then(|| segments.join("."))
}

fn listed_actions(module: &[&Ident], controllers: Vec<&Ident>) -> syn::Result<TokenStream> {
    let mut seen = Vec::new();
    let mut actions = Vec::new();
    for controller in controllers {
        let name = controller.to_string();
        if !ACTIONS.contains(&name.as_str()) {
            return Err(syn::Error::new_spanned(
                controller,
                format!(
                    "`{name}` isn't a resource action: they're `index`, `create`, `store`, `show`, `edit`, `update` and `destroy`; register other controllers with `route.get(..)` and the like"
                ),
            ));
        }
        if seen.contains(&name) {
            return Err(syn::Error::new_spanned(controller, format!("`{name}` is listed twice")));
        }
        seen.push(name);
        actions.push(quote_spanned!(controller.span()=> .#controller(#(#module::)*#controller)));
    }
    Ok(quote! {
        ::kavi::routing::Resource::new() #(#actions)*
    })
}

/// Probes the module for each action's controller.
///
/// Constants named after the actions stand for missing controllers. A glob
/// import of the module in an inner block shadows them with the module's
/// controllers, which are values too. Method resolution then picks
/// `__SkipAction` for a missing controller and `__AddAction` for a present one.
/// The constants live inside the block, so no item named after a controller is
/// added to the caller's module.
fn found_actions(module: &[&Ident]) -> TokenStream {
    let names: Vec<Ident> = ACTIONS.iter().map(|action| format_ident!("{action}")).collect();
    let variants: Vec<Ident> = ACTIONS
        .iter()
        .map(|action| format_ident!("{}{}", action[..1].to_uppercase(), &action[1..]))
        .collect();
    quote! {
        {
            #(
                #[allow(non_upper_case_globals, dead_code)]
                const #names: ::kavi::__private::routing::__Missing = ::kavi::__private::routing::__Missing;
            )*
            {
                #[allow(unused_imports)]
                use #(#module)::*::*;
                #[allow(unused_imports)]
                use ::kavi::__private::routing::{__AddAction as _, __SkipAction as _};
                let __kavi_resource = ::kavi::routing::Resource::new();
                #(
                    let __kavi_resource = (&::kavi::__private::routing::__Probe(#names))
                        .__action(__kavi_resource, ::kavi::routing::Action::#variants);
                )*
                __kavi_resource
            }
        }
    }
}
