use std::io::{self, Read, Write};

use serde::Serialize;
use tungstenite::http::StatusCode;

pub(super) const MAX_HEAD: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
/// A rewording request of a long dictation is a few tens of kilobytes.
pub(super) const MAX_BODY: usize = 1024 * 1024;
const READ_SIZE: usize = 4096;
/// A body's buffer grows from at most this as its bytes come, so a declared length alone reserves
/// no more.
const FIRST_BODY_CAPACITY: usize = 64 * 1024;

pub(super) struct Head {
    pub(super) method: String,
    /// Without the query.
    pub(super) path: String,
    pub(super) upgrade: bool,
    pub(super) authorization: Option<Vec<u8>>,
    pub(super) content_type: Option<Vec<u8>>,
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
        content_type: header("content-type").map(<[u8]>::to_vec),
        body,
        read: Vec::new(),
        body_start,
    })
}

/// The body of `length` bytes after `head`; the bytes a client sent beyond it are dropped.
pub(super) fn read_body(stream: &mut impl Read, head: &Head, length: usize) -> io::Result<Vec<u8>> {
    let read = &head.read[head.body_start..];
    let read = &read[..read.len().min(length)];
    let mut body = Vec::with_capacity(length.min(FIRST_BODY_CAPACITY).max(read.len()));
    body.extend_from_slice(read);
    let rest = u64::try_from(length - body.len()).unwrap_or(u64::MAX);
    stream.take(rest).read_to_end(&mut body)?;
    if body.len() < length {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(body)
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Answer<B> {
    pub(super) status: StatusCode,
    pub(super) body: B,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct FormField<'a> {
    pub(super) name: String,
    pub(super) value: &'a [u8],
}

/// The fields of a `multipart/form-data` body with `content_type`; the error says why the body is
/// no form.
pub(super) fn form_fields<'a>(
    content_type: &[u8],
    body: &'a [u8],
) -> Result<Vec<FormField<'a>>, &'static str> {
    let content_type =
        std::str::from_utf8(content_type).map_err(|_| "its Content-Type is no text")?;
    let (media_type, parameters) = content_type.split_once(';').unwrap_or((content_type, ""));
    if !media_type
        .trim()
        .eq_ignore_ascii_case("multipart/form-data")
    {
        return Err("its Content-Type is not multipart/form-data");
    }
    let boundary = parameter(parameters, "boundary")
        .filter(|boundary| !boundary.is_empty())
        .ok_or("its Content-Type names no boundary")?;
    let delimiter = [b"--", boundary.as_bytes()].concat();
    let next = [b"\r\n", &delimiter[..]].concat();
    let start = find(body, &delimiter).ok_or("it holds no boundary")?;
    let mut rest = &body[start + delimiter.len()..];
    let mut fields = Vec::new();
    while !rest.starts_with(b"--") {
        rest = rest
            .strip_prefix(b"\r\n")
            .ok_or("a boundary is not followed by a line break")?;
        let end = find(rest, &next).ok_or("a part has no boundary after it")?;
        let part = &rest[..end];
        let (head, value) = if let Some(value) = part.strip_prefix(b"\r\n") {
            (&b""[..], value)
        } else {
            let head_end = find(part, b"\r\n\r\n").ok_or("a part's headers do not end")?;
            (&part[..head_end], &part[head_end + 4..])
        };
        fields.push(FormField {
            name: field_name(head).ok_or("a part has no form-data name")?,
            value,
        });
        rest = &rest[end + next.len()..];
    }
    Ok(fields)
}

fn field_name(head: &[u8]) -> Option<String> {
    let head = std::str::from_utf8(head).ok()?;
    let disposition = head.split("\r\n").find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("content-disposition")
            .then_some(value)
    })?;
    let (kind, parameters) = disposition.split_once(';')?;
    if !kind.trim().eq_ignore_ascii_case("form-data") {
        return None;
    }
    parameter(parameters, "name")
}

/// The value of the parameter `wanted` among `parameters`, each `; name=value` or
/// `; name="value"`.
fn parameter(parameters: &str, wanted: &str) -> Option<String> {
    let mut rest = parameters;
    loop {
        rest = rest.trim_start_matches([';', ' ', '\t']);
        let (name, after) = rest.split_once('=')?;
        let (value, after) = if let Some(quoted) = after.strip_prefix('"') {
            let mut value = String::new();
            let mut characters = quoted.char_indices();
            let end = loop {
                match characters.next()? {
                    (_, '\\') => value.push(characters.next()?.1),
                    (index, '"') => break index + 1,
                    (_, character) => value.push(character),
                }
            };
            (value, &quoted[end..])
        } else {
            let end = after.find(';').unwrap_or(after.len());
            (after[..end].trim_end().to_owned(), &after[end..])
        };
        if name.trim().eq_ignore_ascii_case(wanted) {
            return Some(value);
        }
        rest = after;
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

pub(super) fn write_answer(
    stream: &mut impl Write,
    answer: &Answer<impl Serialize>,
) -> io::Result<()> {
    let body = serde_json::to_string(&answer.body).map_err(io::Error::other)?;
    write(stream, answer.status, "application/json", &body)
}

pub(super) fn write_text_answer(
    stream: &mut impl Write,
    answer: &Answer<String>,
) -> io::Result<()> {
    write(
        stream,
        answer.status,
        "text/plain; charset=utf-8",
        &answer.body,
    )
}

fn write(
    stream: &mut impl Write,
    status: StatusCode,
    content_type: &str,
    body: &str,
) -> io::Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{BodyLength, FormField, HeadError, MAX_HEAD, form_fields, read_body, read_head};

    fn field<'a>(name: &str, value: &'a [u8]) -> FormField<'a> {
        FormField {
            name: name.to_owned(),
            value,
        }
    }

    #[test]
    fn a_form_holds_its_fields_by_name_with_their_values_as_sent() {
        let body = b"preamble\r\n--b1\r\n\
                     Content-Disposition: form-data; name=\"file\"; filename=\"a;b.wav\"\r\n\
                     Content-Type: audio/wav\r\nContent-Length: 6\r\n\r\n\
                     RI\r\nFF\r\n--b1\r\n\
                     content-disposition: form-data; filename=x; name=model\r\n\r\n\
                     whisper-1\r\n--b1\r\n\
                     Content-Disposition: form-data; name=\"say \\\"hi\\\"\"\r\n\r\n\
                     \r\n--b1--\r\nepilogue";

        let fields = form_fields(b"multipart/form-data; charset=utf-8; boundary=\"b1\"", body);

        assert_eq!(
            fields,
            Ok(vec![
                field("file", b"RI\r\nFF"),
                field("model", b"whisper-1"),
                field("say \"hi\"", b""),
            ])
        );
    }

    #[test]
    fn a_body_that_is_no_form_says_why() {
        let part = b"--b\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n1\r\n--b--\r\n";
        for (content_type, body, reason) in [
            (
                &b"application/json"[..],
                &part[..],
                "its Content-Type is not multipart/form-data",
            ),
            (
                b"multipart/form-data",
                part,
                "its Content-Type names no boundary",
            ),
            (
                b"multipart/form-data; boundary=\"\"",
                part,
                "its Content-Type names no boundary",
            ),
            (
                b"multipart/form-data; boundary=c",
                part,
                "it holds no boundary",
            ),
            (
                b"multipart/form-data; boundary=b",
                b"--b\r\nContent-Disposition: form-data; name=a\r\n\r\n1",
                "a part has no boundary after it",
            ),
            (
                b"multipart/form-data; boundary=b",
                b"--bx",
                "a boundary is not followed by a line break",
            ),
            (
                b"multipart/form-data; boundary=b",
                b"--b\r\nContent-Disposition: form-data; name=a\r\n--b--",
                "a part's headers do not end",
            ),
            (
                b"multipart/form-data; boundary=b",
                b"--b\r\nContent-Disposition: attachment; name=a\r\n\r\n1\r\n--b--",
                "a part has no form-data name",
            ),
            (
                b"multipart/form-data; boundary=b",
                b"--b\r\nContent-Type: text/plain\r\n\r\n1\r\n--b--",
                "a part has no form-data name",
            ),
        ] {
            assert_eq!(form_fields(content_type, body), Err(reason), "{reason}");
        }
    }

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
    fn a_body_is_read_as_it_comes_not_kept_ready_for_its_declared_length() {
        let head = read_head(&mut Cursor::new(
            &b"POST / HTTP/1.1\r\nContent-Length: 9\r\n\r\nhel"[..],
        ))
        .unwrap();

        let error = read_body(&mut Cursor::new(&b"lo"[..]), &head, usize::MAX).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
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
