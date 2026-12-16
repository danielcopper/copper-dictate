use std::error::Error;
use std::fmt;
use std::ops::Range;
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

#[cfg(test)]
mod tests {
    use super::SPEECH_MARGIN;

    #[test]
    fn the_margin_is_three_hundred_milliseconds() {
        assert_eq!(SPEECH_MARGIN, 4800);
    }
}
