pub(crate) mod client;
pub(crate) mod overlay;
pub(crate) mod protocol;

use std::fs;
use std::io::{self, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::Receiver;
use std::thread;
use std::time::Duration;

use thiserror::Error;

use crate::daemon::protocol::{ReadError, Reply, Request, read_message, write_message};
use crate::log;
use crate::session::{
    Busy, Cancelled, Failure, NoText, Outcome, Refusal, RetryBy, ServerFailure, Session, Transcript,
};
use crate::xdg;

const ACCEPT_RETRY: Duration = Duration::from_millis(100);

#[derive(Debug, Error)]
pub(crate) enum BindError {
    #[error("a daemon is already running at {0}")]
    AlreadyRunning(PathBuf),
    #[error("cannot listen at {path}: {source}")]
    Io { path: PathBuf, source: io::Error },
}

pub(crate) fn bind(socket: &Path) -> Result<UnixListener, BindError> {
    let io_error = |source| BindError::Io {
        path: socket.to_owned(),
        source,
    };
    if let Some(dir) = socket.parent() {
        xdg::create_private_dir(dir).map_err(io_error)?;
    }
    match UnixListener::bind(socket) {
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
            if protocol::listens(socket) {
                return Err(BindError::AlreadyRunning(socket.to_owned()));
            }
            fs::remove_file(socket).map_err(io_error)?;
            UnixListener::bind(socket).map_err(io_error)
        }
        result => result.map_err(io_error),
    }
}

pub(crate) fn serve(listener: &UnixListener, session: &Arc<Session>) {
    serve_connections(listener.incoming(), session);
}

fn serve_connections(
    connections: impl IntoIterator<Item = io::Result<UnixStream>>,
    session: &Arc<Session>,
) {
    for connection in connections {
        match connection {
            Ok(connection) => {
                let session = Arc::clone(session);
                thread::spawn(move || {
                    if let Err(error) = handle(&connection, &session) {
                        log::eprint(format_args!("a client's connection failed: {error}"));
                    }
                });
            }
            Err(error) => {
                log::eprint(format_args!("cannot accept a client's connection: {error}"));
                // Errors such as running out of file descriptors last a while; the pause keeps
                // the loop from spinning through them.
                thread::sleep(ACCEPT_RETRY);
            }
        }
    }
}

fn handle(connection: &UnixStream, session: &Arc<Session>) -> io::Result<()> {
    let (request, outcome) = match read_message::<Request>(&mut BufReader::new(connection)) {
        Ok(None) => return Ok(()),
        Ok(Some(Request::Toggle)) => (Request::Toggle, session.toggle()),
        Ok(Some(Request::Retry)) => (Request::Retry, session.retry(RetryBy::Command)),
        Ok(Some(Request::Cancel)) => {
            return write_message(connection, &cancel_reply(session.cancel()));
        }
        Err(ReadError::Io(error)) => return Err(error),
        Err(ReadError::Json(error)) => {
            return write_message(
                connection,
                &Reply::Error {
                    message: format!("not a request: {error}"),
                },
            );
        }
    };
    let Err(error) = write_message(connection, &reply(&outcome)) else {
        return Ok(());
    };
    let Outcome::Done(transcript) = outcome else {
        return Err(error);
    };
    log::eprint(went_away(&request, transcript, session));
    Ok(())
}

/// Holds the transcript of a toggle whose client went away for the next toggle; what the log
/// says about it.
fn went_away(request: &Request, transcript: Transcript, session: &Session) -> String {
    if *request == Request::Retry {
        return match transcript {
            Ok(_) => {
                "the retry went away before its final text arrived, so the text is not printed"
                    .to_owned()
            }
            Err(no_text) => format!(
                "the retry went away before its failure arrived: {}",
                no_text_message(&no_text)
            ),
        };
    }
    if session.keep(transcript) {
        "the toggle went away before its final text or failure arrived; the next toggle takes it and prints it unless run with --no-print".to_owned()
    } else {
        "the toggle went away before its final text or failure arrived, and a new dictation has begun; it is lost".to_owned()
    }
}

pub(crate) fn serve_retries(retries: &Receiver<()>, session: &Arc<Session>, out: &mut dyn Write) {
    for () in retries {
        if let Some(logged) = logged_after_an_action_retry(session.retry(RetryBy::Notification)) {
            let _ = log::write(out, format_args!("the notification's retry {logged}"));
        }
    }
}

fn logged_after_an_action_retry(outcome: Outcome) -> Option<String> {
    Some(match outcome {
        Outcome::NothingToRetry => "found no recording kept".to_owned(),
        Outcome::NoFinalServer => "found no final server to send the recording to".to_owned(),
        Outcome::KeptUnreadable(reason) => format!("found no recording it can send: {reason}"),
        Outcome::NotCopied { reason, kept } => format!(
            "could not put its final text on the clipboard: {reason}; {}",
            if kept {
                "its recording is kept"
            } else {
                "its recording is no longer kept, so the text is lost"
            }
        ),
        _ => return None,
    })
}

fn reply(outcome: &Outcome) -> Reply {
    let message = match outcome {
        Outcome::Started => return Reply::Recording,
        Outcome::Done(Ok(final_text)) => {
            return Reply::Text {
                text: final_text.text.clone(),
                glitches: final_text.glitches,
            };
        }
        Outcome::Done(Err(no_text)) => no_text_message(no_text),
        Outcome::Refused(refusal) => refusal_message(refusal),
        Outcome::Cancelled => {
            "the dictation was cancelled, so its final text is discarded".to_owned()
        }
        Outcome::NothingToRetry => "nothing to retry: no recording is kept".to_owned(),
        Outcome::NoFinalServer => {
            "nothing to retry: no final server is configured to send the recording to".to_owned()
        }
        Outcome::KeptUnreadable(reason) => reason.clone(),
        Outcome::NotCopied { reason, .. } => {
            format!("the final text could not be put on the clipboard: {reason}")
        }
    };
    Reply::Error { message }
}

fn refusal_message(refusal: &Refusal) -> String {
    match refusal {
        Refusal::Busy(Busy::Transcribing) => "a transcription is already in progress".to_owned(),
        Refusal::Busy(Busy::Recording) => {
            "a recording is in progress; stop or cancel it first".to_owned()
        }
        Refusal::CannotStart(reason) => format!("cannot start the recording: {reason}"),
    }
}

fn no_text_message(no_text: &NoText) -> String {
    match no_text {
        NoText::NoSpeech => "no speech was heard, so nothing was sent".to_owned(),
        NoText::Failed(Failure::Recording(reason)) => format!("the recording failed: {reason}"),
        NoText::Failed(Failure::NoAudio) => {
            "the microphone delivered no audio, so nothing was sent".to_owned()
        }
        NoText::Failed(Failure::NoLiveText(None)) => {
            "the live server gave no text, so nothing was inserted".to_owned()
        }
        NoText::Failed(Failure::NoLiveText(Some(reason))) => {
            format!("the live server gave no text, so nothing was inserted: {reason}")
        }
        NoText::Failed(Failure::FinalServer { failure, .. }) => {
            format!(
                "the final server failed: {}",
                server_failure_message(failure)
            )
        }
    }
}

fn server_failure_message(failure: &ServerFailure) -> String {
    match failure {
        ServerFailure::Unreachable(reason) => reason.clone(),
        ServerFailure::Status { status, answer } => {
            format!("the final server answered {status}: {answer}")
        }
        ServerFailure::NoAnswer { seconds } => {
            format!("the final server did not answer within {seconds} seconds")
        }
        ServerFailure::NoText(reason) => {
            format!("the final server's answer holds no transcription: {reason}")
        }
    }
}

fn cancel_reply(cancelled: Option<Cancelled>) -> Reply {
    let message = match cancelled {
        Some(Cancelled::Recording) => "the recording is discarded",
        Some(Cancelled::FinalText) => {
            "the dictation is cancelled; its final text will not be inserted"
        }
        None => {
            return Reply::Error {
                message: "there is no dictation to cancel".to_owned(),
            };
        }
    };
    Reply::Cancelled {
        message: message.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, BufRead, BufReader, Read, Write};
    use std::net::Shutdown;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use super::{
        BindError, bind, logged_after_an_action_retry, reply, serve, serve_connections,
        serve_retries, went_away,
    };
    use crate::audio::kept::KeptFile;
    use crate::daemon::client;
    use crate::daemon::protocol::{Reply, Request, socket_path};
    use crate::servers::final_server::{HttpFinalServer, VocabularyPrompt};
    use crate::session::{
        Failure, FinalText, NoText, Outcome, Parts, Recording, Refusal, ServerFailure, Session,
    };
    use crate::test_support::{
        BrokenMicrophone, FakeFinalServer, FakeHttpServer, FakeInsertion, FakeKeptRecording,
        FakeMicrophone, TempDir, Watched, decode, final_server_config, parts, test_session,
        wait_until,
    };

    const NO_LIMIT: Duration = Duration::from_secs(3600);

    struct Daemon {
        runtime_dir: TempDir,
    }

    impl Daemon {
        fn start(session: Arc<Session>) -> Self {
            let runtime_dir = TempDir::new();
            let listener = bind(&socket_in(&runtime_dir)).unwrap();
            thread::spawn(move || serve(&listener, &session));
            Self { runtime_dir }
        }

        /// Runs `copper-dictate toggle` against this daemon: (succeeded, stdout, stderr).
        fn toggle(&self) -> (bool, String, String) {
            self.send(&Request::Toggle)
        }

        /// Runs `copper-dictate cancel` against this daemon: (succeeded, stdout, stderr).
        fn cancel(&self) -> (bool, String, String) {
            self.send(&Request::Cancel)
        }

        /// Runs `copper-dictate retry` against this daemon: (succeeded, stdout, stderr).
        fn retry(&self) -> (bool, String, String) {
            self.send(&Request::Retry)
        }

        fn send(&self, request: &Request) -> (bool, String, String) {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let succeeded = client::run(&socket_in(&self.runtime_dir), request, &mut out, &mut err);
            (
                succeeded,
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        }
    }

    fn socket_in(runtime_dir: &TempDir) -> PathBuf {
        let runtime_dir = runtime_dir.path().as_os_str().to_owned();
        socket_path(&|name: &str| (name == "XDG_RUNTIME_DIR").then(|| runtime_dir.clone())).unwrap()
    }

    fn http_final_server(url: &str) -> HttpFinalServer {
        HttpFinalServer::new(
            final_server_config(url, Some("sk-test")),
            VocabularyPrompt::new(&[]),
        )
    }

    fn toggle_and_go_away(session: &Arc<Session>) {
        go_away_after(b"{\"command\":\"toggle\"}\n", session);
    }

    fn go_away_after(request: &[u8], session: &Arc<Session>) {
        let (client, accepted) = UnixStream::pair().unwrap();
        (&client).write_all(request).unwrap();
        drop(client);
        let _ = super::handle(&accepted, session);
    }

    fn tone(seconds: usize) -> Vec<i16> {
        (0..seconds * 16_000)
            .map(|n| if n % 40 < 20 { 4000 } else { -4000 })
            .collect()
    }

    #[test]
    fn two_toggles_print_the_text_the_final_server_returned_for_the_audio() {
        let fake = FakeHttpServer::start(vec![(200, r#"{"text":"Hallo Welt"}"#.to_owned())]);
        let (microphone, events) = FakeMicrophone::new(tone(3));
        let daemon = Daemon::start(test_session(
            Box::new(microphone),
            Box::new(http_final_server(&fake.url)),
            NO_LIMIT,
        ));

        let (started, out, _) = daemon.toggle();
        assert!(started);
        assert_eq!(out, "");
        assert_eq!(events.try_recv(), Ok("start"));

        assert_eq!(
            daemon.toggle(),
            (true, "Hallo Welt\n".to_owned(), String::new())
        );
        let request = fake.requests.recv().unwrap();
        let file = request.multipart().pop().unwrap();
        assert_eq!(decode(&file.data).samples, tone(3));
    }

    #[test]
    fn a_ten_minute_recording_is_sent_whole_and_its_text_printed() {
        let fake = FakeHttpServer::start(vec![(200, r#"{"text":"ten minutes"}"#.to_owned())]);
        let (microphone, _events) = FakeMicrophone::new(tone(600));
        let daemon = Daemon::start(test_session(
            Box::new(microphone),
            Box::new(http_final_server(&fake.url)),
            Duration::from_mins(15),
        ));

        daemon.toggle();
        assert_eq!(
            daemon.toggle(),
            (true, "ten minutes\n".to_owned(), String::new())
        );

        let request = fake.requests.recv().unwrap();
        let samples = decode(&request.multipart().pop().unwrap().data).samples;
        assert_eq!(samples.len(), 600 * 16_000);
        assert!(samples == tone(600), "the samples arrive unchanged");
    }

    #[test]
    fn a_recording_that_reaches_the_limit_sends_nothing_until_the_next_toggle_prints_its_text() {
        let fake = FakeHttpServer::start(vec![(200, r#"{"text":"cut at the limit"}"#.to_owned())]);
        let (microphone, events) = FakeMicrophone::new(tone(1));
        let daemon = Daemon::start(test_session(
            Box::new(microphone),
            Box::new(http_final_server(&fake.url)),
            Duration::from_millis(200),
        ));

        daemon.toggle();
        assert_eq!(events.recv_timeout(Duration::from_secs(10)), Ok("start"));
        assert_eq!(events.recv_timeout(Duration::from_secs(10)), Ok("stop"));
        assert!(
            fake.requests
                .recv_timeout(Duration::from_millis(300))
                .is_err(),
            "nothing is sent at the limit"
        );

        assert_eq!(
            daemon.toggle(),
            (true, "cut at the limit\n".to_owned(), String::new())
        );
        let request = fake.requests.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(
            decode(&request.multipart().pop().unwrap().data).samples,
            tone(1)
        );
        assert!(
            events.try_recv().is_err(),
            "the toggle started no new recording"
        );
    }

    #[test]
    fn cancel_during_a_recording_discards_it_and_says_so() {
        let fake = FakeHttpServer::start(vec![(200, r#"{"text":"next"}"#.to_owned())]);
        let (microphone, events) = FakeMicrophone::new(tone(1));
        let daemon = Daemon::start(test_session(
            Box::new(microphone),
            Box::new(http_final_server(&fake.url)),
            NO_LIMIT,
        ));
        daemon.toggle();

        assert_eq!(
            daemon.cancel(),
            (
                true,
                String::new(),
                "copper-dictate: the recording is discarded\n".to_owned()
            )
        );

        assert_eq!(events.try_iter().collect::<Vec<_>>(), ["start", "stop"]);
        let (started, out, _) = daemon.toggle();
        assert!(
            started && out.is_empty(),
            "the next toggle starts a recording"
        );
        daemon.toggle();
        assert_eq!(
            fake.requests
                .recv_timeout(Duration::from_secs(10))
                .unwrap()
                .path,
            "/v1/audio/transcriptions"
        );
        assert!(
            fake.requests.try_recv().is_err(),
            "only the dictation after the cancel was sent"
        );
    }

    #[test]
    fn cancel_at_the_limit_discards_the_waiting_recording() {
        let (microphone, events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[]);
        let received = final_server.received.clone();
        let session = test_session(
            Box::new(microphone),
            Box::new(final_server),
            Duration::from_millis(50),
        );
        let daemon = Daemon::start(Arc::clone(&session));
        daemon.toggle();
        wait_until(|| session.waits_at_the_limit());

        assert_eq!(
            daemon.cancel(),
            (
                true,
                String::new(),
                "copper-dictate: the recording is discarded\n".to_owned()
            )
        );
        assert!(!daemon.cancel().0, "nothing is left to cancel");
        assert!(received.lock().unwrap().is_empty());
        assert_eq!(events.try_iter().collect::<Vec<_>>(), ["start", "stop"]);
    }

    #[test]
    fn cancel_during_the_transcription_withholds_its_text_from_the_stop_and_from_the_next_toggle() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let (final_server, release) = FakeFinalServer::answering(&[Ok("discarded")]).held();
        let received = final_server.received.clone();
        let session = test_session(Box::new(microphone), Box::new(final_server), NO_LIMIT);
        let daemon = Arc::new(Daemon::start(Arc::clone(&session)));
        daemon.toggle();
        let stopping = thread::spawn({
            let daemon = Arc::clone(&daemon);
            move || daemon.toggle()
        });
        wait_until(|| !received.lock().unwrap().is_empty());

        assert_eq!(
            daemon.cancel(),
            (
                true,
                String::new(),
                "copper-dictate: the dictation is cancelled; its final text will not be inserted\n"
                    .to_owned()
            )
        );
        release.send(()).unwrap();

        assert_eq!(
            stopping.join().unwrap(),
            (
                false,
                String::new(),
                "copper-dictate: the dictation was cancelled, so its final text is discarded\n"
                    .to_owned()
            )
        );
        assert!(!session.holds_a_transcript());
    }

    #[test]
    fn a_stop_whose_dictation_was_cancelled_is_not_kept_when_its_toggle_went_away() {
        let (microphone, events) = FakeMicrophone::new(vec![1]);
        let (final_server, release) = FakeFinalServer::answering(&[Ok("discarded")]).held();
        let received = final_server.received.clone();
        let session = test_session(Box::new(microphone), Box::new(final_server), NO_LIMIT);
        let daemon = Daemon::start(Arc::clone(&session));
        daemon.toggle();
        let gone = thread::spawn({
            let session = Arc::clone(&session);
            move || toggle_and_go_away(&session)
        });
        wait_until(|| !received.lock().unwrap().is_empty());
        daemon.cancel();

        release.send(()).unwrap();
        gone.join().unwrap();

        assert!(!session.holds_a_transcript());
        assert_eq!(
            daemon.toggle(),
            (
                true,
                String::new(),
                "copper-dictate: recording; toggle again to stop\n".to_owned()
            )
        );
        assert_eq!(
            events.try_iter().collect::<Vec<_>>(),
            ["start", "stop", "start"]
        );
    }

    #[test]
    fn cancel_with_no_dictation_fails_and_says_there_is_nothing_to_cancel() {
        let (microphone, events) = FakeMicrophone::new(vec![1]);
        let daemon = Daemon::start(test_session(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[])),
            NO_LIMIT,
        ));

        assert_eq!(
            daemon.cancel(),
            (
                false,
                String::new(),
                "copper-dictate: there is no dictation to cancel\n".to_owned()
            )
        );
        assert!(events.try_recv().is_err(), "no recording started");
    }

    #[test]
    fn a_failed_dictation_is_reported_on_stderr_and_fails() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let daemon = Daemon::start(test_session(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[Err("timed out")])),
            NO_LIMIT,
        ));

        daemon.toggle();
        let (succeeded, out, err) = daemon.toggle();

        assert!(!succeeded);
        assert_eq!(out, "");
        assert_eq!(err, "copper-dictate: the final server failed: timed out\n");
    }

    #[test]
    fn a_line_that_is_no_request_gets_an_error() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let daemon = Daemon::start(test_session(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[])),
            NO_LIMIT,
        ));
        let mut stream = UnixStream::connect(socket_in(&daemon.runtime_dir)).unwrap();

        stream.write_all(b"{\"command\":\"dance\"}\n").unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();

        assert!(
            line.starts_with(r#"{"event":"error","message":"not a request"#),
            "{line}"
        );
    }

    #[test]
    fn a_text_whose_toggle_went_away_is_printed_by_the_next_toggle() {
        let (microphone, events) = FakeMicrophone::new(vec![1]);
        let (final_server, release) = FakeFinalServer::answering(&[Ok("kept for later")]).held();
        let received = final_server.received.clone();
        let session = test_session(Box::new(microphone), Box::new(final_server), NO_LIMIT);
        let daemon = Daemon::start(Arc::clone(&session));
        daemon.toggle();
        let mut gone = UnixStream::connect(socket_in(&daemon.runtime_dir)).unwrap();
        gone.write_all(b"{\"command\":\"toggle\"}\n").unwrap();
        wait_until(|| !received.lock().unwrap().is_empty());

        drop(gone);
        release.send(()).unwrap();
        wait_until(|| session.holds_a_transcript());

        assert_eq!(
            daemon.toggle(),
            (true, "kept for later\n".to_owned(), String::new())
        );
        assert_eq!(events.try_iter().collect::<Vec<_>>(), ["start", "stop"]);
    }

    #[test]
    fn a_failure_whose_toggle_went_away_is_printed_by_the_next_toggle() {
        let (microphone, events) = FakeMicrophone::new(vec![1]);
        let session = test_session(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[Err("timed out")])),
            NO_LIMIT,
        );
        let daemon = Daemon::start(Arc::clone(&session));
        daemon.toggle();

        toggle_and_go_away(&session);

        assert_eq!(
            daemon.toggle(),
            (
                false,
                String::new(),
                "copper-dictate: the final server failed: timed out\n".to_owned()
            )
        );
        assert_eq!(events.try_iter().collect::<Vec<_>>(), ["start", "stop"]);
    }

    #[test]
    fn a_refusal_whose_toggle_went_away_is_never_kept() {
        let session = test_session(
            Box::new(BrokenMicrophone),
            Box::new(FakeFinalServer::answering(&[])),
            NO_LIMIT,
        );

        toggle_and_go_away(&session);

        assert_eq!(
            session.toggle(),
            Outcome::Refused(Refusal::CannotStart("no input device".to_owned())),
            "the next toggle tries to start a recording again"
        );
    }

    #[test]
    fn a_dictation_the_microphone_glitched_in_prints_its_text_and_warns_how_often() {
        let (microphone, _events) = FakeMicrophone::glitching(vec![1], 3);
        let daemon = Daemon::start(test_session(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[Ok("despite the glitches")])),
            NO_LIMIT,
        ));

        daemon.toggle();

        assert_eq!(
            daemon.toggle(),
            (
                true,
                "despite the glitches\n".to_owned(),
                "copper-dictate: warning: the microphone glitched 3 times during the recording; parts of the audio may be missing\n".to_owned()
            )
        );
    }

    #[test]
    fn the_glitch_warning_of_a_recording_stopped_at_the_limit_reaches_the_next_toggle() {
        let (microphone, _events) = FakeMicrophone::glitching(vec![1], 1);
        let session = test_session(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[Ok("cut at the limit")])),
            Duration::from_millis(50),
        );
        let daemon = Daemon::start(Arc::clone(&session));
        daemon.toggle();
        wait_until(|| session.waits_at_the_limit());

        assert_eq!(
            daemon.toggle(),
            (
                true,
                "cut at the limit\n".to_owned(),
                "copper-dictate: warning: the microphone glitched once during the recording; parts of the audio may be missing\n".to_owned()
            )
        );
    }

    #[test]
    fn the_glitch_warning_of_a_text_whose_toggle_went_away_reaches_the_next_toggle() {
        let (microphone, _events) = FakeMicrophone::glitching(vec![1], 2);
        let (final_server, release) = FakeFinalServer::answering(&[Ok("kept for later")]).held();
        let received = final_server.received.clone();
        let session = test_session(Box::new(microphone), Box::new(final_server), NO_LIMIT);
        let daemon = Daemon::start(Arc::clone(&session));
        daemon.toggle();
        let mut gone = UnixStream::connect(socket_in(&daemon.runtime_dir)).unwrap();
        gone.write_all(b"{\"command\":\"toggle\"}\n").unwrap();
        wait_until(|| !received.lock().unwrap().is_empty());

        drop(gone);
        release.send(()).unwrap();
        wait_until(|| session.holds_a_transcript());

        let (succeeded, out, err) = daemon.toggle();
        assert!(succeeded);
        assert_eq!(out, "kept for later\n");
        assert!(err.contains("the microphone glitched 2 times"), "{err}");
    }

    #[test]
    fn an_accept_error_does_not_end_the_daemon() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let session = test_session(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[])),
            NO_LIMIT,
        );
        let (client, accepted) = UnixStream::pair().unwrap();
        thread::spawn(move || {
            serve_connections(
                [
                    Err(io::Error::from(io::ErrorKind::ConnectionAborted)),
                    Ok(accepted),
                ],
                &session,
            );
        });

        (&client).write_all(b"{\"command\":\"toggle\"}\n").unwrap();
        let mut line = String::new();
        BufReader::new(&client).read_line(&mut line).unwrap();

        assert_eq!(line, "{\"event\":\"recording\"}\n");
    }

    #[test]
    fn a_connection_closed_without_a_request_gets_no_answer() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let daemon = Daemon::start(test_session(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[])),
            NO_LIMIT,
        ));
        let stream = UnixStream::connect(socket_in(&daemon.runtime_dir)).unwrap();

        stream.shutdown(Shutdown::Write).unwrap();
        let mut answer = String::new();
        (&stream).read_to_string(&mut answer).unwrap();

        assert_eq!(answer, "");
    }

    #[test]
    fn the_socket_directory_is_private() {
        let runtime_dir = TempDir::new();
        let socket = socket_in(&runtime_dir);

        let _listener = bind(&socket).unwrap();

        let mode = socket
            .parent()
            .unwrap()
            .metadata()
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn a_second_daemon_does_not_take_over_a_running_ones_socket() {
        let runtime_dir = TempDir::new();
        let socket = socket_in(&runtime_dir);
        let _running = bind(&socket).unwrap();

        assert!(matches!(bind(&socket), Err(BindError::AlreadyRunning(path)) if path == socket));
    }

    #[test]
    fn a_socket_left_behind_by_an_ended_daemon_is_taken_over() {
        let runtime_dir = TempDir::new();
        let socket = socket_in(&runtime_dir);
        drop(bind(&socket).unwrap());
        assert!(socket.exists());

        let _listener = bind(&socket).unwrap();

        assert!(UnixStream::connect(&socket).is_ok());
    }

    #[test]
    fn a_toggle_that_stops_a_recording_without_speech_says_no_speech_was_heard() {
        let (microphone, _events) = FakeMicrophone::new(vec![0; 16_000]);
        let final_server = FakeFinalServer::answering(&[]);
        let received = final_server.received.clone();
        let daemon = Daemon::start(test_session(
            Box::new(microphone),
            Box::new(final_server),
            NO_LIMIT,
        ));
        daemon.toggle();

        assert_eq!(
            daemon.toggle(),
            (
                false,
                String::new(),
                "copper-dictate: no speech was heard, so nothing was sent\n".to_owned()
            )
        );
        assert!(received.lock().unwrap().is_empty());
    }

    #[test]
    fn a_live_server_that_failed_and_gave_no_text_is_reported_with_its_failure() {
        assert_eq!(
            reply(&Outcome::Done(Err(NoText::Failed(Failure::NoLiveText(
                Some("it answered 500: down".to_owned())
            ))))),
            Reply::Error {
                message: "the live server gave no text, so nothing was inserted: it answered 500: \
                          down"
                    .to_owned()
            }
        );
    }

    #[test]
    fn retry_prints_and_inserts_the_final_text_of_the_kept_recording() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let final_server = FakeFinalServer::answering(&[Err("timed out"), Ok("back again")]);
        let kept = FakeKeptRecording::default();
        let watched = Watched::keeping(Box::new(microphone), Box::new(final_server), &kept);
        let daemon = Daemon::start(Arc::clone(&watched.session));
        daemon.toggle();
        assert!(!daemon.toggle().0);

        assert_eq!(
            daemon.retry(),
            (true, "back again\n".to_owned(), String::new())
        );

        assert_eq!(watched.inserted(), ["back again"]);
        assert_eq!(kept.current(), None);
    }

    #[test]
    fn retry_without_a_kept_recording_fails_and_says_there_is_nothing_to_retry() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let watched = Watched::keeping(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[])),
            &FakeKeptRecording::default(),
        );
        let daemon = Daemon::start(watched.session);

        assert_eq!(
            daemon.retry(),
            (
                false,
                String::new(),
                "copper-dictate: nothing to retry: no recording is kept\n".to_owned()
            )
        );
    }

    #[test]
    fn retry_without_a_final_server_fails_and_says_there_is_none_to_send_the_recording_to() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let watched = Watched::of(
            Parts {
                final_server: None,
                kept: Box::new(FakeKeptRecording::holding(Recording { samples: vec![1] })),
                ..parts(
                    Box::new(microphone),
                    Box::new(FakeFinalServer::answering(&[])),
                )
            },
            Vec::new(),
            NO_LIMIT,
        );
        let daemon = Daemon::start(watched.session);

        assert_eq!(
            daemon.retry(),
            (
                false,
                String::new(),
                "copper-dictate: nothing to retry: no final server is configured to send the recording to\n"
                    .to_owned()
            )
        );
    }

    #[test]
    fn retry_during_a_recording_fails_and_says_a_recording_is_in_progress() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let watched = Watched::keeping(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[])),
            &FakeKeptRecording::holding(Recording { samples: vec![1] }),
        );
        let daemon = Daemon::start(watched.session);
        daemon.toggle();

        assert_eq!(
            daemon.retry(),
            (
                false,
                String::new(),
                "copper-dictate: a recording is in progress; stop or cancel it first\n".to_owned()
            )
        );
    }

    #[test]
    fn a_retry_the_notification_asks_for_copies_the_final_text() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let watched = Watched::keeping(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[Ok("from the action")])),
            &FakeKeptRecording::holding(Recording { samples: vec![1] }),
        );
        let (retries, requested) = std::sync::mpsc::channel();
        thread::spawn({
            let session = Arc::clone(&watched.session);
            move || serve_retries(&requested, &session, &mut io::sink())
        });

        retries.send(()).unwrap();

        wait_until(|| !watched.copied().is_empty());
        assert_eq!(watched.copied(), ["from the action"]);
        assert_eq!(watched.inserted(), Vec::<String>::new());
        assert!(
            !watched.session.holds_a_transcript(),
            "nothing kept for a toggle"
        );
    }

    fn keeping_in(file: &std::path::Path, content: &str) -> Watched {
        std::fs::write(file, content).unwrap();
        let (microphone, _events) = FakeMicrophone::new(Vec::new());
        Watched::of(
            Parts {
                kept: Box::new(KeptFile::new(Some(file.to_owned()))),
                ..parts(
                    Box::new(microphone),
                    Box::new(FakeFinalServer::answering(&[])),
                )
            },
            Vec::new(),
            NO_LIMIT,
        )
    }

    #[test]
    fn retry_with_a_kept_recording_it_cannot_read_fails_and_names_the_file() {
        let dir = TempDir::new();
        let file = dir.path().join("failed-recording.wav");
        let daemon = Daemon::start(keeping_in(&file, "not audio").session);

        assert_eq!(
            daemon.retry(),
            (
                false,
                String::new(),
                format!(
                    "copper-dictate: the kept recording {} is not a recording copper-dictate wrote\n",
                    file.display()
                )
            )
        );
    }

    fn logged_by_an_action_retry(session: &Arc<Session>) -> String {
        let (retries, requested) = std::sync::mpsc::channel();
        retries.send(()).unwrap();
        drop(retries);
        let mut out = Vec::new();
        serve_retries(&requested, session, &mut out);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_retry_the_notification_asks_for_with_nothing_kept_says_so_in_the_log() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let watched = Watched::keeping(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[])),
            &FakeKeptRecording::default(),
        );

        assert_eq!(
            logged_by_an_action_retry(&watched.session),
            "copper-dictate: the notification's retry found no recording kept\n"
        );
    }

    #[test]
    fn a_retry_the_notification_asks_for_whose_text_cannot_be_copied_says_why_in_the_log() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let watched = Watched::keeping_inserting(
            FakeInsertion::not_copying(),
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[Ok("back")])),
            &FakeKeptRecording::holding(Recording { samples: vec![1] }),
        );

        assert_eq!(
            logged_by_an_action_retry(&watched.session),
            "copper-dictate: the notification's retry could not put its final text on the \
             clipboard: the clipboard is gone; its recording is kept\n"
        );
    }

    #[test]
    fn a_text_not_copied_whose_recording_is_no_longer_kept_is_logged_as_lost() {
        assert_eq!(
            logged_after_an_action_retry(Outcome::NotCopied {
                reason: "no seat".to_owned(),
                kept: false
            }),
            Some(
                "could not put its final text on the clipboard: no seat; its recording is no \
                 longer kept, so the text is lost"
                    .to_owned()
            )
        );
    }

    #[test]
    fn a_retry_the_notification_asks_for_with_an_unreadable_recording_says_why_in_the_log() {
        let dir = TempDir::new();
        let file = dir.path().join("failed-recording.wav");

        assert_eq!(
            logged_by_an_action_retry(&keeping_in(&file, "not audio").session),
            format!(
                "copper-dictate: the notification's retry found no recording it can send: the kept \
                 recording {} is not a recording copper-dictate wrote\n",
                file.display()
            )
        );
    }

    #[test]
    fn a_retry_whose_client_went_away_leaves_nothing_for_the_next_toggle() {
        let (microphone, events) = FakeMicrophone::new(vec![1]);
        let watched = Watched::keeping(
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[Ok("retried")])),
            &FakeKeptRecording::holding(Recording { samples: vec![7] }),
        );

        go_away_after(b"{\"command\":\"retry\"}\n", &watched.session);

        assert_eq!(watched.inserted(), ["retried"]);
        assert!(!watched.session.holds_a_transcript());
        assert_eq!(watched.session.toggle(), Outcome::Started);
        assert_eq!(events.try_recv(), Ok("start"));
    }

    #[test]
    fn the_log_says_a_retry_went_away_with_its_failure_and_holds_nothing() {
        let session = test_session(
            Box::new(FakeMicrophone::new(vec![1]).0),
            Box::new(FakeFinalServer::answering(&[])),
            NO_LIMIT,
        );
        let text = Ok(FinalText {
            text: "retried".to_owned(),
            glitches: 0,
            uncorrected: None,
            incomplete: None,
        });
        let failure = Err(NoText::Failed(Failure::FinalServer {
            failure: ServerFailure::Unreachable("still down".to_owned()),
            kept: Ok(()),
        }));

        assert_eq!(
            went_away(&Request::Retry, text, &session),
            "the retry went away before its final text arrived, so the text is not printed"
        );
        assert_eq!(
            went_away(&Request::Retry, failure, &session),
            "the retry went away before its failure arrived: the final server failed: still down"
        );
        assert!(!session.holds_a_transcript());
    }

    #[test]
    fn a_retry_the_notification_asks_for_whose_text_cannot_be_copied_keeps_the_recording() {
        let (microphone, _events) = FakeMicrophone::new(vec![1]);
        let kept = FakeKeptRecording::holding(Recording { samples: vec![7] });
        let watched = Watched::keeping_inserting(
            FakeInsertion::not_copying(),
            Box::new(microphone),
            Box::new(FakeFinalServer::answering(&[Ok("not copied")])),
            &kept,
        );

        logged_by_an_action_retry(&watched.session);

        assert_eq!(watched.inserted(), Vec::<String>::new());
        assert_eq!(kept.current(), Some(Recording { samples: vec![7] }));
    }
}
