use std::fmt::Display;
use std::io::{self, Write};
use std::sync::{Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use ureq::Agent;

use crate::config::CorrectionConfig;
use crate::log;
use crate::servers::{self, AgentTimeouts, PostFailure};
use crate::session::Correction;

const INSTRUCTIONS: &str = "You correct the output of a speech recognizer. A user dictated the text; the recognizer may have misheard words.
Rules:
1. Fix only words that were clearly misheard, where the context makes the intended word obvious. If unsure, leave the word unchanged.
2. Spell terms from the term list exactly as listed, but only where the text has words that sound like the term.
3. Fix punctuation and capitalisation, and join sentences that a pause split.
4. Drop filler sounds such as \"äh\", \"ähm\", \"hm\", \"uh\", \"um\".
5. Apply an explicit spoken self-correction. It has three parts in this order: a few words, a cue that takes them back (\"nee\", \"ach nee\", \"nein, ich meinte\", \"sorry\", \"Moment\", \"Korrektur\", \"Quatsch\", \"was sag ich\", \"no wait\", \"I mean\", \"sorry\", \"actually no\"), and the words that replace them (\"am Freitag, nee, ich meinte am Donnerstag\" becomes \"am Donnerstag\"). Drop the taken-back words and the cue, and keep the replacement. Drop only the words the replacement stands for, a time for a time, a name for a name; the words before them stay (\"morgen um zehn, nein, um halb elf\" becomes \"morgen um halb elf\"). A pause may have put the cue in a sentence of its own.
6. When a cue word has no words before it that it takes back, it is part of what was said and stays: at the start of a text or sentence (\"Nee, lass mal, …\", \"Moment mal, …\", \"Ich meine, …\", \"Nein, das geht nicht.\"), as content (\"im Moment\", \"das ist Quatsch\", \"sorry für die Verspätung\", \"No, thanks\", \"I mean it\"), or inside a quote. A cue that cancels without a replacement (\"streich das\", \"vergiss das\", \"scratch that\"), a sentence restarted without a cue and every unclear case also stay as spoken.
7. Apart from that, never rephrase, never replace a word that was heard right, never add or drop anything else. Keep each sentence in its language; never translate.
First check each cue word against rules 5 and 6 in one short line each. Then write the corrected text between <text> and </text>; only that part reaches the user.";

/// An OpenAI-compatible `/v1/chat/completions` endpoint, asked with standard fields only.
pub(crate) struct HttpCorrection {
    agent: Agent,
    config: CorrectionConfig,
    terms: Vec<String>,
    err: Mutex<Box<dyn Write + Send>>,
}

#[derive(Serialize)]
struct Request<'a> {
    model: &'a str,
    temperature: u8,
    messages: [Message<'a>; 2],
}

#[derive(Serialize)]
struct Message<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Deserialize)]
struct Answer {
    choices: Vec<Choice>,
}

#[derive(Deserialize)]
struct Choice {
    message: AnswerMessage,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct AnswerMessage {
    content: Option<String>,
}

impl HttpCorrection {
    pub(crate) fn new(config: CorrectionConfig, terms: Vec<String>) -> Self {
        Self::with(config, terms, Box::new(io::stderr()))
    }

    fn with(config: CorrectionConfig, terms: Vec<String>, err: Box<dyn Write + Send>) -> Self {
        Self {
            agent: servers::agent(&AgentTimeouts {
                connect: config.timeout,
                write: config.timeout,
                body: config.timeout,
            }),
            config,
            terms,
            err: Mutex::new(err),
        }
    }

    fn log(&self, message: impl Display) {
        let mut err = self.err.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = log::write(&mut *err, message);
    }

    fn asked(&self, text: &str) -> String {
        if self.terms.is_empty() {
            format!("Text:\n{text}")
        } else {
            format!("Term list: {}\n\nText:\n{text}", self.terms.join(", "))
        }
    }
}

impl Correction for HttpCorrection {
    fn correct(&self, text: &str) -> Result<String, String> {
        self.corrected(text).inspect_err(|reason| {
            self.log(format_args!(
                "the correction failed, so the text stays as it was heard: {reason}"
            ));
        })
    }
}

impl HttpCorrection {
    fn corrected(&self, text: &str) -> Result<String, String> {
        let asked = self.asked(text);
        let body = serde_json::to_vec(&Request {
            model: &self.config.model,
            temperature: 0,
            messages: [
                Message {
                    role: "system",
                    content: INSTRUCTIONS,
                },
                Message {
                    role: "user",
                    content: &asked,
                },
            ],
        })
        .map_err(|error| format!("the request cannot be written: {error}"))?;
        let answer = servers::post(
            &self.agent,
            &self.config.endpoint,
            self.config.api_key.as_ref(),
            "application/json",
            &body,
            |config| config.timeout_global(Some(self.config.timeout)),
        )
        .map_err(|failure| match failure {
            PostFailure::Send(ureq::Error::Timeout(_))
            | PostFailure::Read(ureq::Error::Timeout(_)) => {
                format!(
                    "the correction server did not answer within {} ms",
                    self.config.timeout.as_millis()
                )
            }
            PostFailure::Send(error) => format!("the correction server cannot be reached: {error}"),
            PostFailure::Status { status, answer } => {
                format!("the correction server answered with HTTP status {status}: {answer}")
            }
            PostFailure::Read(error) => {
                format!("the correction server's answer cannot be read: {error}")
            }
        })?;
        let answer: Answer = serde_json::from_str(&answer)
            .map_err(|error| format!("the correction server's answer holds no text: {error}"))?;
        let Some(choice) = answer.choices.into_iter().next() else {
            return Err("the correction server answered without a text".to_owned());
        };
        if choice.finish_reason.as_deref() != Some("stop") {
            return Err(format!(
                "the correction server's answer is not complete (finish_reason: {})",
                choice.finish_reason.as_deref().unwrap_or("missing")
            ));
        }
        let answered = choice.message.content.unwrap_or_default();
        if answered.trim().is_empty() {
            return Err("the correction server answered without a text".to_owned());
        }
        tagged_text(&answered).map(str::to_owned).ok_or_else(|| {
            "the correction server's answer holds no usable text between <text> and </text>"
                .to_owned()
        })
    }
}

fn tagged_text(answer: &str) -> Option<&str> {
    let (before_end, _) = answer.rsplit_once("</text>")?;
    let (_, text) = before_end.rsplit_once("<text>")?;
    Some(text.trim()).filter(|text| !text.is_empty() && !text.contains("</text>"))
}

#[cfg(test)]
mod tests {
    use std::io::BufReader;
    use std::net::TcpListener;
    use std::thread;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    use super::{HttpCorrection, INSTRUCTIONS};
    use crate::config::{ApiKey, CorrectionConfig};
    use crate::session::Correction;
    use crate::test_support::{FakeHttpServer, Log, read_request};

    fn config(url: &str, timeout: Duration) -> CorrectionConfig {
        CorrectionConfig {
            endpoint: url.parse().unwrap(),
            model: "claude-haiku".to_owned(),
            api_key: Some(ApiKey::parse(b"sk-correction").unwrap()),
            timeout,
        }
    }

    fn correction(url: &str, terms: &[&str]) -> HttpCorrection {
        HttpCorrection::new(
            config(url, Duration::from_secs(3)),
            terms.iter().map(|term| (*term).to_owned()).collect(),
        )
    }

    fn answering(content: &Value) -> (u16, String) {
        (
            200,
            json!({
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": content},
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        )
    }

    #[test]
    fn the_request_carries_the_model_temperature_zero_the_instructions_and_the_whole_term_list() {
        let fake = FakeHttpServer::start(vec![answering(&json!(
            "<text>Ich nutze Claude Code.</text>"
        ))]);
        let terms: Vec<String> = (0..60).map(|n| format!("Term {n}")).collect();
        let terms: Vec<&str> = terms.iter().map(String::as_str).collect();

        let corrected = correction(&fake.url, &terms)
            .correct("ich nutze cloud code")
            .unwrap();

        assert_eq!(corrected, "Ich nutze Claude Code.");
        let request = fake.requests.recv().unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.header("content-type"), Some("application/json"));
        assert_eq!(
            request.header("authorization"),
            Some("Bearer sk-correction")
        );
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        assert_eq!(
            body,
            json!({
                "model": "claude-haiku",
                "temperature": 0,
                "messages": [
                    {"role": "system", "content": INSTRUCTIONS},
                    {
                        "role": "user",
                        "content": format!(
                            "Term list: {}\n\nText:\nich nutze cloud code",
                            terms.join(", ")
                        )
                    }
                ]
            })
        );
    }

    #[test]
    fn without_a_term_list_the_request_holds_only_the_text() {
        let fake = FakeHttpServer::start(vec![answering(&json!("<text>Hallo.</text>"))]);

        correction(&fake.url, &[]).correct("hallo").unwrap();

        let body: Value = serde_json::from_slice(&fake.requests.recv().unwrap().body).unwrap();
        assert_eq!(body["messages"][1]["content"], "Text:\nhallo");
    }

    #[test]
    fn only_the_trimmed_text_between_the_last_text_tags_is_inserted() {
        for (answer, inserted) in [
            (
                "\"nee, ich meinte\" takes back \"am Freitag\": rule 5.\n<text>\n Am Donnerstag. \n</text>",
                "Am Donnerstag.",
            ),
            (
                "<text>Am Freitag, nee, am Donnerstag.</text>\nWait, I should clarify: <text>Am Donnerstag.</text>",
                "Am Donnerstag.",
            ),
            (
                "<text>Am Donnerstag.</text>\nWait, I should clarify the cue.",
                "Am Donnerstag.",
            ),
        ] {
            let fake = FakeHttpServer::start(vec![answering(&json!(answer))]);

            let corrected =
                correction(&fake.url, &[]).correct("am freitag nee ich meinte am donnerstag");

            assert_eq!(corrected.as_deref(), Ok(inserted), "{answer:?}");
        }
    }

    #[test]
    fn an_answer_without_a_usable_text_between_text_tags_is_a_failure_saying_so() {
        for answer in [
            "Am Donnerstag.",
            "<text> \n </text>",
            "<text>Am Donnerstag.",
            "Am Donnerstag.</text>",
            "</text>Am Donnerstag.<text>",
            "<text>Am Donnerstag.</text>\nI closed it with </text> as asked.",
        ] {
            let fake = FakeHttpServer::start(vec![answering(&json!(answer))]);

            let result = correction(&fake.url, &[]).correct("am donnerstag");

            assert_eq!(
                result,
                Err(
                    "the correction server's answer holds no usable text between <text> and </text>"
                        .to_owned()
                ),
                "{answer:?}"
            );
        }
    }

    #[test]
    fn a_failure_costs_one_log_line_with_its_reason() {
        let fake = FakeHttpServer::start(vec![(503, "busy".to_owned())]);
        let log = Log::default();

        HttpCorrection::with(
            config(&fake.url, Duration::from_secs(3)),
            Vec::new(),
            Box::new(log.clone()),
        )
        .correct("hallo")
        .unwrap_err();

        assert_eq!(
            log.lines(),
            [
                "copper-dictate: the correction failed, so the text stays as it was heard: the \
                 correction server answered with HTTP status 503: busy"
            ]
        );
    }

    #[test]
    fn an_error_status_is_a_failure_with_the_servers_answer() {
        let fake = FakeHttpServer::start(vec![(401, "bad key".to_owned())]);

        let reason = correction(&fake.url, &[]).correct("hallo").unwrap_err();

        assert_eq!(
            reason,
            "the correction server answered with HTTP status 401: bad key"
        );
    }

    #[test]
    fn an_answer_without_a_text_is_a_failure() {
        for answer in [
            answering(&json!("  \n")),
            answering(&Value::Null),
            (200, r#"{"choices":[]}"#.to_owned()),
            (200, "not json".to_owned()),
        ] {
            let fake = FakeHttpServer::start(vec![answer.clone()]);

            let result = correction(&fake.url, &[]).correct("hallo");

            assert!(
                result
                    .as_ref()
                    .is_err_and(|reason| reason.contains("without a text")
                        || reason.contains("holds no text")),
                "{answer:?}: {result:?}"
            );
        }
    }

    #[test]
    fn an_answer_that_did_not_stop_on_its_own_is_a_failure_naming_its_finish_reason() {
        for (finish_reason, named) in [
            (json!("length"), "length"),
            (json!("content_filter"), "content_filter"),
            (Value::Null, "missing"),
        ] {
            let fake = FakeHttpServer::start(vec![(
                200,
                json!({
                    "choices": [{
                        "message": {"role": "assistant", "content": "Ich nutze"},
                        "finish_reason": finish_reason
                    }]
                })
                .to_string(),
            )]);

            let result = correction(&fake.url, &[]).correct("ich nutze cloud code");

            assert_eq!(
                result,
                Err(format!(
                    "the correction server's answer is not complete (finish_reason: {named})"
                ))
            );
        }
    }

    #[test]
    fn a_correction_server_that_does_not_answer_fails_once_its_time_limit_ran_out() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        );
        thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            read_request(&mut BufReader::new(&stream));
            thread::sleep(Duration::from_secs(30));
        });
        let limit = Duration::from_millis(300);

        let started = Instant::now();
        let result = HttpCorrection::new(config(&url, limit), Vec::new()).correct("hallo");
        let waited = started.elapsed();

        assert_eq!(
            result,
            Err("the correction server did not answer within 300 ms".to_owned())
        );
        assert!((limit..limit * 5).contains(&waited), "waited {waited:?}");
    }
}
