pub(crate) mod correction;
pub(crate) mod final_server;
pub(crate) mod live_server;

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use ureq::config::ConfigBuilder;
use ureq::http::Uri;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::typestate::{RequestScope, WithBody};
use ureq::{Agent, Body};

use crate::config::ApiKey;

const ERROR_ANSWER_LIMIT: usize = 1000;

pub(crate) struct AgentTimeouts {
    pub(crate) connect: Duration,
    pub(crate) write: Duration,
    pub(crate) body: Duration,
}

pub(crate) fn agent(timeouts: &AgentTimeouts) -> Agent {
    let tls = TlsConfig::builder()
        .provider(TlsProvider::Rustls)
        .root_certs(RootCerts::PlatformVerifier)
        .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .build();
    // No proxy from the environment and no redirects: the client connects to the
    // configured endpoint only.
    Agent::config_builder()
        .tls_config(tls)
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(timeouts.connect))
        .timeout_per_write(Some(timeouts.write))
        .timeout_recv_body(Some(timeouts.body))
        .build()
        .new_agent()
}

pub(crate) enum PostFailure {
    /// The request did not get through, or its answer did not come in time.
    Send(ureq::Error),
    Status {
        status: u16,
        answer: String,
    },
    Read(ureq::Error),
}

pub(crate) fn post_recording(
    agent: &Agent,
    endpoint: &Uri,
    api_key: Option<&ApiKey>,
    fields: &[(&str, &str)],
    wav: &[u8],
    timeout: impl FnOnce(ConfigBuilder<RequestScope<WithBody>>) -> ConfigBuilder<RequestScope<WithBody>>,
) -> Result<String, PostFailure> {
    let (content_type, body) = multipart(fields, wav);
    post(agent, endpoint, api_key, &content_type, &body, timeout)
}

pub(crate) fn post(
    agent: &Agent,
    endpoint: &Uri,
    api_key: Option<&ApiKey>,
    content_type: &str,
    body: &[u8],
    timeout: impl FnOnce(ConfigBuilder<RequestScope<WithBody>>) -> ConfigBuilder<RequestScope<WithBody>>,
) -> Result<String, PostFailure> {
    let mut request = agent
        .post(endpoint.clone())
        .header("Content-Type", content_type);
    if let Some(key) = api_key {
        request = request.header("Authorization", key.bearer());
    }
    let mut response = timeout(request.config())
        .build()
        .send(body)
        .map_err(PostFailure::Send)?;
    let status = response.status();
    if !status.is_success() {
        return Err(PostFailure::Status {
            status: status.as_u16(),
            answer: error_answer(response.body_mut()),
        });
    }
    response
        .body_mut()
        .read_to_string()
        .map_err(PostFailure::Read)
}

fn error_answer(body: &mut Body) -> String {
    let mut bytes = Vec::new();
    let mut reader = body.as_reader().take(ERROR_ANSWER_LIMIT as u64 + 1);
    if let Err(error) = reader.read_to_end(&mut bytes) {
        return format!("(the answer cannot be read: {error})");
    }
    let cut = bytes.len() > ERROR_ANSWER_LIMIT;
    bytes.truncate(ERROR_ANSWER_LIMIT);
    let mut answer = String::from_utf8_lossy(&bytes).into_owned();
    if cut {
        answer.push('…');
    }
    answer
}

fn multipart(fields: &[(&str, &str)], wav: &[u8]) -> (String, Vec<u8>) {
    let mut contents: Vec<&[u8]> = fields.iter().map(|(_, value)| value.as_bytes()).collect();
    contents.push(wav);
    let boundary = boundary_absent_from(&contents);
    let mut body = Vec::with_capacity(wav.len() + 1024);
    for (name, value) in fields {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\n\
                 Content-Disposition: form-data; name=\"{name}\"\r\n\r\n\
                 {value}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"recording.wav\"\r\n\
             Content-Type: audio/wav\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(wav);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

fn boundary_absent_from(contents: &[&[u8]]) -> String {
    let mut attempt = 0u64;
    loop {
        let boundary = format!("copper-dictate-{attempt:016x}");
        if !contents.iter().any(|data| {
            data.windows(boundary.len())
                .any(|window| window == boundary.as_bytes())
        }) {
            return boundary;
        }
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::{boundary_absent_from, multipart};

    #[test]
    fn the_boundary_never_occurs_in_the_audio() {
        let data = b"xx copper-dictate-0000000000000000 copper-dictate-0000000000000001 yy";

        assert_eq!(
            boundary_absent_from(&[data]),
            "copper-dictate-0000000000000002"
        );
    }

    #[test]
    fn the_boundary_never_occurs_in_a_field() {
        let (content_type, _) = multipart(
            &[
                ("model", "copper-dictate-0000000000000000"),
                (
                    "prompt",
                    "This dictation may mention copper-dictate-0000000000000001.",
                ),
            ],
            b"wav",
        );

        assert_eq!(
            content_type,
            "multipart/form-data; boundary=copper-dictate-0000000000000002"
        );
    }
}
