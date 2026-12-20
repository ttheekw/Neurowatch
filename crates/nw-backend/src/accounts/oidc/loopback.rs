//! The redirect listener of a sign-in (RFC 8252 §7.3): a tiny HTTP server on
//! `127.0.0.1`, on a port the system picks, that runs only while its sign-in
//! waits for the browser.
//!
//! It answers `GET /callback?…` and nothing else (404), reads at most
//! [`MAX_REQUEST`] bytes of a request within [`READ_TIMEOUT`], and answers
//! with a self-contained page: no scripts, images, fonts or links to load,
//! every text escaped, and headers that keep it out of caches and referrers.
//! The callback's query (the code and state) is handed to the sign-in; what
//! it answers is shown to the user.

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// The longest request read (the head; a callback has no body).
pub const MAX_REQUEST: usize = 16 * 1024;
pub const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Connections handled at once.
const MAX_CONNECTIONS: usize = 8;
pub const CALLBACK_PATH: &str = "/callback";

/// A listener on `127.0.0.1` with a port the system chose, and its
/// redirect address.
pub async fn bind() -> std::io::Result<(TcpListener, String)> {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await?;
    let port = listener.local_addr()?.port();
    Ok((listener, format!("http://127.0.0.1:{port}{CALLBACK_PATH}")))
}

/// Text made safe to put in HTML.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// A page for the browser: `ok` tells success from failure.
pub fn page(title: &str, message: &str, ok: bool) -> String {
    let (accent, mark) = if ok {
        ("#1f8a4c", "&#10003;")
    } else {
        ("#b3261e", "!")
    };
    format!(
        "<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
<meta name=\"referrer\" content=\"no-referrer\">\
<title>{title} - NeuroWatch</title>\
<style>body{{margin:0;font-family:system-ui,-apple-system,'Segoe UI',sans-serif;\
background:#f4f5f7;color:#1c1d21;display:flex;min-height:100vh;align-items:center;\
justify-content:center}}main{{background:#fff;border-radius:12px;padding:32px 36px;\
max-width:440px;box-shadow:0 4px 24px rgba(0,0,0,.08);text-align:center}}\
.mark{{width:44px;height:44px;border-radius:22px;margin:0 auto 12px;color:#fff;\
background:{accent};font-size:26px;line-height:44px;font-weight:700}}\
h1{{font-size:20px;margin:0 0 8px}}p{{margin:0;line-height:1.5;color:#44474f}}\
@media (prefers-color-scheme:dark){{body{{background:#16171b;color:#e6e7eb}}\
main{{background:#22242a}}p{{color:#b9bcc6}}}}</style></head>\
<body><main><div class=\"mark\">{mark}</div><h1>{title}</h1><p>{message}</p></main></body></html>\n",
        title = escape(title),
        message = escape(message),
    )
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        _ => "Error",
    }
}

/// Send `html` with `status` and headers that keep it out of caches, frames
/// and referrers, then close (also the SAML ACS listener's answers).
pub async fn respond(stream: &mut TcpStream, status: u16, html: &str) {
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: text/html; charset=utf-8\r\n\
Content-Length: {}\r\nCache-Control: no-store\r\nPragma: no-cache\r\n\
Content-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; \
form-action 'none'; frame-ancestors 'none'\r\n\
Referrer-Policy: no-referrer\r\nX-Content-Type-Options: nosniff\r\n\
X-Frame-Options: DENY\r\nConnection: close\r\n\r\n",
        reason(status),
        html.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(html.as_bytes()).await;
    let _ = stream.shutdown().await;
}

/// What a request asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// `GET /callback` with its query's pairs.
    Callback(Vec<(String, String)>),
    /// Another path.
    Other,
    /// Not a `GET`.
    Method,
}

/// The request in `head` (the bytes up to the blank line), or `None` when
/// it is not HTTP.
pub fn parse(head: &[u8]) -> Option<Request> {
    let text = std::str::from_utf8(head).ok()?;
    let line = text.lines().next()?;
    let mut parts = line.split(' ');
    let (method, target, version) = (parts.next()?, parts.next()?, parts.next()?);
    if !version.starts_with("HTTP/1.") || parts.next().is_some() {
        return None;
    }
    if method != "GET" {
        return Some(Request::Method);
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != CALLBACK_PATH {
        return Some(Request::Other);
    }
    let pairs = url::form_urlencoded::parse(query.as_bytes())
        .take(32)
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    Some(Request::Callback(pairs))
}

async fn read_head(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut head = Vec::with_capacity(1024);
    let mut buffer = [0u8; 2048];
    let read = async {
        loop {
            let n = stream.read(&mut buffer).await.ok()?;
            if n == 0 {
                return None;
            }
            head.extend_from_slice(buffer.get(..n)?);
            if let Some(end) = head.windows(4).position(|w| w == b"\r\n\r\n") {
                head.truncate(end);
                return Some(());
            }
            if head.len() > MAX_REQUEST {
                return None;
            }
        }
    };
    tokio::time::timeout(READ_TIMEOUT, read).await.ok()??;
    Some(head)
}

/// Serve `listener` until `waiting()` turns false or `deadline` passes.
/// `callback` answers each callback (status and page).
pub async fn serve<W, F, Fut>(
    listener: TcpListener,
    deadline: tokio::time::Instant,
    waiting: W,
    callback: F,
) where
    W: Fn() -> bool,
    F: Fn(Vec<(String, String)>) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = (u16, String)> + Send,
{
    let slots = std::sync::Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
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
            // Too many at once: this one is closed unanswered.
            continue;
        };
        let callback = callback.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let Some(head) = read_head(&mut stream).await else {
                return;
            };
            match parse(&head) {
                Some(Request::Callback(pairs)) => {
                    let (status, html) = callback(pairs).await;
                    respond(&mut stream, status, &html).await;
                }
                Some(Request::Other) => {
                    let html = page(
                        "Not found",
                        "This address is only for signing in to NeuroWatch.",
                        false,
                    );
                    respond(&mut stream, 404, &html).await;
                }
                Some(Request::Method) | None => {
                    let html = page(
                        "Not allowed",
                        "This address is only for signing in to NeuroWatch.",
                        false,
                    );
                    respond(&mut stream, 405, &html).await;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_get_callback_is_a_callback() {
        assert_eq!(
            parse(b"GET /callback?code=a%2Fb&state=s HTTP/1.1\r\nHost: 127.0.0.1"),
            Some(Request::Callback(vec![
                ("code".into(), "a/b".into()),
                ("state".into(), "s".into())
            ]))
        );
        assert_eq!(parse(b"GET /favicon.ico HTTP/1.1"), Some(Request::Other));
        assert_eq!(
            parse(b"GET /callback/x?code=1 HTTP/1.1"),
            Some(Request::Other)
        );
        assert_eq!(parse(b"POST /callback HTTP/1.1"), Some(Request::Method));
        assert_eq!(parse(b"garbage"), None);
        assert_eq!(parse(b"GET /callback HTTP/2 extra"), None);
    }

    #[test]
    fn pages_escape_what_they_show_and_load_nothing() {
        let html = page(
            "Sign-in failed",
            "<script>alert('x')</script> & more",
            false,
        );
        assert!(html.contains("&lt;script&gt;alert(&#39;x&#39;)&lt;/script&gt; &amp; more"));
        assert!(!html.contains("<script"));
        for external in ["src=", "href=", "http://", "https://", "url("] {
            assert!(!html.contains(external), "{external}");
        }
    }

    #[tokio::test]
    async fn the_listener_answers_on_loopback_only_while_waiting() {
        let (listener, redirect) = bind().await.unwrap();
        assert!(redirect.starts_with("http://127.0.0.1:") && redirect.ends_with("/callback"));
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
        let get = |path: &'static str| async move {
            let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            stream
                .write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n").as_bytes())
                .await
                .unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).await.unwrap();
            answer
        };
        let answer = get("/callback?state=abc").await;
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.contains("Content-Security-Policy: default-src 'none'"));
        assert!(answer.contains("Cache-Control: no-store"));
        assert!(get("/other").await.starts_with("HTTP/1.1 404"));
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        // The port is closed once the sign-in stopped waiting.
        assert!(TcpStream::connect(("127.0.0.1", port)).await.is_err());
    }
}
