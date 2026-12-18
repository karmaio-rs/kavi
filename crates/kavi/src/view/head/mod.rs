//! Head metadata: the title, description, social cards, icons, and
//! structured data in a page's `<head>`.
//!
//! Search crawlers and link previews read the first HTML response, so the
//! head renders on the server. A layout renders it with `{{ head() }}`:
//!
//! ```html
//! <head>
//!     <meta charset="utf-8">
//!     <meta name="viewport" content="width=device-width, initial-scale=1">
//!     {{ head() }}
//! </head>
//! ```
//!
//! A [`Head`] describes metadata, and layers combine, lowest first:
//!
//! 1. The application's name, as the title of a page without one.
//! 2. The defaults from
//!    [`Configuration::with_head`](crate::foundation::Configuration::with_head)
//!    and providers' [`head`](crate::service::Provider::head) hooks.
//! 3. Route groups' heads, then the route's, from `.with_head(..)`.
//! 4. Each [`merge`] during the request, in order, for middleware.
//! 5. The head of the view being rendered, from
//!    [`View::with_head`](crate::view::View::with_head).
//! 6. On an error, the status reason as the title, then
//!    [`HeadConfig::errors`] and [`HeadConfig::error`].
//!
//! A higher layer replaces a tag and keeps the lower layers' other tags. A
//! page's Open Graph images, videos, and audio replace the defaults' own.
//!
//! A page sets its head on its view:
//!
//! ```rust
//! use kavi::view::head::Head;
//! use kavi::view::{IntoView, View, view};
//!
//! async fn about() -> View {
//!     view("about", ()).with_head(Head::new().title("About").description("Who we are."))
//! }
//! ```
//!
//! Head metadata needs the `views` feature.

mod config;
mod element;
mod render;
mod resolve;
pub mod schema;

use std::{cell::RefCell, sync::Arc};

use indexmap::IndexMap;

pub use self::config::HeadConfig;
pub(crate) use self::config::Heads;
use self::element::{Element, Key};
pub use self::element::{
    Feed, Icon, ImagePreview, ImageType, Link, Media, Meta, OgAudio, OgImage, OgType, OgVideo, Preload, Robots,
    TwitterCard, TwitterImage,
};
use self::render::{Page, Urls};
use self::resolve::Layers;
use self::schema::{Schema, SchemaEntry};
use crate::{
    Error,
    context::{self, Context},
    http::{Html, StatusCode},
};

/// Metadata for a page's `<head>`, for any layer: the defaults, a route group, a route,
/// middleware, a view, or an error page.
///
/// Every method takes the head by value and returns it. A head is plain data, so two heads never
/// share state:
///
/// ```rust
/// use kavi::view::head::{Head, Robots};
///
/// let head = Head::new()
///     .title("About")
///     .description("Who we are.")
///     .canonical()
///     .robots([Robots::Index, Robots::Follow]);
/// ```
///
/// Each tag has one entry. [`description`](Self::description) and `meta("description", ..)` write
/// the same entry, so the later call wins and only one tag renders.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[must_use]
pub struct Head {
    title: Option<Title>,
    title_template: Option<TitleTemplate>,
    elements: IndexMap<Key, Element>,
    /// Why the head can't render, held until it renders.
    failure: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Title {
    /// Rendered through the title template, unless it's in the defaults.
    Page(String),
    /// Rendered as written.
    Exact(String),
}

/// A title template, split at its one `%s`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TitleTemplate {
    before: String,
    after: String,
}

impl TitleTemplate {
    fn render(&self, title: &str) -> String {
        format!("{}{title}{}", self.before, self.after)
    }
}

impl Head {
    /// An empty head.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the `<title>`. Unless the title is in the defaults, it renders through the
    /// [title template](Self::title_template), such as `About · Acme`.
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(Title::Page(title.into()));
        self
    }

    /// Sets the `<title>` exactly as written, without the title template.
    pub fn exact_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(Title::Exact(title.into()));
        self
    }

    /// Sets the template that titles render through. The defaults' own title and exact titles
    /// skip the template. `%s` stands for the page's title, and the highest layer's template
    /// wins. Without a template, a title renders as `%s · {app name}`, such as `About · Acme`.
    /// A template of `%s` renders titles as written:
    ///
    /// ```rust
    /// use kavi::view::head::Head;
    ///
    /// let defaults = Head::new().title_template("%s | Acme News");
    /// ```
    ///
    /// A template without exactly one `%s` fails the head's render with a
    /// `500`.
    pub fn title_template(mut self, template: impl Into<String>) -> Self {
        let template = template.into();
        let mut parts = template.split("%s");
        let (Some(before), Some(after), None) = (parts.next(), parts.next(), parts.next()) else {
            self.failure
                .get_or_insert_with(|| format!("the title template `{template}` must contain `%s` exactly once"));
            return self;
        };

        self.title_template = Some(TitleTemplate {
            before: before.to_owned(),
            after: after.to_owned(),
        });
        self
    }

    /// Sets `<meta name="description">`. Open Graph and Twitter descriptions fall back to it.
    pub fn description(self, description: impl Into<String>) -> Self {
        self.meta("description", description)
    }

    /// Adds a canonical link to the current page's URL, without its query string. The URL starts
    /// with the request's origin, as `url()` links in templates do. Outside a request, no
    /// link renders.
    ///
    /// Error pages leave out the canonical link unless the error metadata from
    /// [`HeadConfig::errors`] or [`HeadConfig::error`] sets one.
    pub fn canonical(self) -> Self {
        self.link(Link::current_page("canonical", Vec::new()))
    }

    /// Adds a canonical link to the current page's URL that keeps only the listed query
    /// parameters, in the order listed. Listed parameters that the request doesn't have are left
    /// out, and when none remain, the URL has no `?`. Otherwise, it works like
    /// [`canonical`](Self::canonical).
    ///
    /// On `/blog?utm_source=news&page=2`, this links to `https://example.com/blog?page=2`:
    ///
    /// ```rust
    /// use kavi::view::head::Head;
    ///
    /// let head = Head::new().canonical_with_query(["page"]);
    /// ```
    pub fn canonical_with_query(self, kept: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        let kept = kept.into_iter().map(|name| name.as_ref().to_owned()).collect();

        self.link(Link::current_page("canonical", kept))
    }

    /// Adds a canonical link to `url`. A path, such as `/about`, resolves against the request's
    /// origin. Error pages leave this link out, as they do
    /// for [`canonical`](Self::canonical).
    pub fn canonical_url(self, url: impl Into<String>) -> Self {
        self.link(Link::new("canonical", url))
    }

    /// Sets `<meta name="robots">` from one directive or several, such as `robots(Robots::None)`
    /// or `robots([Robots::NoIndex, Robots::Follow])`.
    pub fn robots(self, robots: impl IntoIterator<Item = Robots>) -> Self {
        let directives: Vec<String> = robots.into_iter().map(Robots::directive).collect();
        self.meta("robots", directives.join(", "))
    }

    /// Asks search engines not to index the page or follow its links, with `noindex, nofollow`.
    pub fn hidden_from_robots(self) -> Self {
        self.robots([Robots::NoIndex, Robots::NoFollow])
    }

    /// Sets `og:type`.
    pub fn og_type(self, kind: OgType) -> Self {
        self.meta("og:type", kind.into_content())
    }

    /// Sets `og:title`. Without it, Open Graph uses the page's title.
    pub fn og_title(self, title: impl Into<String>) -> Self {
        self.meta("og:title", title)
    }

    /// Sets `og:description`. Without it, Open Graph uses the page's description.
    pub fn og_description(self, description: impl Into<String>) -> Self {
        self.meta("og:description", description)
    }

    /// Sets `og:site_name`.
    pub fn og_site_name(self, name: impl Into<String>) -> Self {
        self.meta("og:site_name", name)
    }

    /// Sets `og:locale`, such as `en_US`.
    pub fn og_locale(self, locale: impl Into<String>) -> Self {
        self.meta("og:locale", locale)
    }

    /// Adds an Open Graph image, keyed by its URL as written. A page's images replace the
    /// defaults' images.
    ///
    /// Crawlers need absolute URLs, so a path, such as `/hero.jpg`, resolves against the request's
    /// origin when the head renders. Outside a request, the
    /// path resolves against `APP_URL`. The image's secure URL, videos, audio files, and
    /// [`twitter_image`](Self::twitter_image) resolve the same way.
    pub fn og_image(self, image: impl Into<OgImage>) -> Self {
        self.put(Element::OgMedia(image.into().0))
    }

    /// Adds an Open Graph video, keyed by its URL as written. A page's videos replace the
    /// defaults' videos. A path resolves against the request's origin, as it does for
    /// [`og_image`](Self::og_image).
    pub fn og_video(self, video: impl Into<OgVideo>) -> Self {
        self.put(Element::OgMedia(video.into().0))
    }

    /// Adds an Open Graph audio file, keyed by its URL as written. A page's audio files replace
    /// the defaults' audio files. A path resolves against the request's origin, as it does for
    /// [`og_image`](Self::og_image).
    pub fn og_audio(self, audio: impl Into<OgAudio>) -> Self {
        self.put(Element::OgMedia(audio.into().0))
    }

    /// Sets `twitter:card`. Once a head has any Twitter tag, such as this one, missing Twitter
    /// tags fall back to the Open Graph and document tags.
    pub fn twitter_card(self, card: TwitterCard) -> Self {
        self.meta("twitter:card", card.as_str())
    }

    /// Sets `twitter:site` to the site's handle, such as `@acme`.
    pub fn twitter_site(self, handle: impl Into<String>) -> Self {
        self.meta("twitter:site", handle)
    }

    /// Sets `twitter:creator` to the author's handle.
    pub fn twitter_creator(self, handle: impl Into<String>) -> Self {
        self.meta("twitter:creator", handle)
    }

    /// Sets `twitter:title`. Without it, Twitter uses `og:title`, and then the page's title.
    pub fn twitter_title(self, title: impl Into<String>) -> Self {
        self.meta("twitter:title", title)
    }

    /// Sets `twitter:description`. Without it, Twitter uses `og:description`, and then the page's
    /// description.
    pub fn twitter_description(self, description: impl Into<String>) -> Self {
        self.meta("twitter:description", description)
    }

    /// Sets `twitter:image`. Without it, Twitter uses the first Open Graph image and its alt text.
    /// A path resolves against the request's origin, as it does for [`og_image`](Self::og_image).
    pub fn twitter_image(self, image: impl Into<TwitterImage>) -> Self {
        self.put(Element::TwitterImage(image.into()))
    }

    /// Sets `<meta name="theme-color">`.
    pub fn theme_color(self, color: impl Into<String>) -> Self {
        self.meta("theme-color", color)
    }

    /// Sets `<meta name="theme-color">` for a media query, such as [`Media::Dark`].
    pub fn theme_color_for(self, media: impl Into<Media>, color: impl Into<String>) -> Self {
        self.meta_tag(Meta::name("theme-color", color).media(media))
    }

    /// Sets `<meta name="application-name">`.
    pub fn application_name(self, name: impl Into<String>) -> Self {
        self.meta("application-name", name)
    }

    /// Sets `<meta name="color-scheme">`, such as `light dark`.
    pub fn color_scheme(self, scheme: impl Into<String>) -> Self {
        self.meta("color-scheme", scheme)
    }

    /// Adds `<meta name="mobile-web-app-capable" content="yes">`, so that a page saved to the home
    /// screen opens without the browser's interface.
    pub fn web_app_capable(self) -> Self {
        self.meta("mobile-web-app-capable", "yes")
    }

    /// Adds an icon, keyed by its URL.
    pub fn icon(self, icon: impl Into<Icon>) -> Self {
        self.link(icon.into().link("icon"))
    }

    /// Adds an Apple touch icon, keyed by its URL.
    pub fn apple_touch_icon(self, icon: impl Into<Icon>) -> Self {
        self.link(icon.into().link("apple-touch-icon"))
    }

    /// Sets the URL of the web app manifest.
    pub fn manifest(self, href: impl Into<String>) -> Self {
        self.link(Link::new("manifest", href))
    }

    /// Preloads a resource that the page needs soon. A font preload also gets `crossorigin`.
    pub fn preload(self, href: impl Into<String>, destination: Preload) -> Self {
        self.link(destination.link(href.into()))
    }

    /// Prefetches a resource that a later page may need.
    pub fn prefetch(self, href: impl Into<String>) -> Self {
        self.link(Link::new("prefetch", href))
    }

    /// Connects to an origin early, such as a font host.
    pub fn preconnect(self, href: impl Into<String>) -> Self {
        self.link(Link::new("preconnect", href))
    }

    /// Resolves an origin's DNS early.
    pub fn dns_prefetch(self, href: impl Into<String>) -> Self {
        self.link(Link::new("dns-prefetch", href))
    }

    /// Links to the previous page of a paginated series. Pair it with
    /// [`canonical_with_query`](Self::canonical_with_query) so that each page has its own
    /// canonical URL.
    pub fn prev_page(self, href: impl Into<String>) -> Self {
        self.link(Link::new("prev", href))
    }

    /// Links to the next page of a paginated series.
    pub fn next_page(self, href: impl Into<String>) -> Self {
        self.link(Link::new("next", href))
    }

    /// Links to the page in another language, keyed by its locale, such as
    /// `alternate("fr", "https://example.com/fr")`.
    pub fn alternate(self, locale: impl Into<String>, href: impl Into<String>) -> Self {
        self.link(Link::new("alternate", href).attr("hreflang", locale))
    }

    /// Adds an RSS or Atom feed, keyed by its URL.
    pub fn feed(self, feed: Feed) -> Self {
        self.link(feed.link())
    }

    /// Adds a `<meta>` tag, keyed by its name. Open Graph names, such as `og:locale:alternate` and
    /// `article:author`, render with `property`, and other names render with `name`. A name that
    /// has its own method writes the same entry as that method, so `meta("og:image", url)` is
    /// the same as `og_image(url)`.
    ///
    /// ```rust
    /// use kavi::view::head::Head;
    ///
    /// let head = Head::new().meta("format-detection", "telephone=no");
    /// ```
    pub fn meta(self, name: impl Into<String>, content: impl Into<String>) -> Self {
        self.meta_tag(Meta::auto(name, content))
    }

    /// Adds a `<meta>` tag with an attribute or media query of your choosing.
    ///
    /// ```rust
    /// use kavi::view::head::{Head, Media, Meta};
    ///
    /// let head = Head::new().meta_tag(Meta::name("theme-color", "#111827").media(Media::Dark));
    /// ```
    pub fn meta_tag(self, meta: Meta) -> Self {
        self.put(Element::from_meta(meta))
    }

    /// Adds a `<link>` tag. A link shares its key with the method that writes the same link, so a
    /// `canonical` link replaces the one from [`canonical`](Self::canonical).
    pub fn link(mut self, link: Link) -> Self {
        if let Some(invalid) = link.invalid() {
            self.failure.get_or_insert_with(|| invalid.to_owned());
            return self;
        }
        self.put(Element::Link(link))
    }

    /// Adds JSON-LD structured data, keyed by its content. The schema serializes when you add it,
    /// and any problem with it is reported when the head renders. The
    /// [`head::schema`](crate::view::head::schema) module describes the built-in types.
    pub fn schema(self, schema: impl Schema) -> Self {
        self.put(Element::Schema(SchemaEntry::new(&schema)))
    }

    fn put(mut self, element: Element) -> Self {
        self.elements.insert(element.key(), element);
        self
    }

    /// Lays a higher layer over this one. The higher layer's values win for each single value and
    /// each key, and each key keeps the position where it first appeared.
    pub(crate) fn overlay(mut self, higher: Self) -> Self {
        self.title = higher.title.or(self.title);
        self.title_template = higher.title_template.or(self.title_template);
        self.elements.extend(higher.elements);
        self.failure = self.failure.or(higher.failure);
        self
    }

    /// Why the head can't render, if it can't.
    pub(crate) fn failure(&self) -> Option<&str> {
        self.failure.as_deref()
    }
}

/// Why a head can't be set or rendered.
#[derive(Debug, thiserror::Error)]
enum HeadError {
    #[error("the head's `{layer}` metadata is invalid: {reason}")]
    Config { layer: String, reason: String },
    #[error("`head::merge` can only be used while the application handles a request")]
    NoRequest,
    #[error("the head can't render: {0}")]
    Invalid(String),
    #[error(transparent)]
    Schema(#[from] schema::SchemaProblem),
}

/// The current request's head: what [`merge`] added, and the error status
/// while the error handler renders.
#[derive(Default)]
struct RequestHead(RefCell<RequestLayers>);

#[derive(Default)]
struct RequestLayers {
    merged: Option<Head>,
    status: Option<StatusCode>,
}

/// The heads of the views being rendered, innermost last.
#[derive(Default)]
struct RenderingHeads(RefCell<Vec<Option<Arc<Head>>>>);

/// Merges metadata into the current request's head, for middleware, which
/// runs before the controller and never sees its view. Later calls win. A
/// view's own head, from [`View::with_head`](crate::view::View::with_head),
/// takes precedence over every merge, and error metadata over both.
///
/// ```rust
/// use kavi::{Error, dispatch::middleware};
/// use kavi::dispatch::Next;
/// use kavi::view::head::{self, Head};
/// use kavi::http::{Request, Response};
///
/// #[middleware]
/// async fn preview_robots(request: &mut Request, next: Next<'_>) -> Result<Response, Error> {
///     head::merge(Head::new().hidden_from_robots())?;
///     Ok(next.run(request).await)
/// }
/// ```
///
/// A view renders when its controller returns it, so middleware merges before
/// it calls the next layer. `merge` takes anything that converts into a
/// [`Head`], so a model can describe its own page with
/// `impl From<&Product> for Head`.
///
/// # Errors
/// Returns an internal error outside a request.
pub fn merge(head: impl Into<Head>) -> Result<(), Error> {
    let context = context::current()?;
    if context.request().is_none() {
        return Err(Error::internal(HeadError::NoRequest));
    }
    // Convert before borrowing, because the conversion is application code...
    let head = head.into();
    let slot = context.get_or_insert_with(RequestHead::default);
    let mut layers = slot.0.borrow_mut();
    layers.merged = Some(match layers.merged.take() {
        Some(merged) => merged.overlay(head),
        None => head,
    });
    Ok(())
}

/// Renders the current head as HTML tags, for a template engine of your own.
/// Templates call it as `{{ head() }}`. Outside a request, it renders the
/// defaults without a canonical link.
///
/// # Errors
/// Returns a `500` outside every unit of work, when a head holds a failure
/// such as an invalid title template, or, while `APP_DEBUG` is on, when a
/// JSON-LD schema is invalid. Otherwise an invalid schema is logged and left
/// out.
pub fn render() -> Result<Html, Error> {
    let context = context::current()?;
    render_in(&context).map(Html::raw)
}

/// Renders the head in `context`, including the head of the view being
/// rendered.
pub(crate) fn render_in(context: &Context) -> Result<String, Error> {
    let heads = context.app().services.built::<Heads>()?;
    let view = context
        .get::<RenderingHeads>()
        .and_then(|rendering| rendering.0.borrow().last().cloned().flatten());
    let request = context.get::<RequestHead>();
    let request = request.as_ref().map(|slot| slot.0.borrow());
    let route = context.route();
    let layers = Layers {
        route: route.as_ref().and_then(|route| route.head()),
        merged: request.as_ref().and_then(|layers| layers.merged.as_ref()),
        view: view.as_deref(),
        status: request.as_ref().and_then(|layers| layers.status),
    };

    let error = layers.status.map(|status| heads.error_layer(status));
    let failure = [
        Some(heads.defaults()),
        layers.route,
        layers.merged,
        layers.view,
        error.as_ref(),
    ]
    .into_iter()
    .flatten()
    .find_map(Head::failure);
    if let Some(failure) = failure {
        return Err(Error::internal(HeadError::Invalid(failure.to_owned())));
    }

    let info = context.request();
    let origin = info
        .and_then(context::RequestInfo::origin)
        .map_or_else(|| heads.app_url.clone(), ToString::to_string);
    let origin = origin.trim_end_matches('/').to_owned();
    let page_url = info.map(|info| format!("{origin}{}", info.uri().path()));
    let urls = Urls {
        origin: &origin,
        page: info.zip(page_url.as_deref()).map(|(info, url)| Page {
            url,
            query: info.uri().query().unwrap_or_default(),
        }),
    };

    let resolved = resolve::resolve(&heads, layers);
    let (html, problems) = render::render(&resolved, &urls);
    for problem in problems {
        if heads.debug {
            return Err(Error::internal(HeadError::from(problem)));
        }
        tracing::warn!(target: "kavi::view::head", %problem, "a JSON-LD schema was left out of the head");
    }
    Ok(html)
}

/// Runs `render` with `head` as the head of the view being rendered, so
/// `{{ head() }}` in its templates includes it.
pub(crate) fn rendering<T>(context: &Context, head: Option<Arc<Head>>, render: impl FnOnce() -> T) -> T {
    struct Pop<'a>(&'a RenderingHeads);
    impl Drop for Pop<'_> {
        fn drop(&mut self) {
            self.0.0.borrow_mut().pop();
        }
    }

    let heads = context.get_or_insert_with(RenderingHeads::default);
    heads.0.borrow_mut().push(head);
    let _pop = Pop(&heads);
    render()
}

/// Runs the error handler's `render` with the error's status recorded, so an
/// error page gets the error layer. The status is cleared afterwards, so a
/// page that middleware renders after recovering from the error is ordinary.
/// Outside a unit of work, `render` runs without it.
pub(crate) fn with_error_status<T>(status: StatusCode, render: impl FnOnce() -> T) -> T {
    let Ok(context) = context::current() else {
        return render();
    };
    let slot = context.get_or_insert_with(RequestHead::default);
    let previous = slot.0.borrow_mut().status.replace(status);
    let rendered = render();
    slot.0.borrow_mut().status = previous;
    rendered
}
