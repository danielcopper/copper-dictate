use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use std::{fs, process};

use crate::audio;
use crate::config::{ApiKey, FinalServerConfig, LiveServerConfig, LiveServerKind};
use crate::dictation::SpeechDetector;

#[cfg(feature = "desktop")]
pub(crate) use desktop::*;

#[derive(Clone, Default)]
pub(crate) struct Log(Arc<Mutex<Vec<u8>>>);

impl Log {
    pub(crate) fn lines(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect()
    }
}

impl Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "cd-{}-{}",
            process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug)]
pub(crate) struct Request {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) headers: HashMap<String, String>,
    pub(crate) body: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Part {
    pub(crate) name: String,
    pub(crate) file_name: Option<String>,
    pub(crate) content_type: Option<String>,
    pub(crate) data: Vec<u8>,
}

impl Request {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    pub(crate) fn multipart(&self) -> Vec<Part> {
        let content_type = self.header("content-type").expect("a content type");
        let boundary = content_type
            .strip_prefix("multipart/form-data; boundary=")
            .expect("a multipart body");
        let delimiter = format!("--{boundary}");
        let body = &self.body;
        let mut parts = Vec::new();
        let mut rest = &body[..];
        assert!(
            rest.starts_with(delimiter.as_bytes()),
            "the body starts with the boundary"
        );
        rest = &rest[delimiter.len()..];
        while !rest.starts_with(b"--") {
            rest = rest
                .strip_prefix(b"\r\n")
                .expect("a line break after the boundary");
            let end =
                find(rest, format!("\r\n{delimiter}").as_bytes()).expect("a closing boundary");
            parts.push(parse_part(&rest[..end]));
            rest = &rest[end + 2 + delimiter.len()..];
        }
        assert_eq!(rest, b"--\r\n", "the body ends after the closing boundary");
        parts
    }
}

fn parse_part(part: &[u8]) -> Part {
    let head_end = find(part, b"\r\n\r\n").expect("part headers");
    let head = std::str::from_utf8(&part[..head_end]).unwrap();
    let mut name = None;
    let mut file_name = None;
    let mut content_type = None;
    for line in head.split("\r\n") {
        let (key, value) = line.split_once(": ").unwrap();
        match key.to_ascii_lowercase().as_str() {
            "content-disposition" => {
                for field in value.split("; ").skip(1) {
                    let (key, quoted) = field.split_once('=').unwrap();
                    let unquoted = quoted.trim_matches('"').to_owned();
                    match key {
                        "name" => name = Some(unquoted),
                        "filename" => file_name = Some(unquoted),
                        other => panic!("unexpected disposition field {other}"),
                    }
                }
            }
            "content-type" => content_type = Some(value.to_owned()),
            other => panic!("unexpected part header {other}"),
        }
    }
    Part {
        name: name.expect("a part name"),
        file_name,
        content_type,
        data: part[head_end + 4..].to_vec(),
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

pub(crate) struct FakeHttpServer {
    pub(crate) url: String,
    pub(crate) requests: Receiver<Request>,
}

#[derive(Default)]
pub(crate) struct HttpAnswer {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(&'static str, String)>,
    pub(crate) body: Vec<u8>,
    pub(crate) before_headers: Duration,
    pub(crate) before_body: Duration,
}

impl FakeHttpServer {
    pub(crate) fn start(responses: Vec<(u16, String)>) -> Self {
        Self::answering(
            responses
                .into_iter()
                .map(|(status, body)| HttpAnswer {
                    status,
                    body: body.into_bytes(),
                    ..HttpAnswer::default()
                })
                .collect(),
        )
    }

    pub(crate) fn answering(answers: Vec<HttpAnswer>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/v1/audio/transcriptions",
            listener.local_addr().unwrap()
        );
        let (sender, requests) = mpsc::channel();
        thread::spawn(move || {
            for reply in answers {
                let (stream, _) = listener.accept().unwrap();
                if answer(stream, &reply, &sender).is_err() {
                    return;
                }
            }
        });
        Self { url, requests }
    }
}

/// Hands the request on before it answers, so a test that has the answer finds the request.
fn answer(
    stream: TcpStream,
    reply: &HttpAnswer,
    requests: &Sender<Request>,
) -> Result<(), mpsc::SendError<Request>> {
    let mut reader = BufReader::new(stream);
    requests.send(read_request(&mut reader))?;
    let mut stream = reader.into_inner();
    thread::sleep(reply.before_headers);
    write!(
        stream,
        "HTTP/1.1 {} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        reply.status,
        reply.body.len()
    )
    .unwrap();
    for (name, value) in &reply.headers {
        write!(stream, "{name}: {value}\r\n").unwrap();
    }
    stream.write_all(b"\r\n").unwrap();
    thread::sleep(reply.before_body);
    stream.write_all(&reply.body).unwrap();
    stream.flush().unwrap();
    Ok(())
}

pub(crate) fn read_request(reader: &mut impl BufRead) -> Request {
    let mut request_line = String::new();
    reader.read_line(&mut request_line).unwrap();
    let mut words = request_line.split_whitespace();
    let method = words.next().unwrap().to_owned();
    let path = words.next().unwrap().to_owned();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    let length: usize = headers
        .get("content-length")
        .map_or(0, |length| length.parse().unwrap());
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    Request {
        method,
        path,
        headers,
        body,
    }
}

pub(crate) fn final_server_config(url: &str, api_key: Option<&str>) -> FinalServerConfig {
    FinalServerConfig {
        endpoint: url.parse().unwrap(),
        model: "whisper-large-v3".to_owned(),
        api_key: api_key.map(|key| ApiKey::parse(key.as_bytes()).unwrap()),
        answer_timeout: Duration::from_secs(30),
    }
}

pub(crate) fn live_server_config(
    url: &str,
    api_key: Option<&str>,
    interval: Duration,
) -> LiveServerConfig {
    LiveServerConfig {
        kind: LiveServerKind::Transcription,
        endpoint: url.parse().unwrap(),
        model: "parakeet-tdt-0.6b-v3.oss-align.q8_0".to_owned(),
        api_key: api_key.map(|key| ApiKey::parse(key.as_bytes()).unwrap()),
        interval,
        context: Duration::from_secs(10),
        longest_window: Duration::from_secs(15),
        settled_after: Duration::from_secs(1),
    }
}

/// Hears speech in every sample that is not zero.
pub(crate) struct FakeSpeechDetector;

impl SpeechDetector for FakeSpeechDetector {
    fn segments(&self, samples: &[i16]) -> Vec<Range<usize>> {
        runs(samples, |sample| sample != 0)
    }
}

pub(crate) fn runs(samples: &[i16], test: impl Fn(i16) -> bool) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
    for (index, &sample) in samples.iter().enumerate() {
        if !test(sample) {
            continue;
        }
        match runs.last_mut() {
            Some(run) if run.end == index => run.end += 1,
            _ => runs.push(index..index + 1),
        }
    }
    runs
}

/// A few seconds of a public-domain audiobook, 16 kHz mono, its speech reaching both ends.
pub(crate) fn speech_clip() -> Vec<i16> {
    decode(include_bytes!("../tests/data/librivox-the-raven.wav")).samples
}

/// The [`speech_clip`] divided down to the mean level of a quiet microphone, -41 dBFS.
pub(crate) fn quiet_speech_clip() -> Vec<i16> {
    let clip = speech_clip();
    (1..=i16::MAX)
        .map(|divisor| {
            clip.iter()
                .map(|sample| sample / divisor)
                .collect::<Vec<_>>()
        })
        .find(|quieter| audio::dbfs(quieter).unwrap() <= -41.0)
        .unwrap()
}

/// 150 ms, by which earshot's segment edges miss the speech: the preroll moves the start earlier, the
/// smoothing and the end delay move the end later.
pub(crate) const DETECTION_SLACK: usize = 2400;

/// Background noise of a quiet room, the same on every call.
pub(crate) fn quiet_noise(seconds: usize) -> Vec<i16> {
    let mut state: u32 = 1;
    (0..seconds * 16_000)
        .map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            i16::from(u8::try_from(state >> 24).unwrap()) - 128
        })
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Decoded {
    pub(crate) format: u16,
    pub(crate) channels: u16,
    pub(crate) sample_rate: u32,
    pub(crate) bits_per_sample: u16,
    pub(crate) samples: Vec<i16>,
}

pub(crate) fn decode(wav: &[u8]) -> Decoded {
    let u16_at = |at: usize| u16::from_le_bytes([wav[at], wav[at + 1]]);
    let u32_at = |at: usize| u32::from_le_bytes(wav[at..at + 4].try_into().unwrap());
    assert_eq!(&wav[0..4], b"RIFF");
    assert_eq!(u32_at(4) as usize, wav.len() - 8);
    assert_eq!(&wav[8..16], b"WAVEfmt ");
    assert_eq!(u32_at(16), 16);
    assert_eq!(&wav[36..40], b"data");
    assert_eq!(u32_at(40) as usize, wav.len() - 44);
    let channels = u16_at(22);
    let sample_rate = u32_at(24);
    let bits_per_sample = u16_at(34);
    assert_eq!(
        u32_at(28),
        sample_rate * u32::from(channels * bits_per_sample / 8)
    );
    assert_eq!(u16_at(32), channels * bits_per_sample / 8);
    Decoded {
        format: u16_at(20),
        channels,
        sample_rate,
        bits_per_sample,
        samples: wav[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| i16::from_le_bytes(pair))
            .collect(),
    }
}

/// Every `.rs` file under `src/`, by its path relative to `src/`, with its content.
pub(crate) fn source_files() -> BTreeMap<String, String> {
    fn collect(dir: &Path, src: &Path, files: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                collect(&path, src, files);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let name = path.strip_prefix(src).unwrap().display().to_string();
                files.insert(name, fs::read_to_string(&path).unwrap());
            }
        }
    }
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = BTreeMap::new();
    collect(&src, &src, &mut files);
    files
}

/// [`source_files`] without `test_support.rs`, and each without its `tests` module.
pub(crate) fn production_code() -> BTreeMap<String, String> {
    source_files()
        .into_iter()
        .filter(|(name, _)| name != "test_support.rs")
        .map(|(name, content)| {
            let production = content
                .split_once("#[cfg(test)]\nmod tests {")
                .map_or(content.as_str(), |(production, _)| production)
                .to_owned();
            (name, production)
        })
        .collect()
}

#[cfg(feature = "desktop")]
mod desktop {
    use std::fs;
    use std::path::Path;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::FakeSpeechDetector;
    use crate::audio::microphone;
    use crate::dictation::{BoxError, FinalServer, NotTranscribed, Recording, ServerFailure};
    use crate::session::{
        AudioSource, Capture, Copying, Failure, Insertion, KeptRecording, NotPasted, Notifier,
        Outcome, Overlay, OverlayEvent, Parts, Refusal, Session, Stopped, Unpasted,
    };
    use crate::text::Replacement;

    pub(crate) struct FakeMicrophone {
        stopped: Stopped,
        events: Sender<&'static str>,
    }

    impl FakeMicrophone {
        pub(crate) fn new(samples: Vec<i16>) -> (Self, Receiver<&'static str>) {
            Self::glitching(samples, 0)
        }

        pub(crate) fn glitching(
            samples: Vec<i16>,
            glitches: u32,
        ) -> (Self, Receiver<&'static str>) {
            let (events, received) = mpsc::channel();
            let stopped = Stopped {
                recording: Recording { samples },
                glitches,
            };
            (Self { stopped, events }, received)
        }
    }

    impl AudioSource for FakeMicrophone {
        fn start(&self) -> Result<Box<dyn Capture>, BoxError> {
            self.events.send("start")?;
            Ok(Box::new(FakeCapture {
                stopped: self.stopped.clone(),
                events: self.events.clone(),
            }))
        }
    }

    struct FakeCapture {
        stopped: Stopped,
        events: Sender<&'static str>,
    }

    impl Capture for FakeCapture {
        fn level(&self) -> Option<f64> {
            microphone::level(&self.stopped.recording.samples)
        }

        fn recorded(&self, from: usize) -> Vec<i16> {
            self.stopped
                .recording
                .samples
                .get(from..)
                .unwrap_or_default()
                .to_vec()
        }

        fn stop(self: Box<Self>) -> Result<Stopped, BoxError> {
            self.events.send("stop")?;
            Ok(self.stopped)
        }
    }

    pub(crate) struct MicrophoneThatStops;

    impl AudioSource for MicrophoneThatStops {
        fn start(&self) -> Result<Box<dyn Capture>, BoxError> {
            Ok(Box::new(MicrophoneThatStops))
        }
    }

    impl Capture for MicrophoneThatStops {
        fn level(&self) -> Option<f64> {
            None
        }

        fn recorded(&self, _: usize) -> Vec<i16> {
            Vec::new()
        }

        fn stop(self: Box<Self>) -> Result<Stopped, BoxError> {
            Err("the device is gone".into())
        }
    }

    pub(crate) struct BrokenMicrophone;

    impl AudioSource for BrokenMicrophone {
        fn start(&self) -> Result<Box<dyn Capture>, BoxError> {
            Err("no input device".into())
        }
    }

    pub(crate) struct FakeFinalServer {
        answers: Mutex<Vec<Result<String, String>>>,
        pub(crate) received: Arc<Mutex<Vec<Recording>>>,
        release: Option<Mutex<Receiver<()>>>,
    }

    impl FakeFinalServer {
        pub(crate) fn answering(answers: &[Result<&str, &str>]) -> Self {
            Self {
                answers: Mutex::new(
                    answers
                        .iter()
                        .rev()
                        .map(|answer| answer.map(str::to_owned).map_err(str::to_owned))
                        .collect(),
                ),
                received: Arc::default(),
                release: None,
            }
        }

        pub(crate) fn held(mut self) -> (Self, Sender<()>) {
            let (release, wait) = mpsc::channel();
            self.release = Some(Mutex::new(wait));
            (self, release)
        }
    }

    impl FinalServer for FakeFinalServer {
        fn transcribe(
            &self,
            recording: &Recording,
            _language: Option<&str>,
        ) -> Result<String, NotTranscribed> {
            self.received.lock().unwrap().push(recording.clone());
            if let Some(release) = &self.release {
                release
                    .lock()
                    .unwrap()
                    .recv()
                    .map_err(|error| ServerFailure::Unreachable(error.to_string()))?;
            }
            let answer = self.answers.lock().unwrap().pop().expect("an answer left");
            Ok(answer.map_err(ServerFailure::Unreachable)?)
        }
    }

    /// Takes every final text it inserts or copies; copies each unless made with
    /// [`FakeInsertion::not_copying`], and says each inserted one is on the clipboard instead when
    /// made with [`FakeInsertion::not_pasting`].
    #[derive(Clone, Default)]
    pub(crate) struct FakeInsertion {
        pub(crate) prepared: Arc<Mutex<usize>>,
        pub(crate) inserted: Arc<Mutex<Vec<String>>>,
        copied: Arc<Mutex<Vec<String>>>,
        not_copying: bool,
        not_pasting: Option<NotPasted>,
    }

    impl FakeInsertion {
        pub(crate) const NOT_COPIED: &str = "the clipboard is gone";

        pub(crate) fn not_copying() -> Self {
            Self {
                not_copying: true,
                ..Self::default()
            }
        }

        pub(crate) fn not_pasting(what: NotPasted) -> Self {
            Self {
                not_pasting: Some(what),
                ..Self::default()
            }
        }
    }

    impl Insertion for FakeInsertion {
        fn prepare(&self) {
            *self.prepared.lock().unwrap() += 1;
        }

        fn insert(&self, text: String, unpasted: Unpasted) {
            self.inserted.lock().unwrap().push(text);
            if let Some(what) = self.not_pasting {
                unpasted(what, Ok(()));
            }
        }
    }

    impl Copying for FakeInsertion {
        fn copy(&self, text: String) -> Result<(), String> {
            if self.not_copying {
                return Err(Self::NOT_COPIED.to_owned());
            }
            self.copied.lock().unwrap().push(text);
            Ok(())
        }
    }

    #[derive(Clone, Default)]
    pub(crate) struct FakeKeptRecording {
        kept: Arc<Mutex<Option<Recording>>>,
    }

    impl FakeKeptRecording {
        pub(crate) fn holding(recording: Recording) -> Self {
            Self {
                kept: Arc::new(Mutex::new(Some(recording))),
            }
        }

        pub(crate) fn current(&self) -> Option<Recording> {
            self.kept.lock().unwrap().clone()
        }
    }

    impl KeptRecording for FakeKeptRecording {
        fn keep(&self, recording: &Recording) -> Result<(), String> {
            *self.kept.lock().unwrap() = Some(recording.clone());
            Ok(())
        }

        fn recording(&self) -> Result<Option<Recording>, String> {
            Ok(self.kept.lock().unwrap().clone())
        }

        fn discard(&self) {
            *self.kept.lock().unwrap() = None;
        }

        fn place(&self) -> String {
            "the fake's place".to_owned()
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) enum Notice {
        Refused(Refusal),
        Failed(Failure),
        Retrying,
        Unreadable(String),
        Copied,
        NotCopied {
            reason: String,
            kept: bool,
        },
        Blank,
        Kept,
        Uncorrected(String),
        Incomplete(String),
        NotPasted {
            what: NotPasted,
            copied: Result<(), String>,
        },
    }

    #[derive(Clone, Default)]
    pub(crate) struct FakeNotifier {
        pub(crate) notices: Arc<Mutex<Vec<Notice>>>,
    }

    impl Notifier for FakeNotifier {
        fn refused(&self, refusal: &Refusal) {
            self.notices
                .lock()
                .unwrap()
                .push(Notice::Refused(refusal.clone()));
        }

        fn failed(&self, failure: &Failure) {
            self.notices
                .lock()
                .unwrap()
                .push(Notice::Failed(failure.clone()));
        }

        fn retrying(&self) {
            self.notices.lock().unwrap().push(Notice::Retrying);
        }

        fn unreadable(&self, reason: &str) {
            self.notices
                .lock()
                .unwrap()
                .push(Notice::Unreadable(reason.to_owned()));
        }

        fn copied(&self) {
            self.notices.lock().unwrap().push(Notice::Copied);
        }

        fn not_copied(&self, reason: &str, kept: bool) {
            self.notices.lock().unwrap().push(Notice::NotCopied {
                reason: reason.to_owned(),
                kept,
            });
        }

        fn blank(&self) {
            self.notices.lock().unwrap().push(Notice::Blank);
        }

        fn kept(&self) {
            self.notices.lock().unwrap().push(Notice::Kept);
        }

        fn uncorrected(&self, reason: &str) {
            self.notices
                .lock()
                .unwrap()
                .push(Notice::Uncorrected(reason.to_owned()));
        }

        fn incomplete(&self, reason: &str) {
            self.notices
                .lock()
                .unwrap()
                .push(Notice::Incomplete(reason.to_owned()));
        }

        fn not_pasted(&self, what: NotPasted, copied: Result<(), &str>) {
            self.notices.lock().unwrap().push(Notice::NotPasted {
                what,
                copied: copied.map_err(str::to_owned),
            });
        }
    }

    /// Takes every event the overlay gets, with the time it came.
    #[derive(Clone, Default)]
    pub(crate) struct FakeOverlay {
        pub(crate) shown: Arc<Mutex<Vec<(Instant, OverlayEvent)>>>,
    }

    impl FakeOverlay {
        pub(crate) fn events(&self) -> Vec<OverlayEvent> {
            self.shown
                .lock()
                .unwrap()
                .iter()
                .map(|(_, event)| event.clone())
                .collect()
        }
    }

    impl Overlay for FakeOverlay {
        fn show(&self, event: OverlayEvent) {
            self.shown.lock().unwrap().push((Instant::now(), event));
        }
    }

    pub(crate) fn every_overlay_event() -> [OverlayEvent; 9] {
        [
            OverlayEvent::Recording,
            OverlayEvent::Level { dbfs: -23.5 },
            OverlayEvent::LiveText {
                agreed: "Please look at the rebase onto main and".to_owned(),
                tentative: "check whether".to_owned(),
            },
            OverlayEvent::LimitNear { seconds: 60 },
            OverlayEvent::AtLimit,
            OverlayEvent::Transcribing,
            OverlayEvent::Done,
            OverlayEvent::Cancelled,
            OverlayEvent::Failed,
        ]
    }

    pub(crate) fn documented_overlay_lines() -> Vec<String> {
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/overlay-protocol.md"))
            .unwrap()
            .lines()
            .map(str::trim)
            .filter(|line| line.starts_with("{\"event\""))
            .map(str::to_owned)
            .collect()
    }

    /// A session with a [`FakeSpeechDetector`] whose final texts go to a [`FakeInsertion`] nobody looks
    /// at.
    pub(crate) fn test_session(
        audio: Box<dyn AudioSource>,
        final_server: Box<dyn FinalServer>,
        max_recording: Duration,
    ) -> Arc<Session> {
        test_session_inserting(audio, final_server, FakeInsertion::default(), max_recording)
    }

    /// A [`test_session`] whose final texts go to `insertion`.
    pub(crate) fn test_session_inserting(
        audio: Box<dyn AudioSource>,
        final_server: Box<dyn FinalServer>,
        insertion: FakeInsertion,
        max_recording: Duration,
    ) -> Arc<Session> {
        Session::new(
            Parts {
                insertion: Box::new(insertion),
                ..parts(audio, final_server)
            },
            Vec::new(),
            max_recording,
        )
    }

    pub(crate) struct Watched {
        pub(crate) session: Arc<Session>,
        insertion: FakeInsertion,
        notifier: FakeNotifier,
    }

    impl Watched {
        pub(crate) fn build(
            build: impl FnOnce(Box<dyn Insertion>, Box<dyn Copying>, Box<dyn Notifier>) -> Arc<Session>,
        ) -> Self {
            Self::inserting_with(FakeInsertion::default(), build)
        }

        fn inserting_with(
            insertion: FakeInsertion,
            build: impl FnOnce(Box<dyn Insertion>, Box<dyn Copying>, Box<dyn Notifier>) -> Arc<Session>,
        ) -> Self {
            let notifier = FakeNotifier::default();
            let session = build(
                Box::new(insertion.clone()),
                Box::new(insertion.clone()),
                Box::new(notifier.clone()),
            );
            Self {
                session,
                insertion,
                notifier,
            }
        }

        pub(crate) fn of(
            parts: Parts,
            replacements: Vec<Replacement>,
            max_recording: Duration,
        ) -> Self {
            Self::of_inserting(FakeInsertion::default(), parts, replacements, max_recording)
        }

        pub(crate) fn of_inserting(
            insertion: FakeInsertion,
            parts: Parts,
            replacements: Vec<Replacement>,
            max_recording: Duration,
        ) -> Self {
            Self::inserting_with(insertion, |insertion, copying, notifier| {
                Session::new(
                    Parts {
                        insertion,
                        copying,
                        notifier,
                        ..parts
                    },
                    replacements,
                    max_recording,
                )
            })
        }

        pub(crate) fn keeping(
            audio: Box<dyn AudioSource>,
            final_server: Box<dyn FinalServer>,
            kept: &FakeKeptRecording,
        ) -> Self {
            Self::keeping_inserting(FakeInsertion::default(), audio, final_server, kept)
        }

        pub(crate) fn keeping_inserting(
            insertion: FakeInsertion,
            audio: Box<dyn AudioSource>,
            final_server: Box<dyn FinalServer>,
            kept: &FakeKeptRecording,
        ) -> Self {
            Self::of_inserting(
                insertion,
                Parts {
                    kept: Box::new(kept.clone()),
                    ..parts(audio, final_server)
                },
                Vec::new(),
                Duration::from_secs(3600),
            )
        }

        pub(crate) fn dictate(&self) -> Outcome {
            self.session.toggle();
            self.session.toggle()
        }

        pub(crate) fn inserted(&self) -> Vec<String> {
            self.insertion.inserted.lock().unwrap().clone()
        }

        pub(crate) fn copied(&self) -> Vec<String> {
            self.insertion.copied.lock().unwrap().clone()
        }

        pub(crate) fn notices(&self) -> Vec<Notice> {
            self.notifier.notices.lock().unwrap().clone()
        }
    }

    /// The parts of a [`test_session`], each a fake nobody looks at.
    pub(crate) fn parts(audio: Box<dyn AudioSource>, final_server: Box<dyn FinalServer>) -> Parts {
        Parts {
            audio,
            speech_detector: Box::new(FakeSpeechDetector),
            final_server: Some(final_server),
            live_server: None,
            correction: None,
            insertion: Box::new(FakeInsertion::default()),
            copying: Box::new(FakeInsertion::default()),
            kept: Box::new(FakeKeptRecording::default()),
            notifier: Box::new(FakeNotifier::default()),
            overlay: Box::new(FakeOverlay::default()),
        }
    }

    pub(crate) fn wait_until(condition: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !condition() {
            assert!(Instant::now() < deadline, "timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }
}
