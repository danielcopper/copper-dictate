mod agreement;
mod window;

use std::fmt::Display;
use std::io::{self, Write};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde::Deserialize;
use ureq::Agent;

use crate::audio::wav;
use crate::config::LiveServerConfig;
use crate::dictation::{EndedLive, LiveRecording, LiveServer, LiveText, SpeechDetector};
use crate::log;
use crate::servers::{self, AgentTimeouts, PostFailure};

use self::agreement::{Agreement, Word};
use self::window::{Lengths, Speech, Window, seconds};

struct Timeouts {
    connect: Duration,
    request: Duration,
}

const TIMEOUTS: Timeouts = Timeouts {
    connect: Duration::from_secs(5),
    request: Duration::from_secs(10),
};

/// A transcriptions endpoint the client sends windows of the recording's speech to, at the interval,
/// one at a time, and only while speech comes or no answered window has yet held the last of it with
/// `settled_after` after it, and once more after stop over the speech not yet answered when the
/// recording's rest is given; the agreed text holds the words two windows in a row agree on and the
/// oldest words of a tentative text that, with two seconds before it, or the context when that is
/// shorter, no longer fits in one window.
pub(crate) struct WindowedLiveServer {
    agent: Agent,
    config: LiveServerConfig,
    detector: Box<dyn SpeechDetector>,
    request_timeout: Duration,
    err: Mutex<Box<dyn Write + Send>>,
}

impl WindowedLiveServer {
    #[cfg(feature = "desktop")]
    pub(crate) fn new(config: LiveServerConfig, detector: Box<dyn SpeechDetector>) -> Self {
        Self::with(config, detector, &TIMEOUTS, Box::new(io::stderr()))
    }

    /// For a caller that logs the failures [`EndedLive::failed`] hands back itself.
    pub(crate) fn unlogged(config: LiveServerConfig, detector: Box<dyn SpeechDetector>) -> Self {
        Self::with(config, detector, &TIMEOUTS, Box::new(io::sink()))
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
    fn follow(&self, recording: &dyn LiveRecording) -> EndedLive {
        let mut following = Following::new(&self.config);
        let mut due = Instant::now() + self.config.interval;
        while recording.records_until(due) {
            due = Instant::now() + self.config.interval;
            let Some(recorded) = recording.recorded(following.speech.len()) else {
                break;
            };
            following.speech.take(recorded, self.detector.as_ref());
            if self.answer(&mut following, false) {
                recording.show(&following.shown);
            }
        }
        if let Some(rest) = recording.rest(following.speech.len()) {
            following.speech.take(rest, self.detector.as_ref());
            self.answer(&mut following, true);
        }
        EndedLive {
            live_text: following.shown,
            missed: following.missed.map(|(_, reason)| reason),
            failed: following.failed,
        }
    }

    fn interval(&self) -> Duration {
        self.config.interval
    }
}

impl WindowedLiveServer {
    /// Sends the next window when one is due, or the last one over the speech not yet answered;
    /// whether the live text changed.
    fn answer(&self, following: &mut Following, last: bool) -> bool {
        let Some(last_speech) = following.speech.last_end() else {
            return false;
        };
        let due = if last {
            last_speech > following.answered.speech
        } else {
            following
                .answered
                .wants_window(last_speech, following.lengths.settled_after)
        };
        if !due {
            return false;
        }
        let Some(window) = following
            .speech
            .window(following.agreement.agreed_until(), &following.lengths)
        else {
            return false;
        };
        if let Some(until) = window.leaves_out {
            following
                .agreement
                .leave_out(until.min(seconds(following.answered.end)));
        }
        match self.transcribe(&window) {
            Ok(words) => {
                if following
                    .missed
                    .as_ref()
                    .is_some_and(|(answered_until, _)| {
                        following
                            .speech
                            .speech_between(*answered_until..window.start())
                            == 0
                    })
                {
                    following.missed = None;
                }
                following.answered = Answered {
                    speech: last_speech,
                    end: window.end,
                };
                let live_text = following.agreement.agree(words, seconds(window.end));
                if live_text == following.shown {
                    return false;
                }
                following.shown = live_text;
                true
            }
            Err(reason) => {
                if last {
                    self.log(format_args!(
                        "the live server failed on the last window after stop, so this \
                         dictation's live text stays as it stood at stop: {reason}"
                    ));
                } else if !following.logged {
                    following.logged = true;
                    self.log(format_args!(
                        "the live server failed, and its further failures while this dictation \
                         records are not logged: {reason}"
                    ));
                }
                following.failed.get_or_insert_with(|| reason.clone());
                let answered_until = following
                    .missed
                    .as_ref()
                    .map_or(following.answered.end, |(answered_until, _)| {
                        *answered_until
                    });
                following.missed = Some((answered_until, reason));
                false
            }
        }
    }
}

struct Following {
    lengths: Lengths,
    speech: Speech,
    agreement: Agreement,
    answered: Answered,
    shown: LiveText,
    logged: bool,
    failed: Option<String>,
    /// Where the answered recording ended at the first failure whose lost speech no answer has held
    /// since, and the last failure's reason.
    missed: Option<(usize, String)>,
}

impl Following {
    fn new(config: &LiveServerConfig) -> Self {
        let lengths = Lengths::of(config);
        Self {
            agreement: Agreement::new(seconds(lengths.settled_after)),
            lengths,
            speech: Speech::default(),
            answered: Answered::default(),
            shown: LiveText::default(),
            logged: false,
            failed: None,
            missed: None,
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

/// What the last window the live server answered held, in samples of the recording.
#[derive(Default)]
struct Answered {
    /// The end of its last speech.
    speech: usize,
    /// The recording's length when it was cut.
    end: usize,
}

impl Answered {
    fn wants_window(&self, last_speech: usize, settled_after: usize) -> bool {
        last_speech > self.speech || self.end < last_speech + settled_after
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::ops::Range;
    use std::sync::Mutex;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{TIMEOUTS, WindowedLiveServer};
    use crate::config::LiveServerConfig;
    use crate::dictation::{EndedLive, LiveRecording, LiveServer, LiveText, SpeechDetector};
    use crate::test_support::{
        FakeHttpServer, FakeSpeechDetector, Log, Request, decode, live_server_config, runs,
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
        /// The recording's length after the microphone stopped, when the dictation's text is its
        /// live text.
        stopped_at: Option<usize>,
    }

    impl Growing {
        fn new(lengths: &[usize]) -> Self {
            Self {
                lengths: Mutex::new(lengths.iter().copied().collect()),
                length: Mutex::new(0),
                waits: Mutex::default(),
                shown: Mutex::default(),
                stopped_at: None,
            }
        }

        fn stopping_at(lengths: &[usize], stopped_at: usize) -> Self {
            Self {
                stopped_at: Some(stopped_at),
                ..Self::new(lengths)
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

        fn rest(&self, from: usize) -> Option<Vec<i16>> {
            self.stopped_at
                .map(|end| (from.min(end)..end).map(millisecond_of).collect())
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
    fn the_live_server_tells_its_interval() {
        let server = WindowedLiveServer::unlogged(
            live_server_config(
                "http://127.0.0.1:1/v1/audio/transcriptions",
                None,
                Duration::from_millis(250),
            ),
            Box::new(FakeSpeechDetector),
        );

        assert_eq!(server.interval(), Duration::from_millis(250));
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
    fn after_stop_one_last_window_over_the_speech_not_yet_answered_ends_the_live_text() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("Hallo", 0.1, 0.4)]),
            answer(&[("Hallo", 0.1, 0.4), ("Welt.", 1.2, 1.6)]),
        ]);
        let recording = Growing::stopping_at(&[SECOND], 2 * SECOND);

        let ended = live_server(&fake.url, &Log::default()).follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(window).collect::<Vec<_>>(),
            [(0, 999), (0, 1999)]
        );
        assert_eq!(ended.live_text.whole(), "Hallo Welt.");
        assert_eq!(ended.missed, None);
        assert_eq!(
            recording.shown(),
            [live_text("", "Hallo")],
            "the last window's text is not shown"
        );
    }

    #[test]
    fn a_last_window_that_fails_leaves_the_live_text_as_it_stood_at_stop_and_says_why_it_may_miss_words()
     {
        let fake = FakeHttpServer::start(vec![
            answer(&[("Hallo", 0.1, 0.4)]),
            (500, "down".to_owned()),
        ]);
        let recording = Growing::stopping_at(&[SECOND], 2 * SECOND);

        let ended = live_server(&fake.url, &Log::default()).follow(&recording);

        assert_eq!(requests(&fake).len(), 2);
        assert_eq!(
            ended,
            EndedLive {
                live_text: live_text("", "Hallo"),
                missed: Some("it answered 500: down".to_owned()),
                failed: Some("it answered 500: down".to_owned()),
            }
        );
    }

    #[test]
    fn the_last_windows_failure_is_logged_after_a_failure_while_recording() {
        let fake =
            FakeHttpServer::start(vec![(503, "loading".to_owned()), (500, "down".to_owned())]);
        let log = Log::default();
        let recording = Growing::stopping_at(&[SECOND], 2 * SECOND);

        live_server(&fake.url, &log).follow(&recording);

        assert_eq!(
            log.lines(),
            [
                "copper-dictate: the live server failed, and its further failures while this \
                 dictation records are not logged: it answered 503: loading",
                "copper-dictate: the live server failed on the last window after stop, so this \
                 dictation's live text stays as it stood at stop: it answered 500: down",
            ]
        );
    }

    #[test]
    fn no_last_window_goes_out_when_the_live_server_answered_for_the_last_speech() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("Hallo", 0.1, 0.4)]),
            answer(&[("Hallo", 0.1, 0.4)]),
        ]);
        let recording = Growing::stopping_at(&[SECOND], SECOND);

        let ended = live_server(&fake.url, &Log::default()).follow(&recording);

        assert_eq!(requests(&fake).len(), 1);
        assert_eq!(ended.live_text, live_text("", "Hallo"));
    }

    #[test]
    fn without_the_rest_of_the_recording_no_window_goes_out_after_stop() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("Hallo", 0.1, 0.4)]),
            answer(&[("Hallo", 0.1, 0.4), ("Welt.", 1.2, 1.6)]),
        ]);
        let recording = Growing::new(&[SECOND]);

        let ended = live_server(&fake.url, &Log::default()).follow(&recording);

        assert_eq!(requests(&fake).len(), 1);
        assert_eq!(ended.live_text, live_text("", "Hallo"));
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
                "copper-dictate: the live server failed, and its further failures while this \
                 dictation records are not logged: its answer has text but no word times"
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
    fn a_window_too_short_for_the_context_shortens_it_down_to_two_seconds_before_agreeing_on_words_as_they_stand()
     {
        let fake = FakeHttpServer::start(vec![
            answer(&[
                ("eins", 0.5, 1.0),
                ("zwei", 1.5, 2.0),
                ("drei", 3.5, 4.0),
                ("vier", 5.0, 5.5),
            ]),
            answer(&[
                ("zwei", 0.5, 1.0),
                ("frei", 2.5, 3.0),
                ("vier", 4.0, 4.5),
                ("fünf", 5.0, 5.5),
            ]),
        ]);
        let recording = Growing::new(&[8 * SECOND, 9 * SECOND]);

        following(
            with_lengths(&fake.url, Duration::from_secs(4), Duration::from_secs(6)),
            Box::new(FakeSpeechDetector),
            &Log::default(),
        )
        .follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(window).collect::<Vec<_>>(),
            [(2000, 7999), (3000, 8999)]
        );
        assert_eq!(
            recording.shown(),
            [
                live_text("", "eins zwei drei vier"),
                live_text("eins zwei", "frei vier fünf"),
            ],
            "only the words in the window's first two seconds are agreed on as they stand"
        );
    }

    #[test]
    fn the_first_answer_after_a_long_unanswered_stretch_shows_all_its_words() {
        let fake = FakeHttpServer::start(vec![
            (503, "loading".to_owned()),
            answer(&[("eins", 1.0, 1.5), ("zwei", 6.0, 6.5), ("drei", 12.0, 12.5)]),
        ]);
        let recording = Growing::new(&[SECOND, 20 * SECOND]);

        live_server(&fake.url, &Log::default()).follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(window).collect::<Vec<_>>(),
            [(0, 999), (5000, 19999)]
        );
        assert_eq!(recording.shown(), [live_text("", "eins zwei drei")]);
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
                "copper-dictate: the live server failed, and its further failures while this \
                 dictation records are not logged: it answered 503: loading"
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
    fn the_first_window_waits_for_speech_and_holds_it_after_the_silence_before_it() {
        let fake = FakeHttpServer::start(vec![answer(&[("Hallo", 0.2, 0.8)])]);
        let recording = Growing::new(&[SECOND, 2 * SECOND, 3 * SECOND]);

        hearing(
            live_server_config(&fake.url, None, INTERVAL),
            &[(2000, 3000)],
        )
        .follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(pieces).collect::<Vec<_>>(),
            [vec![(1800, 2999)]]
        );
    }

    #[test]
    fn no_window_goes_once_one_held_the_set_time_of_the_recording_after_the_last_speech() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("Hallo", 0.3, 0.9)]),
            answer(&[("Hallo", 0.3, 0.9)]),
            answer(&[("Hallo", 0.3, 0.9)]),
        ]);
        let recording = Growing::new(&[SECOND, 2 * SECOND, 3 * SECOND]);

        hearing(live_server_config(&fake.url, None, INTERVAL), &[(0, 1000)]).follow(&recording);

        assert_eq!(
            requests(&fake).len(),
            2,
            "the second window held exactly a second after the speech"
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

        let ended =
            hearing(live_server_config(&fake.url, None, INTERVAL), &[(0, 1000)]).follow(&recording);

        assert_eq!(requests(&fake).len(), 3);
        assert_eq!(
            ended.missed, None,
            "the window after the failure covers its speech"
        );
        assert_eq!(
            recording.shown(),
            [live_text("", "Hallo"), live_text("Hallo", "")]
        );
    }

    #[test]
    fn the_first_failure_is_handed_back_also_when_a_later_answer_covered_it() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("Hallo", 0.3, 0.9)]),
            (503, "loading".to_owned()),
            (500, "down".to_owned()),
            answer(&[("Hallo", 0.3, 0.9)]),
        ]);
        let recording = Growing::new(&[SECOND, 2 * SECOND, 3 * SECOND, 4 * SECOND, 5 * SECOND]);

        let ended =
            hearing(live_server_config(&fake.url, None, INTERVAL), &[(0, 1000)]).follow(&recording);

        assert_eq!(requests(&fake).len(), 4);
        assert_eq!(ended.missed, None, "the last answer covers the failures");
        assert_eq!(ended.failed, Some("it answered 503: loading".to_owned()));
    }

    #[test]
    fn a_failure_whose_speech_no_later_answer_covers_says_the_text_may_miss_words() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("eins", 0.2, 0.6)]),
            (503, "loading".to_owned()),
            answer(&[("zehn", 1.0, 1.5)]),
        ]);
        let recording = Growing::new(&[SECOND, 2 * SECOND, 20 * SECOND]);

        let ended = live_server(&fake.url, &Log::default()).follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(window).collect::<Vec<_>>(),
            [(0, 999), (0, 1999), (5000, 19999)],
            "the answered window holds the last fifteen seconds only"
        );
        assert_eq!(ended.missed, Some("it answered 503: loading".to_owned()));
    }

    #[test]
    fn an_answer_that_covers_only_a_later_failure_keeps_the_earlier_one() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("eins", 0.2, 0.6)]),
            (503, "loading".to_owned()),
            answer(&[("zwei", 1.0, 1.5)]),
            (500, "down".to_owned()),
            answer(&[("zwei", 0.0, 0.5)]),
        ]);
        let recording = Growing::new(&[SECOND, 2 * SECOND, 17 * SECOND, 18 * SECOND, 18 * SECOND]);

        let ended = live_server(&fake.url, &Log::default()).follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(window).collect::<Vec<_>>(),
            [
                (0, 999),
                (0, 1999),
                (2000, 16999),
                (3000, 17999),
                (3000, 17999)
            ]
        );
        assert_eq!(ended.missed, Some("it answered 500: down".to_owned()));
    }

    #[test]
    fn an_outage_the_next_answer_hears_all_of_says_nothing() {
        let fake = FakeHttpServer::start(vec![
            answer(&[("eins", 0.2, 0.6)]),
            (503, "loading".to_owned()),
            answer(&[("eins", 2.2, 2.6)]),
        ]);
        let recording = Growing::new(&[3 * SECOND, 4 * SECOND, 17 * SECOND]);

        let ended = live_server(&fake.url, &Log::default()).follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(window).collect::<Vec<_>>(),
            [(0, 2999), (0, 3999), (2000, 16999)],
            "the answered window starts after the failed one, but before the answered recording ended"
        );
        assert_eq!(ended.missed, None);
    }

    #[test]
    fn a_failed_first_window_whose_speech_the_next_answer_holds_says_nothing() {
        let fake = FakeHttpServer::start(vec![
            (503, "loading".to_owned()),
            answer(&[("Hallo", 0.2, 0.8)]),
        ]);
        let recording = Growing::new(&[3 * SECOND, 4 * SECOND]);

        let ended = hearing(
            live_server_config(&fake.url, None, INTERVAL),
            &[(2000, 4000)],
        )
        .follow(&recording);

        assert_eq!(
            requests(&fake).iter().map(pieces).collect::<Vec<_>>(),
            [vec![(1800, 2999)], vec![(1800, 3999)]]
        );
        assert_eq!(ended.missed, None);
    }
}
