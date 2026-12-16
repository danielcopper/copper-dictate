use std::io::{self, Read, Write};

use serde::Serialize;
use tungstenite::http::StatusCode;

use super::dictate::ChatCompletion;

pub(super) const MAX_HEAD: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
/// A rewording request of a long dictation is a few tens of kilobytes.
pub(super) const MAX_BODY: usize = 1024 * 1024;
const READ_SIZE: usize = 4096;

pub(super) struct Head {
    pub(super) method: String,
    /// Without the query.
    pub(super) path: String,
    pub(super) upgrade: bool,
    pub(super) authorization: Option<Vec<u8>>,
    pub(super) body: BodyLength,
    /// Every byte read so far: the head, and whatever came after it.
    pub(super) read: Vec<u8>,
    pub(super) body_start: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BodyLength {
    Bytes(usize),
    /// A body whose end only its transfer coding shows.
    Unknown,
}

#[derive(Debug)]
pub(super) enum HeadError {
    Io(io::Error),
    TooLarge,
    Malformed(String),
}

pub(super) fn read_head(stream: &mut impl Read) -> Result<Head, HeadError> {
    let mut read = Vec::new();
    loop {
        let mut chunk = [0; READ_SIZE];
        let count = stream.read(&mut chunk).map_err(HeadError::Io)?;
        if count == 0 {
            return Err(HeadError::Io(io::ErrorKind::UnexpectedEof.into()));
        }
        read.extend_from_slice(&chunk[..count]);
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut request = httparse::Request::new(&mut headers);
        match request.parse(&read) {
            Ok(httparse::Status::Complete(body_start)) => {
                let head = parsed(&request, body_start)?;
                return Ok(Head { read, ..head });
            }
            Ok(httparse::Status::Partial) if read.len() < MAX_HEAD => {}
            Ok(httparse::Status::Partial) | Err(httparse::Error::TooManyHeaders) => {
                return Err(HeadError::TooLarge);
            }
            Err(error) => return Err(HeadError::Malformed(error.to_string())),
        }
    }
}

fn parsed(request: &httparse::Request<'_, '_>, body_start: usize) -> Result<Head, HeadError> {
    if body_start > MAX_HEAD {
        return Err(HeadError::TooLarge);
    }
    let header = |name: &str| {
        request
            .headers
            .iter()
            .find(|header| header.name.eq_ignore_ascii_case(name))
            .map(|header| header.value)
    };
    let body = if header("transfer-encoding").is_some() {
        BodyLength::Unknown
    } else {
        match header("content-length") {
            None => BodyLength::Bytes(0),
            Some(value) => BodyLength::Bytes(
                std::str::from_utf8(value)
                    .ok()
                    .and_then(|value| value.trim().parse().ok())
                    .ok_or_else(|| HeadError::Malformed("an invalid Content-Length".to_owned()))?,
            ),
        }
    };
    let path = request.path.unwrap_or_default();
    Ok(Head {
        method: request.method.unwrap_or_default().to_owned(),
        path: path.split('?').next().unwrap_or_default().to_owned(),
        upgrade: header("upgrade").is_some_and(|value| {
            value
                .split(|byte| *byte == b',')
                .any(|protocol| protocol.trim_ascii().eq_ignore_ascii_case(b"websocket"))
        }),
        authorization: header("authorization").map(<[u8]>::to_vec),
        body,
        read: Vec::new(),
        body_start,
    })
}

/// The body of `length` bytes after `head`; the bytes a client sent beyond it are dropped.
pub(super) fn read_body(stream: &mut impl Read, head: &Head, length: usize) -> io::Result<Vec<u8>> {
    let mut body = head.read[head.body_start..].to_vec();
    body.truncate(length);
    let start = body.len();
    body.resize(length, 0);
    stream.read_exact(&mut body[start..])?;
    Ok(body)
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

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub(super) enum Body {
    Completion(ChatCompletion),
    Error { error: ErrorBody },
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Answer {
    pub(super) status: StatusCode,
    pub(super) body: Body,
}

impl Answer {
    pub(super) fn ok(completion: ChatCompletion) -> Self {
        Self {
            status: StatusCode::OK,
            body: Body::Completion(completion),
        }
    }

    pub(super) fn error(
        status: StatusCode,
        kind: ErrorType,
        code: &'static str,
        message: String,
    ) -> Self {
        Self {
            status,
            body: Body::Error {
                error: ErrorBody {
                    kind,
                    code,
                    message,
                },
            },
        }
    }
}

pub(super) fn write_answer(stream: &mut impl Write, answer: &Answer) -> io::Result<()> {
    let body = serde_json::to_string(&answer.body).map_err(io::Error::other)?;
    write!(
        stream,
        "HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        answer.status,
        body.len()
    )?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{BodyLength, HeadError, MAX_HEAD, read_body, read_head};

    #[test]
    fn a_head_names_its_method_path_upgrade_key_and_body_length() {
        let request =
            b"POST /v1/chat/completions?x=1 HTTP/1.1\r\nHost: gw\r\nAuthorization: Bearer k\r\n\
                        Content-Length: 5\r\n\r\nhello";

        let head = read_head(&mut Cursor::new(&request[..])).unwrap();

        assert_eq!(head.method, "POST");
        assert_eq!(head.path, "/v1/chat/completions");
        assert!(!head.upgrade);
        assert_eq!(head.authorization.as_deref(), Some(&b"Bearer k"[..]));
        assert_eq!(head.body, BodyLength::Bytes(5));
        assert_eq!(head.read, request);
        assert_eq!(
            read_body(&mut Cursor::new(&b""[..]), &head, 5).unwrap(),
            b"hello"
        );
    }

    #[test]
    fn an_upgrade_names_websocket_among_its_protocols_in_any_case() {
        for (upgrade, websocket) in [
            ("websocket", true),
            ("h2c, WebSocket", true),
            ("h2c", false),
        ] {
            let request = format!("GET /v1/realtime HTTP/1.1\r\nUpgrade: {upgrade}\r\n\r\n");

            let head = read_head(&mut Cursor::new(request.as_bytes())).unwrap();

            assert_eq!(head.upgrade, websocket, "{upgrade}");
        }
    }

    #[test]
    fn a_body_with_a_transfer_coding_has_an_unknown_length() {
        let request = b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 3\r\n\r\n";

        let head = read_head(&mut Cursor::new(&request[..])).unwrap();

        assert_eq!(head.body, BodyLength::Unknown);
    }

    #[test]
    fn the_rest_of_a_body_is_read_from_the_stream_and_bytes_past_it_are_dropped() {
        let head = read_head(&mut Cursor::new(
            &b"POST / HTTP/1.1\r\nContent-Length: 6\r\n\r\nhel"[..],
        ))
        .unwrap();

        assert_eq!(
            read_body(&mut Cursor::new(&b"lo!extra"[..]), &head, 6).unwrap(),
            b"hello!"
        );
        let short = read_head(&mut Cursor::new(
            &b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\nhello"[..],
        ))
        .unwrap();
        assert_eq!(
            read_body(&mut Cursor::new(&b""[..]), &short, 2).unwrap(),
            b"he"
        );
    }

    #[test]
    fn a_head_past_the_bound_or_with_too_many_headers_is_too_large() {
        let long = format!("GET / HTTP/1.1\r\nX-Long: {}\r\n\r\n", "a".repeat(MAX_HEAD));
        let many = format!("GET / HTTP/1.1\r\n{}\r\n", "X-Many: a\r\n".repeat(65));

        for request in [long, many] {
            assert!(
                matches!(
                    read_head(&mut Cursor::new(request.as_bytes())),
                    Err(HeadError::TooLarge)
                ),
                "{}",
                &request[..40]
            );
        }
    }

    #[test]
    fn a_head_that_is_not_http_or_has_an_invalid_length_is_malformed() {
        for request in [
            &b"\x16\x03\x01 TLS\r\n\r\n"[..],
            b"POST / HTTP/1.1\r\nContent-Length: five\r\n\r\n",
        ] {
            assert!(
                matches!(
                    read_head(&mut Cursor::new(request)),
                    Err(HeadError::Malformed(_))
                ),
                "{}",
                String::from_utf8_lossy(request)
            );
        }
    }

    #[test]
    fn a_stream_that_ends_before_its_head_is_an_io_error() {
        assert!(matches!(
            read_head(&mut Cursor::new(&b"GET / HTTP/1.1\r\n"[..])),
            Err(HeadError::Io(_))
        ));
    }
}
