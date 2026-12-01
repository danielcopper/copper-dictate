use std::error::Error;
use std::mem;
use std::ops::Range;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

pub(crate) type BoxError = Box<dyn Error + Send + Sync>;

/// The audio of one dictation, mono at [`Recording::SAMPLE_RATE`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Recording {
    pub(crate) samples: Vec<i16>,
}

impl Recording {
    pub(crate) const SAMPLE_RATE: u32 = 16_000;
}

pub(crate) trait AudioSource: Send + Sync {
    fn start(&self) -> Result<Box<dyn Capture>, BoxError>;
}

/// A stopped capture: its audio, and how often the audio stack recovered from an error
/// during it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stopped {
    pub(crate) recording: Recording,
    pub(crate) glitches: u32,
}

pub(crate) trait Capture: Send {
    fn stop(self: Box<Self>) -> Result<Stopped, BoxError>;
}

/// Finds the speech in a recording: the samples from the start of its first speech to the end of
/// its last, `None` when it holds none.
pub(crate) trait SpeechDetector: Send + Sync {
    fn speech(&self, recording: &Recording) -> Option<Range<usize>>;
}

/// The samples kept before the first and after the last speech.
pub(crate) const SPEECH_MARGIN: usize = Recording::SAMPLE_RATE as usize * 300 / 1000;

pub(crate) trait FinalServer: Send + Sync {
    fn transcribe(&self, recording: &Recording) -> Result<String, ServerFailure>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ServerFailure {
    /// No answer came back: the connection failed or broke off, with the reason.
    Unreachable(String),
    Status {
        status: u16,
        answer: String,
    },
    NoAnswer {
        seconds: u64,
    },
    /// An answer without a transcription in it, with what is wrong with it.
    NoText(String),
}

/// Puts a final text at the cursor, which reaches it without control characters and never
/// blank; returns at once and inserts on its own thread.
pub(crate) trait Insertion: Send + Sync {
    fn insert(&self, text: String);
}

/// How a dictation ended, with how often the microphone glitched during its recording.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Transcript {
    pub(crate) final_text: Result<String, NoText>,
    pub(crate) glitches: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NoText {
    /// The recording held no speech, so nothing was sent; no failure.
    NoSpeech,
    Failed(Failure),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    Recording(String),
    NoAudio,
    FinalServer(ServerFailure),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    Busy(Busy),
    CannotStart(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Busy {
    Transcribing,
}

/// The final text as it is inserted, so that it cannot press Enter or send an escape sequence;
/// `None` when nothing but whitespace is left.
fn insertable(text: &str) -> Option<String> {
    let mut inserted = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(char) = chars.next() {
        match char {
            '\r' => {
                chars.next_if_eq(&'\n');
                inserted.push(' ');
            }
            '\n' | '\u{85}' | '\u{2028}' | '\u{2029}' => inserted.push(' '),
            char if char.is_control() => {}
            char => inserted.push(char),
        }
    }
    (!inserted.trim().is_empty()).then_some(inserted)
}

const SENTENCE_ENDS: [char; 4] = ['.', '!', '?', '…'];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Replacement {
    words: Vec<String>,
    to: String,
}

impl Replacement {
    pub(crate) fn new(from: &str, to: &str) -> Option<Self> {
        let words: Vec<String> = from.split_whitespace().map(str::to_owned).collect();
        (!words.is_empty()).then(|| Self {
            words,
            to: to.to_owned(),
        })
    }

    fn matched_end(&self, text: &str, start: usize) -> Option<usize> {
        let mut at = start;
        for (index, word) in self.words.iter().enumerate() {
            if index > 0 {
                let gap = text[at..].len() - text[at..].trim_start().len();
                if gap == 0 {
                    return None;
                }
                at += gap;
            }
            at += prefix_ignoring_case(&text[at..], word)?;
        }
        let followed_by_word = text[at..].chars().next().is_some_and(char::is_alphanumeric);
        (!followed_by_word).then_some(at)
    }
}

fn prefix_ignoring_case(text: &str, word: &str) -> Option<usize> {
    let mut chars = text.chars();
    let mut length = 0;
    for expected in word.chars() {
        let found = chars.next()?;
        if found != expected && !found.to_lowercase().eq(expected.to_lowercase()) {
            return None;
        }
        length += found.len_utf8();
    }
    Some(length)
}

fn replaced(text: &str, replacements: &[Replacement]) -> String {
    let mut result = String::with_capacity(text.len());
    let mut at = 0;
    while let Some(char) = text[at..].chars().next() {
        let preceded_by_word = text[..at]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric);
        let found = if preceded_by_word {
            None
        } else {
            replacements
                .iter()
                .find_map(|replacement| Some((replacement.matched_end(text, at)?, &replacement.to)))
        };
        if let Some((end, to)) = found {
            result.push_str(to);
            at = end;
        } else {
            result.push(char);
            at += char.len_utf8();
        }
    }
    result
}

fn without_repeated_last_sentence(text: String) -> String {
    let sentences = sentences(&text);
    let normalised = |sentence: &Range<usize>| comparable(&text[sentence.clone()]);
    let Some(last) = sentences.last() else {
        return text;
    };
    let last_sentence = normalised(last);
    if last_sentence.is_empty() {
        return text;
    }
    let repeats = sentences
        .iter()
        .rev()
        .take_while(|sentence| normalised(sentence) == last_sentence)
        .count();
    if repeats < 2 {
        return text;
    }
    let kept = sentences[sentences.len() - repeats].end;
    let mut filtered = text[..kept].to_owned();
    filtered.push_str(&text[last.end..]);
    filtered
}

fn sentences(text: &str) -> Vec<Range<usize>> {
    let mut sentences = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, char)) = chars.next() {
        if !SENTENCE_ENDS.contains(&char) {
            continue;
        }
        let end = at + char.len_utf8();
        if chars.peek().is_none_or(|(_, char)| char.is_whitespace()) {
            sentences.push(start..end);
            start = end;
        }
    }
    if !text[start..].trim().is_empty() {
        sentences.push(start..text.len());
    }
    sentences
}

fn comparable(sentence: &str) -> String {
    sentence
        .trim_end_matches(SENTENCE_ENDS)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Started,
    /// The toggle changed nothing: no recording started, or a transcription still runs.
    Refused(Refusal),
    Done(Transcript),
    /// A cancel discarded the dictation while its final text was on the way.
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cancelled {
    Recording,
    /// The final text of a transcription that still runs to its end.
    FinalText,
}

enum State {
    Idle,
    Recording {
        id: u64,
        capture: Box<dyn Capture>,
    },
    /// The microphone stopped at the limit; the next toggle transcribes the recording.
    AtLimit {
        id: u64,
        stopped: Result<Stopped, Failure>,
    },
    Transcribing {
        id: u64,
    },
    Finished(Transcript),
}

struct Shared {
    state: State,
    next_id: u64,
}

impl Shared {
    fn recording_id(&self) -> Option<u64> {
        match self.state {
            State::Recording { id, .. } => Some(id),
            _ => None,
        }
    }
}

pub(crate) struct Session {
    audio: Box<dyn AudioSource>,
    speech_detector: Box<dyn SpeechDetector>,
    final_server: Box<dyn FinalServer>,
    replacements: Vec<Replacement>,
    insertion: Box<dyn Insertion>,
    max_recording: Duration,
    shared: Mutex<Shared>,
    changed: Condvar,
}

impl Session {
    pub(crate) fn new(
        audio: Box<dyn AudioSource>,
        speech_detector: Box<dyn SpeechDetector>,
        final_server: Box<dyn FinalServer>,
        replacements: Vec<Replacement>,
        insertion: Box<dyn Insertion>,
        max_recording: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            audio,
            speech_detector,
            final_server,
            replacements,
            insertion,
            max_recording,
            shared: Mutex::new(Shared {
                state: State::Idle,
                next_id: 0,
            }),
            changed: Condvar::new(),
        })
    }

    pub(crate) fn toggle(self: &Arc<Self>) -> Outcome {
        let mut shared = self.lock();
        match mem::replace(&mut shared.state, State::Idle) {
            State::Idle => self.start(shared),
            State::Recording { id, capture } => {
                shared.state = State::Transcribing { id };
                drop(shared);
                self.changed.notify_all();
                self.transcribe(id, stop(capture))
            }
            State::AtLimit { id, stopped } => {
                shared.state = State::Transcribing { id };
                drop(shared);
                self.transcribe(id, stopped)
            }
            busy @ State::Transcribing { .. } => {
                shared.state = busy;
                Outcome::Refused(Refusal::Busy(Busy::Transcribing))
            }
            State::Finished(transcript) => Outcome::Done(transcript),
        }
    }

    /// Discards the running dictation; `None` when there is none.
    pub(crate) fn cancel(&self) -> Option<Cancelled> {
        let mut shared = self.lock();
        let cancelled = match mem::replace(&mut shared.state, State::Idle) {
            State::Recording { capture, .. } => {
                let _discarded = capture.stop();
                Cancelled::Recording
            }
            State::AtLimit { .. } => Cancelled::Recording,
            State::Transcribing { .. } => Cancelled::FinalText,
            other @ (State::Idle | State::Finished(_)) => {
                shared.state = other;
                return None;
            }
        };
        drop(shared);
        self.changed.notify_all();
        Some(cancelled)
    }

    /// Holds a transcript whose toggle went away for the next toggle; false when a new
    /// dictation has already begun.
    pub(crate) fn keep(&self, transcript: Transcript) -> bool {
        let mut shared = self.lock();
        if !matches!(shared.state, State::Idle) {
            return false;
        }
        shared.state = State::Finished(transcript);
        true
    }

    #[cfg(test)]
    pub(crate) fn holds_a_transcript(&self) -> bool {
        matches!(self.lock().state, State::Finished(_))
    }

    #[cfg(test)]
    pub(crate) fn waits_at_the_limit(&self) -> bool {
        matches!(self.lock().state, State::AtLimit { .. })
    }

    fn start(self: &Arc<Self>, mut shared: MutexGuard<'_, Shared>) -> Outcome {
        match self.audio.start() {
            Ok(capture) => {
                let id = shared.next_id;
                shared.next_id += 1;
                shared.state = State::Recording { id, capture };
                drop(shared);
                let session = Arc::clone(self);
                thread::spawn(move || session.stop_at_limit(id));
                Outcome::Started
            }
            Err(error) => Outcome::Refused(Refusal::CannotStart(error.to_string())),
        }
    }

    fn stop_at_limit(&self, id: u64) {
        let shared = self.lock();
        let (mut shared, _) = self
            .changed
            .wait_timeout_while(shared, self.max_recording, |shared| {
                shared.recording_id() == Some(id)
            })
            .unwrap_or_else(PoisonError::into_inner);
        match mem::replace(&mut shared.state, State::Idle) {
            State::Recording {
                id: current,
                capture,
            } if current == id => {
                shared.state = State::AtLimit {
                    id,
                    stopped: stop(capture),
                };
            }
            other => shared.state = other,
        }
    }

    /// Sends the recording and inserts its final text, unless a cancel discarded the
    /// dictation meanwhile.
    fn transcribe(&self, id: u64, stopped: Result<Stopped, Failure>) -> Outcome {
        let transcript = match stopped {
            Ok(stopped) => self.final_text(stopped),
            Err(failure) => Transcript {
                final_text: Err(NoText::Failed(failure)),
                glitches: 0,
            },
        };
        let mut shared = self.lock();
        if !matches!(shared.state, State::Transcribing { id: current } if current == id) {
            return Outcome::Cancelled;
        }
        shared.state = State::Idle;
        if let Ok(text) = &transcript.final_text
            && let Some(inserted) = insertable(text)
        {
            self.insertion.insert(inserted);
        }
        Outcome::Done(transcript)
    }

    fn final_text(&self, stopped: Stopped) -> Transcript {
        let Stopped {
            recording,
            glitches,
        } = stopped;
        let final_text = self
            .sent(recording)
            .map(|text| without_repeated_last_sentence(replaced(&text, &self.replacements)));
        Transcript {
            final_text,
            glitches,
        }
    }

    fn sent(&self, recording: Recording) -> Result<String, NoText> {
        if recording.samples.is_empty() {
            return Err(NoText::Failed(Failure::NoAudio));
        }
        let recording = self.trimmed(recording).ok_or(NoText::NoSpeech)?;
        self.final_server
            .transcribe(&recording)
            .map_err(|failure| NoText::Failed(Failure::FinalServer(failure)))
    }

    fn trimmed(&self, mut recording: Recording) -> Option<Recording> {
        let length = recording.samples.len();
        let speech = self
            .speech_detector
            .speech(&recording)
            .filter(|speech| !speech.is_empty() && speech.start < length)?;
        let end = speech.end.saturating_add(SPEECH_MARGIN).min(length);
        let start = speech.start.saturating_sub(SPEECH_MARGIN);
        recording.samples.truncate(end);
        recording.samples.drain(..start);
        Some(recording)
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn stop(capture: Box<dyn Capture>) -> Result<Stopped, Failure> {
    capture
        .stop()
        .map_err(|error| Failure::Recording(error.to_string()))
}

#[cfg(test)]
mod tests {
    use std::ops::Range;
    use std::thread;
    use std::time::Duration;

    use super::{
        AudioSource, Busy, Cancelled, Failure, NoText, Outcome, Recording, Refusal, Replacement,
        SPEECH_MARGIN, ServerFailure, Session, SpeechDetector, Transcript, insertable, replaced,
        without_repeated_last_sentence,
    };
    use crate::test_support::{
        BrokenMicrophone, FakeFinalServer, FakeInsertion, FakeMicrophone, FakeSpeechDetector,
        MicrophoneThatStops, test_session, test_session_inserting, wait_until,
    };

    const NO_LIMIT: Duration = Duration::from_secs(3600);
    const WAIT: Duration = Duration::from_secs(10);
    const SECOND: usize = Recording::SAMPLE_RATE as usize;

    fn ended(final_text: Result<String, NoText>) -> Outcome {
        Outcome::Done(Transcript {
            final_text,
            glitches: 0,
        })
    }

    fn text(text: &str) -> Outcome {
        ended(Ok(text.to_owned()))
    }

    fn failed(failure: Failure) -> Outcome {
        ended(Err(NoText::Failed(failure)))
    }

    fn no_speech() -> Outcome {
        ended(Err(NoText::NoSpeech))
    }

    fn recording_failed(reason: &str) -> Outcome {
        failed(Failure::Recording(reason.to_owned()))
    }

    #[test]
    fn a_toggle_starts_a_recording_and_the_next_returns_its_final_text() {
        let (microphone, events) = FakeMicrophone::new(vec![1, 2, 3]);
        let final_server = FakeFinalServer::answering(&[Ok("hello")]);
        let received = final_server.received.clone();
        let session = test_session(Box::new(microphone), Box::new(final_server), NO_LIMIT);

        assert_eq!(session.toggle(), Outcome::Started);
        assert_eq!(events.try_recv(), Ok("start"));
        assert_eq!(session.toggle(), text("hello"));
        assert_eq!(events.try_recv(), Ok("stop"));
        assert_eq!(
            *received.lock().unwrap(),
            [Recording {
                samples: vec![1, 2, 3]
            }]
        );
    }

    #[test]
    fn the_toggle_after_a_dictation_starts_the_next_one() {
        let (microphone, events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Ok("one"), Ok("two")]);
        let session = test_session(Box::new(microphone), Box::new(final_server), NO_LIMIT);

        session.toggle();
        session.toggle();

        assert_eq!(session.toggle(), Outcome::Started);
        assert_eq!(session.toggle(), text("two"));
        assert_eq!(
            events.try_iter().collect::<Vec<_>>(),
            ["start", "stop", "start", "stop"]
        );
    }

    #[test]
    fn a_recording_that_reaches_the_limit_stops_the_microphone_and_sends_and_inserts_nothing() {
        let (microphone, events) = FakeMicrophone::new(vec![7; 100]);
        let final_server = FakeFinalServer::answering(&[]);
        let received = final_server.received.clone();
        let insertion = FakeInsertion::default();
        let inserted = insertion.inserted.clone();
        let session = test_session_inserting(
            Box::new(microphone),
            Box::new(final_server),
            insertion,
            Duration::from_millis(50),
        );

        assert_eq!(session.toggle(), Outcome::Started);
        assert_eq!(events.recv_timeout(WAIT), Ok("start"));
        assert_eq!(events.recv_timeout(WAIT), Ok("stop"));
        thread::sleep(Duration::from_millis(100));

        assert!(session.waits_at_the_limit());
        assert!(received.lock().unwrap().is_empty());
        assert!(inserted.lock().unwrap().is_empty());
    }

    #[test]
    fn the_toggle_after_the_limit_sends_the_recording_and_inserts_its_final_text() {
        let (microphone, events) = FakeMicrophone::new(vec![7; 100]);
        let final_server = FakeFinalServer::answering(&[Ok("at the limit")]);
        let received = final_server.received.clone();
        let insertion = FakeInsertion::default();
        let inserted = insertion.inserted.clone();
        let session = test_session_inserting(
            Box::new(microphone),
            Box::new(final_server),
            insertion,
            Duration::from_millis(50),
        );
        session.toggle();
        wait_until(|| session.waits_at_the_limit());

        assert_eq!(session.toggle(), text("at the limit"));

        assert_eq!(
            *received.lock().unwrap(),
            [Recording {
                samples: vec![7; 100]
            }]
        );
        assert_eq!(*inserted.lock().unwrap(), ["at the limit"]);
        assert_eq!(events.try_iter().collect::<Vec<_>>(), ["start", "stop"]);
        assert_eq!(
            session.toggle(),
            Outcome::Started,
            "the session is ready again"
        );
    }

    #[test]
    fn a_microphone_failure_at_the_limit_is_reported_by_the_next_toggle() {
        let session = test_session(
            Box::new(MicrophoneThatStops),
            Box::new(FakeFinalServer::answering(&[])),
            Duration::from_millis(50),
        );
        session.toggle();
        wait_until(|| session.waits_at_the_limit());

        assert_eq!(session.toggle(), recording_failed("the device is gone"));
    }

    #[test]
    fn a_cancel_at_the_limit_discards_the_recording() {
        let (microphone, events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Ok("next")]);
        let received = final_server.received.clone();
        let insertion = FakeInsertion::default();
        let inserted = insertion.inserted.clone();
        let session = test_session_inserting(
            Box::new(microphone),
            Box::new(final_server),
            insertion,
            Duration::from_millis(50),
        );
        session.toggle();
        wait_until(|| session.waits_at_the_limit());

        assert_eq!(session.cancel(), Some(Cancelled::Recording));

        assert_eq!(session.toggle(), Outcome::Started, "a new dictation starts");
        assert!(received.lock().unwrap().is_empty());
        assert!(inserted.lock().unwrap().is_empty());
        assert_eq!(
            events.try_iter().collect::<Vec<_>>(),
            ["start", "stop", "start"]
        );
    }

    #[test]
    fn a_cancel_during_a_recording_discards_it_and_sends_and_inserts_nothing() {
        let (microphone, events) = FakeMicrophone::new(vec![1, 2, 3]);
        let final_server = FakeFinalServer::answering(&[Ok("next")]);
        let received = final_server.received.clone();
        let insertion = FakeInsertion::default();
        let inserted = insertion.inserted.clone();
        let session = test_session_inserting(
            Box::new(microphone),
            Box::new(final_server),
            insertion,
            NO_LIMIT,
        );
        session.toggle();

        assert_eq!(session.cancel(), Some(Cancelled::Recording));

        assert_eq!(events.try_iter().collect::<Vec<_>>(), ["start", "stop"]);
        assert!(received.lock().unwrap().is_empty());
        assert!(inserted.lock().unwrap().is_empty());
        assert_eq!(session.toggle(), Outcome::Started, "a new dictation starts");
        assert_eq!(session.cancel(), Some(Cancelled::Recording));
        assert!(received.lock().unwrap().is_empty());
    }

    #[test]
    fn a_cancel_during_the_transcription_inserts_nothing_and_the_stop_reports_it() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let (final_server, release) = FakeFinalServer::answering(&[Ok("discarded")]).held();
        let received = final_server.received.clone();
        let insertion = FakeInsertion::default();
        let inserted = insertion.inserted.clone();
        let session = test_session_inserting(
            Box::new(microphone),
            Box::new(final_server),
            insertion,
            NO_LIMIT,
        );
        session.toggle();
        let stopping = thread::spawn({
            let session = session.clone();
            move || session.toggle()
        });
        wait_until(|| !received.lock().unwrap().is_empty());

        assert_eq!(session.cancel(), Some(Cancelled::FinalText));
        release.send(()).unwrap();

        assert_eq!(stopping.join().unwrap(), Outcome::Cancelled);
        assert!(inserted.lock().unwrap().is_empty());
        assert!(!session.holds_a_transcript());
    }

    #[test]
    fn the_transcription_a_cancel_discarded_does_not_touch_the_next_dictation() {
        let (microphone, events) = FakeMicrophone::new(vec![1]);
        let (final_server, release) =
            FakeFinalServer::answering(&[Ok("discarded"), Ok("next")]).held();
        let received = final_server.received.clone();
        let insertion = FakeInsertion::default();
        let inserted = insertion.inserted.clone();
        let session = test_session_inserting(
            Box::new(microphone),
            Box::new(final_server),
            insertion,
            NO_LIMIT,
        );
        session.toggle();
        let stopping = thread::spawn({
            let session = session.clone();
            move || session.toggle()
        });
        wait_until(|| !received.lock().unwrap().is_empty());
        session.cancel();

        assert_eq!(session.toggle(), Outcome::Started);
        release.send(()).unwrap();
        assert_eq!(stopping.join().unwrap(), Outcome::Cancelled);
        let next = thread::spawn({
            let session = session.clone();
            move || session.toggle()
        });
        release.send(()).unwrap();

        assert_eq!(next.join().unwrap(), text("next"));
        assert_eq!(*inserted.lock().unwrap(), ["next"]);
        assert_eq!(
            events.try_iter().collect::<Vec<_>>(),
            ["start", "stop", "start", "stop"]
        );
    }

    #[test]
    fn a_cancelled_transcription_that_ends_during_the_next_one_returns_cancelled_and_inserts_nothing()
     {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let (final_server, release) =
            FakeFinalServer::answering(&[Ok("discarded"), Ok("next")]).held();
        let received = final_server.received.clone();
        let insertion = FakeInsertion::default();
        let inserted = insertion.inserted.clone();
        let session = test_session_inserting(
            Box::new(microphone),
            Box::new(final_server),
            insertion,
            NO_LIMIT,
        );
        session.toggle();
        let cancelled = thread::spawn({
            let session = session.clone();
            move || session.toggle()
        });
        wait_until(|| received.lock().unwrap().len() == 1);
        session.cancel();
        assert_eq!(session.toggle(), Outcome::Started);
        let next = thread::spawn({
            let session = session.clone();
            move || session.toggle()
        });
        wait_until(|| received.lock().unwrap().len() == 2);

        release.send(()).unwrap();
        assert_eq!(cancelled.join().unwrap(), Outcome::Cancelled);
        assert!(inserted.lock().unwrap().is_empty());
        release.send(()).unwrap();

        assert_eq!(next.join().unwrap(), text("next"));
        assert_eq!(*inserted.lock().unwrap(), ["next"]);
    }

    #[test]
    fn a_cancel_with_no_dictation_cancels_nothing() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Ok("kept")]);
        let session = test_session(Box::new(microphone), Box::new(final_server), NO_LIMIT);

        assert_eq!(session.cancel(), None);
        session.toggle();
        let Outcome::Done(transcript) = session.toggle() else {
            panic!("the stop ends the dictation");
        };
        assert_eq!(session.cancel(), None, "after the dictation ended");
        session.keep(transcript);

        assert_eq!(session.cancel(), None, "beside a kept transcript");
        assert_eq!(session.toggle(), text("kept"));
    }

    #[test]
    fn a_toggle_during_a_stopping_transcription_is_refused() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let (final_server, release) = FakeFinalServer::answering(&[Ok("first")]).held();
        let received = final_server.received.clone();
        let session = test_session(Box::new(microphone), Box::new(final_server), NO_LIMIT);
        session.toggle();
        let stopping = thread::spawn({
            let session = session.clone();
            move || session.toggle()
        });
        wait_until(|| !received.lock().unwrap().is_empty());

        assert_eq!(
            session.toggle(),
            Outcome::Refused(Refusal::Busy(Busy::Transcribing))
        );
        release.send(()).unwrap();
        assert_eq!(stopping.join().unwrap(), text("first"));
    }

    #[test]
    fn a_failed_final_request_is_reported_and_the_session_is_ready_again() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Err("connection refused"), Ok("again")]);
        let session = test_session(Box::new(microphone), Box::new(final_server), NO_LIMIT);

        session.toggle();
        assert_eq!(
            session.toggle(),
            failed(Failure::FinalServer(ServerFailure::Unreachable(
                "connection refused".to_owned()
            )))
        );
        assert_eq!(session.toggle(), Outcome::Started);
        assert_eq!(session.toggle(), text("again"));
    }

    #[test]
    fn a_microphone_that_does_not_start_is_reported() {
        let session = test_session(
            Box::new(BrokenMicrophone),
            Box::new(FakeFinalServer::answering(&[])),
            NO_LIMIT,
        );

        assert_eq!(
            session.toggle(),
            Outcome::Refused(Refusal::CannotStart("no input device".to_owned()))
        );
    }

    #[test]
    fn the_limit_timer_of_a_stopped_recording_does_not_touch_the_next_one() {
        let (microphone, events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Ok("first"), Ok("second")]);
        let session = test_session(
            Box::new(microphone),
            Box::new(final_server),
            Duration::from_millis(2000),
        );
        session.toggle();
        thread::sleep(Duration::from_millis(1200));
        session.toggle();

        session.toggle();
        thread::sleep(Duration::from_millis(1200));

        assert_eq!(
            events.try_iter().collect::<Vec<_>>(),
            ["start", "stop", "start"]
        );
        assert_eq!(session.toggle(), text("second"));
    }

    #[test]
    fn a_recording_without_audio_is_reported_and_not_sent() {
        let (microphone, _events) = FakeMicrophone::new(Vec::new());
        let final_server = FakeFinalServer::answering(&[]);
        let received = final_server.received.clone();
        let session = test_session(Box::new(microphone), Box::new(final_server), NO_LIMIT);

        session.toggle();

        assert_eq!(session.toggle(), failed(Failure::NoAudio));
        assert!(received.lock().unwrap().is_empty());
    }

    #[test]
    fn a_microphone_that_stops_during_the_recording_fails_the_dictation() {
        let session = test_session(
            Box::new(MicrophoneThatStops),
            Box::new(FakeFinalServer::answering(&[])),
            NO_LIMIT,
        );

        session.toggle();

        assert_eq!(session.toggle(), recording_failed("the device is gone"));
    }

    #[test]
    fn the_glitches_of_a_recording_reach_its_final_text() {
        let (microphone, _events) = FakeMicrophone::glitching(vec![1], 5);
        let final_server = FakeFinalServer::answering(&[Ok("glitchy")]);
        let session = test_session(Box::new(microphone), Box::new(final_server), NO_LIMIT);

        session.toggle();

        assert_eq!(
            session.toggle(),
            Outcome::Done(Transcript {
                final_text: Ok("glitchy".to_owned()),
                glitches: 5,
            })
        );
    }

    #[test]
    fn a_kept_transcript_is_returned_by_the_next_toggle_instead_of_a_new_recording() {
        let (microphone, events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Ok("undelivered")]);
        let session = test_session(Box::new(microphone), Box::new(final_server), NO_LIMIT);
        session.toggle();
        let Outcome::Done(transcript) = session.toggle() else {
            panic!("the stop ends the dictation");
        };

        assert!(session.keep(transcript));

        assert_eq!(session.toggle(), text("undelivered"));
        assert_eq!(events.try_iter().collect::<Vec<_>>(), ["start", "stop"]);
        assert_eq!(
            session.toggle(),
            Outcome::Started,
            "the session is ready again"
        );
    }

    #[test]
    fn each_dictation_hands_its_final_text_to_the_insertion_once() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Ok("first"), Ok("second")]);
        let insertion = FakeInsertion::default();
        let inserted = insertion.inserted.clone();
        let session = test_session_inserting(
            Box::new(microphone),
            Box::new(final_server),
            insertion,
            NO_LIMIT,
        );

        session.toggle();
        assert!(
            inserted.lock().unwrap().is_empty(),
            "nothing before the stop"
        );
        assert_eq!(session.toggle(), text("first"));
        assert_eq!(*inserted.lock().unwrap(), ["first"]);
        session.toggle();
        session.toggle();

        assert_eq!(*inserted.lock().unwrap(), ["first", "second"]);
    }

    #[test]
    fn a_kept_transcript_is_not_inserted_again_by_the_toggle_that_prints_it() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Ok("undelivered")]);
        let insertion = FakeInsertion::default();
        let inserted = insertion.inserted.clone();
        let session = test_session_inserting(
            Box::new(microphone),
            Box::new(final_server),
            insertion,
            NO_LIMIT,
        );
        session.toggle();
        let Outcome::Done(transcript) = session.toggle() else {
            panic!("the stop ends the dictation");
        };
        session.keep(transcript);

        assert_eq!(session.toggle(), text("undelivered"));
        assert_eq!(*inserted.lock().unwrap(), ["undelivered"]);
    }

    #[test]
    fn a_failed_dictation_inserts_nothing() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let (silent, _silent_events) = FakeMicrophone::new(Vec::new());
        for audio in [
            Box::new(microphone) as Box<dyn AudioSource>,
            Box::new(silent),
            Box::new(MicrophoneThatStops),
        ] {
            let final_server = FakeFinalServer::answering(&[Err("timed out")]);
            let insertion = FakeInsertion::default();
            let inserted = insertion.inserted.clone();
            let session =
                test_session_inserting(audio, Box::new(final_server), insertion, NO_LIMIT);

            session.toggle();
            assert!(matches!(
                session.toggle(),
                Outcome::Done(Transcript {
                    final_text: Err(_),
                    ..
                })
            ));

            assert!(inserted.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn the_insertion_gets_the_final_text_without_control_characters_and_toggle_prints_it_as_sent() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Ok("eins\nzwei\u{1b}[201~\r\n")]);
        let insertion = FakeInsertion::default();
        let inserted = insertion.inserted.clone();
        let session = test_session_inserting(
            Box::new(microphone),
            Box::new(final_server),
            insertion,
            NO_LIMIT,
        );

        session.toggle();
        assert_eq!(session.toggle(), text("eins\nzwei\u{1b}[201~\r\n"));

        assert_eq!(*inserted.lock().unwrap(), ["eins zwei[201~ "]);
    }

    #[test]
    fn a_final_text_of_whitespace_alone_is_printed_but_not_inserted() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Ok(" \n\t ")]);
        let insertion = FakeInsertion::default();
        let inserted = insertion.inserted.clone();
        let session = test_session_inserting(
            Box::new(microphone),
            Box::new(final_server),
            insertion,
            NO_LIMIT,
        );

        session.toggle();
        assert_eq!(session.toggle(), text(" \n\t "));

        assert!(inserted.lock().unwrap().is_empty());
    }

    #[test]
    fn line_breaks_of_every_kind_become_one_space() {
        for text in [
            "a\nb",
            "a\r\nb",
            "a\rb",
            "a\u{85}b",
            "a\u{2028}b",
            "a\u{2029}b",
        ] {
            assert_eq!(insertable(text).as_deref(), Some("a b"), "{text:?}");
        }
        assert_eq!(insertable("a\n\nb").as_deref(), Some("a  b"));
        assert_eq!(insertable("a\r\n").as_deref(), Some("a "));
    }

    #[test]
    fn every_other_control_character_is_dropped() {
        assert_eq!(
            insertable("\u{1b}[201~rm\u{3}\u{4}\u{7f}\tx\u{9b}2~ Grüße").as_deref(),
            Some("[201~rmx2~ Grüße")
        );
        assert_eq!(insertable("\0a\u{80}\u{9f}b").as_deref(), Some("ab"));
    }

    #[test]
    fn a_text_of_whitespace_and_control_characters_alone_is_not_inserted() {
        for text in ["", " ", "\n", " \r\n ", "\u{1b}", "\u{3}\u{2028}"] {
            assert_eq!(insertable(text), None, "{text:?}");
        }
    }

    #[test]
    fn a_transcript_is_not_kept_once_a_new_recording_runs() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Ok("next")]);
        let session = test_session(Box::new(microphone), Box::new(final_server), NO_LIMIT);
        session.toggle();

        assert!(!session.keep(Transcript {
            final_text: Ok("late".to_owned()),
            glitches: 0,
        }));

        assert_eq!(session.toggle(), text("next"));
    }

    fn sent_for(samples: Vec<i16>) -> Vec<i16> {
        let (microphone, _events) = FakeMicrophone::new(samples);
        let final_server = FakeFinalServer::answering(&[Ok("trimmed")]);
        let received = final_server.received.clone();
        let session = test_session(Box::new(microphone), Box::new(final_server), NO_LIMIT);

        session.toggle();
        assert_eq!(session.toggle(), text("trimmed"));

        let mut received = received.lock().unwrap();
        assert_eq!(received.len(), 1);
        received.pop().unwrap().samples
    }

    #[test]
    fn five_seconds_of_silence_at_the_end_are_cut_to_the_margin_after_the_last_speech() {
        let speech = vec![9; 2 * SECOND];

        let sent = sent_for([speech.clone(), vec![0; 5 * SECOND]].concat());

        assert!(
            sent == [speech, vec![0; SPEECH_MARGIN]].concat(),
            "the speech and the margin after it"
        );
    }

    #[test]
    fn silence_at_the_start_is_cut_to_the_margin_before_the_first_speech() {
        let speech = vec![9; 2 * SECOND];

        let sent = sent_for([vec![0; 5 * SECOND], speech.clone()].concat());

        assert!(
            sent == [vec![0; SPEECH_MARGIN], speech].concat(),
            "the margin before the speech and the speech"
        );
    }

    #[test]
    fn the_margin_is_three_hundred_milliseconds() {
        assert_eq!(SPEECH_MARGIN, 4800);
    }

    #[test]
    fn pauses_between_sentences_stay_in_the_audio() {
        let sentence = vec![9; SECOND];
        let pause = vec![0; 2 * SECOND];
        let spoken = [sentence.clone(), pause, sentence].concat();

        let sent = sent_for([vec![0; 3 * SECOND], spoken.clone(), vec![0; 3 * SECOND]].concat());

        assert!(
            sent == [vec![0; SPEECH_MARGIN], spoken, vec![0; SPEECH_MARGIN]].concat(),
            "the sentences with the pause between them"
        );
    }

    #[test]
    fn silence_shorter_than_the_margin_stays() {
        let recording = [vec![0; 100], vec![9; SECOND], vec![0; 100]].concat();

        assert!(
            sent_for(recording.clone()) == recording,
            "the recording is sent whole"
        );
    }

    #[test]
    fn a_recording_without_speech_sends_nothing_inserts_nothing_and_says_no_speech_was_heard() {
        let (microphone, _events) = FakeMicrophone::new(vec![0; 5 * SECOND]);
        let final_server = FakeFinalServer::answering(&[]);
        let received = final_server.received.clone();
        let insertion = FakeInsertion::default();
        let inserted = insertion.inserted.clone();
        let session = test_session_inserting(
            Box::new(microphone),
            Box::new(final_server),
            insertion,
            NO_LIMIT,
        );

        session.toggle();

        assert_eq!(session.toggle(), no_speech());
        assert!(received.lock().unwrap().is_empty());
        assert!(inserted.lock().unwrap().is_empty());
        assert_eq!(session.toggle(), Outcome::Started, "a new dictation starts");
    }

    struct HearingSpeechIn(Range<usize>);

    impl SpeechDetector for HearingSpeechIn {
        fn speech(&self, _recording: &Recording) -> Option<Range<usize>> {
            Some(self.0.clone())
        }
    }

    #[test]
    fn a_span_without_samples_of_the_recording_counts_as_no_speech() {
        let length = SECOND;
        let spans = [
            100..100,
            Range {
                start: 200,
                end: 100,
            },
            length..length + 100,
            length + SPEECH_MARGIN..length + SPEECH_MARGIN + 100,
        ];
        for span in spans {
            let (microphone, _events) = FakeMicrophone::new(vec![9; length]);
            let final_server = FakeFinalServer::answering(&[Ok("invented")]);
            let received = final_server.received.clone();
            let session = Session::new(
                Box::new(microphone),
                Box::new(HearingSpeechIn(span.clone())),
                Box::new(final_server),
                Vec::new(),
                Box::new(FakeInsertion::default()),
                NO_LIMIT,
            );

            session.toggle();

            assert_eq!(session.toggle(), no_speech(), "{span:?}");
            assert!(received.lock().unwrap().is_empty(), "{span:?}");
        }
    }

    fn dictated(answer: &str) -> (Outcome, Vec<String>) {
        dictated_replacing(&[], answer)
    }

    fn replacements(pairs: &[(&str, &str)]) -> Vec<Replacement> {
        pairs
            .iter()
            .map(|(from, to)| Replacement::new(from, to).unwrap())
            .collect()
    }

    fn dictated_replacing(pairs: &[(&str, &str)], answer: &str) -> (Outcome, Vec<String>) {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Ok(answer)]);
        let insertion = FakeInsertion::default();
        let inserted = insertion.inserted.clone();
        let session = Session::new(
            Box::new(microphone),
            Box::new(FakeSpeechDetector),
            Box::new(final_server),
            replacements(pairs),
            Box::new(insertion),
            NO_LIMIT,
        );

        session.toggle();
        let outcome = session.toggle();
        let inserted = inserted.lock().unwrap().clone();
        (outcome, inserted)
    }

    #[test]
    fn a_final_text_ending_with_its_last_sentence_twice_is_inserted_and_returned_with_it_once() {
        let (outcome, inserted) = dictated(" Ich nutze Claude Code. Das ist alles. Das ist alles.");

        assert_eq!(outcome, text(" Ich nutze Claude Code. Das ist alles."));
        assert_eq!(inserted, [" Ich nutze Claude Code. Das ist alles."]);
    }

    #[test]
    fn a_sentence_twice_elsewhere_in_the_final_text_stays() {
        let answer = " Ja. Ja. Das war es.";

        let (outcome, inserted) = dictated(answer);

        assert_eq!(outcome, text(answer));
        assert_eq!(inserted, [answer]);
    }

    #[test]
    fn a_last_sentence_three_times_is_cut_to_one() {
        assert_eq!(
            without_repeated_last_sentence("Eins. Zwei. Zwei. Zwei.".to_owned()),
            "Eins. Zwei."
        );
    }

    #[test]
    fn repeats_are_compared_without_whitespace_case_and_closing_punctuation() {
        assert_eq!(
            without_repeated_last_sentence("Das ist gut.  das IST\ngut! Das ist gut".to_owned()),
            "Das ist gut."
        );
    }

    #[test]
    fn every_sentence_end_closes_a_sentence() {
        for end in [".", "!", "?", "…", "...", "?!"] {
            assert_eq!(
                without_repeated_last_sentence(format!("Eins{end} Zwei{end} Zwei{end}")),
                format!("Eins{end} Zwei{end}"),
                "{end}"
            );
        }
    }

    #[test]
    fn whitespace_after_the_repeat_stays() {
        assert_eq!(
            without_repeated_last_sentence("Eins. Eins. \n".to_owned()),
            "Eins. \n"
        );
    }

    #[test]
    fn a_point_inside_a_number_or_word_ends_no_sentence() {
        for kept in ["Wir nehmen Version 1.1", "Siehe example.com.com"] {
            assert_eq!(without_repeated_last_sentence(kept.to_owned()), kept);
        }
        assert_eq!(
            without_repeated_last_sentence("Version 1.5 ist da. Version 1.5 ist da.".to_owned()),
            "Version 1.5 ist da."
        );
    }

    #[test]
    fn a_final_text_without_a_repeat_stays_as_it_is() {
        for kept in [
            "",
            " ",
            "Eins",
            "Eins. Zwei.",
            "Eins. Zwei. Eins.",
            "Gut. … …",
            "? ?",
        ] {
            assert_eq!(
                without_repeated_last_sentence(kept.to_owned()),
                kept,
                "{kept:?}"
            );
        }
    }

    #[test]
    fn a_configured_phrase_in_the_final_text_is_inserted_and_returned_as_configured() {
        let (outcome, inserted) = dictated_replacing(
            &[("Cloud Code", "Claude Code")],
            " Ich nutze Cloud Code heute.",
        );

        assert_eq!(outcome, text(" Ich nutze Claude Code heute."));
        assert_eq!(inserted, [" Ich nutze Claude Code heute."]);
    }

    #[test]
    fn a_phrase_is_replaced_wherever_it_stands_whole() {
        let cloud = replacements(&[("Cloud Code", "Claude Code")]);

        assert_eq!(
            replaced("Cloud Code, (Cloud Code) und Cloud Code", &cloud),
            "Claude Code, (Claude Code) und Claude Code"
        );
    }

    #[test]
    fn a_phrase_inside_a_longer_word_is_left_alone() {
        let list = replacements(&[("Code", "Kot"), ("über", "ueber")]);
        for kept in [
            "Codes",
            "Barcode",
            "Code2",
            "2Code",
            "Codeü",
            "überall",
            "gegenüber",
            "über3",
        ] {
            assert_eq!(replaced(kept, &list), kept, "{kept:?}");
        }
    }

    #[test]
    fn a_phrase_between_other_characters_than_letters_and_digits_is_replaced() {
        let list = replacements(&[("Code", "Kot")]);

        assert_eq!(replaced("Code-Review", &list), "Kot-Review");
        assert_eq!(replaced("\"Code\".", &list), "\"Kot\".");
        assert_eq!(replaced("Code_x", &list), "Kot_x");
    }

    #[test]
    fn a_text_without_any_configured_phrase_is_unchanged() {
        let list = replacements(&[("Cloud Code", "Claude Code"), ("Docker", "Podman")]);
        for kept in [
            "",
            " ",
            "Ich nutze Claude Code.",
            "Cloud\nund Code.",
            " Grüße \n",
        ] {
            assert_eq!(replaced(kept, &list), kept, "{kept:?}");
        }
    }

    #[test]
    fn a_phrase_in_another_case_or_with_other_whitespace_between_its_words_is_replaced() {
        let list = replacements(&[("Cloud Code", "Claude Code"), ("Über", "Ueber")]);

        assert_eq!(replaced("cLOUD CODE", &list), "Claude Code");
        assert_eq!(replaced("Cloud \t\n Code", &list), "Claude Code");
        assert_eq!(replaced("ÜBER über", &list), "Ueber Ueber");
    }

    #[test]
    fn whitespace_between_the_words_of_a_configured_phrase_matches_any_run_of_whitespace() {
        let list = replacements(&[(" Cloud \t  Code\n", "Claude  Code")]);

        assert_eq!(replaced("Cloud Code", &list), "Claude  Code");
        assert_eq!(replaced("CloudCode", &list), "CloudCode");
    }

    #[test]
    fn where_two_entries_match_at_the_same_place_the_earlier_one_in_the_list_wins() {
        let shorter_first = replacements(&[("Cloud", "Wolke"), ("Cloud Code", "Claude Code")]);
        let longer_first = replacements(&[("Cloud Code", "Claude Code"), ("Cloud", "Wolke")]);

        assert_eq!(replaced("Cloud Code", &shorter_first), "Wolke Code");
        assert_eq!(replaced("Cloud Codes", &longer_first), "Wolke Codes");
        assert_eq!(replaced("Cloud Code", &longer_first), "Claude Code");
    }

    #[test]
    fn where_two_entries_overlap_the_one_that_starts_first_in_the_text_takes_the_shared_words() {
        let list = replacements(&[
            ("Code Review", "code review"),
            ("Cloud Code", "Claude Code"),
        ]);

        assert_eq!(replaced("Cloud Code Review", &list), "Claude Code Review");
    }

    #[test]
    fn a_replacements_output_is_not_replaced_again() {
        let list = replacements(&[
            ("Cloud Code", "Claude Code"),
            ("Claude", "Anthropic"),
            ("Ja", "Ja Ja"),
        ]);

        assert_eq!(replaced("Cloud Code", &list), "Claude Code");
        assert_eq!(replaced("Ja.", &list), "Ja Ja.");
    }

    #[test]
    fn a_repeated_last_sentence_that_becomes_equal_only_after_a_replacement_appears_once() {
        let (outcome, inserted) = dictated_replacing(
            &[("Cloud Code", "Claude Code")],
            " Ich nutze Claude Code. Ich nutze Cloud Code.",
        );

        assert_eq!(outcome, text(" Ich nutze Claude Code."));
        assert_eq!(inserted, [" Ich nutze Claude Code."]);
    }

    #[test]
    fn a_phrase_of_nothing_but_whitespace_makes_no_replacement() {
        assert_eq!(Replacement::new("", "x"), None);
        assert_eq!(Replacement::new(" \t\n", "x"), None);
    }
}
