//! Combines a request's head layers with the defaults, and fills in the
//! fallbacks.

use std::collections::HashSet;

use indexmap::IndexMap;

use super::config::Heads;
use super::element::{Element, Family, Key, Meta};
use super::{Head, Title};
use crate::http::StatusCode;

/// The layers above the defaults, lowest first.
#[derive(Debug, Default)]
pub(crate) struct Layers<'a> {
    /// The route's head, with its groups' heads beneath it.
    pub(crate) route: Option<&'a Head>,
    /// What [`merge`](super::merge) added during the request.
    pub(crate) merged: Option<&'a Head>,
    /// The head of the view being rendered.
    pub(crate) view: Option<&'a Head>,
    /// The error status, when the error handler is rendering.
    pub(crate) status: Option<StatusCode>,
}

/// A head with its layers combined and its title rendered through its
/// template, ready to render.
#[derive(Debug, Clone)]
pub(crate) struct Resolved {
    pub(super) title: String,
    pub(super) elements: IndexMap<Key, Element>,
}

/// Combines the layers, lowest first: the application's name as the title,
/// the defaults, the route, the merged layer, and the view's head. For an
/// error, the status reason as the title, `errors`, and `error(status)`
/// follow. An error page has no canonical URL, so only a canonical link from
/// the error layer remains.
pub(crate) fn resolve(heads: &Heads, layers: Layers<'_>) -> Resolved {
    let mut page = Head::new();
    for layer in [layers.route, layers.merged, layers.view].into_iter().flatten() {
        page = page.overlay(layer.clone());
    }
    let error = layers.status.map(|status| heads.error_layer(status));
    let drops_canonical = error.as_ref().is_some_and(|error| {
        !error
            .elements
            .values()
            .any(|element| element.family() == Family::Canonical)
    });
    if let Some(error) = error {
        page = page.overlay(error);
    }

    let mut resolved = combine(heads.defaults(), &heads.app_name, page);
    if drops_canonical {
        resolved
            .elements
            .retain(|_, element| element.family() != Family::Canonical);
    }
    resolved.fill_fallbacks();

    resolved
}

/// Lays the page over the defaults. Only this boundary has rules of its own:
/// the defaults' title renders as written, and a page's media replace the
/// defaults' media of the same family.
fn combine(defaults: &Head, app_name: &str, page: Head) -> Resolved {
    let Head {
        title,
        title_template,
        elements: page_elements,
        ..
    } = page;

    let title = match title {
        Some(Title::Page(text)) => match title_template.as_ref().or(defaults.title_template.as_ref()) {
            Some(template) => template.render(&text),
            None => format!("{text} · {app_name}"),
        },
        Some(Title::Exact(text)) => text,
        None => match &defaults.title {
            Some(Title::Page(text) | Title::Exact(text)) => text.clone(),
            None => app_name.to_owned(),
        },
    };

    let replaced: HashSet<Family> = page_elements
        .values()
        .map(Element::family)
        .filter(|family| family.replaces_defaults())
        .collect();
    let mut elements: IndexMap<Key, Element> = defaults
        .elements
        .iter()
        .filter(|(_, element)| !replaced.contains(&element.family()))
        .map(|(key, element)| (key.clone(), element.clone()))
        .collect();
    elements.extend(page_elements);

    Resolved { title, elements }
}

impl Resolved {
    // Only fill families already present, with Open Graph first so Twitter can inherit its values...
    fn fill_fallbacks(&mut self) {
        if self.elements.values().any(|element| element.family().is_open_graph()) {
            self.fallback(Element::Meta(Meta::property("og:title", &self.title)));
            if let Some(description) = self.meta("description") {
                self.fallback(Element::Meta(Meta::property("og:description", description)));
            }
        }

        if self
            .elements
            .values()
            .any(|element| element.family() == Family::Twitter)
        {
            let title = self.meta("og:title").unwrap_or(&self.title);
            self.fallback(Element::Meta(Meta::name("twitter:title", title)));
            if let Some(description) = self.meta("og:description").or_else(|| self.meta("description")) {
                self.fallback(Element::Meta(Meta::name("twitter:description", description)));
            }
            if let Some(image) = self.elements.values().find_map(Element::og_image) {
                self.fallback(Element::TwitterImage(image));
            }
        }
    }

    fn meta(&self, name: &str) -> Option<&str> {
        self.elements.values().find_map(|element| element.meta_content(name))
    }

    fn fallback(&mut self, element: Element) {
        self.elements.entry(element.key()).or_insert(element);
    }
}
