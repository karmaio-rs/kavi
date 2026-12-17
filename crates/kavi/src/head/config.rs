use std::collections::HashMap;

use super::{Head, HeadError};
use crate::{Error, config::AppConfig, http::StatusCode};

/// The application's head layers, configured with
/// [`Configuration::with_head`](crate::foundation::Configuration::with_head)
/// and a provider's [`head`](crate::service::Provider::head) hook.
///
/// Each call merges into what earlier calls set. Providers run first, so the
/// application's settings win.
#[derive(Debug, Default)]
pub struct HeadConfig {
    defaults: Head,
    errors: Head,
    statuses: HashMap<StatusCode, Head>,
}

impl HeadConfig {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Merges `head` into the defaults, the lowest layer, which applies to
    /// every route and page.
    ///
    /// The defaults' title renders as written. A title from any other layer
    /// renders through the [title template](Head::title_template). The
    /// defaults' Open Graph images, videos, and audio files show only on pages
    /// with none of that kind of their own.
    pub fn defaults(&mut self, head: Head) -> &mut Self {
        self.defaults = std::mem::take(&mut self.defaults).overlay(head);
        self
    }

    /// Merges `head` into the metadata of every error page. Error metadata
    /// takes precedence over route and page metadata.
    ///
    /// It applies to pages the error handler renders, from a failed request.
    /// A view a controller returns with an error status, as in
    /// `view("errors.gone", ()).with_status(StatusCode::GONE)`, is an
    /// ordinary page and sets its own head.
    pub fn errors(&mut self, head: Head) -> &mut Self {
        self.errors = std::mem::take(&mut self.errors).overlay(head);
        self
    }

    /// Merges `head` into the metadata of one error status. It takes
    /// precedence over [`errors`](Self::errors).
    pub fn error(&mut self, status: StatusCode, head: Head) -> &mut Self {
        let layer = self.statuses.remove(&status).unwrap_or_default().overlay(head);
        self.statuses.insert(status, layer);
        self
    }

    /// Finishes the configuration. A configured head that can't render, such
    /// as one with a title template without `%s`, stops the application from
    /// starting rather than failing every page.
    pub(crate) fn finish(self, app: &AppConfig) -> Result<Heads, Error> {
        let mut statuses: Vec<_> = self.statuses.iter().collect();
        statuses.sort_by_key(|(status, _)| status.as_u16());
        let layers = [("defaults", &self.defaults), ("errors", &self.errors)]
            .into_iter()
            .map(|(name, head)| (name.to_owned(), head))
            .chain(
                statuses
                    .into_iter()
                    .map(|(status, head)| (format!("error({status})"), head)),
            );
        for (name, head) in layers {
            if let Some(failure) = head.failure() {
                return Err(Error::internal(HeadError::Config {
                    layer: name,
                    reason: failure.to_owned(),
                }));
            }
        }
        Ok(Heads {
            config: self,
            app_name: app.name.clone(),
            app_url: app.url.to_string(),
            debug: app.debug,
        })
    }

    /// An error page's layer: the status reason as the title, then the
    /// metadata for every error, then the metadata for this status.
    fn error_layer(&self, status: StatusCode) -> Head {
        let layer = Head::new()
            .title(status.canonical_reason().unwrap_or("Error"))
            .overlay(self.errors.clone());

        match self.statuses.get(&status) {
            Some(head) => layer.overlay(head.clone()),
            None => layer,
        }
    }
}

/// The finished head configuration, with what rendering reads from the
/// application's config. Built once per process and read by every worker.
#[derive(Debug)]
pub(crate) struct Heads {
    config: HeadConfig,
    pub(crate) app_name: String,
    pub(crate) app_url: String,
    pub(crate) debug: bool,
}

impl Heads {
    pub(crate) fn defaults(&self) -> &Head {
        &self.config.defaults
    }

    pub(crate) fn error_layer(&self, status: StatusCode) -> Head {
        self.config.error_layer(status)
    }
}
