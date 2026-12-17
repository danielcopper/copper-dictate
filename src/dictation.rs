use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::ops::Range;
use std::time::{Duration, Instant};

pub(crate) type BoxError = Box<dyn Error + Send + Sync>;

/// The audio of one dictation, mono at [`Recording::SAMPLE_RATE`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Recording {
    pub(crate) samples: Vec<i16>,
}

impl Recording {
    pub(crate) const SAMPLE_RATE: u32 = 16_000;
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
    /// `language` is the code of the language a client names, `None` for automatic detection.
    fn transcribe(
        &self,
        recording: &Recording,
        language: Option<&str>,
    ) -> Result<String, NotTranscribed>;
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

    /// The agreed text past its first `from` bytes, when there is any.
    pub(crate) fn agreed_since(&self, from: usize) -> Option<&str> {
        self.agreed.get(from..).filter(|delta| !delta.is_empty())
    }
}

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
    /// The interval its windows go at, at most one each.
    fn interval(&self) -> Duration;
}

/// The words newly agreed on, held back to go out one by one: the words of each delta, under the
/// key of what they belong to, go out at even steps within the live interval, with those still
/// held, and none later than one interval after it came.
pub(crate) struct HeldWords<K> {
    interval: Duration,
    words: VecDeque<HeldWord<K>>,
}

struct HeldWord<K> {
    key: K,
    word: String,
    due: Instant,
    /// One interval after its delta came.
    latest: Instant,
}

impl<K: Clone + PartialEq> HeldWords<K> {
    pub(crate) fn new(interval: Duration) -> Self {
        Self {
            interval,
            words: VecDeque::new(),
        }
    }

    pub(crate) fn hold(&mut self, key: &K, delta: &str, now: Instant) {
        let latest = now + self.interval;
        self.words
            .extend(words(delta).into_iter().map(|word| HeldWord {
                key: key.clone(),
                word: word.to_owned(),
                due: now,
                latest,
            }));
        let step = self
            .words
            .iter()
            .enumerate()
            .skip(1)
            .map(|(index, word)| word.latest.saturating_duration_since(now) / times(index))
            .fold(self.interval / times(self.words.len()), Duration::min);
        for (index, word) in self.words.iter_mut().enumerate() {
            word.due = now + step * times(index);
        }
    }

    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.words.front().map(|word| word.due)
    }

    pub(crate) fn due(&mut self, now: Instant) -> Vec<(K, String)> {
        let due = self.words.iter().take_while(|word| word.due <= now).count();
        self.take(due)
    }

    /// Every word held up to the last one under the key, whose text ends.
    pub(crate) fn release(&mut self, key: &K) -> Vec<(K, String)> {
        let held = self
            .words
            .iter()
            .rposition(|word| word.key == *key)
            .map_or(0, |last| last + 1);
        self.take(held)
    }

    fn take(&mut self, count: usize) -> Vec<(K, String)> {
        self.words
            .drain(..count)
            .map(|word| (word.key, word.word))
            .collect()
    }
}

fn times(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// The words of a delta, each with the whitespace before it, so that they join into the delta.
fn words(delta: &str) -> Vec<&str> {
    let mut words = Vec::new();
    let mut start = 0;
    let mut in_word = false;
    for (index, character) in delta.char_indices() {
        if character.is_whitespace() && in_word {
            words.push(&delta[start..index]);
            start = index;
        }
        in_word = !character.is_whitespace();
    }
    if start < delta.len() {
        words.push(&delta[start..]);
    }
    words
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{HeldWords, SPEECH_MARGIN};

    #[test]
    fn the_margin_is_three_hundred_milliseconds() {
        assert_eq!(SPEECH_MARGIN, 4800);
    }

    const INTERVAL: Duration = Duration::from_millis(300);

    fn word<'a>(key: &'a str, word: &str) -> (&'a str, String) {
        (key, word.to_owned())
    }

    fn millis(milliseconds: u64) -> Duration {
        Duration::from_millis(milliseconds)
    }

    #[test]
    fn a_deltas_words_go_out_one_by_one_at_even_steps_within_the_interval() {
        let mut held = HeldWords::new(INTERVAL);
        let start = Instant::now();

        held.hold(&"item_1", " eins zwei  drei", start);

        assert_eq!(held.due(start), [word("item_1", " eins")]);
        assert_eq!(held.next_due(), Some(start + millis(100)));
        assert_eq!(held.due(start + millis(99)), []);
        assert_eq!(held.due(start + millis(100)), [word("item_1", " zwei")]);
        assert_eq!(held.next_due(), Some(start + millis(200)));
        assert_eq!(held.due(start + millis(250)), [word("item_1", "  drei")]);
        assert_eq!(held.next_due(), None);
    }

    #[test]
    fn the_first_word_of_an_items_first_delta_has_no_space_before_it() {
        let mut held = HeldWords::new(INTERVAL);
        let start = Instant::now();

        held.hold(&"item_1", "eins zwei", start);

        assert_eq!(
            held.due(start + INTERVAL),
            [word("item_1", "eins"), word("item_1", " zwei")]
        );
    }

    #[test]
    fn words_still_held_share_the_even_steps_of_the_next_delta() {
        let mut held = HeldWords::new(INTERVAL);
        let start = Instant::now();
        held.hold(&"item_1", "eins zwei", start);
        assert_eq!(held.due(start), [word("item_1", "eins")]);

        held.hold(&"item_1", " drei vier", start + millis(100));

        assert_eq!(held.next_due(), Some(start + millis(100)));
        assert_eq!(held.due(start + millis(100)), [word("item_1", " zwei")]);
        assert_eq!(held.next_due(), Some(start + millis(200)));
        assert_eq!(held.due(start + millis(200)), [word("item_1", " drei")]);
        assert_eq!(held.next_due(), Some(start + millis(300)));
    }

    #[test]
    fn a_held_word_goes_out_at_most_one_interval_after_its_delta_came() {
        let mut held = HeldWords::new(INTERVAL);
        let start = Instant::now();
        held.hold(&"item_1", "a b c d e f g h i j", start);
        assert_eq!(held.due(start + millis(225)).len(), 8);

        held.hold(&"item_1", " k", start + millis(225));

        assert_eq!(held.due(start + millis(225)), [word("item_1", " i")]);
        assert_eq!(held.next_due(), Some(start + INTERVAL), "j came at start");
        assert_eq!(held.due(start + INTERVAL), [word("item_1", " j")]);
        assert_eq!(held.next_due(), Some(start + millis(375)));
    }

    #[test]
    fn an_items_final_text_releases_its_held_words_and_those_before_them() {
        let mut held = HeldWords::new(INTERVAL);
        let start = Instant::now();
        held.hold(&"item_1", "eins zwei", start);
        held.hold(&"item_2", "drei vier", start);
        held.hold(&"item_3", "fünf", start);
        assert_eq!(held.due(start), [word("item_1", "eins")]);

        assert_eq!(
            held.release(&"item_2"),
            [
                word("item_1", " zwei"),
                word("item_2", "drei"),
                word("item_2", " vier")
            ]
        );
        assert_eq!(held.release(&"item_9"), []);
        assert_eq!(held.due(start + INTERVAL), [word("item_3", "fünf")]);
    }
}
