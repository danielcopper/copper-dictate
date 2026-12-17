pub(crate) mod config;
pub(crate) mod dictate;
mod http;
mod live;
mod realtime;
mod transcriptions;

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};
use std::{process, thread};

use serde::Serialize;
use signal_hook::consts::SIGTERM;
use signal_hook::iterator::Signals;
use tungstenite::http::StatusCode;
use tungstenite::{HandshakeError, Message, WebSocket};

use crate::config::ApiKey;
use crate::dictation::{
    FinalServer, HeldWords, LiveServer, NotTranscribed, Recording, SpeechDetector,
};
use crate::log;

use self::dictate::{CHAT_COMPLETIONS_PATH, DictateEndpoint};
use self::http::{Answer, BodyLength, Head, HeadError, MAX_BODY, MAX_HEAD};
use self::live::{Live, LiveItem, Outgoing};
use self::realtime::{Action, Realtime, ServerEvent};
use self::transcriptions::{ResponseFormat, TRANSCRIPTIONS_PATH, Transcription, Upload};

/// The path OpenAI's realtime API serves its WebSocket at.
const REALTIME_PATH: &str = "/v1/realtime";
/// How long a request's head, and its body beside the time `MICROS_PER_BODY_BYTE` gives it, may
/// take to come, and a WebSocket's handshake to end.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// A body may take this long per byte on top: it may come at 1 Mbit/s.
const MICROS_PER_BODY_BYTE: u64 = 8;
/// What the gateway reads at most of a request it refused, and for how long.
const DRAIN_BYTES: u64 = 64 * 1024;
const DRAIN_TIME: Duration = Duration::from_secs(2);
/// Bounds the threads and sockets the gateway holds: one thread per request or handshake, two per
/// WebSocket after it, three with a live server. A peer without the key can still hold every
/// slot, one request deadline at a time.
const MAX_CONNECTIONS: usize = 64;
/// How long a read waits for the client at most before the connection looks for a delta or a
/// finished final text; it waits less when a held word is due sooner.
const POLL: Duration = Duration::from_millis(50);
/// A read timeout cannot be zero.
const SHORTEST_POLL: Duration = Duration::from_millis(1);
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

pub(crate) fn exit_on_sigterm() -> io::Result<()> {
    let mut signals = Signals::new([SIGTERM])?;
    thread::Builder::new().spawn(move || {
        if signals.forever().next().is_some() {
            log::eprint("stopping on SIGTERM");
            process::exit(0);
        }
    })?;
    Ok(())
}

pub(crate) struct Gateway {
    key: ApiKey,
    final_server: Box<dyn FinalServer>,
    live_server: Option<Box<dyn LiveServer>>,
    speech_detector: Box<dyn SpeechDetector>,
    max_recording: Duration,
    dictate: DictateEndpoint,
}

impl Gateway {
    pub(crate) fn new(
        key: ApiKey,
        final_server: Box<dyn FinalServer>,
        live_server: Option<Box<dyn LiveServer>>,
        speech_detector: Box<dyn SpeechDetector>,
        max_recording: Duration,
        dictate: DictateEndpoint,
    ) -> Self {
        Self {
            key,
            final_server,
            live_server,
            speech_detector,
            max_recording,
            dictate,
        }
    }

    pub(crate) fn serve(&self, listener: &TcpListener) {
        let open = AtomicUsize::new(0);
        thread::scope(|scope| {
            for connection in listener.incoming() {
                let stream = match connection {
                    Ok(stream) => stream,
                    Err(error) => {
                        log::eprint(format_args!("cannot accept a connection: {error}"));
                        // Errors such as running out of file descriptors last a while; the pause
                        // keeps the loop from spinning through them.
                        thread::sleep(ACCEPT_RETRY);
                        continue;
                    }
                };
                let peer = stream
                    .peer_addr()
                    .map_or_else(|_| "an unknown address".to_owned(), |peer| peer.to_string());
                let Some(slot) = Slot::take(&open) else {
                    log::eprint(format_args!(
                        "refused a connection from {peer}: the gateway serves {MAX_CONNECTIONS} connections already"
                    ));
                    continue;
                };
                let spawned = thread::Builder::new().spawn_scoped(scope, {
                    let peer = peer.clone();
                    move || {
                        let _slot = slot;
                        self.connection(stream, &peer);
                    }
                });
                if let Err(error) = spawned {
                    log::eprint(format_args!("cannot serve {peer}: {error}"));
                }
            }
        });
    }

    fn connection(&self, stream: TcpStream, peer: &str) {
        let mut stream = DeadlineStream {
            tcp: stream,
            deadline: Some(Instant::now() + REQUEST_TIMEOUT),
            read_ahead: Vec::new(),
        };
        let head = match http::read_head(&mut stream) {
            Ok(head) => head,
            Err(HeadError::Io(error)) => {
                unfinished(peer, &error, REQUEST_TIMEOUT);
                return;
            }
            Err(HeadError::TooLarge) => {
                refuse_unread(
                    &mut stream,
                    peer,
                    &Refusal {
                        reason: format!(
                            "its head is longer than {MAX_HEAD} bytes or has too many headers"
                        ),
                        answer: failure(
                            StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
                            ErrorType::InvalidRequest,
                            "request_head_too_large",
                            "the request's head is too large".to_owned(),
                        ),
                    },
                );
                return;
            }
            Err(HeadError::Malformed(reason)) => {
                refuse_unread(
                    &mut stream,
                    peer,
                    &Refusal {
                        answer: failure(
                            StatusCode::BAD_REQUEST,
                            ErrorType::InvalidRequest,
                            "invalid_request",
                            format!("the request cannot be read as HTTP/1.1: {reason}"),
                        ),
                        reason: format!("it cannot be read as HTTP/1.1: {reason}"),
                    },
                );
                return;
            }
        };
        match self.route(&head) {
            Ok(Route::Realtime) => {
                stream.read_ahead = head.read;
                self.realtime(stream, peer);
            }
            Ok(Route::Post(endpoint)) => self.request(&mut stream, peer, &head, endpoint),
            Err(refusal) => refuse_unread(&mut stream, peer, &refusal),
        }
    }

    /// Where the gateway serves a request with `head`, or why it serves none, checked before its body
    /// is read.
    fn route(&self, head: &Head) -> Result<Route, Refusal> {
        let Some(route) = Route::of(head) else {
            let reason = if head.upgrade {
                format!("the gateway serves no WebSocket at {}", head.path)
            } else {
                format!("the gateway serves no {} {}", head.method, head.path)
            };
            return Err(Refusal {
                answer: failure(
                    StatusCode::NOT_FOUND,
                    ErrorType::InvalidRequest,
                    "unknown_url",
                    format!(
                        "{reason}: it serves POST {CHAT_COMPLETIONS_PATH}, POST {TRANSCRIPTIONS_PATH} and a WebSocket at {REALTIME_PATH}"
                    ),
                ),
                reason,
            });
        };
        let authorized = head
            .authorization
            .as_deref()
            .is_some_and(|value| self.key.authorizes(value));
        if !authorized {
            return Err(Refusal {
                reason: "it carries no valid gateway key".to_owned(),
                answer: failure(
                    StatusCode::UNAUTHORIZED,
                    ErrorType::InvalidRequest,
                    "invalid_api_key",
                    "the request carries no valid gateway key".to_owned(),
                ),
            });
        }
        Ok(route)
    }

    fn request(&self, stream: &mut DeadlineStream, peer: &str, head: &Head, endpoint: Endpoint) {
        let max_body = match endpoint {
            Endpoint::Dictate => MAX_BODY,
            Endpoint::Transcriptions => transcriptions::max_body(self.max_recording),
        };
        let length = match head.body {
            BodyLength::Bytes(length) if length <= max_body => length,
            BodyLength::Bytes(length) => {
                refuse_unread(
                    stream,
                    peer,
                    &Refusal {
                        reason: format!("its body of {length} bytes is longer than {max_body}"),
                        answer: failure(
                            StatusCode::PAYLOAD_TOO_LARGE,
                            ErrorType::InvalidRequest,
                            "request_too_large",
                            format!("the gateway reads a body of at most {max_body} bytes"),
                        ),
                    },
                );
                return;
            }
            BodyLength::Unknown => {
                refuse_unread(
                    stream,
                    peer,
                    &Refusal {
                        reason: "its body has a transfer coding".to_owned(),
                        answer: failure(
                            StatusCode::LENGTH_REQUIRED,
                            ErrorType::InvalidRequest,
                            "length_required",
                            "the gateway reads a body with a Content-Length and no transfer coding"
                                .to_owned(),
                        ),
                    },
                );
                return;
            }
        };
        let slowest = Duration::from_micros(
            u64::try_from(length)
                .unwrap_or(u64::MAX)
                .saturating_mul(MICROS_PER_BODY_BYTE),
        );
        stream.deadline = stream.deadline.map(|deadline| deadline + slowest);
        match http::read_body(stream, head, length) {
            Ok(body) => match endpoint {
                Endpoint::Dictate => answer(stream, peer, &self.dictate.answer(&body, peer)),
                Endpoint::Transcriptions => self.transcription(stream, peer, head, body),
            },
            Err(error) => {
                let within = REQUEST_TIMEOUT + slowest;
                unfinished(peer, &error, within);
                if error.kind() == io::ErrorKind::TimedOut {
                    answer(
                        stream,
                        peer,
                        &failure::<Failure>(
                            StatusCode::REQUEST_TIMEOUT,
                            ErrorType::InvalidRequest,
                            "request_timeout",
                            format!(
                                "the request did not end within {} seconds",
                                within.as_secs()
                            ),
                        ),
                    );
                    drain(stream);
                }
            }
        }
    }

    fn transcription(&self, stream: &mut DeadlineStream, peer: &str, head: &Head, body: Vec<u8>) {
        let upload =
            transcriptions::upload(head.content_type.as_deref(), &body, self.max_recording);
        drop(body);
        let Upload {
            recording,
            language,
            response_format,
        } = match upload {
            Ok(upload) => upload,
            Err(refusal) => {
                refuse(stream, peer, &refusal);
                return;
            }
        };
        match self.final_text(recording, language.as_deref()) {
            Ok(text) => match response_format {
                ResponseFormat::Json => answer(
                    stream,
                    peer,
                    &Answer {
                        status: StatusCode::OK,
                        body: Transcription { text },
                    },
                ),
                ResponseFormat::Text => answer_text(
                    stream,
                    peer,
                    &Answer {
                        status: StatusCode::OK,
                        body: text,
                    },
                ),
            },
            Err(not_transcribed) => answer(
                stream,
                peer,
                &Answer {
                    status: StatusCode::UNPROCESSABLE_ENTITY,
                    body: Failure {
                        error: final_text_failed(peer, &not_transcribed),
                    },
                },
            ),
        }
    }

    fn realtime(&self, stream: DeadlineStream, peer: &str) {
        let Some(mut socket) = handshake(stream, peer) else {
            return;
        };
        thread::scope(|scope| {
            let (jobs, queued) = mpsc::channel::<(String, Recording, Option<String>)>();
            let (outgoing, incoming) = mpsc::channel();
            let worker = thread::Builder::new().spawn_scoped(scope, {
                let outgoing = outgoing.clone();
                move || {
                    for (item_id, recording, language) in queued {
                        let result = self.final_text(recording, language.as_deref());
                        let _ = outgoing.send(Outgoing::Final { item_id, result });
                    }
                }
            });
            if let Err(error) = worker {
                log::eprint(format_args!("cannot serve {peer}: {error}"));
                return;
            }
            let mut live = self.live_server.as_ref().and_then(|live_server| {
                let (items, queued_items) = mpsc::channel::<Arc<LiveItem>>();
                let follower = thread::Builder::new().spawn_scoped(scope, move || {
                    for item in queued_items {
                        if let Some(reason) = live_server.follow(&*item).failed {
                            log::eprint(format_args!(
                                "the live server failed on {} from {peer}: {reason}",
                                item.item_id()
                            ));
                        }
                    }
                });
                match follower {
                    Ok(_) => Some((
                        Live::new(items, outgoing.clone()),
                        HeldWords::new(live_server.interval()),
                    )),
                    Err(error) => {
                        log::eprint(format_args!("no live text for {peer}: {error}"));
                        None
                    }
                }
            });
            drop(outgoing);
            let mut pending = 0;
            let realtime = Realtime::new(self.max_recording);
            let talked = talk(
                &mut socket,
                peer,
                realtime,
                &mut live,
                &jobs,
                &incoming,
                &mut pending,
            );
            if let Err(error) = talked {
                log::eprint(format_args!("the connection with {peer} broke: {error}"));
            }
            drop(socket);
            if pending > 0 {
                log::eprint(format_args!(
                    "the connection with {peer} ended before its final text came ({pending} pending)"
                ));
            }
            drop(jobs);
            drop(live);
            for outgoing in incoming {
                match outgoing {
                    Outgoing::Delta { .. } => {}
                    Outgoing::Final { result: Ok(_), .. } => log::eprint(format_args!(
                        "the final text for {peer} came after the client had left"
                    )),
                    Outgoing::Final {
                        result: Err(failure),
                        ..
                    } => log::eprint(format_args!(
                        "no final text for {peer} (the client had left): {failure}"
                    )),
                }
            }
        });
    }

    fn final_text(
        &self,
        recording: Recording,
        language: Option<&str>,
    ) -> Result<String, NotTranscribed> {
        match self.speech_detector.trimmed(recording) {
            Some(speech) => self.final_server.transcribe(&speech, language),
            None => Ok(String::new()),
        }
    }
}

/// A deadline for the whole request or handshake, which a read timeout alone cannot give a peer
/// that sends a byte now and then.
struct DeadlineStream {
    tcp: TcpStream,
    deadline: Option<Instant>,
    /// Read before the WebSocket handshake took the stream over, so read again first.
    read_ahead: Vec<u8>,
}

impl Read for DeadlineStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if !self.read_ahead.is_empty() {
            let count = buffer.len().min(self.read_ahead.len());
            buffer[..count].copy_from_slice(&self.read_ahead[..count]);
            self.read_ahead.drain(..count);
            return Ok(count);
        }
        let Some(deadline) = self.deadline else {
            return self.tcp.read(buffer);
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        self.tcp.set_read_timeout(Some(left))?;
        self.tcp.read(buffer).map_err(|error| {
            if error.kind() == io::ErrorKind::WouldBlock {
                io::ErrorKind::TimedOut.into()
            } else {
                error
            }
        })
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.tcp.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tcp.flush()
    }
}

struct Slot<'a>(&'a AtomicUsize);

impl<'a> Slot<'a> {
    fn take(open: &'a AtomicUsize) -> Option<Self> {
        open.try_update(Ordering::AcqRel, Ordering::Acquire, |taken| {
            (taken < MAX_CONNECTIONS).then_some(taken + 1)
        })
        .ok()?;
        Some(Self(open))
    }
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn handshake(stream: DeadlineStream, peer: &str) -> Option<WebSocket<DeadlineStream>> {
    let mut socket = match tungstenite::accept(stream) {
        Ok(socket) => socket,
        Err(HandshakeError::Failure(tungstenite::Error::Io(error))) => {
            unfinished(peer, &error, REQUEST_TIMEOUT);
            return None;
        }
        Err(error) => {
            log::eprint(format_args!("the request from {peer} failed: {error}"));
            return None;
        }
    };
    socket.get_mut().deadline = None;
    if let Err(error) = socket.get_ref().tcp.set_read_timeout(Some(POLL)) {
        log::eprint(format_args!("cannot serve {peer}: {error}"));
        return None;
    }
    Some(socket)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) enum ErrorType {
    #[serde(rename = "invalid_request_error")]
    InvalidRequest,
    #[serde(rename = "server_error")]
    Server,
}

/// OpenAI's error object, in an HTTP answer and in a WebSocket's `error` event alike.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ErrorBody {
    #[serde(rename = "type")]
    pub(crate) kind: ErrorType,
    pub(crate) code: &'static str,
    pub(crate) message: String,
}

/// OpenAI's answer to a failed HTTP request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Failure {
    error: ErrorBody,
}

fn failure<B: From<Failure>>(
    status: StatusCode,
    kind: ErrorType,
    code: &'static str,
    message: String,
) -> Answer<B> {
    Answer {
        status,
        body: Failure {
            error: ErrorBody {
                kind,
                code,
                message,
            },
        }
        .into(),
    }
}

enum Route {
    Realtime,
    Post(Endpoint),
}

#[derive(Clone, Copy)]
enum Endpoint {
    Dictate,
    Transcriptions,
}

impl Route {
    fn of(head: &Head) -> Option<Self> {
        match (head.upgrade, head.method.as_str(), head.path.as_str()) {
            (true, _, REALTIME_PATH) => Some(Self::Realtime),
            (false, "POST", CHAT_COMPLETIONS_PATH) => Some(Self::Post(Endpoint::Dictate)),
            (false, "POST", TRANSCRIPTIONS_PATH) => Some(Self::Post(Endpoint::Transcriptions)),
            _ => None,
        }
    }
}

struct Refusal {
    reason: String,
    answer: Answer<Failure>,
}

fn refuse_unread(stream: &mut DeadlineStream, peer: &str, refusal: &Refusal) {
    refuse(stream, peer, refusal);
    drain(stream);
}

/// Half-closes `stream` and reads on for a while, so that a client still sending gets the answer
/// before the close of a connection with unread bytes resets it.
fn drain(stream: &mut DeadlineStream) {
    if stream.tcp.shutdown(Shutdown::Write).is_err() {
        return;
    }
    stream.deadline = Some(Instant::now() + DRAIN_TIME);
    let _ = io::copy(&mut stream.take(DRAIN_BYTES), &mut io::sink());
}

fn refuse(stream: &mut DeadlineStream, peer: &str, refusal: &Refusal) {
    log::eprint(format_args!(
        "refused a request from {peer}: {}",
        refusal.reason
    ));
    answer(stream, peer, &refusal.answer);
}

fn answer(stream: &mut DeadlineStream, peer: &str, answer: &Answer<impl Serialize>) {
    answered(peer, http::write_answer(stream, answer));
}

fn answer_text(stream: &mut DeadlineStream, peer: &str, answer: &Answer<String>) {
    answered(peer, http::write_text_answer(stream, answer));
}

fn answered(peer: &str, written: io::Result<()>) {
    if let Err(error) = written {
        log::eprint(format_args!("cannot answer {peer}: {error}"));
    }
}

fn first_language<'a>(codes: impl IntoIterator<Item = &'a str>) -> Option<String> {
    codes
        .into_iter()
        .map(str::trim)
        .find(|code| !code.is_empty())
        .map(str::to_owned)
}

/// Logs why `peer` got no final text, and gives the error its client gets without the reason.
fn final_text_failed(peer: &str, not_transcribed: &NotTranscribed) -> ErrorBody {
    log::eprint(format_args!("no final text for {peer}: {not_transcribed}"));
    ErrorBody {
        kind: ErrorType::Server,
        code: "final_text_failed",
        message: "the final text failed; the gateway's log says why".to_owned(),
    }
}

fn unfinished(peer: &str, error: &io::Error, within: Duration) {
    if error.kind() == io::ErrorKind::TimedOut {
        log::eprint(format_args!(
            "the request from {peer} did not end within {} seconds",
            within.as_secs()
        ));
    } else {
        log::eprint(format_args!("the request from {peer} failed: {error}"));
    }
}

fn talk(
    socket: &mut WebSocket<DeadlineStream>,
    peer: &str,
    mut realtime: Realtime,
    live: &mut Option<(Live, HeldWords<String>)>,
    jobs: &Sender<(String, Recording, Option<String>)>,
    incoming: &Receiver<Outgoing>,
    pending: &mut usize,
) -> Result<(), tungstenite::Error> {
    loop {
        while let Ok(outgoing) = incoming.try_recv() {
            let event = match outgoing {
                Outgoing::Delta { item_id, delta } => {
                    if let Some((_, held)) = live {
                        held.hold(&item_id, &delta, Instant::now());
                    }
                    continue;
                }
                Outgoing::Final { item_id, result } => {
                    *pending -= 1;
                    if let Some((_, held)) = live {
                        for (item_id, word) in held.release(&item_id) {
                            send(socket, &realtime.delta(item_id, word))?;
                        }
                    }
                    match result {
                        Ok(text) => realtime.completed(item_id, text),
                        Err(failure) => realtime.failed(final_text_failed(peer, &failure)),
                    }
                }
            };
            send(socket, &event)?;
        }
        let now = Instant::now();
        if let Some((_, held)) = live {
            for (item_id, word) in held.due(now) {
                send(socket, &realtime.delta(item_id, word))?;
            }
        }
        let wait = read_timeout(live.as_ref().map(|(_, held)| held), now);
        socket.get_ref().tcp.set_read_timeout(Some(wait))?;
        match socket.read() {
            Ok(Message::Text(text)) => {
                match received(&mut realtime, live.as_mut().map(|(live, _)| live), &text) {
                    Action::Answer(event) => send(socket, &event)?,
                    Action::Refuse { event, reason } => {
                        log::eprint(format_args!("refused an event from {peer}: {reason}"));
                        send(socket, &event)?;
                    }
                    Action::Transcribe {
                        item_id,
                        recording,
                        language,
                    } => {
                        if jobs.send((item_id, recording, language)).is_ok() {
                            *pending += 1;
                        }
                    }
                    Action::None => {}
                }
            }
            Ok(Message::Binary(_)) => {
                let event = realtime.error(
                    ErrorType::InvalidRequest,
                    "invalid_event",
                    "the gateway reads events as text frames only".to_owned(),
                );
                send(socket, &event)?;
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) => {}
            Err(tungstenite::Error::ConnectionClosed) => return Ok(()),
            Err(error) => return Err(error),
        }
    }
}

fn read_timeout(held: Option<&HeldWords<String>>, now: Instant) -> Duration {
    held.and_then(HeldWords::next_due).map_or(POLL, |due| {
        due.saturating_duration_since(now)
            .clamp(SHORTEST_POLL, POLL)
    })
}

/// Reads one event and hands the audio it brought to the live server; an item ends there before
/// its commit goes to the final server, so that no delta follows its `completed`.
fn received(realtime: &mut Realtime, live: Option<&mut Live>, text: &str) -> Action {
    let action = realtime.receive(text);
    if let Some(live) = live {
        live.hear(realtime.heard());
    }
    action
}

fn send(
    socket: &mut WebSocket<DeadlineStream>,
    event: &ServerEvent,
) -> Result<(), tungstenite::Error> {
    let text = serde_json::to_string(event).map_err(io::Error::other)?;
    socket.send(Message::text(text))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    use data_encoding::BASE64;
    use serde_json::json;

    use super::live::{Live, LiveItem, Outgoing};
    use super::realtime::{Action, Realtime, ServerEvent};
    use super::{POLL, SHORTEST_POLL, read_timeout, received};
    use crate::dictation::{HeldWords, LiveRecording, LiveText};

    fn append(samples: usize) -> String {
        json!({"type": "input_audio_buffer.append", "audio": BASE64.encode(&vec![0; 2 * samples])})
            .to_string()
    }

    fn agreed(agreed: &str) -> LiveText {
        LiveText {
            agreed: agreed.to_owned(),
            tentative: String::new(),
        }
    }

    #[test]
    fn a_read_waits_until_the_next_held_word_is_due_within_the_shortest_poll_and_the_poll() {
        let mut held = HeldWords::new(Duration::from_secs(1));
        let start = Instant::now();
        assert_eq!(read_timeout(None, start), POLL);
        assert_eq!(read_timeout(Some(&held), start), POLL);

        held.hold(&"item_1".to_owned(), "eins zwei", start);

        assert_eq!(read_timeout(Some(&held), start), SHORTEST_POLL);
        held.due(start);
        assert_eq!(read_timeout(Some(&held), start), POLL);
        assert_eq!(
            read_timeout(Some(&held), start + Duration::from_millis(480)),
            Duration::from_millis(20)
        );
        assert_eq!(
            read_timeout(Some(&held), start + Duration::from_millis(600)),
            SHORTEST_POLL
        );
    }

    #[test]
    fn a_commit_ends_its_items_live_text_before_it_goes_to_the_final_server() {
        let (items, queued) = mpsc::channel::<Arc<LiveItem>>();
        let (outgoing, _incoming) = mpsc::channel();
        let mut live = Some(Live::new(items, outgoing));
        let mut realtime = Realtime::new(Duration::from_mins(15));
        let audio =
            json!({"type": "input_audio_buffer.append", "audio": BASE64.encode(&[0; 4800])});
        received(&mut realtime, live.as_mut(), &audio.to_string());
        let item = queued.try_recv().unwrap();
        assert!(
            item.recorded(0).is_some(),
            "the item is open while its audio comes"
        );

        let action = received(
            &mut realtime,
            live.as_mut(),
            r#"{"type":"input_audio_buffer.commit"}"#,
        );

        assert!(matches!(action, Action::Transcribe { .. }), "{action:?}");
        assert_eq!(item.recorded(0), None, "the item ended with its commit");
    }

    #[test]
    fn after_a_discarded_item_the_next_items_deltas_and_completed_carry_a_new_id() {
        let (items, queued) = mpsc::channel::<Arc<LiveItem>>();
        let (outgoing, incoming) = mpsc::channel();
        let mut live = Some(Live::new(items, outgoing));
        let mut realtime = Realtime::new(Duration::from_secs(1));
        received(&mut realtime, live.as_mut(), &append(14_400));
        queued.try_recv().unwrap().show(&agreed("eins"));
        let refused = received(&mut realtime, live.as_mut(), &append(14_400));
        assert!(matches!(refused, Action::Refuse { .. }), "{refused:?}");
        let commit = r#"{"type":"input_audio_buffer.commit"}"#;
        assert_eq!(received(&mut realtime, live.as_mut(), commit), Action::None);

        received(&mut realtime, live.as_mut(), &append(2400));
        queued.try_recv().unwrap().show(&agreed("zwei"));
        let Action::Transcribe { item_id, .. } = received(&mut realtime, live.as_mut(), commit)
        else {
            panic!("no transcription");
        };
        let completed = realtime.completed(item_id, "zwei".to_owned());

        let deltas: Vec<(String, String)> = incoming
            .try_iter()
            .map(|outgoing| match outgoing {
                Outgoing::Delta { item_id, delta } => (item_id, delta),
                Outgoing::Final { .. } => panic!("a final text"),
            })
            .collect();
        assert_eq!(
            deltas,
            [
                ("item_1".to_owned(), "eins".to_owned()),
                ("item_2".to_owned(), "zwei".to_owned())
            ]
        );
        assert!(
            matches!(&completed, ServerEvent::Completed { item_id, .. } if item_id == "item_2"),
            "{completed:?}"
        );
    }
}
