use std::process::Command;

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

#[cfg(feature = "desktop")]
mod desktop {
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Output, Stdio};
    use std::thread;

    /// A fake `systemctl` that succeeds and reports no restarts.
    const SYSTEMCTL_OK: &str = "if [ \"$2\" = show ]; then echo 0; fi";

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

        /// Writes a configuration whose final server is unreachable, plus `extra`.
        fn write_config(&self, extra: &str) -> PathBuf {
            let config = self.path().join("config/copper-dictate/config.toml");
            fs::create_dir_all(config.parent().unwrap()).unwrap();
            fs::write(
                &config,
                format!(
                    "[final]\nendpoint = \"http://127.0.0.1:9/v1/audio/transcriptions\"\nmodel = \"m\"\n{extra}"
                ),
            )
            .unwrap();
            config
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
    fn toggle_without_a_running_daemon_fails_and_says_so() {
        let sandbox = Sandbox::new("toggle");

        let output = sandbox.run(&["toggle"]);

        assert!(!output.status.success());
        assert_eq!(output.stdout, b"");
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(stderr.contains("the daemon is not running"), "{stderr}");
    }

    #[test]
    fn retry_without_a_running_daemon_fails_and_says_so() {
        let sandbox = Sandbox::new("retry");

        let output = sandbox.run(&["retry"]);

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
                &format!(
                    "echo {program} \"$@\" >> '{}'\n{SYSTEMCTL_OK}",
                    calls.display()
                ),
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
            entry.contains(&format!("\nExec={binary} toggle --no-print\n")),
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
             systemctl --user is-active copper-dictate.service\n\
             systemctl --user show -p NRestarts --value copper-dictate.service\n"
        );
    }

    #[test]
    fn install_desktop_without_kbuildsycoca6_succeeds_and_says_the_shortcuts_work_from_the_next_login()
     {
        let sandbox = Sandbox::new("no-sycoca");
        sandbox.fake_program("systemctl", SYSTEMCTL_OK);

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
        sandbox.fake_program("systemctl", SYSTEMCTL_OK);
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

    /// Answers each connection at the sandbox's socket with the next answer, after reading its request;
    /// ends with the requests it read.
    fn fake_daemon(
        sandbox: &Sandbox,
        answers: &'static [&'static str],
    ) -> thread::JoinHandle<Vec<String>> {
        let socket = sandbox.path().join("runtime/copper-dictate/daemon.sock");
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(&socket).unwrap();
        thread::spawn(move || {
            let mut requests = Vec::new();
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = String::new();
                BufReader::new(&stream).read_line(&mut request).unwrap();
                requests.push(request);
                stream.write_all(answer.as_bytes()).unwrap();
            }
            requests
        })
    }

    #[test]
    fn retry_prints_the_final_text_unless_run_with_no_print() {
        let sandbox = Sandbox::new("retry-print");
        let daemon = fake_daemon(
            &sandbox,
            &[
                "{\"event\":\"text\",\"text\":\"retried\",\"glitches\":0}\n",
                "{\"event\":\"text\",\"text\":\"retried\",\"glitches\":0}\n",
            ],
        );

        let printed = sandbox.run(&["retry"]);
        let quiet = sandbox.run(&["retry", "--no-print"]);

        assert_eq!(
            daemon.join().unwrap(),
            ["{\"command\":\"retry\"}\n", "{\"command\":\"retry\"}\n"]
        );
        assert!(printed.status.success());
        assert_eq!(printed.stdout, b"retried\n");
        assert!(quiet.status.success());
        assert_eq!(quiet.stdout, b"");
        assert_eq!(quiet.stderr, b"");
    }

    #[test]
    fn the_toggle_shortcut_prints_no_final_text_but_still_its_warnings_and_errors() {
        let sandbox = Sandbox::new("shortcut-toggle");
        sandbox.fake_program("systemctl", SYSTEMCTL_OK);
        sandbox.fake_program("kbuildsycoca6", "exit 0");
        assert!(sandbox.install_desktop().status.success());
        let entry = fs::read_to_string(
            sandbox
                .path()
                .join(".local/share/applications/copper-dictate.desktop"),
        )
        .unwrap();
        let section = entry.split("[Desktop Action toggle]").nth(1).unwrap();
        let exec = section
            .lines()
            .find_map(|line| line.strip_prefix("Exec="))
            .unwrap();
        let arguments: Vec<&str> = exec
            .strip_prefix(env!("CARGO_BIN_EXE_copper-dictate"))
            .unwrap()
            .split_whitespace()
            .collect();
        let daemon = fake_daemon(
            &sandbox,
            &[
                "{\"event\":\"text\",\"text\":\"a dictated secret\",\"glitches\":1}\n",
                "{\"event\":\"error\",\"message\":\"the final server failed\"}\n",
            ],
        );

        let text = sandbox.run(&arguments);
        let error = sandbox.run(&arguments);

        daemon.join().unwrap();
        assert!(text.status.success());
        assert_eq!(text.stdout, b"");
        assert_eq!(
            String::from_utf8(text.stderr).unwrap(),
            "copper-dictate: warning: the microphone glitched once during the recording; parts of \
             the audio may be missing\n"
        );
        assert!(!error.status.success());
        assert_eq!(error.stdout, b"");
        assert_eq!(
            String::from_utf8(error.stderr).unwrap(),
            "copper-dictate: the final server failed\n"
        );
    }

    #[test]
    fn install_desktop_names_a_daemon_the_unit_did_not_start_that_holds_the_socket() {
        let sandbox = Sandbox::new("foreign-daemon");
        let socket = sandbox.path().join("runtime/copper-dictate/daemon.sock");
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let _daemon = UnixListener::bind(&socket).unwrap();
        sandbox.fake_program(
            "systemctl",
            "if [ \"$2\" = is-active ]; then echo failed; exit 3; fi",
        );
        sandbox.fake_program("kbuildsycoca6", "exit 0");

        let output = sandbox.install_desktop();

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{stderr}");
        assert!(
            stderr.ends_with(&format!(
                ", but the daemon is not running, since a daemon the unit did not start holds the \
                 socket {}: stop that one, then run `systemctl --user restart copper-dictate.service`\n",
                socket.display()
            )),
            "{stderr}"
        );
    }

    #[test]
    fn install_desktop_fails_when_the_unit_restarted_during_the_wait() {
        let sandbox = Sandbox::new("restarted-unit");
        sandbox.fake_program("systemctl", "if [ \"$2\" = show ]; then echo 2; fi");
        sandbox.fake_program("kbuildsycoca6", "exit 0");

        let output = sandbox.install_desktop();

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{stderr}");
        assert!(
            stderr.ends_with(
                ", but the daemon is not running: systemd restarted it during the wait; \
                 `journalctl --user -u copper-dictate.service` shows why\n"
            ),
            "{stderr}"
        );
    }

    #[test]
    fn install_desktop_checks_the_daemon_only_after_the_wait() {
        let sandbox = Sandbox::new("start-wait");
        let stamp = sandbox.path().join("restarted-at");
        sandbox.fake_program(
            "systemctl",
            &format!(
                "case \"$2\" in\n\
                 restart) /usr/bin/date +%s%N > '{stamp}' ;;\n\
                 is-active) read -r restarted < '{stamp}'\n\
                 [ $(( $(/usr/bin/date +%s%N) - restarted )) -ge 900000000 ] || exit 3 ;;\n\
                 show) echo 0 ;;\n\
                 esac",
                stamp = stamp.display()
            ),
        );
        sandbox.fake_program("kbuildsycoca6", "exit 0");

        let output = sandbox.install_desktop();

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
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

    #[test]
    fn a_term_list_over_the_prompt_limit_starts_the_daemon_and_one_line_names_how_many_terms_the_prompt_leaves_out()
     {
        let sandbox = Sandbox::new("prompt");
        let terms: Vec<String> = (0..60).map(|n| format!("Term {n}")).collect();
        sandbox.write_config(&format!("[text]\nterms = {terms:?}\n"));

        let lines = lines_until_listening(sandbox.command(&["daemon"]));

        assert!(
            lines
                .last()
                .is_some_and(|line| line.starts_with("copper-dictate: listening at ")),
            "{lines:?}"
        );
        let left_out: Vec<&String> = lines
            .iter()
            .filter(|line| line.contains("vocabulary prompt"))
            .collect();
        assert_eq!(
            left_out,
            [
                "copper-dictate: the vocabulary prompt leaves out the last 13 of the 60 terms, as Whisper keeps only 223 tokens of a prompt\n"
            ],
            "{lines:?}"
        );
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
        sandbox.write_config("");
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
    fn without_a_session_bus_the_daemon_starts_and_says_it_cannot_show_notifications() {
        let sandbox = Sandbox::new("no-bus");
        sandbox.write_config("");

        let lines = lines_until_listening(sandbox.command(&["daemon"]));

        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(
            lines[1].starts_with(
                "copper-dictate: cannot show desktop notifications: the session bus cannot be reached: "
            ),
            "{lines:?}"
        );
    }

    #[test]
    fn without_a_wayland_session_the_daemon_starts_and_says_once_why_it_cannot_insert() {
        let sandbox = Sandbox::new("no-wayland");
        sandbox.write_config("[notifications]\nenabled = false\n");
        let socket = sandbox.path().join("runtime/copper-dictate/daemon.sock");
        let expected = [
            "copper-dictate: cannot insert at the cursor: no Wayland session (WAYLAND_DISPLAY is not set or empty); the final text reaches only the output of a toggle or retry run without --no-print\n".to_owned(),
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

    #[test]
    fn a_kept_recording_the_daemon_cannot_read_at_start_is_named_in_one_log_line_with_the_reason() {
        let sandbox = Sandbox::new("unreadable-kept");
        sandbox.write_config("[notifications]\nenabled = false\n");
        let kept = sandbox
            .path()
            .join(".local/state/copper-dictate/failed-recording.wav");
        fs::create_dir_all(kept.parent().unwrap()).unwrap();
        fs::write(&kept, b"no recording").unwrap();

        let lines = lines_until_listening(sandbox.command(&["daemon"]));

        let expected = format!(
            "copper-dictate: no retry offered at start: the kept recording {} is not a recording copper-dictate wrote\n",
            kept.display()
        );
        assert_eq!(
            lines
                .iter()
                .filter(|line| line.contains("kept recording"))
                .count(),
            1,
            "{lines:?}"
        );
        assert!(lines.contains(&expected), "{lines:?}");
    }
}
