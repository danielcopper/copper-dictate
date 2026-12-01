use crate::daemon::protocol::{OverlayMessage, ReadError, read_message};
use crate::session::OverlayEvent;

/// An unended line buffered beyond this many bytes is dropped.
const LONGEST_LINE: usize = 64 * 1024;

/// The daemon's events as they arrive in pieces, one JSON message a line.
#[derive(Default)]
pub(super) struct Lines {
    pending: Vec<u8>,
}

impl Lines {
    pub(super) fn push(&mut self, bytes: &[u8]) -> Vec<Result<OverlayEvent, ReadError>> {
        self.pending.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(end) = self.pending.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            match read_message::<OverlayMessage>(&mut line.as_slice()) {
                Ok(Some(message)) => events.push(Ok(event(message))),
                Ok(None) => {}
                Err(error) => events.push(Err(error)),
            }
        }
        if self.pending.len() > LONGEST_LINE {
            self.pending.clear();
        }
        events
    }
}

fn event(message: OverlayMessage) -> OverlayEvent {
    match message {
        OverlayMessage::Recording => OverlayEvent::Recording,
        OverlayMessage::Level { dbfs } => OverlayEvent::Level { dbfs },
        OverlayMessage::LimitNear { seconds } => OverlayEvent::LimitNear { seconds },
        OverlayMessage::AtLimit => OverlayEvent::AtLimit,
        OverlayMessage::Transcribing => OverlayEvent::Transcribing,
        OverlayMessage::Done => OverlayEvent::Done,
        OverlayMessage::Cancelled => OverlayEvent::Cancelled,
        OverlayMessage::Failed => OverlayEvent::Failed,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use super::{LONGEST_LINE, Lines};
    use crate::session::OverlayEvent;

    #[test]
    fn every_line_the_protocol_document_shows_reads_as_its_event() {
        let document = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/overlay-protocol.md"),
        )
        .unwrap();
        let mut lines = Lines::default();

        let read: Vec<OverlayEvent> = document
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("{\"event\""))
            .flat_map(|line| lines.push(format!("{line}\n").as_bytes()))
            .map(Result::unwrap)
            .collect();

        assert_eq!(
            read,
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
        );
    }

    #[test]
    fn events_arrive_whole_however_the_lines_are_cut() {
        let mut lines = Lines::default();

        let first = lines.push(b"{\"event\":\"recording\"}\n{\"event\":\"lev");
        let rest = lines.push(b"el\",\"dbfs\":-20.5}\n{\"event\":\"done\"}\n");

        assert!(
            matches!(first[..], [Ok(OverlayEvent::Recording)]),
            "{first:?}"
        );
        assert_eq!(
            rest.into_iter().map(Result::ok).collect::<Vec<_>>(),
            [
                Some(OverlayEvent::Level { dbfs: -20.5 }),
                Some(OverlayEvent::Done)
            ]
        );
    }

    #[test]
    fn a_line_that_is_no_event_is_an_error_and_the_next_line_still_counts() {
        let mut lines = Lines::default();

        let read = lines.push(b"{\"event\":\"dance\"}\n{\"event\":\"failed\"}\n");

        assert!(
            matches!(read[..], [Err(_), Ok(OverlayEvent::Failed)]),
            "{read:?}"
        );
    }

    #[test]
    fn a_line_without_an_end_is_dropped_once_it_grows_too_long() {
        let mut lines = Lines::default();
        lines.push(&vec![b'x'; LONGEST_LINE + 1]);

        let read = lines.push(b"{\"event\":\"done\"}\n");

        assert!(matches!(read[..], [Ok(OverlayEvent::Done)]), "{read:?}");
    }
}
