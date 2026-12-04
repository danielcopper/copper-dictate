use std::collections::VecDeque;
use std::fmt::Display;
use std::io::{self, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags};

use crate::daemon::protocol::{OverlayMessage, write_message};
use crate::log;
use crate::platform;
use crate::session::{Overlay, OverlayEvent};

/// The events waiting for the overlay beyond which the oldest level gives way to a new event.
const QUEUED: usize = 64;
/// How long a write may wait for room in the overlay's standard input before the overlay counts
/// as gone.
const WRITE_DEADLINE: Duration = Duration::from_secs(2);

pub(crate) struct OverlayProcess {
    shared: Arc<Shared>,
}

type Start = Box<dyn Fn() -> Command + Send>;

struct Shared {
    queue: Mutex<Queue>,
    queued: Condvar,
    err: Mutex<Box<dyn Write + Send>>,
}

#[derive(Default)]
struct Queue {
    events: VecDeque<OverlayEvent>,
    child: Option<Child>,
    closed: bool,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn log(&self, message: impl Display) {
        let mut err = self.err.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = log::write(&mut *err, message);
    }

    /// The next event, or `None` once the daemon's side is gone.
    fn next(&self) -> Option<OverlayEvent> {
        let mut queue = self
            .queued
            .wait_while(self.lock(), |queue| {
                queue.events.is_empty() && !queue.closed
            })
            .unwrap_or_else(PoisonError::into_inner);
        if queue.closed {
            return None;
        }
        queue.events.pop_front()
    }
}

impl OverlayProcess {
    pub(crate) fn start(command: impl Fn() -> Command + Send + 'static) -> Self {
        Self::start_with(command, Box::new(io::stderr()))
    }

    fn start_with(
        command: impl Fn() -> Command + Send + 'static,
        err: Box<dyn Write + Send>,
    ) -> Self {
        let shared = Arc::new(Shared {
            queue: Mutex::default(),
            queued: Condvar::new(),
            err: Mutex::new(err),
        });
        let mut feeder = Feeder {
            shared: Arc::clone(&shared),
            command: Box::new(command),
            input: None,
        };
        feeder.input = feeder.spawn();
        thread::spawn(move || feeder.run());
        Self { shared }
    }
}

impl Overlay for OverlayProcess {
    fn show(&self, event: OverlayEvent) {
        let is_level = |event: &OverlayEvent| matches!(event, OverlayEvent::Level { .. });
        let mut queue = self.shared.lock();
        if queue.events.len() >= QUEUED {
            match queue.events.iter().position(is_level) {
                Some(oldest) => {
                    queue.events.remove(oldest);
                }
                None if is_level(&event) => return,
                None => {}
            }
        }
        queue.events.push_back(event);
        drop(queue);
        self.shared.queued.notify_one();
    }
}

impl Drop for OverlayProcess {
    fn drop(&mut self) {
        let mut queue = self.shared.lock();
        queue.closed = true;
        let child = queue.child.take();
        drop(queue);
        self.shared.queued.notify_one();
        if let Some(child) = child {
            end(child);
        }
    }
}

struct Feeder {
    shared: Arc<Shared>,
    command: Start,
    input: Option<ChildStdin>,
}

impl Feeder {
    fn run(mut self) {
        while let Some(event) = self.shared.next() {
            self.deliver(&event);
        }
    }

    /// Writes the event to the overlay; a dictation's start that finds it gone starts it
    /// again, even when the write is what finds it gone.
    fn deliver(&mut self, event: &OverlayEvent) {
        for _ in 0..2 {
            if self.input.is_none() {
                if *event != OverlayEvent::Recording {
                    return;
                }
                self.input = self.spawn();
            }
            let Some(input) = &mut self.input else {
                return;
            };
            let written = writable(input).and_then(|()| write_message(input, &message(event)));
            match written {
                Ok(()) => return,
                Err(error) => self.gone(&error),
            }
        }
    }

    fn spawn(&self) -> Option<ChildStdin> {
        let mut command = (self.command)();
        command.stdin(Stdio::piped()).stdout(Stdio::null());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                self.shared.log(format_args!(
                    "cannot start the overlay {}: {error}; the next dictation tries again, and a \
                     binary replaced or removed since the daemon started needs a restart of the daemon",
                    command.get_program().display()
                ));
                return None;
            }
        };
        let input = child.stdin.take();
        let mut queue = self.shared.lock();
        if queue.closed {
            drop(queue);
            end(child);
            return None;
        }
        let replaced = queue.child.replace(child);
        drop(queue);
        if let Some(replaced) = replaced {
            end(replaced);
        }
        input
    }

    fn gone(&mut self, error: &io::Error) {
        self.input = None;
        let mut queue = self.shared.lock();
        if queue.closed {
            return;
        }
        let Some(child) = queue.child.take() else {
            return;
        };
        drop(queue);
        let status = end(child);
        self.shared.log(format_args!(
            "the overlay is gone ({status}): {error}; it shows nothing until the next dictation starts it again"
        ));
    }
}

/// Waits until the overlay's standard input has room for a line, which a single writer of lines
/// shorter than `PIPE_BUF` then writes without blocking.
fn writable(input: &ChildStdin) -> io::Result<()> {
    let until = Instant::now() + WRITE_DEADLINE;
    while !platform::poll_until(&mut [PollFd::new(input, PollFlags::OUT)], Some(until))? {
        if Instant::now() >= until {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "a write to it waited {} s, so the daemon ended it",
                    WRITE_DEADLINE.as_secs_f64()
                ),
            ));
        }
    }
    Ok(())
}

fn message(event: &OverlayEvent) -> OverlayMessage {
    match event {
        OverlayEvent::Recording => OverlayMessage::Recording,
        OverlayEvent::Level { dbfs } => OverlayMessage::Level { dbfs: *dbfs },
        OverlayEvent::LiveText { agreed, tentative } => OverlayMessage::LiveText {
            agreed: agreed.clone(),
            tentative: tentative.clone(),
        },
        OverlayEvent::LimitNear { seconds } => OverlayMessage::LimitNear { seconds: *seconds },
        OverlayEvent::AtLimit => OverlayMessage::AtLimit,
        OverlayEvent::Transcribing => OverlayMessage::Transcribing,
        OverlayEvent::Done => OverlayMessage::Done,
        OverlayEvent::Cancelled => OverlayMessage::Cancelled,
        OverlayEvent::Failed => OverlayMessage::Failed,
    }
}

fn end(mut child: Child) -> String {
    let _ = child.kill();
    match child.wait() {
        Ok(status) => status.to_string(),
        Err(error) => format!("its end is unknown: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::{self, Write};
    use std::path::Path;
    use std::process::Command;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{OverlayProcess, QUEUED, WRITE_DEADLINE, message};
    use crate::daemon::protocol::write_message;
    use crate::session::{Overlay, OverlayEvent, SHOWN_LIVE_TEXT};
    use crate::test_support::{TempDir, documented_overlay_lines, every_overlay_event, wait_until};

    fn shell(script: &str, file: &Path) -> impl Fn() -> Command + Send + 'static {
        let script = script.to_owned();
        let file = file.to_owned();
        move || {
            let mut command = Command::new("sh");
            command.arg("-c").arg(&script).arg(&file);
            command
        }
    }

    fn written(file: &Path) -> String {
        fs::read_to_string(file).unwrap_or_default()
    }

    /// One example of every event, as the protocol document lists them.
    #[test]
    fn the_overlay_starts_with_the_daemon_and_gets_each_event_as_a_json_line_in_order() {
        let dir = TempDir::new();
        let file = dir.path().join("events");
        let overlay = OverlayProcess::start(shell("echo started > \"$0\"; cat >> \"$0\"", &file));
        wait_until(|| written(&file) == "started\n");

        for event in [
            OverlayEvent::Recording,
            OverlayEvent::Level { dbfs: -23.5 },
            OverlayEvent::Transcribing,
            OverlayEvent::Done,
        ] {
            overlay.show(event);
        }

        wait_until(|| written(&file).lines().count() == 5);
        assert_eq!(
            written(&file),
            "started\n\
             {\"event\":\"recording\"}\n\
             {\"event\":\"level\",\"dbfs\":-23.5}\n\
             {\"event\":\"transcribing\"}\n\
             {\"event\":\"done\"}\n"
        );
    }

    #[test]
    fn an_overlay_that_died_is_started_again_by_the_next_dictation() {
        let dir = TempDir::new();
        let file = dir.path().join("events");
        let overlay = OverlayProcess::start(shell(
            "echo started >> \"$0\"; read line; echo \"$line\" >> \"$0\"",
            &file,
        ));
        overlay.show(OverlayEvent::Recording);
        wait_until(|| written(&file).lines().count() == 2);
        thread::sleep(Duration::from_millis(200));

        overlay.show(OverlayEvent::Recording);

        wait_until(|| written(&file).lines().count() == 4);
        assert_eq!(
            written(&file),
            "started\n{\"event\":\"recording\"}\nstarted\n{\"event\":\"recording\"}\n"
        );
    }

    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl Log {
        fn lines(&self) -> Vec<String> {
            String::from_utf8(self.0.lock().unwrap().clone())
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect()
        }
    }

    impl Write for Log {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn an_overlay_that_cannot_start_logs_each_try_and_never_blocks_a_dictation() {
        let log = Log::default();
        let overlay = OverlayProcess::start_with(
            || Command::new("/nonexistent/copper-dictate-overlay"),
            Box::new(log.clone()),
        );
        let started = Instant::now();

        for event in every_overlay_event() {
            overlay.show(event);
        }
        overlay.show(OverlayEvent::Recording);

        let shown = started.elapsed();
        assert!(shown < Duration::from_secs(1), "{shown:?}");
        wait_until(|| log.lines().len() == 3);
        for line in log.lines() {
            assert!(
                line.starts_with(
                    "copper-dictate: cannot start the overlay /nonexistent/copper-dictate-overlay: "
                ),
                "{line}"
            );
        }
    }

    /// Linux's default capacity of a pipe.
    const PIPE: usize = 64 * 1024;
    /// poll(2) reports a pipe full once its last page is in use.
    const PAGE: usize = 4096;
    /// Linux's `PIPE_BUF`, below which a write to a pipe is never split.
    const PIPE_BUF: usize = 4096;

    #[test]
    fn an_overlay_whose_full_input_stays_unread_for_two_seconds_is_ended_and_started_again() {
        let dir = TempDir::new();
        let file = dir.path().join("events");
        let log = Log::default();
        let overlay = OverlayProcess::start_with(
            shell(
                "echo started >> \"$0\"; [ -e \"$0.stalled\" ] && exec cat >> \"$0\"; \
                 : > \"$0.stalled\"; exec sleep 600",
                &file,
            ),
            Box::new(log.clone()),
        );
        wait_until(|| written(&file) == "started\n");

        overlay.show(OverlayEvent::Recording);
        let filling = Instant::now();
        while log.lines().is_empty() {
            assert!(filling.elapsed() < Duration::from_secs(10), "timed out");
            for _ in 0..50 {
                overlay.show(OverlayEvent::Level { dbfs: -23.5 });
            }
            thread::sleep(Duration::from_millis(1));
        }
        let ended = filling.elapsed();
        overlay.show(OverlayEvent::Recording);

        assert!(
            (WRITE_DEADLINE..2 * WRITE_DEADLINE).contains(&ended),
            "{ended:?}"
        );
        wait_until(|| written(&file).ends_with("started\n{\"event\":\"recording\"}\n"));
        assert_eq!(
            written(&file),
            "started\nstarted\n{\"event\":\"recording\"}\n"
        );
        assert_eq!(
            log.lines(),
            [
                "copper-dictate: the overlay is gone (signal: 9 (SIGKILL)): a write to it waited 2 s, \
                 so the daemon ended it; it shows nothing until the next dictation starts it again"
            ]
        );
    }

    #[test]
    fn an_overlay_that_reads_its_full_input_within_two_seconds_never_blocks_a_dictation_and_gets_every_state()
     {
        let dir = TempDir::new();
        let file = dir.path().join("events");
        let log = Log::default();
        let overlay = OverlayProcess::start_with(
            shell("echo started >> \"$0\"; sleep 1; exec cat >> \"$0\"", &file),
            Box::new(log.clone()),
        );
        wait_until(|| written(&file) == "started\n");
        let level = OverlayEvent::Level { dbfs: -23.5 };
        let mut slowest = Duration::ZERO;
        let mut show = |event| {
            let shown = Instant::now();
            overlay.show(event);
            slowest = slowest.max(shown.elapsed());
        };

        show(OverlayEvent::Recording);
        let filling = Instant::now();
        while filling.elapsed() < Duration::from_millis(500) {
            for _ in 0..50 {
                show(level.clone());
            }
            thread::sleep(Duration::from_millis(1));
        }
        show(OverlayEvent::Transcribing);
        show(OverlayEvent::Done);
        show(OverlayEvent::Recording);
        for _ in 0..1000 {
            show(level.clone());
        }
        show(OverlayEvent::Cancelled);

        assert!(slowest < Duration::from_millis(500), "{slowest:?}");
        wait_until(|| written(&file).ends_with("{\"event\":\"cancelled\"}\n"));
        let written = written(&file);
        let level_line = serde_json::to_string(&message(&level)).unwrap();
        let (levels, states): (Vec<&str>, Vec<&str>) =
            written.lines().partition(|line| *line == level_line);
        assert_eq!(
            states,
            [
                "started",
                "{\"event\":\"recording\"}",
                "{\"event\":\"transcribing\"}",
                "{\"event\":\"done\"}",
                "{\"event\":\"recording\"}",
                "{\"event\":\"cancelled\"}"
            ]
        );
        let line = level_line.len() + 1;
        assert!(
            ((PIPE - PAGE) / line..=PIPE / line + 1 + QUEUED).contains(&levels.len()),
            "{}",
            levels.len()
        );
        assert_eq!(log.lines(), Vec::<String>::new());
    }

    #[test]
    fn the_longest_live_text_event_fits_in_one_write_to_the_overlay() {
        let widest = "\u{1d11e}".repeat(SHOWN_LIVE_TEXT);
        let event = OverlayEvent::LiveText {
            agreed: widest.clone(),
            tentative: widest,
        };

        let mut line = Vec::new();
        write_message(&mut line, &message(&event)).unwrap();

        assert!(line.len() < PIPE_BUF, "{} bytes", line.len());
    }

    #[test]
    fn the_protocol_document_lists_every_event_as_it_is_written() {
        let written: Vec<String> = every_overlay_event()
            .iter()
            .map(|event| serde_json::to_string(&message(event)).unwrap())
            .collect();

        assert_eq!(documented_overlay_lines(), written);
    }
}
