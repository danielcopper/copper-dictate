use std::error::Error;
use std::fmt;
#[cfg(feature = "desktop")]
use std::mem;
use std::ops::Range;
#[cfg(feature = "desktop")]
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
#[cfg(feature = "desktop")]
use std::thread;
#[cfg(feature = "desktop")]
use std::time::Duration;
use std::time::Instant;

pub(crate) type BoxError = Box<dyn Error + Send + Sync>;

/// The audio of one dictation, mono at [`Recording::SAMPLE_RATE`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Recording {
    pub(crate) samples: Vec<i16>,
}

impl Recording {
    pub(crate) const SAMPLE_RATE: u32 = 16_000;
}

#[cfg(feature = "desktop")]
pub(crate) trait AudioSource: Send + Sync {
    fn start(&self) -> Result<Box<dyn Capture>, BoxError>;
}

/// A stopped capture: its audio, and how often the audio stack recovered from an error
/// during it.
#[cfg(feature = "desktop")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Stopped {
    pub(crate) recording: Recording,
    pub(crate) glitches: u32,
}

#[cfg(feature = "desktop")]
pub(crate) trait Capture: Send {
    /// The loudness of the last stretch of samples in dBFS; `None` before the first samples.
    fn level(&self) -> Option<f64>;
    /// The samples recorded so far from `from` on.
    fn recorded(&self, from: usize) -> Vec<i16>;
    fn stop(self: Box<Self>) -> Result<Stopped, BoxError>;
}

pub(crate) trait SpeechDetector: Send + Sync {
    /// The stretches of speech in the samples, in order.
    fn segments(&self, samples: &[i16]) -> Vec<Range<usize>>;

    /// How far before the end of the samples the stretches it finds may still change once more
    /// samples follow.
    fn lag(&self) -> usize {
        0
    }

    /// The samples from the start of the recording's first speech to the end of its last, `None`
    /// when it holds none.
    fn speech(&self, recording: &Recording) -> Option<Range<usize>> {
        let segments = self.segments(&recording.samples);
        Some(segments.first()?.start..segments.last()?.end)
    }

    /// The recording cut to its speech and [`SPEECH_MARGIN`] on either side, `None` when it holds
    /// none.
    fn trimmed(&self, mut recording: Recording) -> Option<Recording> {
        let length = recording.samples.len();
        let speech = self
            .speech(&recording)
            .filter(|speech| !speech.is_empty() && speech.start < length)?;
        let end = speech.end.saturating_add(SPEECH_MARGIN).min(length);
        let start = speech.start.saturating_sub(SPEECH_MARGIN);
        recording.samples.truncate(end);
        recording.samples.drain(..start);
        Some(recording)
    }
}

/// The samples kept before the first and after the last speech.
pub(crate) const SPEECH_MARGIN: usize = Recording::SAMPLE_RATE as usize * 300 / 1000;

pub(crate) trait FinalServer: Send + Sync {
    fn transcribe(&self, recording: &Recording) -> Result<String, NotTranscribed>;
}

/// Corrects a final text with its context; the error says why it is not corrected.
pub(crate) trait Correction: Send + Sync {
    fn correct(&self, text: &str) -> Result<String, String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotTranscribed {
    /// The recording does not fit in a request, so nothing was sent.
    NotSent(String),
    Server(ServerFailure),
}

impl fmt::Display for NotTranscribed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotSent(reason) => write!(formatter, "the recording failed: {reason}"),
            Self::Server(failure) => write!(formatter, "the final server failed: {failure}"),
        }
    }
}

impl From<ServerFailure> for NotTranscribed {
    fn from(failure: ServerFailure) -> Self {
        Self::Server(failure)
    }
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

impl fmt::Display for ServerFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreachable(reason) => formatter.write_str(reason),
            Self::Status { status, answer } => {
                write!(formatter, "the final server answered {status}: {answer}")
            }
            Self::NoAnswer { seconds } => write!(
                formatter,
                "the final server did not answer within {seconds} seconds"
            ),
            Self::NoText(reason) => write!(
                formatter,
                "the final server's answer holds no transcription: {reason}"
            ),
        }
    }
}

/// Puts a final text at the cursor, which reaches it without control characters and never
/// blank; returns at once and inserts on its own thread.
#[cfg(feature = "desktop")]
pub(crate) trait Insertion: Send + Sync {
    /// A dictation started, whose final text may follow; returns at once.
    fn prepare(&self);
    fn insert(&self, text: String, unpasted: Unpasted);
}

/// Hears what of the text the insertion did not paste and why, and whether that reached the
/// clipboard instead.
#[cfg(feature = "desktop")]
pub(crate) type Unpasted = Box<dyn FnOnce(NotPasted, Result<(), String>) + Send>;

/// What of a final text the insertion did not paste, and why.
#[cfg(feature = "desktop")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotPasted {
    /// The whole text, as the paste key was held back.
    Whole(NoPaste),
    /// The whole text, as no window read its first piece within this many milliseconds of its
    /// paste key.
    WholeUnread { millis: u64 },
    /// The rest after the pieces already pasted, as the paste key was held back before the next.
    Rest(NoPaste),
    /// The rest from a piece that failed before its paste key or that no window read, or after
    /// one that failed once its paste key was sent.
    RestAfterAFailure,
    /// The rest after the pieces already pasted, as another application set the clipboard
    /// meanwhile.
    RestAfterTheClipboardChanged,
}

/// Why the insertion held the paste key back.
#[cfg(feature = "desktop")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoPaste {
    /// A modifier key was still held this many seconds into the wait before the paste key.
    ModifierHeld { seconds: u64 },
    /// The desktop had not said within this many seconds whether a modifier key is held.
    NoAnswer { seconds: u64 },
    /// The input emulation connected only once the text came, too late to know of a modifier
    /// key held before.
    KeysUnknown,
}

/// Puts a final text on the clipboard, where it stays until something else takes its place;
/// the error says why it is not there.
#[cfg(feature = "desktop")]
pub(crate) trait Copying: Send + Sync {
    fn copy(&self, text: String) -> Result<(), String>;
}

/// Who asked for a retry: a `retry` run, which prints the final text, or the notification's
/// action, whose click takes the focus from the window the text was meant for.
#[cfg(feature = "desktop")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryBy {
    Command,
    Notification,
}

#[cfg(feature = "desktop")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FinalText {
    pub(crate) text: String,
    pub(crate) glitches: u32,
    /// Why the correction left the text as it was heard.
    pub(crate) uncorrected: Option<String>,
    /// Why the live text in the final text's place may miss words.
    pub(crate) incomplete: Option<String>,
}

#[cfg(feature = "desktop")]
pub(crate) type Transcript = Result<FinalText, NoText>;

#[cfg(feature = "desktop")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NoText {
    /// The recording held no speech, so nothing was sent; no failure.
    NoSpeech,
    Failed(Failure),
}

#[cfg(feature = "desktop")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    Recording(String),
    NoAudio,
    FinalServer {
        failure: ServerFailure,
        /// Whether the recording is kept for a retry, or why it could not be.
        kept: Result<(), String>,
    },
    /// Without a final server, the live server gave no text, with its failure when it failed.
    NoLiveText(Option<String>),
}

#[cfg(feature = "desktop")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    Busy(Busy),
    CannotStart(String),
}

#[cfg(feature = "desktop")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Busy {
    Recording,
    Transcribing,
}

#[cfg(feature = "desktop")]
impl From<Busy> for Refusal {
    fn from(busy: Busy) -> Self {
        Self::Busy(busy)
    }
}

/// The recording a retry sends; errors say why it cannot be kept or read.
#[cfg(feature = "desktop")]
pub(crate) trait KeptRecording: Send + Sync {
    fn keep(&self, recording: &Recording) -> Result<(), String>;
    fn recording(&self) -> Result<Option<Recording>, String>;
    fn discard(&self);
    /// Where the recording is kept, for a log line.
    fn place(&self) -> String;
}

/// Each call returns at once.
#[cfg(feature = "desktop")]
pub(crate) trait Notifier: Send + Sync {
    fn refused(&self, refusal: &Refusal);
    fn failed(&self, failure: &Failure);
    fn retrying(&self);
    /// A retry the notification asked for cannot read the kept recording, with the reason.
    fn unreadable(&self, reason: &str);
    /// The final text of a retry the notification asked for is on the clipboard.
    fn copied(&self);
    /// The final text of a retry the notification asked for is not on the clipboard, with the
    /// reason, and whether its recording is still kept.
    fn not_copied(&self, reason: &str, kept: bool);
    /// The final text of a retry the notification asked for is blank; its recording is deleted.
    fn blank(&self);
    /// The daemon starts with a recording kept for a retry.
    fn kept(&self);
    /// The final text reached the cursor or the clipboard without the correction, with the
    /// reason.
    fn uncorrected(&self, reason: &str);
    /// The live text inserted in the final text's place may miss words, as the live server
    /// failed on the way, with the reason.
    fn incomplete(&self, reason: &str);
    /// The final text, or the rest of it, was not pasted, for this reason; that is on the
    /// clipboard, or not, with the reason.
    fn not_pasted(&self, what: NotPasted, copied: Result<(), &str>);
}

/// What the overlay shows of a dictation.
#[cfg(feature = "desktop")]
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum OverlayEvent {
    Recording,
    Level { dbfs: f64 },
    LiveText { agreed: String, tentative: String },
    LimitNear { seconds: u64 },
    AtLimit,
    Transcribing,
    Done,
    Cancelled,
    Failed,
}

/// Takes the overlay's events and returns at once.
#[cfg(feature = "desktop")]
pub(crate) trait Overlay: Send + Sync {
    fn show(&self, event: OverlayEvent);
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LiveText {
    /// Only grows: each new word is appended after one space, and what came before never changes.
    pub(crate) agreed: String,
    pub(crate) tentative: String,
}

/// The live text of a dictation once its live server stopped following it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct EndedLive {
    pub(crate) live_text: LiveText,
    /// Why the live text may miss words: the live server's failure on speech no answer held.
    pub(crate) missed: Option<String>,
    /// The live server's first failure while it followed the recording, also when a later answer
    /// covered it.
    pub(crate) failed: Option<String>,
}

impl LiveText {
    #[cfg(any(test, feature = "desktop"))]
    pub(crate) fn whole(&self) -> String {
        [self.agreed.trim(), self.tentative.trim()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

/// Keeps an overlay event short enough for one write to the overlay's standard input.
#[cfg(feature = "desktop")]
pub(crate) const SHOWN_LIVE_TEXT: usize = 400;

/// A recording as a live server follows it, from its start until it ends.
pub(crate) trait LiveRecording {
    /// The samples recorded so far from `from` on; `None` once the recording ended.
    fn recorded(&self, from: usize) -> Option<Vec<i16>>;
    /// Waits until `until` unless the recording ends first; whether it goes on.
    fn records_until(&self, until: Instant) -> bool;
    /// Hands on the live text while the recording goes on.
    fn show(&self, live_text: &LiveText);
    /// Once the recording ended: the samples from `from` to its end, waiting for them, when the
    /// live text takes the final text's place; `None` when a final text follows.
    fn rest(&self, from: usize) -> Option<Vec<i16>>;
}

/// Turns the recording into live text while it goes on and, without a final server, once more
/// after it ends.
pub(crate) trait LiveServer: Send + Sync {
    /// Follows one recording on a thread of its own, and returns its live text once the
    /// recording ended, after one last window over the rest of the recording when
    /// [`LiveRecording::rest`] gives it.
    fn follow(&self, recording: &dyn LiveRecording) -> EndedLive;
}

/// The end of the text, at most `limit` characters from the start of a word unless a single
/// word is longer, without control characters and with each run of whitespace one space.
#[cfg(feature = "desktop")]
fn shown_end(text: &str, limit: usize) -> String {
    let words: Vec<String> = text
        .split_whitespace()
        .map(|word| word.chars().filter(|char| !char.is_control()).collect())
        .filter(|word: &String| !word.is_empty())
        .collect();
    let joined = words.join(" ");
    let length = joined.chars().count();
    let Some((cut, _)) = joined.char_indices().nth(length.saturating_sub(limit)) else {
        return joined;
    };
    let end = &joined[cut..];
    if cut == 0 || joined[..cut].ends_with(' ') {
        return end.to_owned();
    }
    end.split_once(' ').map_or(end, |(_, rest)| rest).to_owned()
}

#[cfg(feature = "desktop")]
pub(crate) const LEVEL_INTERVAL: Duration = Duration::from_millis(33);

#[cfg(feature = "desktop")]
pub(crate) fn countdown(limit: Duration) -> Duration {
    if limit >= Duration::from_secs(120) {
        Duration::from_secs(60)
    } else {
        limit / 2
    }
}

#[cfg(feature = "desktop")]
pub(crate) fn whole_seconds(duration: Duration) -> u64 {
    duration.as_secs() + u64::from(duration.subsec_nanos() > 0)
}

/// The final text as it is inserted, so that it cannot press Enter or send an escape sequence;
/// `None` when nothing but whitespace is left.
#[cfg(feature = "desktop")]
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

pub(crate) const SENTENCE_ENDS: [char; 4] = ['.', '!', '?', '…'];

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

pub(crate) fn replaced_and_filtered(text: &str, replacements: &[Replacement]) -> String {
    without_repeated_last_sentence(replaced(text, replacements))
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

#[cfg(feature = "desktop")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Started,
    /// The toggle or retry changed nothing: no recording started, or a dictation still runs.
    Refused(Refusal),
    NothingToRetry,
    NoFinalServer,
    /// The kept recording cannot be read, with the reason.
    KeptUnreadable(String),
    /// The final text of a retry from the notification is not on the clipboard, with the reason,
    /// and whether its recording is still kept.
    NotCopied {
        reason: String,
        kept: bool,
    },
    Done(Transcript),
    /// A cancel discarded the dictation while its final text was on the way.
    Cancelled,
}

#[cfg(feature = "desktop")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cancelled {
    Recording,
    /// The final text of a transcription that still runs to its end.
    FinalText,
}

#[cfg(feature = "desktop")]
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
        transcription: Transcription,
    },
    Finished(Transcript),
}

#[cfg(feature = "desktop")]
struct Shared {
    state: State,
    next_id: u64,
    /// The stopped recording of a dictation whose text is its live text, for the last window.
    stopped: Option<(u64, Arc<Vec<i16>>)>,
    live_text: Option<(u64, EndedLive)>,
}

#[cfg(feature = "desktop")]
impl Shared {
    fn recording_id(&self) -> Option<u64> {
        match self.state {
            State::Recording { id, .. } => Some(id),
            _ => None,
        }
    }

    fn level(&self) -> Option<f64> {
        match &self.state {
            State::Recording { capture, .. } => capture.level(),
            _ => None,
        }
    }

    fn holds_stopped(&self, id: u64) -> bool {
        self.stopped.as_ref().is_some_and(|(of, _)| *of == id)
    }

    fn holds_live_text(&self, id: u64) -> bool {
        self.live_text.as_ref().is_some_and(|(of, _)| *of == id)
    }

    fn forget(&mut self, id: u64) {
        if self.holds_stopped(id) {
            self.stopped = None;
        }
        if self.holds_live_text(id) {
            self.live_text = None;
        }
    }

    fn dictation_runs(&self, id: u64) -> bool {
        match self.state {
            State::Recording { id: current, .. } | State::AtLimit { id: current, .. } => {
                current == id
            }
            State::Transcribing {
                id: current,
                transcription: Transcription::Dictation,
            } => current == id,
            _ => false,
        }
    }
}

/// What a transcription belongs to.
#[cfg(feature = "desktop")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Transcription {
    Dictation,
    Retry(RetryBy),
}

#[cfg(feature = "desktop")]
impl Transcription {
    fn inserts(self) -> bool {
        matches!(self, Self::Dictation | Self::Retry(RetryBy::Command))
    }
}

#[cfg(feature = "desktop")]
pub(crate) struct Parts {
    pub(crate) audio: Box<dyn AudioSource>,
    pub(crate) speech_detector: Box<dyn SpeechDetector>,
    /// `None` makes the live text at stop the dictation's text.
    pub(crate) final_server: Option<Box<dyn FinalServer>>,
    /// `None` turns the live preview off.
    pub(crate) live_server: Option<Box<dyn LiveServer>>,
    pub(crate) correction: Option<Box<dyn Correction>>,
    pub(crate) insertion: Box<dyn Insertion>,
    pub(crate) copying: Box<dyn Copying>,
    pub(crate) kept: Box<dyn KeptRecording>,
    pub(crate) notifier: Box<dyn Notifier>,
    pub(crate) overlay: Box<dyn Overlay>,
}

#[cfg(feature = "desktop")]
pub(crate) struct Session {
    parts: Parts,
    replacements: Vec<Replacement>,
    max_recording: Duration,
    shared: Mutex<Shared>,
    changed: Condvar,
}

#[cfg(feature = "desktop")]
impl Session {
    pub(crate) fn new(
        parts: Parts,
        replacements: Vec<Replacement>,
        max_recording: Duration,
    ) -> Arc<Self> {
        Arc::new(Self {
            parts,
            replacements,
            max_recording,
            shared: Mutex::new(Shared {
                state: State::Idle,
                next_id: 0,
                stopped: None,
                live_text: None,
            }),
            changed: Condvar::new(),
        })
    }

    pub(crate) fn toggle(self: &Arc<Self>) -> Outcome {
        let mut shared = self.lock();
        match mem::replace(&mut shared.state, State::Idle) {
            State::Idle => self.start(shared),
            State::Recording { id, capture } => {
                self.begin_transcribing(&mut shared, id);
                drop(shared);
                self.changed.notify_all();
                self.transcribe(id, stop(capture))
            }
            State::AtLimit { id, stopped } => {
                self.begin_transcribing(&mut shared, id);
                drop(shared);
                self.transcribe(id, stopped)
            }
            busy @ State::Transcribing { .. } => {
                shared.state = busy;
                drop(shared);
                self.refuse(Busy::Transcribing)
            }
            State::Finished(transcript) => Outcome::Done(transcript),
        }
    }

    /// Offers the retry of a recording kept before the session began; for one it cannot read or
    /// send, it notifies nothing and returns why.
    pub(crate) fn offer_kept_recording(&self) -> Result<(), String> {
        if self.parts.kept.recording()?.is_none() {
            return Ok(());
        }
        if self.text_is_live() {
            return Err(format!(
                "the recording kept for a retry at {} can be sent once [final] is configured again",
                self.parts.kept.place()
            ));
        }
        self.parts.notifier.kept();
        Ok(())
    }

    /// Sends the kept recording to the final server again; a retry by command inserts its final
    /// text, one by the notification puts it on the clipboard. A transcript kept for the next
    /// toggle gives way to it.
    pub(crate) fn retry(self: &Arc<Self>, by: RetryBy) -> Outcome {
        let mut shared = self.lock();
        let busy = match shared.state {
            State::Recording { .. } | State::AtLimit { .. } => Some(Busy::Recording),
            State::Transcribing { .. } => Some(Busy::Transcribing),
            State::Idle | State::Finished(_) => None,
        };
        if let Some(busy) = busy {
            drop(shared);
            return self.refuse(busy);
        }
        let Some(final_server) = &self.parts.final_server else {
            return Outcome::NoFinalServer;
        };
        let recording = match self.parts.kept.recording() {
            Ok(Some(recording)) => recording,
            Ok(None) => return Outcome::NothingToRetry,
            Err(reason) => {
                drop(shared);
                if by == RetryBy::Notification {
                    self.parts.notifier.unreadable(&reason);
                }
                return Outcome::KeptUnreadable(reason);
            }
        };
        let id = shared.next_id;
        shared.next_id += 1;
        shared.state = State::Transcribing {
            id,
            transcription: Transcription::Retry(by),
        };
        drop(shared);
        self.parts.notifier.retrying();
        let answer = final_server
            .transcribe(&recording)
            .map(|text| self.finished(&text, 0));
        let outcome = self.finish(id, || match answer {
            Ok(final_text) => {
                if by == RetryBy::Command {
                    self.parts.kept.discard();
                }
                Ok(final_text)
            }
            Err(NotTranscribed::NotSent(reason)) => Err(NoText::Failed(Failure::Recording(reason))),
            Err(NotTranscribed::Server(failure)) => Err(NoText::Failed(Failure::FinalServer {
                failure,
                kept: Ok(()),
            })),
        });
        if by == RetryBy::Notification
            && let Outcome::Done(transcript) = &outcome
        {
            let copied = match transcript {
                Ok(final_text) => match self.copy(&recording, &final_text.text) {
                    Ok(copied) => copied,
                    Err(not_copied) => return not_copied,
                },
                Err(_) => false,
            };
            self.notify(transcript, copied);
        }
        outcome
    }

    /// Discards the retried recording unless its final text could not be copied; a kept
    /// recording it cannot read counts as the retried one. Whether a text went on the clipboard.
    fn copy(&self, retried: &Recording, text: &str) -> Result<bool, Outcome> {
        let copied = insertable(text).map(|text| self.parts.copying.copy(text));
        let shared = self.lock();
        let still_kept = self
            .parts
            .kept
            .recording()
            .map_or(true, |kept| kept.as_ref() == Some(retried));
        if still_kept && !matches!(copied, Some(Err(_))) {
            self.parts.kept.discard();
        }
        drop(shared);
        match copied {
            Some(Ok(())) => {
                self.parts.notifier.copied();
                Ok(true)
            }
            None => {
                self.parts.notifier.blank();
                Ok(false)
            }
            Some(Err(reason)) => {
                self.parts.notifier.not_copied(&reason, still_kept);
                Err(Outcome::NotCopied {
                    reason,
                    kept: still_kept,
                })
            }
        }
    }

    /// Discards the running dictation; `None` when there is none.
    pub(crate) fn cancel(&self) -> Option<Cancelled> {
        let mut shared = self.lock();
        let (id, cancelled, overlaid) = match mem::replace(&mut shared.state, State::Idle) {
            State::Recording { id, capture } => {
                let _discarded = capture.stop();
                (id, Cancelled::Recording, true)
            }
            State::AtLimit { id, .. } => (id, Cancelled::Recording, true),
            State::Transcribing { id, transcription } => (
                id,
                Cancelled::FinalText,
                transcription == Transcription::Dictation,
            ),
            other @ (State::Idle | State::Finished(_)) => {
                shared.state = other;
                return None;
            }
        };
        shared.forget(id);
        if overlaid {
            self.parts.overlay.show(OverlayEvent::Cancelled);
        }
        drop(shared);
        self.changed.notify_all();
        Some(cancelled)
    }

    /// Holds a transcript whose toggle went away for the next toggle; false when a new dictation
    /// has already begun.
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
        match self.parts.audio.start() {
            Ok(capture) => {
                let id = shared.next_id;
                shared.next_id += 1;
                shared.state = State::Recording { id, capture };
                self.parts.overlay.show(OverlayEvent::Recording);
                drop(shared);
                self.parts.insertion.prepare();
                let session = Arc::clone(self);
                thread::spawn(move || session.watch_recording(id));
                if self.parts.live_server.is_some() {
                    let session = Arc::clone(self);
                    thread::spawn(move || {
                        if let Some(live_server) = &session.parts.live_server {
                            let ended = live_server.follow(&Followed {
                                session: &session,
                                id,
                            });
                            session.ended_live(id, ended);
                        }
                    });
                }
                Outcome::Started
            }
            Err(error) => {
                drop(shared);
                self.refuse(Refusal::CannotStart(error.to_string()))
            }
        }
    }

    fn refuse(&self, refusal: impl Into<Refusal>) -> Outcome {
        let refusal = refusal.into();
        self.parts.notifier.refused(&refusal);
        Outcome::Refused(refusal)
    }

    /// `delivered`: the text reached the cursor or the clipboard.
    fn notify(&self, transcript: &Transcript, delivered: bool) {
        match transcript {
            Err(NoText::Failed(failure)) => self.parts.notifier.failed(failure),
            Ok(final_text) if delivered => {
                if let Some(reason) = &final_text.incomplete {
                    self.parts.notifier.incomplete(reason);
                }
                if let Some(reason) = &final_text.uncorrected {
                    self.parts.notifier.uncorrected(reason);
                }
            }
            _ => {}
        }
    }

    fn text_is_live(&self) -> bool {
        self.parts.final_server.is_none()
    }

    fn begin_transcribing(&self, shared: &mut Shared, id: u64) {
        shared.state = State::Transcribing {
            id,
            transcription: Transcription::Dictation,
        };
        self.parts.overlay.show(OverlayEvent::Transcribing);
    }

    fn watch_recording(&self, id: u64) {
        let limit = Instant::now() + self.max_recording;
        let countdown_from = limit
            .checked_sub(countdown(self.max_recording))
            .unwrap_or(limit);
        let mut counting_down = false;
        let mut shared = self.lock();
        loop {
            if shared.recording_id() != Some(id) {
                return;
            }
            let now = Instant::now();
            if now >= limit {
                break;
            }
            if !counting_down && now >= countdown_from {
                counting_down = true;
                self.parts.overlay.show(OverlayEvent::LimitNear {
                    seconds: whole_seconds(limit - now),
                });
            }
            if let Some(dbfs) = shared.level() {
                self.parts.overlay.show(OverlayEvent::Level { dbfs });
            }
            let mut wake = (now + LEVEL_INTERVAL).min(limit);
            if !counting_down {
                wake = wake.min(countdown_from);
            }
            shared = self
                .changed
                .wait_timeout_while(shared, wake - now, |shared| {
                    shared.recording_id() == Some(id)
                })
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        match mem::replace(&mut shared.state, State::Idle) {
            State::Recording { capture, .. } => {
                let stopped = stop(capture);
                if let Ok(stopped) = &stopped {
                    self.hand_to_live(&mut shared, id, stopped);
                }
                shared.state = State::AtLimit { id, stopped };
                self.parts.overlay.show(OverlayEvent::AtLimit);
                drop(shared);
                self.changed.notify_all();
            }
            other => shared.state = other,
        }
    }

    /// Sends the recording and inserts its final text, unless a cancel discarded the
    /// dictation meanwhile; keeps what it sent when the final server failed.
    fn transcribe(self: &Arc<Self>, id: u64, stopped: Result<Stopped, Failure>) -> Outcome {
        let answer = match (stopped, &self.parts.final_server) {
            (Ok(stopped), Some(final_server)) => self.final_text(final_server.as_ref(), stopped),
            (Ok(stopped), None) => self
                .live_text_at_stop(id, stopped)
                .map_err(Unanswered::NoText),
            (Err(failure), _) => Err(Unanswered::NoText(NoText::Failed(failure))),
        };
        self.finish(id, || match answer {
            Ok(final_text) => Ok(final_text),
            Err(Unanswered::NoText(no_text)) => Err(no_text),
            Err(Unanswered::Failed(failure, recording)) => {
                Err(NoText::Failed(Failure::FinalServer {
                    failure,
                    kept: self.parts.kept.keep(&recording),
                }))
            }
        })
    }

    /// `settle` runs under the lock, so a cancel cannot slip in between.
    fn finish(self: &Arc<Self>, id: u64, settle: impl FnOnce() -> Transcript) -> Outcome {
        let mut shared = self.lock();
        let transcription = match shared.state {
            State::Transcribing {
                id: current,
                transcription,
            } if current == id => transcription,
            _ => return Outcome::Cancelled,
        };
        shared.state = State::Idle;
        shared.forget(id);
        let transcript = settle();
        let mut inserted = false;
        if transcription.inserts()
            && let Ok(final_text) = &transcript
            && let Some(text) = insertable(&final_text.text)
        {
            let session = Arc::clone(self);
            self.parts.insertion.insert(
                text,
                Box::new(move |what, copied| {
                    session
                        .parts
                        .notifier
                        .not_pasted(what, copied.as_ref().map(|&()| ()).map_err(String::as_str));
                }),
            );
            inserted = true;
        }
        if transcription == Transcription::Dictation {
            self.parts.overlay.show(match transcript {
                Ok(_) | Err(NoText::NoSpeech) => OverlayEvent::Done,
                Err(NoText::Failed(_)) => OverlayEvent::Failed,
            });
        }
        drop(shared);
        self.changed.notify_all();
        if transcription != Transcription::Retry(RetryBy::Notification) {
            self.notify(&transcript, inserted);
        }
        Outcome::Done(transcript)
    }

    fn final_text(
        &self,
        final_server: &dyn FinalServer,
        stopped: Stopped,
    ) -> Result<FinalText, Unanswered> {
        let Stopped {
            recording,
            glitches,
        } = stopped;
        let text = self.sent(final_server, recording)?;
        Ok(self.finished(&text, glitches))
    }

    /// The dictation's text from the live server: the live text after its last window, or as it
    /// stood at stop when that fails.
    fn live_text_at_stop(&self, id: u64, stopped: Stopped) -> Result<FinalText, NoText> {
        if stopped.recording.samples.is_empty() {
            return Err(NoText::Failed(Failure::NoAudio));
        }
        let mut shared = self.lock();
        if shared.dictation_runs(id) {
            self.hand_to_live(&mut shared, id, &stopped);
        }
        drop(shared);
        self.changed.notify_all();
        if self
            .parts
            .speech_detector
            .trimmed(stopped.recording)
            .is_none()
        {
            return Err(NoText::NoSpeech);
        }
        let ended = if self.parts.live_server.is_some() {
            let shared = self.lock();
            let mut shared = self
                .changed
                .wait_while(shared, |shared| {
                    shared.dictation_runs(id) && !shared.holds_live_text(id)
                })
                .unwrap_or_else(PoisonError::into_inner);
            if shared.holds_live_text(id) {
                shared
                    .live_text
                    .take()
                    .map_or_else(EndedLive::default, |(_, ended)| ended)
            } else {
                EndedLive::default()
            }
        } else {
            EndedLive::default()
        };
        let text = ended.live_text.whole();
        if text.is_empty() {
            return Err(NoText::Failed(Failure::NoLiveText(ended.missed)));
        }
        Ok(FinalText {
            incomplete: ended.missed,
            ..self.finished(&text, stopped.glitches)
        })
    }

    fn hand_to_live(&self, shared: &mut Shared, id: u64, stopped: &Stopped) {
        if self.text_is_live() && !shared.holds_stopped(id) && !shared.holds_live_text(id) {
            shared.stopped = Some((id, Arc::new(stopped.recording.samples.clone())));
        }
    }

    fn ended_live(&self, id: u64, ended: EndedLive) {
        if !self.text_is_live() {
            return;
        }
        let mut shared = self.lock();
        if shared.holds_stopped(id) {
            shared.stopped = None;
        }
        if shared.dictation_runs(id) {
            shared.live_text = Some((id, ended));
        }
        drop(shared);
        self.changed.notify_all();
    }

    fn finished(&self, text: &str, glitches: u32) -> FinalText {
        let (text, uncorrected) = match &self.parts.correction {
            Some(correction) if insertable(text).is_some() => match correction.correct(text) {
                Ok(corrected) => (corrected, None),
                Err(reason) => (text.to_owned(), Some(reason)),
            },
            _ => (text.to_owned(), None),
        };
        FinalText {
            text: replaced_and_filtered(&text, &self.replacements),
            glitches,
            uncorrected,
            incomplete: None,
        }
    }

    fn sent(
        &self,
        final_server: &dyn FinalServer,
        recording: Recording,
    ) -> Result<String, Unanswered> {
        if recording.samples.is_empty() {
            return Err(Unanswered::NoText(NoText::Failed(Failure::NoAudio)));
        }
        let recording = self
            .parts
            .speech_detector
            .trimmed(recording)
            .ok_or(Unanswered::NoText(NoText::NoSpeech))?;
        match final_server.transcribe(&recording) {
            Ok(text) => Ok(text),
            Err(NotTranscribed::NotSent(reason)) => Err(Unanswered::NoText(NoText::Failed(
                Failure::Recording(reason),
            ))),
            Err(NotTranscribed::Server(failure)) => Err(Unanswered::Failed(failure, recording)),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The recording of one dictation as its live server follows it.
#[cfg(feature = "desktop")]
struct Followed<'a> {
    session: &'a Session,
    id: u64,
}

#[cfg(feature = "desktop")]
impl Followed<'_> {
    fn records(&self, shared: &Shared) -> bool {
        shared.recording_id() == Some(self.id)
    }
}

#[cfg(feature = "desktop")]
impl LiveRecording for Followed<'_> {
    fn recorded(&self, from: usize) -> Option<Vec<i16>> {
        match &self.session.lock().state {
            State::Recording { id, capture } if *id == self.id => Some(capture.recorded(from)),
            _ => None,
        }
    }

    fn records_until(&self, until: Instant) -> bool {
        let shared = self.session.lock();
        let timeout = until.saturating_duration_since(Instant::now());
        let shared = self
            .session
            .changed
            .wait_timeout_while(shared, timeout, |shared| self.records(shared))
            .unwrap_or_else(PoisonError::into_inner)
            .0;
        self.records(&shared)
    }

    fn rest(&self, from: usize) -> Option<Vec<i16>> {
        if !self.session.text_is_live() {
            return None;
        }
        let shared = self.session.lock();
        let shared = self
            .session
            .changed
            .wait_while(shared, |shared| {
                shared.dictation_runs(self.id) && !shared.holds_stopped(self.id)
            })
            .unwrap_or_else(PoisonError::into_inner);
        let (of, samples) = shared.stopped.as_ref()?;
        (*of == self.id).then(|| samples.get(from..).unwrap_or_default().to_vec())
    }

    fn show(&self, live_text: &LiveText) {
        let shared = self.session.lock();
        if self.records(&shared) {
            self.session.parts.overlay.show(OverlayEvent::LiveText {
                agreed: shown_end(&live_text.agreed, SHOWN_LIVE_TEXT),
                tentative: shown_end(&live_text.tentative, SHOWN_LIVE_TEXT),
            });
        }
    }
}

#[cfg(feature = "desktop")]
enum Unanswered {
    NoText(NoText),
    /// The final server failed on the recording it was sent.
    Failed(ServerFailure, Recording),
}

#[cfg(feature = "desktop")]
fn stop(capture: Box<dyn Capture>) -> Result<Stopped, Failure> {
    capture
        .stop()
        .map_err(|error| Failure::Recording(error.to_string()))
}

#[cfg(feature = "desktop")]
#[cfg(test)]
mod tests {
    use std::ops::Range;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{
        AudioSource, Busy, Cancelled, Copying, Correction, EndedLive, Failure, FinalServer,
        FinalText, KeptRecording, LiveRecording, LiveServer, LiveText, NoPaste, NoText, NotPasted,
        NotTranscribed, Outcome, OverlayEvent, Parts, Recording, Refusal, Replacement, RetryBy,
        SHOWN_LIVE_TEXT, SPEECH_MARGIN, ServerFailure, Session, SpeechDetector, Stopped,
        Transcript, countdown, insertable, replaced, shown_end, without_repeated_last_sentence,
    };
    use crate::test_support::{
        BrokenMicrophone, FakeFinalServer, FakeInsertion, FakeKeptRecording, FakeMicrophone,
        FakeOverlay, MicrophoneThatStops, Notice, Watched, parts, test_session,
        test_session_inserting, wait_until,
    };

    const NO_LIMIT: Duration = Duration::from_secs(3600);
    const WAIT: Duration = Duration::from_secs(10);
    const SECOND: usize = Recording::SAMPLE_RATE as usize;

    fn ended(transcript: Transcript) -> Outcome {
        Outcome::Done(transcript)
    }

    fn text(text: &str) -> Outcome {
        ended(Ok(FinalText {
            text: text.to_owned(),
            glitches: 0,
            uncorrected: None,
            incomplete: None,
        }))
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

    fn unreachable(reason: &str) -> Failure {
        Failure::FinalServer {
            failure: ServerFailure::Unreachable(reason.to_owned()),
            kept: Ok(()),
        }
    }

    fn spoken(samples: &[i16]) -> Recording {
        Recording {
            samples: samples.to_vec(),
        }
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
    fn a_dictation_that_starts_gets_the_insertion_ready_for_its_final_text() {
        let (microphone, _events) = FakeMicrophone::new(vec![7; 100]);
        let insertion = FakeInsertion::default();
        let prepared = insertion.prepared.clone();
        let session = test_session_inserting(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[Ok("fine")])),
            insertion,
            Duration::from_secs(3600),
        );

        let before = *prepared.lock().unwrap();
        session.toggle();
        let started = *prepared.lock().unwrap();
        session.toggle();

        assert_eq!((before, started), (0, 1));
        assert_eq!(*prepared.lock().unwrap(), 1);
    }

    #[test]
    fn a_final_text_the_insertion_leaves_on_the_clipboard_is_notified_with_the_reason() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let held = NotPasted::Whole(NoPaste::ModifierHeld { seconds: 3 });
        let watched = Watched::of_inserting(
            FakeInsertion::not_pasting(held),
            parts(
                Box::new(microphone),
                Box::new(FakeFinalServer::answering(&[Ok("held")])),
            ),
            Vec::new(),
            NO_LIMIT,
        );

        watched.dictate();

        assert_eq!(watched.inserted(), ["held"]);
        assert_eq!(
            watched.notices(),
            [Notice::NotPasted {
                what: held,
                copied: Ok(())
            }]
        );
    }

    #[test]
    fn a_retry_by_command_whose_final_text_the_insertion_leaves_on_the_clipboard_says_why() {
        let (microphone, _events) = FakeMicrophone::new(vec![1, 2]);
        let final_server = FakeFinalServer::answering(&[Err("connection refused"), Ok("back")]);
        let kept = FakeKeptRecording::default();
        let watched = Watched::keeping_inserting(
            FakeInsertion::not_pasting(NotPasted::Whole(NoPaste::KeysUnknown)),
            Box::new(microphone),
            Box::new(final_server),
            &kept,
        );
        watched.dictate();

        assert_eq!(watched.session.retry(RetryBy::Command), text("back"));

        assert_eq!(
            watched.notices(),
            [
                Notice::Failed(unreachable("connection refused")),
                Notice::Retrying,
                Notice::NotPasted {
                    what: NotPasted::Whole(NoPaste::KeysUnknown),
                    copied: Ok(())
                },
            ]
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
        assert_eq!(session.toggle(), failed(unreachable("connection refused")));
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
            Outcome::Done(Ok(FinalText {
                text: "glitchy".to_owned(),
                glitches: 5,
                uncorrected: None,
                incomplete: None,
            }))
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
            assert!(matches!(session.toggle(), Outcome::Done(Err(_))));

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

        assert!(!session.keep(Ok(FinalText {
            text: "late".to_owned(),
            glitches: 0,
            uncorrected: None,
            incomplete: None,
        })));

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
        fn segments(&self, _samples: &[i16]) -> Vec<Range<usize>> {
            vec![self.0.clone()]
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
                Parts {
                    speech_detector: Box::new(HearingSpeechIn(span.clone())),
                    ..parts(Box::new(microphone), Box::new(final_server))
                },
                Vec::new(),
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
            Parts {
                insertion: Box::new(insertion),
                ..parts(Box::new(microphone), Box::new(final_server))
            },
            replacements(pairs),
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

    #[test]
    fn a_failed_final_request_inserts_nothing_keeps_the_audio_it_sent_and_notifies_the_reason() {
        let (microphone, _events) =
            FakeMicrophone::new([vec![0; SECOND], vec![9; SECOND]].concat());
        let final_server = FakeFinalServer::answering(&[Err("connection refused")]);
        let received = final_server.received.clone();
        let kept = FakeKeptRecording::default();
        let watched = Watched::keeping(Box::new(microphone), Box::new(final_server), &kept);

        assert_eq!(watched.dictate(), failed(unreachable("connection refused")));

        assert_eq!(watched.inserted(), Vec::<String>::new());
        assert_eq!(kept.current().as_ref(), received.lock().unwrap().first());
        assert_eq!(
            kept.current().unwrap().samples.len(),
            SPEECH_MARGIN + SECOND,
            "the trimmed audio"
        );
        assert_eq!(
            watched.notices(),
            [Notice::Failed(unreachable("connection refused"))]
        );
    }

    #[test]
    fn a_retry_sends_the_kept_recording_again_inserts_its_final_text_and_discards_it() {
        let (microphone, events) = FakeMicrophone::new(vec![1, 2]);
        let final_server = FakeFinalServer::answering(&[Err("connection refused"), Ok("back")]);
        let received = final_server.received.clone();
        let kept = FakeKeptRecording::default();
        let watched = Watched::keeping(Box::new(microphone), Box::new(final_server), &kept);
        watched.dictate();

        assert_eq!(watched.session.retry(RetryBy::Command), text("back"));

        assert_eq!(
            *received.lock().unwrap(),
            [spoken(&[1, 2]), spoken(&[1, 2])]
        );
        assert_eq!(watched.inserted(), ["back"]);
        assert_eq!(kept.current(), None);
        assert_eq!(
            watched.notices(),
            [
                Notice::Failed(unreachable("connection refused")),
                Notice::Retrying
            ]
        );
        assert_eq!(
            events.try_iter().collect::<Vec<_>>(),
            ["start", "stop"],
            "the retry records nothing"
        );
        assert_eq!(watched.session.toggle(), Outcome::Started, "ready again");
    }

    #[test]
    fn a_retried_final_text_gets_the_replacements_and_the_repeat_filter() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[
            Err("connection refused"),
            Ok("Ich nutze Cloud Code. Ich nutze Cloud Code."),
        ]);
        let watched = Watched::of(
            parts(Box::new(microphone), Box::new(final_server)),
            vec![Replacement::new("Cloud Code", "Claude Code").unwrap()],
            NO_LIMIT,
        );
        watched.dictate();

        assert_eq!(
            watched.session.retry(RetryBy::Command),
            text("Ich nutze Claude Code.")
        );
        assert_eq!(watched.inserted(), ["Ich nutze Claude Code."]);
    }

    #[test]
    fn a_successful_dictation_keeps_no_recording() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let kept = FakeKeptRecording::default();
        let watched = Watched::keeping(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[Ok("fine")])),
            &kept,
        );

        assert_eq!(watched.dictate(), text("fine"));

        assert_eq!(kept.current(), None);
        assert_eq!(
            watched.notices(),
            Vec::<Notice>::new(),
            "a success shows nothing"
        );
    }

    #[test]
    fn a_retry_that_fails_again_keeps_the_recording_and_notifies_again() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server =
            FakeFinalServer::answering(&[Err("connection refused"), Err("still down")]);
        let kept = FakeKeptRecording::default();
        let watched = Watched::keeping(Box::new(microphone), Box::new(final_server), &kept);
        watched.dictate();

        assert_eq!(
            watched.session.retry(RetryBy::Command),
            failed(unreachable("still down"))
        );

        assert_eq!(kept.current(), Some(spoken(&[1])));
        assert_eq!(watched.inserted(), Vec::<String>::new());
        assert_eq!(
            watched.notices(),
            [
                Notice::Failed(unreachable("connection refused")),
                Notice::Retrying,
                Notice::Failed(unreachable("still down")),
            ]
        );
    }

    #[test]
    fn a_retry_from_the_notification_that_fails_again_notifies_once() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let kept = FakeKeptRecording::holding(spoken(&[7]));
        let watched = Watched::keeping(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[Err("still down")])),
            &kept,
        );

        assert_eq!(
            watched.session.retry(RetryBy::Notification),
            failed(unreachable("still down"))
        );

        assert_eq!(
            watched.notices(),
            [Notice::Retrying, Notice::Failed(unreachable("still down"))]
        );
        assert_eq!(watched.copied(), Vec::<String>::new());
        assert_eq!(kept.current(), Some(spoken(&[7])));
    }

    #[test]
    fn a_cancel_during_a_retry_discards_that_attempt_and_keeps_the_recording() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let (final_server, release) =
            FakeFinalServer::answering(&[Err("connection refused"), Ok("discarded")]).held();
        let received = final_server.received.clone();
        let kept = FakeKeptRecording::default();
        let watched = Watched::keeping(Box::new(microphone), Box::new(final_server), &kept);
        watched.session.toggle();
        let stopping = thread::spawn({
            let session = watched.session.clone();
            move || session.toggle()
        });
        release.send(()).unwrap();
        stopping.join().unwrap();
        let retrying = thread::spawn({
            let session = watched.session.clone();
            move || session.retry(RetryBy::Command)
        });
        wait_until(|| received.lock().unwrap().len() == 2);

        assert_eq!(watched.session.cancel(), Some(Cancelled::FinalText));
        release.send(()).unwrap();

        assert_eq!(retrying.join().unwrap(), Outcome::Cancelled);
        assert_eq!(kept.current(), Some(spoken(&[1])));
        assert_eq!(watched.inserted(), Vec::<String>::new());
        assert_eq!(
            watched.notices(),
            [
                Notice::Failed(unreachable("connection refused")),
                Notice::Retrying
            ],
            "the cancel notifies nothing"
        );
    }

    #[test]
    fn a_retry_without_a_kept_recording_has_nothing_to_retry_and_notifies_nothing() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[]);
        let received = final_server.received.clone();
        let kept = FakeKeptRecording::default();
        let watched = Watched::keeping(Box::new(microphone), Box::new(final_server), &kept);

        assert_eq!(
            watched.session.retry(RetryBy::Command),
            Outcome::NothingToRetry
        );

        assert!(received.lock().unwrap().is_empty());
        assert_eq!(watched.notices(), Vec::<Notice>::new());
        assert_eq!(
            watched.session.toggle(),
            Outcome::Started,
            "ready as before"
        );
    }

    #[test]
    fn a_retry_during_a_recording_or_a_transcription_is_refused_as_busy_and_notified() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let (final_server, release) = FakeFinalServer::answering(&[Ok("first")]).held();
        let received = final_server.received.clone();
        let kept = FakeKeptRecording::holding(spoken(&[7]));
        let watched = Watched::keeping(Box::new(microphone), Box::new(final_server), &kept);
        watched.session.toggle();

        assert_eq!(
            watched.session.retry(RetryBy::Command),
            Outcome::Refused(Refusal::Busy(Busy::Recording))
        );
        let stopping = thread::spawn({
            let session = watched.session.clone();
            move || session.toggle()
        });
        wait_until(|| !received.lock().unwrap().is_empty());
        assert_eq!(
            watched.session.retry(RetryBy::Command),
            Outcome::Refused(Refusal::Busy(Busy::Transcribing))
        );
        release.send(()).unwrap();

        assert_eq!(stopping.join().unwrap(), text("first"));
        assert_eq!(
            watched.notices(),
            [
                Notice::Refused(Refusal::Busy(Busy::Recording)),
                Notice::Refused(Refusal::Busy(Busy::Transcribing)),
            ]
        );
        assert_eq!(kept.current(), Some(spoken(&[7])), "left alone");
    }

    #[test]
    fn a_refused_toggle_and_a_failed_recording_notify() {
        let kept = FakeKeptRecording::default();
        let unanswered = || Box::new(FakeFinalServer::answering(&[]));
        let broken = Watched::keeping(Box::new(BrokenMicrophone), unanswered(), &kept);
        broken.session.toggle();
        assert_eq!(
            broken.notices(),
            [Notice::Refused(Refusal::CannotStart(
                "no input device".to_owned()
            ))]
        );

        let stops = Watched::keeping(Box::new(MicrophoneThatStops), unanswered(), &kept);
        stops.dictate();
        assert_eq!(
            stops.notices(),
            [Notice::Failed(Failure::Recording(
                "the device is gone".to_owned()
            ))]
        );

        let (silent, _events) = FakeMicrophone::new(Vec::new());
        let silent = Watched::keeping(Box::new(silent), unanswered(), &kept);
        silent.dictate();
        assert_eq!(silent.notices(), [Notice::Failed(Failure::NoAudio)]);

        assert_eq!(kept.current(), None, "nothing to send again");
    }

    #[test]
    fn a_toggle_refused_during_a_transcription_notifies() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let (final_server, release) = FakeFinalServer::answering(&[Ok("first")]).held();
        let received = final_server.received.clone();
        let kept = FakeKeptRecording::default();
        let watched = Watched::keeping(Box::new(microphone), Box::new(final_server), &kept);
        watched.session.toggle();
        let stopping = thread::spawn({
            let session = watched.session.clone();
            move || session.toggle()
        });
        wait_until(|| !received.lock().unwrap().is_empty());

        watched.session.toggle();
        release.send(()).unwrap();
        stopping.join().unwrap();

        assert_eq!(
            watched.notices(),
            [Notice::Refused(Refusal::Busy(Busy::Transcribing))]
        );
    }

    #[test]
    fn a_recording_without_speech_notifies_nothing_and_keeps_nothing() {
        let (microphone, _events) = FakeMicrophone::new(vec![0; SECOND]);
        let kept = FakeKeptRecording::default();
        let watched = Watched::keeping(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[])),
            &kept,
        );

        assert_eq!(watched.dictate(), no_speech());

        assert_eq!(watched.notices(), Vec::<Notice>::new());
        assert_eq!(kept.current(), None);
    }

    #[test]
    fn a_later_successful_dictation_or_a_failed_recording_leaves_the_kept_recording_alone() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Err("connection refused"), Ok("fine")]);
        let kept = FakeKeptRecording::default();
        let watched = Watched::keeping(Box::new(microphone), Box::new(final_server), &kept);
        watched.dictate();

        assert_eq!(watched.dictate(), text("fine"));
        assert_eq!(kept.current(), Some(spoken(&[1])));

        let kept_before = FakeKeptRecording::holding(spoken(&[7]));
        let stops = Watched::keeping(
            Box::new(MicrophoneThatStops),
            Box::new(FakeFinalServer::answering(&[])),
            &kept_before,
        );
        stops.dictate();
        assert_eq!(kept_before.current(), Some(spoken(&[7])));
    }

    #[test]
    fn the_next_failed_final_request_replaces_the_kept_recording() {
        let (microphone, _events) = FakeMicrophone::new(vec![2]);
        let kept = FakeKeptRecording::holding(spoken(&[1]));
        let watched = Watched::keeping(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[Err("connection refused")])),
            &kept,
        );

        watched.dictate();

        assert_eq!(kept.current(), Some(spoken(&[2])));
    }

    #[test]
    fn a_cancel_during_a_failing_transcription_keeps_nothing_and_notifies_nothing() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let (final_server, release) =
            FakeFinalServer::answering(&[Err("connection refused")]).held();
        let received = final_server.received.clone();
        let kept = FakeKeptRecording::default();
        let watched = Watched::keeping(Box::new(microphone), Box::new(final_server), &kept);
        watched.session.toggle();
        let stopping = thread::spawn({
            let session = watched.session.clone();
            move || session.toggle()
        });
        wait_until(|| !received.lock().unwrap().is_empty());

        watched.session.cancel();
        release.send(()).unwrap();

        assert_eq!(stopping.join().unwrap(), Outcome::Cancelled);
        assert_eq!(kept.current(), None);
        assert_eq!(watched.notices(), Vec::<Notice>::new());
    }

    #[test]
    fn a_retry_takes_the_place_of_a_transcript_kept_for_the_next_toggle() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Err("connection refused"), Ok("back")]);
        let kept = FakeKeptRecording::default();
        let watched = Watched::keeping(Box::new(microphone), Box::new(final_server), &kept);
        let Outcome::Done(transcript) = watched.dictate() else {
            panic!("the stop ends the dictation");
        };
        watched.session.keep(transcript);

        assert_eq!(watched.session.retry(RetryBy::Command), text("back"));

        assert!(!watched.session.holds_a_transcript());
    }

    struct BrokenKeeper;

    impl KeptRecording for BrokenKeeper {
        fn keep(&self, _recording: &Recording) -> Result<(), String> {
            Err("no space left on device".to_owned())
        }

        fn recording(&self) -> Result<Option<Recording>, String> {
            Err("cannot read the kept recording: permission denied".to_owned())
        }

        fn discard(&self) {}

        fn place(&self) -> String {
            "a broken place".to_owned()
        }
    }

    fn keeping_nothing(
        microphone: FakeMicrophone,
        final_server: FakeFinalServer,
    ) -> (Watched, Arc<Mutex<Vec<Recording>>>) {
        let received = final_server.received.clone();
        let watched = Watched::of(
            Parts {
                kept: Box::new(BrokenKeeper),
                ..parts(Box::new(microphone), Box::new(final_server))
            },
            Vec::new(),
            NO_LIMIT,
        );
        (watched, received)
    }

    #[test]
    fn a_failed_final_request_whose_recording_cannot_be_kept_notifies_why() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let (watched, _received) = keeping_nothing(
            microphone,
            FakeFinalServer::answering(&[Err("connection refused")]),
        );
        let not_kept = Failure::FinalServer {
            failure: ServerFailure::Unreachable("connection refused".to_owned()),
            kept: Err("no space left on device".to_owned()),
        };

        assert_eq!(watched.dictate(), failed(not_kept.clone()));

        assert_eq!(watched.notices(), [Notice::Failed(not_kept)]);
    }

    #[test]
    fn a_retry_whose_kept_recording_cannot_be_read_says_why_and_sends_and_notifies_nothing() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let (watched, received) = keeping_nothing(microphone, FakeFinalServer::answering(&[]));

        assert_eq!(
            watched.session.retry(RetryBy::Command),
            Outcome::KeptUnreadable("cannot read the kept recording: permission denied".to_owned())
        );

        assert!(received.lock().unwrap().is_empty());
        assert_eq!(watched.notices(), Vec::<Notice>::new());
        assert_eq!(
            watched.session.toggle(),
            Outcome::Started,
            "ready as before"
        );
    }

    struct Unsendable;

    impl FinalServer for Unsendable {
        fn transcribe(&self, _recording: &Recording) -> Result<String, NotTranscribed> {
            Err(NotTranscribed::NotSent("too many samples".to_owned()))
        }
    }

    #[test]
    fn a_recording_that_does_not_fit_in_a_request_fails_the_recording_and_is_not_kept() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let kept = FakeKeptRecording::default();
        let watched = Watched::keeping(Box::new(microphone), Box::new(Unsendable), &kept);

        assert_eq!(watched.dictate(), recording_failed("too many samples"));

        assert_eq!(kept.current(), None);
        assert_eq!(
            watched.notices(),
            [Notice::Failed(Failure::Recording(
                "too many samples".to_owned()
            ))]
        );
    }

    #[test]
    fn a_retry_while_a_recording_waits_at_the_limit_is_refused_and_the_next_toggle_sends_it() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let kept = FakeKeptRecording::holding(spoken(&[7]));
        let watched = Watched::of(
            Parts {
                kept: Box::new(kept.clone()),
                ..parts(
                    Box::new(microphone),
                    Box::new(FakeFinalServer::answering(&[Ok("at the limit")])),
                )
            },
            Vec::new(),
            Duration::from_millis(50),
        );
        watched.session.toggle();
        wait_until(|| watched.session.waits_at_the_limit());

        assert_eq!(
            watched.session.retry(RetryBy::Command),
            Outcome::Refused(Refusal::Busy(Busy::Recording))
        );

        assert_eq!(kept.current(), Some(spoken(&[7])), "left alone");
        assert_eq!(watched.session.toggle(), text("at the limit"));
    }

    #[test]
    fn a_retry_from_the_notification_copies_its_final_text_instead_of_inserting_it() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let kept = FakeKeptRecording::holding(spoken(&[7]));
        let watched = Watched::keeping(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[Ok("back")])),
            &kept,
        );

        assert_eq!(watched.session.retry(RetryBy::Notification), text("back"));

        assert_eq!(watched.copied(), ["back"]);
        assert_eq!(watched.inserted(), Vec::<String>::new());
        assert_eq!(watched.notices(), [Notice::Retrying, Notice::Copied]);
        assert_eq!(kept.current(), None);
    }

    #[test]
    fn a_retry_from_the_notification_copies_the_final_text_as_it_would_be_inserted() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let kept = FakeKeptRecording::holding(spoken(&[7]));
        let watched = Watched::of(
            Parts {
                kept: Box::new(kept.clone()),
                ..parts(
                    Box::new(microphone),
                    Box::new(FakeFinalServer::answering(&[Ok(
                        "\u{7}Copper dictate.\nDone. Done.",
                    )])),
                )
            },
            vec![Replacement::new("copper dictate", "copper-dictate").unwrap()],
            NO_LIMIT,
        );

        watched.session.retry(RetryBy::Notification);

        assert_eq!(watched.copied(), ["copper-dictate. Done."]);
    }

    #[test]
    fn a_retry_from_the_notification_whose_final_text_cannot_be_copied_keeps_the_recording_and_says_why()
     {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let kept = FakeKeptRecording::holding(spoken(&[7]));
        let watched = Watched::keeping_inserting(
            FakeInsertion::not_copying(),
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[Ok("back")])),
            &kept,
        );

        assert_eq!(
            watched.session.retry(RetryBy::Notification),
            not_copied(true)
        );

        assert_eq!(kept.current(), Some(spoken(&[7])));
        assert_eq!(
            watched.notices(),
            [Notice::Retrying, notice_not_copied(true)]
        );
    }

    fn not_copied(kept: bool) -> Outcome {
        Outcome::NotCopied {
            reason: FakeInsertion::NOT_COPIED.to_owned(),
            kept,
        }
    }

    fn notice_not_copied(kept: bool) -> Notice {
        Notice::NotCopied {
            reason: FakeInsertion::NOT_COPIED.to_owned(),
            kept,
        }
    }

    /// Reads its recording once; every later read fails.
    struct ReadOnce {
        kept: FakeKeptRecording,
        read: AtomicBool,
    }

    impl KeptRecording for ReadOnce {
        fn keep(&self, recording: &Recording) -> Result<(), String> {
            self.kept.keep(recording)
        }

        fn recording(&self) -> Result<Option<Recording>, String> {
            if self.read.swap(true, Ordering::SeqCst) {
                return Err("cannot read the kept recording: permission denied".to_owned());
            }
            self.kept.recording()
        }

        fn discard(&self) {
            self.kept.discard();
        }

        fn place(&self) -> String {
            self.kept.place()
        }
    }

    fn retried_from_the_notification_and_then_unreadable(
        insertion: FakeInsertion,
    ) -> (Outcome, Watched, FakeKeptRecording) {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let kept = FakeKeptRecording::holding(spoken(&[7]));
        let watched = Watched::of_inserting(
            insertion,
            Parts {
                kept: Box::new(ReadOnce {
                    kept: kept.clone(),
                    read: AtomicBool::new(false),
                }),
                ..parts(
                    Box::new(microphone),
                    Box::new(FakeFinalServer::answering(&[Ok("back")])),
                )
            },
            Vec::new(),
            NO_LIMIT,
        );
        let outcome = watched.session.retry(RetryBy::Notification);
        (outcome, watched, kept)
    }

    #[test]
    fn a_kept_recording_unreadable_after_its_retry_counts_as_kept_when_the_copy_fails() {
        let (outcome, watched, kept) =
            retried_from_the_notification_and_then_unreadable(FakeInsertion::not_copying());

        assert_eq!(outcome, not_copied(true));
        assert_eq!(
            watched.notices(),
            [Notice::Retrying, notice_not_copied(true)]
        );
        assert_eq!(kept.current(), Some(spoken(&[7])));
    }

    #[test]
    fn a_kept_recording_unreadable_after_its_retry_is_discarded_once_the_text_is_copied() {
        let (outcome, watched, kept) =
            retried_from_the_notification_and_then_unreadable(FakeInsertion::default());

        assert_eq!(outcome, text("back"));
        assert_eq!(watched.notices(), [Notice::Retrying, Notice::Copied]);
        assert_eq!(kept.current(), None);
    }

    #[test]
    fn a_retry_from_the_notification_whose_final_text_is_blank_copies_nothing_discards_the_recording_and_says_so()
     {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let kept = FakeKeptRecording::holding(spoken(&[7]));
        let watched = Watched::keeping(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[Ok(" \n ")])),
            &kept,
        );

        watched.session.retry(RetryBy::Notification);

        assert_eq!(watched.copied(), Vec::<String>::new());
        assert_eq!(watched.notices(), [Notice::Retrying, Notice::Blank]);
        assert_eq!(kept.current(), None);
    }

    #[test]
    fn a_retry_by_command_inserts_its_final_text_and_copies_nothing() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let kept = FakeKeptRecording::holding(spoken(&[7]));
        let watched = Watched::keeping(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[Ok("printed")])),
            &kept,
        );

        assert_eq!(watched.session.retry(RetryBy::Command), text("printed"));

        assert_eq!(watched.inserted(), ["printed"]);
        assert_eq!(watched.copied(), Vec::<String>::new());
        assert_eq!(watched.notices(), [Notice::Retrying]);
        assert_eq!(kept.current(), None);
    }

    /// Hands out how each copy ends, for the test to say when it is made.
    struct HeldCopying(Sender<Sender<Result<(), String>>>);

    impl Copying for HeldCopying {
        fn copy(&self, _text: String) -> Result<(), String> {
            let (copied, answer) = mpsc::channel();
            self.0.send(copied).unwrap();
            answer.recv().unwrap()
        }
    }

    /// A retry from the notification whose copy waits for the test, with a dictation that fails
    /// and keeps a newer recording while it waits.
    fn copying_while_a_newer_failure_is_kept(
        answered: Result<(), String>,
    ) -> (Outcome, Watched, FakeKeptRecording) {
        let (microphone, _events) = FakeMicrophone::new(vec![2]);
        let kept = FakeKeptRecording::holding(spoken(&[7]));
        let (copies, copying) = mpsc::channel();
        let watched = Watched::build(|insertion, _copying, notifier| {
            Session::new(
                Parts {
                    kept: Box::new(kept.clone()),
                    insertion,
                    copying: Box::new(HeldCopying(copies)),
                    notifier,
                    ..parts(
                        Box::new(microphone),
                        Box::new(FakeFinalServer::answering(&[Ok("retried"), Err("down")])),
                    )
                },
                Vec::new(),
                NO_LIMIT,
            )
        });
        let retrying = thread::spawn({
            let session = watched.session.clone();
            move || session.retry(RetryBy::Notification)
        });
        let answer = copying.recv_timeout(WAIT).unwrap();
        watched.dictate();
        assert_eq!(kept.current(), Some(spoken(&[2])));

        answer.send(answered).unwrap();

        (retrying.join().unwrap(), watched, kept)
    }

    #[test]
    fn a_recording_kept_while_the_notifications_retry_copies_is_not_discarded_by_it() {
        let (outcome, watched, kept) = copying_while_a_newer_failure_is_kept(Ok(()));

        assert_eq!(outcome, text("retried"));
        assert_eq!(
            kept.current(),
            Some(spoken(&[2])),
            "the newer recording stays"
        );
        assert_eq!(
            watched.notices(),
            [
                Notice::Retrying,
                Notice::Failed(unreachable("down")),
                Notice::Copied
            ]
        );
    }

    #[test]
    fn a_retry_whose_recording_a_newer_failure_replaced_says_its_text_is_not_copied_nor_kept() {
        let (outcome, watched, kept) =
            copying_while_a_newer_failure_is_kept(Err("no seat".to_owned()));

        assert_eq!(
            outcome,
            Outcome::NotCopied {
                reason: "no seat".to_owned(),
                kept: false
            }
        );
        assert_eq!(
            watched.notices(),
            [
                Notice::Retrying,
                Notice::Failed(unreachable("down")),
                Notice::NotCopied {
                    reason: "no seat".to_owned(),
                    kept: false
                }
            ]
        );
        assert_eq!(kept.current(), Some(spoken(&[2])));
    }

    #[test]
    fn a_session_that_begins_with_a_kept_recording_offers_its_retry() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let kept = FakeKeptRecording::holding(spoken(&[7]));
        let watched = Watched::keeping(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[])),
            &kept,
        );

        assert_eq!(watched.session.offer_kept_recording(), Ok(()));

        assert_eq!(watched.notices(), [Notice::Kept]);
    }

    #[test]
    fn a_session_that_begins_without_a_kept_recording_offers_no_retry() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let kept = FakeKeptRecording::default();
        let watched = Watched::keeping(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[])),
            &kept,
        );

        assert_eq!(watched.session.offer_kept_recording(), Ok(()));

        assert_eq!(watched.notices(), []);
    }

    #[test]
    fn a_session_that_begins_with_a_kept_recording_it_cannot_read_gives_the_reason() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let (watched, _received) = keeping_nothing(microphone, FakeFinalServer::answering(&[]));

        assert_eq!(
            watched.session.offer_kept_recording(),
            Err("cannot read the kept recording: permission denied".to_owned())
        );

        assert_eq!(watched.notices(), []);
    }

    #[test]
    fn a_retry_from_the_notification_whose_kept_recording_cannot_be_read_notifies_why() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let (watched, received) = keeping_nothing(microphone, FakeFinalServer::answering(&[]));
        let reason = "cannot read the kept recording: permission denied";

        assert_eq!(
            watched.session.retry(RetryBy::Notification),
            Outcome::KeptUnreadable(reason.to_owned())
        );

        assert!(received.lock().unwrap().is_empty());
        assert_eq!(watched.notices(), [Notice::Unreadable(reason.to_owned())]);
    }

    fn overlaid(
        audio: Box<dyn AudioSource>,
        final_server: Box<dyn FinalServer>,
        max_recording: Duration,
    ) -> (Arc<Session>, FakeOverlay) {
        let overlay = FakeOverlay::default();
        let session = Session::new(
            Parts {
                overlay: Box::new(overlay.clone()),
                ..parts(audio, final_server)
            },
            Vec::new(),
            max_recording,
        );
        (session, overlay)
    }

    /// The events but the levels, which come as long as the microphone records.
    fn states(overlay: &FakeOverlay) -> Vec<OverlayEvent> {
        overlay
            .events()
            .into_iter()
            .filter(|event| !matches!(event, OverlayEvent::Level { .. }))
            .collect()
    }

    #[test]
    fn a_stopped_dictation_shows_recording_then_transcribing_then_done() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Ok("hello")]);
        let (session, overlay) = overlaid(Box::new(microphone), Box::new(final_server), NO_LIMIT);

        session.toggle();
        session.toggle();

        assert_eq!(
            states(&overlay),
            [
                OverlayEvent::Recording,
                OverlayEvent::Transcribing,
                OverlayEvent::Done
            ]
        );
    }

    #[test]
    fn a_dictation_without_speech_ends_the_overlay_with_done() {
        let (microphone, _events) = FakeMicrophone::new(vec![0]);
        let (session, overlay) = overlaid(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[])),
            NO_LIMIT,
        );

        session.toggle();
        assert_eq!(session.toggle(), no_speech());

        assert_eq!(states(&overlay).last(), Some(&OverlayEvent::Done));
    }

    #[test]
    fn a_cancelled_recording_shows_recording_then_cancelled() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let (session, overlay) = overlaid(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[])),
            NO_LIMIT,
        );

        session.toggle();
        session.cancel();

        assert_eq!(
            states(&overlay),
            [OverlayEvent::Recording, OverlayEvent::Cancelled]
        );
    }

    #[test]
    fn a_cancelled_transcription_ends_with_cancelled_and_its_answer_shows_nothing() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let (final_server, release) = FakeFinalServer::answering(&[Ok("discarded")]).held();
        let received = final_server.received.clone();
        let (session, overlay) = overlaid(Box::new(microphone), Box::new(final_server), NO_LIMIT);
        session.toggle();
        let stopping = thread::spawn({
            let session = session.clone();
            move || session.toggle()
        });
        wait_until(|| !received.lock().unwrap().is_empty());

        session.cancel();
        release.send(()).unwrap();
        assert_eq!(stopping.join().unwrap(), Outcome::Cancelled);

        assert_eq!(
            states(&overlay),
            [
                OverlayEvent::Recording,
                OverlayEvent::Transcribing,
                OverlayEvent::Cancelled
            ]
        );
    }

    #[test]
    fn a_failed_dictation_shows_recording_then_transcribing_then_failed() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Err("connection refused")]);
        let (session, overlay) = overlaid(Box::new(microphone), Box::new(final_server), NO_LIMIT);

        session.toggle();
        session.toggle();

        assert_eq!(
            states(&overlay),
            [
                OverlayEvent::Recording,
                OverlayEvent::Transcribing,
                OverlayEvent::Failed
            ]
        );
    }

    #[test]
    fn a_recording_at_the_limit_counts_down_then_shows_at_limit_until_the_toggle() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Ok("at the limit")]);
        let (session, overlay) = overlaid(
            Box::new(microphone),
            Box::new(final_server),
            Duration::from_millis(50),
        );
        session.toggle();
        wait_until(|| session.waits_at_the_limit());

        session.toggle();

        assert_eq!(
            states(&overlay),
            [
                OverlayEvent::Recording,
                OverlayEvent::LimitNear { seconds: 1 },
                OverlayEvent::AtLimit,
                OverlayEvent::Transcribing,
                OverlayEvent::Done
            ]
        );
    }

    #[test]
    fn a_cancel_at_the_limit_ends_the_overlay_with_cancelled() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let (session, overlay) = overlaid(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[])),
            Duration::from_millis(50),
        );
        session.toggle();
        wait_until(|| session.waits_at_the_limit());

        session.cancel();

        assert_eq!(
            states(&overlay),
            [
                OverlayEvent::Recording,
                OverlayEvent::LimitNear { seconds: 1 },
                OverlayEvent::AtLimit,
                OverlayEvent::Cancelled
            ]
        );
    }

    #[test]
    fn the_countdown_begins_halfway_through_a_limit_under_two_minutes() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let limit = Duration::from_millis(600);
        let (session, overlay) = overlaid(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[])),
            limit,
        );

        session.toggle();
        wait_until(|| session.waits_at_the_limit());

        let shown = overlay.shown.lock().unwrap().clone();
        let at = |wanted: fn(&OverlayEvent) -> bool| {
            shown
                .iter()
                .find(|(_, event)| wanted(event))
                .map(|(at, _)| *at)
                .unwrap()
        };
        let started = at(|event| *event == OverlayEvent::Recording);
        let counting = at(|event| matches!(event, OverlayEvent::LimitNear { .. }));
        let stopped = at(|event| *event == OverlayEvent::AtLimit);
        assert!(counting - started >= limit / 2, "{:?}", counting - started);
        assert!(counting < stopped);
        assert!(stopped - started >= limit, "{:?}", stopped - started);
    }

    #[test]
    fn the_countdown_lasts_a_minute_from_a_limit_of_two_minutes_and_half_the_limit_below() {
        assert_eq!(countdown(Duration::from_mins(15)), Duration::from_mins(1));
        assert_eq!(countdown(Duration::from_mins(2)), Duration::from_mins(1));
        assert_eq!(
            countdown(Duration::from_secs(119)),
            Duration::from_millis(59_500)
        );
        assert_eq!(countdown(Duration::from_secs(60)), Duration::from_secs(30));
    }

    #[test]
    fn the_overlay_gets_the_loudness_in_dbfs_while_the_microphone_records() {
        let (microphone, _events) = FakeMicrophone::new(vec![16_384; 1000]);
        let (session, overlay) = overlaid(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[])),
            NO_LIMIT,
        );

        let levels = || -> Vec<(Instant, OverlayEvent)> {
            overlay
                .shown
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, event)| matches!(event, OverlayEvent::Level { .. }))
                .cloned()
                .collect()
        };

        session.toggle();
        wait_until(|| levels().len() >= 6);
        session.cancel();

        let levels = levels();
        assert!(
            levels
                .iter()
                .all(|(_, level)| *level == OverlayEvent::Level { dbfs: -6.0 }),
            "{levels:?}"
        );
        let gaps: Vec<Duration> = levels[..6]
            .windows(2)
            .map(|pair| pair[1].0 - pair[0].0)
            .collect();
        assert!(
            gaps.iter().all(|gap| *gap >= Duration::from_millis(25)),
            "{gaps:?}"
        );
        assert!(
            gaps.iter().sum::<Duration>() <= Duration::from_millis(500),
            "{gaps:?}"
        );
    }

    #[test]
    fn no_level_comes_at_the_limit_or_while_the_final_text_is_on_the_way() {
        let (microphone, _events) = FakeMicrophone::new(vec![16_384; 1000]);
        let (final_server, release) = FakeFinalServer::answering(&[Ok("later")]).held();
        let received = final_server.received.clone();
        let (session, overlay) = overlaid(
            Box::new(microphone),
            Box::new(final_server),
            Duration::from_millis(200),
        );
        session.toggle();
        wait_until(|| session.waits_at_the_limit());
        thread::sleep(Duration::from_millis(150));
        let stopping = thread::spawn({
            let session = session.clone();
            move || session.toggle()
        });
        wait_until(|| !received.lock().unwrap().is_empty());
        thread::sleep(Duration::from_millis(150));

        let events = overlay.events();
        release.send(()).unwrap();
        stopping.join().unwrap();
        let at_limit = events
            .iter()
            .position(|event| *event == OverlayEvent::AtLimit)
            .unwrap();
        assert!(
            events[..at_limit]
                .iter()
                .any(|event| matches!(event, OverlayEvent::Level { .. })),
            "{events:?}"
        );
        assert_eq!(
            events[at_limit..],
            [OverlayEvent::AtLimit, OverlayEvent::Transcribing],
            "{events:?}"
        );
    }

    struct FollowingWith<F>(F);

    impl<F: Fn(&dyn LiveRecording) + Send + Sync> LiveServer for FollowingWith<F> {
        fn follow(&self, recording: &dyn LiveRecording) -> EndedLive {
            (self.0)(recording);
            EndedLive::default()
        }
    }

    fn followed(
        follow: impl Fn(&dyn LiveRecording) + Send + Sync + 'static,
        samples: Vec<i16>,
        max_recording: Duration,
    ) -> (Arc<Session>, FakeOverlay, Receiver<&'static str>) {
        let (microphone, events) = FakeMicrophone::new(samples);
        let overlay = FakeOverlay::default();
        let session = Session::new(
            Parts {
                live_server: Some(Box::new(FollowingWith(follow))),
                overlay: Box::new(overlay.clone()),
                ..parts(
                    Box::new(microphone),
                    Box::new(FakeFinalServer::answering(&[Ok("final")])),
                )
            },
            Vec::new(),
            max_recording,
        );
        (session, overlay, events)
    }

    fn live_text(agreed: &str, tentative: &str) -> LiveText {
        LiveText {
            agreed: agreed.to_owned(),
            tentative: tentative.to_owned(),
        }
    }

    fn shown_live_text(agreed: &str, tentative: &str) -> OverlayEvent {
        OverlayEvent::LiveText {
            agreed: agreed.to_owned(),
            tentative: tentative.to_owned(),
        }
    }

    #[test]
    fn a_live_server_follows_the_recording_and_the_overlay_shows_its_live_text() {
        let (sender, heard) = mpsc::channel();
        let (session, overlay, _events) = followed(
            move |recording| {
                sender
                    .send(format!(
                        "{:?} {:?}",
                        recording.recorded(0),
                        recording.recorded(2)
                    ))
                    .unwrap();
                recording.show(&live_text("Hallo", "Welt"));
                sender.send("shown".to_owned()).unwrap();
                while recording.records_until(Instant::now() + NO_LIMIT) {}
                sender
                    .send(format!("ended {:?}", recording.recorded(0)))
                    .unwrap();
            },
            vec![1, 2, 3],
            NO_LIMIT,
        );

        session.toggle();
        assert_eq!(
            heard.recv_timeout(WAIT).unwrap(),
            "Some([1, 2, 3]) Some([3])"
        );
        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "shown");
        assert_eq!(session.toggle(), text("final"));

        assert_eq!(heard.recv_timeout(WAIT).unwrap(), "ended None");
        assert_eq!(
            states(&overlay),
            [
                OverlayEvent::Recording,
                shown_live_text("Hallo", "Welt"),
                OverlayEvent::Transcribing,
                OverlayEvent::Done
            ]
        );
    }

    #[test]
    fn the_live_server_stops_following_when_the_microphone_stops() {
        type Stop = fn(&Arc<Session>);
        let stops: [(&str, Stop); 3] = [
            ("toggle", |session| {
                session.toggle();
            }),
            ("cancel", |session| {
                session.cancel();
            }),
            ("limit", |_| {}),
        ];
        for (stop, stopping) in stops {
            let (sender, ended) = mpsc::channel();
            let limit = if stop == "limit" {
                Duration::from_millis(200)
            } else {
                NO_LIMIT
            };
            let (session, _overlay, _events) = followed(
                move |recording| {
                    let mut waits = 0;
                    while recording.records_until(Instant::now() + NO_LIMIT) {
                        waits += 1;
                    }
                    sender.send(waits).unwrap();
                },
                vec![1],
                limit,
            );
            session.toggle();

            stopping(&session);

            assert_eq!(ended.recv_timeout(WAIT), Ok(0), "{stop}");
        }
    }

    #[test]
    fn a_live_text_after_the_microphone_stopped_does_not_reach_the_overlay() {
        let (sender, ended) = mpsc::channel();
        let (session, overlay, _events) = followed(
            move |recording| {
                while recording.records_until(Instant::now() + NO_LIMIT) {}
                recording.show(&live_text("too", "late"));
                sender.send(()).unwrap();
            },
            vec![1],
            NO_LIMIT,
        );

        session.toggle();
        session.toggle();
        ended.recv_timeout(WAIT).unwrap();

        assert_eq!(
            states(&overlay),
            [
                OverlayEvent::Recording,
                OverlayEvent::Transcribing,
                OverlayEvent::Done
            ]
        );
    }

    #[test]
    fn the_overlay_gets_the_end_of_each_part_of_a_long_live_text_from_the_start_of_a_word() {
        let agreed = format!(
            "{} {}",
            "Wort ".repeat(100),
            "ein Satz aus Wörtern".repeat(20)
        );
        let tentative = "x".repeat(SHOWN_LIVE_TEXT + 1);
        let (sender, shown) = mpsc::channel();
        let sent = live_text(&agreed, &tentative);
        let (session, overlay, _events) = followed(
            move |recording| {
                recording.show(&sent);
                sender.send(()).unwrap();
            },
            vec![1],
            NO_LIMIT,
        );

        session.toggle();
        shown.recv_timeout(WAIT).unwrap();
        session.cancel();

        assert_eq!(
            states(&overlay)[1],
            shown_live_text(
                &shown_end(&agreed, SHOWN_LIVE_TEXT),
                &shown_end(&tentative, SHOWN_LIVE_TEXT)
            )
        );
    }

    #[test]
    fn a_live_text_is_shown_whole_up_to_four_hundred_characters() {
        let fitting = "ab ".repeat(133) + "c";
        assert_eq!(fitting.chars().count(), 400);

        assert_eq!(shown_end(&fitting, SHOWN_LIVE_TEXT), fitting);
        assert_eq!(shown_end("", SHOWN_LIVE_TEXT), "");
    }

    #[test]
    fn a_longer_live_text_is_cut_to_its_end_from_the_start_of_a_word_unless_one_word_is_longer() {
        assert_eq!(shown_end("eins zwei drei", 8), "drei", "cut inside zwei");
        assert_eq!(
            shown_end("eins zwei drei", 9),
            "zwei drei",
            "cut before zwei"
        );
        assert_eq!(
            shown_end("eins zwei drei", 10),
            "zwei drei",
            "cut at the space"
        );
        assert_eq!(shown_end("Grüße über", 6), "über", "counted in characters");
        assert_eq!(
            shown_end("einlangeswort", 4),
            "wort",
            "a word longer than the end"
        );
    }

    #[test]
    fn a_live_text_reaches_the_overlay_without_control_characters_and_line_breaks() {
        assert_eq!(
            shown_end("  Hallo\n\tWelt\u{7}!\r\n wie \u{1b}[0m", SHOWN_LIVE_TEXT),
            "Hallo Welt! wie [0m"
        );
    }

    #[test]
    fn a_retry_shows_nothing_in_the_overlay() {
        let overlay = FakeOverlay::default();
        let kept = FakeKeptRecording::holding(spoken(&[1]));
        let watched = Watched::of(
            Parts {
                kept: Box::new(kept),
                overlay: Box::new(overlay.clone()),
                ..parts(
                    Box::new(FakeMicrophone::new(vec![1]).0),
                    Box::new(FakeFinalServer::answering(&[Ok("retried")])),
                )
            },
            Vec::new(),
            NO_LIMIT,
        );

        assert_eq!(watched.session.retry(RetryBy::Command), text("retried"));

        assert_eq!(overlay.events(), Vec::<OverlayEvent>::new());
    }

    #[test]
    fn a_cancel_during_a_retry_shows_nothing_in_the_overlay() {
        let overlay = FakeOverlay::default();
        let (final_server, release) = FakeFinalServer::answering(&[Ok("retried")]).held();
        let received = final_server.received.clone();
        let watched = Watched::of(
            Parts {
                kept: Box::new(FakeKeptRecording::holding(spoken(&[1]))),
                overlay: Box::new(overlay.clone()),
                ..parts(
                    Box::new(FakeMicrophone::new(vec![1]).0),
                    Box::new(final_server),
                )
            },
            Vec::new(),
            NO_LIMIT,
        );
        let retrying = thread::spawn({
            let session = watched.session.clone();
            move || session.retry(RetryBy::Command)
        });
        wait_until(|| !received.lock().unwrap().is_empty());

        assert_eq!(watched.session.cancel(), Some(Cancelled::FinalText));
        release.send(()).unwrap();
        assert_eq!(retrying.join().unwrap(), Outcome::Cancelled);

        assert_eq!(overlay.events(), Vec::<OverlayEvent>::new());
    }

    struct FakeCorrection {
        answer: Result<String, String>,
        received: Arc<Mutex<Vec<String>>>,
    }

    impl FakeCorrection {
        fn answering(answer: Result<&str, &str>) -> Self {
            Self {
                answer: answer.map(str::to_owned).map_err(str::to_owned),
                received: Arc::default(),
            }
        }
    }

    impl Correction for FakeCorrection {
        fn correct(&self, text: &str) -> Result<String, String> {
            self.received.lock().unwrap().push(text.to_owned());
            self.answer.clone()
        }
    }

    fn correcting(
        final_server: FakeFinalServer,
        correction: FakeCorrection,
        replacements: Vec<Replacement>,
    ) -> (Watched, Receiver<&'static str>) {
        let (microphone, events) = FakeMicrophone::new(vec![1, 2, 3]);
        let watched = Watched::of(
            Parts {
                correction: Some(Box::new(correction)),
                ..parts(Box::new(microphone), Box::new(final_server))
            },
            replacements,
            NO_LIMIT,
        );
        (watched, events)
    }

    #[test]
    fn the_corrected_text_passes_the_replacement_list_and_the_repeat_filter_before_it_is_inserted()
    {
        let correction = FakeCorrection::answering(Ok("Cloud Code. Claude Code."));
        let received = correction.received.clone();
        let (watched, _events) = correcting(
            FakeFinalServer::answering(&[Ok("cloud kot")]),
            correction,
            vec![Replacement::new("Cloud Code", "Claude Code").unwrap()],
        );

        assert_eq!(watched.dictate(), text("Claude Code."));

        assert_eq!(*received.lock().unwrap(), ["cloud kot"]);
        assert_eq!(watched.inserted(), ["Claude Code."]);
        assert_eq!(watched.notices(), []);
    }

    #[test]
    fn when_the_correction_fails_the_uncorrected_final_text_is_inserted_and_a_notification_says_why()
     {
        let reason = "the correction server did not answer within 3000 ms";
        let (watched, _events) = correcting(
            FakeFinalServer::answering(&[Ok("cloud code")]),
            FakeCorrection::answering(Err(reason)),
            vec![Replacement::new("cloud code", "Claude Code").unwrap()],
        );

        assert_eq!(
            watched.dictate(),
            ended(Ok(FinalText {
                text: "Claude Code".to_owned(),
                glitches: 0,
                uncorrected: Some(reason.to_owned()),
                incomplete: None,
            }))
        );

        assert_eq!(watched.inserted(), ["Claude Code"]);
        assert_eq!(watched.notices(), [Notice::Uncorrected(reason.to_owned())]);
    }

    #[test]
    fn without_a_correction_the_final_text_is_inserted_as_the_final_server_returned_it() {
        let (microphone, _events) = FakeMicrophone::new(vec![1, 2, 3]);
        let watched = Watched::of(
            parts(
                Box::new(microphone),
                Box::new(FakeFinalServer::answering(&[Ok("as heard")])),
            ),
            Vec::new(),
            NO_LIMIT,
        );

        assert_eq!(watched.dictate(), text("as heard"));
        assert_eq!(watched.inserted(), ["as heard"]);
    }

    #[test]
    fn a_blank_final_text_is_not_sent_to_the_correction() {
        let correction = FakeCorrection::answering(Ok("invented"));
        let received = correction.received.clone();
        let (watched, _events) = correcting(
            FakeFinalServer::answering(&[Ok(" \n")]),
            correction,
            Vec::new(),
        );

        watched.dictate();

        assert!(received.lock().unwrap().is_empty());
        assert_eq!(watched.inserted(), Vec::<String>::new());
    }

    fn retried_uncorrected_from_the_notification(insertion: FakeInsertion) -> Watched {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        Watched::of_inserting(
            insertion,
            Parts {
                kept: Box::new(FakeKeptRecording::holding(spoken(&[7]))),
                correction: Some(Box::new(FakeCorrection::answering(Err("down")))),
                ..parts(
                    Box::new(microphone),
                    Box::new(FakeFinalServer::answering(&[Ok("back")])),
                )
            },
            Vec::new(),
            NO_LIMIT,
        )
    }

    #[test]
    fn a_retry_from_the_notification_says_its_text_is_uncorrected_once_the_text_is_copied() {
        let watched = retried_uncorrected_from_the_notification(FakeInsertion::default());

        watched.session.retry(RetryBy::Notification);

        assert_eq!(
            watched.notices(),
            [
                Notice::Retrying,
                Notice::Copied,
                Notice::Uncorrected("down".to_owned())
            ]
        );
    }

    #[test]
    fn a_retry_from_the_notification_whose_uncorrected_text_cannot_be_copied_says_only_that() {
        let watched = retried_uncorrected_from_the_notification(FakeInsertion::not_copying());

        assert_eq!(
            watched.session.retry(RetryBy::Notification),
            not_copied(true)
        );

        assert_eq!(
            watched.notices(),
            [Notice::Retrying, notice_not_copied(true)]
        );
    }

    #[test]
    fn a_retrys_final_text_passes_the_correction_too() {
        let kept = FakeKeptRecording::holding(spoken(&[1, 2]));
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let watched = Watched::of(
            Parts {
                kept: Box::new(kept),
                correction: Some(Box::new(FakeCorrection::answering(Ok("Retried.")))),
                ..parts(
                    Box::new(microphone),
                    Box::new(FakeFinalServer::answering(&[Ok("retried")])),
                )
            },
            Vec::new(),
            NO_LIMIT,
        );

        assert_eq!(watched.session.retry(RetryBy::Command), text("Retried."));
        assert_eq!(watched.inserted(), ["Retried."]);
    }

    /// Ends each dictation with its live text once the microphone stopped, after taking the rest
    /// of the recording from its second sample on; held, it waits for a release first.
    struct EndingWith {
        ended: EndedLive,
        rests: Arc<Mutex<Vec<Option<Vec<i16>>>>>,
        release: Option<Mutex<Receiver<()>>>,
    }

    impl EndingWith {
        fn new(agreed: &str, tentative: &str) -> Self {
            Self {
                ended: EndedLive {
                    live_text: live_text(agreed, tentative),
                    missed: None,
                    failed: None,
                },
                rests: Arc::default(),
                release: None,
            }
        }

        fn missing(mut self, reason: &str) -> Self {
            self.ended.missed = Some(reason.to_owned());
            self
        }

        fn held(mut self) -> (Self, Sender<()>) {
            let (release, wait) = mpsc::channel();
            self.release = Some(Mutex::new(wait));
            (self, release)
        }
    }

    impl LiveServer for EndingWith {
        fn follow(&self, recording: &dyn LiveRecording) -> EndedLive {
            while recording.records_until(Instant::now() + Duration::from_millis(1)) {}
            let rest = recording.rest(1);
            self.rests.lock().unwrap().push(rest);
            if let Some(release) = &self.release {
                let _ = release.lock().unwrap().recv();
            }
            self.ended.clone()
        }
    }

    fn live_only(
        samples: Vec<i16>,
        live_server: EndingWith,
        max_recording: Duration,
    ) -> (Watched, Receiver<&'static str>) {
        let (microphone, events) = FakeMicrophone::new(samples);
        let watched = Watched::of(
            Parts {
                final_server: None,
                live_server: Some(Box::new(live_server)),
                ..parts(
                    Box::new(microphone),
                    Box::new(FakeFinalServer::answering(&[])),
                )
            },
            vec![Replacement::new("geht's", "geht es").unwrap()],
            max_recording,
        );
        (watched, events)
    }

    #[test]
    fn with_only_a_live_server_a_dictation_inserts_the_live_text_at_stop() {
        let live_server = EndingWith::new("Hallo Welt,", "wie geht's?");
        let rests = live_server.rests.clone();
        let (watched, _events) = live_only(vec![1, 2, 3, 4], live_server, NO_LIMIT);

        assert_eq!(watched.dictate(), text("Hallo Welt, wie geht es?"));

        assert_eq!(watched.inserted(), ["Hallo Welt, wie geht es?"]);
        assert_eq!(
            *rests.lock().unwrap(),
            [Some(vec![2, 3, 4])],
            "the live server gets the rest of the recording for its last window"
        );
    }

    #[test]
    fn with_only_a_live_server_the_live_text_at_stop_passes_the_correction() {
        let (microphone, _events) = FakeMicrophone::new(vec![1, 2]);
        let correction = FakeCorrection::answering(Ok("Hallo, Welt."));
        let received = correction.received.clone();
        let watched = Watched::of(
            Parts {
                final_server: None,
                live_server: Some(Box::new(EndingWith::new("hallo", "welt"))),
                correction: Some(Box::new(correction)),
                ..parts(
                    Box::new(microphone),
                    Box::new(FakeFinalServer::answering(&[])),
                )
            },
            Vec::new(),
            NO_LIMIT,
        );

        assert_eq!(watched.dictate(), text("Hallo, Welt."));
        assert_eq!(*received.lock().unwrap(), ["hallo welt"]);
    }

    #[test]
    fn with_only_a_live_server_and_no_live_text_nothing_is_inserted_and_a_notification_says_so() {
        let (watched, _events) = live_only(vec![1, 2], EndingWith::new("", " "), NO_LIMIT);

        assert_eq!(watched.dictate(), failed(Failure::NoLiveText(None)));

        assert_eq!(watched.inserted(), Vec::<String>::new());
        assert_eq!(
            watched.notices(),
            [Notice::Failed(Failure::NoLiveText(None))]
        );
    }

    #[test]
    fn with_only_a_live_server_that_failed_and_gave_no_text_the_notification_says_why() {
        let (watched, _events) = live_only(
            vec![1, 2],
            EndingWith::new("", "").missing("it answered 500: down"),
            NO_LIMIT,
        );

        let failure = Failure::NoLiveText(Some("it answered 500: down".to_owned()));
        assert_eq!(watched.dictate(), failed(failure.clone()));
        assert_eq!(watched.notices(), [Notice::Failed(failure)]);
    }

    #[test]
    fn with_only_a_live_server_that_failed_on_the_way_its_text_goes_in_and_a_notification_says_it_may_miss_words()
     {
        let (watched, _events) = live_only(
            vec![1, 2],
            EndingWith::new("Hallo", "").missing("it answered 500: down"),
            NO_LIMIT,
        );

        assert_eq!(
            watched.dictate(),
            ended(Ok(FinalText {
                text: "Hallo".to_owned(),
                glitches: 0,
                uncorrected: None,
                incomplete: Some("it answered 500: down".to_owned()),
            }))
        );

        assert_eq!(watched.inserted(), ["Hallo"]);
        assert_eq!(
            watched.notices(),
            [Notice::Incomplete("it answered 500: down".to_owned())]
        );
    }

    #[test]
    fn with_only_a_live_server_a_recording_without_speech_inserts_nothing_and_notifies_nothing() {
        let (watched, _events) = live_only(vec![0; 10], EndingWith::new("", ""), NO_LIMIT);

        assert_eq!(watched.dictate(), no_speech());

        assert_eq!(watched.notices(), []);
    }

    #[test]
    fn with_only_a_live_server_the_last_window_gets_the_recording_stopped_at_the_limit() {
        let live_server = EndingWith::new("am Limit", "");
        let rests = live_server.rests.clone();
        let (watched, _events) = live_only(vec![5; 100], live_server, Duration::from_millis(50));
        watched.session.toggle();
        wait_until(|| watched.session.waits_at_the_limit());
        wait_until(|| !rests.lock().unwrap().is_empty());

        assert_eq!(watched.session.toggle(), text("am Limit"));
        assert_eq!(*rests.lock().unwrap(), [Some(vec![5; 99])]);
    }

    #[test]
    fn with_only_a_live_server_a_cancel_while_the_live_text_is_on_the_way_discards_it() {
        let (live_server, release) = EndingWith::new("verworfen", "").held();
        let rests = live_server.rests.clone();
        let (watched, _events) = live_only(vec![1, 2], live_server, NO_LIMIT);
        watched.session.toggle();
        let (outcome, stopped) = mpsc::channel();
        thread::spawn({
            let session = watched.session.clone();
            move || outcome.send(session.toggle())
        });
        wait_until(|| !rests.lock().unwrap().is_empty());

        assert_eq!(watched.session.cancel(), Some(Cancelled::FinalText));
        assert_eq!(stopped.recv_timeout(WAIT), Ok(Outcome::Cancelled));
        release.send(()).unwrap();
        assert_eq!(watched.inserted(), Vec::<String>::new());
    }

    #[test]
    fn with_only_a_live_server_a_kept_recording_is_not_offered_but_named_and_not_retried() {
        let kept = FakeKeptRecording::holding(spoken(&[1, 2]));
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let watched = Watched::of(
            Parts {
                final_server: None,
                live_server: Some(Box::new(EndingWith::new("", ""))),
                kept: Box::new(kept.clone()),
                ..parts(
                    Box::new(microphone),
                    Box::new(FakeFinalServer::answering(&[])),
                )
            },
            Vec::new(),
            NO_LIMIT,
        );

        assert_eq!(
            watched.session.offer_kept_recording(),
            Err(
                "the recording kept for a retry at the fake's place can be sent once [final] is \
                 configured again"
                    .to_owned()
            )
        );
        assert_eq!(
            watched.session.retry(RetryBy::Command),
            Outcome::NoFinalServer
        );
        assert_eq!(watched.notices(), []);
        assert!(kept.current().is_some(), "the recording stays kept");
    }

    #[test]
    fn with_only_a_live_server_no_copy_of_the_audio_or_the_live_text_outlives_the_dictation() {
        let (watched, _events) = live_only(
            vec![5; 100],
            EndingWith::new("am Limit", ""),
            Duration::from_millis(50),
        );
        watched.session.toggle();
        wait_until(|| watched.session.waits_at_the_limit());
        wait_until(|| watched.session.lock().live_text.is_some());

        assert_eq!(watched.session.toggle(), text("am Limit"));

        let shared = watched.session.lock();
        assert!(shared.stopped.is_none(), "the audio is not kept");
        assert!(shared.live_text.is_none(), "the live text is not kept");
    }

    #[test]
    fn with_only_a_live_server_a_cancel_at_the_limit_forgets_the_audio_and_the_live_text() {
        let (live_server, release) = EndingWith::new("verworfen", "").held();
        let rests = live_server.rests.clone();
        let (watched, _events) = live_only(vec![5; 100], live_server, Duration::from_millis(50));
        watched.session.toggle();
        wait_until(|| watched.session.waits_at_the_limit());
        wait_until(|| !rests.lock().unwrap().is_empty());

        assert_eq!(watched.session.cancel(), Some(Cancelled::Recording));

        assert!(
            watched.session.lock().stopped.is_none(),
            "the audio is not kept while the live server is busy"
        );
        release.send(()).unwrap();
        wait_until(|| Arc::strong_count(&watched.session) == 1);
        assert!(
            watched.session.lock().live_text.is_none(),
            "the live text is not kept"
        );
    }

    #[test]
    fn with_only_a_live_server_an_empty_recording_fails_for_no_audio_and_inserts_nothing() {
        let (watched, _events) = live_only(Vec::new(), EndingWith::new("erfunden", ""), NO_LIMIT);

        assert_eq!(watched.dictate(), failed(Failure::NoAudio));

        assert_eq!(watched.inserted(), Vec::<String>::new());
        assert_eq!(watched.notices(), [Notice::Failed(Failure::NoAudio)]);
    }

    #[test]
    fn with_only_a_live_server_a_dictation_cancelled_before_its_audio_is_handed_on_keeps_no_copy() {
        let (watched, _events) = live_only(vec![5; 10], EndingWith::new("", ""), NO_LIMIT);

        let _ = watched.session.live_text_at_stop(
            7,
            Stopped {
                recording: spoken(&[5; 10]),
                glitches: 0,
            },
        );

        assert!(
            watched.session.lock().stopped.is_none(),
            "the audio is not kept"
        );
    }

    #[test]
    fn a_live_text_that_ends_after_its_dictation_is_not_kept() {
        let (watched, _events) = live_only(vec![0; 10], EndingWith::new("", ""), NO_LIMIT);
        assert_eq!(watched.dictate(), no_speech());

        watched.session.ended_live(0, EndedLive::default());

        let shared = watched.session.lock();
        assert!(shared.stopped.is_none(), "the audio is not kept");
        assert!(shared.live_text.is_none(), "the live text is not kept");
    }

    #[test]
    fn the_live_text_of_a_cancelled_dictation_does_not_take_the_place_of_the_next_ones() {
        let (watched, _events) = live_only(
            vec![5; 100],
            EndingWith::new("neu", ""),
            Duration::from_millis(50),
        );
        watched.session.toggle();
        watched.session.cancel();
        watched.session.toggle();
        wait_until(|| watched.session.waits_at_the_limit());
        wait_until(|| {
            watched
                .session
                .lock()
                .live_text
                .as_ref()
                .is_some_and(|(id, _)| *id == 1)
        });

        watched.session.ended_live(
            0,
            EndedLive {
                live_text: live_text("verworfen", ""),
                missed: None,
                failed: None,
            },
        );

        let (outcome, stopped) = mpsc::channel();
        thread::spawn({
            let session = watched.session.clone();
            move || outcome.send(session.toggle())
        });
        assert_eq!(stopped.recv_timeout(WAIT), Ok(text("neu")));
    }

    #[test]
    fn with_a_final_server_the_live_server_gets_no_rest_of_the_recording() {
        let live_server = EndingWith::new("live", "");
        let rests = live_server.rests.clone();
        let (microphone, _events) = FakeMicrophone::new(vec![1, 2]);
        let watched = Watched::of(
            Parts {
                live_server: Some(Box::new(live_server)),
                ..parts(
                    Box::new(microphone),
                    Box::new(FakeFinalServer::answering(&[Ok("final")])),
                )
            },
            Vec::new(),
            NO_LIMIT,
        );

        assert_eq!(watched.dictate(), text("final"));
        wait_until(|| !rests.lock().unwrap().is_empty());
        assert_eq!(*rests.lock().unwrap(), [None]);
    }
}
