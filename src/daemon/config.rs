use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::config::{
    self, ConfigError, CorrectionConfig, CorrectionSection, FinalSection, FinalServerConfig,
    LiveSection, LiveServerConfig, RecordingSection, ReplacementEntry,
};
use crate::text::Replacement;
use crate::xdg::Env;

const DEFAULT_RESTORE_TIMEOUT_MS: u64 = 1000;
/// Claude Code shows a paste of more UTF-16 code units than this only as "[Pasted text #N]".
const DEFAULT_PIECE_MAX_CHARS: usize = 800;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NotificationConfig {
    pub(crate) enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InsertionConfig {
    /// How long a pasted text or piece waits for the target to read it before the previous
    /// contents come back or the next piece follows.
    pub(crate) restore_timeout: Duration,
    /// The most UTF-16 code units one piece of a final text holds; 0 pastes every text whole.
    pub(crate) piece_max_chars: usize,
}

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

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct NotificationsSection {
    enabled: bool,
}

impl Default for NotificationsSection {
    fn default() -> Self {
        Self { enabled: true }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TextSection {
    terms: Vec<String>,
    replacements: Vec<ReplacementEntry>,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct InsertionSection {
    restore_timeout_ms: u64,
    piece_max_chars: usize,
}

impl Default for InsertionSection {
    fn default() -> Self {
        Self {
            restore_timeout_ms: DEFAULT_RESTORE_TIMEOUT_MS,
            piece_max_chars: DEFAULT_PIECE_MAX_CHARS,
        }
    }
}

pub(crate) fn path(env: Env<'_>) -> Result<PathBuf, ConfigError> {
    config::file_path(env, "config.toml")
}

pub(crate) fn load(path: &Path, env: Env<'_>) -> Result<Config, ConfigError> {
    let text = config::read(path)?;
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
    let max_recording = config::recording_limit(&file.recording).map_err(invalid)?;
    if file.insertion.restore_timeout_ms == 0 {
        return Err(invalid(
            "restore_timeout_ms in [insertion] must be at least 1".to_owned(),
        ));
    }

    let final_server = match file.final_server {
        Some(section) => Some(config::final_server(section, path, env)?),
        None => None,
    };
    let live_server = match file.live_server {
        Some(live) => config::live_server(live, path, env)?,
        None => None,
    };
    if final_server.is_none() && live_server.is_none() {
        return Err(invalid(
            "the configuration needs a [final] section, a [live] section that is not turned off, or both".to_owned(),
        ));
    }
    let correction = match file.correction {
        Some(section) => config::correction(section, path, env)?,
        None => None,
    };

    let terms = config::terms(&file.text.terms).map_err(invalid)?;
    let replacements = config::replacements(&file.text.replacements).map_err(invalid)?;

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

fn moved_to_text(text: &str) -> Option<&'static str> {
    let file: toml::Table = text.parse().ok()?;
    let final_section = file.get("final")?.as_table()?;
    ["terms", "replacements"]
        .into_iter()
        .find(|field| final_section.contains_key(*field))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use super::{Config, InsertionConfig, NotificationConfig, load, path};
    use crate::config::{ApiKey, ConfigError, FinalServerConfig};
    use crate::test_support::TempDir;
    use crate::text::Replacement;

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
                "{LIVE}\n[text]\nterms = [\" Claude Code \"]\nreplacements = [{{ from = \"Cloud\", to = \"Claude\" }}]\n"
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
    fn without_a_correction_section_there_is_no_correction() {
        assert_eq!(correction_config("", &[]).unwrap().correction, None);
    }

    #[test]
    fn each_server_section_reaches_the_configuration_with_its_key_from_the_environment() {
        let config = correction_config(
            &format!("{LIVE}{CORRECTION}"),
            &[
                ("COPPER_DICTATE_FINAL_API_KEY", "final-key"),
                ("COPPER_DICTATE_LIVE_API_KEY", "live-key"),
                ("COPPER_DICTATE_CORRECTION_API_KEY", "correction-key"),
            ],
        )
        .unwrap();

        assert_eq!(
            (
                config.final_server.and_then(|server| server.api_key),
                config.live_server.and_then(|server| server.api_key),
                config.correction.and_then(|correction| correction.api_key),
            ),
            (
                Some(key("final-key")),
                Some(key("live-key")),
                Some(key("correction-key"))
            )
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
    fn without_terms_the_term_list_is_empty() {
        let dir = TempDir::new();
        let config_path = write_config(&dir, MINIMAL);

        let config = load(&config_path, &env(&[])).unwrap();

        assert_eq!(config.terms, Vec::<String>::new());
        assert_eq!(terms_for("[]"), Vec::<String>::new(), "an empty term list");
    }
}
