mod autostart;
mod contents;
mod data_control;
mod kde;
mod kde_overlay;
mod kde_setup;
mod keyboard;
mod notifications;
mod remote_desktop;
mod shortcuts;

use std::fmt::Display;
use std::io;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::time::Instant;

use rustix::event::{PollFd, Timespec, poll};

use crate::config::InsertionConfig;
use crate::daemon::overlay::OverlayProcess;
use crate::log;
use crate::session::{BoxError, Copying, Insertion, Notifier, Overlay, OverlayEvent};
use crate::xdg::Env;

pub(crate) use autostart::UNIT;
pub(crate) use kde_overlay::run as run_overlay;
pub(crate) use kde_setup::{SystemPrograms, install_desktop};
pub(crate) use notifications::start as notifications;

pub(crate) const PRINTING_OUTPUT: &str = "the output of a toggle or retry run without --no-print";

/// Where the desktop offers no way to insert: the final text reaches only the output of a
/// `toggle` or `retry` run without `--no-print`, and no copy reaches the clipboard, for the
/// reason it holds.
struct NoInsertion(String);

impl Insertion for NoInsertion {
    fn prepare(&self) {}

    fn insert(&self, _text: String) {}
}

impl Copying for NoInsertion {
    fn copy(&self, _text: String) -> Result<(), String> {
        Err(self.0.clone())
    }
}

/// The insertion and the copy to the clipboard this desktop allows; where there are none, it
/// says why once. Only the check for a Wayland session and the token's path go through `env`:
/// the connections to the compositor and the session bus read the process's environment
/// themselves.
pub(crate) fn insertion(
    env: Env<'_>,
    config: &InsertionConfig,
    notifier: Arc<dyn Notifier>,
) -> (Box<dyn Insertion>, Box<dyn Copying>) {
    let reason = if wayland_session(env) {
        match kde::start(config, remote_desktop::token_path(env), notifier) {
            Ok(paste) => return (Box::new(paste.clone()), Box::new(paste)),
            Err(error) => format!("the insertion does not start: {error}"),
        }
    } else {
        "no Wayland session (WAYLAND_DISPLAY is not set or empty)".to_owned()
    };
    cannot_insert(&reason);
    (
        Box::new(NoInsertion(reason.clone())),
        Box::new(NoInsertion(reason)),
    )
}

struct NoOverlay;

impl Overlay for NoOverlay {
    fn show(&self, _event: OverlayEvent) {}
}

/// The overlay process this desktop runs, `binary` with the `overlay` subcommand; without a
/// Wayland session, which the insertion already names, there is none.
pub(crate) fn overlay(env: Env<'_>, binary: io::Result<std::path::PathBuf>) -> Box<dyn Overlay> {
    if !wayland_session(env) {
        return Box::new(NoOverlay);
    }
    match binary {
        Ok(binary) => Box::new(OverlayProcess::start(move || {
            let mut command = Command::new(&binary);
            command.arg("overlay");
            command
        })),
        Err(error) => {
            log::eprint(format_args!(
                "no overlay: cannot find this binary's path: {error}"
            ));
            Box::new(NoOverlay)
        }
    }
}

fn wayland_session(env: Env<'_>) -> bool {
    env("WAYLAND_DISPLAY").is_some_and(|display| !display.is_empty())
}

fn cannot_insert(reason: impl Display) {
    log::eprint(format_args!(
        "cannot insert at the cursor: {reason}; the final text reaches only {PRINTING_OUTPUT}"
    ));
}

/// Waits until one of the descriptors is ready or the deadline passes, and says whether one
/// is; a wait a signal interrupts ends with none ready.
pub(crate) fn poll_until(fds: &mut [PollFd<'_>], until: Option<Instant>) -> io::Result<bool> {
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

fn output(program: &str, args: &[&str]) -> Result<Output, BoxError> {
    Ok(Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("cannot run {program}: {error}"))?)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::io::{self, Write};
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

    use rustix::event::{PollFd, PollFlags};

    use super::{insertion, overlay, poll_until};
    use crate::config::InsertionConfig;
    use crate::session::OverlayEvent;
    use crate::test_support::{FakeNotifier, TempDir, wait_until};

    #[test]
    fn without_a_wayland_session_a_copy_fails_with_the_reason() {
        let config = InsertionConfig {
            restore_timeout: Duration::from_secs(1),
        };

        let (_insertion, copying) =
            insertion(&|_| None, &config, Arc::new(FakeNotifier::default()));

        assert_eq!(
            copying.copy("text".to_owned()),
            Err("no Wayland session (WAYLAND_DISPLAY is not set or empty)".to_owned())
        );
    }

    fn starter(dir: &TempDir) -> PathBuf {
        let binary = dir.path().join("copper-dictate");
        fs::write(
            &binary,
            "#!/bin/sh\necho \"$1\" > \"$(dirname \"$0\")/started\"\n",
        )
        .unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
        binary
    }

    #[test]
    fn in_a_wayland_session_the_overlay_is_this_binary_run_with_overlay() {
        let dir = TempDir::new();
        let binary = starter(&dir);
        let env = |name: &str| (name == "WAYLAND_DISPLAY").then(|| OsString::from("wayland-0"));

        let _overlay = overlay(&env, Ok(binary));

        wait_until(|| {
            fs::read_to_string(dir.path().join("started")).is_ok_and(|args| args == "overlay\n")
        });
    }

    #[test]
    fn without_a_wayland_session_no_overlay_starts() {
        for display in [None, Some(OsString::new())] {
            let dir = TempDir::new();
            let binary = starter(&dir);
            let env = |name: &str| {
                (name == "WAYLAND_DISPLAY")
                    .then(|| display.clone())
                    .flatten()
            };

            let overlay = overlay(&env, Ok(binary));
            overlay.show(OverlayEvent::Recording);

            thread::sleep(Duration::from_millis(200));
            assert!(!dir.path().join("started").exists(), "{display:?}");
        }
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
