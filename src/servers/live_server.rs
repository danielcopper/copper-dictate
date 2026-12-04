use std::fmt::Display;
use std::io::{self, Write};
use std::ops::Range;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use ureq::Agent;

use crate::audio::wav;
use crate::config::LiveServerConfig;
use crate::log;
use crate::servers::{self, AgentTimeouts, PostFailure};
use crate::session::{LiveRecording, LiveServer, LiveText, Recording, SpeechDetector};

/// The recorded sound a window keeps before and after each stretch of speech, so that a pause in
/// it lasts at most twice as long.
const PAD: usize = Recording::SAMPLE_RATE as usize / 5;
/// How far before the end of the recording the speech detection may still change what it found.
const DETECTION_LAG: usize = Recording::SAMPLE_RATE as usize / 2;
/// A window's first word that repeats the last agreed one and starts this soon after the agreed
/// text's end is that word heard again.
const SEAM: f64 = 0.5;

struct Timeouts {
    connect: Duration,
    request: Duration,
}

const TIMEOUTS: Timeouts = Timeouts {
    connect: Duration::from_secs(5),
    request: Duration::from_secs(10),
};

/// A transcription endpoint the client sends windows of the recording's speech to, at the interval,
/// one at a time, and only while speech comes or the last of it has yet to settle; the agreed text
/// holds the words two windows in a row agree on and those that no longer fit in a window.
pub(crate) struct WindowedLiveServer {
    agent: Agent,
    config: LiveServerConfig,
    detector: Box<dyn SpeechDetector>,
    request_timeout: Duration,
    err: Mutex<Box<dyn Write + Send>>,
}

impl WindowedLiveServer {
    pub(crate) fn new(config: LiveServerConfig, detector: Box<dyn SpeechDetector>) -> Self {
        Self::with(config, detector, &TIMEOUTS, Box::new(io::stderr()))
    }

    fn with(
        config: LiveServerConfig,
        detector: Box<dyn SpeechDetector>,
        timeouts: &Timeouts,
        err: Box<dyn Write + Send>,
    ) -> Self {
        Self {
            agent: servers::agent(&AgentTimeouts {
                connect: timeouts.connect,
                write: timeouts.request,
                body: timeouts.request,
            }),
            config,
            detector,
            request_timeout: timeouts.request,
            err: Mutex::new(err),
        }
    }

    fn log(&self, message: impl Display) {
        let mut err = self.err.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = log::write(&mut *err, message);
    }

    fn transcribe(&self, window: &Window) -> Result<Vec<Word>, String> {
        let wav = wav::encode(&window.samples).map_err(|error| error.to_string())?;
        let answer = servers::post_recording(
            &self.agent,
            &self.config.endpoint,
            self.config.api_key.as_ref(),
            &[
                ("model", &self.config.model),
                ("response_format", "verbose_json"),
                ("timestamp_granularities[]", "word"),
            ],
            &wav,
            |config| config.timeout_global(Some(self.request_timeout)),
        )
        .map_err(|failure| match failure {
            PostFailure::Send(error) => error.to_string(),
            PostFailure::Status { status, answer } => format!("it answered {status}: {answer}"),
            PostFailure::Read(error) => format!("its answer cannot be read: {error}"),
        })?;
        let answer: Answer = serde_json::from_str(&answer)
            .map_err(|error| format!("its answer holds no words with their times: {error}"))?;
        if answer.words.is_empty() && !answer.text.trim().is_empty() {
            return Err("its answer has text but no word times".to_owned());
        }
        Ok(answer
            .words
            .into_iter()
            .map(|word| Word {
                text: word.word,
                start: window.in_recording(word.start),
                end: window.in_recording(word.end),
            })
            .collect())
    }
}

impl LiveServer for WindowedLiveServer {
    fn follow(&self, recording: &dyn LiveRecording) {
        let lengths = Lengths::of(&self.config);
        let mut speech = Speech::default();
        let mut agreement = Agreement::new(seconds(lengths.settled_after));
        let mut answered = Answered::default();
        let mut shown = LiveText::default();
        let mut failed = false;
        let mut due = Instant::now() + self.config.interval;
        while recording.records_until(due) {
            due = Instant::now() + self.config.interval;
            let Some(recorded) = recording.recorded(speech.len()) else {
                return;
            };
            speech.take(recorded, self.detector.as_ref());
            let Some(last_speech) = speech.last_end() else {
                continue;
            };
            if !answered.wants_window(last_speech, lengths.settled_after) {
                continue;
            }
            let Some(window) = speech.window(&mut agreement, &lengths) else {
                continue;
            };
            match self.transcribe(&window) {
                Ok(words) => {
                    answered = Answered {
                        speech: last_speech,
                        end: window.end,
                    };
                    let live_text = agreement.agree(words, seconds(window.end));
                    if live_text != shown {
                        recording.show(&live_text);
                        shown = live_text;
                    }
                }
                Err(reason) if !failed => {
                    failed = true;
                    self.log(format_args!(
                        "the live server failed, and the live preview of this dictation goes on \
                         without logging its failures again: {reason}"
                    ));
                }
                Err(_) => {}
            }
        }
    }
}

#[derive(Deserialize)]
struct Answer {
    #[serde(default)]
    text: String,
    words: Vec<AnswerWord>,
}

#[derive(Deserialize)]
struct AnswerWord {
    word: String,
    start: f64,
    end: f64,
}

/// The configuration's lengths in samples.
struct Lengths {
    context: usize,
    longest_window: usize,
    settled_after: usize,
}

impl Lengths {
    fn of(config: &LiveServerConfig) -> Self {
        Self {
            context: samples_in(config.context),
            longest_window: samples_in(config.longest_window),
            settled_after: samples_in(config.settled_after),
        }
    }
}

/// What the last window the live server answered held, in samples of the recording.
#[derive(Default)]
struct Answered {
    /// The end of its last speech.
    speech: usize,
    /// The recording's length when it was cut.
    end: usize,
}

impl Answered {
    /// Whether speech came since this window, or it did not yet hold the last speech with
    /// `settled_after` of the recording after it.
    fn wants_window(&self, last_speech: usize, settled_after: usize) -> bool {
        last_speech > self.speech || self.end < last_speech + settled_after
    }
}

/// The recording of a dictation as far as the live client took it, and the speech found in it.
#[derive(Default)]
struct Speech {
    /// The samples from `kept_from` on.
    samples: Vec<i16>,
    kept_from: usize,
    /// The stretches of speech the detection no longer changes.
    settled: Vec<Range<usize>>,
    /// The stretches of speech after the settled ones, which the next look may still change.
    recent: Vec<Range<usize>>,
    /// Where the next look starts: in a pause after the settled speech.
    detect_from: usize,
    /// Where the last window started.
    window_from: Option<usize>,
}

impl Speech {
    fn len(&self) -> usize {
        self.kept_from + self.samples.len()
    }

    fn take(&mut self, samples: Vec<i16>, detector: &dyn SpeechDetector) {
        self.samples.extend(samples);
        let from = self.detect_from;
        let length = self.len();
        let found: Vec<Range<usize>> = detector
            .segments(
                self.samples
                    .get(from.saturating_sub(self.kept_from)..)
                    .unwrap_or_default(),
            )
            .into_iter()
            .map(|segment| from + segment.start..(from + segment.end).min(length))
            .filter(|segment| !segment.is_empty())
            .collect();
        let settling = length.saturating_sub(DETECTION_LAG);
        let settled = found
            .iter()
            .take_while(|segment| segment.end <= settling)
            .count();
        let (settled, recent) = found.split_at(settled);
        self.settled.extend_from_slice(settled);
        self.recent = recent.to_vec();
        self.detect_from = if self.recent.is_empty() {
            settling.max(from)
        } else {
            self.settled
                .last()
                .map_or(from, |segment| segment.end.max(from))
        };
        let needed = self.window_from.unwrap_or_else(|| {
            self.settled
                .first()
                .or(self.recent.first())
                .map_or(self.detect_from, |segment| segment.start)
        });
        self.keep_from(needed.min(self.detect_from).saturating_sub(PAD));
    }

    fn keep_from(&mut self, from: usize) {
        if from > self.kept_from {
            self.samples
                .drain(..(from - self.kept_from).min(self.samples.len()));
            self.kept_from = from;
        }
    }

    fn last_end(&self) -> Option<usize> {
        self.recent
            .last()
            .or(self.settled.last())
            .map(|segment| segment.end)
    }

    /// The speech with the recorded sound around each stretch of it, merged where they meet.
    fn spans(&self) -> Vec<Range<usize>> {
        let length = self.len();
        let mut spans: Vec<Range<usize>> = Vec::new();
        for segment in self.settled.iter().chain(&self.recent) {
            let start = segment.start.saturating_sub(PAD);
            let end = (segment.end + PAD).min(length);
            match spans.last_mut() {
                Some(span) if start <= span.end => span.end = span.end.max(end),
                _ => spans.push(start..end),
            }
        }
        spans
    }

    /// The speech from `context` of it before the end of the agreed text to its end, at most
    /// `longest_window` of it; the tentative words a longer one would hold are agreed on as they
    /// stand.
    fn window(&mut self, agreement: &mut Agreement, lengths: &Lengths) -> Option<Window> {
        let spans = self.spans();
        let end = spans.last()?.end;
        let longest = back(&spans, end, lengths.longest_window);
        let context_start = |agreement: &Agreement| {
            back(&spans, sample_at(agreement.agreed_until), lengths.context)
        };
        if speech_between(&spans, context_start(agreement)..longest) > 0 {
            agreement.leave_out(seconds(forward(&spans, longest, lengths.context)));
        }
        let start = context_start(agreement).max(longest).max(self.kept_from);
        let pieces: Vec<Range<usize>> = spans
            .iter()
            .map(|span| span.start.max(start)..span.end)
            .filter(|piece| !piece.is_empty())
            .collect();
        self.window_from = Some(pieces.first()?.start);
        let samples = pieces
            .iter()
            .flat_map(|piece| {
                self.samples
                    .get(piece.start - self.kept_from..piece.end - self.kept_from)
                    .unwrap_or_default()
            })
            .copied()
            .collect();
        Some(Window {
            samples,
            pieces,
            end: self.len(),
        })
    }
}

/// The point `amount` samples of the spans before `to`, or the start of the first span when they
/// hold less.
fn back(spans: &[Range<usize>], to: usize, amount: usize) -> usize {
    let mut left = amount;
    for span in spans.iter().rev().filter(|span| span.start < to) {
        let end = span.end.min(to);
        if end - span.start >= left {
            return end - left;
        }
        left -= end - span.start;
    }
    spans.first().map_or(to, |span| span.start.min(to))
}

/// The point `amount` samples of the spans after `from`, or the end of the last span when they
/// hold less.
fn forward(spans: &[Range<usize>], from: usize, amount: usize) -> usize {
    let mut left = amount;
    for span in spans.iter().filter(|span| span.end > from) {
        let start = span.start.max(from);
        if span.end - start >= left {
            return start + left;
        }
        left -= span.end - start;
    }
    spans.last().map_or(from, |span| span.end.max(from))
}

fn speech_between(spans: &[Range<usize>], between: Range<usize>) -> usize {
    spans
        .iter()
        .map(|span| {
            span.end
                .min(between.end)
                .saturating_sub(span.start.max(between.start))
        })
        .sum()
}

/// The speech of the recording one request sends, its pauses shortened.
struct Window {
    samples: Vec<i16>,
    /// The stretches of the recording the samples hold, in order.
    pieces: Vec<Range<usize>>,
    /// The recording's length when the window was cut.
    end: usize,
}

impl Window {
    /// Where a time in the window lies in the recording, both in seconds.
    fn in_recording(&self, time: f64) -> f64 {
        let mut left = time.max(0.0);
        for piece in &self.pieces {
            let length = seconds(piece.len());
            if left <= length {
                return seconds(piece.start) + left;
            }
            left -= length;
        }
        self.pieces.last().map_or(0.0, |piece| seconds(piece.end))
    }
}

/// A word of the live text, where it lies in the recording in seconds from its start.
#[derive(Debug, Clone, PartialEq)]
struct Word {
    text: String,
    start: f64,
    end: f64,
}

/// The live text of one dictation as the windows heard it.
#[derive(Debug)]
struct Agreement {
    agreed: Vec<Word>,
    /// The end of the last agreed word, or the point up to which a long window agreed on the
    /// words as they stood.
    agreed_until: f64,
    /// The words of the last window after the agreed ones.
    tentative: Vec<Word>,
    /// How much of the recording must follow the last word two windows in a row heard before it
    /// is agreed on, so that a word the speaker may still be saying stays tentative.
    settled_after: f64,
}

impl Agreement {
    fn new(settled_after: f64) -> Self {
        Self {
            agreed: Vec::new(),
            agreed_until: 0.0,
            tentative: Vec::new(),
            settled_after,
        }
    }

    /// Agrees on the recording up to `until` and on the tentative words in it as they stand.
    fn leave_out(&mut self, until: f64) {
        let left_out = self
            .tentative
            .iter()
            .take_while(|word| word.end <= until)
            .count();
        let agreed_until = self
            .tentative
            .get(left_out.wrapping_sub(1))
            .map_or(until, |word| word.end);
        self.agreed.extend(self.tentative.drain(..left_out));
        self.agreed_until = self.agreed_until.max(agreed_until);
    }

    /// Takes the words of a window cut when the recording reached `end`: those that both it and
    /// the last window heard after the agreed text are agreed on, its last word only once
    /// `settled_after` of the recording follows it.
    fn agree(&mut self, words: Vec<Word>, end: f64) -> LiveText {
        let mut heard: Vec<Word> = words
            .into_iter()
            .filter(|word| f64::midpoint(word.start, word.end) >= self.agreed_until)
            .collect();
        if let (Some(first), Some(last)) = (heard.first(), self.agreed.last())
            && first.start < self.agreed_until + SEAM
            && normalised(&first.text) == normalised(&last.text)
        {
            heard.remove(0);
        }
        let common = heard
            .iter()
            .zip(&self.tentative)
            .take_while(|(word, before)| normalised(&word.text) == normalised(&before.text))
            .count();
        let agreeing = if heard
            .last()
            .is_some_and(|last| end - last.end >= self.settled_after)
        {
            common
        } else {
            common.min(heard.len().saturating_sub(1))
        };
        if agreeing > 0 {
            self.agreed_until = heard[agreeing - 1].end;
            self.agreed.extend(heard.drain(..agreeing));
        }
        self.tentative = heard;
        self.live_text()
    }

    fn live_text(&self) -> LiveText {
        let joined = |words: &[Word]| {
            words
                .iter()
                .map(|word| word.text.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        };
        LiveText {
            agreed: joined(&self.agreed),
            tentative: joined(&self.tentative),
        }
    }
}

/// A word as two windows are compared by: its letters, digits, underscores and ASCII
/// apostrophes in lower case, any other character splitting it.
fn normalised(word: &str) -> Vec<String> {
    word.to_lowercase()
        .chars()
        .map(|char| {
            if char.is_alphanumeric() || matches!(char, '_' | '\'') {
                char
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn seconds(samples: usize) -> f64 {
    u32::try_from(samples).map_or(f64::MAX, f64::from) / f64::from(Recording::SAMPLE_RATE)
}

fn samples_in(duration: Duration) -> usize {
    sample_at(duration.as_secs_f64())
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the seconds are clamped to zero and lie within a recording of at most hours"
)]
fn sample_at(seconds: f64) -> usize {
    (seconds.max(0.0) * f64::from(Recording::SAMPLE_RATE)).round() as usize
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::{self, Write};
    use std::ops::Range;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{Agreement, TIMEOUTS, Window, WindowedLiveServer, Word, normalised};
    use crate::config::LiveServerConfig;
    use crate::session::{LiveRecording, LiveServer, LiveText, SpeechDetector};
    use crate::test_support::{
        FakeHttpServer, FakeSpeechDetector, Request, decode, live_server_config, runs,
    };

    const SECOND: usize = 16_000;
    const INTERVAL: Duration = Duration::from_millis(100);

    /// A recording that has grown to the next of its lengths each time the client waits, and
    /// stops once they run out; every sample holds the millisecond it was recorded at.
    struct Growing {
        lengths: Mutex<VecDeque<usize>>,
        length: Mutex<usize>,
        /// Each wait's `until` and when it ended.
        waits: Mutex<Vec<(Instant, Instant)>>,
        shown: Mutex<Vec<LiveText>>,
    }

    impl Growing {
        fn new(lengths: &[usize]) -> Self {
            Self {
                lengths: Mutex::new(lengths.iter().copied().collect()),
                length: Mutex::new(0),
                waits: Mutex::default(),
                shown: Mutex::default(),
            }
        }

        fn shown(&self) -> Vec<LiveText> {
            self.shown.lock().unwrap().clone()
        }
    }

    fn millisecond_of(sample: usize) -> i16 {
        i16::try_from(sample / 16).unwrap()
    }

    impl LiveRecording for Growing {
        fn recorded(&self, from: usize) -> Option<Vec<i16>> {
            let length = *self.length.lock().unwrap();
            Some((from.min(length)..length).map(millisecond_of).collect())
        }

        fn records_until(&self, until: Instant) -> bool {
            thread::sleep(until.saturating_duration_since(Instant::now()));
            self.waits.lock().unwrap().push((until, Instant::now()));
            match self.lengths.lock().unwrap().pop_front() {
                Some(length) => {
                    *self.length.lock().unwrap() = length;
                    true
                }
                None => false,
            }
        }

        fn show(&self, live_text: &LiveText) {
            self.shown.lock().unwrap().push(live_text.clone());
        }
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

    fn live_server(url: &str, log: &Log) -> WindowedLiveServer {
        following(
            live_server_config(url, None, INTERVAL),
            Box::new(FakeSpeechDetector),
            log,
        )
    }

    fn following(
        config: LiveServerConfig,
        detector: Box<dyn SpeechDetector>,
        log: &Log,
    ) -> WindowedLiveServer {
        WindowedLiveServer::with(config, detector, &TIMEOUTS, Box::new(log.clone()))
    }

    fn with_lengths(url: &str, context: Duration, longest_window: Duration) -> LiveServerConfig {
        LiveServerConfig {
            context,
            longest_window,
            ..live_server_config(url, None, INTERVAL)
        }
    }

    /// Hears speech in the samples of a [`Growing`] recording whose milliseconds lie in its ranges.
    struct SpeechAt(Vec<(i16, i16)>);

    impl SpeechDetector for SpeechAt {
        fn segments(&self, samples: &[i16]) -> Vec<Range<usize>> {
            runs(samples, |millisecond| {
                self.0
                    .iter()
                    .any(|&(start, end)| (start..end).contains(&millisecond))
            })
        }
    }

    fn hearing(config: LiveServerConfig, speech: &[(i16, i16)]) -> WindowedLiveServer {
        following(config, Box::new(SpeechAt(speech.to_vec())), &Log::default())
    }

    /// A `verbose_json` answer with the words and their times in the window.
    fn answer(words: &[(&str, f64, f64)]) -> (u16, String) {
        let words: Vec<String> = words
            .iter()
            .map(|(word, start, end)| {
                format!(r#"{{"word":{word:?},"start":{start},"end":{end},"confidence":0.9}}"#)
            })
            .collect();
        (
            200,
            format!(
                r#"{{"task":"transcribe","language":"de","duration":1.0,"text":"","words":[{}]}}"#,
                words.join(",")
            ),
        )
    }

    fn live_text(agreed: &str, tentative: &str) -> LiveText {
        LiveText {
            agreed: agreed.to_owned(),
            tentative: tentative.to_owned(),
        }
    }

    /// The window a request sent, as the milliseconds of its first and last sample.
    fn window(request: &Request) -> (i16, i16) {
        let parts = request.multipart();
        let samples = decode(&parts.last().unwrap().data).samples;
        (samples[0], *samples.last().unwrap())
    }

    /// The stretches of the recording a request's window held, as the milliseconds of the first
    /// and last sample of each.
    fn pieces(request: &Request) -> Vec<(i16, i16)> {
        let parts = request.multipart();
        let mut pieces: Vec<(i16, i16)> = Vec::new();
        for millisecond in decode(&parts.last().unwrap().data).samples {
            match pieces.last_mut() {
                Some((_, last)) if millisecond == *last || millisecond == *last + 1 => {
                    *last = millisecond;
                }
                _ => pieces.push((millisecond, millisecond)),
            }
        }
        pieces
    }

    fn requests(fake: &FakeHttpServer) -> Vec<Request> {
        fake.requests.try_iter().collect()
    }

    #[test]
    fn the_live_client_sends_windows_at_the_interval_and_shows_the_part_two_windows_agree_on() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("Hallo", 0.1, 0.4), ("Welt", 0.5, 0.9)]),
            answer(&[("Hallo", 0.1, 0.4), ("Welt,", 0.5, 0.9), ("wie", 1.2, 1.5)]),
            answer(&[
                ("Hallo", 0.1, 0.4),
                ("Welt,", 0.5, 0.9),
                ("wie", 1.2, 1.5),
                ("geht's?", 1.6, 2.1),
            ]),
        ]);
        let recording = Growing::new(&[SECOND, 2 * SECOND, 3 * SECOND]);
        let started = Instant::now();

        live_server(&fake.url, &Log::default()).follow(&recording);

        assert_eq!(
            recording.shown(),
            [
                live_text("", "Hallo Welt"),
                live_text("Hallo Welt,", "wie"),
                live_text("Hallo Welt, wie", "geht's?"),
            ]
        );
        let requests = requests(&fake);
        assert_eq!(
            requests.iter().map(window).collect::<Vec<_>>(),
            [(0, 999), (0, 1999), (0, 2999)],
            "each window reaches back the context before the agreed text ends, to the start at first"
        );
        for request in &requests {
            assert_eq!(request.path, "/v1/audio/transcriptions");
            assert_eq!(request.header("authorization"), None);
            let parts = request.multipart();
            assert_eq!(
                parts
                    .iter()
                    .map(|part| part.name.as_str())
                    .collect::<Vec<_>>(),
                [
                    "model",
                    "response_format",
                    "timestamp_granularities[]",
                    "file"
                ]
            );
            let fields: Vec<(String, Vec<u8>)> = parts
                .into_iter()
                .map(|part| (part.name, part.data))
                .take(3)
                .collect();
            assert_eq!(
                fields,
                [
                    (
                        "model".to_owned(),
                        b"parakeet-tdt-0.6b-v3.oss-align.q8_0".to_vec()
                    ),
                    ("response_format".to_owned(), b"verbose_json".to_vec()),
                    ("timestamp_granularities[]".to_owned(), b"word".to_vec()),
                ]
            );
        }
        let mut since = started;
        for (until, woke) in recording.waits.lock().unwrap().clone() {
            assert!(
                (INTERVAL..INTERVAL + INTERVAL / 2).contains(&(until - since)),
                "{:?}",
                until - since
            );
            since = woke;
        }
    }

    #[test]
    fn a_live_text_that_did_not_change_is_not_shown_again() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("Hallo", 0.6, 0.9)]),
            answer(&[("Hallo", 0.6, 0.9)]),
        ]);
        let recording = Growing::new(&[SECOND, SECOND + SECOND / 2]);

        live_server(&fake.url, &Log::default()).follow(&recording);

        assert_eq!(requests(&fake).len(), 2);
        assert_eq!(recording.shown(), [live_text("", "Hallo")]);
    }

    #[test]
    fn an_answer_with_text_but_no_word_times_is_a_failure() {
        let fake = FakeHttpServer::start(vec![(
            200,
            r#"{"text":"Hallo Welt","words":[]}"#.to_owned(),
        )]);
        let log = Log::default();
        let recording = Growing::new(&[SECOND]);

        live_server(&fake.url, &log).follow(&recording);

        assert_eq!(recording.shown(), []);
        assert_eq!(
            log.lines(),
            [
                "copper-dictate: the live server failed, and the live preview of this dictation goes \
              on without logging its failures again: its answer has text but no word times"
            ]
        );
    }

    #[test]
    fn a_window_without_words_is_no_failure() {
        let fake = FakeHttpServer::start(vec![
            (200, r#"{"text":"","words":[]}"#.to_owned()),
            answer(&[("Hallo", 0.1, 0.4)]),
        ]);
        let log = Log::default();
        let recording = Growing::new(&[SECOND, 2 * SECOND]);

        live_server(&fake.url, &log).follow(&recording);

        assert_eq!(log.lines(), Vec::<String>::new());
        assert_eq!(recording.shown(), [live_text("", "Hallo")]);
    }

    #[test]
    fn a_last_word_a_second_of_two_agreeing_windows_follows_is_agreed_on() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("Hallo", 0.1, 0.4), ("Welt.", 0.5, 0.9)]),
            answer(&[("Hallo", 0.1, 0.4), ("Welt.", 0.5, 0.9)]),
        ]);
        let recording = Growing::new(&[SECOND, 2 * SECOND]);

        live_server(&fake.url, &Log::default()).follow(&recording);

        assert_eq!(
            recording.shown(),
            [live_text("", "Hallo Welt."), live_text("Hallo Welt.", "")]
        );
    }

    #[test]
    fn a_last_word_agreed_on_after_a_silence_stays_when_a_later_window_hears_other_words() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("es.", 0.2, 0.5)]),
            answer(&[("es.", 0.2, 0.5)]),
            answer(&[("yes.", 0.2, 0.5), ("Okay.", 2.2, 2.6)]),
        ]);
        let recording = Growing::new(&[SECOND, 2 * SECOND, 3 * SECOND]);

        live_server(&fake.url, &Log::default()).follow(&recording);

        assert_eq!(
            recording.shown(),
            [
                live_text("", "es."),
                live_text("es.", ""),
                live_text("es.", "Okay.")
            ]
        );
    }

    #[test]
    fn a_window_without_pauses_reaches_back_the_set_context_before_the_end_of_the_agreed_text() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("eins", 0.5, 1.0), ("zwei", 1.5, 2.0), ("drei", 3.0, 3.5)]),
            answer(&[
                ("eins", 0.5, 1.0),
                ("zwei", 1.5, 2.0),
                ("drei", 3.0, 3.5),
                ("vier", 4.2, 4.6),
            ]),
            answer(&[("vier", 2.7, 3.1), ("fünf", 3.5, 4.0)]),
        ]);
        let recording = Growing::new(&[4 * SECOND, 5 * SECOND, 6 * SECOND]);

        following(
            with_lengths(&fake.url, Duration::from_secs(2), Duration::from_secs(15)),
            Box::new(FakeSpeechDetector),
            &Log::default(),
        )
        .follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(window).collect::<Vec<_>>(),
            [(0, 3999), (0, 4999), (1500, 5999)]
        );
        assert_eq!(
            recording.shown().last(),
            Some(&live_text("eins zwei drei vier", "fünf"))
        );
    }

    #[test]
    fn the_words_a_fifteen_second_window_leaves_out_are_agreed_on_as_they_stand() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("eins", 1.0, 2.0), ("zwei", 4.0, 5.0), ("drei", 9.0, 9.5)]),
            answer(&[("drei", 6.0, 6.5), ("vier", 10.0, 11.0)]),
        ]);
        let recording = Growing::new(&[10 * SECOND, 18 * SECOND]);

        following(
            with_lengths(&fake.url, Duration::from_secs(2), Duration::from_secs(15)),
            Box::new(FakeSpeechDetector),
            &Log::default(),
        )
        .follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(window).collect::<Vec<_>>(),
            [(0, 9999), (3000, 17999)]
        );
        assert_eq!(
            recording.shown(),
            [
                live_text("", "eins zwei drei"),
                live_text("eins zwei drei", "vier")
            ]
        );
    }

    #[test]
    fn a_window_stays_fifteen_seconds_long_when_the_last_word_it_leaves_out_ends_early() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("eins", 1.0, 2.0), ("zwei", 3.5, 4.0), ("drei", 6.0, 6.5)]),
            answer(&[("drei", 3.0, 3.5), ("vier", 7.0, 8.0)]),
        ]);
        let recording = Growing::new(&[10 * SECOND, 18 * SECOND]);

        following(
            with_lengths(&fake.url, Duration::from_secs(2), Duration::from_secs(15)),
            Box::new(FakeSpeechDetector),
            &Log::default(),
        )
        .follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(window).collect::<Vec<_>>(),
            [(0, 9999), (3000, 17999)]
        );
        assert_eq!(
            recording.shown(),
            [
                live_text("", "eins zwei drei"),
                live_text("eins zwei drei", "vier")
            ]
        );
    }

    #[test]
    fn a_word_in_the_first_two_seconds_of_a_fifteen_second_window_is_left_out() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("eins", 6.0, 7.0), ("zwei", 8.0, 9.0)]),
            answer(&[
                ("ähm", 0.5, 1.0),
                ("eins", 3.0, 4.0),
                ("zwei", 5.0, 6.0),
                ("drei", 7.0, 8.0),
            ]),
        ]);
        let recording = Growing::new(&[10 * SECOND, 18 * SECOND]);

        following(
            with_lengths(&fake.url, Duration::from_secs(2), Duration::from_secs(15)),
            Box::new(FakeSpeechDetector),
            &Log::default(),
        )
        .follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(window).collect::<Vec<_>>(),
            [(0, 9999), (3000, 17999)]
        );
        assert_eq!(
            recording.shown(),
            [live_text("", "eins zwei"), live_text("eins zwei", "drei")]
        );
    }

    #[test]
    fn the_key_goes_with_every_request() {
        let fake = FakeHttpServer::start(vec![answer(&[("Hallo", 0.1, 0.4)])]);
        let recording = Growing::new(&[SECOND]);

        following(
            live_server_config(&fake.url, Some("sk-live"), INTERVAL),
            Box::new(FakeSpeechDetector),
            &Log::default(),
        )
        .follow(&recording);

        assert_eq!(
            fake.requests.recv().unwrap().header("authorization"),
            Some("Bearer sk-live")
        );
    }

    #[test]
    fn a_failing_live_server_costs_one_log_line_per_dictation_and_shows_text_once_it_answers() {
        let fake = FakeHttpServer::start(vec![
            (503, "loading".to_owned()),
            (200, r#"{"text":"no words"}"#.to_owned()),
            answer(&[("zurück", 0.2, 0.6)]),
            (500, "down again".to_owned()),
        ]);
        let log = Log::default();
        let live_server = live_server(&fake.url, &log);
        let recording = Growing::new(&[SECOND, 2 * SECOND, 3 * SECOND]);

        live_server.follow(&recording);

        assert_eq!(requests(&fake).len(), 3, "a window at every interval");
        assert_eq!(recording.shown(), [live_text("", "zurück")]);
        assert_eq!(
            log.lines(),
            [
                "copper-dictate: the live server failed, and the live preview of this dictation goes \
              on without logging its failures again: it answered 503: loading"
            ]
        );

        live_server.follow(&Growing::new(&[SECOND]));

        assert_eq!(log.lines().len(), 2, "the next dictation logs its own");
        assert!(
            log.lines()[1].ends_with("it answered 500: down again"),
            "{:?}",
            log.lines()
        );
    }

    #[test]
    fn a_window_without_samples_sends_nothing() {
        let fake = FakeHttpServer::start(Vec::new());
        let log = Log::default();
        let recording = Growing::new(&[0, 0]);

        live_server(&fake.url, &log).follow(&recording);

        assert_eq!(requests(&fake).len(), 0);
        assert_eq!(log.lines(), Vec::<String>::new(), "no request failed");
        assert_eq!(recording.shown(), []);
    }

    #[test]
    fn a_window_holds_only_the_speech_with_each_pause_shortened_to_four_tenths_of_a_second() {
        let fake = FakeHttpServer::start(vec![answer(&[("Hallo", 0.2, 0.6)])]);
        let recording = Growing::new(&[5 * SECOND]);

        hearing(
            live_server_config(&fake.url, None, INTERVAL),
            &[(0, 1000), (3000, 4000), (4300, 5000)],
        )
        .follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(pieces).collect::<Vec<_>>(),
            [vec![(0, 1199), (2800, 4999)]]
        );
    }

    #[test]
    fn a_window_reaches_back_the_set_speech_before_the_end_of_the_agreed_text_across_a_pause() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("eins", 0.2, 0.8), ("zwei", 1.5, 1.9)]),
            answer(&[("eins", 0.2, 0.8), ("zwei", 1.5, 1.9), ("drei", 2.4, 2.8)]),
            answer(&[("zwei", 0.5, 0.9), ("drei", 1.5, 1.9), ("vier", 2.0, 2.4)]),
        ]);
        let recording = Growing::new(&[
            3500 * SECOND / 1000,
            4500 * SECOND / 1000,
            5500 * SECOND / 1000,
        ]);

        hearing(
            with_lengths(&fake.url, Duration::from_secs(1), Duration::from_secs(15)),
            &[(0, 1000), (3000, 5000)],
        )
        .follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(pieces).collect::<Vec<_>>(),
            [
                vec![(0, 1199), (2800, 3499)],
                vec![(0, 1199), (2800, 4499)],
                vec![(900, 1199), (2800, 5199)],
            ]
        );
        assert_eq!(
            recording.shown(),
            [
                live_text("", "eins zwei"),
                live_text("eins zwei", "drei"),
                live_text("eins zwei drei", "vier"),
            ]
        );
    }

    #[test]
    fn a_window_holds_at_most_the_set_window_of_speech() {
        let fake = FakeHttpServer::start(vec![answer(&[("drei", 1.0, 1.4)])]);
        let recording = Growing::new(&[6500 * SECOND / 1000]);

        hearing(
            with_lengths(&fake.url, Duration::from_secs(1), Duration::from_secs(3)),
            &[(0, 2000), (4000, 6000)],
        )
        .follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(pieces).collect::<Vec<_>>(),
            [vec![(1600, 2199), (3800, 6199)]]
        );
    }

    #[test]
    fn no_window_goes_to_the_live_server_while_no_new_speech_came() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("Hallo", 0.2, 0.8)]),
            answer(&[("Hallo", 0.2, 0.8)]),
            answer(&[("Hallo", 0.2, 0.8)]),
            answer(&[("Welt", 1.9, 2.3)]),
            answer(&[("Welt", 1.9, 2.3)]),
        ]);
        let recording = Growing::new(&[
            SECOND,
            2 * SECOND,
            3 * SECOND,
            4 * SECOND,
            5 * SECOND,
            6 * SECOND,
            7 * SECOND,
        ]);

        hearing(
            live_server_config(&fake.url, None, INTERVAL),
            &[(0, 1500), (5200, 7000)],
        )
        .follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(pieces).collect::<Vec<_>>(),
            [
                vec![(0, 999)],
                vec![(0, 1699)],
                vec![(0, 1699)],
                vec![(0, 1699), (5000, 5999)],
                vec![(0, 1699), (5000, 6999)],
            ],
            "windows at 1, 2 and 3 s, none in the pause once one held a second after its speech, \
             then again at 6 and 7 s"
        );
        assert_eq!(
            recording.shown(),
            [
                live_text("", "Hallo"),
                live_text("Hallo", ""),
                live_text("Hallo", "Welt"),
                live_text("Hallo Welt", ""),
            ]
        );
    }

    #[test]
    fn the_time_after_the_last_word_counts_in_the_recording_not_in_the_shortened_window() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("Hallo", 0.3, 0.9)]),
            answer(&[("Hallo", 0.3, 0.9)]),
        ]);
        let recording = Growing::new(&[SECOND, 2 * SECOND]);

        hearing(live_server_config(&fake.url, None, INTERVAL), &[(0, 1000)]).follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(pieces).collect::<Vec<_>>(),
            [vec![(0, 999)], vec![(0, 1199)]]
        );
        assert_eq!(
            recording.shown(),
            [live_text("", "Hallo"), live_text("Hallo", "")]
        );
    }

    #[test]
    fn a_last_word_is_agreed_on_once_the_set_time_of_the_recording_follows_it() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("Hallo", 0.3, 0.9)]),
            answer(&[("Hallo", 0.3, 0.9)]),
        ]);
        let recording = Growing::new(&[SECOND, SECOND + SECOND / 2]);

        hearing(
            LiveServerConfig {
                settled_after: Duration::from_millis(500),
                ..live_server_config(&fake.url, None, INTERVAL)
            },
            &[(0, 1000)],
        )
        .follow(&recording);

        assert_eq!(
            recording.shown(),
            [live_text("", "Hallo"), live_text("Hallo", "")]
        );
    }

    #[test]
    fn a_window_the_live_server_failed_on_is_sent_again_after_the_speech_ended() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("Hallo", 0.3, 0.9)]),
            (503, "loading".to_owned()),
            answer(&[("Hallo", 0.3, 0.9)]),
        ]);
        let recording = Growing::new(&[SECOND, 2 * SECOND, 3 * SECOND, 4 * SECOND]);

        hearing(live_server_config(&fake.url, None, INTERVAL), &[(0, 1000)]).follow(&recording);

        assert_eq!(requests(&fake).len(), 3);
        assert_eq!(
            recording.shown(),
            [live_text("", "Hallo"), live_text("Hallo", "")]
        );
    }

    #[test]
    fn a_time_in_the_window_lies_where_its_piece_lies_in_the_recording() {
        let window = Window {
            samples: Vec::new(),
            pieces: vec![0..SECOND, 5 * SECOND..6 * SECOND],
            end: 6 * SECOND,
        };

        assert!((window.in_recording(0.5) - 0.5).abs() < 1e-9);
        assert!((window.in_recording(1.0) - 1.0).abs() < 1e-9);
        assert!((window.in_recording(1.25) - 5.25).abs() < 1e-9);
        assert!((window.in_recording(3.0) - 6.0).abs() < 1e-9);
    }

    fn word(text: &str, start: f64, end: f64) -> Word {
        Word {
            text: text.to_owned(),
            start,
            end,
        }
    }

    #[test]
    fn a_last_word_less_than_a_second_before_the_end_of_the_window_stays_tentative() {
        let mut agreement = Agreement::new(1.0);
        agreement.agree(vec![word("eins", 0.0, 0.5), word("zwei", 0.6, 1.0)], 1.0);

        let agreed = agreement.agree(vec![word("eins", 0.0, 0.5), word("zwei", 0.6, 1.0)], 1.9);

        assert_eq!(agreed, live_text("eins", "zwei"));
    }

    #[test]
    fn windows_agree_up_to_their_first_difference() {
        let mut agreement = Agreement::new(1.0);
        agreement.agree(
            vec![
                word("eins", 0.0, 0.5),
                word("zwei", 0.6, 1.0),
                word("drei", 1.1, 1.5),
                word("vier", 1.6, 2.0),
            ],
            2.0,
        );

        let agreed = agreement.agree(
            vec![
                word("eins", 0.0, 0.5),
                word("zwo", 0.6, 1.0),
                word("drei", 1.1, 1.5),
                word("vier", 1.6, 2.0),
            ],
            2.0,
        );

        assert_eq!(agreed, live_text("eins", "zwo drei vier"));
    }

    #[test]
    fn words_are_compared_without_case_and_punctuation_and_a_hyphen_splits_them() {
        assert_eq!(normalised("Welt,"), normalised("welt"));
        assert_eq!(normalised("Fast-Forward"), normalised("fast forward"));
        assert_eq!(normalised("Grüße!"), ["grüße"]);
        assert_eq!(normalised("geht's"), ["geht's"]);
        assert_eq!(normalised("—"), Vec::<String>::new());
        assert_ne!(normalised("eins"), normalised("zwei"));
    }

    #[test]
    fn a_word_heard_again_at_the_seam_of_the_agreed_text_is_dropped() {
        let mut agreement = Agreement::new(1.0);
        agreement.agree(
            vec![
                word("eins", 0.0, 0.5),
                word("zwei", 0.6, 1.0),
                word("x", 1.2, 1.3),
            ],
            1.5,
        );
        agreement.agree(
            vec![
                word("eins", 0.0, 0.5),
                word("zwei", 0.6, 1.0),
                word("x", 1.2, 1.3),
            ],
            1.5,
        );

        let agreed = agreement.agree(
            vec![
                word("zwei", 1.1, 1.4),
                word("drei", 1.6, 1.8),
                word("vier", 1.9, 2.2),
            ],
            2.2,
        );

        assert_eq!(agreed, live_text("eins zwei", "drei vier"));
    }

    #[test]
    fn a_word_whose_middle_lies_in_the_agreed_text_is_left_out() {
        let mut agreement = Agreement::new(1.0);
        agreement.agree(vec![word("eins", 0.0, 0.5), word("zwei", 0.6, 1.0)], 1.5);
        agreement.agree(vec![word("eins", 0.0, 0.5), word("zwei", 0.6, 1.0)], 1.5);

        let agreed = agreement.agree(vec![word("ein", 0.1, 0.7), word("drei", 0.8, 1.0)], 1.5);

        assert_eq!(agreed, live_text("eins", "drei"));
    }
}
