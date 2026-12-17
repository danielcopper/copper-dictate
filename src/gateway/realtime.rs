use std::time::Duration;

use dasp_sample::Sample;
use data_encoding::BASE64;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::audio::resample::Resampler;
use crate::dictation::Recording;

use super::{ErrorBody, ErrorType, first_language};

/// The one audio format OpenAI's realtime API takes as PCM: 16-bit little-endian mono at 24 kHz.
const PCM_RATE: u32 = 24_000;

#[derive(Deserialize)]
#[serde(tag = "type")]
enum ClientEvent {
    #[serde(rename = "session.update")]
    SessionUpdate { session: SessionSettings },
    #[serde(rename = "input_audio_buffer.append")]
    Append { audio: String },
    #[serde(rename = "input_audio_buffer.commit")]
    Commit,
}

#[derive(Deserialize)]
struct SessionSettings {
    audio: Option<AudioSettings>,
    /// Where OpenAI's beta realtime API took it; `null` reads as `None`.
    turn_detection: Option<Value>,
}

#[derive(Deserialize)]
struct AudioSettings {
    input: Option<InputSettings>,
}

#[derive(Deserialize)]
struct InputSettings {
    format: Option<Format>,
    transcription: Option<TranscriptionSettings>,
    turn_detection: Option<Value>,
}

#[derive(Deserialize)]
struct TranscriptionSettings {
    language: Option<String>,
    /// Where OpenAI's gpt-transcribe models take it, as a list.
    languages: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Format {
    #[serde(rename = "type")]
    kind: String,
    rate: Option<u32>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "type")]
pub(crate) enum ServerEvent {
    #[serde(rename = "conversation.item.input_audio_transcription.delta")]
    Delta {
        event_id: String,
        item_id: String,
        content_index: u32,
        delta: String,
    },
    #[serde(rename = "conversation.item.input_audio_transcription.completed")]
    Completed {
        event_id: String,
        item_id: String,
        content_index: u32,
        transcript: String,
    },
    #[serde(rename = "error")]
    Error { event_id: String, error: ErrorBody },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Answer(ServerEvent),
    /// An answer the gateway's log also notes.
    Refuse {
        event: ServerEvent,
        reason: String,
    },
    Transcribe {
        item_id: String,
        recording: Recording,
        /// The code of the language the session names, if any.
        language: Option<String>,
    },
    None,
}

/// One client's conversation: the audio it appended since its last commit, at
/// [`Recording::SAMPLE_RATE`].
pub(crate) struct Realtime {
    resampler: Resampler,
    samples: Vec<i16>,
    odd_byte: Option<u8>,
    /// The samples at [`PCM_RATE`] appended since the last commit.
    received: usize,
    /// How many of `samples` [`Realtime::heard`] handed out.
    heard: usize,
    max_recording: Duration,
    /// Whether the audio since the last commit ran past `max_recording` and was dropped.
    discarded: bool,
    /// The items committed or discarded.
    items: u64,
    events: u64,
    language: Option<String>,
}

impl Realtime {
    pub(crate) fn new(max_recording: Duration) -> Self {
        Self {
            resampler: Resampler::new(PCM_RATE, 1),
            samples: Vec::new(),
            odd_byte: None,
            received: 0,
            heard: 0,
            max_recording,
            discarded: false,
            items: 0,
            events: 0,
            language: None,
        }
    }

    pub(crate) fn receive(&mut self, text: &str) -> Action {
        match serde_json::from_str(text) {
            Ok(ClientEvent::SessionUpdate { session }) => self.update(&session),
            Ok(ClientEvent::Append { audio }) => self.append(&audio),
            Ok(ClientEvent::Commit) => self.commit(),
            Err(error) => Action::Answer(self.error(
                ErrorType::InvalidRequest,
                "invalid_event",
                format!("the gateway cannot read this event: {error}"),
            )),
        }
    }

    /// The item audio comes in for and its samples since the last call; `None` while no audio came
    /// since the last commit or the item's audio was discarded.
    pub(crate) fn heard(&mut self) -> Option<(String, &[i16])> {
        if self.received == 0 {
            return None;
        }
        let from = std::mem::replace(&mut self.heard, self.samples.len());
        Some((
            item_id(self.items + 1),
            self.samples.get(from..).unwrap_or_default(),
        ))
    }

    pub(crate) fn delta(&mut self, item_id: String, delta: String) -> ServerEvent {
        ServerEvent::Delta {
            event_id: self.event_id(),
            item_id,
            content_index: 0,
            delta,
        }
    }

    pub(crate) fn completed(&mut self, item_id: String, transcript: String) -> ServerEvent {
        ServerEvent::Completed {
            event_id: self.event_id(),
            item_id,
            content_index: 0,
            transcript,
        }
    }

    pub(crate) fn error(
        &mut self,
        kind: ErrorType,
        code: &'static str,
        message: String,
    ) -> ServerEvent {
        self.failed(ErrorBody {
            kind,
            code,
            message,
        })
    }

    pub(crate) fn failed(&mut self, error: ErrorBody) -> ServerEvent {
        ServerEvent::Error {
            event_id: self.event_id(),
            error,
        }
    }

    fn update(&mut self, session: &SessionSettings) -> Action {
        let input = session
            .audio
            .as_ref()
            .and_then(|audio| audio.input.as_ref());
        if session.turn_detection.is_some()
            || input.is_some_and(|input| input.turn_detection.is_some())
        {
            return Action::Answer(
                self.error(
                    ErrorType::InvalidRequest,
                    "unsupported_turn_detection",
                    "the gateway does no server-side turn detection: turn_detection must be null"
                        .to_owned(),
                ),
            );
        }
        match input.and_then(|input| input.format.as_ref()) {
            Some(format)
                if format.kind != "audio/pcm"
                    || format.rate.is_some_and(|rate| rate != PCM_RATE) =>
            {
                Action::Answer(self.error(
                    ErrorType::InvalidRequest,
                    "unsupported_audio_format",
                    format!(
                            "the gateway takes audio/pcm at {PCM_RATE} Hz only, not {} at {}",
                            format.kind,
                            format
                                .rate
                                .map_or_else(|| "no rate".to_owned(), |rate| format!("{rate} Hz"))
                        ),
                ))
            }
            _ => {
                if let Some(transcription) = input.and_then(|input| input.transcription.as_ref()) {
                    self.language = first_language(
                        transcription
                            .language
                            .iter()
                            .chain(transcription.languages.iter().flatten())
                            .map(String::as_str),
                    );
                }
                Action::None
            }
        }
    }

    fn append(&mut self, audio: &str) -> Action {
        if self.discarded {
            return Action::None;
        }
        let bytes = match BASE64.decode(audio.as_bytes()) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Action::Answer(self.error(
                    ErrorType::InvalidRequest,
                    "invalid_audio",
                    format!("the audio is not base64: {error}"),
                ));
            }
        };
        let mut bytes = self.odd_byte.take().into_iter().chain(bytes).peekable();
        let mut pcm = Vec::new();
        while let Some(low) = bytes.next() {
            match bytes.next() {
                Some(high) => pcm.push(i16::from_le_bytes([low, high]).to_sample::<f32>()),
                None => self.odd_byte = Some(low),
            }
        }
        self.received += pcm.len();
        if self.received > self.max_samples() {
            self.discarded = true;
            self.items += 1;
            self.samples = Vec::new();
            self.reset_audio();
            let seconds = self.max_recording.as_secs();
            return Action::Refuse {
                event: self.error(
                    ErrorType::InvalidRequest,
                    "recording_too_long",
                    format!(
                        "the audio since the last commit is longer than the gateway's limit of {seconds} seconds; it is discarded, and so is the audio before the next commit"
                    ),
                ),
                reason: format!("audio since the last commit past max_seconds = {seconds}"),
            };
        }
        self.resampler.push(pcm, &mut self.samples);
        Action::None
    }

    fn commit(&mut self) -> Action {
        let received = self.received;
        self.reset_audio();
        if std::mem::take(&mut self.discarded) {
            return Action::None;
        }
        if received == 0 {
            return Action::Refuse {
                event: self.error(
                    ErrorType::InvalidRequest,
                    "input_audio_buffer_commit_empty",
                    "the commit holds no audio: none came since the last commit".to_owned(),
                ),
                reason: "a commit without audio since the last one".to_owned(),
            };
        }
        self.items += 1;
        Action::Transcribe {
            item_id: item_id(self.items),
            recording: Recording {
                samples: std::mem::take(&mut self.samples),
            },
            language: self.language.clone(),
        }
    }

    fn max_samples(&self) -> usize {
        let samples = self
            .max_recording
            .as_secs()
            .saturating_mul(u64::from(PCM_RATE));
        usize::try_from(samples).unwrap_or(usize::MAX)
    }

    fn reset_audio(&mut self) {
        self.received = 0;
        self.heard = 0;
        self.odd_byte = None;
        self.resampler = Resampler::new(PCM_RATE, 1);
    }

    fn event_id(&mut self) -> String {
        self.events += 1;
        format!("event_{}", self.events)
    }
}

fn item_id(item: u64) -> String {
    format!("item_{item}")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use data_encoding::BASE64;
    use serde_json::json;

    use super::{Action, ErrorBody, ErrorType, Realtime, ServerEvent};
    use crate::dictation::Recording;

    fn realtime() -> Realtime {
        Realtime::new(Duration::from_mins(15))
    }

    fn pcm(samples: usize) -> Vec<u8> {
        vec![8192i16; samples]
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect()
    }

    fn commit(realtime: &mut Realtime) -> Action {
        realtime.receive(r#"{"type":"input_audio_buffer.commit"}"#)
    }

    fn append(bytes: &[u8]) -> String {
        json!({"type": "input_audio_buffer.append", "audio": BASE64.encode(bytes)}).to_string()
    }

    fn session_update(format: &serde_json::Value) -> String {
        json!({
            "type": "session.update",
            "session": {"type": "transcription", "audio": {"input": {"format": format}}}
        })
        .to_string()
    }

    fn committed(realtime: &mut Realtime) -> (String, Vec<i16>) {
        match realtime.receive(r#"{"type":"input_audio_buffer.commit"}"#) {
            Action::Transcribe {
                item_id,
                recording: Recording { samples },
                ..
            } => (item_id, samples),
            other => panic!("{other:?}"),
        }
    }

    fn committed_language(realtime: &mut Realtime) -> Option<String> {
        realtime.receive(&append(&pcm(2400)));
        match commit(realtime) {
            Action::Transcribe { language, .. } => language,
            other => panic!("{other:?}"),
        }
    }

    fn transcription_update(transcription: &serde_json::Value) -> String {
        json!({
            "type": "session.update",
            "session": {
                "type": "transcription",
                "audio": {"input": {"transcription": transcription, "turn_detection": null}}
            }
        })
        .to_string()
    }

    fn error_code(action: Action) -> &'static str {
        match action {
            Action::Answer(ServerEvent::Error {
                error: ErrorBody { code, .. },
                ..
            }) => code,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn pcm_at_24_khz_and_a_session_without_a_format_are_taken() {
        let mut realtime = realtime();

        for update in [
            session_update(&json!({"type": "audio/pcm", "rate": 24_000})),
            session_update(&json!({"type": "audio/pcm"})),
            json!({"type": "session.update", "session": {"type": "transcription"}}).to_string(),
        ] {
            assert_eq!(realtime.receive(&update), Action::None, "{update}");
        }
    }

    #[test]
    fn a_commit_carries_the_language_or_the_first_of_the_languages_the_session_names() {
        let mut realtime = realtime();
        assert_eq!(committed_language(&mut realtime), None, "before any update");

        for (transcription, wanted) in [
            (
                json!({"model": "gpt-realtime-whisper", "language": "de"}),
                Some("de"),
            ),
            (
                json!({"model": "gpt-transcribe", "languages": ["en", "de"]}),
                Some("en"),
            ),
            (
                json!({"language": " ", "languages": ["", "fr"]}),
                Some("fr"),
            ),
            (json!({"model": "gpt-realtime-whisper"}), None),
        ] {
            let update = transcription_update(&transcription);
            assert_eq!(realtime.receive(&update), Action::None, "{update}");

            assert_eq!(
                committed_language(&mut realtime).as_deref(),
                wanted,
                "{transcription}"
            );
        }
    }

    #[test]
    fn an_update_without_a_transcription_keeps_the_sessions_language() {
        let mut realtime = realtime();
        realtime.receive(&transcription_update(&json!({"language": "de"})));

        realtime.receive(&session_update(
            &json!({"type": "audio/pcm", "rate": 24_000}),
        ));

        assert_eq!(committed_language(&mut realtime).as_deref(), Some("de"));
    }

    #[test]
    fn another_audio_format_answers_an_error() {
        let mut realtime = realtime();

        for format in [
            json!({"type": "audio/pcmu"}),
            json!({"type": "audio/pcm", "rate": 16_000}),
        ] {
            assert_eq!(
                error_code(realtime.receive(&session_update(&format))),
                "unsupported_audio_format",
                "{format}"
            );
        }
    }

    #[test]
    fn a_commit_hands_over_the_audio_at_16_khz_and_the_next_commit_starts_a_new_item() {
        let mut realtime = realtime();

        assert_eq!(realtime.receive(&append(&pcm(24_000))), Action::None);
        let (first_item, samples) = committed(&mut realtime);
        realtime.receive(&append(&pcm(2400)));
        let (second_item, second) = committed(&mut realtime);

        assert_eq!(samples.len(), 16_000);
        assert_eq!(second.len(), 1600);
        assert!(samples.iter().all(|&sample| sample == 8192), "{samples:?}");
        assert_eq!(first_item, "item_1");
        assert_eq!(second_item, "item_2");
    }

    #[test]
    fn a_commit_without_audio_since_the_last_one_is_refused() {
        let mut realtime = realtime();
        let refused = |action: Action| match action {
            Action::Refuse {
                event:
                    ServerEvent::Error {
                        error: ErrorBody { kind, code, .. },
                        ..
                    },
                ..
            } => (kind, code),
            other => panic!("{other:?}"),
        };
        let empty = (ErrorType::InvalidRequest, "input_audio_buffer_commit_empty");

        assert_eq!(refused(commit(&mut realtime)), empty, "the first commit");
        realtime.receive(&append(&pcm(2400)));
        committed(&mut realtime);
        assert_eq!(refused(commit(&mut realtime)), empty, "a second commit");
        realtime.receive(&append(&[1]));
        realtime.receive(&append(&[]));
        assert_eq!(refused(commit(&mut realtime)), empty, "half a sample");
    }

    #[test]
    fn audio_past_the_limit_answers_one_error_and_its_item_is_discarded_until_the_commit() {
        let mut realtime = Realtime::new(Duration::from_secs(1));

        assert_eq!(realtime.receive(&append(&pcm(14_400))), Action::None);
        match realtime.receive(&append(&pcm(14_400))) {
            Action::Refuse {
                event:
                    ServerEvent::Error {
                        error: ErrorBody { code, .. },
                        ..
                    },
                reason,
            } => {
                assert_eq!(code, "recording_too_long");
                assert_eq!(reason, "audio since the last commit past max_seconds = 1");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(realtime.receive(&append(&pcm(2400))), Action::None);
        let not_base64 = json!({"type": "input_audio_buffer.append", "audio": "not base64!"});
        assert_eq!(realtime.receive(&not_base64.to_string()), Action::None);
        assert_eq!(commit(&mut realtime), Action::None);

        realtime.receive(&append(&pcm(24_000)));
        let (item, samples) = committed(&mut realtime);
        assert_eq!(item, "item_2", "the discarded item counts");
        assert_eq!(samples.len(), 16_000);
    }

    #[test]
    fn a_turn_detection_that_is_not_null_answers_an_error_that_names_it() {
        let mut realtime = realtime();
        let input = |turn_detection: serde_json::Value| {
            json!({
                "type": "session.update",
                "session": {"type": "transcription", "audio": {"input": {"turn_detection": turn_detection}}}
            })
            .to_string()
        };
        let top_level = |turn_detection: serde_json::Value| {
            json!({
                "type": "session.update",
                "session": {"type": "transcription", "turn_detection": turn_detection}
            })
            .to_string()
        };

        for update in [input(json!(null)), top_level(json!(null))] {
            assert_eq!(realtime.receive(&update), Action::None, "{update}");
        }
        for update in [
            input(json!({"type": "server_vad"})),
            top_level(json!({"type": "semantic_vad"})),
        ] {
            match realtime.receive(&update) {
                Action::Answer(ServerEvent::Error {
                    error:
                        ErrorBody {
                            kind,
                            code,
                            message,
                        },
                    ..
                }) => {
                    assert_eq!(kind, ErrorType::InvalidRequest, "{update}");
                    assert_eq!(code, "unsupported_turn_detection", "{update}");
                    assert!(message.contains("turn_detection"), "{message}");
                }
                other => panic!("{update}: {other:?}"),
            }
        }
    }

    #[test]
    fn a_sample_split_between_two_appends_is_put_back_together() {
        let bytes: Vec<u8> = [1000i16, -2000, 3000]
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let mut whole = realtime();
        let mut split = realtime();

        whole.receive(&append(&bytes));
        split.receive(&append(&bytes[..3]));
        split.receive(&append(&bytes[3..]));

        assert_eq!(committed(&mut split), committed(&mut whole));
    }

    #[test]
    fn a_commit_drops_a_stray_byte_held_from_the_last_append() {
        let audio: Vec<u8> = [1000i16; 2400]
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let mut fresh = realtime();
        let mut after_stray = realtime();

        fresh.receive(&append(&audio));
        after_stray.receive(&append(&[1, 2, 3]));
        committed(&mut after_stray);
        after_stray.receive(&append(&audio));
        let (_, samples) = committed(&mut fresh);

        assert_ne!(samples, Vec::<i16>::new());
        assert_eq!(committed(&mut after_stray).1, samples);
    }

    #[test]
    fn an_event_it_cannot_read_answers_an_error() {
        let mut realtime = realtime();

        for event in [
            "not json",
            r#"{"type":"input_audio_buffer.clear"}"#,
            r#"{"type":"input_audio_buffer.append"}"#,
        ] {
            assert_eq!(
                error_code(realtime.receive(event)),
                "invalid_event",
                "{event}"
            );
        }
        assert_eq!(
            error_code(realtime.receive(
                &json!({"type": "input_audio_buffer.append", "audio": "not base64!"}).to_string()
            )),
            "invalid_audio"
        );
    }

    #[test]
    fn heard_gives_an_items_new_audio_until_its_commit_and_then_the_next_items() {
        let mut realtime = realtime();
        assert_eq!(realtime.heard(), None, "before any audio");

        realtime.receive(&append(&pcm(2400)));
        let (item, first) = realtime
            .heard()
            .map(|(item, samples)| (item, samples.len()))
            .unwrap();
        realtime.receive(&append(&pcm(2400)));
        let second = realtime.heard().map(|(_, samples)| samples.len());
        let unchanged = realtime.heard().map(|(_, samples)| samples.len());
        let (committed_item, samples) = committed(&mut realtime);
        let after_commit = realtime.heard().is_none();
        realtime.receive(&append(&pcm(2400)));
        let next = realtime.heard().map(|(item, _)| item);

        assert_eq!(item, "item_1");
        assert_eq!(first + second.unwrap(), samples.len());
        assert_eq!(unchanged, Some(0));
        assert_eq!(committed_item, item);
        assert!(after_commit, "after the commit");
        assert_eq!(next.as_deref(), Some("item_2"));
    }

    #[test]
    fn audio_past_the_limit_is_not_heard() {
        let mut realtime = Realtime::new(Duration::from_secs(1));
        realtime.receive(&append(&pcm(14_400)));
        realtime.heard();

        realtime.receive(&append(&pcm(14_400)));

        assert_eq!(realtime.heard(), None);
    }

    #[test]
    fn a_delta_has_openais_shape() {
        let mut realtime = realtime();

        let delta = realtime.delta("item_1".to_owned(), " Welt".to_owned());

        assert_eq!(
            serde_json::to_value(&delta).unwrap(),
            json!({
                "type": "conversation.item.input_audio_transcription.delta",
                "event_id": "event_1",
                "item_id": "item_1",
                "content_index": 0,
                "delta": " Welt"
            })
        );
    }

    #[test]
    fn the_events_it_sends_have_openais_shape() {
        let mut realtime = realtime();

        let completed = realtime.completed("item_1".to_owned(), "Hallo".to_owned());
        let error = realtime.error(ErrorType::Server, "final_text_failed", "failed".to_owned());

        assert_eq!(
            serde_json::to_value(&completed).unwrap(),
            json!({
                "type": "conversation.item.input_audio_transcription.completed",
                "event_id": "event_1",
                "item_id": "item_1",
                "content_index": 0,
                "transcript": "Hallo"
            })
        );
        assert_eq!(
            serde_json::to_value(&error).unwrap(),
            json!({
                "type": "error",
                "event_id": "event_2",
                "error": {"type": "server_error", "code": "final_text_failed", "message": "failed"}
            })
        );
    }
}
