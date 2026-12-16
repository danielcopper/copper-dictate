use cpal::Sample;
use data_encoding::BASE64;
use serde::{Deserialize, Serialize};

use crate::audio::resample::Resampler;
use crate::session::Recording;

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
}

#[derive(Deserialize)]
struct AudioSettings {
    input: Option<InputSettings>,
}

#[derive(Deserialize)]
struct InputSettings {
    format: Option<Format>,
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

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ErrorBody {
    #[serde(rename = "type")]
    kind: &'static str,
    code: &'static str,
    message: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Answer(ServerEvent),
    Transcribe {
        item_id: String,
        recording: Recording,
    },
    None,
}

/// One client's conversation: the audio it appended since its last commit, at
/// [`Recording::SAMPLE_RATE`].
pub(crate) struct Realtime {
    resampler: Resampler,
    samples: Vec<i16>,
    odd_byte: Option<u8>,
    items: u64,
    events: u64,
}

impl Realtime {
    pub(crate) fn new() -> Self {
        Self {
            resampler: Resampler::new(PCM_RATE, 1),
            samples: Vec::new(),
            odd_byte: None,
            items: 0,
            events: 0,
        }
    }

    pub(crate) fn receive(&mut self, text: &str) -> Action {
        match serde_json::from_str(text) {
            Ok(ClientEvent::SessionUpdate { session }) => self.update(&session),
            Ok(ClientEvent::Append { audio }) => self.append(&audio),
            Ok(ClientEvent::Commit) => self.commit(),
            Err(error) => Action::Answer(self.error(
                "invalid_request_error",
                "invalid_event",
                format!("the gateway cannot read this event: {error}"),
            )),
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
        kind: &'static str,
        code: &'static str,
        message: String,
    ) -> ServerEvent {
        ServerEvent::Error {
            event_id: self.event_id(),
            error: ErrorBody {
                kind,
                code,
                message,
            },
        }
    }

    fn update(&mut self, session: &SessionSettings) -> Action {
        let format = session
            .audio
            .as_ref()
            .and_then(|audio| audio.input.as_ref())
            .and_then(|input| input.format.as_ref());
        match format {
            Some(format)
                if format.kind != "audio/pcm"
                    || format.rate.is_some_and(|rate| rate != PCM_RATE) =>
            {
                Action::Answer(self.error(
                    "invalid_request_error",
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
            _ => Action::None,
        }
    }

    fn append(&mut self, audio: &str) -> Action {
        let bytes = match BASE64.decode(audio.as_bytes()) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Action::Answer(self.error(
                    "invalid_request_error",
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
        self.resampler.push(pcm, &mut self.samples);
        Action::None
    }

    fn commit(&mut self) -> Action {
        self.items += 1;
        self.odd_byte = None;
        self.resampler = Resampler::new(PCM_RATE, 1);
        Action::Transcribe {
            item_id: format!("item_{}", self.items),
            recording: Recording {
                samples: std::mem::take(&mut self.samples),
            },
        }
    }

    fn event_id(&mut self) -> String {
        self.events += 1;
        format!("event_{}", self.events)
    }
}

#[cfg(test)]
mod tests {
    use data_encoding::BASE64;
    use serde_json::json;

    use super::{Action, ErrorBody, Realtime, ServerEvent};
    use crate::session::Recording;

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
            } => (item_id, samples),
            other => panic!("{other:?}"),
        }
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
        let mut realtime = Realtime::new();

        for update in [
            session_update(&json!({"type": "audio/pcm", "rate": 24_000})),
            session_update(&json!({"type": "audio/pcm"})),
            json!({"type": "session.update", "session": {"type": "transcription"}}).to_string(),
        ] {
            assert_eq!(realtime.receive(&update), Action::None, "{update}");
        }
    }

    #[test]
    fn another_audio_format_answers_an_error() {
        let mut realtime = Realtime::new();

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
        let mut realtime = Realtime::new();
        let second: Vec<u8> = vec![8192i16; 24_000]
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();

        assert_eq!(realtime.receive(&append(&second)), Action::None);
        let (first_item, samples) = committed(&mut realtime);
        let (second_item, nothing) = committed(&mut realtime);

        assert_eq!(samples.len(), 16_000);
        assert!(samples.iter().all(|&sample| sample == 8192), "{samples:?}");
        assert_eq!(first_item, "item_1");
        assert_eq!(second_item, "item_2");
        assert_eq!(nothing, Vec::<i16>::new());
    }

    #[test]
    fn a_sample_split_between_two_appends_is_put_back_together() {
        let bytes: Vec<u8> = [1000i16, -2000, 3000]
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let mut whole = Realtime::new();
        let mut split = Realtime::new();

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
        let mut fresh = Realtime::new();
        let mut after_stray = Realtime::new();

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
        let mut realtime = Realtime::new();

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
    fn the_events_it_sends_have_openais_shape() {
        let mut realtime = Realtime::new();

        let completed = realtime.completed("item_1".to_owned(), "Hallo".to_owned());
        let error = realtime.error("server_error", "final_text_failed", "failed".to_owned());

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
