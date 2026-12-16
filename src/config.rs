use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use subtle::ConstantTimeEq;
use thiserror::Error;
use ureq::http::Uri;

use crate::text::Replacement;
use crate::xdg::{self, Env};

const API_KEY_VARIABLE: &str = "COPPER_DICTATE_FINAL_API_KEY";
const LIVE_API_KEY_VARIABLE: &str = "COPPER_DICTATE_LIVE_API_KEY";
const CORRECTION_API_KEY_VARIABLE: &str = "COPPER_DICTATE_CORRECTION_API_KEY";
const DEFAULT_CORRECTION_TIMEOUT_MS: u64 = 3000;
const DEFAULT_LIVE_INTERVAL_MS: u64 = 1000;
const DEFAULT_LIVE_CONTEXT_MS: u64 = 10_000;
const DEFAULT_LIVE_WINDOW_MS: u64 = 15_000;
const DEFAULT_LIVE_SETTLED_AFTER_MS: u64 = 1000;
const DEFAULT_MAX_RECORDING_SECONDS: u64 = 15 * 60;
const DEFAULT_ANSWER_TIMEOUT_SECONDS: u64 = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FinalServerConfig {
    pub(crate) endpoint: Uri,
    pub(crate) model: String,
    pub(crate) api_key: Option<ApiKey>,
    /// How long the final server may take to answer beyond the recording's length.
    pub(crate) answer_timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LiveServerConfig {
    pub(crate) kind: LiveServerKind,
    pub(crate) endpoint: Uri,
    pub(crate) model: String,
    pub(crate) api_key: Option<ApiKey>,
    /// How often the live text is brought up to date.
    pub(crate) interval: Duration,
    /// How much speech, its pauses shortened, a window reaches back before the end of the agreed
    /// text.
    pub(crate) context: Duration,
    pub(crate) longest_window: Duration,
    /// The recording after a last word before it is agreed on.
    pub(crate) settled_after: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CorrectionConfig {
    pub(crate) endpoint: Uri,
    pub(crate) model: String,
    pub(crate) api_key: Option<ApiKey>,
    pub(crate) timeout: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LiveServerKind {
    /// A transcription endpoint the client sends windows of the recording to.
    Transcription,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ApiKey(String);

impl ApiKey {
    pub(crate) fn parse(raw: &[u8]) -> Result<Self, KeyError> {
        let key = raw.trim_ascii();
        if key.is_empty() {
            return Err(KeyError::Empty);
        }
        if !key.iter().all(u8::is_ascii_graphic) {
            return Err(KeyError::Invalid);
        }
        String::from_utf8(key.to_vec())
            .map(Self)
            .map_err(|_| KeyError::Invalid)
    }

    pub(crate) fn bearer(&self) -> String {
        format!("Bearer {}", self.0)
    }

    pub(crate) fn authorizes(&self, authorization: &[u8]) -> bool {
        self.bearer().as_bytes().ct_eq(authorization).into()
    }
}

impl fmt::Debug for ApiKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ApiKey(..)")
    }
}

#[derive(Debug, Error)]
pub(crate) enum KeyError {
    #[error("cannot be read: {0}")]
    Read(io::Error),
    #[error("is empty")]
    Empty,
    #[error(
        "holds no valid key: only visible ASCII characters are allowed, without spaces or line breaks"
    )]
    Invalid,
}

#[derive(Debug, Error)]
pub(crate) enum ConfigError {
    #[error(
        "neither XDG_CONFIG_HOME nor HOME is set to an absolute path, so the configuration file cannot be found"
    )]
    NoConfigDir,
    #[error("the configuration file {0} does not exist")]
    Missing(PathBuf),
    #[error("cannot read the configuration file {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("the configuration file {path} is invalid: {message}")]
    Invalid { path: PathBuf, message: String },
    #[error("the API key file {path} (api_key_file in {config}) {problem}")]
    KeyFile {
        path: PathBuf,
        config: PathBuf,
        problem: KeyError,
    },
    #[error("the environment variable {API_KEY_VARIABLE} {0}")]
    KeyVariable(KeyError),
    #[error("the environment variable {LIVE_API_KEY_VARIABLE} {0}")]
    LiveKeyVariable(KeyError),
    #[error("the environment variable {CORRECTION_API_KEY_VARIABLE} {0}")]
    CorrectionKeyVariable(KeyError),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FinalSection {
    endpoint: String,
    model: String,
    api_key_file: Option<PathBuf>,
    #[serde(default = "default_answer_timeout_seconds")]
    answer_timeout_seconds: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CorrectionSection {
    #[serde(default = "default_enabled")]
    enabled: bool,
    endpoint: String,
    model: String,
    api_key_file: Option<PathBuf>,
    #[serde(default = "default_correction_timeout_ms")]
    timeout_ms: u64,
}

fn default_correction_timeout_ms() -> u64 {
    DEFAULT_CORRECTION_TIMEOUT_MS
}

fn default_answer_timeout_seconds() -> u64 {
    DEFAULT_ANSWER_TIMEOUT_SECONDS
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LiveSection {
    #[serde(default = "default_enabled")]
    enabled: bool,
    kind: LiveServerKind,
    endpoint: String,
    model: String,
    api_key_file: Option<PathBuf>,
    #[serde(default = "default_live_interval_ms")]
    interval_ms: u64,
    #[serde(default = "default_live_context_ms")]
    context_ms: u64,
    #[serde(default = "default_live_window_ms")]
    window_ms: u64,
    #[serde(default = "default_live_settled_after_ms")]
    settled_after_ms: u64,
}

fn default_enabled() -> bool {
    true
}

fn default_live_interval_ms() -> u64 {
    DEFAULT_LIVE_INTERVAL_MS
}

fn default_live_context_ms() -> u64 {
    DEFAULT_LIVE_CONTEXT_MS
}

fn default_live_window_ms() -> u64 {
    DEFAULT_LIVE_WINDOW_MS
}

fn default_live_settled_after_ms() -> u64 {
    DEFAULT_LIVE_SETTLED_AFTER_MS
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReplacementEntry {
    from: String,
    to: String,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct RecordingSection {
    max_seconds: u64,
}

impl Default for RecordingSection {
    fn default() -> Self {
        Self {
            max_seconds: DEFAULT_MAX_RECORDING_SECONDS,
        }
    }
}

pub(crate) fn file_path(env: Env<'_>, name: &str) -> Result<PathBuf, ConfigError> {
    let config_home = xdg::config_home(env).ok_or(ConfigError::NoConfigDir)?;
    Ok(xdg::app_dir(&config_home).join(name))
}

pub(crate) fn recording_limit(section: &RecordingSection) -> Result<Duration, String> {
    if section.max_seconds == 0 {
        return Err("max_seconds in [recording] must be at least 1".to_owned());
    }
    Ok(Duration::from_secs(section.max_seconds))
}

pub(crate) fn read(path: &Path) -> Result<String, ConfigError> {
    fs::read_to_string(path).map_err(|source| match source.kind() {
        io::ErrorKind::NotFound => ConfigError::Missing(path.to_owned()),
        _ => ConfigError::Read {
            path: path.to_owned(),
            source,
        },
    })
}

pub(crate) fn final_server(
    section: FinalSection,
    path: &Path,
    env: Env<'_>,
) -> Result<FinalServerConfig, ConfigError> {
    let invalid = |message: String| ConfigError::Invalid {
        path: path.to_owned(),
        message,
    };
    if section.answer_timeout_seconds == 0 {
        return Err(invalid(
            "answer_timeout_seconds in [final] must be at least 1".to_owned(),
        ));
    }
    Ok(FinalServerConfig {
        endpoint: endpoint(&section.endpoint, "final").map_err(invalid)?,
        model: section.model,
        api_key: api_key(
            section.api_key_file,
            API_KEY_VARIABLE,
            ConfigError::KeyVariable,
            path,
            env,
        )?,
        answer_timeout: Duration::from_secs(section.answer_timeout_seconds),
    })
}

pub(crate) fn correction(
    section: CorrectionSection,
    path: &Path,
    env: Env<'_>,
) -> Result<Option<CorrectionConfig>, ConfigError> {
    let invalid = |message: String| ConfigError::Invalid {
        path: path.to_owned(),
        message,
    };
    if section.timeout_ms == 0 {
        return Err(invalid(
            "timeout_ms in [correction] must be at least 1".to_owned(),
        ));
    }
    let endpoint = endpoint(&section.endpoint, "correction").map_err(invalid)?;
    if !section.enabled {
        return Ok(None);
    }
    Ok(Some(CorrectionConfig {
        endpoint,
        model: section.model,
        api_key: api_key(
            section.api_key_file,
            CORRECTION_API_KEY_VARIABLE,
            ConfigError::CorrectionKeyVariable,
            path,
            env,
        )?,
        timeout: Duration::from_millis(section.timeout_ms),
    }))
}

pub(crate) fn live_server(
    live: LiveSection,
    path: &Path,
    env: Env<'_>,
) -> Result<Option<LiveServerConfig>, ConfigError> {
    let invalid = |message: String| ConfigError::Invalid {
        path: path.to_owned(),
        message,
    };
    if live.interval_ms == 0 {
        return Err(invalid(
            "interval_ms in [live] must be at least 1".to_owned(),
        ));
    }
    if live.context_ms >= live.window_ms {
        return Err(invalid(
            "context_ms in [live] must be less than window_ms".to_owned(),
        ));
    }
    if live.context_ms == 0 {
        return Err(invalid(
            "context_ms in [live] must be at least 1".to_owned(),
        ));
    }
    let endpoint = endpoint(&live.endpoint, "live").map_err(invalid)?;
    if !live.enabled {
        return Ok(None);
    }
    Ok(Some(LiveServerConfig {
        kind: live.kind,
        endpoint,
        model: live.model,
        api_key: api_key(
            live.api_key_file,
            LIVE_API_KEY_VARIABLE,
            ConfigError::LiveKeyVariable,
            path,
            env,
        )?,
        interval: Duration::from_millis(live.interval_ms),
        context: Duration::from_millis(live.context_ms),
        longest_window: Duration::from_millis(live.window_ms),
        settled_after: Duration::from_millis(live.settled_after_ms),
    }))
}

fn api_key(
    key_file: Option<PathBuf>,
    variable: &str,
    variable_error: fn(KeyError) -> ConfigError,
    path: &Path,
    env: Env<'_>,
) -> Result<Option<ApiKey>, ConfigError> {
    match key_file {
        Some(key_file) => from_key_file(&key_file, path).map(Some),
        None => match env(variable) {
            Some(value) if !value.is_empty() => Ok(Some(
                ApiKey::parse(value.as_encoded_bytes()).map_err(variable_error)?,
            )),
            _ => Ok(None),
        },
    }
}

pub(crate) fn from_key_file(key_file: &Path, path: &Path) -> Result<ApiKey, ConfigError> {
    let key_file = path.parent().unwrap_or(Path::new("")).join(key_file);
    fs::read(&key_file)
        .map_err(KeyError::Read)
        .and_then(|raw| ApiKey::parse(&raw))
        .map_err(|problem| ConfigError::KeyFile {
            path: key_file,
            config: path.to_owned(),
            problem,
        })
}

pub(crate) fn terms(terms: &[String]) -> Result<Vec<String>, String> {
    terms
        .iter()
        .map(|term| {
            let term = term.trim();
            if term.is_empty() {
                Err("terms in [text] must not hold an empty term".to_owned())
            } else {
                Ok(term.to_owned())
            }
        })
        .collect()
}

pub(crate) fn replacements(entries: &[ReplacementEntry]) -> Result<Vec<Replacement>, String> {
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            Replacement::new(&entry.from, &entry.to).ok_or_else(|| {
                format!(
                    "from in entry {} of replacements in [text] must not be empty",
                    index + 1
                )
            })
        })
        .collect()
}

fn endpoint(text: &str, section: &str) -> Result<Uri, String> {
    let invalid = || {
        format!("endpoint in [{section}] must be an http or https URL with a host, not {text:?}")
    };
    let uri: Uri = text.parse().map_err(|_| invalid())?;
    let web = matches!(uri.scheme_str(), Some("http" | "https"));
    let has_host = uri.host().is_some_and(|host| !host.is_empty());
    if web && has_host {
        Ok(uri)
    } else {
        Err(invalid())
    }
}
