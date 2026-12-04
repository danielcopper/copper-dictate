use std::fmt::Display;
use std::io::{self, Write};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use ureq::Agent;

use crate::audio::wav;
use crate::config::LiveServerConfig;
use crate::log;
use crate::servers::{self, AgentTimeouts, PostFailure};
use crate::session::{LiveRecording, LiveServer, LiveText, Recording};

/// How far before the end of the agreed text a window starts, so that a word the last window
/// cut off is heard whole.
const LEFT: f64 = 2.0;
/// Keeps a request's cost from growing with the length of the dictation.
const LONGEST_WINDOW: f64 = 15.0;
/// A window's first word that repeats the last agreed one and starts this soon after the agreed
/// text's end is that word heard again.
const SEAM: f64 = 0.5;
/// How much of the newer window must follow a last word both windows heard before it is agreed
/// on, so that a word the speaker may still be saying stays tentative.
const AFTER_LAST_WORD: f64 = 1.0;

struct Timeouts {
    connect: Duration,
    request: Duration,
}

const TIMEOUTS: Timeouts = Timeouts {
    connect: Duration::from_secs(5),
    request: Duration::from_secs(10),
};

/// A transcription endpoint the client sends windows of the recording to, at the interval and
/// one at a time; the agreed text holds the words two windows in a row agree on and those that
/// no longer fit in a window.
pub(crate) struct WindowedLiveServer {
    agent: Agent,
    config: LiveServerConfig,
    request_timeout: Duration,
    err: Mutex<Box<dyn Write + Send>>,
}

impl WindowedLiveServer {
    pub(crate) fn new(config: LiveServerConfig) -> Self {
        Self::with(config, &TIMEOUTS, Box::new(io::stderr()))
    }

    fn with(config: LiveServerConfig, timeouts: &Timeouts, err: Box<dyn Write + Send>) -> Self {
        Self {
            agent: servers::agent(&AgentTimeouts {
                connect: timeouts.connect,
                write: timeouts.request,
                body: timeouts.request,
            }),
            config,
            request_timeout: timeouts.request,
            err: Mutex::new(err),
        }
    }

    fn log(&self, message: impl Display) {
        let mut err = self.err.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = log::write(&mut *err, message);
    }

    fn transcribe(&self, window: &[i16], offset: f64) -> Result<Vec<Word>, String> {
        let wav = wav::encode(window).map_err(|error| error.to_string())?;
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
                start: offset + word.start,
                end: offset + word.end,
            })
            .collect())
    }
}

impl LiveServer for WindowedLiveServer {
    fn follow(&self, recording: &dyn LiveRecording) {
        let mut agreement = Agreement::default();
        let mut shown = LiveText::default();
        let mut failed = false;
        let mut due = Instant::now() + self.config.interval;
        while recording.records_until(due) {
            due = Instant::now() + self.config.interval;
            let earliest = sample_at(agreement.window_start());
            let Some(recorded) = recording.recorded(earliest) else {
                return;
            };
            let end = seconds(earliest + recorded.len());
            let start = sample_at(agreement.window_ending_at(end)).max(earliest);
            let window = recorded.get(start - earliest..).unwrap_or_default();
            if window.is_empty() {
                continue;
            }
            match self.transcribe(window, seconds(start)) {
                Ok(words) => {
                    let live_text = agreement.agree(words, end);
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

/// A word of the live text, where it lies in the recording in seconds from its start.
#[derive(Debug, Clone, PartialEq)]
struct Word {
    text: String,
    start: f64,
    end: f64,
}

/// The live text of one dictation as the windows heard it.
#[derive(Debug, Default)]
struct Agreement {
    agreed: Vec<Word>,
    /// The end of the last agreed word, or the point up to which a long window agreed on the
    /// words as they stood.
    agreed_until: f64,
    /// The words of the last window after the agreed ones.
    tentative: Vec<Word>,
}

impl Agreement {
    fn window_start(&self) -> f64 {
        (self.agreed_until - LEFT).max(0.0)
    }

    /// Where a window ending at `end` starts; the tentative words it would leave out are agreed
    /// on as they stand.
    fn window_ending_at(&mut self, end: f64) -> f64 {
        if end - LONGEST_WINDOW > self.agreed_until - LEFT {
            let bound = end - LONGEST_WINDOW + LEFT;
            let left_out = self
                .tentative
                .iter()
                .take_while(|word| word.end <= bound)
                .count();
            let agreed_until = self
                .tentative
                .get(left_out.wrapping_sub(1))
                .map_or(bound, |word| word.end);
            self.agreed.extend(self.tentative.drain(..left_out));
            self.agreed_until = self.agreed_until.max(agreed_until);
        }
        self.window_start().max(end - LONGEST_WINDOW)
    }

    /// Takes the words of a window ending at `end`: those that both it and the last window heard
    /// after the agreed text are agreed on, its last word only once a second of the window
    /// follows it.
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
            .is_some_and(|last| end - last.end >= AFTER_LAST_WORD)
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
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{Agreement, TIMEOUTS, WindowedLiveServer, Word, normalised};
    use crate::session::{LiveRecording, LiveServer, LiveText};
    use crate::test_support::{FakeHttpServer, Request, decode, live_server_config};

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
        WindowedLiveServer::with(
            live_server_config(url, None, INTERVAL),
            &TIMEOUTS,
            Box::new(log.clone()),
        )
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
            "each window starts two seconds before the agreed text ends, at the start at first"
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
    fn a_window_starts_two_seconds_before_the_end_of_the_agreed_text() {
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

        live_server(&fake.url, &Log::default()).follow(&recording);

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

        live_server(&fake.url, &Log::default()).follow(&recording);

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

        live_server(&fake.url, &Log::default()).follow(&recording);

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

        live_server(&fake.url, &Log::default()).follow(&recording);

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

        WindowedLiveServer::with(
            live_server_config(&fake.url, Some("sk-live"), INTERVAL),
            &TIMEOUTS,
            Box::new(Log::default()),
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

    fn word(text: &str, start: f64, end: f64) -> Word {
        Word {
            text: text.to_owned(),
            start,
            end,
        }
    }

    #[test]
    fn a_last_word_less_than_a_second_before_the_end_of_the_window_stays_tentative() {
        let mut agreement = Agreement::default();
        agreement.agree(vec![word("eins", 0.0, 0.5), word("zwei", 0.6, 1.0)], 1.0);

        let agreed = agreement.agree(vec![word("eins", 0.0, 0.5), word("zwei", 0.6, 1.0)], 1.9);

        assert_eq!(agreed, live_text("eins", "zwei"));
    }

    #[test]
    fn windows_agree_up_to_their_first_difference() {
        let mut agreement = Agreement::default();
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
        let mut agreement = Agreement::default();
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
        let mut agreement = Agreement::default();
        agreement.agree(vec![word("eins", 0.0, 0.5), word("zwei", 0.6, 1.0)], 1.5);
        agreement.agree(vec![word("eins", 0.0, 0.5), word("zwei", 0.6, 1.0)], 1.5);

        let agreed = agreement.agree(vec![word("ein", 0.1, 0.7), word("drei", 0.8, 1.0)], 1.5);

        assert_eq!(agreed, live_text("eins", "drei"));
    }
}
