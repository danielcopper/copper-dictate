pub(crate) mod config;
pub(crate) mod dictate;
mod http;
mod live;
mod realtime;

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};
use std::{process, thread};

use signal_hook::consts::SIGTERM;
use signal_hook::iterator::Signals;
use tungstenite::HandshakeError;
use tungstenite::handshake::server::{Callback, ErrorResponse, Request, Response};
use tungstenite::http::StatusCode;
use tungstenite::{Message, WebSocket};

use crate::config::ApiKey;
use crate::log;
use crate::session::{FinalServer, LiveServer, NotTranscribed, Recording, SpeechDetector};

use self::dictate::{CHAT_COMPLETIONS_PATH, DictateEndpoint};
use self::http::{Answer, BodyLength, Head, HeadError, MAX_BODY, MAX_HEAD};
use self::live::{Live, LiveItem, Outgoing};
use self::realtime::{Action, Realtime, ServerEvent};

/// The path OpenAI's realtime API serves its WebSocket at.
const REALTIME_PATH: &str = "/v1/realtime";
/// How long a request may take to come, its body included, and a WebSocket's handshake to end.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Bounds the threads and sockets the gateway holds: one thread per request or handshake, two per
/// WebSocket after it, three with a live server. A peer without the key can still hold every
/// slot, one handshake deadline at a time.
const MAX_CONNECTIONS: usize = 64;
/// How long a read waits for the client before the connection looks for a delta or a finished
/// final text.
const POLL: Duration = Duration::from_millis(50);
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
            deadline: Some(Instant::now() + HANDSHAKE_TIMEOUT),
            read_ahead: Vec::new(),
        };
        let head = match http::read_head(&mut stream) {
            Ok(head) => head,
            Err(HeadError::Io(error)) => {
                if error.kind() == io::ErrorKind::TimedOut {
                    log::eprint(format_args!(
                        "the handshake with {peer} did not end within {} seconds",
                        HANDSHAKE_TIMEOUT.as_secs()
                    ));
                } else {
                    log::eprint(format_args!("the handshake with {peer} failed: {error}"));
                }
                return;
            }
            Err(HeadError::TooLarge) => {
                refuse(
                    &mut stream,
                    peer,
                    &format!("its head is longer than {MAX_HEAD} bytes or has too many headers"),
                    &Answer::error(
                        StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
                        "invalid_request_error",
                        "request_head_too_large",
                        "the request's head is too large",
                    ),
                );
                return;
            }
            Err(HeadError::Malformed(reason)) => {
                refuse(
                    &mut stream,
                    peer,
                    &format!("it is no HTTP request: {reason}"),
                    &Answer::error(
                        StatusCode::BAD_REQUEST,
                        "invalid_request_error",
                        "invalid_request",
                        "the gateway reads HTTP/1.1 requests only",
                    ),
                );
                return;
            }
        };
        if head.upgrade {
            stream.read_ahead = head.read;
            self.realtime(stream, peer);
        } else if let Some(answer) = self.request(&mut stream, peer, &head)
            && let Err(error) = http::write_answer(&mut stream, &answer)
        {
            log::eprint(format_args!("cannot answer {peer}: {error}"));
        }
    }

    /// The answer to a request that is not a WebSocket upgrade; `None` when it did not come whole.
    fn request(&self, stream: &mut DeadlineStream, peer: &str, head: &Head) -> Option<Answer> {
        let length = match head.body {
            BodyLength::Bytes(length) if length <= MAX_BODY => length,
            BodyLength::Bytes(length) => {
                log::eprint(format_args!(
                    "refused a request from {peer}: its body of {length} bytes is longer than {MAX_BODY}"
                ));
                return Some(Answer::error(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "invalid_request_error",
                    "request_too_large",
                    &format!("the gateway reads a body of at most {MAX_BODY} bytes"),
                ));
            }
            BodyLength::Unknown => {
                log::eprint(format_args!(
                    "refused a request from {peer}: its body has a transfer coding"
                ));
                return Some(Answer::error(
                    StatusCode::LENGTH_REQUIRED,
                    "invalid_request_error",
                    "length_required",
                    "the gateway reads a body with a Content-Length and no transfer coding",
                ));
            }
        };
        let body = match http::read_body(stream, head, length) {
            Ok(body) => body,
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {
                log::eprint(format_args!(
                    "the request from {peer} did not end within {} seconds",
                    HANDSHAKE_TIMEOUT.as_secs()
                ));
                return None;
            }
            Err(error) => {
                log::eprint(format_args!("the request from {peer} broke: {error}"));
                return None;
            }
        };
        if head.method != "POST" || head.path != CHAT_COMPLETIONS_PATH {
            let reason = format!("the gateway serves no {} {}", head.method, head.path);
            log::eprint(format_args!("refused a request from {peer}: {reason}"));
            return Some(Answer::error(
                StatusCode::NOT_FOUND,
                "invalid_request_error",
                "unknown_url",
                &format!(
                    "{reason}: it serves POST {CHAT_COMPLETIONS_PATH} and a WebSocket at {REALTIME_PATH}"
                ),
            ));
        }
        if !head
            .authorization
            .as_deref()
            .is_some_and(|value| self.key.authorizes(value))
        {
            log::eprint(format_args!(
                "refused a request from {peer}: it carries no valid gateway key"
            ));
            return Some(Answer::error(
                StatusCode::UNAUTHORIZED,
                "invalid_request_error",
                "invalid_api_key",
                "the request carries no valid gateway key",
            ));
        }
        Some(self.dictate.answer(&body, peer))
    }

    fn realtime(&self, stream: DeadlineStream, peer: &str) {
        let Some(mut socket) = self.handshake(stream, peer) else {
            return;
        };
        thread::scope(|scope| {
            let (jobs, queued) = mpsc::channel::<(String, Recording)>();
            let (outgoing, incoming) = mpsc::channel();
            let worker = thread::Builder::new().spawn_scoped(scope, {
                let outgoing = outgoing.clone();
                move || {
                    for (item_id, recording) in queued {
                        let result = self.final_text(recording);
                        let _ = outgoing.send(Outgoing::Final { item_id, result });
                    }
                }
            });
            if let Err(error) = worker {
                log::eprint(format_args!("cannot serve {peer}: {error}"));
                return;
            }
            let mut live = self.live_server.as_deref().and_then(|live_server| {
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
                    Ok(_) => Some(Live::new(items, outgoing.clone())),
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

    fn handshake(&self, stream: DeadlineStream, peer: &str) -> Option<WebSocket<DeadlineStream>> {
        let handshake = Handshake {
            gateway: self,
            peer,
        };
        let mut socket = match tungstenite::accept_hdr(stream, handshake) {
            Ok(socket) => socket,
            Err(HandshakeError::Failure(tungstenite::Error::Http(_))) => return None,
            Err(HandshakeError::Failure(tungstenite::Error::Io(error)))
                if error.kind() == io::ErrorKind::TimedOut =>
            {
                log::eprint(format_args!(
                    "the handshake with {peer} did not end within {} seconds",
                    HANDSHAKE_TIMEOUT.as_secs()
                ));
                return None;
            }
            Err(error) => {
                log::eprint(format_args!("the handshake with {peer} failed: {error}"));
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

    fn refusal(&self, request: &Request) -> Option<(StatusCode, &'static str)> {
        if request.uri().path() != REALTIME_PATH {
            return Some((
                StatusCode::NOT_FOUND,
                "the gateway serves only /v1/realtime",
            ));
        }
        let authorized = request
            .headers()
            .get("authorization")
            .is_some_and(|value| self.key.authorizes(value.as_bytes()));
        (!authorized).then_some((
            StatusCode::UNAUTHORIZED,
            "the request carries no valid gateway key",
        ))
    }

    fn final_text(&self, recording: Recording) -> Result<String, NotTranscribed> {
        match self.speech_detector.trimmed(recording) {
            Some(speech) => self.final_server.transcribe(&speech),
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

struct Handshake<'a> {
    gateway: &'a Gateway,
    peer: &'a str,
}

impl Callback for Handshake<'_> {
    fn on_request(self, request: &Request, response: Response) -> Result<Response, ErrorResponse> {
        let Some((status, reason)) = self.gateway.refusal(request) else {
            return Ok(response);
        };
        log::eprint(format_args!(
            "refused a connection from {}: {reason}",
            self.peer
        ));
        let mut refusal = ErrorResponse::new(Some(reason.to_owned()));
        *refusal.status_mut() = status;
        Err(refusal)
    }
}

fn refuse(stream: &mut DeadlineStream, peer: &str, reason: &str, answer: &Answer) {
    log::eprint(format_args!("refused a request from {peer}: {reason}"));
    if let Err(error) = http::write_answer(stream, answer) {
        log::eprint(format_args!("cannot answer {peer}: {error}"));
    }
}

fn talk(
    socket: &mut WebSocket<DeadlineStream>,
    peer: &str,
    mut realtime: Realtime,
    live: &mut Option<Live>,
    jobs: &Sender<(String, Recording)>,
    incoming: &Receiver<Outgoing>,
    pending: &mut usize,
) -> Result<(), tungstenite::Error> {
    loop {
        while let Ok(outgoing) = incoming.try_recv() {
            let event = match outgoing {
                Outgoing::Delta { item_id, delta } => realtime.delta(item_id, delta),
                Outgoing::Final { item_id, result } => {
                    *pending -= 1;
                    match result {
                        Ok(text) => realtime.completed(item_id, text),
                        Err(failure) => {
                            log::eprint(format_args!("no final text for {peer}: {failure}"));
                            realtime.error(
                                "server_error",
                                "final_text_failed",
                                "the final text failed; the gateway's log says why".to_owned(),
                            )
                        }
                    }
                }
            };
            send(socket, &event)?;
        }
        match socket.read() {
            Ok(Message::Text(text)) => match received(&mut realtime, live, &text) {
                Action::Answer(event) => send(socket, &event)?,
                Action::Refuse { event, reason } => {
                    log::eprint(format_args!("refused an event from {peer}: {reason}"));
                    send(socket, &event)?;
                }
                Action::Transcribe { item_id, recording } => {
                    if jobs.send((item_id, recording)).is_ok() {
                        *pending += 1;
                    }
                }
                Action::None => {}
            },
            Ok(Message::Binary(_)) => {
                let event = realtime.error(
                    "invalid_request_error",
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

/// Reads one event and hands the audio it brought to the live server; an item ends there before
/// its commit goes to the final server, so that no delta follows its `completed`.
fn received(realtime: &mut Realtime, live: &mut Option<Live>, text: &str) -> Action {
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
    use std::time::Duration;

    use data_encoding::BASE64;
    use serde_json::json;

    use super::live::{Live, LiveItem, Outgoing};
    use super::realtime::{Action, Realtime, ServerEvent};
    use super::received;
    use crate::session::{LiveRecording, LiveText};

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
    fn a_commit_ends_its_items_live_text_before_it_goes_to_the_final_server() {
        let (items, queued) = mpsc::channel::<Arc<LiveItem>>();
        let (outgoing, _incoming) = mpsc::channel();
        let mut live = Some(Live::new(items, outgoing));
        let mut realtime = Realtime::new(Duration::from_mins(15));
        let audio =
            json!({"type": "input_audio_buffer.append", "audio": BASE64.encode(&[0; 4800])});
        received(&mut realtime, &mut live, &audio.to_string());
        let item = queued.try_recv().unwrap();
        assert!(
            item.recorded(0).is_some(),
            "the item is open while its audio comes"
        );

        let action = received(
            &mut realtime,
            &mut live,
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
        received(&mut realtime, &mut live, &append(14_400));
        queued.try_recv().unwrap().show(&agreed("eins"));
        let refused = received(&mut realtime, &mut live, &append(14_400));
        assert!(matches!(refused, Action::Refuse { .. }), "{refused:?}");
        let commit = r#"{"type":"input_audio_buffer.commit"}"#;
        assert_eq!(received(&mut realtime, &mut live, commit), Action::None);

        received(&mut realtime, &mut live, &append(2400));
        queued.try_recv().unwrap().show(&agreed("zwei"));
        let Action::Transcribe { item_id, .. } = received(&mut realtime, &mut live, commit) else {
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
