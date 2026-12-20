//! The Assertion Consumer Service of a sign-in: a tiny HTTP server on
//! `127.0.0.1` that takes the IdP's answer (HTTP-POST binding) and runs
//! only while its sign-in waits for the browser.
//!
//! It answers `POST /saml/acs` with an `application/x-www-form-urlencoded`
//! body of at most [`MAX_BODY`] bytes (given with `Content-Length`; chunked
//! bodies are refused), read within [`READ_TIMEOUT`], and nothing else. Its
//! pages are the OIDC listener's ([`crate::accounts::oidc::loopback`]):
//! self-contained, escaped, kept out of caches and referrers.
//!
//! The port is the one the admin set (an IdP that needs the exact ACS
//! address registered), or one the system picks.

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};

use crate::accounts::oidc::loopback::{page, respond};

pub const ACS_PATH: &str = "/saml/acs";
/// The longest request head read.
pub const MAX_HEAD: usize = 16 * 1024;
/// The longest form read (a SAML response, base64, with certificates).
pub const MAX_BODY: usize = 768 * 1024;
pub const READ_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CONNECTIONS: usize = 8;
/// How long a fixed port is tried while an earlier sign-in lets go of it.
const BIND_TRIES: u32 = 20;

/// The ACS address of a listener on `port`.
pub fn acs_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}{ACS_PATH}")
}

/// A listener on `127.0.0.1`, on `port` (0: one the system picks), and its
/// ACS address.
pub async fn bind(port: u16) -> std::io::Result<(TcpListener, String)> {
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut tries = 0;
    let listener = loop {
        match TcpListener::bind(address).await {
            Ok(listener) => break listener,
            // An earlier sign-in's listener on the same fixed port is
            // stopping: wait a little for it.
            Err(error)
                if port != 0
                    && error.kind() == std::io::ErrorKind::AddrInUse
                    && tries < BIND_TRIES =>
            {
                tries += 1;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(error) => return Err(error),
        }
    };
    let port = listener.local_addr()?.port();
    Ok((listener, acs_url(port)))
}

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// `POST /saml/acs` with its form's pairs.
    Acs(Vec<(String, String)>),
    /// Another path.
    Other,
    /// Not a `POST`, or not a form.
    Method,
    /// No `Content-Length`, or a chunked body.
    LengthRequired,
    TooLarge,
    NotForm,
}

/// What a request head says.
#[derive(Debug, PartialEq, Eq)]
pub struct Head {
    pub method: String,
    pub path: String,
    pub content_length: Option<usize>,
    pub chunked: bool,
    pub form: bool,
}

/// The request line and headers in `head` (up to the blank line), or
/// `None` when it is not HTTP.
pub fn parse_head(head: &[u8]) -> Option<Head> {
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let line = lines.next()?;
    let mut parts = line.split(' ');
    let (method, target, version) = (parts.next()?, parts.next()?, parts.next()?);
    if !version.starts_with("HTTP/1.") || parts.next().is_some() {
        return None;
    }
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    let mut parsed = Head {
        method: method.to_owned(),
        path: path.to_owned(),
        content_length: None,
        chunked: false,
        form: false,
    };
    for header in lines {
        let (name, value) = header.split_once(':')?;
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            if parsed.content_length.is_some() {
                return None;
            }
            parsed.content_length = Some(value.parse().ok()?);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            parsed.chunked = true;
        } else if name.eq_ignore_ascii_case("content-type") {
            parsed.form = value.split(';').next().is_some_and(|t| {
                t.trim()
                    .eq_ignore_ascii_case("application/x-www-form-urlencoded")
            });
        }
    }
    Some(parsed)
}

/// What `head` (and, for the ACS, the body read after it) asks for.
pub fn classify(head: &Head) -> Request {
    if head.path != ACS_PATH {
        return Request::Other;
    }
    if head.method != "POST" {
        return Request::Method;
    }
    match head.content_length {
        _ if head.chunked => Request::LengthRequired,
        None => Request::LengthRequired,
        Some(length) if length > MAX_BODY => Request::TooLarge,
        Some(_) if !head.form => Request::NotForm,
        Some(_) => Request::Acs(Vec::new()),
    }
}

/// The form's pairs.
pub fn form_pairs(body: &[u8]) -> Vec<(String, String)> {
    url::form_urlencoded::parse(body)
        .take(32)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

/// The head (up to the blank line) and what came after it.
async fn read_head(stream: &mut TcpStream) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut data = Vec::with_capacity(4096);
    let mut buffer = [0u8; 8192];
    loop {
        let n = stream.read(&mut buffer).await.ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(buffer.get(..n)?);
        if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = data.get(end + 4..)?.to_vec();
            data.truncate(end);
            return Some((data, rest));
        }
        if data.len() > MAX_HEAD {
            return None;
        }
    }
}

/// The request on `stream`: its head and, for the ACS, its body.
async fn read_request(stream: &mut TcpStream) -> Option<Request> {
    let read = async {
        let (head, mut body) = read_head(stream).await?;
        let head = parse_head(&head)?;
        let request = classify(&head);
        let Request::Acs(_) = request else {
            return Some(request);
        };
        let length = head.content_length.unwrap_or_default();
        if body.len() > length {
            return None;
        }
        let mut buffer = [0u8; 16 * 1024];
        while body.len() < length {
            let n = stream.read(&mut buffer).await.ok()?;
            if n == 0 {
                return None;
            }
            body.extend_from_slice(buffer.get(..n)?);
            if body.len() > length {
                return None;
            }
        }
        Some(Request::Acs(form_pairs(&body)))
    };
    tokio::time::timeout(READ_TIMEOUT, read).await.ok()?
}

/// Serve `listener` until `waiting()` turns false or `deadline` passes.
/// `answer` answers each ACS post (status and page).
pub async fn serve<W, F, Fut>(
    listener: TcpListener,
    deadline: tokio::time::Instant,
    waiting: W,
    answer: F,
) where
    W: Fn() -> bool,
    F: Fn(Vec<(String, String)>) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = (u16, String)> + Send,
{
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    const ONLY: &str = "This address is only for signing in to NeuroWatch.";
    loop {
        if !waiting() {
            return;
        }
        let accepted = tokio::select! {
            () = tokio::time::sleep_until(deadline) => return,
            () = tokio::time::sleep(Duration::from_millis(250)) => continue,
            accepted = listener.accept() => accepted,
        };
        let Ok((mut stream, _peer)) = accepted else {
            continue;
        };
        let Ok(permit) = std::sync::Arc::clone(&slots).try_acquire_owned() else {
            continue;
        };
        let answer = answer.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let Some(request) = read_request(&mut stream).await else {
                return;
            };
            let (status, html) = match request {
                Request::Acs(pairs) => answer(pairs).await,
                Request::Other => (404, page("Not found", ONLY, false)),
                Request::Method => (405, page("Not allowed", ONLY, false)),
                Request::LengthRequired => (411, page("Not allowed", ONLY, false)),
                Request::TooLarge => (413, page("Too large", ONLY, false)),
                Request::NotForm => (415, page("Not allowed", ONLY, false)),
            };
            respond(&mut stream, status, &html).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[test]
    fn only_a_form_posted_to_the_acs_is_taken() {
        let head = |text: &str| parse_head(text.as_bytes()).unwrap();
        let form = "Content-Type: application/x-www-form-urlencoded; charset=utf-8";
        assert_eq!(
            classify(&head(&format!(
                "POST /saml/acs HTTP/1.1\r\nHost: x\r\n{form}\r\nContent-Length: 10"
            ))),
            Request::Acs(vec![])
        );
        assert_eq!(
            classify(&head("GET /saml/acs HTTP/1.1\r\nHost: x")),
            Request::Method
        );
        assert_eq!(
            classify(&head("POST /favicon.ico HTTP/1.1")),
            Request::Other
        );
        assert_eq!(
            classify(&head(&format!("POST /saml/acs HTTP/1.1\r\n{form}"))),
            Request::LengthRequired
        );
        assert_eq!(
            classify(&head(&format!(
                "POST /saml/acs HTTP/1.1\r\n{form}\r\nTransfer-Encoding: chunked\r\nContent-Length: 5"
            ))),
            Request::LengthRequired
        );
        assert_eq!(
            classify(&head(&format!(
                "POST /saml/acs HTTP/1.1\r\n{form}\r\nContent-Length: {}",
                MAX_BODY + 1
            ))),
            Request::TooLarge
        );
        assert_eq!(
            classify(&head(
                "POST /saml/acs HTTP/1.1\r\nContent-Type: text/xml\r\nContent-Length: 5"
            )),
            Request::NotForm
        );
        // Two lengths, or garbage, are not HTTP this listener reads.
        assert!(
            parse_head(b"POST /saml/acs HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2")
                .is_none()
        );
        assert!(parse_head(b"garbage").is_none());
        assert_eq!(
            form_pairs(b"SAMLResponse=PHg%2B&RelayState=abc"),
            vec![
                ("SAMLResponse".to_owned(), "PHg+".to_owned()),
                ("RelayState".to_owned(), "abc".to_owned())
            ]
        );
    }

    #[tokio::test]
    async fn the_listener_takes_posts_on_loopback_only_while_waiting() {
        let (listener, acs) = bind(0).await.unwrap();
        assert!(acs.starts_with("http://127.0.0.1:") && acs.ends_with("/saml/acs"));
        let port = listener.local_addr().unwrap().port();
        assert!(listener.local_addr().unwrap().ip().is_loopback());
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&done);
        let server = tokio::spawn(serve(
            listener,
            tokio::time::Instant::now() + Duration::from_secs(30),
            move || !flag.load(std::sync::atomic::Ordering::SeqCst),
            |pairs: Vec<(String, String)>| async move {
                (200, page("Signed in", &format!("{pairs:?}"), true))
            },
        ));
        let send = |request: String| async move {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).await.unwrap();
            answer
        };
        let body = "SAMLResponse=abc&RelayState=r1";
        let answer = send(format!(
            "POST /saml/acs HTTP/1.1\r\nHost: x\r\nContent-Type: application/x-www-form-urlencoded\r\n\
Content-Length: {}\r\n\r\n{body}",
            body.len()
        ))
        .await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.contains("RelayState"), "{answer}");
        assert!(answer.contains("Content-Security-Policy: default-src 'none'"));
        assert!(send("GET /saml/acs HTTP/1.1\r\n\r\n".into())
            .await
            .starts_with("HTTP/1.1 405"));
        assert!(send("GET / HTTP/1.1\r\n\r\n".into())
            .await
            .starts_with("HTTP/1.1 404"));
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    }

    #[tokio::test]
    async fn a_fixed_port_is_used_again_once_free() {
        let (first, acs) = bind(0).await.unwrap();
        let port = first.local_addr().unwrap().port();
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            drop(first);
        });
        let (second, again) = bind(port).await.unwrap();
        assert_eq!(acs, again);
        assert_eq!(second.local_addr().unwrap().port(), port);
        release.await.unwrap();
    }
}
