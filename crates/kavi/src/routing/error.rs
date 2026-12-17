use std::{fmt, panic::Location};

use crate::http::{Method, Uri, uri};

/// Every problem found while compiling route declarations.
///
/// Compilation does not stop at the first problem: patterns, constraints,
/// conflicts, resources, and missing services are all checked, so one
/// failed build lists everything that needs fixing. No partially compiled
/// table is ever exposed.
#[derive(Debug, thiserror::Error)]
#[error("{}", ProblemList(.problems))]
pub struct BuildError {
    problems: Vec<RouteProblem>,
}

impl BuildError {
    /// Collects problems into an error, or returns `None` when there are none.
    pub(crate) fn from_problems(problems: Vec<RouteProblem>) -> Option<Self> {
        (!problems.is_empty()).then_some(Self { problems })
    }

    /// Returns the problems in the order they were found.
    #[inline]
    pub fn problems(&self) -> &[RouteProblem] {
        &self.problems
    }

    /// Returns the problems, to be merged into a larger report.
    #[inline]
    pub(crate) fn into_problems(self) -> Vec<RouteProblem> {
        self.problems
    }
}

/// One problem with the application's route declarations.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum RouteProblem {
    /// A path or constraint is malformed.
    #[error("invalid route pattern {path:?} at {location}: {source}")]
    Pattern {
        /// The route's path, as declared.
        path: String,
        /// Where the route was declared.
        location: &'static Location<'static>,
        /// Why the pattern is invalid.
        #[source]
        source: super::PatternError,
    },
    /// Two declarations for one method can't be told apart.
    #[error("conflicting {method} pattern {path:?} at {second}, previously registered at {first}")]
    Conflict {
        /// The route's path, as declared.
        path: String,
        /// The method registered twice.
        method: Method,
        /// Where the first declaration is.
        first: &'static Location<'static>,
        /// Where the later declaration is.
        second: &'static Location<'static>,
    },
    /// A method is registered twice for one path.
    #[error("duplicate {method} on {path:?} at {second}, previously registered at {first}")]
    DuplicateMethod {
        /// The route's path, as declared.
        path: String,
        /// The method registered twice.
        method: Method,
        /// Where the first declaration is.
        first: &'static Location<'static>,
        /// Where the later declaration is.
        second: &'static Location<'static>,
    },
    /// A route registers no methods.
    #[error("no methods registered on {path:?} at {location}")]
    EmptyRoute {
        /// The route's path, as declared.
        path: String,
        /// Where the route was declared.
        location: &'static Location<'static>,
    },
    /// A resource's name or settings are invalid.
    #[error("invalid resource {name:?} at {location}: {reason}")]
    InvalidResource {
        /// The resource's name.
        name: String,
        /// Where the route was declared.
        location: &'static Location<'static>,
        /// Why the declaration is invalid.
        reason: String,
    },
    /// A controller's parameter type doesn't match its route's captures.
    #[error("`{handler}` at {location} declares parameters that don't match {path:?}: {reason}")]
    Params {
        /// The route's path, as declared.
        path: String,
        /// The controller's path.
        handler: &'static str,
        /// Where the route was declared.
        location: &'static Location<'static>,
        /// Why the declaration is invalid.
        reason: String,
    },
    /// A redirect's destination doesn't fit its route.
    #[error("redirect from {path:?} to {to:?} at {location}: {reason}")]
    Redirect {
        /// The route's path, as declared.
        path: String,
        /// The redirect's destination.
        to: String,
        /// Where the route was declared.
        location: &'static Location<'static>,
        /// Why the declaration is invalid.
        reason: String,
    },
    /// A group prefix contains a catch-all or optional capture, which must end a path.
    #[error("group prefix {path:?} at {location} contains a capture that must end the path")]
    TerminalPrefix {
        /// The route's path, as declared.
        path: String,
        /// Where the route was declared.
        location: &'static Location<'static>,
    },
    /// A route's, group's, or resource's head metadata can't render, such as
    /// a title template without `%s`.
    #[cfg(feature = "views")]
    #[error("invalid head metadata for {path:?} at {location}: {reason}")]
    Head {
        /// The route's path, as declared.
        path: String,
        /// Where the route was declared.
        location: &'static Location<'static>,
        /// Why the declaration is invalid.
        reason: String,
    },
    /// A controller or middleware needs a service nothing registers.
    #[error("{0}")]
    MissingService(MissingService),
}

/// A controller or middleware whose declared service is not registered.
#[derive(Clone, Debug)]
pub struct MissingService {
    /// The controller or middleware.
    pub handler: &'static str,
    /// The missing service type.
    pub service: &'static str,
    /// Where the controller or middleware was registered.
    pub location: &'static Location<'static>,
}

impl fmt::Display for MissingService {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "`{}` is not registered; `{}` ({}) needs it",
            self.service, self.handler, self.location
        )
    }
}

/// Formats a "did you mean" hint.
fn suggest(suggestion: Option<&str>) -> String {
    suggestion.map_or_else(String::new, |suggestion| format!("; did you mean `{suggestion}`?"))
}

struct ProblemList<'a>(&'a [RouteProblem]);

impl fmt::Display for ProblemList<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            [only] => write!(formatter, "{only}"),
            problems => {
                write!(formatter, "the routes have {} problems:", problems.len())?;
                for problem in problems {
                    write!(formatter, "\n  - {problem}")?;
                }
                Ok(())
            }
        }
    }
}

/// A route value, binding, origin, or generated URI is invalid.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum UrlError {
    /// No controller's path ends with this name.
    #[error("no route is handled by a controller named `{name}`{}", suggest(.suggestion.as_deref()))]
    UnknownRoute {
        /// The name that was looked up.
        name: String,
        /// A controller whose path ends with the name's last segment, if any.
        suggestion: Option<String>,
    },
    /// Controllers on several routes end with this name.
    #[error("`{name}` could name {}; write more of the controller's path", candidates.join(", "))]
    AmbiguousName {
        /// The name that was looked up.
        name: String,
        /// The paths of the controllers it could name.
        candidates: Vec<String>,
    },
    /// The controller isn't registered on any route.
    #[error("`{handler}` is not registered on any route")]
    UnknownHandler {
        /// The controller's path.
        handler: String,
    },
    /// The controller is registered on several routes, so it doesn't identify one.
    #[error(
        "`{handler}` is registered on {routes} routes, so it doesn't identify one; give each route its own controller"
    )]
    AmbiguousHandler {
        /// The controller's path.
        handler: String,
        /// How many routes the controller handles.
        routes: usize,
    },
    /// A required capture was not supplied.
    #[error("missing route parameter {name:?}")]
    MissingParameter {
        /// The parameter's name.
        name: String,
    },
    /// An optional capture was supplied after an earlier one was left out.
    #[error("route parameter {name:?} can't be filled while {omitted:?} before it is left out")]
    OmittedParameter {
        /// The parameter that was given.
        name: String,
        /// The earlier parameter that was left out.
        omitted: String,
    },
    /// A domain capture's value can't be a single host label.
    #[error("route parameter {name:?} is {value:?}, which isn't a single host label")]
    InvalidHostLabel {
        /// The parameter's name.
        name: String,
        /// The value given.
        value: String,
    },
    /// A value can't fill its parameter, such as a model without the field
    /// the capture names.
    #[error("route parameter {name:?} can't be filled: {reason}")]
    InvalidParameter {
        /// The parameter's name.
        name: String,
        /// Why the declaration is invalid.
        reason: String,
    },
    /// More positional values were given than the route has parameters.
    #[error("{extra} more positional value(s) than the route has parameters")]
    TooManyParameters {
        /// How many values are left over.
        extra: usize,
    },
    /// A capture value is empty.
    #[error("empty route parameter {name:?}")]
    EmptyParameter {
        /// The parameter's name.
        name: String,
    },
    /// A capture does not satisfy its constraint.
    #[error("route parameter {name:?} does not satisfy {constraint:?}")]
    ConstraintMismatch {
        /// The parameter's name.
        name: String,
        /// The constraint's pattern.
        constraint: String,
    },
    /// A parameter could not be formatted into the path.
    #[error("failed to format a route parameter: {0}")]
    Formatting(#[from] std::fmt::Error),
    /// The generated path is not a valid URI.
    #[error("invalid generated URI: {0}")]
    InvalidUri(#[from] uri::InvalidUri),
    /// The origin is not an HTTP(S) authority with an empty or root path and no query or user information.
    #[error("invalid URL origin {origin}")]
    InvalidOrigin {
        /// The origin given.
        origin: Uri,
    },
    /// The generated absolute URL has invalid URI components.
    #[error("invalid generated URL: {0}")]
    InvalidUriParts(#[from] uri::InvalidUriParts),
}
