use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

/// A directory standing in for `HOME`, `XDG_CONFIG_HOME` and `XDG_RUNTIME_DIR`, removed on drop.
struct Sandbox(PathBuf);

impl Sandbox {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("cd-cli-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(path.join("config")).unwrap();
        fs::create_dir_all(path.join("runtime")).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn fake_program(&self, name: &str, script: &str) {
        let bin = self.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        let program = bin.join(name);
        fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Runs `install-desktop` with only the sandbox's `bin` directory on `PATH`.
    fn install_desktop(&self) -> Output {
        self.command(&["install-desktop"])
            .env("PATH", self.path().join("bin"))
            .output()
            .unwrap()
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Writes a configuration the daemon starts with, its final server unreachable.
    fn write_config(&self) {
        let config = self.path().join("config/copper-dictate/config.toml");
        fs::create_dir_all(config.parent().unwrap()).unwrap();
        fs::write(
            &config,
            "[final]\nendpoint = \"http://127.0.0.1:9/v1/audio/transcriptions\"\nmodel = \"m\"\n",
        )
        .unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_copper-dictate"));
        command
            .args(args)
            .env_clear()
            .env("HOME", self.path())
            .env("XDG_CONFIG_HOME", self.path().join("config"))
            .env("XDG_RUNTIME_DIR", self.path().join("runtime"));
        // cargo-llvm-cov collects the binary's coverage through this variable.
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        command
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn version_flag_prints_the_package_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_copper-dictate"))
        .arg("--version")
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        format!("copper-dictate {}\n", env!("CARGO_PKG_VERSION"))
    );
}

#[test]
fn toggle_without_a_running_daemon_fails_and_says_so() {
    let sandbox = Sandbox::new("toggle");

    let output = sandbox.run(&["toggle"]);

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("the daemon is not running"), "{stderr}");
}

#[test]
fn cancel_without_a_running_daemon_fails_and_says_so() {
    let sandbox = Sandbox::new("cancel");

    let output = sandbox.run(&["cancel"]);

    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("the daemon is not running"), "{stderr}");
}

#[test]
fn install_desktop_names_this_binary_restarts_the_unit_rebuilds_the_application_database_and_checks_the_daemon()
 {
    let sandbox = Sandbox::new("install-desktop");
    let calls = sandbox.path().join("calls");
    for program in ["systemctl", "kbuildsycoca6"] {
        sandbox.fake_program(
            program,
            &format!("echo {program} \"$@\" >> '{}'", calls.display()),
        );
    }

    let output = sandbox.install_desktop();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("next login"), "{stderr}");
    let binary = env!("CARGO_BIN_EXE_copper-dictate");
    let entry = fs::read_to_string(
        sandbox
            .path()
            .join(".local/share/applications/copper-dictate.desktop"),
    )
    .unwrap();
    assert!(
        entry.contains(&format!("\nExec={binary} toggle\n")),
        "{entry}"
    );
    assert!(
        entry.contains(&format!("\nExec={binary} cancel\n")),
        "{entry}"
    );
    let unit = fs::read_to_string(
        sandbox
            .path()
            .join("config/systemd/user/copper-dictate.service"),
    )
    .unwrap();
    assert!(
        unit.contains(&format!("\nExecStart={binary} daemon\n")),
        "{unit}"
    );
    assert_eq!(
        fs::read_to_string(calls).unwrap(),
        "systemctl --user enable copper-dictate.service\n\
         systemctl --user restart copper-dictate.service\n\
         kbuildsycoca6\n\
         systemctl --user is-active copper-dictate.service\n"
    );
}

#[test]
fn install_desktop_without_kbuildsycoca6_succeeds_and_says_the_shortcuts_work_from_the_next_login()
{
    let sandbox = Sandbox::new("no-sycoca");
    sandbox.fake_program("systemctl", "exit 0");

    let output = sandbox.install_desktop();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains(
            "from the next login, since KDE's application database could not be rebuilt: cannot run kbuildsycoca6:"
        ),
        "{stderr}"
    );
}

#[test]
fn install_desktop_with_a_failing_kbuildsycoca6_succeeds_and_says_the_shortcuts_work_from_the_next_login()
 {
    let sandbox = Sandbox::new("failing-sycoca");
    sandbox.fake_program("systemctl", "exit 0");
    sandbox.fake_program("kbuildsycoca6", "echo 'no database here' >&2\nexit 1");

    let output = sandbox.install_desktop();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains(
            "from the next login, since KDE's application database could not be rebuilt: \
             `kbuildsycoca6` failed (exit status: 1): no database here\n"
        ),
        "{stderr}"
    );
}

#[test]
fn install_desktop_fails_when_systemctl_fails_and_says_why() {
    let sandbox = Sandbox::new("failing-systemctl");
    sandbox.fake_program("systemctl", "echo 'no user manager' >&2\nexit 1");
    sandbox.fake_program("kbuildsycoca6", "exit 0");

    let output = sandbox.install_desktop();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.ends_with(
            "`systemctl --user enable copper-dictate.service` failed (exit status: 1): no user manager\n"
        ),
        "{stderr}"
    );
}

#[test]
fn install_desktop_fails_when_the_daemon_is_not_active_after_its_start_and_names_the_journal() {
    let sandbox = Sandbox::new("inactive-unit");
    sandbox.fake_program(
        "systemctl",
        "if [ \"$2\" = is-active ]; then echo failed; exit 3; fi",
    );
    sandbox.fake_program("kbuildsycoca6", "exit 0");

    let output = sandbox.install_desktop();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.ends_with(
            ", but the daemon is not running: `journalctl --user -u copper-dictate.service` shows why\n"
        ),
        "{stderr}"
    );
}

#[test]
fn toggle_without_a_runtime_directory_fails_and_says_why() {
    let sandbox = Sandbox::new("no-runtime");

    let output = sandbox
        .command(&["toggle"])
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "copper-dictate: XDG_RUNTIME_DIR is not set to an absolute path, so the daemon's socket has no place\n"
    );
}

#[test]
fn the_daemon_does_not_start_without_a_configuration_and_names_its_path() {
    let sandbox = Sandbox::new("daemon");

    let output = sandbox.run(&["daemon"]);

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    let expected = sandbox.path().join("config/copper-dictate/config.toml");
    assert!(stderr.contains(expected.to_str().unwrap()), "{stderr}");
    assert!(
        !sandbox.path().join("runtime/copper-dictate").exists(),
        "no socket was opened"
    );
}

#[test]
fn the_daemon_does_not_start_with_a_missing_field_and_names_it() {
    let sandbox = Sandbox::new("field");
    let config = sandbox.path().join("config/copper-dictate/config.toml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(&config, "[final]\nmodel = \"whisper-large-v3\"\n").unwrap();

    let output = sandbox.run(&["daemon"]);

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains(config.to_str().unwrap()), "{stderr}");
    assert!(stderr.contains("missing field `endpoint`"), "{stderr}");
}

/// The daemon's stderr up to the line that says where it listens, after which it is stopped.
fn lines_until_listening(daemon: Command) -> Vec<String> {
    let (mut daemon, lines) = start_daemon(daemon);
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    lines
}

/// Starts the daemon and waits until it says where it listens: the daemon, and its stderr
/// up to that line.
fn start_daemon(mut daemon: Command) -> (Child, Vec<String>) {
    let mut daemon = daemon.stderr(Stdio::piped()).spawn().unwrap();
    let mut stderr = BufReader::new(daemon.stderr.take().unwrap());
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        if stderr.read_line(&mut line).unwrap() == 0 {
            break;
        }
        let listening = line.starts_with("copper-dictate: listening at ");
        lines.push(line);
        if listening {
            break;
        }
    }
    (daemon, lines)
}

#[test]
fn cancel_with_no_dictation_fails_and_says_there_is_nothing_to_cancel() {
    let sandbox = Sandbox::new("cancel-nothing");
    sandbox.write_config();
    let (mut daemon, _) = start_daemon(sandbox.command(&["daemon"]));

    let output = sandbox.run(&["cancel"]);

    daemon.kill().unwrap();
    daemon.wait().unwrap();
    assert!(!output.status.success());
    assert_eq!(output.stdout, b"");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "copper-dictate: there is no dictation to cancel\n"
    );
}

#[test]
fn without_a_wayland_session_the_daemon_starts_and_says_once_why_it_cannot_insert() {
    let sandbox = Sandbox::new("no-wayland");
    sandbox.write_config();
    let socket = sandbox.path().join("runtime/copper-dictate/daemon.sock");
    let expected = [
        "copper-dictate: cannot insert at the cursor: no Wayland session (WAYLAND_DISPLAY is not set); the final text reaches only toggle's output\n".to_owned(),
        format!("copper-dictate: listening at {}\n", socket.display()),
    ];

    assert_eq!(
        lines_until_listening(sandbox.command(&["daemon"])),
        expected
    );
    let mut empty_display = sandbox.command(&["daemon"]);
    empty_display.env("WAYLAND_DISPLAY", "");
    assert_eq!(lines_until_listening(empty_display), expected);
}
