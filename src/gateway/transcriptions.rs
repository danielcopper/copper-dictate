use std::time::Duration;

use dasp_sample::Sample;
use serde::Serialize;
use tungstenite::http::StatusCode;

use crate::audio::resample::Resampler;
use crate::audio::wav;
use crate::dictation::Recording;

use super::http::{self, MAX_BODY};
use super::{ErrorType, Refusal, failure, first_language};

/// The path of OpenAI's Audio Transcriptions API, which Dictate's voice keyboard posts to.
pub(super) const TRANSCRIPTIONS_PATH: &str = "/v1/audio/transcriptions";
/// The bytes per second of recording a body may hold: 16-bit PCM in two channels at 48 kHz.
const MOST_BYTES_PER_SECOND: u64 = 48_000 * 2 * 2;

/// A recording a client uploads, at [`Recording::SAMPLE_RATE`], with the language and the response
/// format its form names.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Upload {
    pub(super) recording: Recording,
    pub(super) language: Option<String>,
    pub(super) response_format: ResponseFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResponseFormat {
    Json,
    Text,
}

/// OpenAI's answer to a transcription request in `json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Transcription {
    pub(super) text: String,
}

pub(super) fn max_body(max_recording: Duration) -> usize {
    let bytes = max_recording
        .as_secs()
        .saturating_mul(MOST_BYTES_PER_SECOND)
        .saturating_add(u64::try_from(MAX_BODY).unwrap_or(u64::MAX));
    usize::try_from(bytes).unwrap_or(usize::MAX)
}

/// Reads a request's form: its `file`, a WAV of 16-bit PCM, `response_format` and `language`, or
/// else the first of its `languages[]`; its `prompt` and every other field are dropped.
pub(super) fn upload(
    content_type: Option<&[u8]>,
    body: &[u8],
    max_recording: Duration,
) -> Result<Upload, Refusal> {
    let fields = http::form_fields(content_type.unwrap_or_default(), body).map_err(|reason| {
        invalid(
            format!("its body is no multipart/form-data upload: {reason}"),
            format!("the body is no multipart/form-data upload: {reason}"),
        )
    })?;
    let field = |name: &str| {
        fields
            .iter()
            .find(|field| field.name == name)
            .map(|field| field.value)
    };
    let response_format = match field("response_format").map(String::from_utf8_lossy) {
        None => ResponseFormat::Json,
        Some(format) if format == "json" => ResponseFormat::Json,
        Some(format) if format == "text" => ResponseFormat::Text,
        Some(format) => {
            return Err(Refusal {
                reason: "it asks for a response_format other than json and text".to_owned(),
                answer: failure(
                    StatusCode::BAD_REQUEST,
                    ErrorType::InvalidRequest,
                    "unsupported_response_format",
                    format!(
                        "the gateway answers in the response_format json or text only, not {format:?}"
                    ),
                ),
            });
        }
    };
    let file = field("file").ok_or_else(|| {
        invalid(
            "its form has no file".to_owned(),
            "the form has no file field".to_owned(),
        )
    })?;
    let pcm = wav::pcm(file).map_err(|not_pcm| Refusal {
        reason: format!("its file is no WAV of 16-bit PCM: {not_pcm}"),
        answer: failure(
            StatusCode::BAD_REQUEST,
            ErrorType::InvalidRequest,
            "unsupported_audio_format",
            format!(
                "the gateway takes a WAV file of 16-bit PCM in one or two channels only: {not_pcm}"
            ),
        ),
    })?;
    if pcm.frames() == 0 {
        return Err(Refusal {
            reason: "its recording holds no audio".to_owned(),
            answer: failure(
                StatusCode::BAD_REQUEST,
                ErrorType::InvalidRequest,
                "audio_too_short",
                "the recording holds no audio".to_owned(),
            ),
        });
    }
    let seconds = max_recording.as_secs();
    let frames = u64::try_from(pcm.frames()).unwrap_or(u64::MAX);
    if frames > seconds.saturating_mul(u64::from(pcm.sample_rate)) {
        return Err(Refusal {
            reason: format!("its recording is longer than max_seconds = {seconds}"),
            answer: failure(
                StatusCode::PAYLOAD_TOO_LARGE,
                ErrorType::InvalidRequest,
                "recording_too_long",
                format!("the recording is longer than the gateway's limit of {seconds} seconds"),
            ),
        });
    }
    let mut samples = Vec::new();
    Resampler::new(pcm.sample_rate, pcm.channels)
        .push(pcm.samples().map(Sample::to_sample::<f32>), &mut samples);
    let language = first_language(
        ["language", "languages[]"]
            .into_iter()
            .flat_map(|name| fields.iter().filter(move |field| field.name == name))
            .filter_map(|field| std::str::from_utf8(field.value).ok()),
    );
    Ok(Upload {
        recording: Recording { samples },
        language,
        response_format,
    })
}

fn invalid(reason: String, message: String) -> Refusal {
    Refusal {
        reason,
        answer: failure(
            StatusCode::BAD_REQUEST,
            ErrorType::InvalidRequest,
            "invalid_request",
            message,
        ),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::{Value, json};
    use tungstenite::http::StatusCode;

    use super::{ResponseFormat, Upload, max_body, upload};
    use crate::audio::wav;
    use crate::dictation::Recording;

    const BOUNDARY: &str = "0f8e1c2d";
    const LIMIT: Duration = Duration::from_mins(15);

    fn form(fields: &[(&str, &[u8])]) -> Vec<u8> {
        let mut body = Vec::new();
        for (name, value) in fields {
            body.extend_from_slice(
                format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n")
                    .as_bytes(),
            );
            body.extend_from_slice(value);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{BOUNDARY}--\r\n").as_bytes());
        body
    }

    fn content_type() -> Vec<u8> {
        format!("multipart/form-data; boundary={BOUNDARY}").into_bytes()
    }

    fn wav(sample_rate: u32, channels: u16, frames: usize, value: i16) -> Vec<u8> {
        let mut file = wav::encode(&vec![value; frames * usize::from(channels)]).unwrap();
        file[22..24].copy_from_slice(&channels.to_le_bytes());
        file[24..28].copy_from_slice(&sample_rate.to_le_bytes());
        file
    }

    fn uploaded(fields: &[(&str, &[u8])], limit: Duration) -> Upload {
        let Ok(upload) = upload(Some(&content_type()), &form(fields), limit) else {
            panic!("refused");
        };
        upload
    }

    fn refused(
        content_type: Option<&[u8]>,
        fields: &[(&str, &[u8])],
        limit: Duration,
    ) -> (StatusCode, Value) {
        let Err(refusal) = upload(content_type, &form(fields), limit) else {
            panic!("taken");
        };
        (
            refusal.answer.status,
            serde_json::to_value(&refusal.answer.body).unwrap(),
        )
    }

    #[test]
    fn an_upload_becomes_its_recording_at_16_khz_mono_with_its_language_and_without_its_prompt() {
        let upload = uploaded(
            &[
                ("file", &wav(48_000, 2, 4800, 8192)),
                ("model", b"whisper-1"),
                ("response_format", b"json"),
                ("language", b"de"),
                ("prompt", b"Write in a formal style."),
                ("temperature", b"0"),
            ],
            LIMIT,
        );

        assert_eq!(
            upload,
            Upload {
                recording: Recording {
                    samples: vec![8192; 1600]
                },
                language: Some("de".to_owned()),
                response_format: ResponseFormat::Json,
            }
        );
    }

    #[test]
    fn an_upload_naming_its_languages_passes_the_first_and_a_language_comes_before_them() {
        let file = wav(16_000, 1, 160, 0);
        for (fields, wanted) in [
            (
                vec![("languages[]", &b"en"[..]), ("languages[]", b"de")],
                "en",
            ),
            (vec![("languages[]", b""), ("languages[]", b"fr")], "fr"),
            (vec![("languages[]", b"en"), ("language", b"de")], "de"),
        ] {
            let mut form = vec![("file", &file[..])];
            form.extend(fields);

            assert_eq!(
                uploaded(&form, LIMIT).language.as_deref(),
                Some(wanted),
                "{wanted}"
            );
        }
    }

    #[test]
    fn a_language_left_empty_asks_for_automatic_detection() {
        for language in [&b""[..], b" "] {
            let upload = uploaded(
                &[("file", &wav(16_000, 1, 160, 0)), ("language", language)],
                LIMIT,
            );

            assert_eq!(upload.language, None);
        }
    }

    #[test]
    fn the_answer_is_json_unless_the_form_asks_for_text() {
        let file = wav(16_000, 1, 160, 0);
        for (format, wanted) in [
            (None, ResponseFormat::Json),
            (Some(&b"json"[..]), ResponseFormat::Json),
            (Some(b"text"), ResponseFormat::Text),
        ] {
            let mut fields = vec![("file", &file[..])];
            fields.extend(format.map(|format| ("response_format", format)));

            assert_eq!(
                uploaded(&fields, LIMIT).response_format,
                wanted,
                "{format:?}"
            );
        }
    }

    #[test]
    fn another_response_format_is_refused() {
        for format in [&b"verbose_json"[..], b"srt", b"JSON"] {
            let (status, error) = refused(
                Some(&content_type()),
                &[
                    ("file", &wav(16_000, 1, 160, 0)),
                    ("response_format", format),
                ],
                LIMIT,
            );

            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(error["error"]["code"], "unsupported_response_format");
            assert_eq!(error["error"]["type"], "invalid_request_error");
        }
    }

    #[test]
    fn a_file_that_is_no_wav_of_16_bit_pcm_is_refused_as_an_unsupported_audio_format() {
        let mut float = wav(16_000, 1, 160, 0);
        float[20..22].copy_from_slice(&3u16.to_le_bytes());
        for file in [&b"\0\0\0\x20ftypM4A \0\0\0\0isomM4A "[..], &float] {
            let (status, error) = refused(Some(&content_type()), &[("file", file)], LIMIT);

            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(error["error"]["code"], "unsupported_audio_format");
        }
    }

    #[test]
    fn a_recording_past_max_seconds_is_refused_and_one_of_max_seconds_is_taken() {
        let second = Duration::from_secs(1);
        uploaded(&[("file", &wav(16_000, 1, 16_000, 0))], second);
        uploaded(&[("file", &wav(8_000, 2, 8_000, 0))], second);

        for file in [wav(16_000, 1, 16_001, 0), wav(8_000, 2, 8_001, 0)] {
            let (status, error) = refused(Some(&content_type()), &[("file", &file)], second);

            assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
            assert_eq!(
                error,
                json!({"error": {
                    "type": "invalid_request_error",
                    "code": "recording_too_long",
                    "message": "the recording is longer than the gateway's limit of 1 seconds"
                }})
            );
        }
    }

    #[test]
    fn a_recording_without_a_whole_frame_is_refused() {
        let mut odd_byte = wav(16_000, 2, 0, 0);
        odd_byte.push(0);
        odd_byte[40..44].copy_from_slice(&1u32.to_le_bytes());
        for file in [wav(16_000, 1, 0, 0), odd_byte] {
            let (status, error) = refused(Some(&content_type()), &[("file", &file)], LIMIT);

            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                error,
                json!({"error": {
                    "type": "invalid_request_error",
                    "code": "audio_too_short",
                    "message": "the recording holds no audio"
                }})
            );
        }
    }

    #[test]
    fn a_form_without_a_file_and_a_body_that_is_no_form_are_refused() {
        for content_type in [
            Some(content_type()),
            Some(b"application/json".to_vec()),
            None,
        ] {
            let (status, error) =
                refused(content_type.as_deref(), &[("model", b"whisper-1")], LIMIT);

            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(error["error"]["code"], "invalid_request");
        }
    }

    #[test]
    fn a_body_may_hold_max_seconds_of_48_khz_stereo_and_a_mebibyte_more() {
        assert_eq!(max_body(Duration::from_secs(1)), 192_000 + 1024 * 1024);
        assert_eq!(max_body(LIMIT), 900 * 192_000 + 1024 * 1024);
    }
}
