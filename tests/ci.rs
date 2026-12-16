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
