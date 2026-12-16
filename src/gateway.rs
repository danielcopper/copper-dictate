pub(crate) mod config;
mod realtime;

use std::io;
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

use tungstenite::handshake::server::{Callback, ErrorResponse, Request, Response};
use tungstenite::http::StatusCode;
use tungstenite::{Message, WebSocket};

use crate::config::ApiKey;
use crate::log;
use crate::session::{FinalServer, NotTranscribed, Recording, SpeechDetector};

use self::realtime::{Action, Realtime, ServerEvent};

/// The path OpenAI's realtime API serves its WebSocket at.
const REALTIME_PATH: &str = "/v1/realtime";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a read waits for the client before the connection looks for a finished final text.
const POLL: Duration = Duration::from_millis(50);
const ACCEPT_RETRY: Duration = Duration::from_millis(100);

pub(crate) struct Gateway {
    key: ApiKey,
    final_server: Box<dyn FinalServer>,
    speech_detector: Box<dyn SpeechDetector>,
}

impl Gateway {
    pub(crate) fn new(
        key: ApiKey,
        final_server: Box<dyn FinalServer>,
        speech_detector: Box<dyn SpeechDetector>,
    ) -> Self {
        Self {
            key,
            final_server,
            speech_detector,
        }
    }

    pub(crate) fn serve(&self, listener: &TcpListener) {
        thread::scope(|scope| {
            for connection in listener.incoming() {
                match connection {
                    Ok(stream) => {
                        scope.spawn(move || self.connection(stream));
                    }
                    Err(error) => {
                        log::eprint(format_args!("cannot accept a connection: {error}"));
                        // Errors such as running out of file descriptors last a while; the pause
                        // keeps the loop from spinning through them.
                        thread::sleep(ACCEPT_RETRY);
                    }
                }
            }
        });
    }

    fn connection(&self, stream: TcpStream) {
        let peer = stream
            .peer_addr()
            .map_or_else(|_| "an unknown address".to_owned(), |peer| peer.to_string());
        if let Err(error) = stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT)) {
            log::eprint(format_args!("cannot serve {peer}: {error}"));
            return;
        }
        let accepted = tungstenite::accept_hdr(
            stream,
            Handshake {
                gateway: self,
                peer: &peer,
            },
        );
        let mut socket = match accepted {
            Ok(socket) => socket,
            Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(_))) => return,
            Err(error) => {
                log::eprint(format_args!("the handshake with {peer} failed: {error}"));
                return;
            }
        };
        if let Err(error) = socket.get_ref().set_read_timeout(Some(POLL)) {
            log::eprint(format_args!("cannot serve {peer}: {error}"));
            return;
        }
        thread::scope(|scope| {
            let (jobs, queued) = mpsc::channel::<(String, Recording)>();
            let (finished, results) = mpsc::channel();
            scope.spawn(move || {
                for (item_id, recording) in queued {
                    let _ = finished.send((item_id, self.final_text(recording)));
                }
            });
            if let Err(error) = talk(&mut socket, &peer, &jobs, &results) {
                log::eprint(format_args!("the connection with {peer} broke: {error}"));
            }
        });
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

fn talk(
    socket: &mut WebSocket<TcpStream>,
    peer: &str,
    jobs: &Sender<(String, Recording)>,
    results: &Receiver<(String, Result<String, NotTranscribed>)>,
) -> Result<(), tungstenite::Error> {
    let mut realtime = Realtime::new();
    loop {
        while let Ok((item_id, result)) = results.try_recv() {
            let event = match result {
                Ok(text) => realtime.completed(item_id, text),
                Err(failure) => {
                    log::eprint(format_args!(
                        "no final text for {peer}: {}",
                        not_transcribed(&failure)
                    ));
                    realtime.error(
                        "server_error",
                        "final_text_failed",
                        "the final text failed; the gateway's log says why".to_owned(),
                    )
                }
            };
            send(socket, &event)?;
        }
        match socket.read() {
            Ok(Message::Text(text)) => match realtime.receive(&text) {
                Action::Answer(event) => send(socket, &event)?,
                Action::Transcribe { item_id, recording } => {
                    let _ = jobs.send((item_id, recording));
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

fn send(socket: &mut WebSocket<TcpStream>, event: &ServerEvent) -> Result<(), tungstenite::Error> {
    let text = serde_json::to_string(event).map_err(io::Error::other)?;
    socket.send(Message::text(text))
}

fn not_transcribed(failure: &NotTranscribed) -> String {
    match failure {
        NotTranscribed::NotSent(reason) => {
            format!("the recording does not fit in a request: {reason}")
        }
        NotTranscribed::Server(failure) => format!("the final server failed: {failure}"),
    }
}
