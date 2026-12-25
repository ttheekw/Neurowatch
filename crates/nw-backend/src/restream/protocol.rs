//! RTSP 1.0 messages on the wire: a bounded request parser and a response
//! writer. Pure: no I/O, nothing here can panic on what a client sends.
//!
//! A connection's bytes hold requests and, from RTP over the RTSP
//! connection, interleaved frames (`$`, a channel, a 16-bit length, the
//! packet). [`parse`] tells them apart and takes one message at a time off
//! the front of the buffer, so pipelined requests and frames split across
//! reads both work.

/// Longest request head (request line and headers) accepted.
pub const MAX_REQUEST: usize = 8 * 1024;
/// Most header lines a request may have.
pub const MAX_HEADERS: usize = 32;
/// Longest request body accepted (`GET_PARAMETER` names a few parameters).
pub const MAX_BODY: usize = 4 * 1024;

/// What `Public` lists in answer to `OPTIONS`.
pub const PUBLIC_METHODS: &str = "OPTIONS, DESCRIBE, SETUP, PLAY, PAUSE, TEARDOWN, GET_PARAMETER";

/// One client request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// As sent, upper case for every method a client uses.
    pub method: String,
    pub uri: String,
    pub cseq: u32,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    /// The first header called `name` (case-insensitive), trimmed.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The session id a request names (`Session: id;timeout=..`).
    pub fn session(&self) -> Option<&str> {
        self.header("Session")
            .and_then(|value| value.split(';').next())
            .map(str::trim)
            .filter(|id| !id.is_empty())
    }
}

/// An RTP or RTCP packet sent over the RTSP connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Interleaved {
    pub channel: u8,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    Request(Request),
    Interleaved(Interleaved),
    /// Empty lines between messages (some clients send them to keep the
    /// connection open).
    Blank,
}

/// A request that cannot be read: answered with `status`, then the
/// connection is closed (what follows it cannot be found reliably).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub status: u16,
    /// The request's `CSeq`, when it got that far.
    pub cseq: Option<u32>,
}

impl ParseError {
    fn new(status: u16) -> Self {
        Self { status, cseq: None }
    }
}

/// Where a head ends: its length and the separator's.
fn head_end(buf: &[u8]) -> Option<(usize, usize)> {
    (0..buf.len()).find_map(|at| {
        let rest = buf.get(at..)?;
        if rest.starts_with(b"\r\n\r\n") {
            Some((at, 4))
        } else if rest.starts_with(b"\n\n") {
            Some((at, 2))
        } else {
            None
        }
    })
}

fn is_token(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

/// The message at the front of `buf` and how many bytes it took, `Ok(None)`
/// while more bytes are needed.
pub fn parse(buf: &[u8]) -> Result<Option<(Message, usize)>, ParseError> {
    let Some(&first) = buf.first() else {
        return Ok(None);
    };
    if first == b'$' {
        let (Some(&channel), Some(&high), Some(&low)) = (buf.get(1), buf.get(2), buf.get(3)) else {
            return Ok(None);
        };
        let length = usize::from(u16::from_be_bytes([high, low]));
        let Some(payload) = buf.get(4..4 + length) else {
            return Ok(None);
        };
        return Ok(Some((
            Message::Interleaved(Interleaved {
                channel,
                payload: payload.to_vec(),
            }),
            4 + length,
        )));
    }
    let blank = buf
        .iter()
        .take_while(|b| matches!(b, b'\r' | b'\n'))
        .count();
    if blank > 0 {
        return Ok(Some((Message::Blank, blank)));
    }
    let window = buf.get(..buf.len().min(MAX_REQUEST + 4)).unwrap_or(buf);
    let Some((head_len, separator)) = head_end(window) else {
        if buf.len() > MAX_REQUEST {
            return Err(ParseError::new(413));
        }
        return Ok(None);
    };
    if head_len > MAX_REQUEST {
        return Err(ParseError::new(413));
    }
    let head = buf
        .get(..head_len)
        .and_then(|head| std::str::from_utf8(head).ok())
        .ok_or_else(|| ParseError::new(400))?;
    let mut lines = head.split('\n').map(|line| line.trim_end_matches('\r'));
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_ascii_whitespace();
    let (Some(method), Some(uri), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(ParseError::new(400));
    };
    if !is_token(method) || uri.len() > 2048 || uri.chars().any(char::is_control) {
        return Err(ParseError::new(400));
    }
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        if line.starts_with([' ', '\t']) {
            // A folded line continues the header before it.
            let Some((_, value)) = headers.last_mut() else {
                return Err(ParseError::new(400));
            };
            value.push(' ');
            value.push_str(line.trim());
            continue;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(ParseError::new(400));
        };
        if !is_token(name.trim()) {
            return Err(ParseError::new(400));
        }
        if headers.len() >= MAX_HEADERS {
            return Err(ParseError::new(400));
        }
        headers.push((name.trim().to_owned(), value.trim().to_owned()));
    }
    let header = |wanted: &str| {
        headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(wanted))
            .map(|(_, value)| value.as_str())
    };
    let cseq = header("CSeq").and_then(|value| value.parse::<u32>().ok());
    let fail = |status: u16| ParseError { status, cseq };
    let Some(cseq) = cseq else {
        return Err(fail(400));
    };
    if !version.starts_with("RTSP/1.") {
        return Err(fail(505));
    }
    let length = match header("Content-Length") {
        None => 0,
        Some(value) => value.parse::<usize>().map_err(|_| fail(400))?,
    };
    if length > MAX_BODY {
        return Err(fail(413));
    }
    let start = head_len + separator;
    let Some(body) = buf.get(start..start + length) else {
        return Ok(None);
    };
    Ok(Some((
        Message::Request(Request {
            method: method.to_owned(),
            uri: uri.to_owned(),
            cseq,
            headers,
            body: body.to_vec(),
        }),
        start + length,
    )))
}

/// The reason phrase of an RTSP status.
pub fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Request Entity Too Large",
        451 => "Parameter Not Understood",
        453 => "Not Enough Bandwidth",
        454 => "Session Not Found",
        455 => "Method Not Valid in This State",
        459 => "Aggregate Operation Not Allowed",
        461 => "Unsupported Transport",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        505 => "RTSP Version Not Supported",
        _ => "Unknown",
    }
}

/// A response to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// `text` without line breaks or other control characters: nothing taken
/// from a request can add a header.
fn header_safe(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

impl Response {
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn header(mut self, name: &str, value: impl AsRef<str>) -> Self {
        self.headers
            .push((header_safe(name), header_safe(value.as_ref())));
        self
    }

    pub fn body(mut self, content_type: &str, body: Vec<u8>) -> Self {
        self.headers
            .push(("Content-Type".into(), header_safe(content_type)));
        self.body = body;
        self
    }

    /// The first header called `name` (tests).
    #[cfg(test)]
    pub fn header_value(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The response as sent, answering request `cseq`.
    pub fn to_bytes(&self, cseq: Option<u32>) -> Vec<u8> {
        let mut text = format!("RTSP/1.0 {} {}\r\n", self.status, reason(self.status));
        if let Some(cseq) = cseq {
            text.push_str(&format!("CSeq: {cseq}\r\n"));
        }
        text.push_str("Server: NeuroWatch\r\n");
        for (name, value) in &self.headers {
            text.push_str(name);
            text.push_str(": ");
            text.push_str(value);
            text.push_str("\r\n");
        }
        if !self.body.is_empty() {
            text.push_str(&format!("Content-Length: {}\r\n", self.body.len()));
        }
        text.push_str("\r\n");
        let mut bytes = text.into_bytes();
        bytes.extend_from_slice(&self.body);
        bytes
    }
}

/// The 4-byte header of an interleaved frame; `None` for a payload too long
/// for its 16-bit length.
pub fn interleaved_header(channel: u8, length: usize) -> Option<[u8; 4]> {
    let length = u16::try_from(length).ok()?;
    let [high, low] = length.to_be_bytes();
    Some([b'$', channel, high, low])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(text: &str) -> Request {
        match parse(text.as_bytes()).unwrap().unwrap() {
            (Message::Request(request), used) => {
                assert_eq!(used, text.len());
                request
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_request_is_read_with_its_headers() {
        let request = request(
            "DESCRIBE rtsp://h/views/smart RTSP/1.0\r\nCSeq: 2\r\nAccept: application/sdp\r\n\
             Session: abc;timeout=60\r\n\r\n",
        );
        assert_eq!(request.method, "DESCRIBE");
        assert_eq!(request.uri, "rtsp://h/views/smart");
        assert_eq!(request.cseq, 2);
        assert_eq!(request.header("accept"), Some("application/sdp"));
        assert_eq!(request.session(), Some("abc"));
        assert!(request.body.is_empty());
    }

    #[test]
    fn pipelined_requests_come_one_at_a_time() {
        let text = "OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n\
                    GET_PARAMETER rtsp://h/x RTSP/1.0\r\nCSeq: 2\r\nContent-Length: 5\r\n\r\nhello\
                    OPTIONS * RTSP/1.0\r\nCSeq: 3\r\n\r\n";
        let mut buf = text.as_bytes();
        let mut seen = Vec::new();
        while let Some((message, used)) = parse(buf).unwrap() {
            if let Message::Request(request) = message {
                seen.push((request.cseq, request.body));
            }
            buf = &buf[used..];
        }
        assert!(buf.is_empty());
        assert_eq!(seen, vec![(1, vec![]), (2, b"hello".to_vec()), (3, vec![])]);
    }

    #[test]
    fn a_partial_request_waits_for_more() {
        let text = "OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nContent-Length: 4\r\n\r\nab";
        for end in 0..text.len() {
            assert_eq!(parse(&text.as_bytes()[..end]).unwrap(), None, "{end}");
        }
        let full = format!("{text}cd");
        let (message, used) = parse(full.as_bytes()).unwrap().unwrap();
        assert_eq!(used, full.len());
        assert!(matches!(message, Message::Request(Request { ref body, .. }) if body == b"abcd"));
    }

    #[test]
    fn interleaved_frames_are_told_apart_and_may_be_split() {
        let mut bytes = vec![b'$', 1, 0, 3, 9, 8, 7];
        bytes.extend_from_slice(b"OPTIONS * RTSP/1.0\r\nCSeq: 4\r\n\r\n");
        for end in 0..7 {
            assert_eq!(parse(&bytes[..end]).unwrap(), None);
        }
        let (message, used) = parse(&bytes).unwrap().unwrap();
        assert_eq!(
            message,
            Message::Interleaved(Interleaved {
                channel: 1,
                payload: vec![9, 8, 7]
            })
        );
        assert_eq!(used, 7);
        assert!(matches!(
            parse(&bytes[used..]).unwrap(),
            Some((Message::Request(Request { cseq: 4, .. }), _))
        ));
    }

    #[test]
    fn blank_lines_between_messages_are_skipped() {
        let (message, used) = parse(b"\r\n\r\nOPTIONS").unwrap().unwrap();
        assert_eq!((message, used), (Message::Blank, 4));
    }

    #[test]
    fn an_oversize_request_is_413() {
        let mut big = b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\nX-Pad: ".to_vec();
        big.extend(std::iter::repeat_n(b'a', MAX_REQUEST));
        assert_eq!(parse(&big).unwrap_err().status, 413);
        let body = "SET_PARAMETER * RTSP/1.0\r\nCSeq: 7\r\nContent-Length: 999999\r\n\r\n";
        assert_eq!(
            parse(body.as_bytes()).unwrap_err(),
            ParseError {
                status: 413,
                cseq: Some(7)
            }
        );
    }

    #[test]
    fn a_missing_cseq_or_a_broken_line_is_400_and_another_version_505() {
        assert_eq!(
            parse(b"OPTIONS * RTSP/1.0\r\n\r\n").unwrap_err(),
            ParseError {
                status: 400,
                cseq: None
            }
        );
        assert_eq!(
            parse(b"OPTIONS * RTSP/1.0\r\nCSeq: x\r\n\r\n")
                .unwrap_err()
                .status,
            400
        );
        assert_eq!(
            parse(b"OPTIONS *\r\nCSeq: 1\r\n\r\n").unwrap_err().status,
            400
        );
        assert_eq!(
            parse(b"OPTIONS * RTSP/1.0\r\nno colon\r\nCSeq: 1\r\n\r\n")
                .unwrap_err()
                .status,
            400
        );
        assert_eq!(
            parse(b"OPTIONS * RTSP/2.0\r\nCSeq: 9\r\n\r\n").unwrap_err(),
            ParseError {
                status: 505,
                cseq: Some(9)
            }
        );
        let mut many = String::from("OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n");
        for i in 0..MAX_HEADERS {
            many.push_str(&format!("X-{i}: y\r\n"));
        }
        many.push_str("\r\n");
        assert_eq!(parse(many.as_bytes()).unwrap_err().status, 400);
    }

    #[test]
    fn garbage_never_panics() {
        let mut seed = 0x1234_5678u32;
        for _ in 0..2000 {
            let len = (seed % 300) as usize;
            let bytes: Vec<u8> = (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    (seed & 0xff) as u8
                })
                .collect();
            let _ = parse(&bytes);
        }
        let _ = parse("Ö Ü RTSP/1.0\r\nCSeq: 1\r\n\r\n".as_bytes());
        let _ = parse(b"\xff\xfe\r\n\r\n");
    }

    #[test]
    fn a_response_carries_cseq_length_and_no_injected_lines() {
        let bytes = Response::new(200)
            .header("Session", "abc\r\nX-Evil: 1")
            .body("application/sdp", b"v=0\r\n".to_vec())
            .to_bytes(Some(3));
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.starts_with("RTSP/1.0 200 OK\r\nCSeq: 3\r\n"), "{text}");
        assert!(text.contains("Session: abcX-Evil: 1\r\n"), "{text}");
        assert!(text.contains("Content-Length: 5\r\n"), "{text}");
        assert!(text.ends_with("\r\n\r\nv=0\r\n"), "{text}");
        assert_eq!(reason(454), "Session Not Found");
    }

    #[test]
    fn interleaved_headers_hold_the_length() {
        assert_eq!(interleaved_header(2, 300), Some([b'$', 2, 1, 44]));
        assert_eq!(interleaved_header(0, 70_000), None);
    }
}
