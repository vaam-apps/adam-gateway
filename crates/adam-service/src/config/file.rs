//! One YAML file per service, validated in three passes (ADR-0050).
//!
//! The environment is not read here. A secret is a [`SecretRef`] — a name of a variable or a path —
//! and its value comes from a [`SecretResolver`] the service's `main` passes in, so a loaded
//! configuration can be printed, compared and serialised without leaking anything.
//!
//! ```ignore
//! let loaded = config::file::load::<Config>(Path::new(&path), &config::file::ProcessResolver)?;
//! let database_url = loaded.secret("service.database.url");
//! ```
//!
//! Three passes, and every failure of the last two is reported together:
//!
//! 1. **syntax** — the text parses as YAML. A failure names the line and column and **never the
//!    offending text**, because a malformed line may hold a secret.
//! 2. **shape** — the document validates against the JSON Schema generated from `T`, with
//!    `deny_unknown_fields` semantics, so an unknown key is refused at the top level and nested.
//! 3. **rules and secrets** — the type's own semantic checks ([`Rules`]) and every [`SecretRef`] it
//!    names ([`Secrets`]), each resolved once through the resolver.
//!
//! A configuration error exits [`CONFIG_EXIT`] (78, `EX_CONFIG`) before any connection is opened:
//! [`load_or_exit`] is the whole of what a `main` needs.

use std::fmt;
use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use serde::Deserialize;
use serde::de::DeserializeOwned;

/// `EX_CONFIG`: the process cannot read its configuration, so it does not start.
pub const CONFIG_EXIT: u8 = 78;

/// Every way a configuration file is refused.
///
/// No variant carries a value: `Syntax` carries a line and a column, the others carry the **key** the
/// person must fix and the reason, never the setting's contents. A secret's error names the reference
/// (a variable name or a path), which is not secret.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FileError {
    /// The file could not be read at all.
    #[error("{origin}: cannot be read: {reason}")]
    Read { origin: String, reason: String },

    /// The text is not YAML. Line and column only, never the text.
    #[error("{origin}:{line}:{column}: {reason}")]
    Syntax {
        origin: String,
        line: usize,
        column: usize,
        reason: String,
    },

    /// The document does not have the shape the type declares.
    #[error("{key}: {reason}")]
    Shape { key: String, reason: String },

    /// The document has the right shape and a value the rules refuse.
    #[error("{key}: {reason}")]
    Rule { key: String, reason: String },

    /// A secret reference could not be resolved. `reason` names the reference (a variable or a
    /// path) and says why, never a value.
    #[error("{key}: {reason}")]
    Secret { key: String, reason: String },
}

impl FileError {
    /// A rule refused `key`, with `reason` saying why.
    pub fn rule(key: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::Rule {
            key: key.into(),
            reason: reason.into(),
        }
    }
}

/// A secret, held as the reference the file names rather than its value.
///
/// `Debug` and `Display` print the reference, so a configuration that holds one can be logged.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub enum SecretRef {
    /// Read `NAME` from the process environment: `{ env: NAME }`.
    ///
    /// A newtype variant, not a struct variant: serde's external tagging spells a struct variant
    /// `{ env: { env: NAME } }`, which is not what a person writes in the file.
    Env(String),
    /// Read the file at `PATH`, trimmed of one trailing newline (and the `\r` before it):
    /// `{ file: PATH }`.
    File(PathBuf),
}

impl fmt::Display for SecretRef {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Env(env) => write!(formatter, "env {env}"),
            Self::File(file) => write!(formatter, "file {}", file.display()),
        }
    }
}

impl SecretRef {
    /// Resolve through `resolver`, naming the reference itself as the key.
    ///
    /// Use this at the point a secret is consumed; [`load`] has already resolved it once, so a
    /// failure here means the variable or file went away between startup and the first use.
    pub fn resolve(&self, resolver: &dyn SecretResolver) -> Result<SecretString, FileError> {
        resolver.resolve(self).map_err(|reason| FileError::Secret {
            key: self.to_string(),
            reason,
        })
    }
}

/// Where secret values come from. `main` passes one in; the library never reads the environment.
pub trait SecretResolver {
    /// The value `reference` names, or why it could not be read. The reason must name the variable
    /// or the path and never a value.
    fn resolve(&self, reference: &SecretRef) -> Result<SecretString, String>;
}

/// The process environment and the filesystem, the one place a value is actually read.
pub struct ProcessResolver;

impl SecretResolver for ProcessResolver {
    fn resolve(&self, reference: &SecretRef) -> Result<SecretString, String> {
        match reference {
            SecretRef::Env(env) => {
                std::env::var(env)
                    .map(SecretString::new)
                    .map_err(|error| match error {
                        // `VarError`'s own `Display` is not safe here: `NotUnicode` formats the value
                        // with `{:?}`, which would put a non-UTF-8 secret into an error message.
                        std::env::VarError::NotPresent => {
                            format!("environment variable {env} is not set")
                        }
                        std::env::VarError::NotUnicode(_) => {
                            format!("environment variable {env} is not valid UTF-8")
                        }
                    })
            }
            SecretRef::File(file) => std::fs::read_to_string(file)
                .map(|text| SecretString::new(trim_one_newline(&text)))
                .map_err(|error| format!("file {} cannot be read: {error}", file.display())),
        }
    }
}

/// A resolved secret value. It never prints itself, and comparing two of them is the only way to
/// look at one without calling [`SecretString::expose`] — so the comparison is **constant time**,
/// because the first thing that compares one is a shared-secret check.
#[derive(Clone)]
pub struct SecretString(String);

impl PartialEq for SecretString {
    fn eq(&self, other: &Self) -> bool {
        use subtle::ConstantTimeEq;

        self.0.as_bytes().ct_eq(other.0.as_bytes()).into()
    }
}

impl Eq for SecretString {}

impl SecretString {
    /// Wrap a value read by a [`SecretResolver`].
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The value, for the one call that needs it (a pool, a signature, a header).
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretString(<redacted>)")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

/// The semantic checks a configuration type makes once its shape is right.
pub trait Rules {
    /// Every rule this configuration breaks, all of them rather than the first.
    ///
    /// The same invariant as [`SecretResolver::resolve`] binds an implementation: a reason names
    /// the key and says what is wrong, and never repeats the setting's value — a value may be a
    /// secret, and [`load_or_exit`] prints this error to stderr.
    fn rules(&self) -> Vec<FileError>;
}

/// Every secret a configuration names, with the dotted key a person would write in the file.
pub trait Secrets {
    /// Each secret, in the order the file names it.
    fn secrets(&self) -> Vec<(&'static str, &SecretRef)>;

    /// Secrets whose key is built at run time: one per entry of a list in the file, for example
    /// `op.signingKeys[0].privateKey`. Resolved after [`Secrets::secrets`], with the same
    /// invariant: a key names where in the file, never a value. The default is none.
    fn indexed_secrets(&self) -> Vec<(String, &SecretRef)> {
        Vec::new()
    }
}

/// A configuration that passed all three passes, and the secrets it named, resolved.
#[derive(Debug)]
pub struct Loaded<T> {
    /// The configuration, holding references rather than values.
    pub config: T,
    secrets: Vec<(String, SecretString)>,
}

impl<T> Loaded<T> {
    /// The resolved value of `key` (for example `"service.database.url"`), if the type named it.
    pub fn secret(&self, key: &str) -> Option<&SecretString> {
        self.secrets
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value)
    }

    /// Every resolved secret, for a `--check` that only wants to prove they exist.
    pub fn secrets(&self) -> Vec<(&str, &SecretString)> {
        self.secrets
            .iter()
            .map(|(name, value)| (name.as_str(), value))
            .collect()
    }
}

/// Read and validate `path`. Every error is returned together; the file is read once.
pub fn load<T>(path: &Path, resolver: &dyn SecretResolver) -> Result<Loaded<T>, Vec<FileError>>
where
    T: DeserializeOwned + JsonSchema + Rules + Secrets,
{
    let origin = path.display().to_string();
    let text = std::fs::read_to_string(path).map_err(|error| {
        vec![FileError::Read {
            origin: origin.clone(),
            reason: error.to_string(),
        }]
    })?;
    load_str(&origin, &text, resolver)
}

/// Same as [`load`], for text a test or a `--check` already holds. `origin` names the file in errors.
pub fn load_str<T>(
    origin: &str,
    text: &str,
    resolver: &dyn SecretResolver,
) -> Result<Loaded<T>, Vec<FileError>>
where
    T: DeserializeOwned + JsonSchema + Rules + Secrets,
{
    // Pass 1: syntax. A document that does not parse has no shape to check, so this is the only
    // pass that returns alone.
    let value: serde_json::Value = match serde_yaml_ng::from_str(text) {
        Ok(value) => value,
        Err(error) => return Err(vec![syntax_error(origin, &error)]),
    };

    // Pass 2: shape, against the schema generated from T. `deny_unknown_fields` on the type becomes
    // `additionalProperties: false` in the schema, so this refuses an unknown key at any depth and
    // reports all of them at once.
    let mut errors = shape_errors::<T>(&value);

    // A document that failed the shape pass cannot be built into `T` (serde refuses it for the same
    // reason), so the shape errors are the whole answer: adding serde's own message would only repeat
    // them, and that message quotes the offending value.
    if !errors.is_empty() {
        return Err(errors);
    }

    // Pass 3: the type's rules and its secrets. Both accumulate, so a person sees every problem.
    // The deserialiser reads the value pass 2 validated, not the text again, so the two passes
    // cannot disagree about what the document says.
    let config: T = match serde_json::from_value(value) {
        Ok(config) => config,
        Err(_) => {
            // The schema and serde disagree. Two ordinary inputs arrive here: a duplicate key (the
            // schema sees the last one, serde refuses the repeat) and a `#[serde(with)]` field. The
            // reason is fixed rather than serde's, because serde's text quotes the value.
            return Err(vec![FileError::Shape {
                key: "<document>".to_owned(),
                reason: "the document does not have the shape this configuration declares (a \
                         duplicate key, or a field with a custom deserialiser)"
                    .to_owned(),
            }]);
        }
    };

    errors.extend(config.rules());

    let mut secrets = Vec::new();
    let named = config
        .secrets()
        .into_iter()
        .map(|(key, reference)| (key.to_owned(), reference))
        .chain(config.indexed_secrets());
    for (key, reference) in named {
        match resolver.resolve(reference) {
            Ok(value) => secrets.push((key, value)),
            Err(reason) => errors.push(FileError::Secret {
                key,
                reason: format!("{reference}: {reason}"),
            }),
        }
    }

    if errors.is_empty() {
        Ok(Loaded { config, secrets })
    } else {
        Err(errors)
    }
}

/// [`load`], exiting [`CONFIG_EXIT`] with every error printed when the file is refused.
///
/// This is the whole of what a `main` or a `--check` needs; it never panics and never returns a
/// half-configured value.
pub fn load_or_exit<T>(path: &Path, resolver: &dyn SecretResolver) -> Loaded<T>
where
    T: DeserializeOwned + JsonSchema + Rules + Secrets,
{
    match load(path, resolver) {
        Ok(loaded) => loaded,
        Err(errors) => {
            for error in &errors {
                eprintln!("{error}");
            }
            eprintln!(
                "{}: {} configuration error(s); exiting {CONFIG_EXIT}",
                path.display(),
                errors.len()
            );
            std::process::exit(i32::from(CONFIG_EXIT));
        }
    }
}

fn shape_errors<T>(value: &serde_json::Value) -> Vec<FileError>
where
    T: JsonSchema,
{
    let schema: serde_json::Value = schemars::schema_for!(T).into();
    let validator = match jsonschema::validator_for(&schema) {
        Ok(validator) => validator,
        Err(error) => {
            return vec![FileError::Shape {
                key: "<schema>".to_owned(),
                reason: format!("the schema for this configuration is not valid: {error}"),
            }];
        }
    };

    validator
        .iter_errors(value)
        .map(|error| FileError::Shape {
            key: key_path(&error.instance_path().to_string()),
            reason: describe(error.kind()),
        })
        .collect()
}

/// What is wrong, said without the offending value.
///
/// `jsonschema`'s own `Display` for an error embeds the instance — `"<the value>" is not of type
/// "object"` — which on a secret-shaped key would print the secret. So the reason is built from the
/// kind alone: it names the key, the keyword or the format, never the value.
fn describe(kind: &jsonschema::error::ValidationErrorKind) -> String {
    use jsonschema::error::ValidationErrorKind as Kind;

    match kind {
        Kind::AdditionalProperties { unexpected } => {
            format!("unexpected key(s): {}", unexpected.join(", "))
        }
        Kind::Required { property } => match property.as_str() {
            Some(property) => format!("missing required key: {property}"),
            None => "a required key is missing".to_owned(),
        },
        Kind::Type { .. } => "the value has the wrong type".to_owned(),
        Kind::Format { format } => format!("expected the format {format}"),
        Kind::Enum { .. } => "expected one of the allowed values".to_owned(),
        Kind::OneOfMultipleValid { .. } | Kind::OneOfNotValid { .. } => {
            "expected exactly one of the allowed shapes".to_owned()
        }
        Kind::AnyOf { .. } => "expected one of the allowed shapes".to_owned(),
        other => format!("does not satisfy `{}`", other.keyword()),
    }
}

/// `/service/database` becomes `service.database`, and the document root is `<root>`.
fn key_path(pointer: &str) -> String {
    let trimmed = pointer.trim_start_matches('/');
    if trimmed.is_empty() {
        "<root>".to_owned()
    } else {
        trimmed.replace('/', ".")
    }
}

fn syntax_error(origin: &str, error: &serde_yaml_ng::Error) -> FileError {
    let location = error.location();
    FileError::Syntax {
        origin: origin.to_owned(),
        line: location.as_ref().map_or(0, serde_yaml_ng::Location::line),
        column: location.as_ref().map_or(0, serde_yaml_ng::Location::column),
        reason: reason_only(&error.to_string()),
    }
}

/// A file's contents without the single newline an editor or `echo` adds at the end.
///
/// One, not all: a PEM key ends with a newline of its own, and stripping every trailing newline
/// would quietly change the bytes a signer is handed.
fn trim_one_newline(text: &str) -> &str {
    if let Some(rest) = text.strip_suffix("\r\n") {
        rest
    } else {
        text.strip_suffix('\n').unwrap_or(text)
    }
}

/// The message without its position and without anything after the first line.
///
/// `serde_yaml_ng` and `jsonschema` both append a position to their `Display`; the position is
/// carried in the variant, and a second copy in the reason makes the error harder to read. Taking the
/// first line also keeps a multi-line rendering (which may quote the document) out of the error.
fn reason_only(message: &str) -> String {
    let first_line = message.lines().next().unwrap_or(message).trim();
    match first_line.find(" at line ") {
        Some(index) => first_line[..index].trim_end().to_owned(),
        None => first_line.to_owned(),
    }
}
