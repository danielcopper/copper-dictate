use std::fs;
use std::path::Path;
use std::process::Command;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");
const DEPLOYMENT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/deploy/gateway");
const LIVE_SERVER_DEPLOYMENT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/deploy/live-server");

fn read(path: impl AsRef<Path>) -> String {
    let path = path.as_ref();
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn dockerfile() -> String {
    read(Path::new(DEPLOYMENT).join("Dockerfile"))
}

fn compose_file() -> String {
    read(Path::new(DEPLOYMENT).join("compose.yaml"))
}

/// The Dockerfile's instructions, each with its continuation lines joined.
fn instructions(dockerfile: &str) -> Vec<String> {
    let mut instructions = Vec::new();
    let mut current = String::new();
    for line in dockerfile.lines() {
        let line = line.trim();
        if current.is_empty() && (line.is_empty() || line.starts_with('#')) {
            continue;
        }
        if let Some(start) = line.strip_suffix('\\') {
            current.push_str(start.trim_end());
            current.push(' ');
        } else {
            current.push_str(line);
            instructions.push(std::mem::take(&mut current));
        }
    }
    instructions
}

/// The instructions of the last stage, the image that runs.
fn final_stage(dockerfile: &str) -> Vec<String> {
    let instructions = instructions(dockerfile);
    let start = instructions
        .iter()
        .rposition(|instruction| instruction.starts_with("FROM "))
        .unwrap_or_else(|| panic!("no FROM in {dockerfile}"));
    instructions[start..].to_vec()
}

fn instruction_value(dockerfile: &str, name: &str) -> String {
    let values: Vec<String> = instructions(dockerfile)
        .into_iter()
        .filter_map(|instruction| Some(instruction.strip_prefix(name)?.to_owned()))
        .collect();
    let [value] = &values[..] else {
        panic!("{name}: {values:?}")
    };
    value.clone()
}

fn entrypoint() -> Vec<String> {
    let entrypoint = instruction_value(&dockerfile(), "ENTRYPOINT ");
    serde_json::from_str(&entrypoint)
        .unwrap_or_else(|error| panic!("ENTRYPOINT {entrypoint} is not in exec form: {error}"))
}

fn config_path() -> String {
    let entrypoint = entrypoint();
    let at = entrypoint
        .iter()
        .position(|arg| arg == "--config")
        .unwrap_or_else(|| panic!("{entrypoint:?}"));
    entrypoint[at + 1].clone()
}

fn exposed_port() -> String {
    instruction_value(&dockerfile(), "EXPOSE ")
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The lines of the gateway service in the compose file, trimmed.
fn gateway_service() -> Vec<String> {
    let compose = compose_file();
    let lines: Vec<String> = compose
        .lines()
        .skip_while(|line| *line != "  gateway:")
        .skip(1)
        .take_while(|line| line.is_empty() || line.starts_with("    "))
        .map(|line| line.trim().to_owned())
        .collect();
    assert!(!lines.is_empty(), "no service gateway in {compose}");
    lines
}

fn entry_after(lines: &[String], key: &str) -> String {
    lines
        .iter()
        .skip_while(|line| *line != key)
        .nth(1)
        .unwrap_or_else(|| panic!("no {key} in {lines:?}"))
        .clone()
}

fn value(lines: &[String], key: &str) -> String {
    lines
        .iter()
        .find_map(|line| line.strip_prefix(key))
        .unwrap_or_else(|| panic!("no {key} in {lines:?}"))
        .to_owned()
}

fn live_server_network() -> String {
    let compose = read(Path::new(LIVE_SERVER_DEPLOYMENT).join("compose.yaml"));
    let project = compose
        .lines()
        .find_map(|line| line.strip_prefix("name: "))
        .unwrap_or_else(|| panic!("{compose}"));
    format!("{project}_default")
}

#[test]
fn the_gateway_image_pins_each_base_image_with_a_checksum() {
    let froms: Vec<String> = instructions(&dockerfile())
        .into_iter()
        .filter(|instruction| instruction.starts_with("FROM "))
        .collect();

    assert_eq!(
        froms.len(),
        2,
        "a build stage and the image that runs: {froms:?}"
    );
    for from in froms {
        let digest = from
            .split_whitespace()
            .nth(1)
            .and_then(|image| image.split_once("@sha256:"))
            .map(|(_, digest)| digest);
        assert!(digest.is_some_and(|digest| is_hex(digest, 64)), "{from}");
    }
}

#[test]
fn the_gateway_image_builds_the_binary_without_the_desktop_feature_at_the_pinned_toolchain() {
    let dockerfile = dockerfile();
    let instructions = instructions(&dockerfile);
    let runs: Vec<&String> = instructions
        .iter()
        .filter(|instruction| instruction.starts_with("RUN "))
        .collect();
    assert!(
        !runs.is_empty() && runs.iter().all(|run| run.starts_with("RUN set -eu;")),
        "{runs:?}"
    );

    let build = runs
        .iter()
        .find(|run| run.contains("cargo build"))
        .unwrap_or_else(|| panic!("no cargo build in {runs:?}"));
    assert!(
        build.contains("PKG_CONFIG=false cargo build --release --locked --no-default-features"),
        "{build}"
    );
    let install = build
        .find("rustup toolchain install;")
        .unwrap_or_else(|| panic!("{build}"));
    assert!(install < build.find("cargo build").unwrap(), "{build}");
    assert!(
        instructions
            .iter()
            .any(|instruction| instruction.starts_with("COPY ")
                && instruction
                    .split_whitespace()
                    .any(|source| source == "rust-toolchain.toml")),
        "{instructions:?}"
    );
    assert!(
        final_stage(&dockerfile)
            .iter()
            .any(|instruction| instruction.starts_with("COPY --from=")
                && instruction.contains("/target/release/copper-dictate ")),
        "{instructions:?}"
    );
}

#[test]
fn the_gateway_image_sends_the_build_only_what_it_copies() {
    let ignore = read(Path::new(ROOT).join(".dockerignore"));
    let lines: Vec<&str> = ignore
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    assert_eq!(lines.first(), Some(&"*"), "{ignore}");
    let mut included: Vec<&str> = lines
        .iter()
        .filter_map(|line| line.strip_prefix('!'))
        .map(|path| path.trim_end_matches('/'))
        .collect();
    included.sort_unstable();

    let instructions = instructions(&dockerfile());
    let mut copied: Vec<&str> = instructions
        .iter()
        .filter(|instruction| instruction.starts_with("COPY ") && !instruction.contains("--from="))
        .flat_map(|instruction| {
            let words: Vec<&str> = instruction.split_whitespace().skip(1).collect();
            words[..words.len() - 1].to_vec()
        })
        .collect();
    copied.sort_unstable();

    assert_eq!(copied, included);
}

#[test]
fn the_gateway_container_runs_as_a_user_other_than_root() {
    let users: Vec<String> = final_stage(&dockerfile())
        .into_iter()
        .filter_map(|instruction| Some(instruction.strip_prefix("USER ")?.to_owned()))
        .collect();

    let user = users
        .last()
        .unwrap_or_else(|| panic!("no USER in the final stage"));
    let name = user.split(':').next().unwrap();
    assert!(!["0", "root"].contains(&name), "{user}");
    let service = gateway_service();
    assert!(
        !service.iter().any(|line| line.starts_with("user:")),
        "{service:?}"
    );
}

#[test]
fn the_gateway_container_reads_its_configuration_from_the_directory_mounted_read_only() {
    let entrypoint = entrypoint();
    assert_eq!(
        entrypoint[..2],
        ["copper-dictate", "gateway"],
        "{entrypoint:?}"
    );
    let config = config_path();
    let service = gateway_service();
    assert!(
        !service
            .iter()
            .any(|line| line.starts_with("entrypoint:") || line.starts_with("command:")),
        "{service:?}"
    );

    let mount = entry_after(&service, "volumes:");
    let (source, target) = mount
        .strip_prefix("- ")
        .and_then(|mount| mount.strip_suffix(":ro"))
        .and_then(|mount| mount.split_once(':'))
        .unwrap_or_else(|| panic!("{mount}"));
    assert_eq!(
        Path::new(&config).parent(),
        Some(Path::new(target)),
        "{mount}"
    );

    let ignored = format!(
        "/deploy/gateway/{}",
        source
            .strip_prefix("./")
            .unwrap_or_else(|| panic!("{mount}"))
    );
    let gitignore = read(Path::new(ROOT).join(".gitignore"));
    assert!(
        gitignore
            .lines()
            .any(|line| line.trim_end_matches('/') == ignored),
        "the key files in {ignored} are not ignored: {gitignore}"
    );
}

#[test]
fn the_gateway_image_s_entrypoint_without_its_configuration_file_exits_naming_it() {
    let config = config_path();
    assert!(
        !Path::new(&config).exists(),
        "{config} exists on this machine"
    );

    let out = Command::new(env!("CARGO_BIN_EXE_copper-dictate"))
        .args(&entrypoint()[1..])
        .output()
        .unwrap();

    assert!(!out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(&format!("the configuration file {config} does not exist")),
        "{stderr}"
    );
}

#[test]
fn the_gateway_service_publishes_its_port_on_loopback_unless_the_environment_names_an_address() {
    let port = entry_after(&gateway_service(), "ports:");
    let exposed = exposed_port();

    assert_eq!(
        port,
        format!(r#"- "${{GATEWAY_ADDRESS:-127.0.0.1}}:${{GATEWAY_PORT:-{exposed}}}:{exposed}""#)
    );
}

#[test]
fn the_gateway_service_builds_its_image_from_the_repository() {
    let service = gateway_service();
    let context = value(&service, "context: ");
    let dockerfile = value(&service, "dockerfile: ");

    assert_eq!(
        Path::new(DEPLOYMENT).join(&context).canonicalize().unwrap(),
        Path::new(ROOT).canonicalize().unwrap()
    );
    assert_eq!(
        Path::new(ROOT).join(&dockerfile).canonicalize().unwrap(),
        Path::new(DEPLOYMENT)
            .join("Dockerfile")
            .canonicalize()
            .unwrap()
    );
}

#[test]
fn the_gateway_service_joins_the_live_server_s_network() {
    let compose = compose_file();
    let networks: Vec<&str> = compose
        .lines()
        .skip_while(|line| *line != "networks:")
        .skip(1)
        .take_while(|line| line.is_empty() || line.starts_with(' '))
        .map(str::trim)
        .collect();

    assert_eq!(
        networks,
        [
            "default:".to_owned(),
            format!("name: {}", live_server_network()),
            "external: true".to_owned(),
        ]
    );
}

#[test]
fn the_readme_runs_the_gateway_container_beside_the_live_server() {
    let readme = read(Path::new(ROOT).join("README.md"));
    let section = readme
        .split("\n## ")
        .find(|section| section.starts_with("Gateway\n"))
        .unwrap_or_else(|| panic!("no Gateway section"));
    let container = section
        .split("\n### ")
        .find(|part| part.starts_with("In a container\n"))
        .unwrap_or_else(|| panic!("no In a container part in {section}"));
    let live_server = read(Path::new(LIVE_SERVER_DEPLOYMENT).join("compose.yaml"));
    assert!(live_server.contains("\n  live-server:\n"), "{live_server}");
    assert!(live_server.contains(":8080\"\n"), "{live_server}");

    for expected in [
        "cd deploy/gateway".to_owned(),
        "docker compose up -d".to_owned(),
        format!("listen = \"0.0.0.0:{}\"", exposed_port()),
        "endpoint = \"http://live-server:8080/v1/audio/transcriptions\"".to_owned(),
        config_path(),
        live_server_network(),
    ] {
        assert!(
            container.contains(&expected),
            "no {expected} in {container}"
        );
    }
}
