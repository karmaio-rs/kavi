//! Reading `.env` files into an [`Environment`].
//!
//! The syntax is:
//!
//! ```ini
//! # A comment
//! APP_NAME="My Application"
//! MAIL_FROM_NAME="${APP_NAME} Support"
//! DATABASE_URL='postgres://app:s3cr$t@127.0.0.1/app'
//! export LOG_LEVEL=debug   # an inline comment
//! ```
//!
//! - Unquoted values are trimmed, and a `#` after whitespace starts a comment.
//!   Backslashes in them are kept as written.
//! - Double-quoted values may span lines and understand `\n`, `\r`, `\t`,
//!   `\"`, `\\`, and `\$`.
//! - Single-quoted values are kept exactly as written.
//! - `${NAME}` in unquoted and double-quoted values is replaced with the
//!   variable's effective value: the process environment's when it is set
//!   there, otherwise an earlier line's, otherwise nothing.
//!
//! Variables already set in the environment always win over the file. The file
//! is read into memory and never exported to the process, because changing the
//! process environment requires `unsafe` code. Read settings through config
//! sections; libraries that read `std::env` directly don't see `.env` values.

use std::{collections::HashMap, fmt, io, path::Path};

use super::{Environment, environment::Lookup};

/// Every problem found in one `.env` file.
#[derive(Debug)]
pub struct DotenvError {
    path: String,
    problems: Vec<DotenvProblem>,
}

/// One malformed line of a `.env` file.
#[derive(Clone, Debug)]
pub struct DotenvProblem {
    line: usize,
    message: String,
}

impl DotenvProblem {
    /// Returns the 1-based line the problem starts on.
    #[inline]
    pub fn line(&self) -> usize {
        self.line
    }

    /// Describes the problem.
    #[inline]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl DotenvError {
    /// Returns the path of the file.
    #[inline]
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Returns each problem in file order.
    #[inline]
    pub fn problems(&self) -> &[DotenvProblem] {
        &self.problems
    }

    fn unreadable(path: &Path, error: &io::Error) -> Self {
        Self {
            path: path.display().to_string(),
            problems: vec![DotenvProblem {
                line: 0,
                message: format!("the file can't be read: {error}"),
            }],
        }
    }
}

impl fmt::Display for DotenvError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "`{}` is invalid:", self.path)?;
        for problem in &self.problems {
            if problem.line == 0 {
                write!(formatter, "\n  - {}", problem.message)?;
            } else {
                write!(formatter, "\n  - line {}: {}", problem.line, problem.message)?;
            }
        }
        Ok(())
    }
}

impl std::error::Error for DotenvError {}

impl Environment {
    /// Adds the variables of the `.env` file at `path` that aren't already set.
    ///
    /// A missing file adds nothing. The syntax is:
    ///
    /// ```ini
    /// # A comment
    /// APP_NAME="My Application"
    /// MAIL_FROM_NAME="${APP_NAME} Support"
    /// DATABASE_URL='postgres://app:s3cr$t@127.0.0.1/app'
    /// export LOG_LEVEL=debug   # an inline comment
    /// ```
    ///
    /// - Unquoted values are trimmed, and a `#` after whitespace starts a comment.
    ///   Backslashes in them are kept as written.
    /// - Double-quoted values may span lines and understand `\n`, `\r`, `\t`,
    ///   `\"`, `\\`, and `\$`.
    /// - Single-quoted values are kept exactly as written.
    /// - `${NAME}` in unquoted and double-quoted values becomes the variable's
    ///   effective value: the environment's when it is set there, otherwise an
    ///   earlier line's, otherwise nothing.
    ///
    /// Variables already set always win over the file. The file is read into
    /// memory and never exported to the process, because changing the process
    /// environment needs `unsafe` code. Read settings through config sections;
    /// libraries that read `std::env` directly don't see `.env` values. A
    /// leading byte order mark is ignored. When the file assigns a variable more
    /// than once, the last assignment wins.
    ///
    /// # Errors
    /// Returns every malformed line together, or the read error when the file
    /// exists but can't be read.
    pub fn dotenv(self, path: impl AsRef<Path>) -> Result<Self, DotenvError> {
        let path = path.as_ref();
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(self),
            Err(error) => return Err(DotenvError::unreadable(path, &error)),
        };
        self.dotenv_str(&text).map_err(|problems| DotenvError {
            path: path.display().to_string(),
            problems,
        })
    }

    /// Adds variables from `.env` text that aren't already set.
    pub(crate) fn dotenv_str(mut self, text: &str) -> Result<Self, Vec<DotenvProblem>> {
        let parsed = parse(text, &self)?;
        for (name, value) in parsed {
            if matches!(self.lookup(&name), Lookup::Missing) {
                self = self.set(name, value);
            }
        }
        Ok(self)
    }
}

/// Parses the file into its variables in order, interpolating against `process` first.
fn parse(text: &str, process: &Environment) -> Result<Vec<(String, String)>, Vec<DotenvProblem>> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut parser = Parser {
        chars: text.chars().collect(),
        position: 0,
        line: 1,
    };
    let mut variables: Vec<(String, String)> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut problems = Vec::new();
    while !parser.at_end() {
        let line = parser.line;
        match parser.entry(process, &variables, &seen) {
            Ok(Some((name, value))) => match seen.get(&name) {
                Some(&index) => variables[index].1 = value,
                None => {
                    seen.insert(name.clone(), variables.len());
                    variables.push((name, value));
                }
            },
            Ok(None) => {}
            Err(message) => {
                problems.push(DotenvProblem { line, message });
                parser.skip_line();
            }
        }
    }
    if problems.is_empty() {
        Ok(variables)
    } else {
        Err(problems)
    }
}

struct Parser {
    chars: Vec<char>,
    position: usize,
    line: usize,
}

impl Parser {
    fn at_end(&self) -> bool {
        self.position >= self.chars.len()
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.position).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let next = self.peek()?;
        self.position += 1;
        if next == '\n' {
            self.line += 1;
        }
        Some(next)
    }

    fn skip_inline_space(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.bump();
        }
    }

    fn skip_line(&mut self) {
        while let Some(next) = self.bump() {
            if next == '\n' {
                break;
            }
        }
    }

    /// Consumes the rest of a line after a value: whitespace and an optional comment.
    fn end_of_line(&mut self) -> Result<(), String> {
        self.skip_inline_space();
        match self.peek() {
            None => Ok(()),
            Some('\r' | '\n') => {
                self.skip_line();
                Ok(())
            }
            Some('#') => {
                self.skip_line();
                Ok(())
            }
            Some(other) => Err(format!("unexpected `{other}` after the closing quote")),
        }
    }

    fn entry(
        &mut self,
        process: &Environment,
        variables: &[(String, String)],
        seen: &HashMap<String, usize>,
    ) -> Result<Option<(String, String)>, String> {
        self.skip_inline_space();
        match self.peek() {
            None => return Ok(None),
            Some('\r' | '\n' | '#') => {
                self.skip_line();
                return Ok(None);
            }
            _ => {}
        }
        let mut name = self.name();
        if name == "export" && matches!(self.peek(), Some(' ' | '\t')) {
            self.skip_inline_space();
            name = self.name();
        }
        if name.is_empty() {
            return Err("expected a variable name".to_owned());
        }
        if name.starts_with(|first: char| first.is_ascii_digit()) {
            return Err(format!("`{name}` isn't a valid variable name"));
        }
        self.skip_inline_space();
        if self.peek() != Some('=') {
            return Err(format!("expected `=` after `{name}`"));
        }
        self.bump();
        self.skip_inline_space();
        let lookup = |variable: &str| -> String {
            match process.lookup(variable) {
                Lookup::Text(value) => value.to_owned(),
                Lookup::NotUnicode => String::new(),
                Lookup::Missing => seen
                    .get(variable)
                    .map(|&index| variables[index].1.clone())
                    .unwrap_or_default(),
            }
        };
        let value = match self.peek() {
            Some('"') => {
                self.bump();
                let raw = self.double_quoted()?;
                self.end_of_line()?;
                interpolate(&raw, &lookup, Escapes::Encoded)?
            }
            Some('\'') => {
                self.bump();
                let raw = self.single_quoted()?;
                self.end_of_line()?;
                raw
            }
            _ => {
                let raw = self.unquoted();
                interpolate(&raw, &lookup, Escapes::None)?
            }
        };
        Ok(Some((name, value)))
    }

    fn name(&mut self) -> String {
        let mut name = String::new();
        while let Some(next) = self.peek() {
            if next.is_ascii_alphanumeric() || next == '_' || next == '.' {
                name.push(next);
                self.bump();
            } else {
                break;
            }
        }
        name
    }

    fn unquoted(&mut self) -> String {
        let mut value = String::new();
        let mut previous_space = true;
        while let Some(next) = self.peek() {
            if next == '\n' || next == '\r' || (next == '#' && previous_space) {
                break;
            }
            previous_space = next == ' ' || next == '\t';
            value.push(next);
            self.bump();
        }
        self.skip_line();
        value.trim().to_owned()
    }

    /// Reads a double-quoted value up to its closing quote.
    ///
    /// The result is encoded for [`Escapes::Encoded`]: every literal backslash
    /// is written `\\` and every escaped dollar `\$`, so interpolation can tell
    /// an escaped `\${A}` from a backslash followed by `${A}`.
    fn double_quoted(&mut self) -> Result<String, String> {
        let mut value = String::new();
        loop {
            match self.bump() {
                None => return Err("the double-quoted value is never closed".to_owned()),
                Some('"') => return Ok(value),
                Some('\\') => match self.bump() {
                    Some('n') => value.push('\n'),
                    Some('r') => value.push('\r'),
                    Some('t') => value.push('\t'),
                    Some('"') => value.push('"'),
                    Some('\\') => value.push_str("\\\\"),
                    Some('$') => value.push_str("\\$"),
                    Some(other) => {
                        value.push_str("\\\\");
                        value.push(other);
                    }
                    None => return Err("the double-quoted value is never closed".to_owned()),
                },
                Some(other) => value.push(other),
            }
        }
    }

    fn single_quoted(&mut self) -> Result<String, String> {
        let mut value = String::new();
        loop {
            match self.bump() {
                None => return Err("the single-quoted value is never closed".to_owned()),
                Some('\'') => return Ok(value),
                Some(other) => value.push(other),
            }
        }
    }
}

/// How backslashes in a value given to [`interpolate`] are read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Escapes {
    /// Backslashes are literal text.
    None,
    /// `\\` is a literal backslash and `\$` a literal dollar, as
    /// [`Parser::double_quoted`] writes them.
    Encoded,
}

/// Replaces each `${NAME}` with its value.
fn interpolate(raw: &str, lookup: &impl Fn(&str) -> String, escapes: Escapes) -> Result<String, String> {
    let mut value = String::with_capacity(raw.len());
    let mut rest = raw;
    let special: &[char] = match escapes {
        Escapes::None => &['$'],
        Escapes::Encoded => &['$', '\\'],
    };
    while let Some(index) = rest.find(special) {
        value.push_str(&rest[..index]);
        let tail = &rest[index..];
        if escapes == Escapes::Encoded
            && let Some(after) = tail.strip_prefix("\\$").or_else(|| tail.strip_prefix("\\\\"))
        {
            value.push_str(&tail[1..2]);
            rest = after;
        } else if let Some(after) = tail.strip_prefix("${") {
            let Some(end) = after.find('}') else {
                return Err("`${` is never closed with `}`".to_owned());
            };
            let name = &after[..end];
            if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.') {
                return Err(format!("`${{{name}}}` isn't a valid variable reference"));
            }
            value.push_str(&lookup(name));
            rest = &after[end + 1..];
        } else {
            let mut chars = tail.chars();
            if let Some(first) = chars.next() {
                value.push(first);
            }
            rest = chars.as_str();
        }
    }
    value.push_str(rest);
    Ok(value)
}
