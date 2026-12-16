use std::fs;

fn ci_runs() -> Vec<String> {
    fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/.github/workflows/ci.yml"
    ))
    .unwrap()
    .lines()
    .filter_map(|line| line.trim().strip_prefix("run: "))
    .map(str::to_owned)
    .collect()
}

#[test]
fn ci_lints_and_builds_with_and_without_the_desktop_feature() {
    let runs = ci_runs();
    let runs_command = |command: &str, without_desktop: bool| {
        runs.iter().any(|run| {
            run.starts_with(command)
                && run.contains("-D warnings") == command.starts_with("cargo clippy")
                && run.contains("--no-default-features") == without_desktop
        })
    };

    assert!(
        runs_command("cargo clippy --all-targets", false),
        "{runs:#?}"
    );
    assert!(
        runs_command("cargo clippy --all-targets", true),
        "{runs:#?}"
    );
    assert!(runs_command("cargo build --release", false), "{runs:#?}");
    assert!(
        runs.iter()
            .any(|run| run == "bash scripts/check-server-build.sh"),
        "{runs:#?}"
    );
    assert!(
        runs_command("cargo nextest run", true),
        "the tests without the desktop feature: {runs:#?}"
    );
}

#[test]
fn the_gate_lints_builds_and_tests_without_the_desktop_feature() {
    let mise: toml::Table = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/mise.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let tasks = &mise["tasks"];
    let gate = tasks["gate"]["depends"].as_array().unwrap();
    let server: Vec<&str> = tasks["server"]["run"]
        .as_array()
        .unwrap()
        .iter()
        .map(|run| run.as_str().unwrap())
        .collect();

    assert!(
        gate.iter().any(|task| task.as_str() == Some("server")),
        "{gate:?}"
    );
    assert!(
        server
            .iter()
            .any(|run| run.starts_with("cargo clippy --all-targets")
                && run.contains("--no-default-features")
                && run.contains("-D warnings")),
        "{server:#?}"
    );
    assert!(
        server.contains(&"bash scripts/check-server-build.sh"),
        "{server:#?}"
    );
    assert!(
        server.iter().any(
            |run| run.starts_with("cargo nextest run") && run.contains("--no-default-features")
        ),
        "{server:#?}"
    );
}

#[test]
fn ci_builds_the_gateway_image_and_runs_it_as_a_container() {
    let runs = ci_runs();

    assert!(
        runs.iter()
            .any(|run| run == "bash scripts/check-gateway-image.sh"),
        "{runs:#?}"
    );
}

#[test]
fn the_gateway_image_check_is_part_of_the_gate() {
    let mise: toml::Table = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/mise.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let tasks = &mise["tasks"];
    let gate = tasks["gate"]["depends"].as_array().unwrap();

    assert!(
        gate.iter()
            .any(|task| task.as_str() == Some("gateway-image")),
        "{gate:?}"
    );
    assert_eq!(
        tasks["gateway-image"]["run"].as_str(),
        Some("bash scripts/check-gateway-image.sh")
    );
}
