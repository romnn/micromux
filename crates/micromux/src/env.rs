//! Dotenv loading and `${VAR}` interpolation for configured values.
//!
//! [`interpolate`] is the single substitution primitive behind every configured value that
//! accepts a variable reference.
//! It knows nothing about which field a value came from; [`crate::service`] owns that mapping
//! and decides which environment each field sees.

use indexmap::IndexMap;
use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};

const MAX_ENV_FILE_BYTES: usize = 4 * 1024 * 1024;

/// Deepest `${A:-${B:-…}}` nesting accepted inside a default value.
///
/// Defaults are interpolated recursively, so an adversarial value could otherwise recurse as
/// deep as the 4 MiB config limit allows.
const MAX_DEFAULT_NESTING: usize = 16;

/// Errors from reading and parsing environment files.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A dotenv line does not contain a key-value separator.
    #[error("invalid env file line {line}: missing '='")]
    MissingSeparator {
        /// One-based line number.
        line: usize,
    },
    /// A dotenv line contains an empty key.
    #[error("invalid env file line {line}: empty key")]
    EmptyKey {
        /// One-based line number.
        line: usize,
    },
    /// An environment file could not be read.
    #[error("failed to read env file {}: {source}", path.display())]
    ReadFile {
        /// Path of the unreadable file.
        path: PathBuf,
        /// Underlying filesystem error.
        #[source]
        source: std::io::Error,
    },
    /// An environment file contains invalid dotenv syntax.
    #[error("failed to parse env file {}: {source}", path.display())]
    ParseFile {
        /// Path of the invalid file.
        path: PathBuf,
        /// Underlying dotenv error.
        #[source]
        source: Box<Self>,
    },
    /// An environment file exceeded the supported size.
    #[error(
        "environment file {} exceeds the {MAX_ENV_FILE_BYTES} byte limit",
        path.display()
    )]
    FileTooLarge {
        /// Path of the oversized file.
        path: PathBuf,
    },
}

/// A variable reference in a configured value could not be substituted.
///
/// The variant names the defect precisely so the caller can point the author at the fix.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InterpolationError {
    /// The referenced variable has no value in the environment the value is resolved against.
    #[error("variable `{variable}` is not set")]
    Unset {
        /// Name of the referenced variable.
        variable: String,
    },
    /// A `${` reference has no closing brace.
    #[error("unterminated `${{` reference")]
    Unterminated,
    /// A braced reference is not one of the supported forms.
    #[error("invalid variable reference `${{{reference}}}`")]
    InvalidReference {
        /// Text between the braces.
        reference: String,
    },
    /// A braced reference uses a shell operator micromux does not implement.
    #[error("the `{operator}` operator is not supported; use `:-` or `-` for a default")]
    UnsupportedOperator {
        /// The operator as written, such as `:+` or `:?`.
        operator: String,
    },
    /// Default values nest deeper than the supported limit.
    #[error("variable defaults nest deeper than {MAX_DEFAULT_NESTING} levels")]
    NestingTooDeep,
}

/// A value inside an environment map could not be interpolated.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("value of `{key}`")]
pub struct ValueError {
    /// Key whose value failed to interpolate.
    pub key: String,
    /// The failing reference.
    #[source]
    pub source: InterpolationError,
}

/// Ordered environment entries, as loaded from dotenv files or configured inline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvMap {
    inner: IndexMap<String, String>,
}

impl Default for EnvMap {
    fn default() -> Self {
        Self::new()
    }
}

impl EnvMap {
    pub fn new() -> Self {
        Self {
            inner: IndexMap::new(),
        }
    }

    pub fn insert(&mut self, key: impl Into<String>, value: impl Into<String>) {
        self.inner.insert(key.into(), value.into());
    }

    pub fn extend(&mut self, other: EnvMap) {
        self.inner.extend(other.inner);
    }

    /// The entries in order.
    pub fn iter(&self) -> indexmap::map::Iter<'_, String, String> {
        self.inner.iter()
    }
}

impl IntoIterator for EnvMap {
    type Item = (String, String);
    type IntoIter = indexmap::map::IntoIter<String, String>;

    fn into_iter(self) -> Self::IntoIter {
        self.inner.into_iter()
    }
}

/// A dotenv value as written, without its quotes and before variable substitution.
///
/// [`expand_env_values`] reads each kind by its own rules.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawValue {
    /// A value whose references are substituted.
    Unquoted(String),
    /// A value whose backslash escapes are undone and whose references are substituted.
    DoubleQuoted(String),
    /// A value that is taken verbatim.
    SingleQuoted(String),
}

/// Ordered dotenv entries whose references have not been substituted yet.
///
/// Only [`expand_env_values`] turns one into an [`EnvMap`], so a loaded file cannot reach a
/// process with its references unresolved or its quoting undone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawEnvMap {
    inner: IndexMap<String, RawValue>,
}

impl RawEnvMap {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, key: impl Into<String>, value: RawValue) {
        self.inner.insert(key.into(), value);
    }

    pub fn extend(&mut self, other: RawEnvMap) {
        self.inner.extend(other.inner);
    }
}

fn strip_export_prefix(line: &str) -> &str {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed
        .strip_prefix("export")
        .and_then(|s| s.strip_prefix(char::is_whitespace))
    {
        rest.trim_start()
    } else {
        trimmed
    }
}

/// Takes one value off the front of `text`, which starts right after the value's `=`, and returns
/// it with the lines after it.
///
/// A quoted value ends at its closing quote, see [`split_at_closing_quote`], and what follows on
/// that line is dropped.
/// Any other value ends with its line, or at the first `#` after whitespace, which starts a
/// comment; a quote that nothing closes is part of such a value.
fn take_value(text: &str) -> (RawValue, &str) {
    let start = text.trim_start_matches([' ', '\t']);
    if let Some((value, rest)) = start
        .strip_prefix('\'')
        .and_then(|value| split_at_closing_quote(value, '\''))
    {
        return (
            RawValue::SingleQuoted(value.to_string()),
            following_lines(rest),
        );
    }
    if let Some((value, rest)) = start
        .strip_prefix('"')
        .and_then(|value| split_at_closing_quote(value, '"'))
    {
        return (
            RawValue::DoubleQuoted(value.to_string()),
            following_lines(rest),
        );
    }
    let (line, rest) = text.split_once('\n').unwrap_or((text, ""));
    let value = line
        .match_indices('#')
        .filter_map(|(index, _)| line.get(..index))
        .find(|before| before.ends_with(char::is_whitespace))
        .unwrap_or(line);
    (RawValue::Unquoted(value.trim().to_string()), rest)
}

/// What follows the rest of the current line in `rest`.
fn following_lines(rest: &str) -> &str {
    rest.split_once('\n').map_or("", |(_, lines)| lines)
}

/// Splits `input`, which follows an opening `quote`, at the quote that closes it: the next one,
/// except that a backslash escapes one in double quotes.
///
/// On a later line only a comment may follow the closing quote.
/// Otherwise nothing closes the value, so a stray quote does not take in the assignments after it.
fn split_at_closing_quote(input: &str, quote: char) -> Option<(&str, &str)> {
    let mut chars = input.char_indices();
    let closing = loop {
        match chars.next()? {
            (_, '\\') if quote == '"' => {
                chars.next();
            }
            (index, ch) if ch == quote => break index,
            _ => {}
        }
    };
    let (value, rest) = (input.get(..closing)?, input.get(closing + 1..)?);
    let after = rest.lines().next().unwrap_or_default().trim_start();
    let closes = !value.contains('\n') || after.is_empty() || after.starts_with('#');
    closes.then_some((value, rest))
}

/// Parse dotenv text into its entries, without substituting any variable reference yet.
///
/// # Errors
///
/// Returns [`Error::MissingSeparator`] or [`Error::EmptyKey`] naming the offending line.
pub fn parse_dotenv(contents: &str) -> Result<RawEnvMap, Error> {
    // A value that spans lines must not depend on how the file ends its lines.
    let contents = contents.replace("\r\n", "\n");
    let mut env = RawEnvMap::new();
    let mut rest = contents.as_str();

    while !rest.is_empty() {
        let (line, following) = rest.split_once('\n').unwrap_or((rest, ""));
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            rest = following;
            continue;
        }

        let line_number = || {
            let (parsed, _) = contents.split_at(contents.len() - rest.len());
            parsed.matches('\n').count() + 1
        };
        let (key, _) = line
            .split_once('=')
            .ok_or_else(|| Error::MissingSeparator {
                line: line_number(),
            })?;
        let after_separator = rest.get(key.len() + 1..).unwrap_or_default();
        let key = strip_export_prefix(key).trim();
        if key.is_empty() {
            return Err(Error::EmptyKey {
                line: line_number(),
            });
        }

        let (value, following) = take_value(after_separator);
        env.insert(key, value);
        rest = following;
    }

    Ok(env)
}

/// Read and parse each dotenv file in order into one unexpanded map, later files overriding
/// earlier ones.
///
/// # Errors
///
/// Returns [`Error::ReadFile`], [`Error::FileTooLarge`], or [`Error::ParseFile`] naming the
/// file.
pub fn load_env_files_sync(paths: &[PathBuf]) -> Result<RawEnvMap, Error> {
    let mut env = RawEnvMap::new();
    for path in paths {
        let file = std::fs::File::open(path).map_err(|source| Error::ReadFile {
            path: path.clone(),
            source,
        })?;
        let mut bytes = Vec::new();
        file.take((MAX_ENV_FILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|source| Error::ReadFile {
                path: path.clone(),
                source,
            })?;
        if bytes.len() > MAX_ENV_FILE_BYTES {
            return Err(Error::FileTooLarge { path: path.clone() });
        }
        let content = String::from_utf8(bytes).map_err(|source| Error::ReadFile {
            path: path.clone(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidData, source),
        })?;
        let parsed = parse_dotenv(&content).map_err(|source| Error::ParseFile {
            path: path.clone(),
            source: Box::new(source),
        })?;
        env.extend(parsed);
    }
    Ok(env)
}

/// Interpolate every expandable value of `env` in order, layered over `base`.
///
/// Each value sees `base` plus the already-expanded entries before it, so a file can build on
/// its own earlier lines but never on later ones.
/// Entries for which `is_pinned` holds are dropped unexpanded, so the value `base` already pins
/// stays visible to later lines.
///
/// # Errors
///
/// Returns the first value whose reference cannot be substituted.
pub fn expand_env_values(
    env: &RawEnvMap,
    base: &HashMap<String, String>,
    is_pinned: &dyn Fn(&str) -> bool,
) -> Result<EnvMap, ValueError> {
    let mut current: HashMap<String, String> = base.clone();
    let mut out = EnvMap::new();

    for (key, raw) in &env.inner {
        if is_pinned(key) {
            continue;
        }
        let expanded = match raw {
            RawValue::Unquoted(value) => interpolate_nested(value, &current, Escapes::None, 0),
            RawValue::DoubleQuoted(value) => {
                interpolate_nested(value, &current, Escapes::Backslash, 0)
            }
            RawValue::SingleQuoted(value) => Ok(value.clone()),
        }
        .map_err(|source| ValueError {
            key: key.clone(),
            source,
        })?;
        out.insert(key.clone(), expanded.clone());
        current.insert(key.clone(), expanded);
    }

    Ok(out)
}

/// Variables [`to_dotenv`] cannot write so that every reader reads them back literally.
///
/// It names the variables, never a value, because values may be secrets.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{}", describe_unrepresentable(names, values))]
pub struct UnrepresentableVariables {
    /// Keys that are not POSIX shell names, in the order given.
    pub names: Vec<String>,
    /// Keys whose value no quoting carries through every reader, in the order given.
    pub values: Vec<String>,
}

fn describe_unrepresentable(names: &[String], values: &[String]) -> String {
    let mut problems = Vec::new();
    if !names.is_empty() {
        problems.push(format!("not shell variable names: {}", names.join(", ")));
    }
    if !values.is_empty() {
        problems.push(format!(
            "values no dotenv quoting carries literally: {}",
            values.join(", ")
        ));
    }
    format!(
        "cannot write a dotenv file that every reader takes literally ({})",
        problems.join("; ")
    )
}

/// Render `variables` as a dotenv file that godotenv (go-task's `dotenv:`), Docker Compose's
/// `env_file`, dotenvy, and [`parse_dotenv`] all read back literally, expanding nothing.
///
/// A value is double-quoted with the `\\`, `\"`, `\$`, and `\n` escapes, which all of them undo
/// and none of them expands; every other character, a carriage return or tab included, is
/// written as it is.
/// godotenv misreads a double-quoted value that ends in `"` or `\`: it trims the escaped closing
/// quote, and takes the quote after an escaped backslash for an escaped quote.
/// A value that ends in `"` is single-quoted instead, which all three read verbatim, as long as
/// it contains no `'`, and no carriage return before a line feed, which godotenv turns into a
/// line feed before it parses.
///
/// # Errors
///
/// Returns [`UnrepresentableVariables`] naming every key that is not a POSIX shell name, which
/// godotenv may reject, and every key whose value no quoting carries through all three readers.
/// Such a variable fails the whole file rather than going missing from it, because a reader
/// would then take its value from the next file it loads.
pub fn to_dotenv<'a>(
    variables: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<String, UnrepresentableVariables> {
    let mut text = String::new();
    let mut unrepresentable = UnrepresentableVariables {
        names: Vec::new(),
        values: Vec::new(),
    };
    for (key, value) in variables {
        if !is_shell_name(key) {
            unrepresentable.names.push(key.to_string());
            continue;
        }
        let Some(quoted) = dotenv_value(value) else {
            unrepresentable.values.push(key.to_string());
            continue;
        };
        text.push_str(key);
        text.push('=');
        text.push_str(&quoted);
        text.push('\n');
    }
    if unrepresentable.names.is_empty() && unrepresentable.values.is_empty() {
        Ok(text)
    } else {
        Err(unrepresentable)
    }
}

/// `value` quoted for [`to_dotenv`], or `None` when no quoting reads back literally in every
/// supported reader.
fn dotenv_value(value: &str) -> Option<String> {
    if value.ends_with('\\') {
        return None;
    }
    if value.ends_with('"') {
        // Single quotes carry every character as written, so godotenv's line-ending
        // normalization would reach a carriage return before a line feed.
        return (!value.contains('\'') && !value.contains("\r\n")).then(|| format!("'{value}'"));
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => quoted.push_str(r"\\"),
            '"' => quoted.push_str(r#"\""#),
            '$' => quoted.push_str(r"\$"),
            '\n' => quoted.push_str(r"\n"),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    Some(quoted)
}

/// Whether a POSIX shell can assign `key`: `[A-Za-z_][A-Za-z0-9_]*`.
#[must_use]
pub fn is_shell_name(key: &str) -> bool {
    let mut bytes = key.bytes();
    bytes
        .next()
        .is_some_and(|first| first == b'_' || first.is_ascii_alphabetic())
        && bytes.all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
}

/// Resolve a configured path: expand `~`, substitute variables from `env`, and anchor a relative
/// result at `config_dir`.
///
/// # Errors
///
/// Returns the reference that could not be substituted.
pub fn resolve_path(
    config_dir: &Path,
    raw: &str,
    env: &HashMap<String, String>,
) -> Result<PathBuf, InterpolationError> {
    let expanded = interpolate(&shellexpand::tilde(raw), env)?;
    let path = PathBuf::from(expanded);
    if path.is_absolute() {
        Ok(path)
    } else {
        Ok(config_dir.join(path))
    }
}

/// Substitute variable references in `input` with values from `env`.
///
/// Supported forms are `$VAR`, `${VAR}`, `${VAR:-default}` (default when unset or empty), and
/// `${VAR-default}` (default only when unset).
/// A default may itself contain references.
/// A `$` is only special where a reference starts, directly before `{` or a name; writing `$$`
/// there yields a literal `$` and leaves the reference text alone.
/// Every other `$` (a lone `$$`, `$1`, `$?`, `$(`) is kept as-is so shell syntax in a command
/// passes through untouched.
///
/// # Errors
///
/// Returns [`InterpolationError::Unset`] for a reference without a default whose variable is
/// absent from `env`, and a syntax variant for a malformed reference.
pub fn interpolate(
    input: &str,
    env: &HashMap<String, String>,
) -> Result<String, InterpolationError> {
    interpolate_nested(input, env, Escapes::None, 0)
}

/// Whether a backslash is special in a text that is interpolated.
#[derive(Debug, Clone, Copy)]
enum Escapes {
    /// A backslash is an ordinary character.
    None,
    /// The escapes `\n`, `\r`, `\t`, `\"`, `\\` and `\$` of a double-quoted dotenv value.
    ///
    /// They are undone in the same scan that finds the references, so an escaped `$` never starts
    /// one.
    Backslash,
}

fn interpolate_nested(
    input: &str,
    env: &HashMap<String, String>,
    escapes: Escapes,
    depth: usize,
) -> Result<String, InterpolationError> {
    if depth > MAX_DEFAULT_NESTING {
        return Err(InterpolationError::NestingTooDeep);
    }
    let special: &[char] = match escapes {
        Escapes::None => &['$'],
        Escapes::Backslash => &['$', '\\'],
    };
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    loop {
        let Some(index) = rest.find(special) else {
            out.push_str(rest);
            return Ok(out);
        };
        let (literal, tail) = rest.split_at(index);
        out.push_str(literal);

        // Escape sequence; an unknown one keeps its backslash
        if let Some(escaped) = tail.strip_prefix('\\') {
            let mut chars = escaped.chars();
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(ch @ ('"' | '\\' | '$')) => out.push(ch),
                Some(ch) => out.extend(['\\', ch]),
                None => out.push('\\'),
            }
            rest = chars.as_str();
            continue;
        }
        let after_dollar = tail.strip_prefix('$').unwrap_or(tail);

        // Escaped reference: `$$` directly before a name or `{` yields one literal `$` and
        // leaves the reference text alone.
        // A `$$` anywhere else is not special, so a shell's own `$$` (its pid) survives
        // untouched.
        if let Some(remainder) = after_dollar
            .strip_prefix('$')
            .filter(|remainder| starts_reference(remainder))
        {
            out.push('$');
            rest = remainder;
            continue;
        }

        // Braced reference, possibly with a default
        if let Some(braced) = after_dollar.strip_prefix('{') {
            let (reference, remainder) = split_at_closing_brace(braced)?;
            out.push_str(&resolve_braced_reference(reference, env, escapes, depth)?);
            rest = remainder;
            continue;
        }

        // Bare `$NAME`, or a literal `$` when no name follows
        let name_len = variable_name_len(after_dollar);
        if name_len == 0 {
            out.push('$');
            rest = after_dollar;
            continue;
        }
        let (name, remainder) = after_dollar.split_at(name_len);
        out.push_str(lookup(name, env)?);
        rest = remainder;
    }
}

/// Split `input` at the `}` that closes an already-opened `${`, honoring nested braces.
fn split_at_closing_brace(input: &str) -> Result<(&str, &str), InterpolationError> {
    let mut depth = 0usize;
    for (index, ch) in input.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' if depth == 0 => {
                let (reference, tail) = input.split_at(index);
                return Ok((reference, tail.strip_prefix('}').unwrap_or(tail)));
            }
            '}' => depth -= 1,
            _ => {}
        }
    }
    Err(InterpolationError::Unterminated)
}

fn resolve_braced_reference(
    reference: &str,
    env: &HashMap<String, String>,
    escapes: Escapes,
    depth: usize,
) -> Result<String, InterpolationError> {
    let name_len = variable_name_len(reference);
    let (name, modifier) = reference.split_at(name_len);
    let invalid = || InterpolationError::InvalidReference {
        reference: reference.to_string(),
    };
    if name.is_empty() {
        return Err(invalid());
    }
    if modifier.is_empty() {
        return lookup(name, env).map(str::to_string);
    }
    if let Some(default) = modifier.strip_prefix(":-") {
        return match env.get(name).filter(|value| !value.is_empty()) {
            Some(value) => Ok(value.clone()),
            None => interpolate_nested(default, env, escapes, depth + 1),
        };
    }
    if let Some(default) = modifier.strip_prefix('-') {
        return match env.get(name) {
            Some(value) => Ok(value.clone()),
            None => interpolate_nested(default, env, escapes, depth + 1),
        };
    }
    // Name the shell operators an author might expect, so the fix is obvious.
    if let Some(operator) = [":+", ":?", ":=", "+", "?", "="]
        .into_iter()
        .find(|operator| modifier.starts_with(operator))
    {
        return Err(InterpolationError::UnsupportedOperator {
            operator: operator.to_string(),
        });
    }
    Err(invalid())
}

fn lookup<'a>(name: &str, env: &'a HashMap<String, String>) -> Result<&'a str, InterpolationError> {
    env.get(name)
        .map(String::as_str)
        .ok_or_else(|| InterpolationError::Unset {
            variable: name.to_string(),
        })
}

/// Whether `input` begins with the text of a reference (`{` or a variable name), so a `$` in
/// front of it would start one.
fn starts_reference(input: &str) -> bool {
    input.starts_with('{') || variable_name_len(input) > 0
}

/// Byte length of the leading `[A-Za-z_][A-Za-z0-9_]*` variable name in `input`, or zero.
fn variable_name_len(input: &str) -> usize {
    let mut chars = input.chars();
    let Some(first) = chars.next().filter(|ch| is_var_start(*ch)) else {
        return 0;
    };
    first.len_utf8()
        + chars
            .take_while(|ch| is_var_continue(*ch))
            .map(char::len_utf8)
            .sum::<usize>()
}

fn is_var_start(c: char) -> bool {
    c == '_' || c.is_ascii_alphabetic()
}

fn is_var_continue(c: char) -> bool {
    is_var_start(c) || c.is_ascii_digit()
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre;
    use similar_asserts::assert_eq;

    /// The entries a service gets from a dotenv file with `contents` and no other environment.
    fn read_dotenv(contents: &str) -> eyre::Result<Vec<(String, String)>> {
        let env = expand_env_values(&parse_dotenv(contents)?, &HashMap::new(), &|_| false)?;
        Ok(env.into_iter().collect())
    }

    fn entries(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn dotenv_parse_basic() -> eyre::Result<()> {
        let env = read_dotenv(indoc::indoc! {r"
            FOO=bar
            # comment
            export BAZ=qux
        "})?;
        assert_eq!(env, entries(&[("FOO", "bar"), ("BAZ", "qux")]));
        Ok(())
    }

    fn base_environment(entries: &[(&str, &str)]) -> HashMap<String, String> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_string(), (*value).to_string()))
            .collect()
    }

    #[test]
    fn interpolate_substitutes_bare_and_braced_references() -> eyre::Result<()> {
        let env = base_environment(&[("A", "x"), ("B", "y")]);
        assert_eq!(interpolate("$A-$B", &env)?, "x-y");
        assert_eq!(interpolate("${A}${B}", &env)?, "xy");
        assert_eq!(interpolate("$$A", &env)?, "$A");
        assert_eq!(interpolate("pre${A}post", &env)?, "prexpost");
        Ok(())
    }

    /// Shell syntax that is not a variable reference passes through so a `sh -c` payload keeps
    /// its positional parameters, exit status, pid, and command substitutions.
    #[test]
    fn interpolate_keeps_non_reference_dollars_literal() -> eyre::Result<()> {
        let env = base_environment(&[]);
        for input in [
            "$1",
            "$?",
            "$(date)",
            "$@",
            "cost: 5$",
            "$ ",
            "$",
            "$$",
            "echo $$ > pid; $$$",
        ] {
            assert_eq!(interpolate(input, &env)?, input, "{input}");
        }
        Ok(())
    }

    /// `$$` escapes only where a reference would otherwise start.
    #[test]
    fn dollar_escapes_apply_only_before_references() -> eyre::Result<()> {
        let env = base_environment(&[("A", "x")]);
        assert_eq!(interpolate("$$A $${A} $$_A", &env)?, "$A ${A} $_A");
        assert_eq!(interpolate("$$$A", &env)?, "$$A");
        assert_eq!(interpolate("a$$b", &env)?, "a$b");
        Ok(())
    }

    #[test]
    fn interpolate_reports_the_first_unset_variable() {
        let env = base_environment(&[("A", "x")]);
        assert_eq!(
            interpolate("$A-${MISSING}-$OTHER", &env),
            Err(InterpolationError::Unset {
                variable: "MISSING".to_string()
            })
        );
    }

    #[test]
    fn interpolate_applies_defaults() -> eyre::Result<()> {
        let env = base_environment(&[("SET", "value"), ("EMPTY", ""), ("FALLBACK", "fb")]);

        // `:-` falls back when the variable is unset or empty; `-` only when it is unset.
        assert_eq!(interpolate("${UNSET:-default}", &env)?, "default");
        assert_eq!(interpolate("${EMPTY:-default}", &env)?, "default");
        assert_eq!(interpolate("${SET:-default}", &env)?, "value");
        assert_eq!(interpolate("${UNSET-default}", &env)?, "default");
        assert_eq!(interpolate("${EMPTY-default}", &env)?, "");
        assert_eq!(interpolate("${SET-default}", &env)?, "value");

        // An empty default is the explicit way to ask for an empty substitution.
        assert_eq!(interpolate("[${UNSET:-}]", &env)?, "[]");

        // Defaults may contain references, nested braces, and literal punctuation.
        assert_eq!(interpolate("${UNSET:-${FALLBACK}}", &env)?, "fb");
        assert_eq!(interpolate("${UNSET:-${ALSO:-deep}}", &env)?, "deep");
        assert_eq!(interpolate("${UNSET:-./a-b:c}", &env)?, "./a-b:c");
        Ok(())
    }

    #[test]
    fn interpolate_rejects_malformed_references() {
        let env = base_environment(&[("A", "x")]);
        assert_eq!(
            interpolate("${A", &env),
            Err(InterpolationError::Unterminated)
        );
        assert_eq!(
            interpolate("${A:-${B}", &env),
            Err(InterpolationError::Unterminated)
        );
        for reference in ["", "1A", "A|b", "A:"] {
            let input = format!("${{{reference}}}");
            assert_eq!(
                interpolate(&input, &env),
                Err(InterpolationError::InvalidReference {
                    reference: reference.to_string(),
                }),
                "{input}"
            );
        }
        for (input, operator) in [("${A:?msg}", ":?"), ("${A:+x}", ":+"), ("${A=x}", "=")] {
            assert_eq!(
                interpolate(input, &env),
                Err(InterpolationError::UnsupportedOperator {
                    operator: operator.to_string(),
                }),
                "{input}"
            );
        }
    }

    #[test]
    fn interpolate_bounds_default_nesting() {
        let env = base_environment(&[]);
        let nested = (0..=MAX_DEFAULT_NESTING)
            .fold("x".to_string(), |inner, _| format!("${{UNSET:-{inner}}}"));
        assert_eq!(
            interpolate(&nested, &env),
            Err(InterpolationError::NestingTooDeep)
        );
    }

    #[test]
    fn expand_env_values_is_single_pass_and_ordered() -> eyre::Result<()> {
        let base = base_environment(&[("X", "base")]);

        let mut env = RawEnvMap::new();
        env.insert("A", RawValue::Unquoted("${X}-a".to_string()));
        env.insert("B", RawValue::Unquoted("${A}-b".to_string()));

        let out = expand_env_values(&env, &base, &|_| false)?;
        assert_eq!(out.inner.get("A").map(String::as_str), Some("base-a"));
        assert_eq!(out.inner.get("B").map(String::as_str), Some("base-a-b"));
        Ok(())
    }

    /// A forward reference is unset at the time its line is expanded, so it is an error rather
    /// than a silent empty substitution.
    #[test]
    fn expand_env_values_rejects_forward_references() {
        let mut env = RawEnvMap::new();
        env.insert("B", RawValue::Unquoted("${A}-b".to_string()));
        env.insert("A", RawValue::Unquoted("a".to_string()));

        assert_eq!(
            expand_env_values(&env, &HashMap::new(), &|_| false),
            Err(ValueError {
                key: "B".to_string(),
                source: InterpolationError::Unset {
                    variable: "A".to_string()
                },
            })
        );
    }

    #[test]
    fn dotenv_allows_export_with_extra_whitespace() -> eyre::Result<()> {
        let env = read_dotenv(indoc::indoc! {"
            export   FOO=bar
            export\tBAZ=qux
        "})?;
        assert_eq!(env, entries(&[("FOO", "bar"), ("BAZ", "qux")]));
        Ok(())
    }

    #[test]
    fn dotenv_strips_inline_comments_outside_quotes() -> eyre::Result<()> {
        let env = read_dotenv(indoc::indoc! {r#"
            FOO=bar # comment
            BAR="x # y" # z
            EMPTY= # nothing set
            COLOR=#fff
            FRAGMENT=page#top
        "#})?;
        assert_eq!(
            env,
            entries(&[
                ("FOO", "bar"),
                ("BAR", "x # y"),
                ("EMPTY", ""),
                ("COLOR", "#fff"),
                ("FRAGMENT", "page#top"),
            ])
        );
        Ok(())
    }

    /// An escaped `$` is text wherever it stands, and an unescaped one next to it still starts a
    /// reference.
    #[test]
    fn dotenv_escaped_dollars_start_no_reference() -> eyre::Result<()> {
        let env = read_dotenv(indoc::indoc! {r#"
            word=XX
            BARE="pa\$word"
            BRACED="pa\${word}"
            UNSET="pa\$missing"
            BEFORE_REFERENCE="\$$word"
            BACKSLASH="\\$word"
            IN_DEFAULT="${missing:-\$word}"
        "#})?;
        assert_eq!(
            env,
            entries(&[
                ("word", "XX"),
                ("BARE", "pa$word"),
                ("BRACED", "pa${word}"),
                ("UNSET", "pa$missing"),
                ("BEFORE_REFERENCE", "$XX"),
                ("BACKSLASH", r"\XX"),
                ("IN_DEFAULT", "$word"),
            ])
        );
        Ok(())
    }

    /// A quoted value runs to its closing quote over any number of lines, whose ends read as line
    /// feeds, and errors after it still name their own line.
    #[test]
    fn dotenv_quoted_values_span_lines() -> eyre::Result<()> {
        let text = indoc::indoc! {r#"
            DOUBLE="line one
            # line two" # comment
            SINGLE='$a

            b=c'
            NEXT=x
        "#};
        let expected = entries(&[
            ("DOUBLE", "line one\n# line two"),
            ("SINGLE", "$a\n\nb=c"),
            ("NEXT", "x"),
        ]);
        assert_eq!(read_dotenv(text)?, expected);
        assert_eq!(read_dotenv(&text.replace('\n', "\r\n"))?, expected);

        assert!(matches!(
            parse_dotenv(&format!("{text}no separator")),
            Err(Error::MissingSeparator { line: 7 })
        ));
        Ok(())
    }

    /// A quote that nothing closes belongs to the value, which then ends with its line, so the
    /// assignments after it keep their own values.
    #[test]
    fn dotenv_unclosed_quotes_are_text() -> eyre::Result<()> {
        let env = read_dotenv(indoc::indoc! {r#"
            SIZE="5
            COLOR="red"
            NAME='tis
            CITY='york'
        "#})?;
        assert_eq!(
            env,
            entries(&[
                ("SIZE", r#""5"#),
                ("COLOR", "red"),
                ("NAME", "'tis"),
                ("CITY", "york"),
            ])
        );
        Ok(())
    }

    #[test]
    fn dotenv_double_quote_unescapes_common_sequences() -> eyre::Result<()> {
        let env = read_dotenv(r#"A="x\n\"y\"\\z""#)?;
        assert_eq!(
            env,
            entries(&[(
                "A",
                indoc::indoc! {r#"
                    x
                    "y"\z"#}
            )])
        );
        Ok(())
    }

    #[test]
    fn single_quoted_values_are_literal_after_expansion() -> eyre::Result<()> {
        let env = parse_dotenv(indoc::indoc! {r"
            PASS='s3cr$t!'
            LIT='${X}'
            DOLLARS='$$'
        "})?;
        let out = expand_env_values(&env, &HashMap::new(), &|_| false)?;
        assert_eq!(out.inner.get("PASS").map(String::as_str), Some("s3cr$t!"));
        assert_eq!(out.inner.get("LIT").map(String::as_str), Some("${X}"));
        assert_eq!(out.inner.get("DOLLARS").map(String::as_str), Some("$$"));
        Ok(())
    }

    #[test]
    fn double_quoted_values_still_interpolate() -> eyre::Result<()> {
        let mut base = HashMap::new();
        base.insert("X".to_string(), "world".to_string());
        let env = parse_dotenv("GREETING=\"hello ${X}\"\n")?;
        let out = expand_env_values(&env, &base, &|_| false)?;
        assert_eq!(
            out.inner.get("GREETING").map(String::as_str),
            Some("hello world")
        );
        Ok(())
    }

    #[test]
    fn dotenv_stray_quote_does_not_disable_comment_stripping() -> eyre::Result<()> {
        let env = read_dotenv(indoc::indoc! {r#"
            FOO=don't # comment
            PRICE=5" # usd
        "#})?;
        assert_eq!(env, entries(&[("FOO", "don't"), ("PRICE", r#"5""#)]));
        Ok(())
    }

    #[test]
    fn resolve_path_substitutes_and_anchors_relative_results() -> eyre::Result<()> {
        let env = base_environment(&[("SUBDIR", "svc")]);
        let config_dir = Path::new("/project");

        assert_eq!(
            resolve_path(config_dir, "./${SUBDIR}/.env", &env)?,
            Path::new("/project/./svc/.env")
        );
        assert_eq!(
            resolve_path(config_dir, "/abs/${SUBDIR}", &env)?,
            Path::new("/abs/svc")
        );
        assert_eq!(
            resolve_path(config_dir, "${UNSET:-fallback}.env", &env)?,
            Path::new("/project/fallback.env")
        );
        Ok(())
    }

    /// An unset variable must never silently widen a path (for example `${ROOT}/x` collapsing
    /// to `/x`).
    #[test]
    fn resolve_path_rejects_unset_variables() {
        assert_eq!(
            resolve_path(Path::new("/project"), "${ROOT}/service", &HashMap::new()),
            Err(InterpolationError::Unset {
                variable: "ROOT".to_string()
            })
        );
    }

    #[test]
    fn env_file_reader_rejects_oversized_files() -> eyre::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join(".env");
        std::fs::write(&path, vec![b'x'; MAX_ENV_FILE_BYTES + 1])?;

        let error = load_env_files_sync(std::slice::from_ref(&path))
            .expect_err("oversized env file should be rejected");

        assert!(matches!(error, Error::FileTooLarge { path: actual } if actual == path));
        Ok(())
    }

    /// Values a dotenv file has to carry through every reader unchanged: quotes, dollar
    /// signs, backslashes, newlines, and comment markers.
    const AWKWARD_VALUES: &[&str] = &[
        "",
        "plain",
        " padded ",
        "it's",
        r#"say "hi" now"#,
        r#""quoted""#,
        r#"ends in a quote""#,
        r#"\""#,
        "$HOME",
        "${HOME}",
        "${HOME:-default}",
        "$$",
        r"\$HOME",
        "cost: 5$",
        "$(date)",
        r"C:\new\table",
        r"\\ in the middle",
        indoc::indoc! {r"
            line
            break"},
        indoc::indoc! {"
            crlf\r
            break"},
        "trailing newline\n",
        indoc::indoc! {r#"
            newline
            then a quote""#},
        r"\n is no newline",
        "tab\there",
        "carriage\rreturn",
        "# not a comment",
        "a # b",
        "=",
        "postgres://user:p@ss@127.0.0.1:5432/db?sslmode=disable",
        "ünïcödé ✓",
        "'single'",
        r#"{"json": "value"}"#,
    ];

    #[test]
    fn shell_names_follow_the_posix_identifier_rule() {
        for valid in ["A", "_", "_A1", "api_port", "X9"] {
            assert!(is_shell_name(valid), "{valid}");
        }
        for invalid in ["", "1A", "A-B", "A.B", "A B", "Ä"] {
            assert!(!is_shell_name(invalid), "{invalid}");
        }
    }

    #[test]
    fn dotenv_quotes_every_value_and_escapes_what_readers_unescape() -> eyre::Result<()> {
        let text = to_dotenv([
            ("PLAIN", "20001"),
            ("EMPTY", ""),
            ("URL", "postgres://u:p@127.0.0.1:${PORT}/db"),
            (
                "ESCAPED",
                indoc::indoc! {r#"
                a"b\c
                d$e"#},
            ),
            ("RAW", "tab\tand\rcarriage"),
            ("ENDS_IN_QUOTE", r#"--flag="x""#),
        ])?;

        assert_eq!(
            text,
            concat!(
                "PLAIN=\"20001\"\n",
                "EMPTY=\"\"\n",
                "URL=\"postgres://u:p@127.0.0.1:\\${PORT}/db\"\n",
                "ESCAPED=\"a\\\"b\\\\c\\nd\\$e\"\n",
                "RAW=\"tab\tand\rcarriage\"\n",
                "ENDS_IN_QUOTE='--flag=\"x\"'\n",
            )
        );
        Ok(())
    }

    /// Names a reader may reject, and values no quoting carries through every reader, fail the
    /// whole file, which names each such variable but none of their values.
    #[test]
    fn dotenv_refuses_what_a_reader_would_misread() -> eyre::Result<()> {
        let result = to_dotenv([
            ("NOT-SHELL", "x"),
            ("1A", "x"),
            ("ENDS_IN_BACKSLASH", r"secret\"),
            ("BOTH_QUOTES", r#"secret's "x""#),
            // godotenv would turn the single-quoted CRLF into a bare LF.
            (
                "CRLF_ENDS_IN_QUOTE",
                indoc::indoc! {"
                    secret\r
                    break\""},
            ),
            ("KEPT", "x"),
        ]);

        let Err(error) = result else {
            eyre::bail!("an unrepresentable environment was written: {result:?}");
        };
        assert_eq!(
            error,
            UnrepresentableVariables {
                names: vec!["NOT-SHELL".to_string(), "1A".to_string()],
                values: vec![
                    "ENDS_IN_BACKSLASH".to_string(),
                    "BOTH_QUOTES".to_string(),
                    "CRLF_ENDS_IN_QUOTE".to_string(),
                ],
            }
        );
        let message = error.to_string();
        assert!(message.contains("NOT-SHELL, 1A"), "{message}");
        assert!(message.contains("CRLF_ENDS_IN_QUOTE"), "{message}");
        assert!(!message.contains("secret"), "{message}");
        Ok(())
    }

    /// Every value reads back unchanged through godotenv's and Compose's grammars, through
    /// dotenvy and through micromux, so none of them expands or unescapes anything micromux did not
    /// escape.
    #[test]
    fn dotenv_reads_back_literally_in_every_reader() -> eyre::Result<()> {
        let keys = (0..AWKWARD_VALUES.len())
            .map(|index| format!("VALUE_{index}"))
            .collect::<Vec<_>>();
        let expected = keys
            .iter()
            .map(String::as_str)
            .zip(AWKWARD_VALUES.iter().copied())
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect::<Vec<_>>();
        let text = to_dotenv(
            keys.iter()
                .map(String::as_str)
                .zip(AWKWARD_VALUES.iter().copied()),
        )?;

        assert_eq!(
            readers::godotenv(&text).map_err(eyre::Report::msg)?,
            expected,
            "godotenv"
        );
        assert_eq!(
            readers::compose(&text).map_err(eyre::Report::msg)?,
            expected,
            "compose"
        );
        let dotenvy = dotenvy::from_read_iter(text.as_bytes()).collect::<Result<Vec<_>, _>>()?;
        assert_eq!(dotenvy, expected, "dotenvy");
        assert_eq!(read_dotenv(&text)?, expected, "micromux");
        Ok(())
    }

    /// The readers that only exist in Go, ported from their parsers as far as the lines
    /// [`to_dotenv`] writes need, so a test can read a written file back the way they do.
    ///
    /// Expansion looks nothing up: it substitutes a marker, so a value either reader would
    /// expand reads back changed.
    mod readers {
        /// One `KEY=<quoted value>` statement after another, with blank lines and comments
        /// between them, the shape both Go parsers share.
        fn statements(
            text: &str,
            value: impl Fn(&str) -> Result<(String, &str), String>,
        ) -> Result<Vec<(String, String)>, String> {
            let text = text.replace("\r\n", "\n");
            let mut rest = text.as_str();
            let mut parsed = Vec::new();
            loop {
                rest = rest.trim_start();
                if rest.is_empty() {
                    return Ok(parsed);
                }
                if rest.starts_with('#') {
                    match rest.find('\n') {
                        Some(end) => rest = rest.get(end..).unwrap_or_default(),
                        None => return Ok(parsed),
                    }
                    continue;
                }
                let separator = rest
                    .find(['=', ':'])
                    .ok_or_else(|| format!("no separator in {rest:?}"))?;
                let key = rest.get(..separator).unwrap_or_default().trim_end();
                if !key
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '.')
                {
                    return Err(format!("unexpected character in variable name {key:?}"));
                }
                let after = rest
                    .get(separator + 1..)
                    .unwrap_or_default()
                    .trim_start_matches([' ', '\t']);
                let (value, left) = value(after)?;
                parsed.push((key.to_string(), value));
                rest = left;
            }
        }

        fn quote_of(src: &str) -> Result<char, String> {
            match src.chars().next() {
                Some(quote @ ('"' | '\'')) => Ok(quote),
                _ => Err(format!("unquoted value {src:?}")),
            }
        }

        /// godotenv v1.5.1 (`parser.go`), which go-task's `dotenv:` uses.
        pub(super) fn godotenv(text: &str) -> Result<Vec<(String, String)>, String> {
            statements(text, |src| {
                let quote = quote_of(src)?;
                let bytes = src.as_bytes();
                // The first quote not preceded by a backslash closes the value.
                let close = (1..bytes.len())
                    .find(|&index| {
                        bytes.get(index) == Some(&(quote as u8))
                            && bytes.get(index - 1) != Some(&b'\\')
                    })
                    .ok_or_else(|| format!("unterminated quoted value {src:?}"))?;
                // Every quote character at either end is trimmed, escaped or not.
                let value = src
                    .get(..close)
                    .unwrap_or_default()
                    .trim_end_matches(quote)
                    .trim_start_matches(quote);
                let value = if quote == '"' {
                    godotenv_expand_variables(&godotenv_expand_escapes(value))
                } else {
                    value.to_string()
                };
                Ok((value, src.get(close + 1..).unwrap_or_default()))
            })
        }

        /// `expandEscapes`: `\n` and `\r` become control characters, and then `\x` becomes `x`
        /// for every `x` but `$`.
        fn godotenv_expand_escapes(value: &str) -> String {
            // `\\.`, where `.` matches anything but a newline
            let mut escaped = String::new();
            let mut chars = value.chars().peekable();
            while let Some(ch) = chars.next() {
                match (ch, chars.peek().copied()) {
                    ('\\', Some(next)) if next != '\n' => {
                        chars.next();
                        match next {
                            'n' => escaped.push('\n'),
                            'r' => escaped.push('\r'),
                            other => {
                                escaped.push('\\');
                                escaped.push(other);
                            }
                        }
                    }
                    _ => escaped.push(ch),
                }
            }
            // `\\([^$])` becomes `$1`.
            let mut unescaped = String::new();
            let mut chars = escaped.chars().peekable();
            while let Some(ch) = chars.next() {
                match (ch, chars.peek().copied()) {
                    ('\\', Some(next)) if next != '$' => {
                        chars.next();
                        unescaped.push(next);
                    }
                    _ => unescaped.push(ch),
                }
            }
            unescaped
        }

        /// `expandVariables`: every match of `(\\)?(\$)(\()?\{?([A-Z0-9_]+)?\}?` loses its
        /// leading backslash when it has one, and is otherwise expanded when it names a
        /// variable.
        fn godotenv_expand_variables(value: &str) -> String {
            let bytes = value.as_bytes();
            let mut expanded = String::new();
            let mut copied = 0;
            let mut index = 0;
            while index < bytes.len() {
                let (escaped, dollar) = match (bytes.get(index), bytes.get(index + 1)) {
                    (Some(b'\\'), Some(b'$')) => (true, index + 1),
                    (Some(b'$'), _) => (false, index),
                    _ => {
                        index += 1;
                        continue;
                    }
                };
                let mut end = dollar + 1;
                for optional in *b"({" {
                    if bytes.get(end) == Some(&optional) {
                        end += 1;
                    }
                }
                let name_start = end;
                while bytes.get(end).is_some_and(|byte| {
                    byte.is_ascii_uppercase() || byte.is_ascii_digit() || *byte == b'_'
                }) {
                    end += 1;
                }
                let name = value.get(name_start..end).unwrap_or_default().to_string();
                if bytes.get(end) == Some(&b'}') {
                    end += 1;
                }
                expanded.push_str(value.get(copied..index).unwrap_or_default());
                let matched = value.get(index..end).unwrap_or_default();
                if escaped {
                    expanded.push_str(matched.get(1..).unwrap_or_default());
                } else if !name.is_empty() {
                    expanded.push_str("<expanded ");
                    expanded.push_str(&name);
                    expanded.push('>');
                } else {
                    expanded.push_str(matched);
                }
                copied = end;
                index = end;
            }
            expanded.push_str(value.get(copied..).unwrap_or_default());
            expanded
        }

        /// compose-go v2 (`dotenv/parser.go`), which Docker Compose's `env_file` uses.
        pub(super) fn compose(text: &str) -> Result<Vec<(String, String)>, String> {
            statements(text, |src| {
                let quote = quote_of(src)?;
                let mut chars = String::new();
                let mut previous_is_escape = false;
                for (index, ch) in src.char_indices().skip(1) {
                    if ch != quote {
                        if !previous_is_escape && ch == '\\' {
                            previous_is_escape = true;
                            continue;
                        }
                        if previous_is_escape {
                            previous_is_escape = false;
                            chars.push('\\');
                        }
                        chars.push(ch);
                        continue;
                    }
                    // An escaped quote is part of the value, without its backslash.
                    if previous_is_escape {
                        previous_is_escape = false;
                        chars.push(ch);
                        continue;
                    }
                    let value = if quote == '"' {
                        compose_expand_variables(&compose_expand_escapes(&chars))
                    } else {
                        chars
                    };
                    return Ok((value, src.get(index + 1..).unwrap_or_default()));
                }
                Err(format!("unterminated quoted value {src:?}"))
            })
        }

        /// `expandEscapes`: the escapes of `\\(?:[abcfnrtv$"\\]|0\d{0,3})` are unquoted the way
        /// Go unquotes them, except that `\$` becomes `$$` for the interpolation that follows.
        fn compose_expand_escapes(value: &str) -> String {
            let mut unescaped = String::new();
            let mut chars = value.chars().peekable();
            while let Some(ch) = chars.next() {
                let replacement = match (ch, chars.peek().copied()) {
                    ('\\', Some('$')) => "$$",
                    ('\\', Some('"')) => r#"""#,
                    ('\\', Some('\\')) => r"\",
                    ('\\', Some('n')) => "\n",
                    ('\\', Some('r')) => "\r",
                    ('\\', Some('t')) => "\t",
                    _ => {
                        unescaped.push(ch);
                        continue;
                    }
                };
                chars.next();
                unescaped.push_str(replacement);
            }
            unescaped
        }

        /// The interpolation: `$$` is one literal `$`, and `$NAME` or `${…}` is expanded.
        fn compose_expand_variables(value: &str) -> String {
            let mut expanded = String::new();
            let mut chars = value.chars().peekable();
            while let Some(ch) = chars.next() {
                match (ch, chars.peek().copied()) {
                    ('$', Some('$')) => {
                        chars.next();
                        expanded.push('$');
                    }
                    ('$', Some(next)) if next == '{' || next == '_' || next.is_alphabetic() => {
                        expanded.push_str("<expanded>");
                    }
                    _ => expanded.push(ch),
                }
            }
            expanded
        }
    }
}
