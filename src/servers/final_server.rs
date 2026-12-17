mod vocabulary_prompt;

use std::time::Duration;

use serde::Deserialize;
use ureq::Agent;

use crate::audio::wav;
use crate::config::FinalServerConfig;
use crate::dictation::{FinalServer, NotTranscribed, Recording, ServerFailure};
use crate::servers::{self, AgentTimeouts, PostFailure};

pub(crate) use self::vocabulary_prompt::VocabularyPrompt;

/// An OpenAI-compatible `/v1/audio/transcriptions` endpoint.
///
/// A `language` field only when the caller names one: the API has no value for
/// automatic detection, so leaving it out asks for it; a server with a default
/// language of its own applies that instead.
pub(crate) struct HttpFinalServer {
    agent: Agent,
    config: FinalServerConfig,
    vocabulary_prompt: VocabularyPrompt,
    answer_second: Duration,
}

struct Timeouts {
    agent: AgentTimeouts,
    /// The unit of the answer bound; tests shorten it.
    answer_second: Duration,
}

// These end a connection that does not open, a server that stops reading the audio and
// an answer body that takes longer than a minute; the wait for the answer, which a slow
// server spends transcribing, grows with the recording instead (`answer_seconds`).
const TIMEOUTS: Timeouts = Timeouts {
    agent: AgentTimeouts {
        connect: Duration::from_secs(10),
        write: Duration::from_secs(60),
        body: Duration::from_secs(60),
    },
    answer_second: Duration::from_secs(1),
};

#[derive(Deserialize)]
struct Transcription {
    text: String,
}

impl HttpFinalServer {
    pub(crate) fn new(config: FinalServerConfig, vocabulary_prompt: VocabularyPrompt) -> Self {
        Self::with_timeouts(config, vocabulary_prompt, &TIMEOUTS)
    }

    fn with_timeouts(
        config: FinalServerConfig,
        vocabulary_prompt: VocabularyPrompt,
        timeouts: &Timeouts,
    ) -> Self {
        Self {
            agent: servers::agent(&timeouts.agent),
            config,
            vocabulary_prompt,
            answer_second: timeouts.answer_second,
        }
    }
}

fn answer_seconds(answer_timeout: Duration, samples: usize) -> u64 {
    let recording = u64::try_from(samples)
        .unwrap_or(u64::MAX)
        .div_ceil(u64::from(Recording::SAMPLE_RATE));
    answer_timeout.as_secs().saturating_add(recording)
}

fn unreachable(error: &impl ToString) -> ServerFailure {
    ServerFailure::Unreachable(error.to_string())
}

impl FinalServer for HttpFinalServer {
    fn transcribe(
        &self,
        recording: &Recording,
        language: Option<&str>,
    ) -> Result<String, NotTranscribed> {
        let wav = wav::encode(&recording.samples)
            .map_err(|error| NotTranscribed::NotSent(error.to_string()))?;
        let mut fields = vec![("model", self.config.model.as_str())];
        fields.extend(language.map(|language| ("language", language)));
        fields.extend(
            self.vocabulary_prompt
                .sentence()
                .map(|prompt| ("prompt", prompt)),
        );
        let seconds = answer_seconds(self.config.answer_timeout, recording.samples.len());
        let bound = self
            .answer_second
            .saturating_mul(u32::try_from(seconds).unwrap_or(u32::MAX));
        let answer = servers::post_recording(
            &self.agent,
            &self.config.endpoint,
            self.config.api_key.as_ref(),
            &fields,
            &wav,
            |config| config.timeout_recv_response(Some(bound)),
        )
        .map_err(|failure| match failure {
            PostFailure::Send(ureq::Error::Timeout(ureq::Timeout::RecvResponse)) => {
                ServerFailure::NoAnswer { seconds }
            }
            PostFailure::Send(error) => unreachable(&error),
            PostFailure::Status { status, answer } => ServerFailure::Status { status, answer },
            PostFailure::Read(error) => {
                ServerFailure::NoText(format!("the answer cannot be read: {error}"))
            }
        })?;
        let transcription: Transcription = serde_json::from_str(&answer)
            .map_err(|error| ServerFailure::NoText(error.to_string()))?;
        Ok(transcription.text)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::io::{self, BufReader, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use std::sync::mpsc;
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{HttpFinalServer, TIMEOUTS, Timeouts, VocabularyPrompt, answer_seconds};
    use crate::config::{self, FinalSection, FinalServerConfig};
    use crate::dictation::{FinalServer, NotTranscribed, Recording, ServerFailure};
    use crate::servers::AgentTimeouts;
    use crate::test_support::{
        Decoded, FakeHttpServer, HttpAnswer, Part, Request, decode, final_server_config,
        read_request,
    };
    use crate::xdg::Env;

    const SHORT: Duration = Duration::from_millis(300);

    fn server(url: &str, api_key: Option<&str>) -> HttpFinalServer {
        HttpFinalServer::new(final_server_config(url, api_key), no_prompt())
    }

    fn no_prompt() -> VocabularyPrompt {
        VocabularyPrompt::new(&[])
    }

    fn with_timeouts(url: &str, timeouts: &Timeouts) -> HttpFinalServer {
        HttpFinalServer::with_timeouts(final_server_config(url, None), no_prompt(), timeouts)
    }

    fn status(status: u16, answer: &str) -> NotTranscribed {
        NotTranscribed::Server(ServerFailure::Status {
            status,
            answer: answer.to_owned(),
        })
    }

    fn short_silence() -> Recording {
        Recording {
            samples: vec![0; 160],
        }
    }

    /// Runs the request on its own thread, so a client that waits forever fails the test.
    fn transcribe_within(
        server: HttpFinalServer,
        recording: Recording,
        limit: Duration,
    ) -> Result<String, NotTranscribed> {
        let (sender, result) = mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(server.transcribe(&recording, None));
        });
        result
            .recv_timeout(limit)
            .expect("the request ended within the limit")
    }

    fn text_part(name: &str, value: &str) -> Part {
        Part {
            name: name.to_owned(),
            file_name: None,
            content_type: None,
            data: value.as_bytes().to_vec(),
        }
    }

    #[test]
    fn the_request_carries_the_audio_as_wav_the_model_and_the_key_and_no_language() {
        let fake = FakeHttpServer::start(vec![(200, r#"{"text":"Hallo Welt"}"#.to_owned())]);
        let samples: Vec<i16> = (-32..32).map(|n| n * 100).cycle().take(16_000).collect();

        let text = server(&fake.url, Some("sk-test"))
            .transcribe(
                &Recording {
                    samples: samples.clone(),
                },
                None,
            )
            .unwrap();

        assert_eq!(text, "Hallo Welt");
        let request = fake.requests.recv().unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/audio/transcriptions");
        assert_eq!(request.header("authorization"), Some("Bearer sk-test"));
        let parts = request.multipart();
        let names: Vec<&str> = parts.iter().map(|part| part.name.as_str()).collect();
        assert_eq!(names, ["model", "file"], "no language field");
        assert_eq!(parts[0], text_part("model", "whisper-large-v3"));
        assert_eq!(parts[1].file_name.as_deref(), Some("recording.wav"));
        assert_eq!(parts[1].content_type.as_deref(), Some("audio/wav"));
        assert_eq!(
            decode(&parts[1].data),
            Decoded {
                format: 1,
                channels: 1,
                sample_rate: 16_000,
                bits_per_sample: 16,
                samples,
            }
        );
    }

    #[test]
    fn a_language_the_caller_names_goes_into_the_request() {
        let fake = FakeHttpServer::start(vec![(200, r#"{"text":"Hallo"}"#.to_owned())]);

        server(&fake.url, None)
            .transcribe(&short_silence(), Some("de"))
            .unwrap();

        let parts = fake.requests.recv().unwrap().multipart();
        let names: Vec<&str> = parts.iter().map(|part| part.name.as_str()).collect();
        assert_eq!(names, ["model", "language", "file"]);
        assert_eq!(parts[1], text_part("language", "de"));
    }

    #[test]
    fn a_key_from_the_environment_reaches_the_request_when_no_key_file_is_configured() {
        let fake = FakeHttpServer::start(vec![(200, r#"{"text":"ok"}"#.to_owned())]);
        let env = |name: &str| {
            (name == "COPPER_DICTATE_FINAL_API_KEY").then(|| OsString::from("sk-from-env"))
        };

        HttpFinalServer::new(configured(&fake.url, "", &env), no_prompt())
            .transcribe(
                &Recording {
                    samples: vec![0; 160],
                },
                None,
            )
            .unwrap();

        assert_eq!(
            fake.requests.recv().unwrap().header("authorization"),
            Some("Bearer sk-from-env")
        );
    }

    #[test]
    fn without_a_key_the_request_has_no_authorization() {
        let fake = FakeHttpServer::start(vec![(200, r#"{"text":"ok"}"#.to_owned())]);

        server(&fake.url, None)
            .transcribe(
                &Recording {
                    samples: vec![0; 160],
                },
                None,
            )
            .unwrap();

        assert_eq!(fake.requests.recv().unwrap().header("authorization"), None);
    }

    #[test]
    fn an_error_status_is_reported_with_the_servers_answer() {
        let fake = FakeHttpServer::start(vec![(401, r#"{"error":"bad key"}"#.to_owned())]);

        let error = server(&fake.url, Some("wrong"))
            .transcribe(
                &Recording {
                    samples: vec![0; 160],
                },
                None,
            )
            .unwrap_err();

        assert_eq!(error, status(401, r#"{"error":"bad key"}"#));
    }

    #[test]
    fn an_answer_without_text_is_reported() {
        let fake = FakeHttpServer::start(vec![(200, r#"{"segments":[]}"#.to_owned())]);

        let error = server(&fake.url, None)
            .transcribe(
                &Recording {
                    samples: vec![0; 160],
                },
                None,
            )
            .unwrap_err();

        assert!(
            matches!(error, NotTranscribed::Server(ServerFailure::NoText(_))),
            "{error:?}"
        );
    }

    #[test]
    fn an_unreachable_server_is_reported() {
        let unused_port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();

        let result = server(
            &format!("http://{unused_port}/v1/audio/transcriptions"),
            None,
        )
        .transcribe(
            &Recording {
                samples: vec![0; 160],
            },
            None,
        );

        assert!(
            matches!(
                result,
                Err(NotTranscribed::Server(ServerFailure::Unreachable(_)))
            ),
            "{result:?}"
        );
    }

    #[test]
    fn a_redirect_is_not_followed() {
        let elsewhere = TcpListener::bind("127.0.0.1:0").unwrap();
        elsewhere.set_nonblocking(true).unwrap();
        let fake = FakeHttpServer::answering(vec![HttpAnswer {
            status: 302,
            headers: vec![(
                "Location",
                format!("http://{}/elsewhere", elsewhere.local_addr().unwrap()),
            )],
            body: b"moved".to_vec(),
            ..HttpAnswer::default()
        }]);

        let result = transcribe_within(
            server(&fake.url, None),
            short_silence(),
            Duration::from_secs(10),
        );

        assert_eq!(result.unwrap_err(), status(302, "moved"));
        assert_eq!(
            elsewhere.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "nothing connected to the redirect's target"
        );
    }

    #[test]
    fn an_error_status_is_reported_even_when_its_answer_is_not_text() {
        let fake = FakeHttpServer::answering(vec![HttpAnswer {
            status: 502,
            headers: Vec::new(),
            body: vec![0xff, 0xfe, b'x'],
            ..HttpAnswer::default()
        }]);

        let error = server(&fake.url, None)
            .transcribe(&short_silence(), None)
            .unwrap_err();

        assert_eq!(error, status(502, "\u{fffd}\u{fffd}x"));
    }

    #[test]
    fn a_long_error_answer_is_cut_short() {
        let fake = FakeHttpServer::start(vec![(500, "x".repeat(100_000))]);

        let error = server(&fake.url, None)
            .transcribe(&short_silence(), None)
            .unwrap_err();

        assert_eq!(error, status(500, &format!("{}…", "x".repeat(1000))));
    }

    const SHORTENED_SECOND: Duration = Duration::from_millis(50);

    /// Sends two seconds of audio to a server that never answers: the failure and how long
    /// the client waited, in shortened seconds.
    fn waited_for_no_answer(server_config: &str) -> (NotTranscribed, f64) {
        let silent = FakeHttpServer::answering(vec![HttpAnswer {
            before_headers: Duration::from_secs(30),
            ..HttpAnswer::default()
        }]);
        let config = configured(&silent.url, server_config, &|_: &str| None);
        let timeouts = Timeouts {
            answer_second: SHORTENED_SECOND,
            ..TIMEOUTS
        };

        let started = Instant::now();
        let result = transcribe_within(
            HttpFinalServer::with_timeouts(config, no_prompt(), &timeouts),
            Recording {
                samples: vec![0; 2 * 16_000],
            },
            Duration::from_secs(10),
        );
        let waited = started.elapsed();

        (
            result.unwrap_err(),
            waited.as_secs_f64() / SHORTENED_SECOND.as_secs_f64(),
        )
    }

    #[test]
    fn a_server_that_never_answers_fails_after_thirty_seconds_plus_the_recordings_length() {
        let (failure, waited) = waited_for_no_answer("");

        assert_eq!(
            failure,
            NotTranscribed::Server(ServerFailure::NoAnswer { seconds: 32 })
        );
        assert!(
            (32.0..40.0).contains(&waited),
            "waited {waited} shortened seconds"
        );
    }

    #[test]
    fn a_server_that_never_answers_fails_after_the_configured_seconds_plus_the_recordings_length() {
        let (failure, waited) = waited_for_no_answer("answer_timeout_seconds = 5\n");

        assert_eq!(
            failure,
            NotTranscribed::Server(ServerFailure::NoAnswer { seconds: 7 })
        );
        assert!(
            (7.0..15.0).contains(&waited),
            "waited {waited} shortened seconds"
        );
    }

    #[test]
    fn the_answer_bound_is_the_configured_seconds_plus_the_recording_rounded_up() {
        let thirty = Duration::from_secs(30);
        let second = 16_000;

        assert_eq!(answer_seconds(thirty, 0), 30);
        assert_eq!(answer_seconds(thirty, 1), 31, "rounded up");
        assert_eq!(answer_seconds(thirty, second), 31);
        assert_eq!(answer_seconds(thirty, second + 1), 32);
        assert_eq!(answer_seconds(thirty, 15 * 60 * second), 930);
        assert_eq!(answer_seconds(Duration::from_secs(5), 10 * second), 15);
    }

    #[test]
    fn a_server_that_stops_reading_the_audio_times_out() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        thread::spawn(move || {
            let (_stream, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_secs(30));
        });
        let timeouts = Timeouts {
            agent: AgentTimeouts {
                write: SHORT,
                ..TIMEOUTS.agent
            },
            ..TIMEOUTS
        };

        let result = transcribe_within(
            with_timeouts(&url, &timeouts),
            Recording {
                samples: vec![0; 600 * 16_000],
            },
            Duration::from_secs(10),
        );

        assert!(
            matches!(&result, Err(NotTranscribed::Server(ServerFailure::Unreachable(reason))) if reason.contains("timeout")),
            "{result:?}"
        );
    }

    #[test]
    fn an_answer_that_stops_halfway_times_out_as_an_answer_without_a_transcription() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&mut BufReader::new(&stream));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{\"text\"")
                .unwrap();
            thread::sleep(Duration::from_secs(30));
        });
        let timeouts = Timeouts {
            agent: AgentTimeouts {
                body: SHORT,
                ..TIMEOUTS.agent
            },
            ..TIMEOUTS
        };

        let result = transcribe_within(
            with_timeouts(&url, &timeouts),
            short_silence(),
            Duration::from_secs(10),
        );

        assert!(
            matches!(
                &result,
                Err(NotTranscribed::Server(ServerFailure::NoText(reason)))
                    if reason.starts_with("the answer cannot be read: ") && reason.contains("timeout")
            ),
            "{result:?}"
        );
    }

    fn configured(url: &str, extra: &str, env: Env<'_>) -> FinalServerConfig {
        let section: FinalSection = toml::from_str(&format!(
            "endpoint = {url:?}\nmodel = \"whisper-large-v3\"\n{extra}"
        ))
        .unwrap();
        config::final_server(section, Path::new("config.toml"), env).unwrap()
    }

    fn request_for_terms(terms: &[&str]) -> Request {
        let fake = FakeHttpServer::start(vec![(200, r#"{"text":"ok"}"#.to_owned())]);
        let terms: Vec<String> = terms.iter().map(|term| (*term).to_owned()).collect();

        HttpFinalServer::new(
            configured(&fake.url, "", &|_: &str| None),
            VocabularyPrompt::new(&config::terms(&terms).unwrap()),
        )
        .transcribe(&short_silence(), None)
        .unwrap();

        fake.requests.recv().unwrap()
    }

    #[test]
    fn the_request_carries_the_vocabulary_prompt_with_every_configured_term() {
        let terms = ["Claude Code", "copper-dictate", "Grüße"];

        let request = request_for_terms(&terms);

        let parts = request.multipart();
        let names: Vec<&str> = parts.iter().map(|part| part.name.as_str()).collect();
        assert_eq!(names, ["model", "prompt", "file"]);
        assert_eq!(
            parts[1],
            text_part(
                "prompt",
                "This dictation may mention Claude Code, copper-dictate and Grüße."
            )
        );
        let prompt = String::from_utf8(parts[1].data.clone()).unwrap();
        for term in terms {
            assert!(prompt.contains(term), "{term} in {prompt}");
        }
    }

    #[test]
    fn without_a_term_list_the_request_carries_no_prompt() {
        let request = request_for_terms(&[]);

        let parts = request.multipart();
        let names: Vec<&str> = parts.iter().map(|part| part.name.as_str()).collect();
        assert_eq!(names, ["model", "file"]);
    }
}
