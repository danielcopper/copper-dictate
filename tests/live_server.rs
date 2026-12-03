use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const DEPLOYMENT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/deploy/live-server");
const MODEL_URL: &str = "https://models.invalid/parakeet.gguf";
const DOWNLOADED: &str = "parakeet";
const DOWNLOADED_SHA256: &str = "ea6f44352cee3ddfc1c6161da4ebf33e99e699e7ad24bacc8484fd2c22e94a6d";

/// A directory for one run of the live server's start step: its model volume and fake `curl` and `nemo-speech`
/// programs that record their calls, removed on drop.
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

    /// Runs the start step with `model_sha256` as the model's pinned checksum and `--device cpu` from the compose file.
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

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The value after `prefix` up to the next whitespace, wherever `prefix` first stands in `text`.
fn value_after<'a>(text: &'a str, prefix: &str) -> &'a str {
    let start = text
        .find(prefix)
        .unwrap_or_else(|| panic!("no {prefix} in {text}"))
        + prefix.len();
    text[start..].split_whitespace().next().unwrap()
}

#[test]
fn the_live_server_image_pins_its_base_image_nemo_speech_and_the_model_each_with_a_checksum() {
    let dockerfile = fs::read_to_string(Path::new(DEPLOYMENT).join("Dockerfile")).unwrap();

    assert!(
        is_hex(
            value_after(&dockerfile, "FROM debian:trixie-slim@sha256:"),
            64
        ),
        "{dockerfile}"
    );

    assert!(dockerfile.contains(
        "/releases/download/v0.3.1/nemo-speech-0.3.1-linux-x86_64-$NEMO_SPEECH_BUILD.tar.gz"
    ));
    for build in ["vulkan", "cpu"] {
        let sha256 = value_after(&dockerfile, &format!("{build}) sha256="));
        assert!(is_hex(sha256, 64), "{build}: {sha256}");
    }
    assert!(
        dockerfile.contains(r#"echo "$sha256  /tmp/nemo-speech.tar.gz" | sha256sum --check -;"#)
    );

    let model_url = value_after(&dockerfile, "MODEL_URL=");
    let revision = model_url
        .strip_prefix("https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3/resolve/")
        .and_then(|rest| rest.strip_suffix("/parakeet-tdt-0.6b-v3.q8_0.gguf"))
        .unwrap_or_else(|| panic!("{model_url}"));
    assert!(is_hex(revision, 40), "{revision}");
    assert!(
        is_hex(value_after(&dockerfile, "MODEL_SHA256="), 64),
        "{dockerfile}"
    );
}
