use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DEPLOYMENT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/deploy/live-server");
const MODEL_URL: &str = "https://models.invalid/parakeet.gguf";
const DOWNLOADED: &str = "parakeet";
const DOWNLOADED_SHA256: &str = "ea6f44352cee3ddfc1c6161da4ebf33e99e699e7ad24bacc8484fd2c22e94a6d";

struct StartStep(PathBuf);

impl StartStep {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("cd-live-server-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("bin")).unwrap();
        fs::create_dir_all(path.join("models")).unwrap();
        let step = Self(path);
        let dir = step.0.display();
        step.fake_program(
            "curl",
            &format!(
                "echo \"$@\" >> {dir}/curl-calls\n\
                 while [ $# -gt 0 ]; do\n\
                 [ \"$1\" = --output ] && printf {DOWNLOADED} > \"$2\"\n\
                 shift\n\
                 done"
            ),
        );
        step.fake_program("nemo-speech", &format!("echo \"$@\" > {dir}/server-args"));
        step
    }

    fn fake_program(&self, name: &str, script: &str) {
        let program = self.0.join("bin").join(name);
        fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn model(&self) -> PathBuf {
        self.0.join("models/parakeet.gguf")
    }

    fn run(&self, model_sha256: &str) -> Output {
        Command::new("sh")
            .arg(Path::new(DEPLOYMENT).join("start.sh"))
            .arg("--device")
            .arg("cpu")
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.0.join("bin").display()),
            )
            .env("MODEL_URL", MODEL_URL)
            .env("MODEL_SHA256", model_sha256)
            .env("MODEL_PATH", self.model())
            .output()
            .unwrap()
    }

    fn curl_calls(&self) -> Vec<String> {
        fs::read_to_string(self.0.join("curl-calls"))
            .map_or_default(|calls| calls.lines().map(str::to_owned).collect())
    }

    fn server_args(&self) -> Option<String> {
        fs::read_to_string(self.0.join("server-args")).ok()
    }

    fn files_in_the_volume(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.0.join("models"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

impl Drop for StartStep {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn the_start_step_downloads_a_missing_model_checks_it_and_starts_the_live_server_with_it() {
    let step = StartStep::new("missing");

    let out = step.run(DOWNLOADED_SHA256);

    assert!(out.status.success(), "{out:?}");
    assert_eq!(step.curl_calls().len(), 1);
    assert!(
        step.curl_calls()[0].ends_with(MODEL_URL),
        "{:?}",
        step.curl_calls()
    );
    assert_eq!(fs::read_to_string(step.model()).unwrap(), DOWNLOADED);
    assert_eq!(step.files_in_the_volume(), ["parakeet.gguf"]);
    assert_eq!(
        step.server_args().unwrap().trim_end(),
        format!(
            "serve --asr-model {} --host 0.0.0.0 --port 8080 --no-ui --device cpu",
            step.model().display()
        )
    );
}

#[test]
fn the_start_step_keeps_no_model_whose_checksum_differs_and_does_not_start_the_live_server() {
    let step = StartStep::new("mismatch");
    let pinned = "0".repeat(64);

    let out = step.run(&pinned);

    assert!(!out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!("does not match sha256 {pinned}")),
        "{stderr}"
    );
    assert!(
        step.files_in_the_volume().is_empty(),
        "{:?}",
        step.files_in_the_volume()
    );
    assert_eq!(step.server_args(), None);
}

#[test]
fn the_start_step_starts_the_live_server_with_a_model_that_matches_its_checksum_without_downloading_it()
 {
    let step = StartStep::new("present");
    fs::write(step.model(), DOWNLOADED).unwrap();

    let out = step.run(DOWNLOADED_SHA256);

    assert!(out.status.success(), "{out:?}");
    assert!(step.curl_calls().is_empty(), "{:?}", step.curl_calls());
    assert!(step.server_args().is_some());
}

#[test]
fn the_start_step_downloads_a_model_again_whose_checksum_differs() {
    let step = StartStep::new("stale");
    fs::write(step.model(), "an older model").unwrap();

    let out = step.run(DOWNLOADED_SHA256);

    assert!(out.status.success(), "{out:?}");
    assert_eq!(step.curl_calls().len(), 1);
    assert_eq!(fs::read_to_string(step.model()).unwrap(), DOWNLOADED);
    assert!(step.server_args().is_some());
}

fn dockerfile() -> String {
    fs::read_to_string(Path::new(DEPLOYMENT).join("Dockerfile")).unwrap()
}

fn compose_file() -> String {
    fs::read_to_string(Path::new(DEPLOYMENT).join("compose.yaml")).unwrap()
}

fn is_semver(text: &str) -> bool {
    let parts: Vec<&str> = text.split('.').collect();
    parts.len() == 3
        && parts
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn value_after<'a>(text: &'a str, prefix: &str) -> &'a str {
    let start = text
        .find(prefix)
        .unwrap_or_else(|| panic!("no {prefix} in {text}"))
        + prefix.len();
    text[start..].split_whitespace().next().unwrap()
}

#[test]
fn the_live_server_image_pins_its_base_image_nemo_speech_and_the_model_each_with_a_checksum() {
    let dockerfile = dockerfile();

    assert!(
        is_hex(
            value_after(&dockerfile, "FROM debian:trixie-slim@sha256:"),
            64
        ),
        "{dockerfile}"
    );

    let (version, archive) = value_after(
        &dockerfile,
        "\"https://github.com/NVIDIA/NeMo-Speech.cpp/releases/download/v",
    )
    .split_once('/')
    .unwrap();
    assert!(is_semver(version), "{version}");
    assert_eq!(
        archive,
        format!("nemo-speech-{version}-linux-x86_64-$NEMO_SPEECH_BUILD.tar.gz\";")
    );
    for build in ["vulkan", "cpu"] {
        let sha256 = value_after(&dockerfile, &format!("{build}) sha256=")).trim_end_matches(';');
        assert!(is_hex(sha256, 64), "{build}: {sha256}");
    }
    assert!(
        dockerfile.contains(r#"echo "$sha256  /tmp/nemo-speech.tar.gz" | sha256sum --check -;"#)
    );
    let runs: Vec<&str> = dockerfile
        .lines()
        .filter(|line| line.starts_with("RUN "))
        .collect();
    assert!(
        !runs.is_empty() && runs.iter().all(|run| run.starts_with("RUN set -eu;")),
        "{runs:?}"
    );

    let model_url = value_after(&dockerfile, "MODEL_URL=");
    let parts: Vec<&str> = model_url
        .strip_prefix("https://huggingface.co/")
        .unwrap_or_else(|| panic!("{model_url}"))
        .split('/')
        .collect();
    let [_, _, "resolve", revision, file] = parts[..] else {
        panic!("{model_url}")
    };
    assert!(is_hex(revision, 40), "{revision}");
    assert!(
        Path::new(file).extension().is_some_and(|ext| ext == "gguf"),
        "{file}"
    );
    assert!(
        is_hex(value_after(&dockerfile, "MODEL_SHA256="), 64),
        "{dockerfile}"
    );
}

const SHARED: &str = "x-live-server: &live-server";

fn block<'a>(text: &'a str, header: &str) -> Vec<&'a str> {
    text.lines()
        .skip_while(|line| *line != header)
        .skip(1)
        .take_while(|line| line.is_empty() || line.starts_with(' '))
        .collect()
}

fn keys<'a>(lines: &[&'a str], indent: &str) -> Vec<&'a str> {
    lines
        .iter()
        .filter_map(|line| line.strip_prefix(indent))
        .filter(|rest| !rest.starts_with(' '))
        .filter_map(|rest| Some(rest.split_once(':')?.0))
        .collect()
}

fn service_blocks(compose: &str) -> Vec<(&str, Vec<&str>)> {
    let mut services: Vec<(&str, Vec<&str>)> = Vec::new();
    for line in block(compose, "services:") {
        let service = line
            .strip_prefix("  ")
            .filter(|rest| !rest.starts_with(' '))
            .and_then(|rest| rest.strip_suffix(':'));
        match (service, services.last_mut()) {
            (Some(name), _) => services.push((name, Vec::new())),
            (None, Some((_, lines))) => lines.push(line),
            (None, None) => {}
        }
    }
    services
}

fn services(compose: &str) -> Vec<(String, Vec<&str>)> {
    let shared: Vec<&str> = block(compose, SHARED).into_iter().map(str::trim).collect();
    service_blocks(compose)
        .into_iter()
        .map(|(name, lines)| {
            let merged = lines
                .into_iter()
                .flat_map(|line| {
                    if line.trim() == "<<: *live-server" {
                        shared.clone()
                    } else {
                        vec![line.trim()]
                    }
                })
                .collect();
            (name.to_owned(), merged)
        })
        .collect()
}

fn entry_after<'a>(lines: &[&'a str], key: &str) -> &'a str {
    lines
        .iter()
        .skip_while(|line| **line != key)
        .nth(1)
        .unwrap_or_else(|| panic!("no {key} in {lines:?}"))
}

#[test]
fn the_live_server_containers_run_the_start_step() {
    let dockerfile = dockerfile();

    assert!(
        dockerfile.lines().any(|line| line.starts_with("COPY ")
            && line.ends_with(" start.sh /usr/local/bin/start-live-server")),
        "{dockerfile}"
    );
    assert_eq!(
        dockerfile
            .lines()
            .filter(|line| line.starts_with("ENTRYPOINT"))
            .collect::<Vec<_>>(),
        [r#"ENTRYPOINT ["start-live-server"]"#]
    );
    for (name, lines) in services(&compose_file()) {
        assert!(
            !lines.iter().any(|line| line.starts_with("entrypoint:")),
            "{name}: {lines:?}"
        );
    }
}

#[test]
fn each_live_server_service_publishes_its_port_on_loopback_unless_the_environment_names_an_address()
{
    for (name, lines) in services(&compose_file()) {
        let port = entry_after(&lines, "ports:");
        assert!(
            port.starts_with(r#"- "${LIVE_SERVER_ADDRESS:-127.0.0.1}:"#)
                && port.ends_with(r#":8080""#),
            "{name}: {port}"
        );
    }
}

#[test]
fn each_live_server_service_runs_the_build_for_the_device_it_selects() {
    let mut builds: Vec<(String, String)> = services(&compose_file())
        .into_iter()
        .map(|(name, lines)| {
            let value = |prefix: &str, suffix: &str| {
                lines
                    .iter()
                    .find_map(|line| line.strip_prefix(prefix)?.strip_suffix(suffix))
                    .unwrap_or_else(|| panic!("{name}: no {prefix} in {lines:?}"))
                    .to_owned()
            };
            let build = value("NEMO_SPEECH_BUILD: ", "");
            let image = value("image: ", "");
            assert!(image.ends_with(&format!(":{build}")), "{name}: {image}");
            (build, value(r#"command: ["--device", ""#, r#""]"#))
        })
        .collect();
    builds.sort();

    assert_eq!(
        builds,
        [("cpu", "cpu"), ("vulkan", "vulkan")]
            .map(|(build, device)| (build.to_owned(), device.to_owned()))
    );
}

#[test]
fn each_live_server_service_keeps_the_model_in_the_volume() {
    let compose = compose_file();
    assert!(
        block(&compose, "volumes:").contains(&"  model:"),
        "{compose}"
    );

    let dockerfile = dockerfile();
    let model_path = Path::new(value_after(&dockerfile, "MODEL_PATH="));
    for (name, lines) in services(&compose) {
        let mount = entry_after(&lines, "volumes:");
        let target = mount
            .strip_prefix("- model:")
            .unwrap_or_else(|| panic!("{name}: {mount}"));
        assert!(
            model_path
                .strip_prefix(target)
                .is_ok_and(|file| file.file_name().is_some()),
            "{name}: {} outside {target}",
            model_path.display()
        );
    }
}

#[test]
fn each_live_server_service_keeps_the_shader_cache_in_the_volume() {
    let dockerfile = dockerfile();
    let cache = Path::new(value_after(&dockerfile, "XDG_CACHE_HOME="));
    for (name, lines) in services(&compose_file()) {
        let mount = entry_after(&lines, "volumes:");
        let target = mount
            .strip_prefix("- model:")
            .unwrap_or_else(|| panic!("{name}: {mount}"));
        assert!(
            cache
                .strip_prefix(target)
                .is_ok_and(|dir| dir.file_name().is_some()),
            "{name}: {} outside {target}",
            cache.display()
        );
    }
}

#[test]
fn the_vulkan_service_joins_the_render_group_whose_id_the_environment_gives() {
    let compose = compose_file();
    let services = services(&compose);
    let (_, lines) = services
        .iter()
        .find(|(name, _)| name == "live-server")
        .unwrap();

    assert_eq!(entry_after(lines, "devices:"), "- /dev/dri");
    assert!(
        entry_after(lines, "group_add:").starts_with(r#"- "${RENDER_GID"#),
        "{lines:?}"
    );
}

#[test]
fn each_live_server_service_takes_its_api_key_from_the_environment() {
    for (name, lines) in services(&compose_file()) {
        assert!(
            lines.contains(&"NEMO_SPEECH_HTTP_API_KEY: ${NEMO_SPEECH_HTTP_API_KEY:-}"),
            "{name}: {lines:?}"
        );
    }
}

#[test]
fn no_live_server_service_replaces_a_setting_it_takes_from_the_shared_block() {
    let compose = compose_file();
    let shared = keys(&block(&compose, SHARED), "  ");
    assert!(shared.contains(&"environment"), "{shared:?}");

    for (name, lines) in service_blocks(&compose) {
        let own = keys(&lines, "    ");
        assert!(own.contains(&"<<"), "{name}: {own:?}");
        let replaced: Vec<&&str> = own.iter().filter(|key| shared.contains(key)).collect();
        assert!(replaced.is_empty(), "{name} replaces {replaced:?}");
    }
}
