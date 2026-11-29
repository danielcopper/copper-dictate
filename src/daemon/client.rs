use std::io::{self, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::daemon::protocol::{ReadError, Reply, Request, read_message, write_message};
use crate::log;
use crate::platform;

#[derive(Debug, Error)]
enum ClientError {
    #[error(
        "the daemon is not running (no daemon listens at {0}); start it with `systemctl --user start \
         {unit}` if `copper-dictate install-desktop` set it up, or with `copper-dictate daemon`",
        unit = platform::UNIT
    )]
    NotRunning(PathBuf),
    #[error("the daemon closed the connection without an answer; is it still running?")]
    NoAnswer,
    #[error("talking to the daemon failed: {0}")]
    Io(#[from] io::Error),
    #[error("the daemon's answer is not understood: {0}")]
    Answer(#[from] serde_json::Error),
}

/// False on any failure, the daemon's or its own.
pub(crate) fn run(
    socket: &Path,
    request: &Request,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> bool {
    match send(socket, request) {
        Ok(Reply::Text { text, glitches }) => match writeln!(out, "{text}") {
            Ok(()) => {
                warn_of_glitches(glitches, err);
                true
            }
            Err(error) => {
                let _ = log::write(err, format_args!("cannot print the final text: {error}"));
                false
            }
        },
        Ok(Reply::Recording) => {
            let _ = log::write(err, "recording; toggle again to stop");
            true
        }
        Ok(Reply::Cancelled { message }) => {
            let _ = log::write(err, message);
            true
        }
        Ok(Reply::Error { message }) => {
            let _ = log::write(err, message);
            false
        }
        Err(error) => {
            let _ = log::write(err, error);
            false
        }
    }
}

pub(crate) fn listens(socket: &Path) -> bool {
    connect(socket).is_ok()
}

fn warn_of_glitches(glitches: u32, err: &mut dyn Write) {
    let times = match glitches {
        0 => return,
        1 => "once".to_owned(),
        n => format!("{n} times"),
    };
    let _ = log::write(
        err,
        format_args!(
            "warning: the microphone glitched {times} during the recording; parts of the audio may be missing"
        ),
    );
}

fn connect(socket: &Path) -> Result<UnixStream, ClientError> {
    UnixStream::connect(socket).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => {
            ClientError::NotRunning(socket.to_owned())
        }
        _ => ClientError::Io(error),
    })
}

fn send(socket: &Path, request: &Request) -> Result<Reply, ClientError> {
    let stream = connect(socket)?;
    write_message(&stream, request)?;
    match read_message(&mut BufReader::new(&stream)) {
        Ok(Some(reply)) => Ok(reply),
        Ok(None) => Err(ClientError::NoAnswer),
        Err(ReadError::Io(error)) => Err(ClientError::Io(error)),
        Err(ReadError::Json(error)) => Err(ClientError::Answer(error)),
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;
    use std::path::PathBuf;
    use std::thread;

    use super::{listens, run};
    use crate::daemon::protocol::Request;
    use crate::test_support::TempDir;

    fn daemon_answering(answer: &'static [u8]) -> (TempDir, PathBuf) {
        let runtime_dir = TempDir::new();
        let socket = runtime_dir.path().join("daemon.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            BufReader::new(&stream)
                .read_line(&mut String::new())
                .unwrap();
            stream.write_all(answer).unwrap();
        });
        (runtime_dir, socket)
    }

    struct BrokenOutput;

    impl Write for BrokenOutput {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::from(io::ErrorKind::BrokenPipe))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn a_daemon_that_closes_without_an_answer_is_named() {
        let (_runtime_dir, socket) = daemon_answering(b"");
        let mut err = Vec::new();

        assert!(!run(&socket, &Request::Toggle, &mut Vec::new(), &mut err));

        assert_eq!(
            String::from_utf8(err).unwrap(),
            "copper-dictate: the daemon closed the connection without an answer; is it still running?\n"
        );
    }

    #[test]
    fn an_answer_that_is_no_reply_is_reported() {
        let (_runtime_dir, socket) = daemon_answering(b"not json\n");
        let mut err = Vec::new();

        assert!(!run(&socket, &Request::Toggle, &mut Vec::new(), &mut err));

        let err = String::from_utf8(err).unwrap();
        assert!(
            err.starts_with("copper-dictate: the daemon's answer is not understood: "),
            "{err}"
        );
    }

    #[test]
    fn a_cancelled_reply_is_reported_on_stderr_and_succeeds() {
        let (_runtime_dir, socket) =
            daemon_answering(b"{\"event\":\"cancelled\",\"message\":\"discarded\"}\n");
        let mut out = Vec::new();
        let mut err = Vec::new();

        assert!(run(&socket, &Request::Cancel, &mut out, &mut err));

        assert_eq!(out, b"");
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "copper-dictate: discarded\n"
        );
    }

    #[test]
    fn a_final_text_that_cannot_be_printed_is_reported() {
        let (_runtime_dir, socket) = daemon_answering(b"{\"event\":\"text\",\"text\":\"hi\"}\n");
        let mut err = Vec::new();

        assert!(!run(&socket, &Request::Toggle, &mut BrokenOutput, &mut err));

        let err = String::from_utf8(err).unwrap();
        assert!(
            err.starts_with("copper-dictate: cannot print the final text: "),
            "{err}"
        );
    }

    #[test]
    fn without_a_daemon_it_fails_and_says_how_to_start_one() {
        let runtime_dir = TempDir::new();
        let socket = runtime_dir.path().join("daemon.sock");
        let mut out = Vec::new();
        let mut err = Vec::new();

        let succeeded = run(&socket, &Request::Toggle, &mut out, &mut err);

        assert!(!succeeded);
        assert_eq!(out, b"");
        assert_eq!(
            String::from_utf8(err).unwrap(),
            format!(
                "copper-dictate: the daemon is not running (no daemon listens at {}); start it with \
                 `systemctl --user start copper-dictate.service` if `copper-dictate install-desktop` \
                 set it up, or with `copper-dictate daemon`\n",
                socket.display()
            )
        );
    }

    #[test]
    fn a_daemon_listens_only_where_a_socket_is_bound() {
        let runtime_dir = TempDir::new();
        let socket = runtime_dir.path().join("daemon.sock");
        assert!(!listens(&socket));

        let listener = UnixListener::bind(&socket).unwrap();
        assert!(listens(&socket));

        drop(listener);
        assert!(!listens(&socket));
    }

    #[test]
    fn a_socket_nobody_listens_at_counts_as_no_daemon() {
        let runtime_dir = TempDir::new();
        let socket = runtime_dir.path().join("daemon.sock");
        drop(UnixListener::bind(&socket).unwrap());
        let mut err = Vec::new();

        assert!(!run(&socket, &Request::Toggle, &mut Vec::new(), &mut err));
        assert!(
            String::from_utf8(err)
                .unwrap()
                .contains("the daemon is not running")
        );
    }
}
