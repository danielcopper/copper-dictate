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
const DEFAULT_LIVE_INTERVAL_MS: u64 = 300;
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
    /// The least time between the starts of two windows; a slower answer delays the next.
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
    /// A transcriptions endpoint the client sends windows of the recording to.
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

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fmt::Debug;
    use std::fs;
    use std::os::unix::ffi::OsStringExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use serde::Deserialize;
    use serde::de::DeserializeOwned;

    use super::{
        ApiKey, ConfigError, CorrectionConfig, CorrectionSection, FinalSection, FinalServerConfig,
        KeyError, LiveSection, LiveServerConfig, LiveServerKind, ReplacementEntry, correction,
        final_server, live_server, read, replacements, terms,
    };
    use crate::test_support::TempDir;
    use crate::text::Replacement;

    const CONFIG: &str = "/home/someone/.config/copper-dictate/config.toml";

    const FINAL: &str = r#"
        endpoint = "http://127.0.0.1:8000/v1/audio/transcriptions"
        model = "whisper-large-v3"
    "#;

    const LIVE: &str = r#"
        kind = "transcription"
        endpoint = "http://127.0.0.1:8080/v1/audio/transcriptions"
        model = "parakeet-tdt-0.6b-v3.oss-align.q8_0"
    "#;

    const CORRECTION: &str = r#"
        endpoint = "http://litellm.lan:4000/v1/chat/completions"
        model = "claude-haiku"
    "#;

    #[derive(Deserialize)]
    struct Text {
        #[serde(default)]
        terms: Vec<String>,
        #[serde(default)]
        replacements: Vec<ReplacementEntry>,
    }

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

    fn section<T: DeserializeOwned>(text: &str) -> T {
        toml::from_str(text).unwrap()
    }

    fn refused<T: DeserializeOwned>(text: &str) -> String {
        match toml::from_str::<T>(text) {
            Ok(_) => panic!("expected {text:?} to be refused"),
            Err(error) => error.to_string(),
        }
    }

    fn final_config(
        text: &str,
        path: &Path,
        pairs: &[(&str, &str)],
    ) -> Result<FinalServerConfig, ConfigError> {
        final_server(section(text), path, &env(pairs))
    }

    fn live_config(
        text: &str,
        path: &Path,
        pairs: &[(&str, &str)],
    ) -> Result<Option<LiveServerConfig>, ConfigError> {
        live_server(section(text), path, &env(pairs))
    }

    fn correction_config(
        text: &str,
        path: &Path,
        pairs: &[(&str, &str)],
    ) -> Result<Option<CorrectionConfig>, ConfigError> {
        correction(section(text), path, &env(pairs))
    }

    fn with_key_file(dir: &TempDir, key_file: &str, contents: &[u8]) -> PathBuf {
        fs::write(dir.path().join(key_file), contents).unwrap();
        dir.path().join("config.toml")
    }

    fn invalid_message<T: Debug>(result: Result<T, ConfigError>, path: &Path) -> String {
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

    fn live_invalid(live: &str) -> String {
        let config_path = Path::new(CONFIG);
        invalid_message(live_config(live, config_path, &[]), config_path)
    }

    fn read_terms(list: &str) -> Result<Vec<String>, String> {
        terms(&section::<Text>(&format!("terms = {list}\n")).terms)
    }

    fn terms_for(list: &str) -> Vec<String> {
        read_terms(list).unwrap()
    }

    fn read_replacements(list: &str) -> Result<Vec<Replacement>, String> {
        replacements(&section::<Text>(&format!("replacements = {list}\n")).replacements)
    }

    #[test]
    fn a_live_section_gives_its_kind_endpoint_and_model_and_the_default_interval_and_lengths() {
        let live = live_config(LIVE, Path::new(CONFIG), &[]).unwrap();

        assert_eq!(
            live,
            Some(LiveServerConfig {
                kind: LiveServerKind::Transcription,
                endpoint: "http://127.0.0.1:8080/v1/audio/transcriptions"
                    .parse()
                    .unwrap(),
                model: "parakeet-tdt-0.6b-v3.oss-align.q8_0".to_owned(),
                api_key: None,
                interval: Duration::from_millis(300),
                context: Duration::from_secs(10),
                longest_window: Duration::from_secs(15),
                settled_after: Duration::from_secs(1),
            })
        );
    }

    #[test]
    fn the_live_interval_is_configurable() {
        let live = live_config(
            &format!("{LIVE}interval_ms = 500\n"),
            Path::new(CONFIG),
            &[],
        )
        .unwrap()
        .unwrap();

        assert_eq!(live.interval, Duration::from_millis(500));
    }

    #[test]
    fn the_context_the_longest_window_and_the_settle_time_are_configurable() {
        let live = live_config(
            &format!("{LIVE}context_ms = 4000\nwindow_ms = 6000\nsettled_after_ms = 700\n"),
            Path::new(CONFIG),
            &[],
        )
        .unwrap()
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
            live_invalid(&format!("{LIVE}interval_ms = 0\n")),
            "interval_ms in [live] must be at least 1"
        );
    }

    #[test]
    fn the_live_preview_can_be_turned_off_and_its_key_is_then_not_read() {
        let live = live_config(
            &format!("{LIVE}enabled = false\napi_key_file = \"absent.key\"\n"),
            Path::new(CONFIG),
            &[],
        )
        .unwrap();

        assert_eq!(live, None);
    }

    #[test]
    fn a_live_section_turned_on_explicitly_is_the_same_as_one_without_the_switch() {
        assert_eq!(
            live_config(&format!("{LIVE}enabled = true\n"), Path::new(CONFIG), &[]).unwrap(),
            live_config(LIVE, Path::new(CONFIG), &[]).unwrap()
        );
    }

    #[test]
    fn an_unknown_kind_of_live_server_is_refused_naming_the_known_one() {
        let message = refused::<LiveSection>(&LIVE.replace("\"transcription\"", "\"realtime\""));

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

            let message = refused::<LiveSection>(&live);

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
        let both = [
            ("COPPER_DICTATE_FINAL_API_KEY", "final-key"),
            ("COPPER_DICTATE_LIVE_API_KEY", "live-key"),
        ];
        let live = live_config(LIVE, Path::new(CONFIG), &both).unwrap();
        let final_server = final_config(FINAL, Path::new(CONFIG), &both).unwrap();
        let only_final = live_config(
            LIVE,
            Path::new(CONFIG),
            &[("COPPER_DICTATE_FINAL_API_KEY", "final-key")],
        )
        .unwrap();

        assert_eq!(live.unwrap().api_key, Some(key("live-key")));
        assert_eq!(final_server.api_key, Some(key("final-key")));
        assert_eq!(only_final.unwrap().api_key, None);
    }

    #[test]
    fn the_live_key_file_is_read_from_the_configuration_files_directory() {
        let dir = TempDir::new();
        let config_path = with_key_file(&dir, "live.key", b"sk-live\n");

        let live = live_config(
            &format!("{LIVE}api_key_file = \"live.key\"\n"),
            &config_path,
            &[("COPPER_DICTATE_LIVE_API_KEY", "env-key")],
        )
        .unwrap();

        assert_eq!(live.unwrap().api_key, Some(key("sk-live")));
    }

    #[test]
    fn an_invalid_live_key_variable_stops_the_start_and_names_the_variable() {
        let error = live_config(
            LIVE,
            Path::new(CONFIG),
            &[("COPPER_DICTATE_LIVE_API_KEY", "two words")],
        )
        .unwrap_err();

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
        let message = refused::<LiveSection>(&format!("{LIVE}api_key = \"secret\"\n"));

        assert!(message.contains("unknown field `api_key`"), "{message}");
    }

    #[test]
    fn a_correction_section_gives_its_endpoint_model_and_a_three_second_limit() {
        let correction = correction_config(CORRECTION, Path::new(CONFIG), &[]).unwrap();

        assert_eq!(
            correction,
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
    fn the_correction_can_be_turned_off_and_its_key_is_then_not_read() {
        let correction = correction_config(
            &format!("{CORRECTION}enabled = false\napi_key_file = \"absent.key\"\n"),
            Path::new(CONFIG),
            &[],
        )
        .unwrap();

        assert_eq!(correction, None);
    }

    #[test]
    fn the_correction_time_limit_is_configurable_and_never_zero() {
        let config_path = Path::new(CONFIG);
        let correction = correction_config(
            &format!("{CORRECTION}timeout_ms = 1500\n"),
            config_path,
            &[],
        )
        .unwrap();
        assert_eq!(correction.unwrap().timeout, Duration::from_millis(1500));

        assert_eq!(
            invalid_message(
                correction_config(&format!("{CORRECTION}timeout_ms = 0\n"), config_path, &[]),
                config_path
            ),
            "timeout_ms in [correction] must be at least 1"
        );
    }

    #[test]
    fn the_correction_endpoint_must_be_an_http_or_https_url_with_a_host() {
        let config_path = Path::new(CONFIG);

        let message = invalid_message(
            correction_config(&CORRECTION.replace("http://", "ftp://"), config_path, &[]),
            config_path,
        );

        assert!(
            message.starts_with("endpoint in [correction] must be an http or https URL"),
            "{message}"
        );
    }

    #[test]
    fn the_correction_key_comes_from_its_own_variable_or_its_key_file() {
        let from_variable = correction_config(
            CORRECTION,
            Path::new(CONFIG),
            &[
                ("COPPER_DICTATE_FINAL_API_KEY", "final-key"),
                ("COPPER_DICTATE_CORRECTION_API_KEY", "correction-key"),
            ],
        )
        .unwrap();
        let only_final = correction_config(
            CORRECTION,
            Path::new(CONFIG),
            &[("COPPER_DICTATE_FINAL_API_KEY", "final-key")],
        )
        .unwrap();
        let dir = TempDir::new();
        let config_path = with_key_file(&dir, "correction.key", b"sk-file\n");
        let from_file = correction_config(
            &format!("{CORRECTION}api_key_file = \"correction.key\"\n"),
            &config_path,
            &[],
        )
        .unwrap();

        assert_eq!(from_variable.unwrap().api_key, Some(key("correction-key")));
        assert_eq!(only_final.unwrap().api_key, None);
        assert_eq!(from_file.unwrap().api_key, Some(key("sk-file")));
    }

    #[test]
    fn an_invalid_correction_key_variable_stops_the_start_and_names_the_variable() {
        let error = correction_config(
            CORRECTION,
            Path::new(CONFIG),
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
        let error = refused::<CorrectionSection>(&format!("{CORRECTION}api_key = \"secret\"\n"));

        assert!(error.contains("unknown field `api_key`"), "{error}");
    }

    #[test]
    fn the_answer_timeout_is_configurable() {
        let final_server = final_config(
            &format!("{FINAL}answer_timeout_seconds = 90\n"),
            Path::new(CONFIG),
            &[],
        )
        .unwrap();

        assert_eq!(final_server.answer_timeout, Duration::from_secs(90));
    }

    #[test]
    fn a_zero_answer_timeout_is_refused() {
        let config_path = Path::new(CONFIG);

        let message = invalid_message(
            final_config(
                &format!("{FINAL}answer_timeout_seconds = 0\n"),
                config_path,
                &[],
            ),
            config_path,
        );

        assert_eq!(
            message,
            "answer_timeout_seconds in [final] must be at least 1"
        );
    }

    #[test]
    fn the_key_comes_from_the_environment_without_a_key_file() {
        let final_server = final_config(
            FINAL,
            Path::new(CONFIG),
            &[("COPPER_DICTATE_FINAL_API_KEY", "env-key")],
        )
        .unwrap();

        assert_eq!(final_server.api_key, Some(key("env-key")));
    }

    #[test]
    fn the_key_file_wins_over_the_environment() {
        let dir = TempDir::new();
        let key_path = dir.path().join("final.key");
        fs::write(&key_path, "file-key\n").unwrap();

        let final_server = final_config(
            &format!("{FINAL}api_key_file = {:?}\n", key_path.to_str().unwrap()),
            Path::new(CONFIG),
            &[("COPPER_DICTATE_FINAL_API_KEY", "env-key")],
        )
        .unwrap();

        assert_eq!(final_server.api_key, Some(key("file-key")));
    }

    #[test]
    fn a_missing_key_file_names_its_path() {
        let dir = TempDir::new();
        let key_path = dir.path().join("absent.key");

        let error = final_config(
            &format!("{FINAL}api_key_file = {:?}\n", key_path.to_str().unwrap()),
            Path::new(CONFIG),
            &[],
        )
        .unwrap_err();

        assert!(matches!(&error, ConfigError::KeyFile { path, .. } if *path == key_path));
        assert!(
            error.to_string().contains(key_path.to_str().unwrap()),
            "{error}"
        );
    }

    #[test]
    fn an_empty_key_variable_means_no_key() {
        let final_server = final_config(
            FINAL,
            Path::new(CONFIG),
            &[("COPPER_DICTATE_FINAL_API_KEY", "")],
        )
        .unwrap();

        assert_eq!(final_server.api_key, None);
    }

    #[test]
    fn a_key_variable_of_only_whitespace_is_refused_as_empty() {
        let error = final_config(
            FINAL,
            Path::new(CONFIG),
            &[("COPPER_DICTATE_FINAL_API_KEY", " \n")],
        )
        .unwrap_err();

        assert!(
            matches!(error, ConfigError::KeyVariable(KeyError::Empty)),
            "{error:?}"
        );
    }

    #[test]
    fn a_key_variable_that_is_not_utf8_stops_the_start_and_names_the_variable() {
        let env = |name: &str| {
            (name == "COPPER_DICTATE_FINAL_API_KEY")
                .then(|| OsString::from_vec(vec![b's', b'k', 0xff]))
        };

        let error = final_server(section(FINAL), Path::new(CONFIG), &env).unwrap_err();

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

        let error = final_config(
            &format!("{FINAL}api_key_file = \"final.key\"\n"),
            &config_path,
            &[],
        )
        .unwrap_err();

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

        let error = final_config(
            &format!("{FINAL}api_key_file = \"final.key\"\n"),
            &config_path,
            &[],
        )
        .unwrap_err();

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

        let final_server = final_config(
            &format!("{FINAL}api_key_file = \"final.key\"\n"),
            &config_path,
            &[],
        )
        .unwrap();

        assert_eq!(final_server.api_key, Some(key("sk-beside")));
    }

    #[test]
    fn the_key_stays_out_of_debug_output() {
        let final_server = final_config(
            FINAL,
            Path::new(CONFIG),
            &[("COPPER_DICTATE_FINAL_API_KEY", "sk-secret")],
        )
        .unwrap();

        let debug = format!("{final_server:?}");
        assert!(!debug.contains("sk-secret"), "{debug}");
    }

    #[test]
    fn the_endpoint_must_be_an_http_or_https_url_with_a_host() {
        let config_path = Path::new(CONFIG);
        for endpoint in [
            "whisper.lan:8000/v1/audio/transcriptions",
            "ftp://whisper.lan/v1/audio/transcriptions",
            "http:///v1/audio/transcriptions",
            "http://:8000/v1/audio/transcriptions",
            "not a url",
        ] {
            let message = invalid_message(
                final_config(
                    &format!("endpoint = {endpoint:?}\nmodel = \"m\"\n"),
                    config_path,
                    &[],
                ),
                config_path,
            );

            assert!(
                message.starts_with("endpoint in [final] must be an http or https URL"),
                "{endpoint}: {message}"
            );
        }
    }

    #[test]
    fn an_https_endpoint_is_accepted() {
        let final_server = final_config(
            "endpoint = \"https://whisper.lan/v1/audio/transcriptions\"\nmodel = \"m\"\n",
            Path::new(CONFIG),
            &[],
        )
        .unwrap();

        assert_eq!(
            final_server.endpoint,
            "https://whisper.lan/v1/audio/transcriptions"
        );
    }

    #[test]
    fn the_main_configuration_cannot_hold_a_key() {
        let message = refused::<FinalSection>(&format!("{FINAL}api_key = \"secret\"\n"));

        assert!(message.contains("unknown field `api_key`"), "{message}");
    }

    #[test]
    fn a_missing_file_names_its_path() {
        let dir = TempDir::new();
        let config_path = dir.path().join("config.toml");

        let error = read(&config_path).unwrap_err();

        assert!(matches!(&error, ConfigError::Missing(path) if *path == config_path));
        assert!(
            error.to_string().contains(config_path.to_str().unwrap()),
            "{error}"
        );
    }

    #[test]
    fn the_term_list_is_kept_in_its_order_without_surrounding_whitespace() {
        assert_eq!(
            terms_for(r#"[" Claude Code ", "Whisper\n", "Grüße"]"#),
            ["Claude Code", "Whisper", "Grüße"]
        );
    }

    #[test]
    fn an_empty_term_is_refused() {
        for list in [r#"["Whisper", ""]"#, r#"["  "]"#] {
            let message = read_terms(list).unwrap_err();

            assert!(message.contains("empty term"), "{list}: {message}");
        }
    }

    #[test]
    fn a_term_list_longer_than_the_vocabulary_prompt_takes_is_kept_whole() {
        let terms: Vec<String> = (0..60).map(|n| format!("Term {n}")).collect();

        assert_eq!(terms_for(&format!("{terms:?}")), terms);
    }

    #[test]
    fn the_replacements_are_read_in_their_order_with_to_as_written() {
        let replacements = read_replacements(
            "[{ from = \"Cloud Code\", to = \"Claude Code\" }, { from = \"Doker\", to = \" docker \" }]",
        )
        .unwrap();

        assert_eq!(
            replacements,
            [
                Replacement::new("Cloud Code", "Claude Code").unwrap(),
                Replacement::new("Doker", " docker ").unwrap(),
            ]
        );
    }

    #[test]
    fn an_empty_from_stops_the_start_naming_its_entry() {
        for from in ["", " \t"] {
            let message = read_replacements(&format!(
                "[{{ from = \"Cloud\", to = \"Claude\" }}, {{ from = {from:?}, to = \"x\" }}]"
            ))
            .unwrap_err();

            assert_eq!(
                message, "from in entry 2 of replacements in [text] must not be empty",
                "{from:?}"
            );
        }
    }
}
