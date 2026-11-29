use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use thiserror::Error;

use crate::daemon::{client, protocol};
use crate::log;
use crate::platform::{autostart, shortcuts};
use crate::session::BoxError;
use crate::xdg::{self, Env};

#[derive(Debug, Error)]
enum InstallError {
    #[error("the binary's path {0} is not absolute")]
    RelativeBinary(PathBuf),
    #[error(
        "the binary's path {0} is not UTF-8 without control characters, which a desktop entry needs"
    )]
    UnwritableBinary(PathBuf),
    #[error(
        "neither XDG_DATA_HOME nor HOME is set to an absolute path, so the desktop entry has no place"
    )]
    NoDataHome,
    #[error(
        "neither XDG_CONFIG_HOME nor HOME is set to an absolute path, so the unit has no place"
    )]
    NoConfigHome,
    #[error("cannot write {path}: {source}")]
    Write { path: PathBuf, source: io::Error },
    #[error("cannot enable the unit {unit}: {source}")]
    Enable { unit: PathBuf, source: BoxError },
    #[error("cannot start the unit {unit}: {source}")]
    Start { unit: PathBuf, source: BoxError },
}

/// The programs `install-desktop` runs in the user's session; tests replace them.
pub(crate) trait SetupPrograms {
    fn enable(&self, unit: &str) -> Result<(), BoxError>;
    fn restart(&self, unit: &str) -> Result<(), BoxError>;
    fn rebuild_application_database(&self) -> Result<(), BoxError>;
    fn wait_for_start(&self);
    fn is_active(&self, unit: &str) -> Result<bool, BoxError>;
    fn restarts(&self, unit: &str) -> Result<u32, BoxError>;
}

pub(crate) struct SystemPrograms;

impl SetupPrograms for SystemPrograms {
    fn enable(&self, unit: &str) -> Result<(), BoxError> {
        run("systemctl", &["--user", "enable", unit]).map(drop)
    }

    fn restart(&self, unit: &str) -> Result<(), BoxError> {
        run("systemctl", &["--user", "restart", unit]).map(drop)
    }

    fn rebuild_application_database(&self) -> Result<(), BoxError> {
        run("kbuildsycoca6", &[]).map(drop)
    }

    fn wait_for_start(&self) {
        thread::sleep(autostart::START_WAIT);
    }

    fn is_active(&self, unit: &str) -> Result<bool, BoxError> {
        Ok(output("systemctl", &["--user", "is-active", unit])?
            .status
            .success())
    }

    fn restarts(&self, unit: &str) -> Result<u32, BoxError> {
        let restarts = run(
            "systemctl",
            &["--user", "show", "-p", "NRestarts", "--value", unit],
        )?;
        let restarts = restarts.trim();
        Ok(restarts.parse().map_err(|error| {
            format!("cannot read the unit's restart count from {restarts:?}: {error}")
        })?)
    }
}

/// The program's stdout once it succeeded.
fn run(program: &str, args: &[&str]) -> Result<String, BoxError> {
    let output = output(program, args)?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let command = format!("{program} {}", args.join(" "));
    Err(format!(
        "`{}` failed ({}): {}",
        command.trim_end(),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
    .into())
}

fn output(program: &str, args: &[&str]) -> Result<std::process::Output, BoxError> {
    Ok(Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("cannot run {program}: {error}"))?)
}

struct Files<'a> {
    program: &'a str,
    entry: PathBuf,
    unit: PathBuf,
}

/// False when a step before the rebuild fails or the daemon is not seen running after its start.
pub(crate) fn install_desktop(
    env: Env<'_>,
    binary: &Path,
    programs: &dyn SetupPrograms,
    err: &mut dyn Write,
) -> bool {
    let written = files(env, binary).and_then(|files| {
        write_files(&files, err)?;
        Ok(files)
    });
    let written = match written {
        Ok(written) => written,
        Err(error) => {
            let _ = log::write(err, error);
            return false;
        }
    };
    if let Err(error) = start(programs, &written.unit) {
        let _ = log::write(err, error);
        return false;
    }
    let shortcuts = format!(
        "they default to {} to start and stop a dictation and {} to cancel it",
        shortcuts::TOGGLE_SHORTCUT,
        shortcuts::CANCEL_SHORTCUT,
    );
    let _ = match programs.rebuild_application_database() {
        Ok(()) => log::write(
            err,
            format_args!(
                "wrote the shortcuts to {} and rebuilt KDE's application database: {shortcuts}",
                written.entry.display(),
            ),
        ),
        Err(error) => log::write(
            err,
            format_args!(
                "wrote the shortcuts to {}: {shortcuts}, and work from the next login, since \
                 KDE's application database could not be rebuilt: {error}",
                written.entry.display(),
            ),
        ),
    };
    programs.wait_for_start();
    check_daemon(env, programs, &written.unit, err)
}

fn check_daemon(
    env: Env<'_>,
    programs: &dyn SetupPrograms,
    unit: &Path,
    err: &mut dyn Write,
) -> bool {
    let written = unit.display();
    let journal = format!("`journalctl --user -u {}` shows why", autostart::UNIT);
    let state = state(programs);
    let holder = match state {
        Ok(State::Inactive | State::Restarted) => protocol::socket_path(env)
            .ok()
            .filter(|socket| client::listens(socket)),
        Ok(State::Runs) | Err(_) => None,
    };
    let (runs, message) = match (state, holder) {
        (_, Some(socket)) => (
            false,
            format!(
                "wrote, enabled and started {written}, but the daemon is not running, since a \
                 daemon the unit did not start holds the socket {}: stop that one, then run \
                 `systemctl --user restart {}`",
                socket.display(),
                autostart::UNIT,
            ),
        ),
        (Ok(State::Runs), None) => (
            true,
            format!(
                "wrote, enabled and started {written}: the daemon runs and starts with every \
                 desktop session"
            ),
        ),
        (Ok(State::Inactive), None) => (
            false,
            format!(
                "wrote, enabled and started {written}, but the daemon is not running: {journal}"
            ),
        ),
        (Ok(State::Restarted), None) => (
            false,
            format!(
                "wrote, enabled and started {written}, but the daemon is not running: systemd \
                 restarted it during the wait; {journal}"
            ),
        ),
        (Err(error), None) => (
            false,
            format!(
                "wrote, enabled and started {written}, but cannot check that the daemon runs: \
                 {error}; {journal} if it does not"
            ),
        ),
    };
    let _ = log::write(err, message);
    runs
}

enum State {
    Runs,
    Inactive,
    Restarted,
}

fn state(programs: &dyn SetupPrograms) -> Result<State, BoxError> {
    if !programs.is_active(autostart::UNIT)? {
        return Ok(State::Inactive);
    }
    if programs.restarts(autostart::UNIT)? > 0 {
        return Ok(State::Restarted);
    }
    Ok(State::Runs)
}

fn files<'a>(env: Env<'_>, binary: &'a Path) -> Result<Files<'a>, InstallError> {
    if !binary.is_absolute() {
        return Err(InstallError::RelativeBinary(binary.to_owned()));
    }
    let program = binary
        .to_str()
        .filter(|path| !path.contains(char::is_control))
        .ok_or_else(|| InstallError::UnwritableBinary(binary.to_owned()))?;
    let entry =
        shortcuts::desktop_entry_path(&xdg::data_home(env).ok_or(InstallError::NoDataHome)?);
    let unit = autostart::unit_path(&xdg::config_home(env).ok_or(InstallError::NoConfigHome)?);
    Ok(Files {
        program,
        entry,
        unit,
    })
}

fn write_files(files: &Files<'_>, err: &mut dyn Write) -> Result<(), InstallError> {
    let path_changed = fs::read_to_string(&files.entry)
        .is_ok_and(|previous| !shortcuts::runs(&previous, files.program));
    write_file(&files.entry, &shortcuts::desktop_entry(files.program))?;
    if path_changed {
        let _ = log::write(
            err,
            format_args!(
                "the shortcuts run {} from the next login, since KDE's shortcut service keeps \
                 the entry it already knows until then",
                files.program,
            ),
        );
    }
    write_file(&files.unit, &autostart::unit(files.program))
}

fn start(programs: &dyn SetupPrograms, unit: &Path) -> Result<(), InstallError> {
    programs
        .enable(autostart::UNIT)
        .map_err(|source| InstallError::Enable {
            unit: unit.to_owned(),
            source,
        })?;
    programs
        .restart(autostart::UNIT)
        .map_err(|source| InstallError::Start {
            unit: unit.to_owned(),
            source,
        })
}

fn write_file(path: &Path, content: &str) -> Result<(), InstallError> {
    let io_error = |source| InstallError::Write {
        path: path.to_owned(),
        source,
    };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(io_error)?;
    }
    fs::write(path, content).map_err(io_error)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};

    use super::{SetupPrograms, install_desktop};
    use crate::daemon::protocol;
    use crate::session::BoxError;
    use crate::test_support::TempDir;

    const BINARY: &str = "/opt/copper-dictate/bin/copper-dictate";

    #[derive(Default)]
    struct FakePrograms {
        calls: RefCell<Vec<String>>,
        /// Per rebuild, whether `entry` was on disk by then.
        rebuilds: RefCell<Vec<bool>>,
        entry: Option<PathBuf>,
        enable_failure: Option<&'static str>,
        restart_failure: Option<&'static str>,
        rebuild_failure: Option<&'static str>,
        inactive: bool,
        is_active_failure: Option<&'static str>,
        restarts: u32,
        restarts_failure: Option<&'static str>,
    }

    impl FakePrograms {
        fn call(&self, call: String, failure: Option<&'static str>) -> Result<(), BoxError> {
            self.calls.borrow_mut().push(call);
            failure.map_or(Ok(()), |failure| Err(failure.into()))
        }
    }

    impl SetupPrograms for FakePrograms {
        fn enable(&self, unit: &str) -> Result<(), BoxError> {
            self.call(format!("enable {unit}"), self.enable_failure)
        }

        fn restart(&self, unit: &str) -> Result<(), BoxError> {
            self.call(format!("restart {unit}"), self.restart_failure)
        }

        fn rebuild_application_database(&self) -> Result<(), BoxError> {
            self.rebuilds
                .borrow_mut()
                .push(self.entry.as_ref().is_some_and(|entry| entry.is_file()));
            self.call("rebuild".to_owned(), self.rebuild_failure)
        }

        fn wait_for_start(&self) {
            self.calls.borrow_mut().push("wait".to_owned());
        }

        fn is_active(&self, unit: &str) -> Result<bool, BoxError> {
            self.call(format!("is-active {unit}"), self.is_active_failure)?;
            Ok(!self.inactive)
        }

        fn restarts(&self, unit: &str) -> Result<u32, BoxError> {
            self.call(format!("restarts {unit}"), self.restarts_failure)?;
            Ok(self.restarts)
        }
    }

    /// Runs `install-desktop` with the variables given: (succeeded, stderr).
    fn install(vars: &[(&str, &Path)], binary: &Path, programs: &FakePrograms) -> (bool, String) {
        let env = |name: &str| {
            vars.iter()
                .find(|(var, _)| *var == name)
                .map(|(_, value)| OsString::from(value))
        };
        let mut err = Vec::new();
        let succeeded = install_desktop(&env, binary, programs, &mut err);
        (succeeded, String::from_utf8(err).unwrap())
    }

    fn value<'a>(file: &'a str, section: &str, key: &str) -> Option<&'a str> {
        let header = format!("[{section}]");
        file.lines()
            .skip_while(|line| *line != header)
            .skip(1)
            .take_while(|line| !line.starts_with('['))
            .find_map(|line| line.strip_prefix(key)?.strip_prefix('='))
    }

    #[test]
    fn both_files_name_the_binarys_absolute_path_and_the_entry_holds_both_shortcuts() {
        let home = TempDir::new();
        let data = home.path().join("data");
        let config = home.path().join("config");

        let (succeeded, err) = install(
            &[("XDG_DATA_HOME", &data), ("XDG_CONFIG_HOME", &config)],
            Path::new(BINARY),
            &FakePrograms::default(),
        );

        assert!(succeeded, "{err}");
        let entry = fs::read_to_string(data.join("applications/copper-dictate.desktop")).unwrap();
        assert_eq!(value(&entry, "Desktop Entry", "Type"), Some("Application"));
        assert_eq!(
            value(&entry, "Desktop Entry", "Exec"),
            Some(format!("{BINARY} toggle --no-print").as_str())
        );
        assert_eq!(
            value(&entry, "Desktop Entry", "Actions"),
            Some("toggle;cancel;")
        );
        assert_eq!(
            value(&entry, "Desktop Entry", "X-KDE-GlobalShortcutType"),
            Some("Service")
        );
        assert_eq!(value(&entry, "Desktop Entry", "NoDisplay"), Some("true"));
        assert_eq!(
            value(&entry, "Desktop Action toggle", "Exec"),
            Some(format!("{BINARY} toggle --no-print").as_str())
        );
        assert_eq!(
            value(&entry, "Desktop Action toggle", "X-KDE-Shortcuts"),
            Some("Meta+H")
        );
        assert_eq!(
            value(&entry, "Desktop Action cancel", "Exec"),
            Some(format!("{BINARY} cancel").as_str())
        );
        assert_eq!(
            value(&entry, "Desktop Action cancel", "X-KDE-Shortcuts"),
            Some("Meta+Shift+H")
        );
        let unit = fs::read_to_string(config.join("systemd/user/copper-dictate.service")).unwrap();
        assert_eq!(
            value(&unit, "Service", "ExecStart"),
            Some(format!("{BINARY} daemon").as_str())
        );
        assert_eq!(value(&unit, "Service", "Type"), Some("exec"));
        assert_eq!(value(&unit, "Service", "Restart"), Some("on-failure"));
        assert_eq!(
            value(&unit, "Unit", "PartOf"),
            Some("graphical-session.target")
        );
        assert_eq!(
            value(&unit, "Unit", "After"),
            Some("graphical-session.target")
        );
        assert_eq!(
            value(&unit, "Install", "WantedBy"),
            Some("graphical-session.target")
        );
    }

    #[test]
    fn the_unit_is_enabled_and_restarted_the_database_rebuilt_once_the_entry_is_written_and_the_daemon_checked_after_a_wait()
     {
        let home = TempDir::new();
        let programs = FakePrograms {
            entry: Some(
                home.path()
                    .join(".local/share/applications/copper-dictate.desktop"),
            ),
            ..FakePrograms::default()
        };

        let (succeeded, err) = install(&[("HOME", home.path())], Path::new(BINARY), &programs);

        assert!(succeeded, "{err}");
        assert_eq!(
            *programs.calls.borrow(),
            [
                "enable copper-dictate.service",
                "restart copper-dictate.service",
                "rebuild",
                "wait",
                "is-active copper-dictate.service",
                "restarts copper-dictate.service",
            ]
        );
        assert_eq!(*programs.rebuilds.borrow(), [true]);
    }

    #[test]
    fn without_the_xdg_variables_both_files_go_below_home() {
        let home = TempDir::new();
        let programs = FakePrograms::default();

        let (succeeded, err) = install(&[("HOME", home.path())], Path::new(BINARY), &programs);

        assert!(succeeded, "{err}");
        assert!(
            home.path()
                .join(".local/share/applications/copper-dictate.desktop")
                .is_file()
        );
        assert!(
            home.path()
                .join(".config/systemd/user/copper-dictate.service")
                .is_file()
        );
    }

    #[test]
    fn a_second_run_names_the_new_binary_in_both_files() {
        let home = TempDir::new();
        let programs = FakePrograms::default();
        install(
            &[("HOME", home.path())],
            Path::new("/old/copper-dictate"),
            &programs,
        );

        install(&[("HOME", home.path())], Path::new(BINARY), &programs);

        let entry = fs::read_to_string(
            home.path()
                .join(".local/share/applications/copper-dictate.desktop"),
        )
        .unwrap();
        let unit = fs::read_to_string(
            home.path()
                .join(".config/systemd/user/copper-dictate.service"),
        )
        .unwrap();
        assert!(!entry.contains("/old/") && !unit.contains("/old/"));
        assert_eq!(
            value(&unit, "Service", "ExecStart"),
            Some(format!("{BINARY} daemon").as_str())
        );
    }

    #[test]
    fn a_second_run_restarts_the_daemon_again() {
        let home = TempDir::new();
        let programs = FakePrograms::default();

        for _ in 0..2 {
            let (succeeded, err) = install(&[("HOME", home.path())], Path::new(BINARY), &programs);
            assert!(succeeded, "{err}");
        }

        let restarts = programs
            .calls
            .borrow()
            .iter()
            .filter(|call| call.starts_with("restart "))
            .count();
        assert_eq!(restarts, 2);
    }

    #[test]
    fn a_second_run_with_a_moved_binary_says_the_shortcuts_run_it_from_the_next_login() {
        let home = TempDir::new();
        let programs = FakePrograms::default();
        install(
            &[("HOME", home.path())],
            Path::new("/old/copper-dictate"),
            &programs,
        );

        let (succeeded, err) = install(&[("HOME", home.path())], Path::new(BINARY), &programs);

        assert!(succeeded, "{err}");
        let lines: Vec<&str> = err.lines().collect();
        assert_eq!(lines.len(), 3, "{err}");
        assert_eq!(
            lines[0],
            format!(
                "copper-dictate: the shortcuts run {BINARY} from the next login, since KDE's \
                 shortcut service keeps the entry it already knows until then"
            )
        );
    }

    #[test]
    fn a_run_with_a_moved_binary_that_cannot_restart_the_unit_still_says_the_shortcuts_run_it_from_the_next_login()
     {
        let home = TempDir::new();
        install(
            &[("HOME", home.path())],
            Path::new("/old/copper-dictate"),
            &FakePrograms::default(),
        );
        let programs = FakePrograms {
            restart_failure: Some("unit failed to start"),
            ..FakePrograms::default()
        };

        let (succeeded, err) = install(&[("HOME", home.path())], Path::new(BINARY), &programs);

        assert!(!succeeded);
        assert!(
            err.contains(&format!("the shortcuts run {BINARY} from the next login")),
            "{err}"
        );
    }

    #[test]
    fn a_run_with_a_moved_binary_that_cannot_write_the_unit_still_says_the_shortcuts_run_it_from_the_next_login()
     {
        let home = TempDir::new();
        let data = home.path().join("data");
        let not_a_directory = home.path().join("config");
        fs::write(&not_a_directory, "").unwrap();
        install(
            &[("XDG_DATA_HOME", &data), ("HOME", home.path())],
            Path::new("/old/copper-dictate"),
            &FakePrograms::default(),
        );

        let (succeeded, err) = install(
            &[
                ("XDG_DATA_HOME", &data),
                ("XDG_CONFIG_HOME", &not_a_directory),
            ],
            Path::new(BINARY),
            &FakePrograms::default(),
        );

        assert!(!succeeded);
        let lines: Vec<&str> = err.lines().collect();
        assert_eq!(lines.len(), 2, "{err}");
        assert!(
            lines[0].contains(&format!("the shortcuts run {BINARY} from the next login")),
            "{err}"
        );
        assert!(
            lines[1].starts_with("copper-dictate: cannot write "),
            "{err}"
        );
    }

    #[test]
    fn a_second_run_with_the_same_binary_says_nothing_of_the_next_login() {
        let home = TempDir::new();
        let programs = FakePrograms::default();
        install(&[("HOME", home.path())], Path::new(BINARY), &programs);

        let (succeeded, err) = install(&[("HOME", home.path())], Path::new(BINARY), &programs);

        assert!(succeeded, "{err}");
        assert!(!err.contains("next login"), "{err}");
    }

    #[test]
    fn a_second_run_with_the_same_binary_in_a_path_that_needs_quoting_says_nothing_of_the_next_login()
     {
        let home = TempDir::new();
        let programs = FakePrograms::default();
        let binary = Path::new("/opt/my apps/copper-dictate");
        install(&[("HOME", home.path())], binary, &programs);

        let (succeeded, err) = install(&[("HOME", home.path())], binary, &programs);

        assert!(succeeded, "{err}");
        assert!(!err.contains("next login"), "{err}");
    }

    #[test]
    fn the_run_says_what_it_wrote_and_that_the_daemon_runs_and_the_shortcuts_are_bound() {
        let home = TempDir::new();
        let data = home.path().join("data");
        let config = home.path().join("config");

        let (_, err) = install(
            &[("XDG_DATA_HOME", &data), ("XDG_CONFIG_HOME", &config)],
            Path::new(BINARY),
            &FakePrograms::default(),
        );

        assert_eq!(
            err,
            format!(
                "copper-dictate: wrote the shortcuts to {} and rebuilt KDE's application database: \
                 they default to Meta+H to start and stop a dictation and Meta+Shift+H to cancel it\n\
                 copper-dictate: wrote, enabled and started {}: the daemon runs and starts with \
                 every desktop session\n",
                data.join("applications/copper-dictate.desktop").display(),
                config.join("systemd/user/copper-dictate.service").display(),
            )
        );
    }

    #[test]
    fn without_the_rebuild_the_run_succeeds_and_says_the_shortcuts_work_from_the_next_login() {
        let home = TempDir::new();
        let programs = FakePrograms {
            rebuild_failure: Some("cannot run kbuildsycoca6: not found"),
            ..FakePrograms::default()
        };

        let (succeeded, err) = install(&[("HOME", home.path())], Path::new(BINARY), &programs);

        assert!(succeeded, "{err}");
        let lines: Vec<&str> = err.lines().collect();
        assert_eq!(lines.len(), 2, "{err}");
        assert!(
            lines[0].ends_with(
                ": they default to Meta+H to start and stop a dictation and Meta+Shift+H to cancel it, \
                 and work from the next login, since KDE's application database could not be rebuilt: \
                 cannot run kbuildsycoca6: not found"
            ),
            "{err}"
        );
        assert!(
            lines[1].starts_with("copper-dictate: wrote, enabled and started "),
            "{err}"
        );
        assert_eq!(
            programs.calls.borrow().last().map(String::as_str),
            Some("restarts copper-dictate.service")
        );
    }

    #[test]
    fn a_unit_that_cannot_be_enabled_fails_the_run_before_its_start_and_says_why() {
        let home = TempDir::new();
        let programs = FakePrograms {
            enable_failure: Some("no user manager"),
            ..FakePrograms::default()
        };

        let (succeeded, err) = install(&[("HOME", home.path())], Path::new(BINARY), &programs);

        assert!(!succeeded);
        assert_eq!(
            err,
            format!(
                "copper-dictate: cannot enable the unit {}: no user manager\n",
                home.path()
                    .join(".config/systemd/user/copper-dictate.service")
                    .display()
            )
        );
        assert_eq!(*programs.calls.borrow(), ["enable copper-dictate.service"]);
    }

    #[test]
    fn a_unit_that_cannot_be_restarted_fails_the_run_and_says_why() {
        let home = TempDir::new();
        let programs = FakePrograms {
            restart_failure: Some("unit failed to start"),
            ..FakePrograms::default()
        };

        let (succeeded, err) = install(&[("HOME", home.path())], Path::new(BINARY), &programs);

        assert!(!succeeded);
        assert_eq!(
            err,
            format!(
                "copper-dictate: cannot start the unit {}: unit failed to start\n",
                home.path()
                    .join(".config/systemd/user/copper-dictate.service")
                    .display()
            )
        );
        assert!(programs.rebuilds.borrow().is_empty());
    }

    #[test]
    fn a_daemon_not_running_after_the_wait_fails_the_run_and_names_the_journal() {
        let home = TempDir::new();
        let programs = FakePrograms {
            inactive: true,
            ..FakePrograms::default()
        };

        let (succeeded, err) = install(&[("HOME", home.path())], Path::new(BINARY), &programs);

        assert!(!succeeded);
        assert!(!err.contains(": the daemon runs"), "{err}");
        assert_eq!(
            err.lines().last(),
            Some(
                format!(
                    "copper-dictate: wrote, enabled and started {}, but the daemon is not running: \
                     `journalctl --user -u copper-dictate.service` shows why",
                    home.path()
                        .join(".config/systemd/user/copper-dictate.service")
                        .display()
                )
                .as_str()
            )
        );
    }

    fn foreign_daemon(runtime: &Path) -> (UnixListener, PathBuf) {
        let socket = protocol::socket_path(&|name: &str| {
            (name == "XDG_RUNTIME_DIR").then(|| OsString::from(runtime))
        })
        .unwrap();
        fs::create_dir_all(socket.parent().unwrap()).unwrap();
        (UnixListener::bind(&socket).unwrap(), socket)
    }

    fn hand_over(home: &Path, socket: &Path) -> String {
        format!(
            "copper-dictate: wrote, enabled and started {}, but the daemon is not running, \
             since a daemon the unit did not start holds the socket {}: stop that one, \
             then run `systemctl --user restart copper-dictate.service`",
            home.join(".config/systemd/user/copper-dictate.service")
                .display(),
            socket.display(),
        )
    }

    #[test]
    fn a_daemon_the_unit_did_not_start_holding_the_socket_is_named_with_how_to_hand_over() {
        let home = TempDir::new();
        let runtime = home.path().join("runtime");
        let (_daemon, socket) = foreign_daemon(&runtime);
        let programs = FakePrograms {
            inactive: true,
            ..FakePrograms::default()
        };

        let (succeeded, err) = install(
            &[("HOME", home.path()), ("XDG_RUNTIME_DIR", &runtime)],
            Path::new(BINARY),
            &programs,
        );

        assert!(!succeeded);
        assert_eq!(
            err.lines().last(),
            Some(hand_over(home.path(), &socket).as_str())
        );
    }

    #[test]
    fn a_unit_restarting_during_the_wait_while_a_daemon_it_did_not_start_holds_the_socket_names_that_one()
     {
        let home = TempDir::new();
        let runtime = home.path().join("runtime");
        let (_daemon, socket) = foreign_daemon(&runtime);
        let programs = FakePrograms {
            restarts: 1,
            ..FakePrograms::default()
        };

        let (succeeded, err) = install(
            &[("HOME", home.path()), ("XDG_RUNTIME_DIR", &runtime)],
            Path::new(BINARY),
            &programs,
        );

        assert!(!succeeded);
        assert_eq!(
            err.lines().last(),
            Some(hand_over(home.path(), &socket).as_str())
        );
    }

    #[test]
    fn a_unit_that_restarted_during_the_wait_fails_the_run_as_not_running_and_names_the_journal() {
        let home = TempDir::new();
        let programs = FakePrograms {
            restarts: 1,
            ..FakePrograms::default()
        };

        let (succeeded, err) = install(&[("HOME", home.path())], Path::new(BINARY), &programs);

        assert!(!succeeded);
        assert!(!err.contains(": the daemon runs"), "{err}");
        assert_eq!(
            err.lines().last(),
            Some(
                format!(
                    "copper-dictate: wrote, enabled and started {}, but the daemon is not running: \
                     systemd restarted it during the wait; \
                     `journalctl --user -u copper-dictate.service` shows why",
                    home.path()
                        .join(".config/systemd/user/copper-dictate.service")
                        .display()
                )
                .as_str()
            )
        );
    }

    #[test]
    fn a_unit_whose_restarts_cannot_be_read_fails_the_run_and_names_the_journal() {
        let home = TempDir::new();
        let programs = FakePrograms {
            restarts_failure: Some("cannot run systemctl: not found"),
            ..FakePrograms::default()
        };

        let (succeeded, err) = install(&[("HOME", home.path())], Path::new(BINARY), &programs);

        assert!(!succeeded);
        assert!(
            err.lines().last().is_some_and(|line| line.ends_with(
                ", but cannot check that the daemon runs: cannot run systemctl: not found; \
                 `journalctl --user -u copper-dictate.service` shows why if it does not"
            )),
            "{err}"
        );
    }

    #[test]
    fn a_daemon_whose_state_cannot_be_checked_fails_the_run_and_names_the_journal() {
        let home = TempDir::new();
        let programs = FakePrograms {
            is_active_failure: Some("cannot run systemctl: not found"),
            ..FakePrograms::default()
        };

        let (succeeded, err) = install(&[("HOME", home.path())], Path::new(BINARY), &programs);

        assert!(!succeeded);
        assert!(!err.contains(": the daemon runs"), "{err}");
        assert_eq!(
            err.lines().last(),
            Some(
                format!(
                    "copper-dictate: wrote, enabled and started {}, but cannot check that the \
                     daemon runs: cannot run systemctl: not found; \
                     `journalctl --user -u copper-dictate.service` shows why if it does not",
                    home.path()
                        .join(".config/systemd/user/copper-dictate.service")
                        .display()
                )
                .as_str()
            )
        );
    }

    #[test]
    fn without_a_home_nothing_is_written_started_or_rebuilt() {
        let programs = FakePrograms::default();

        let (succeeded, err) = install(&[], Path::new(BINARY), &programs);

        assert!(!succeeded);
        assert_eq!(
            err,
            "copper-dictate: neither XDG_DATA_HOME nor HOME is set to an absolute path, so the desktop entry has no place\n"
        );
        assert!(programs.calls.borrow().is_empty());
        assert!(programs.rebuilds.borrow().is_empty());
    }

    #[test]
    fn a_binary_path_a_desktop_entry_cannot_hold_is_refused() {
        let home = TempDir::new();
        let programs = FakePrograms::default();
        let not_utf8 = PathBuf::from(OsStr::from_bytes(b"/opt/\xff/copper-dictate"));

        for binary in [
            Path::new("copper-dictate"),
            Path::new("/opt/line\nbreak/copper-dictate"),
            &not_utf8,
        ] {
            let (succeeded, err) = install(&[("HOME", home.path())], binary, &programs);

            assert!(!succeeded, "{binary:?}");
            assert!(
                err.starts_with("copper-dictate: the binary's path "),
                "{err}"
            );
        }
        assert!(!home.path().join(".local").exists());
        assert!(programs.calls.borrow().is_empty());
        assert!(programs.rebuilds.borrow().is_empty());
    }

    #[test]
    fn a_binary_path_with_a_space_is_quoted_in_both_files() {
        let home = TempDir::new();

        install(
            &[("HOME", home.path())],
            Path::new("/opt/my apps/copper-dictate"),
            &FakePrograms::default(),
        );

        let entry = fs::read_to_string(
            home.path()
                .join(".local/share/applications/copper-dictate.desktop"),
        )
        .unwrap();
        let unit = fs::read_to_string(
            home.path()
                .join(".config/systemd/user/copper-dictate.service"),
        )
        .unwrap();
        assert_eq!(
            value(&entry, "Desktop Action cancel", "Exec"),
            Some(r#""/opt/my apps/copper-dictate" cancel"#)
        );
        assert_eq!(
            value(&unit, "Service", "ExecStart"),
            Some(r#""/opt/my apps/copper-dictate" daemon"#)
        );
    }
}
