use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use subtle::ConstantTimeEq;
use thiserror::Error;
use ureq::http::Uri;

use crate::session::Replacement;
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
#[cfg(feature = "desktop")]
const DEFAULT_RESTORE_TIMEOUT_MS: u64 = 1000;
/// Claude Code shows a paste of more UTF-16 code units than this only as "[Pasted text #N]".
#[cfg(feature = "desktop")]
const DEFAULT_PIECE_MAX_CHARS: usize = 800;
const DEFAULT_ANSWER_TIMEOUT_SECONDS: u64 = 30;

#[cfg(feature = "desktop")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Config {
    /// At least one of the final server and the live server is set.
    pub(crate) final_server: Option<FinalServerConfig>,
    /// `None` while the live preview is off.
    pub(crate) live_server: Option<LiveServerConfig>,
    pub(crate) correction: Option<CorrectionConfig>,
    pub(crate) terms: Vec<String>,
    pub(crate) replacements: Vec<Replacement>,
    pub(crate) max_recording: Duration,
    pub(crate) insertion: InsertionConfig,
    pub(crate) notifications: NotificationConfig,
}

#[cfg(feature = "desktop")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotificationConfig {
    pub(crate) enabled: bool,
}

#[cfg(feature = "desktop")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InsertionConfig {
    /// How long a pasted text or piece waits for the target to read it before the previous
    /// contents come back or the next piece follows.
    pub(crate) restore_timeout: Duration,
    /// The most UTF-16 code units one piece of a final text holds; 0 pastes every text whole.
    pub(crate) piece_max_chars: usize,
}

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

#[cfg(feature = "desktop")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(rename = "final")]
    final_server: Option<FinalSection>,
    #[serde(rename = "live")]
    live_server: Option<LiveSection>,
    correction: Option<CorrectionSection>,
    #[serde(default)]
    text: TextSection,
    #[serde(default)]
    recording: RecordingSection,
    #[serde(default)]
    insertion: InsertionSection,
    #[serde(default)]
    notifications: NotificationsSection,
}

#[cfg(feature = "desktop")]
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct NotificationsSection {
    enabled: bool,
}

#[cfg(feature = "desktop")]
impl Default for NotificationsSection {
    fn default() -> Self {
        Self { enabled: true }
    }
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

#[cfg(feature = "desktop")]
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TextSection {
    terms: Vec<String>,
    replacements: Vec<ReplacementEntry>,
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

#[cfg(feature = "desktop")]
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct InsertionSection {
    restore_timeout_ms: u64,
    piece_max_chars: usize,
}

#[cfg(feature = "desktop")]
impl Default for InsertionSection {
    fn default() -> Self {
        Self {
            restore_timeout_ms: DEFAULT_RESTORE_TIMEOUT_MS,
            piece_max_chars: DEFAULT_PIECE_MAX_CHARS,
        }
    }
}

#[cfg(feature = "desktop")]
pub(crate) fn path(env: Env<'_>) -> Result<PathBuf, ConfigError> {
    file_path(env, "config.toml")
}

pub(crate) fn file_path(env: Env<'_>, name: &str) -> Result<PathBuf, ConfigError> {
    let config_home = xdg::config_home(env).ok_or(ConfigError::NoConfigDir)?;
    Ok(xdg::app_dir(&config_home).join(name))
}

#[cfg(feature = "desktop")]
pub(crate) fn load(path: &Path, env: Env<'_>) -> Result<Config, ConfigError> {
    let text = read(path)?;
    let invalid = |message: String| ConfigError::Invalid {
        path: path.to_owned(),
        message,
    };
    if let Some(field) = moved_to_text(&text) {
        return Err(invalid(format!(
            "{field} is no longer read from [final]: move it to [text]"
        )));
    }
    let file: File = toml::from_str(&text).map_err(|error| invalid(error.to_string()))?;
    let max_recording = recording_limit(&file.recording).map_err(invalid)?;
    if file.insertion.restore_timeout_ms == 0 {
        return Err(invalid(
            "restore_timeout_ms in [insertion] must be at least 1".to_owned(),
        ));
    }

    let final_server = match file.final_server {
        Some(section) => Some(final_server(section, path, env)?),
        None => None,
    };
    let live_server = match file.live_server {
        Some(live) => live_server(live, path, env)?,
        None => None,
    };
    if final_server.is_none() && live_server.is_none() {
        return Err(invalid(
            "the configuration needs a [final] section, a [live] section that is not turned off, or both".to_owned(),
        ));
    }
    let correction = match file.correction {
        Some(section) => correction(section, path, env)?,
        None => None,
    };

    let terms = terms(&file.text.terms).map_err(invalid)?;
    let replacements = replacements(&file.text.replacements).map_err(invalid)?;

    Ok(Config {
        final_server,
        live_server,
        correction,
        terms,
        replacements,
        max_recording,
        insertion: InsertionConfig {
            restore_timeout: Duration::from_millis(file.insertion.restore_timeout_ms),
            piece_max_chars: file.insertion.piece_max_chars,
        },
        notifications: NotificationConfig {
            enabled: file.notifications.enabled,
        },
    })
}

pub(crate) fn recording_limit(section: &RecordingSection) -> Result<Duration, String> {
    if section.max_seconds == 0 {
        return Err("max_seconds in [recording] must be at least 1".to_owned());
    }
    Ok(Duration::from_secs(section.max_seconds))
}

#[cfg(feature = "desktop")]
fn moved_to_text(text: &str) -> Option<&'static str> {
    let file: toml::Table = text.parse().ok()?;
    let final_section = file.get("final")?.as_table()?;
    ["terms", "replacements"]
        .into_iter()
        .find(|field| final_section.contains_key(*field))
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

#[cfg(feature = "desktop")]
#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::os::unix::ffi::OsStringExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use super::{
        ApiKey, Config, ConfigError, CorrectionConfig, FinalServerConfig, InsertionConfig,
        KeyError, LiveServerConfig, LiveServerKind, NotificationConfig, load, path,
    };
    use crate::session::Replacement;
    use crate::test_support::TempDir;

    const MINIMAL: &str = r#"
        [final]
        endpoint = "http://127.0.0.1:8000/v1/audio/transcriptions"
        model = "whisper-large-v3"
    "#;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let pairs: Vec<(String, OsString)> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(candidate, _)| candidate == name)
                .map(|(_, value)| value.clone())
        }
    }

    fn key(text: &str) -> ApiKey {
        ApiKey::parse(text.as_bytes()).unwrap()
    }

    fn with_key_file(dir: &TempDir, key_file: &str, contents: &[u8]) -> PathBuf {
        fs::write(dir.path().join(key_file), contents).unwrap();
        write_config(dir, &format!("{MINIMAL}api_key_file = {key_file:?}\n"))
    }

    fn write_config(dir: &TempDir, text: &str) -> PathBuf {
        let path = dir.path().join("config.toml");
        fs::write(&path, text).unwrap();
        path
    }

    fn invalid_message(result: Result<Config, ConfigError>, path: &Path) -> String {
        match result {
            Err(ConfigError::Invalid {
                path: reported,
                message,
            }) => {
                assert_eq!(reported, path);
                message
            }
            other => panic!("expected an invalid configuration, got {other:?}"),
        }
    }

    #[test]
    fn the_file_lies_in_xdg_config_home() {
        let found = path(&env(&[
            ("XDG_CONFIG_HOME", "/xdg"),
            ("HOME", "/home/someone"),
        ]));

        assert_eq!(found.unwrap(), Path::new("/xdg/copper-dictate/config.toml"));
    }

    #[test]
    fn the_file_lies_in_dot_config_without_xdg_config_home() {
        let found = path(&env(&[("HOME", "/home/someone")]));

        assert_eq!(
            found.unwrap(),
            Path::new("/home/someone/.config/copper-dictate/config.toml")
        );
    }

    #[test]
    fn a_relative_xdg_config_home_is_ignored() {
        let found = path(&env(&[
            ("XDG_CONFIG_HOME", "relative"),
            ("HOME", "/home/someone"),
        ]));

        assert_eq!(
            found.unwrap(),
            Path::new("/home/someone/.config/copper-dictate/config.toml")
        );
    }

    #[test]
    fn without_any_config_directory_there_is_no_path() {
        assert!(matches!(path(&env(&[])), Err(ConfigError::NoConfigDir)));
    }

    #[test]
    fn a_minimal_file_gives_the_endpoint_the_model_a_fifteen_minute_limit_and_a_one_second_restore()
    {
        let dir = TempDir::new();
        let config_path = write_config(&dir, MINIMAL);

        let config = load(&config_path, &env(&[])).unwrap();

        assert_eq!(
            config,
            Config {
                final_server: Some(FinalServerConfig {
                    endpoint: "http://127.0.0.1:8000/v1/audio/transcriptions"
                        .parse()
                        .unwrap(),
                    model: "whisper-large-v3".to_owned(),
                    api_key: None,
                    answer_timeout: Duration::from_secs(30),
                }),
                live_server: None,
                correction: None,
                terms: Vec::new(),
                replacements: Vec::new(),
                max_recording: Duration::from_mins(15),
                insertion: InsertionConfig {
                    restore_timeout: Duration::from_secs(1),
                    piece_max_chars: 800,
                },
                notifications: NotificationConfig { enabled: true },
            }
        );
    }

    const LIVE: &str = r#"
        [live]
        kind = "transcription"
        endpoint = "http://127.0.0.1:8080/v1/audio/transcriptions"
        model = "parakeet-tdt-0.6b-v3.oss-align.q8_0"
    "#;

    fn live_config(live: &str, pairs: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let dir = TempDir::new();
        let config_path = write_config(&dir, &format!("{MINIMAL}{live}"));
        load(&config_path, &env(pairs))
    }

    fn live_invalid(live: &str) -> String {
        let dir = TempDir::new();
        let config_path = write_config(&dir, &format!("{MINIMAL}{live}"));
        invalid_message(load(&config_path, &env(&[])), &config_path)
    }

    #[test]
    fn a_live_section_gives_its_kind_endpoint_and_model_and_the_default_interval_and_lengths() {
        let config = live_config(LIVE, &[]).unwrap();

        assert_eq!(
            config.live_server,
            Some(LiveServerConfig {
                kind: LiveServerKind::Transcription,
                endpoint: "http://127.0.0.1:8080/v1/audio/transcriptions"
                    .parse()
                    .unwrap(),
                model: "parakeet-tdt-0.6b-v3.oss-align.q8_0".to_owned(),
                api_key: None,
                interval: Duration::from_secs(1),
                context: Duration::from_secs(10),
                longest_window: Duration::from_secs(15),
                settled_after: Duration::from_secs(1),
            })
        );
    }

    #[test]
    fn the_live_interval_is_configurable() {
        let config = live_config(
            &format!(
                "{LIVE}interval_ms = 500
"
            ),
            &[],
        )
        .unwrap();

        assert_eq!(
            config.live_server.unwrap().interval,
            Duration::from_millis(500)
        );
    }

    #[test]
    fn the_context_the_longest_window_and_the_settle_time_are_configurable() {
        let live = live_config(
            &format!("{LIVE}context_ms = 4000\nwindow_ms = 6000\nsettled_after_ms = 700\n"),
            &[],
        )
        .unwrap()
        .live_server
        .unwrap();

        assert_eq!(
            (live.context, live.longest_window, live.settled_after),
            (
                Duration::from_secs(4),
                Duration::from_secs(6),
                Duration::from_millis(700)
            )
        );
    }

    #[test]
    fn a_context_as_long_as_the_window_is_refused() {
        assert_eq!(
            live_invalid(&format!("{LIVE}context_ms = 15000\n")),
            "context_ms in [live] must be less than window_ms"
        );
        assert_eq!(
            live_invalid(&format!("{LIVE}context_ms = 0\nwindow_ms = 0\n")),
            "context_ms in [live] must be less than window_ms"
        );
    }

    #[test]
    fn a_zero_context_is_refused() {
        assert_eq!(
            live_invalid(&format!("{LIVE}context_ms = 0\n")),
            "context_ms in [live] must be at least 1"
        );
    }

    #[test]
    fn a_zero_live_interval_is_refused() {
        assert_eq!(
            live_invalid(&format!(
                "{LIVE}interval_ms = 0
"
            )),
            "interval_ms in [live] must be at least 1"
        );
    }

    #[test]
    fn the_live_preview_can_be_turned_off_and_its_key_is_then_not_read() {
        let config = live_config(
            &format!(
                "{LIVE}enabled = false
api_key_file = \"absent.key\"
"
            ),
            &[],
        )
        .unwrap();

        assert_eq!(config.live_server, None);
    }

    #[test]
    fn a_live_section_turned_on_explicitly_is_the_same_as_one_without_the_switch() {
        assert_eq!(
            live_config(
                &format!(
                    "{LIVE}enabled = true
"
                ),
                &[]
            )
            .unwrap(),
            live_config(LIVE, &[]).unwrap()
        );
    }

    #[test]
    fn an_unknown_kind_of_live_server_is_refused_naming_the_known_one() {
        let message = live_invalid(&LIVE.replace("\"transcription\"", "\"realtime\""));

        assert!(message.contains("unknown variant `realtime`"), "{message}");
        assert!(message.contains("`transcription`"), "{message}");
    }

    #[test]
    fn a_live_section_without_a_kind_endpoint_or_model_is_refused() {
        for field in ["kind", "endpoint", "model"] {
            let live = LIVE
                .lines()
                .filter(|line| !line.trim_start().starts_with(field))
                .collect::<Vec<_>>()
                .join("\n");

            let message = live_invalid(&live);

            assert!(
                message.contains(&format!("missing field `{field}`")),
                "{field}: {message}"
            );
        }
    }

    #[test]
    fn the_live_endpoint_must_be_an_http_or_https_url_with_a_host() {
        let live = LIVE.replace("http://127.0.0.1:8080", "ftp://127.0.0.1:8080");

        let message = live_invalid(&live);

        assert!(
            message.starts_with("endpoint in [live] must be an http or https URL"),
            "{message}"
        );
    }

    #[test]
    fn the_live_key_comes_from_its_own_environment_variable_and_not_the_final_ones() {
        let config = live_config(
            LIVE,
            &[
                ("COPPER_DICTATE_FINAL_API_KEY", "final-key"),
                ("COPPER_DICTATE_LIVE_API_KEY", "live-key"),
            ],
        )
        .unwrap();
        let only_final =
            live_config(LIVE, &[("COPPER_DICTATE_FINAL_API_KEY", "final-key")]).unwrap();

        assert_eq!(config.live_server.unwrap().api_key, Some(key("live-key")));
        assert_eq!(config.final_server.unwrap().api_key, Some(key("final-key")));
        assert_eq!(only_final.live_server.unwrap().api_key, None);
    }

    #[test]
    fn the_live_key_file_is_read_from_the_configuration_files_directory() {
        let dir = TempDir::new();
        fs::write(dir.path().join("live.key"), "sk-live\n").unwrap();
        let config_path = write_config(
            &dir,
            &format!("{MINIMAL}{LIVE}api_key_file = \"live.key\"\n"),
        );

        let config = load(
            &config_path,
            &env(&[("COPPER_DICTATE_LIVE_API_KEY", "env-key")]),
        )
        .unwrap();

        assert_eq!(config.live_server.unwrap().api_key, Some(key("sk-live")));
    }

    #[test]
    fn an_invalid_live_key_variable_stops_the_start_and_names_the_variable() {
        let error = live_config(LIVE, &[("COPPER_DICTATE_LIVE_API_KEY", "two words")]).unwrap_err();

        assert!(
            matches!(error, ConfigError::LiveKeyVariable(KeyError::Invalid)),
            "{error:?}"
        );
        assert!(
            error.to_string().starts_with(
                "the environment variable COPPER_DICTATE_LIVE_API_KEY holds no valid key"
            ),
            "{error}"
        );
    }

    #[test]
    fn the_live_section_cannot_hold_a_key() {
        let message = live_invalid(&format!("{LIVE}api_key = \"secret\"\n"));

        assert!(message.contains("unknown field `api_key`"), "{message}");
    }

    const CORRECTION: &str = r#"
        [correction]
        endpoint = "http://litellm.lan:4000/v1/chat/completions"
        model = "claude-haiku"
    "#;

    fn correction_config(text: &str, pairs: &[(&str, &str)]) -> Result<Config, ConfigError> {
        let dir = TempDir::new();
        let config_path = write_config(&dir, &format!("{MINIMAL}{text}"));
        load(&config_path, &env(pairs))
    }

    #[test]
    fn a_live_section_alone_makes_a_configuration_without_a_final_server() {
        let dir = TempDir::new();
        let config_path = write_config(&dir, LIVE);

        let config = load(&config_path, &env(&[])).unwrap();

        assert_eq!(config.final_server, None);
        assert!(config.live_server.is_some());
    }

    #[test]
    fn a_configuration_without_a_final_server_and_a_live_server_that_is_on_is_refused() {
        for text in [
            "[recording]\nmax_seconds = 60\n".to_owned(),
            format!("{LIVE}enabled = false\n"),
        ] {
            let dir = TempDir::new();
            let config_path = write_config(&dir, &text);

            let message = invalid_message(load(&config_path, &env(&[])), &config_path);

            assert_eq!(
                message,
                "the configuration needs a [final] section, a [live] section that is not turned off, or both",
                "{text}"
            );
        }
    }

    #[test]
    fn a_term_list_or_replacement_list_left_in_final_is_refused_naming_text() {
        for (field, value) in [
            ("terms", "[\"Claude Code\"]"),
            ("replacements", "[{ from = \"Cloud\", to = \"Claude\" }]"),
        ] {
            let dir = TempDir::new();
            let config_path = write_config(&dir, &format!("{MINIMAL}{field} = {value}\n"));

            let message = invalid_message(load(&config_path, &env(&[])), &config_path);

            assert_eq!(
                message,
                format!("{field} is no longer read from [final]: move it to [text]")
            );
        }
    }

    #[test]
    fn the_term_list_and_the_replacement_list_serve_a_live_server_alone() {
        let dir = TempDir::new();
        let config_path = write_config(
            &dir,
            &format!(
                "{LIVE}\n[text]\nterms = [\"Claude Code\"]\nreplacements = [{{ from = \"Cloud\", to = \"Claude\" }}]\n"
            ),
        );

        let config = load(&config_path, &env(&[])).unwrap();

        assert_eq!(config.terms, ["Claude Code"]);
        assert_eq!(
            config.replacements,
            [Replacement::new("Cloud", "Claude").unwrap()]
        );
    }

    #[test]
    fn a_correction_section_gives_its_endpoint_model_and_a_three_second_limit() {
        let config = correction_config(CORRECTION, &[]).unwrap();

        assert_eq!(
            config.correction,
            Some(CorrectionConfig {
                endpoint: "http://litellm.lan:4000/v1/chat/completions"
                    .parse()
                    .unwrap(),
                model: "claude-haiku".to_owned(),
                api_key: None,
                timeout: Duration::from_secs(3),
            })
        );
    }

    #[test]
    fn without_a_correction_section_there_is_no_correction() {
        assert_eq!(correction_config("", &[]).unwrap().correction, None);
    }

    #[test]
    fn the_correction_can_be_turned_off_and_its_key_is_then_not_read() {
        let config = correction_config(
            &format!("{CORRECTION}enabled = false\napi_key_file = \"absent.key\"\n"),
            &[],
        )
        .unwrap();

        assert_eq!(config.correction, None);
    }

    #[test]
    fn the_correction_time_limit_is_configurable_and_never_zero() {
        let config = correction_config(&format!("{CORRECTION}timeout_ms = 1500\n"), &[]).unwrap();
        assert_eq!(
            config.correction.unwrap().timeout,
            Duration::from_millis(1500)
        );

        let dir = TempDir::new();
        let config_path = write_config(&dir, &format!("{MINIMAL}{CORRECTION}timeout_ms = 0\n"));
        assert_eq!(
            invalid_message(load(&config_path, &env(&[])), &config_path),
            "timeout_ms in [correction] must be at least 1"
        );
    }

    #[test]
    fn the_correction_endpoint_must_be_an_http_or_https_url_with_a_host() {
        let dir = TempDir::new();
        let config_path = write_config(
            &dir,
            &format!("{MINIMAL}{}", CORRECTION.replace("http://", "ftp://")),
        );

        let message = invalid_message(load(&config_path, &env(&[])), &config_path);

        assert!(
            message.starts_with("endpoint in [correction] must be an http or https URL"),
            "{message}"
        );
    }

    #[test]
    fn the_correction_key_comes_from_its_own_variable_or_its_key_file() {
        let from_variable = correction_config(
            CORRECTION,
            &[
                ("COPPER_DICTATE_FINAL_API_KEY", "final-key"),
                ("COPPER_DICTATE_CORRECTION_API_KEY", "correction-key"),
            ],
        )
        .unwrap();
        let only_final =
            correction_config(CORRECTION, &[("COPPER_DICTATE_FINAL_API_KEY", "final-key")])
                .unwrap();
        let dir = TempDir::new();
        fs::write(dir.path().join("correction.key"), "sk-file\n").unwrap();
        let config_path = write_config(
            &dir,
            &format!("{MINIMAL}{CORRECTION}api_key_file = \"correction.key\"\n"),
        );
        let from_file = load(&config_path, &env(&[])).unwrap();

        assert_eq!(
            from_variable.correction.unwrap().api_key,
            Some(key("correction-key"))
        );
        assert_eq!(only_final.correction.unwrap().api_key, None);
        assert_eq!(from_file.correction.unwrap().api_key, Some(key("sk-file")));
    }

    #[test]
    fn an_invalid_correction_key_variable_stops_the_start_and_names_the_variable() {
        let error = correction_config(
            CORRECTION,
            &[("COPPER_DICTATE_CORRECTION_API_KEY", "two words")],
        )
        .unwrap_err();

        assert!(
            error.to_string().starts_with(
                "the environment variable COPPER_DICTATE_CORRECTION_API_KEY holds no valid key"
            ),
            "{error}"
        );
    }

    #[test]
    fn the_correction_section_cannot_hold_a_key() {
        let error =
            correction_config(&format!("{CORRECTION}api_key = \"secret\"\n"), &[]).unwrap_err();

        assert!(
            error.to_string().contains("unknown field `api_key`"),
            "{error}"
        );
    }

    #[test]
    fn the_notifications_can_be_turned_off() {
        let dir = TempDir::new();
        let config_path = write_config(
            &dir,
            &format!("{MINIMAL}\n[notifications]\nenabled = false\n"),
        );

        let config = load(&config_path, &env(&[])).unwrap();

        assert_eq!(config.notifications, NotificationConfig { enabled: false });
    }

    #[test]
    fn the_answer_timeout_is_configurable() {
        let dir = TempDir::new();
        let config_path = write_config(&dir, &format!("{MINIMAL}answer_timeout_seconds = 90\n"));

        let config = load(&config_path, &env(&[])).unwrap();

        assert_eq!(
            config.final_server.unwrap().answer_timeout,
            Duration::from_secs(90)
        );
    }

    #[test]
    fn a_zero_answer_timeout_is_refused() {
        let dir = TempDir::new();
        let config_path = write_config(&dir, &format!("{MINIMAL}answer_timeout_seconds = 0\n"));

        let message = invalid_message(load(&config_path, &env(&[])), &config_path);

        assert_eq!(
            message,
            "answer_timeout_seconds in [final] must be at least 1"
        );
    }

    #[test]
    fn the_restore_timeout_is_configurable() {
        let dir = TempDir::new();
        let config_path = write_config(
            &dir,
            &format!("{MINIMAL}\n[insertion]\nrestore_timeout_ms = 2500\n"),
        );

        let config = load(&config_path, &env(&[])).unwrap();

        assert_eq!(
            config.insertion.restore_timeout,
            Duration::from_millis(2500)
        );
    }

    #[test]
    fn the_piece_limit_is_read_from_the_insertion_section_zero_included() {
        let dir = TempDir::new();
        let limited = write_config(
            &dir,
            &format!("{MINIMAL}\n[insertion]\npiece_max_chars = 300\n"),
        );
        let limit = load(&limited, &env(&[])).unwrap().insertion.piece_max_chars;
        let off = write_config(
            &dir,
            &format!("{MINIMAL}\n[insertion]\npiece_max_chars = 0\n"),
        );
        let without = load(&off, &env(&[])).unwrap().insertion.piece_max_chars;

        assert_eq!((limit, without), (300, 0));
    }

    #[test]
    fn a_zero_restore_timeout_is_refused() {
        let dir = TempDir::new();
        let config_path = write_config(
            &dir,
            &format!("{MINIMAL}\n[insertion]\nrestore_timeout_ms = 0\n"),
        );

        let message = invalid_message(load(&config_path, &env(&[])), &config_path);

        assert!(message.contains("restore_timeout_ms"), "{message}");
    }

    #[test]
    fn the_recording_limit_is_configurable() {
        let dir = TempDir::new();
        let config_path =
            write_config(&dir, &format!("{MINIMAL}\n[recording]\nmax_seconds = 60\n"));

        let config = load(&config_path, &env(&[])).unwrap();

        assert_eq!(config.max_recording, Duration::from_secs(60));
    }

    #[test]
    fn a_zero_recording_limit_is_refused() {
        let dir = TempDir::new();
        let config_path = write_config(&dir, &format!("{MINIMAL}\n[recording]\nmax_seconds = 0\n"));

        let message = invalid_message(load(&config_path, &env(&[])), &config_path);

        assert!(message.contains("max_seconds"), "{message}");
    }

    #[test]
    fn the_key_comes_from_the_environment_without_a_key_file() {
        let dir = TempDir::new();
        let config_path = write_config(&dir, MINIMAL);

        let config = load(
            &config_path,
            &env(&[("COPPER_DICTATE_FINAL_API_KEY", "env-key")]),
        )
        .unwrap();

        assert_eq!(config.final_server.unwrap().api_key, Some(key("env-key")));
    }

    #[test]
    fn the_key_file_wins_over_the_environment() {
        let dir = TempDir::new();
        let key_path = dir.path().join("final.key");
        fs::write(&key_path, "file-key\n").unwrap();
        let config_path = write_config(
            &dir,
            &format!("{MINIMAL}api_key_file = {:?}\n", key_path.to_str().unwrap()),
        );

        let config = load(
            &config_path,
            &env(&[("COPPER_DICTATE_FINAL_API_KEY", "env-key")]),
        )
        .unwrap();

        assert_eq!(config.final_server.unwrap().api_key, Some(key("file-key")));
    }

    #[test]
    fn a_missing_key_file_names_its_path() {
        let dir = TempDir::new();
        let key_path = dir.path().join("absent.key");
        let config_path = write_config(
            &dir,
            &format!("{MINIMAL}api_key_file = {:?}\n", key_path.to_str().unwrap()),
        );

        let error = load(&config_path, &env(&[])).unwrap_err();

        assert!(matches!(&error, ConfigError::KeyFile { path, .. } if *path == key_path));
        assert!(
            error.to_string().contains(key_path.to_str().unwrap()),
            "{error}"
        );
    }

    #[test]
    fn an_empty_key_variable_means_no_key() {
        let dir = TempDir::new();
        let config_path = write_config(&dir, MINIMAL);

        let config = load(&config_path, &env(&[("COPPER_DICTATE_FINAL_API_KEY", "")])).unwrap();

        assert_eq!(config.final_server.unwrap().api_key, None);
    }

    #[test]
    fn a_key_variable_of_only_whitespace_is_refused_as_empty() {
        let dir = TempDir::new();
        let config_path = write_config(&dir, MINIMAL);

        let error = load(
            &config_path,
            &env(&[("COPPER_DICTATE_FINAL_API_KEY", " \n")]),
        )
        .unwrap_err();

        assert!(
            matches!(error, ConfigError::KeyVariable(KeyError::Empty)),
            "{error:?}"
        );
    }

    #[test]
    fn a_key_variable_that_is_not_utf8_stops_the_start_and_names_the_variable() {
        let dir = TempDir::new();
        let config_path = write_config(&dir, MINIMAL);
        let env = |name: &str| {
            (name == "COPPER_DICTATE_FINAL_API_KEY")
                .then(|| OsString::from_vec(vec![b's', b'k', 0xff]))
        };

        let error = load(&config_path, &env).unwrap_err();

        assert!(
            matches!(error, ConfigError::KeyVariable(KeyError::Invalid)),
            "{error:?}"
        );
        assert!(
            error.to_string().starts_with(
                "the environment variable COPPER_DICTATE_FINAL_API_KEY holds no valid key"
            ),
            "{error}"
        );
    }

    #[test]
    fn an_empty_key_file_stops_the_start_and_names_the_file() {
        let dir = TempDir::new();
        let config_path = with_key_file(&dir, "final.key", b" \n");

        let error = load(&config_path, &env(&[])).unwrap_err();

        let key_path = dir.path().join("final.key");
        assert!(
            matches!(&error, ConfigError::KeyFile { path, problem: KeyError::Empty, .. } if *path == key_path),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            format!(
                "the API key file {} (api_key_file in {}) is empty",
                key_path.display(),
                config_path.display()
            )
        );
    }

    #[test]
    fn a_key_file_with_more_than_one_line_is_refused() {
        let dir = TempDir::new();
        let config_path = with_key_file(&dir, "final.key", b"sk-one\nsk-two\n");

        let error = load(&config_path, &env(&[])).unwrap_err();

        assert!(
            matches!(
                error,
                ConfigError::KeyFile {
                    problem: KeyError::Invalid,
                    ..
                }
            ),
            "{error:?}"
        );
    }

    #[test]
    fn a_relative_key_file_is_read_from_the_configuration_files_directory() {
        let dir = TempDir::new();
        let config_path = with_key_file(&dir, "final.key", b"sk-beside\n");

        let config = load(&config_path, &env(&[])).unwrap();

        assert_eq!(config.final_server.unwrap().api_key, Some(key("sk-beside")));
    }

    #[test]
    fn the_key_stays_out_of_debug_output() {
        let dir = TempDir::new();
        let config_path = write_config(&dir, MINIMAL);

        let config = load(
            &config_path,
            &env(&[("COPPER_DICTATE_FINAL_API_KEY", "sk-secret")]),
        )
        .unwrap();

        let debug = format!("{config:?}");
        assert!(!debug.contains("sk-secret"), "{debug}");
    }

    #[test]
    fn the_endpoint_must_be_an_http_or_https_url_with_a_host() {
        let dir = TempDir::new();
        for endpoint in [
            "whisper.lan:8000/v1/audio/transcriptions",
            "ftp://whisper.lan/v1/audio/transcriptions",
            "http:///v1/audio/transcriptions",
            "http://:8000/v1/audio/transcriptions",
            "not a url",
        ] {
            let config_path = write_config(
                &dir,
                &format!("[final]\nendpoint = {endpoint:?}\nmodel = \"m\"\n"),
            );

            let message = invalid_message(load(&config_path, &env(&[])), &config_path);

            assert!(
                message.starts_with("endpoint in [final] must be an http or https URL"),
                "{endpoint}: {message}"
            );
        }
    }

    #[test]
    fn an_https_endpoint_is_accepted() {
        let dir = TempDir::new();
        let config_path = write_config(
            &dir,
            "[final]\nendpoint = \"https://whisper.lan/v1/audio/transcriptions\"\nmodel = \"m\"\n",
        );

        let config = load(&config_path, &env(&[])).unwrap();

        assert_eq!(
            config.final_server.unwrap().endpoint,
            "https://whisper.lan/v1/audio/transcriptions"
        );
    }

    #[test]
    fn the_main_configuration_cannot_hold_a_key() {
        let dir = TempDir::new();
        let config_path = write_config(&dir, &format!("{MINIMAL}api_key = \"secret\"\n"));

        let message = invalid_message(load(&config_path, &env(&[])), &config_path);

        assert!(message.contains("unknown field `api_key`"), "{message}");
    }

    #[test]
    fn a_missing_file_names_its_path() {
        let dir = TempDir::new();
        let config_path = dir.path().join("config.toml");

        let error = load(&config_path, &env(&[])).unwrap_err();

        assert!(matches!(&error, ConfigError::Missing(path) if *path == config_path));
        assert!(
            error.to_string().contains(config_path.to_str().unwrap()),
            "{error}"
        );
    }

    #[test]
    fn a_missing_required_field_is_named_with_the_path() {
        let dir = TempDir::new();
        let config_path = write_config(
            &dir,
            "[final]\nendpoint = \"http://127.0.0.1:8000/v1/audio/transcriptions\"\n",
        );

        let error = load(&config_path, &env(&[])).unwrap_err();

        assert!(
            error.to_string().contains(config_path.to_str().unwrap()),
            "{error}"
        );
        assert!(
            error.to_string().contains("missing field `model`"),
            "{error}"
        );
    }

    fn terms_for(terms: &str) -> Vec<String> {
        let dir = TempDir::new();
        let config_path = write_config(&dir, &format!("{MINIMAL}[text]\nterms = {terms}\n"));

        load(&config_path, &env(&[])).unwrap().terms
    }

    #[test]
    fn the_term_list_is_kept_in_its_order_without_surrounding_whitespace() {
        assert_eq!(
            terms_for(r#"[" Claude Code ", "Whisper\n", "Grüße"]"#),
            ["Claude Code", "Whisper", "Grüße"]
        );
    }

    #[test]
    fn without_terms_the_term_list_is_empty() {
        let dir = TempDir::new();
        let config_path = write_config(&dir, MINIMAL);

        let config = load(&config_path, &env(&[])).unwrap();

        assert_eq!(config.terms, Vec::<String>::new());
        assert_eq!(terms_for("[]"), Vec::<String>::new(), "an empty term list");
    }

    #[test]
    fn an_empty_term_is_refused() {
        for terms in [r#"["Whisper", ""]"#, r#"["  "]"#] {
            let dir = TempDir::new();
            let config_path = write_config(&dir, &format!("{MINIMAL}[text]\nterms = {terms}\n"));

            let message = invalid_message(load(&config_path, &env(&[])), &config_path);

            assert!(message.contains("empty term"), "{terms}: {message}");
        }
    }

    #[test]
    fn a_term_list_longer_than_the_vocabulary_prompt_takes_is_kept_whole() {
        let terms: Vec<String> = (0..60).map(|n| format!("Term {n}")).collect();

        assert_eq!(terms_for(&format!("{terms:?}")), terms);
    }

    #[test]
    fn the_replacements_are_read_in_their_order_with_to_as_written() {
        let dir = TempDir::new();
        let config_path = write_config(
            &dir,
            &format!(
                "{MINIMAL}[text]\nreplacements = [{{ from = \"Cloud Code\", to = \"Claude Code\" }}, {{ from = \"Doker\", to = \" docker \" }}]\n"
            ),
        );

        let config = load(&config_path, &env(&[])).unwrap();

        assert_eq!(
            config.replacements,
            [
                Replacement::new("Cloud Code", "Claude Code").unwrap(),
                Replacement::new("Doker", " docker ").unwrap(),
            ]
        );
    }

    #[test]
    fn an_empty_from_stops_the_start_naming_its_entry() {
        for from in ["", " \t"] {
            let dir = TempDir::new();
            let config_path = write_config(
                &dir,
                &format!(
                    "{MINIMAL}[text]\nreplacements = [{{ from = \"Cloud\", to = \"Claude\" }}, {{ from = {from:?}, to = \"x\" }}]\n"
                ),
            );

            let message = invalid_message(load(&config_path, &env(&[])), &config_path);

            assert_eq!(
                message, "from in entry 2 of replacements in [text] must not be empty",
                "{from:?}"
            );
        }
    }
}
