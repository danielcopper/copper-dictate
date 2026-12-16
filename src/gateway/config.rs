use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;

use crate::config::{
    self, ApiKey, ConfigError, CorrectionConfig, CorrectionSection, FinalSection,
    FinalServerConfig, LiveSection, LiveServerConfig, RecordingSection, ReplacementEntry,
};
use crate::session::Replacement;
use crate::xdg::Env;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GatewayConfig {
    pub(crate) listen: SocketAddr,
    /// The key every client sends as its bearer token.
    pub(crate) key: ApiKey,
    pub(crate) final_server: FinalServerConfig,
    /// `None` without a `[live]` section or with one turned off.
    pub(crate) live_server: Option<LiveServerConfig>,
    /// `None` without a `[correction]` section or with one turned off.
    pub(crate) correction: Option<CorrectionConfig>,
    pub(crate) terms: Vec<String>,
    pub(crate) replacements: Vec<Replacement>,
    /// The most audio one item may hold.
    pub(crate) max_recording: Duration,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    gateway: GatewaySection,
    #[serde(rename = "final")]
    final_server: FinalSection,
    #[serde(rename = "live")]
    live_server: Option<LiveSection>,
    correction: Option<CorrectionSection>,
    #[serde(default)]
    text: TextSection,
    #[serde(default)]
    recording: RecordingSection,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GatewaySection {
    listen: String,
    api_key_file: PathBuf,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TextSection {
    terms: Vec<String>,
    replacements: Vec<ReplacementEntry>,
}

pub(crate) fn path(env: Env<'_>) -> Result<PathBuf, ConfigError> {
    config::file_path(env, "gateway.toml")
}

/// Reads the gateway's configuration; every key comes from its file, none from the environment.
pub(crate) fn load(path: &Path) -> Result<GatewayConfig, ConfigError> {
    let invalid = |message: String| ConfigError::Invalid {
        path: path.to_owned(),
        message,
    };
    let file: File =
        toml::from_str(&config::read(path)?).map_err(|error| invalid(error.to_string()))?;
    let listen = file.gateway.listen.parse().map_err(|_| {
        invalid(format!(
            "listen in [gateway] must be an IP address and port such as \"0.0.0.0:8090\", not {:?}",
            file.gateway.listen
        ))
    })?;
    Ok(GatewayConfig {
        listen,
        key: config::from_key_file(&file.gateway.api_key_file, path)?,
        final_server: config::final_server(file.final_server, path, &|_| None)?,
        live_server: match file.live_server {
            Some(live) => config::live_server(live, path, &|_| None)?,
            None => None,
        },
        correction: match file.correction {
            Some(section) => config::correction(section, path, &|_| None)?,
            None => None,
        },
        terms: config::terms(&file.text.terms).map_err(invalid)?,
        replacements: config::replacements(&file.text.replacements).map_err(invalid)?,
        max_recording: config::recording_limit(&file.recording).map_err(invalid)?,
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use super::{GatewayConfig, load, path};
    use crate::config::{ApiKey, ConfigError, CorrectionConfig, FinalServerConfig};
    use crate::session::Replacement;
    use crate::test_support::TempDir;

    const GATEWAY: &str =
        "[gateway]\nlisten = \"127.0.0.1:8090\"\napi_key_file = \"gateway.key\"\n";
    const FINAL: &str =
        "[final]\nendpoint = \"http://gpu:8000/v1/audio/transcriptions\"\nmodel = \"parakeet\"\n";

    fn write(dir: &TempDir, config: &str) -> PathBuf {
        let path = dir.path().join("gateway.toml");
        fs::write(&path, config).unwrap();
        fs::write(dir.path().join("gateway.key"), "gw-secret\n").unwrap();
        path
    }

    fn invalid(result: Result<GatewayConfig, ConfigError>) -> String {
        match result {
            Err(ConfigError::Invalid { message, .. }) => message,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_file_is_gateway_toml_in_the_configuration_directory() {
        let env =
            |name: &str| (name == "XDG_CONFIG_HOME").then(|| OsString::from("/home/u/.config"));

        assert_eq!(
            path(&env).unwrap(),
            Path::new("/home/u/.config/copper-dictate/gateway.toml")
        );
    }

    #[test]
    fn reads_the_address_the_key_the_final_server_and_the_terms() {
        let dir = TempDir::new();
        fs::write(dir.path().join("final.key"), "sk-final").unwrap();
        let path = write(
            &dir,
            &format!(
                "{GATEWAY}{FINAL}api_key_file = \"final.key\"\n[text]\nterms = [\"Claude Code\", \" Parakeet \"]\n"
            ),
        );

        let config = load(&path).unwrap();

        assert_eq!(
            config,
            GatewayConfig {
                listen: "127.0.0.1:8090".parse().unwrap(),
                key: ApiKey::parse(b"gw-secret").unwrap(),
                final_server: FinalServerConfig {
                    endpoint: "http://gpu:8000/v1/audio/transcriptions".parse().unwrap(),
                    model: "parakeet".to_owned(),
                    api_key: Some(ApiKey::parse(b"sk-final").unwrap()),
                    answer_timeout: Duration::from_secs(30),
                },
                live_server: None,
                correction: None,
                terms: vec!["Claude Code".to_owned(), "Parakeet".to_owned()],
                replacements: Vec::new(),
                max_recording: Duration::from_mins(15),
            }
        );
        assert!(config.key.authorizes(b"Bearer gw-secret"));
    }

    #[test]
    fn the_key_authorizes_only_a_bearer_header_with_exactly_it() {
        let key = ApiKey::parse(b"gw-secret").unwrap();

        assert!(key.authorizes(b"Bearer gw-secret"));
        for other in [
            &b""[..],
            b"gw-secret",
            b"Bearer gw-secre",
            b"Bearer gw-secret2",
            b"Bearer gw-secreT",
            b"Basic gw-secret",
        ] {
            assert!(!key.authorizes(other), "{}", String::from_utf8_lossy(other));
        }
    }

    #[test]
    fn without_a_key_file_the_final_server_gets_no_key() {
        let dir = TempDir::new();
        let path = write(&dir, &format!("{GATEWAY}{FINAL}"));

        assert_eq!(load(&path).unwrap().final_server.api_key, None);
    }

    #[test]
    fn the_gateway_needs_a_key_file_of_its_own() {
        let dir = TempDir::new();
        let path = write(
            &dir,
            &format!("[gateway]\nlisten = \"127.0.0.1:8090\"\n{FINAL}"),
        );

        let message = invalid(load(&path));

        assert!(
            message.contains("missing field `api_key_file`"),
            "{message}"
        );
    }

    #[test]
    fn an_empty_key_file_is_refused() {
        let dir = TempDir::new();
        let path = write(&dir, &format!("{GATEWAY}{FINAL}"));
        fs::write(dir.path().join("gateway.key"), "\n").unwrap();

        let error = load(&path).unwrap_err();

        assert_eq!(
            error.to_string(),
            format!(
                "the API key file {} (api_key_file in {}) is empty",
                dir.path().join("gateway.key").display(),
                path.display()
            )
        );
    }

    #[test]
    fn an_address_without_a_port_is_refused() {
        let dir = TempDir::new();
        let path = write(
            &dir,
            &format!("[gateway]\nlisten = \"localhost\"\napi_key_file = \"gateway.key\"\n{FINAL}"),
        );

        assert_eq!(
            invalid(load(&path)),
            "listen in [gateway] must be an IP address and port such as \"0.0.0.0:8090\", not \"localhost\""
        );
    }

    #[test]
    fn reads_the_correction_and_the_replacement_list_with_the_correction_key_from_its_file() {
        let dir = TempDir::new();
        fs::write(dir.path().join("correction.key"), "sk-correction\n").unwrap();
        let path = write(
            &dir,
            &format!(
                "{GATEWAY}{FINAL}[text]\nreplacements = [{{ from = \"Cloud Code\", to = \"Claude Code\" }}]\n\
                 [correction]\nendpoint = \"http://llm:4000/v1/chat/completions\"\nmodel = \"claude-haiku\"\n\
                 api_key_file = \"correction.key\"\ntimeout_ms = 2500\n"
            ),
        );

        let config = load(&path).unwrap();

        assert_eq!(
            config.correction,
            Some(CorrectionConfig {
                endpoint: "http://llm:4000/v1/chat/completions".parse().unwrap(),
                model: "claude-haiku".to_owned(),
                api_key: Some(ApiKey::parse(b"sk-correction").unwrap()),
                timeout: Duration::from_millis(2500),
            })
        );
        assert_eq!(
            config.replacements,
            [Replacement::new("Cloud Code", "Claude Code").unwrap()]
        );
    }

    #[test]
    fn a_correction_turned_off_or_without_a_key_file_has_no_key_and_no_correction() {
        let dir = TempDir::new();
        let correction =
            "[correction]\nendpoint = \"http://llm:4000/v1/chat/completions\"\nmodel = \"m\"\n";
        let off = write(
            &dir,
            &format!("{GATEWAY}{FINAL}{correction}enabled = false\n"),
        );
        assert_eq!(load(&off).unwrap().correction, None);

        let without_key = write(&dir, &format!("{GATEWAY}{FINAL}{correction}"));
        assert_eq!(
            load(&without_key).unwrap().correction.unwrap().api_key,
            None
        );
    }

    #[test]
    fn an_empty_replacement_is_refused() {
        let dir = TempDir::new();
        let path = write(
            &dir,
            &format!("{GATEWAY}{FINAL}[text]\nreplacements = [{{ from = \" \", to = \"x\" }}]\n"),
        );

        assert_eq!(
            invalid(load(&path)),
            "from in entry 1 of replacements in [text] must not be empty"
        );
    }

    #[test]
    fn a_term_list_or_replacement_list_in_final_is_an_unknown_field() {
        for (field, value) in [
            ("terms", "[\"Claude Code\"]"),
            ("replacements", "[{ from = \"Cloud\", to = \"Claude\" }]"),
        ] {
            let dir = TempDir::new();
            let path = write(&dir, &format!("{GATEWAY}{FINAL}{field} = {value}\n"));

            let message = invalid(load(&path));

            assert!(
                message.contains(&format!("unknown field `{field}`")),
                "{field}: {message}"
            );
        }
    }

    const LIVE: &str = "[live]\nkind = \"transcription\"\nendpoint = \"http://gpu:8080/v1/audio/transcriptions\"\nmodel = \"parakeet\"\n";

    #[test]
    fn the_live_interval_is_interval_ms_in_live_and_one_second_without_it() {
        let dir = TempDir::new();
        let set = write(&dir, &format!("{GATEWAY}{FINAL}{LIVE}interval_ms = 250\n"));
        let set = load(&set).unwrap().live_server.unwrap().interval;
        let unset = write(&dir, &format!("{GATEWAY}{FINAL}{LIVE}"));
        let unset = load(&unset).unwrap().live_server.unwrap().interval;

        assert_eq!(set, Duration::from_millis(250));
        assert_eq!(unset, Duration::from_secs(1));
    }

    #[test]
    fn the_live_servers_key_file_is_read_beside_gateway_toml() {
        let dir = TempDir::new();
        fs::write(dir.path().join("live.key"), "sk-live\n").unwrap();
        let path = write(
            &dir,
            &format!("{GATEWAY}{FINAL}{LIVE}api_key_file = \"live.key\"\n"),
        );

        assert_eq!(
            load(&path).unwrap().live_server.unwrap().api_key,
            Some(ApiKey::parse(b"sk-live").unwrap())
        );
    }

    #[test]
    fn the_recording_limit_is_max_seconds_in_recording() {
        let dir = TempDir::new();
        let path = write(
            &dir,
            &format!("{GATEWAY}{FINAL}[recording]\nmax_seconds = 60\n"),
        );

        assert_eq!(load(&path).unwrap().max_recording, Duration::from_secs(60));
    }

    #[test]
    fn a_recording_limit_under_one_second_is_refused() {
        let dir = TempDir::new();
        let path = write(
            &dir,
            &format!("{GATEWAY}{FINAL}[recording]\nmax_seconds = 0\n"),
        );

        assert_eq!(
            invalid(load(&path)),
            "max_seconds in [recording] must be at least 1"
        );
    }

    #[test]
    fn the_final_server_is_required() {
        let dir = TempDir::new();
        let path = write(&dir, GATEWAY);

        let message = invalid(load(&path));

        assert!(message.contains("missing field `final`"), "{message}");
    }

    #[test]
    fn a_missing_file_is_named() {
        let dir = TempDir::new();
        let path = dir.path().join("gateway.toml");

        assert!(matches!(load(&path), Err(ConfigError::Missing(missing)) if missing == path));
    }
}
