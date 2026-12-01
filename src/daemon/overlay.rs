use std::collections::VecDeque;
use std::io;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;

use crate::daemon::protocol::write_message;
use crate::log;
use crate::session::{Overlay, OverlayEvent};

/// The events waiting for the overlay beyond which the oldest level gives way to a new event.
const QUEUED: usize = 64;

/// The overlay as a process of its own, started with the daemon and fed the overlay's events
/// on its standard input; a dictation that starts while it is gone starts it again.
pub(crate) struct OverlayProcess {
    shared: Arc<Shared>,
}

type Start = Box<dyn Fn() -> Command + Send>;

struct Shared {
    queue: Mutex<Queue>,
    queued: Condvar,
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
        let shared = Arc::new(Shared {
            queue: Mutex::default(),
            queued: Condvar::new(),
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
            self.deliver(event);
        }
    }

    /// Writes the event to the overlay; a dictation's start that finds it gone starts it
    /// again, even when the write is what finds it gone.
    fn deliver(&mut self, event: OverlayEvent) {
        for _ in 0..2 {
            if self.input.is_none() {
                if event != OverlayEvent::Recording {
                    return;
                }
                self.input = self.spawn();
            }
            let Some(input) = &mut self.input else {
                return;
            };
            match write_message(input, &event) {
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
                log::eprint(format_args!(
                    "cannot start the overlay, so it shows nothing until the next dictation: {error}"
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
        let child = queue.child.take();
        drop(queue);
        let status = child.map(end);
        log::eprint(format_args!(
            "the overlay is gone ({}): {error}; it shows nothing until the next dictation starts it again",
            status.unwrap_or_else(|| "not started".to_owned())
        ));
    }
}

/// Stops the process if it still runs and says how it ended.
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
    use std::path::Path;
    use std::process::Command;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{OverlayProcess, QUEUED};
    use crate::session::{Overlay, OverlayEvent};
    use crate::test_support::{TempDir, wait_until};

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
    fn every_event() -> [OverlayEvent; 8] {
        [
            OverlayEvent::Recording,
            OverlayEvent::Level { dbfs: -23.5 },
            OverlayEvent::LimitNear { seconds: 60 },
            OverlayEvent::AtLimit,
            OverlayEvent::Transcribing,
            OverlayEvent::Done,
            OverlayEvent::Cancelled,
            OverlayEvent::Failed,
        ]
    }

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

        overlay.show(OverlayEvent::Done);
        overlay.show(OverlayEvent::Recording);

        wait_until(|| written(&file).lines().count() == 4);
        assert_eq!(
            written(&file),
            "started\n{\"event\":\"recording\"}\nstarted\n{\"event\":\"recording\"}\n"
        );
    }

    #[test]
    fn an_overlay_that_cannot_start_takes_the_events_without_a_complaint() {
        let overlay = OverlayProcess::start(|| Command::new("/nonexistent/copper-dictate-overlay"));

        for event in every_event() {
            overlay.show(event);
        }
    }

    #[test]
    fn an_overlay_that_reads_nothing_never_blocks_and_keeps_its_last_states() {
        let dir = TempDir::new();
        let overlay = OverlayProcess::start(shell("sleep 30", &dir.path().join("unused")));
        let started = Instant::now();

        overlay.show(OverlayEvent::Recording);
        for _ in 0..20_000 {
            overlay.show(OverlayEvent::Level { dbfs: -23.5 });
        }
        overlay.show(OverlayEvent::Transcribing);
        overlay.show(OverlayEvent::Done);

        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        let queued: Vec<OverlayEvent> = overlay.shared.lock().events.iter().copied().collect();
        assert!(queued.len() <= QUEUED, "{}", queued.len());
        assert_eq!(
            queued[queued.len() - 2..],
            [OverlayEvent::Transcribing, OverlayEvent::Done]
        );
    }

    #[test]
    fn the_protocol_document_lists_every_event_as_it_is_written() {
        let document = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/overlay-protocol.md"),
        )
        .unwrap();
        let documented: Vec<&str> = document
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("{\"event\""))
            .collect();

        let written: Vec<String> = every_event()
            .iter()
            .map(|event| serde_json::to_string(event).unwrap())
            .collect();

        assert_eq!(documented, written);
    }
}
