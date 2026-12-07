//! Which Workers the CLI talks to, and with which tokens
//!
//! `config.toml` names two Workers, each in its own table:
//!
//! ```toml
//! default_context = "prod"          # optional
//!
//! [queue]                           # the queue Worker (apps/queue)
//! api_base_url = "https://queue.example"
//! operator_token_file = "queue-operator.token"
//! admin_token_file = "queue-admin.token"
//!
//! [machines]                        # the machines Worker (apps/machines)
//! api_base_url = "https://machines.example"
//! operator_token_file = "machines-operator.token"
//! client_token_file = "machines-client.token"
//!
//! [contexts.staging.machines]       # replaces [machines] under --context staging
//! api_base_url = "https://machines-staging.example"
//! client_token_file = "staging-client.token"
//! ```
//!
//! A context's `queue` or `machines` table replaces the top-level one whole, and a context
//! without one uses the top-level table. Each token is inline (`*_token`) or in a file
//! (`*_token_file`, relative to the config's directory), never both. Environment variables
//! override single values. The old `[profiles.<name>]`, `default_profile` and top-level
//! `api_base_url` layout is refused with a message naming the new one.

mod paths;

pub(crate) use paths::{Platform, SearchDirs, search_paths};

use std::{
    collections::BTreeMap,
    ffi::OsString,
    fmt,
    fs::{self, File},
    io::Read as _,
    net::IpAddr,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize, Serializer};
use url::Url;

use crate::settings::EnvSetting;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;

const MIN_TOKEN_BYTES: usize = 32;
const MAX_TOKEN_BYTES: usize = 256;
const MAX_TOKEN_FILE_BYTES: u64 = 4096;
const MAX_CONTEXT_NAME_BYTES: usize = 64;
// top-level keys of the old single-Worker layout
const LEGACY_KEYS: [&str; 9] = [
    "default_profile",
    "profile",
    "profiles",
    "api_base_url",
    "api_url",
    "base_url",
    "operator_token",
    "token",
    "admin_token",
];

/// Reads one environment variable; the process environment in the binary, a map in tests
pub(crate) type Lookup<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// A bearer token of 32 to 256 visible ASCII bytes, which `Debug` never shows
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Token(String);

impl Token {
    /// Parses a token, or `None` when it is not 32 to 256 visible ASCII bytes
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let valid = (MIN_TOKEN_BYTES..=MAX_TOKEN_BYTES).contains(&raw.len())
            && raw.bytes().all(|byte| (0x21..=0x7e).contains(&byte));
        valid.then(|| Self(raw.to_owned()))
    }

    /// Returns the secret, only for an `Authorization` header or for redaction
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Token(<redacted>)")
    }
}

/// Why a token was refused
pub(crate) fn token_shape_error(what: &str) -> String {
    format!("{what} must contain {MIN_TOKEN_BYTES} to {MAX_TOKEN_BYTES} visible ASCII bytes")
}

/// A Worker origin: HTTPS, or HTTP to a loopback host, with no credentials, query or fragment
/// and no trailing slash
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Endpoint(Url);

impl Endpoint {
    /// Parses an origin, possibly with a path prefix
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        let mut url =
            Url::parse(value).map_err(|_| "API base URL must be a valid HTTP URL".to_owned())?;
        if url.username() != ""
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err("API base URL must not contain credentials, query, or fragment".to_owned());
        }
        let valid_scheme = match url.scheme() {
            "https" => true,
            "http" => url.host_str().is_some_and(is_loopback_host),
            _ => false,
        };
        if !valid_scheme {
            return Err(
                "API base URL must use HTTPS; HTTP is allowed only for loopback hosts".to_owned(),
            );
        }
        if url.host_str().is_none() {
            return Err("API base URL must include a host".to_owned());
        }
        let path = url.path().trim_end_matches('/').to_owned();
        url.set_path(&path);
        Ok(Self(url))
    }

    /// Returns the URL of `path`, which may carry a query, under this origin's path prefix
    pub(crate) fn join(&self, path: &str) -> Result<Url, String> {
        let mut base = self.0.clone();
        let prefix = format!("{}/", base.path().trim_end_matches('/'));
        base.set_path(&prefix);
        base.join(path.trim_start_matches('/'))
            .map_err(|error| format!("cannot build API URL: {error}"))
    }

    /// Returns the origin as text, without a trailing slash
    pub(crate) fn as_str(&self) -> &str {
        self.0.as_str().trim_end_matches('/')
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for Endpoint {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Checks that `path` is a regular file only its owner may read or write
pub(crate) fn ensure_owner_only_file(path: &Path, name: &str) -> Result<(), String> {
    let metadata = fs::metadata(path)
        .map_err(|error| format!("cannot inspect {name} file {}: {error}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("{name} path {} is not a file", path.display()));
    }
    #[cfg(unix)]
    if metadata.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "{name} file {} must deny group and other access (chmod 600)",
            path.display()
        ));
    }
    Ok(())
}

/// How the config file was chosen
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ConfigOrigin {
    /// `--config`
    Flag,
    /// `CLOUDLEASE_CONFIG` or `CLOUDECK_CONFIG`
    Env {
        /// The variable that named it
        variable: &'static str,
    },
    /// The first existing file of the default search list
    Search,
}

/// Where the config file is, and where the CLI looked for it
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct ConfigLocation {
    /// How the file was chosen
    pub(crate) origin: ConfigOrigin,
    /// The file read, or `None` when the search found none
    #[serde(serialize_with = "crate::report::lossy_optional_path")]
    pub(crate) resolved_path: Option<PathBuf>,
    /// Every path considered, in order
    #[serde(serialize_with = "crate::report::lossy_paths")]
    pub(crate) searched_paths: Vec<PathBuf>,
}

impl ConfigLocation {
    /// The file to point a reader at: the one read, else the first the search would read
    fn suggested_path(&self) -> String {
        self.resolved_path
            .as_ref()
            .or_else(|| self.searched_paths.first())
            .map_or_else(
                || "config.toml".to_owned(),
                |path| path.display().to_string(),
            )
    }
}

/// What the CLI was asked to load
#[derive(Clone, Copy)]
pub(crate) struct ConfigRequest<'a> {
    /// `--config`
    pub(crate) flag_path: Option<&'a Path>,
    /// `--context`
    pub(crate) flag_context: Option<&'a str>,
    /// The environment
    pub(crate) lookup: Lookup<'a>,
    /// Whose search order to follow
    pub(crate) platform: Platform,
}

/// Finds the config file without reading it
pub(crate) fn locate(request: ConfigRequest<'_>) -> ConfigLocation {
    if let Some(path) = request.flag_path {
        return ConfigLocation {
            origin: ConfigOrigin::Flag,
            resolved_path: Some(path.to_path_buf()),
            searched_paths: vec![path.to_path_buf()],
        };
    }
    if let Some((variable, value)) = EnvSetting::Config.read_named_from(request.lookup) {
        let path = PathBuf::from(value);
        return ConfigLocation {
            origin: ConfigOrigin::Env { variable },
            resolved_path: Some(path.clone()),
            searched_paths: vec![path],
        };
    }
    let searched_paths = search_paths(request.platform, &SearchDirs::from_lookup(request.lookup));
    ConfigLocation {
        origin: ConfigOrigin::Search,
        resolved_path: searched_paths.iter().find(|path| path.exists()).cloned(),
        searched_paths,
    }
}

/// How the context was chosen
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContextSource {
    /// `--context`
    Flag,
    /// `CLOUDLEASE_CONTEXT`
    Env,
    /// `default_context` in the config
    DefaultContext,
}

/// The selected named context
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct SelectedContext {
    /// Its name, a key of `[contexts]`
    pub(crate) name: String,
    /// How it was chosen
    pub(crate) source: ContextSource,
}

/// A token, as the config gives it
#[derive(Clone, Debug)]
enum TokenSource {
    /// `*_token`
    Inline(String),
    /// `*_token_file`, resolved against the config's directory
    File(PathBuf),
}

/// One Worker's table: its URL and its two tokens, each at most once
#[derive(Clone, Debug, Default)]
struct Section {
    api_base_url: Option<String>,
    first: Option<TokenSource>,
    second: Option<TokenSource>,
}

#[derive(Clone, Debug, Default)]
struct Sections {
    queue: Option<Section>,
    machines: Option<Section>,
}

/// A parsed config file
#[derive(Clone, Debug)]
struct ConfigFile {
    default_context: Option<String>,
    root: Sections,
    contexts: BTreeMap<String, Sections>,
}

/// A loaded configuration: where it came from, what it holds and the selected context
#[derive(Clone, Debug)]
pub(crate) struct Config {
    /// Where the file is
    pub(crate) location: ConfigLocation,
    file: Option<ConfigFile>,
    /// The selected context, or `None` for the top-level tables
    pub(crate) context: Option<SelectedContext>,
}

/// A config that could not be loaded, with where the CLI looked
#[derive(Clone, Debug)]
pub(crate) struct LoadFailure {
    /// Where the file is
    pub(crate) location: ConfigLocation,
    /// The reader-visible reason, which never repeats the file's text
    pub(crate) error: String,
}

/// Reads and parses the config, and selects the context
pub(crate) fn load(request: ConfigRequest<'_>) -> Result<Config, LoadFailure> {
    let location = locate(request);
    let fail = |error: String| LoadFailure {
        location: location.clone(),
        error,
    };
    let file = match (&location.origin, &location.resolved_path) {
        (_, Some(path)) if path.exists() => Some(read_config(path).map_err(fail)?),
        (ConfigOrigin::Flag | ConfigOrigin::Env { .. }, Some(path)) => {
            return Err(fail(format!(
                "config file {} does not exist",
                path.display()
            )));
        }
        _ => None,
    };
    let requested = request
        .flag_context
        .filter(|name| !name.is_empty())
        .map(|name| (name.to_owned(), ContextSource::Flag))
        .or_else(|| {
            EnvSetting::Context
                .read_from(request.lookup)
                .map(|name| (name.to_string_lossy().into_owned(), ContextSource::Env))
        })
        .or_else(|| {
            file.as_ref()
                .and_then(|file| file.default_context.clone())
                .map(|name| (name, ContextSource::DefaultContext))
        });
    let context = match requested {
        None => None,
        Some((name, source)) => {
            let defined = file
                .as_ref()
                .is_some_and(|file| file.contexts.contains_key(&name));
            if !defined {
                let available = file
                    .as_ref()
                    .map(|file| file.contexts.keys().cloned().collect::<Vec<_>>())
                    .unwrap_or_default();
                let available = if available.is_empty() {
                    "none are defined".to_owned()
                } else {
                    format!("defined: {}", available.join(", "))
                };
                return Err(fail(format!(
                    "context {name:?} is not a [contexts.{name}] table in {} ({available})",
                    location.suggested_path()
                )));
            }
            Some(SelectedContext { name, source })
        }
    };
    Ok(Config {
        location,
        file,
        context,
    })
}

fn read_config(path: &Path) -> Result<ConfigFile, String> {
    let contents = fs::read_to_string(path)
        .map_err(|error| format!("cannot read config {}: {error}", path.display()))?;
    let config = parse_config(&contents, path)?;
    if config.has_inline_token() {
        ensure_private_config(path)?;
    }
    Ok(config)
}

fn ensure_private_config(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        let mode = fs::metadata(path)
            .map_err(|error| {
                format!(
                    "cannot inspect config {} permissions: {error}",
                    path.display()
                )
            })?
            .permissions()
            .mode();
        if mode & 0o077 != 0 {
            return Err(format!(
                "config {} contains an inline token and must deny group and other access \
                 (chmod 600), or move the token to a *_token_file",
                path.display()
            ));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    default_context: Option<String>,
    queue: Option<RawQueue>,
    machines: Option<RawMachines>,
    #[serde(default)]
    contexts: BTreeMap<String, RawContext>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawQueue {
    api_base_url: Option<String>,
    operator_token: Option<String>,
    operator_token_file: Option<PathBuf>,
    admin_token: Option<String>,
    admin_token_file: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawMachines {
    api_base_url: Option<String>,
    operator_token: Option<String>,
    operator_token_file: Option<PathBuf>,
    client_token: Option<String>,
    client_token_file: Option<PathBuf>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawContext {
    queue: Option<RawQueue>,
    machines: Option<RawMachines>,
}

fn legacy_layout_error(path: &Path) -> String {
    format!(
        "config {} uses the old single-Worker layout (default_profile, [profiles.<name>] or a \
         top-level api_base_url / operator_token), which cloudlease no longer reads. Put the \
         queue Worker under [queue] (api_base_url, operator_token or operator_token_file, \
         admin_token or admin_token_file), the machines Worker under [machines] \
         (api_base_url, operator_token or operator_token_file, client_token or \
         client_token_file), and each named setup under [contexts.<name>.queue] and \
         [contexts.<name>.machines], chosen with default_context = \"<name>\" or --context",
        path.display()
    )
}

fn parse_config(contents: &str, path: &Path) -> Result<ConfigFile, String> {
    let table = toml::from_str::<toml::Table>(contents).map_err(|error| {
        format!(
            "config {} is not valid TOML {}",
            path.display(),
            location(contents, error.span())
        )
    })?;
    if LEGACY_KEYS.iter().any(|key| table.contains_key(*key)) {
        return Err(legacy_layout_error(path));
    }
    let raw = toml::from_str::<RawConfig>(contents).map_err(|error| {
        format!(
            "config {} is invalid {}: {}",
            path.display(),
            location(contents, error.span()),
            redact_schema_message(error.message())
        )
    })?;
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    let root = Sections {
        queue: raw
            .queue
            .map(|queue| queue_section(queue, base, "[queue]"))
            .transpose()?,
        machines: raw
            .machines
            .map(|machines| machines_section(machines, base, "[machines]"))
            .transpose()?,
    };
    let mut contexts = BTreeMap::new();
    for (name, context) in raw.contexts {
        let valid_name = !name.is_empty()
            && name.len() <= MAX_CONTEXT_NAME_BYTES
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
        if !valid_name {
            return Err(format!(
                "config {}: context names use 1 to {MAX_CONTEXT_NAME_BYTES} ASCII letters, \
                 digits, '-', '_' or '.'",
                path.display()
            ));
        }
        let sections = Sections {
            queue: context
                .queue
                .map(|queue| queue_section(queue, base, &format!("[contexts.{name}.queue]")))
                .transpose()?,
            machines: context
                .machines
                .map(|machines| {
                    machines_section(machines, base, &format!("[contexts.{name}.machines]"))
                })
                .transpose()?,
        };
        contexts.insert(name, sections);
    }
    if let Some(name) = &raw.default_context
        && !contexts.contains_key(name)
    {
        return Err(format!(
            "config {}: default_context {name:?} has no [contexts.{name}] table",
            path.display()
        ));
    }
    Ok(ConfigFile {
        default_context: raw.default_context,
        root,
        contexts,
    })
}

fn queue_section(raw: RawQueue, base: &Path, label: &str) -> Result<Section, String> {
    Ok(Section {
        api_base_url: raw.api_base_url,
        first: token_source(
            raw.operator_token,
            raw.operator_token_file,
            base,
            label,
            "operator",
        )?,
        second: token_source(raw.admin_token, raw.admin_token_file, base, label, "admin")?,
    })
}

fn machines_section(raw: RawMachines, base: &Path, label: &str) -> Result<Section, String> {
    Ok(Section {
        api_base_url: raw.api_base_url,
        first: token_source(
            raw.operator_token,
            raw.operator_token_file,
            base,
            label,
            "operator",
        )?,
        second: token_source(
            raw.client_token,
            raw.client_token_file,
            base,
            label,
            "client",
        )?,
    })
}

fn token_source(
    inline: Option<String>,
    file: Option<PathBuf>,
    base: &Path,
    label: &str,
    role: &str,
) -> Result<Option<TokenSource>, String> {
    match (inline, file) {
        (Some(_), Some(_)) => Err(format!(
            "{label} sets both {role}_token and {role}_token_file; keep only one"
        )),
        (Some(token), None) => Ok(Some(TokenSource::Inline(token))),
        (None, Some(file)) => Ok(Some(TokenSource::File(base.join(file)))),
        (None, None) => Ok(None),
    }
}

fn location(contents: &str, span: Option<std::ops::Range<usize>>) -> String {
    span.map_or_else(
        || "at an unknown location".to_owned(),
        |span| {
            let prefix = &contents[..span.start.min(contents.len())];
            let line = prefix.bytes().filter(|byte| *byte == b'\n').count() + 1;
            let column = prefix
                .rsplit_once('\n')
                .map_or(prefix.len(), |(_, tail)| tail.len())
                + 1;
            format!("at line {line}, column {column}")
        },
    )
}

// serde names an unknown key in backticks, and a token pasted as a key would be echoed; the
// keys it expects come from the schema, so only they are kept
fn redact_schema_message(message: &str) -> String {
    const HIDDEN: &str = "unknown key (not shown, since it may be a token)";
    if message.starts_with("unknown field") {
        return message.rsplit_once(", expected ").map_or_else(
            || HIDDEN.to_owned(),
            |(_, expected)| format!("{HIDDEN}, expected {expected}"),
        );
    }
    redact_quoted(message)
}

// a schema message may quote a misplaced value, which could be a token; serde quotes values
// with Rust escapes, so an escaped quote stays inside the redacted span
fn redact_quoted(message: &str) -> String {
    let mut redacted = String::with_capacity(message.len());
    let mut characters = message.chars();
    while let Some(character) = characters.next() {
        if character != '"' {
            redacted.push(character);
            continue;
        }
        redacted.push_str("\"…");
        // drop everything up to the closing quote, or to the end when there is none
        while let Some(inner) = characters.next() {
            match inner {
                '\\' => {
                    characters.next();
                }
                '"' => {
                    redacted.push('"');
                    break;
                }
                _ => {}
            }
        }
    }
    redacted
}

impl ConfigFile {
    fn has_inline_token(&self) -> bool {
        let inline = |section: &Option<Section>| {
            section.as_ref().is_some_and(|section| {
                [&section.first, &section.second]
                    .into_iter()
                    .any(|source| matches!(source, Some(TokenSource::Inline(_))))
            })
        };
        std::iter::once(&self.root)
            .chain(self.contexts.values())
            .any(|sections| inline(&sections.queue) || inline(&sections.machines))
    }
}

/// One Worker's resolved settings
#[derive(Clone, Debug)]
pub(crate) enum WorkerConfig<T> {
    /// Both a URL and a usable token are set
    Ready(T),
    /// Something needed is not set; `reason` says what to set and where
    Unconfigured {
        /// What to set
        reason: String,
        /// The URL, when only a token is missing
        endpoint: Option<Endpoint>,
    },
    /// A value is set but unusable: a bad URL, a malformed token or an unreadable token file
    Invalid {
        /// The URL, when it parsed
        endpoint: Option<Endpoint>,
        /// What is wrong
        error: String,
    },
}

/// Why a Worker has no usable token for one role
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Absent {
    /// Nothing sets it
    Unset,
    /// It is set but unusable: a malformed token or an unreadable or shared token file. The
    /// other role's token is still used for the commands it serves
    Broken(String),
}

impl Absent {
    /// The error, when the token is set but unusable
    pub(crate) fn broken(&self) -> Option<&str> {
        match self {
            Self::Unset => None,
            Self::Broken(error) => Some(error),
        }
    }
}

/// The queue Worker's tokens: an operator token, an admin token or both
#[derive(Clone, Debug)]
pub(crate) enum QueueTokens {
    /// Only the operator token
    Operator {
        /// The operator token
        operator: Token,
        /// Why the admin token is missing
        admin: Absent,
    },
    /// Only the admin token
    Admin {
        /// The admin token
        admin: Token,
        /// Why the operator token is missing
        operator: Absent,
    },
    /// Both
    Both {
        /// The operator token
        operator: Token,
        /// The admin token
        admin: Token,
    },
}

impl QueueTokens {
    /// The operator token, or why it is missing
    pub(crate) fn operator(&self) -> Result<&Token, &Absent> {
        match self {
            Self::Operator { operator, .. } | Self::Both { operator, .. } => Ok(operator),
            Self::Admin { operator, .. } => Err(operator),
        }
    }

    /// The admin token, or why it is missing
    pub(crate) fn admin(&self) -> Result<&Token, &Absent> {
        match self {
            Self::Admin { admin, .. } | Self::Both { admin, .. } => Ok(admin),
            Self::Operator { admin, .. } => Err(admin),
        }
    }

    /// The token for routes either role may read, the operator's first
    pub(crate) fn reader(&self) -> &Token {
        match self {
            Self::Operator { operator, .. } | Self::Both { operator, .. } => operator,
            Self::Admin { admin, .. } => admin,
        }
    }

    /// Every usable token, for redaction
    pub(crate) fn all(&self) -> Vec<&Token> {
        match self {
            Self::Operator {
                operator: token, ..
            }
            | Self::Admin { admin: token, .. } => {
                vec![token]
            }
            Self::Both { operator, admin } => vec![operator, admin],
        }
    }

    /// The error of a token that is set but unusable
    pub(crate) fn broken(&self) -> Option<&str> {
        match self {
            Self::Operator { admin: absent, .. }
            | Self::Admin {
                operator: absent, ..
            } => absent.broken(),
            Self::Both { .. } => None,
        }
    }
}

/// The queue Worker and its tokens
#[derive(Clone, Debug)]
pub(crate) struct QueueAccess {
    /// The Worker's origin
    pub(crate) endpoint: Endpoint,
    /// Its tokens
    pub(crate) tokens: QueueTokens,
}

/// Which machines token a request carries
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MachinesRole {
    /// The operator token: every class, run and the spend report
    Operator,
    /// A client token: its app's classes and runs
    Client,
}

impl MachinesRole {
    /// The role as a word
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Operator => "operator",
            Self::Client => "client",
        }
    }
}

/// The machines Worker's tokens: an operator token, a client token or both
#[derive(Clone, Debug)]
pub(crate) enum MachinesTokens {
    /// Only the operator token
    Operator {
        /// The operator token
        operator: Token,
        /// Why the client token is missing
        client: Absent,
    },
    /// Only a client token
    Client {
        /// The client token
        client: Token,
        /// Why the operator token is missing
        operator: Absent,
    },
    /// Both
    Both {
        /// The operator token
        operator: Token,
        /// The client token
        client: Token,
    },
}

impl MachinesTokens {
    /// The operator token, or why it is missing
    pub(crate) fn operator(&self) -> Result<&Token, &Absent> {
        match self {
            Self::Operator { operator, .. } | Self::Both { operator, .. } => Ok(operator),
            Self::Client { operator, .. } => Err(operator),
        }
    }

    /// The token for routes either role may read, the operator's first since it sees more
    pub(crate) fn reader(&self) -> (MachinesRole, &Token) {
        match self {
            Self::Operator { operator, .. } | Self::Both { operator, .. } => {
                (MachinesRole::Operator, operator)
            }
            Self::Client { client, .. } => (MachinesRole::Client, client),
        }
    }

    /// Every usable token, for redaction
    pub(crate) fn all(&self) -> Vec<&Token> {
        match self {
            Self::Operator {
                operator: token, ..
            }
            | Self::Client { client: token, .. } => {
                vec![token]
            }
            Self::Both { operator, client } => vec![operator, client],
        }
    }

    /// The error of a token that is set but unusable
    pub(crate) fn broken(&self) -> Option<&str> {
        match self {
            Self::Operator { client: absent, .. }
            | Self::Client {
                operator: absent, ..
            } => absent.broken(),
            Self::Both { .. } => None,
        }
    }
}

/// The machines Worker and its tokens
#[derive(Clone, Debug)]
pub(crate) struct MachinesAccess {
    /// The Worker's origin
    pub(crate) endpoint: Endpoint,
    /// Its tokens
    pub(crate) tokens: MachinesTokens,
}

/// The names one Worker's settings go by
struct WorkerKeys {
    table: &'static str,
    pick: fn(&Sections) -> Option<&Section>,
    url: EnvSetting,
    first: (EnvSetting, &'static str),
    second: (EnvSetting, &'static str),
    worker: &'static str,
}

const QUEUE_KEYS: WorkerKeys = WorkerKeys {
    table: "queue",
    pick: |sections| sections.queue.as_ref(),
    url: EnvSetting::QueueUrl,
    first: (EnvSetting::QueueOperatorToken, "operator"),
    second: (EnvSetting::QueueAdminToken, "admin"),
    worker: "queue Worker",
};

const MACHINES_KEYS: WorkerKeys = WorkerKeys {
    table: "machines",
    pick: |sections| sections.machines.as_ref(),
    url: EnvSetting::MachinesUrl,
    first: (EnvSetting::MachinesOperatorToken, "operator"),
    second: (EnvSetting::MachinesClientToken, "client"),
    worker: "machines Worker",
};

/// A Worker's first token, its second or both, with why the other is missing
enum TokenPair {
    First(Token, Absent),
    Second(Token, Absent),
    Both(Token, Token),
}

/// A Worker's URL and its checked tokens
struct Resolved {
    endpoint: Endpoint,
    tokens: TokenPair,
}

impl Config {
    /// The names of every `[contexts.<name>]` table
    pub(crate) fn available_contexts(&self) -> Vec<String> {
        self.file
            .as_ref()
            .map(|file| file.contexts.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Resolves the queue Worker
    pub(crate) fn queue(&self, lookup: Lookup<'_>) -> WorkerConfig<QueueAccess> {
        match self.resolve(&QUEUE_KEYS, lookup) {
            WorkerConfig::Ready(resolved) => {
                let tokens = match resolved.tokens {
                    TokenPair::Both(operator, admin) => QueueTokens::Both { operator, admin },
                    TokenPair::First(operator, admin) => QueueTokens::Operator { operator, admin },
                    TokenPair::Second(admin, operator) => QueueTokens::Admin { admin, operator },
                };
                WorkerConfig::Ready(QueueAccess {
                    endpoint: resolved.endpoint,
                    tokens,
                })
            }
            WorkerConfig::Unconfigured { reason, endpoint } => {
                WorkerConfig::Unconfigured { reason, endpoint }
            }
            WorkerConfig::Invalid { endpoint, error } => WorkerConfig::Invalid { endpoint, error },
        }
    }

    /// Resolves the machines Worker
    pub(crate) fn machines(&self, lookup: Lookup<'_>) -> WorkerConfig<MachinesAccess> {
        match self.resolve(&MACHINES_KEYS, lookup) {
            WorkerConfig::Ready(resolved) => {
                let tokens = match resolved.tokens {
                    TokenPair::Both(operator, client) => MachinesTokens::Both { operator, client },
                    TokenPair::First(operator, client) => {
                        MachinesTokens::Operator { operator, client }
                    }
                    TokenPair::Second(client, operator) => {
                        MachinesTokens::Client { client, operator }
                    }
                };
                WorkerConfig::Ready(MachinesAccess {
                    endpoint: resolved.endpoint,
                    tokens,
                })
            }
            WorkerConfig::Unconfigured { reason, endpoint } => {
                WorkerConfig::Unconfigured { reason, endpoint }
            }
            WorkerConfig::Invalid { endpoint, error } => WorkerConfig::Invalid { endpoint, error },
        }
    }

    // the table for one Worker: the context's when it has one, else the top-level one
    fn section(&self, keys: &WorkerKeys) -> (Option<&Section>, String) {
        let (pick, table) = (keys.pick, keys.table);
        let Some(file) = &self.file else {
            return (None, format!("[{table}]"));
        };
        if let Some(context) = &self.context
            && let Some(section) = file.contexts.get(&context.name).and_then(pick)
        {
            return (
                Some(section),
                format!("[contexts.{}.{table}]", context.name),
            );
        }
        (pick(&file.root), format!("[{table}]"))
    }

    fn resolve(&self, keys: &WorkerKeys, lookup: Lookup<'_>) -> WorkerConfig<Resolved> {
        let (section, label) = self.section(keys);
        let config_path = self.location.suggested_path();
        let url = keys
            .url
            .read_named_from(lookup)
            .map(|(variable, value)| (variable.to_owned(), value.to_string_lossy().into_owned()))
            .or_else(|| {
                section
                    .and_then(|section| section.api_base_url.clone())
                    .map(|url| (format!("{label} api_base_url"), url))
            });
        let endpoint = match url {
            None => None,
            Some((source, url)) => match Endpoint::parse(&url) {
                Ok(endpoint) => Some(endpoint),
                Err(error) => {
                    return WorkerConfig::Invalid {
                        endpoint: None,
                        error: format!("{source}: {error}"),
                    };
                }
            },
        };
        let token = |(setting, role): (EnvSetting, &str), source: Option<&TokenSource>| {
            resolve_token(setting, role, source, &label, lookup)
        };
        let first = token(keys.first, section.and_then(|s| s.first.as_ref()));
        let second = token(keys.second, section.and_then(|s| s.second.as_ref()));
        // an unusable token fails only when no usable one is left; otherwise it fails just the
        // commands that need it
        let absent = |result: Result<Option<Token>, String>| match result {
            Ok(Some(token)) => Ok(token),
            Ok(None) => Err(Absent::Unset),
            Err(error) => Err(Absent::Broken(error)),
        };
        let tokens = match (absent(first), absent(second)) {
            (Ok(first), Ok(second)) => Some(TokenPair::Both(first, second)),
            (Ok(first), Err(second)) => Some(TokenPair::First(first, second)),
            (Err(first), Ok(second)) => Some(TokenPair::Second(second, first)),
            (Err(Absent::Broken(error)), _) | (_, Err(Absent::Broken(error))) => {
                return WorkerConfig::Invalid { endpoint, error };
            }
            (Err(Absent::Unset), Err(Absent::Unset)) => None,
        };
        let (first_env, first_role) = keys.first;
        let (second_env, second_role) = keys.second;
        let Some(endpoint) = endpoint else {
            return WorkerConfig::Unconfigured {
                reason: format!(
                    "no {} URL: set {} or api_base_url under {label} in {config_path}",
                    keys.worker,
                    keys.url.name()
                ),
                endpoint: None,
            };
        };
        let tokens = match tokens {
            Some(tokens) => tokens,
            None => {
                return WorkerConfig::Unconfigured {
                    reason: format!(
                        "no {} token: set {} or {}, or {first_role}_token_file or \
                     {second_role}_token_file under {label} in {config_path}",
                        keys.worker,
                        first_env.name(),
                        second_env.name()
                    ),
                    endpoint: Some(endpoint),
                };
            }
        };
        WorkerConfig::Ready(Resolved { endpoint, tokens })
    }
}

fn resolve_token(
    setting: EnvSetting,
    role: &str,
    source: Option<&TokenSource>,
    label: &str,
    lookup: Lookup<'_>,
) -> Result<Option<Token>, String> {
    if let Some((variable, value)) = setting.read_named_from(lookup) {
        let value = value.to_string_lossy();
        return Token::parse(&value)
            .map(Some)
            .ok_or_else(|| token_shape_error(variable));
    }
    match source {
        None => Ok(None),
        Some(TokenSource::Inline(token)) => Token::parse(token)
            .map(Some)
            .ok_or_else(|| token_shape_error(&format!("{label} {role}_token"))),
        Some(TokenSource::File(path)) => {
            let what = format!("{label} {role}_token_file");
            read_token_file(path, &what).map(Some)
        }
    }
}

fn read_token_file(path: &Path, what: &str) -> Result<Token, String> {
    ensure_owner_only_file(path, what)?;
    let mut text = String::new();
    File::open(path)
        .and_then(|file| file.take(MAX_TOKEN_FILE_BYTES).read_to_string(&mut text))
        .map_err(|error| format!("cannot read {what} {}: {error}", path.display()))?;
    Token::parse(text.trim())
        .ok_or_else(|| token_shape_error(&format!("{what} {}", path.display())))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, ffi::OsString, fs, path::Path};

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;

    use super::{
        ConfigOrigin, ConfigRequest, ContextSource, Endpoint, MachinesRole, Platform, QueueTokens,
        Token, WorkerConfig, load, parse_config, redact_quoted,
    };

    const OPERATOR: &str = "operator-token-operator-token-0001";
    const ADMIN: &str = "admin-token-admin-token-admin-0001";
    const CLIENT: &str = "client-token-client-token-clien-01";

    fn env(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let vars: BTreeMap<String, OsString> = vars
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect();
        move |name| vars.get(name).cloned()
    }

    fn write_private(path: &Path, contents: &str) {
        fs::write(path, contents).unwrap();
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn endpoints_allow_https_or_loopback_http_and_keep_a_path_prefix() {
        assert!(Endpoint::parse("http://127.0.0.1:8787").is_ok());
        assert!(Endpoint::parse("http://[::1]:8787").is_ok());
        assert!(Endpoint::parse("http://example.test").is_err());
        assert!(Endpoint::parse("https://user@example.test").is_err());
        let endpoint = Endpoint::parse("https://example.test/cloudeck/").unwrap();
        assert_eq!(endpoint.as_str(), "https://example.test/cloudeck");
        assert_eq!(
            endpoint.join("/v1/runs?state=all").unwrap().as_str(),
            "https://example.test/cloudeck/v1/runs?state=all"
        );
        assert_eq!(
            Endpoint::parse("https://example.test").unwrap().as_str(),
            "https://example.test"
        );
    }

    #[test]
    fn tokens_are_32_to_256_visible_ascii_bytes_and_never_debug_printed() {
        assert!(Token::parse(&"x".repeat(31)).is_none());
        assert!(Token::parse(&"x".repeat(257)).is_none());
        assert!(Token::parse(&format!("{} ", "x".repeat(32))).is_none());
        let token = Token::parse(OPERATOR).unwrap();
        assert_eq!(format!("{token:?}"), "Token(<redacted>)");
    }

    #[test]
    fn legacy_profiles_layout_is_refused_with_the_new_layout_named() {
        for legacy in [
            "default_profile = \"prod\"\n[profiles.prod]\napi_base_url = \"https://q.test\"\n",
            "api_base_url = \"https://q.test\"\n",
            "[profile.prod]\napi_base_url = \"https://q.test\"\n",
        ] {
            let error = parse_config(legacy, Path::new("/c/config.toml")).unwrap_err();
            assert!(error.contains("old single-Worker layout"), "{error}");
            assert!(error.contains("[queue]"), "{error}");
            assert!(error.contains("[machines]"), "{error}");
            assert!(error.contains("[contexts.<name>.queue]"), "{error}");
        }
    }

    #[test]
    fn unknown_keys_are_refused_without_echoing_values() {
        let error = parse_config(
            &format!("[queue]\napi_base_url = \"https://q.test\"\nsecret = \"{OPERATOR}\"\n"),
            Path::new("config.toml"),
        )
        .unwrap_err();
        assert!(error.contains("unknown key (not shown"), "{error}");
        assert!(error.contains("expected one of `api_base_url`"), "{error}");
        assert!(error.contains("line 3"), "{error}");

        let error = parse_config(
            &format!("queue = \"{OPERATOR}\"\n"),
            Path::new("config.toml"),
        )
        .unwrap_err();
        assert!(!error.contains(OPERATOR), "{error}");

        let error =
            parse_config(&format!("[queue]\nx = \"{OPERATOR}\n"), Path::new("c.toml")).unwrap_err();
        assert!(!error.contains(OPERATOR), "{error}");
        assert!(error.contains("line"), "{error}");
        assert_eq!(
            redact_quoted("string \"abc\", expected"),
            "string \"…\", expected"
        );
        assert_eq!(
            redact_quoted(r#"string "ab\"cd\\", expected "x"#),
            "string \"…\", expected \"…"
        );
        // a token pasted as a quoted key
        let error = parse_config(
            &format!("[queue]\n\"{OPERATOR}\" = 1\n"),
            Path::new("c.toml"),
        )
        .unwrap_err();
        assert!(!error.contains(OPERATOR), "{error}");
        assert!(error.contains("unknown key (not shown"), "{error}");
        assert!(error.contains("`operator_token_file`"), "{error}");
        // a token with an embedded quote, misplaced where a table belongs
        let quoted = "abcdefghij\\\"klmnopqrstuvwxyz0123456789";
        let error =
            parse_config(&format!("queue = \"{quoted}\"\n"), Path::new("c.toml")).unwrap_err();
        assert!(!error.contains("klmnop"), "{error}");
        assert!(!error.contains("abcdef"), "{error}");
    }

    #[test]
    fn inline_and_file_for_one_token_are_refused() {
        let error = parse_config(
            &format!("[machines]\nclient_token = \"{CLIENT}\"\nclient_token_file = \"t\"\n"),
            Path::new("config.toml"),
        )
        .unwrap_err();
        assert_eq!(
            error,
            "[machines] sets both client_token and client_token_file; keep only one"
        );
    }

    #[test]
    fn contexts_replace_top_level_tables_whole_and_env_overrides_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        write_private(
            &path,
            &format!(
                r#"
default_context = "prod"

[queue]
api_base_url = "https://queue.test"
operator_token = "{OPERATOR}"

[machines]
api_base_url = "https://machines.test"
client_token = "{CLIENT}"

[contexts.prod.machines]
api_base_url = "https://machines-prod.test"
operator_token = "{OPERATOR}"

[contexts.lab.queue]
api_base_url = "https://queue-lab.test"
admin_token = "{ADMIN}"
"#
            ),
        );
        let no_env = env(&[]);
        let request = ConfigRequest {
            flag_path: Some(&path),
            flag_context: None,
            lookup: &no_env,
            platform: Platform::Xdg,
        };
        let config = load(request).unwrap();
        assert_eq!(config.location.origin, ConfigOrigin::Flag);
        let context = config.context.as_ref().unwrap();
        assert_eq!(
            (context.name.as_str(), context.source),
            ("prod", ContextSource::DefaultContext)
        );
        assert_eq!(config.available_contexts(), ["lab", "prod"]);
        let WorkerConfig::Ready(machines) = config.machines(&no_env) else {
            panic!("machines must resolve");
        };
        assert_eq!(machines.endpoint.as_str(), "https://machines-prod.test");
        assert_eq!(machines.tokens.reader().0, MachinesRole::Operator);
        // prod has no queue table, so the top-level one applies
        let WorkerConfig::Ready(queue) = config.queue(&no_env) else {
            panic!("queue must resolve");
        };
        assert_eq!(queue.endpoint.as_str(), "https://queue.test");
        assert!(matches!(queue.tokens, QueueTokens::Operator { .. }));

        let lab = load(ConfigRequest {
            flag_context: Some("lab"),
            ..request
        })
        .unwrap();
        let WorkerConfig::Ready(queue) = lab.queue(&no_env) else {
            panic!("lab queue must resolve");
        };
        assert_eq!(queue.endpoint.as_str(), "https://queue-lab.test");
        assert!(matches!(queue.tokens, QueueTokens::Admin { .. }));

        let overridden = env(&[
            ("CLOUDLEASE_CONTEXT", "lab"),
            ("CLOUDLEASE_MACHINES_URL", "http://127.0.0.1:9"),
        ]);
        let lab = load(ConfigRequest {
            lookup: &overridden,
            ..request
        })
        .unwrap();
        assert_eq!(lab.context.as_ref().unwrap().source, ContextSource::Env);
        let WorkerConfig::Ready(machines) = lab.machines(&overridden) else {
            panic!("machines must resolve");
        };
        assert_eq!(machines.endpoint.as_str(), "http://127.0.0.1:9");
        assert_eq!(machines.tokens.reader().0, MachinesRole::Client);

        let missing = load(ConfigRequest {
            flag_context: Some("nope"),
            ..request
        })
        .unwrap_err();
        assert!(
            missing.error.contains("defined: lab, prod"),
            "{}",
            missing.error
        );
    }

    #[cfg(unix)]
    #[test]
    fn inline_tokens_need_a_private_config_and_token_files_must_be_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(
            &path,
            format!(
                "[queue]\napi_base_url = \"https://q.test\"\noperator_token = \"{OPERATOR}\"\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let no_env = env(&[]);
        let request = ConfigRequest {
            flag_path: Some(&path),
            flag_context: None,
            lookup: &no_env,
            platform: Platform::Xdg,
        };
        let error = load(request).unwrap_err().error;
        assert!(
            error.contains("must deny group and other access"),
            "{error}"
        );

        // a file reference needs no private config, but the token file must be private
        fs::write(
            &path,
            "[machines]\napi_base_url = \"https://m.test\"\noperator_token_file = \"op.token\"\n",
        )
        .unwrap();
        let token = dir.path().join("op.token");
        fs::write(&token, format!("{OPERATOR}\n")).unwrap();
        fs::set_permissions(&token, fs::Permissions::from_mode(0o640)).unwrap();
        let config = load(request).unwrap();
        let WorkerConfig::Invalid { endpoint, error } = config.machines(&no_env) else {
            panic!("a shared token file must be refused");
        };
        assert_eq!(endpoint.unwrap().as_str(), "https://m.test");
        assert!(error.contains("[machines] operator_token_file"), "{error}");
        assert!(error.contains("chmod 600"), "{error}");

        fs::set_permissions(&token, fs::Permissions::from_mode(0o600)).unwrap();
        let WorkerConfig::Ready(machines) = config.machines(&no_env) else {
            panic!("a private token file must be read");
        };
        assert_eq!(machines.tokens.operator().unwrap().expose(), OPERATOR);
    }

    #[test]
    fn missing_values_say_what_to_set() {
        let no_env = env(&[]);
        let config = load(ConfigRequest {
            flag_path: None,
            flag_context: None,
            lookup: &no_env,
            platform: Platform::Xdg,
        })
        .unwrap();
        let WorkerConfig::Unconfigured { reason, endpoint } = config.machines(&no_env) else {
            panic!("nothing is configured");
        };
        assert!(endpoint.is_none());
        assert!(reason.contains("CLOUDLEASE_MACHINES_URL"), "{reason}");

        let url_only = env(&[("CLOUDLEASE_QUEUE_URL", "https://q.test")]);
        let WorkerConfig::Unconfigured { reason, endpoint } = config.queue(&url_only) else {
            panic!("no token is configured");
        };
        assert_eq!(endpoint.unwrap().as_str(), "https://q.test");
        assert!(
            reason.contains("CLOUDLEASE_QUEUE_OPERATOR_TOKEN"),
            "{reason}"
        );

        let bad = env(&[
            ("CLOUDLEASE_QUEUE_URL", "https://q.test"),
            ("CLOUDLEASE_OPERATOR_TOKEN", "short"),
        ]);
        let WorkerConfig::Invalid { error, .. } = config.queue(&bad) else {
            panic!("a short token is invalid");
        };
        assert_eq!(
            error,
            "CLOUDLEASE_OPERATOR_TOKEN must contain 32 to 256 visible ASCII bytes"
        );
    }
}
