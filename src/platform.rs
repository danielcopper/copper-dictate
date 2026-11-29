mod autostart;
mod contents;
mod data_control;
mod kde;
mod keyboard;
mod remote_desktop;
mod shortcuts;

use std::fmt::Display;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use rustix::event::{PollFd, Timespec, poll};
use thiserror::Error;

use crate::config::InsertionConfig;
use crate::log;
use crate::session::{BoxError, Insertion};
use crate::xdg::{self, Env};

/// Where the desktop offers no way to insert: the final text reaches only `toggle`'s output.
pub(crate) struct NoInsertion;

impl Insertion for NoInsertion {
    fn insert(&self, _text: String) {}
}

/// The insertion this desktop allows; where there is none, it says why once and inserts nowhere.
/// Only the check for a Wayland session and the token's path go through `env`: the connections
/// to the compositor and the session bus read the process's environment themselves.
pub(crate) fn insertion(env: Env<'_>, config: &InsertionConfig) -> Box<dyn Insertion> {
    if env("WAYLAND_DISPLAY").is_none_or(|display| display.is_empty()) {
        cannot_insert("no Wayland session (WAYLAND_DISPLAY is not set)");
        return Box::new(NoInsertion);
    }
    match kde::start(config, remote_desktop::token_path(env)) {
        Ok(paste) => Box::new(paste),
        Err(error) => {
            cannot_insert(format_args!("the insertion does not start: {error}"));
            Box::new(NoInsertion)
        }
    }
}

fn cannot_insert(reason: impl Display) {
    log::eprint(format_args!(
        "cannot insert at the cursor: {reason}; the final text reaches only toggle's output"
    ));
}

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
    #[error("cannot enable and start the unit {unit}: {source}")]
    Enable { unit: PathBuf, source: BoxError },
}

/// The programs `install-desktop` runs in the user's session; tests replace them.
pub(crate) trait SetupPrograms {
    fn enable_and_start(&self, unit: &str) -> Result<(), BoxError>;
    fn rebuild_application_database(&self) -> Result<(), BoxError>;
}

pub(crate) struct SystemPrograms;

impl SetupPrograms for SystemPrograms {
    fn enable_and_start(&self, unit: &str) -> Result<(), BoxError> {
        run("systemctl", &["--user", "enable", "--now", unit])
    }

    fn rebuild_application_database(&self) -> Result<(), BoxError> {
        run("kbuildsycoca6", &[])
    }
}

fn run(program: &str, args: &[&str]) -> Result<(), BoxError> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("cannot run {program}: {error}"))?;
    if output.status.success() {
        return Ok(());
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

/// Writes the desktop entry with the shortcuts and the user unit that starts the daemon with
/// the desktop session, both naming `binary`, enables and starts the unit, and rebuilds KDE's
/// application database so Plasma binds the shortcuts at once; false when a step before the
/// rebuild fails.
pub(crate) fn install_desktop(
    env: Env<'_>,
    binary: &Path,
    programs: &dyn SetupPrograms,
    err: &mut dyn Write,
) -> bool {
    match install(env, binary, programs) {
        Ok((entry, unit)) => {
            let shortcuts = format!(
                "{} starts and stops a dictation, {} cancels it",
                shortcuts::TOGGLE_SHORTCUT,
                shortcuts::CANCEL_SHORTCUT,
            );
            let _ = match programs.rebuild_application_database() {
                Ok(()) => log::write(
                    err,
                    format_args!(
                        "wrote the shortcuts to {} and rebuilt KDE's application database: {shortcuts}",
                        entry.display(),
                    ),
                ),
                Err(error) => log::write(
                    err,
                    format_args!(
                        "wrote the shortcuts to {}: {shortcuts}, from the next login, since KDE's \
                         application database could not be rebuilt: {error}",
                        entry.display(),
                    ),
                ),
            };
            let _ = log::write(
                err,
                format_args!(
                    "wrote, enabled and started {}: the daemon runs now and starts with every \
                     desktop session",
                    unit.display(),
                ),
            );
            true
        }
        Err(error) => {
            let _ = log::write(err, error);
            false
        }
    }
}

fn install(
    env: Env<'_>,
    binary: &Path,
    programs: &dyn SetupPrograms,
) -> Result<(PathBuf, PathBuf), InstallError> {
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
    write_file(&entry, &shortcuts::desktop_entry(program))?;
    write_file(&unit, &autostart::unit(program))?;
    programs
        .enable_and_start(autostart::UNIT)
        .map_err(|source| InstallError::Enable {
            unit: unit.clone(),
            source,
        })?;
    Ok((entry, unit))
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

/// Waits until one of the descriptors is ready or the deadline passes, and says whether one
/// is; a wait a signal interrupts ends with none ready.
fn poll_until(fds: &mut [PollFd<'_>], until: Option<Instant>) -> io::Result<bool> {
    let timeout = until
        .map(|until| Timespec::try_from(until.saturating_duration_since(Instant::now())))
        .transpose()
        .map_err(io::Error::other)?;
    match poll(fds, timeout.as_ref()) {
        Ok(ready) => Ok(ready > 0),
        Err(rustix::io::Errno::INTR) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::io::{self, Write};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use rustix::event::{PollFd, PollFlags};

    use super::{SetupPrograms, install_desktop, poll_until};
    use crate::session::BoxError;
    use crate::test_support::TempDir;

    const BINARY: &str = "/opt/copper-dictate/bin/copper-dictate";

    #[derive(Default)]
    struct FakePrograms {
        started: RefCell<Vec<String>>,
        /// Per rebuild, whether `entry` was on disk by then.
        rebuilds: RefCell<Vec<bool>>,
        entry: Option<PathBuf>,
        start_failure: Option<&'static str>,
        rebuild_failure: Option<&'static str>,
    }

    impl SetupPrograms for FakePrograms {
        fn enable_and_start(&self, unit: &str) -> Result<(), BoxError> {
            if let Some(failure) = self.start_failure {
                return Err(failure.into());
            }
            self.started.borrow_mut().push(unit.to_owned());
            Ok(())
        }

        fn rebuild_application_database(&self) -> Result<(), BoxError> {
            self.rebuilds
                .borrow_mut()
                .push(self.entry.as_ref().is_some_and(|entry| entry.is_file()));
            match self.rebuild_failure {
                Some(failure) => Err(failure.into()),
                None => Ok(()),
            }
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

    /// The value of `key` in the section `[section]` of a desktop entry or a unit.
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
            Some(format!("{BINARY} toggle").as_str())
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
    fn the_unit_is_enabled_and_started_and_the_application_database_rebuilt_once_the_entry_is_written()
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
        assert_eq!(*programs.started.borrow(), ["copper-dictate.service"]);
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
                 Meta+H starts and stops a dictation, Meta+Shift+H cancels it\n\
                 copper-dictate: wrote, enabled and started {}: the daemon runs now and starts with \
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
                ": Meta+H starts and stops a dictation, Meta+Shift+H cancels it, from the next login, \
                 since KDE's application database could not be rebuilt: cannot run kbuildsycoca6: not found"
            ),
            "{err}"
        );
        assert!(
            lines[1].starts_with("copper-dictate: wrote, enabled and started "),
            "{err}"
        );
        assert_eq!(*programs.started.borrow(), ["copper-dictate.service"]);
    }

    #[test]
    fn a_unit_that_cannot_be_enabled_and_started_fails_the_run_and_says_why() {
        let home = TempDir::new();
        let programs = FakePrograms {
            start_failure: Some("no user manager"),
            ..FakePrograms::default()
        };

        let (succeeded, err) = install(&[("HOME", home.path())], Path::new(BINARY), &programs);

        assert!(!succeeded);
        assert_eq!(
            err,
            format!(
                "copper-dictate: cannot enable and start the unit {}: no user manager\n",
                home.path()
                    .join(".config/systemd/user/copper-dictate.service")
                    .display()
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
        assert!(programs.started.borrow().is_empty());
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
        assert!(programs.started.borrow().is_empty());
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

    #[test]
    fn a_wait_ends_at_its_deadline_when_nothing_is_ready() {
        let (reader, _writer) = io::pipe().unwrap();
        let until = Instant::now() + Duration::from_millis(30);

        let ready = poll_until(&mut [PollFd::new(&reader, PollFlags::IN)], Some(until)).unwrap();

        assert!(!ready);
        assert!(Instant::now() >= until);
    }

    #[test]
    fn a_wait_ends_at_once_when_a_descriptor_is_ready() {
        let (reader, mut writer) = io::pipe().unwrap();
        writer.write_all(b"x").unwrap();
        let started = Instant::now();

        let ready = poll_until(&mut [PollFd::new(&reader, PollFlags::IN)], None).unwrap();

        assert!(ready);
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
