//! A small HTTP/1.1 server on 127.0.0.1 for the download tests: answers
//! each path as told (status, headers, body), one request per connection,
//! and records what was asked. Nothing here reaches the network.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)] // test code
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// How a body is sent.
#[derive(Debug, Clone)]
pub(crate) enum Body {
    /// All of it, with its `Content-Length`.
    Bytes(Vec<u8>),
    /// In these chunks, without a `Content-Length`.
    Chunked(Vec<Vec<u8>>),
    /// `first`, announcing `length`, then nothing more (the connection stays
    /// open for a long while).
    Stall { first: Vec<u8>, length: u64 },
    /// `first`, announcing `length`, then the connection closes.
    Short { first: Vec<u8>, length: u64 },
    /// These pieces with `pause` before each one after the first, with
    /// their total `Content-Length`.
    Slow {
        pieces: Vec<Vec<u8>>,
        pause: Duration,
    },
}

/// What one path answers.
#[derive(Debug, Clone)]
pub(crate) struct Answer {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Body,
}

impl Answer {
    pub(crate) fn ok(bytes: impl Into<Vec<u8>>) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body: Body::Bytes(bytes.into()),
        }
    }

    pub(crate) fn body(body: Body) -> Self {
        Self {
            status: 200,
            headers: Vec::new(),
            body,
        }
    }

    pub(crate) fn redirect(status: u16, location: &str) -> Self {
        Self {
            status,
            headers: vec![("Location".to_owned(), location.to_owned())],
            body: Body::Bytes(Vec::new()),
        }
    }
}

type Routes = Arc<Mutex<HashMap<String, Answer>>>;
type Log = Arc<Mutex<Vec<(String, String)>>>;

pub(crate) struct TestServer {
    base: String,
    routes: Routes,
    log: Log,
    task: tokio::task::JoinHandle<()>,
}

impl TestServer {
    pub(crate) async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let routes: Routes = Arc::default();
        let log: Log = Arc::default();
        let task = {
            let (routes, log) = (Arc::clone(&routes), Arc::clone(&log));
            tokio::spawn(async move {
                while let Ok((conn, _)) = listener.accept().await {
                    let (routes, log) = (Arc::clone(&routes), Arc::clone(&log));
                    tokio::spawn(async move {
                        let _ = serve(conn, &routes, &log).await;
                    });
                }
            })
        };
        Self {
            base,
            routes,
            log,
            task,
        }
    }

    /// `http://127.0.0.1:<port>`.
    pub(crate) fn base(&self) -> &str {
        &self.base
    }

    /// `path` on this server, as a full address.
    pub(crate) fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    pub(crate) fn answer(&self, path: &str, answer: Answer) {
        self.routes.lock().unwrap().insert(path.to_owned(), answer);
    }

    pub(crate) fn forget(&self, path: &str) {
        self.routes.lock().unwrap().remove(path);
    }

    /// Every request so far: (method, path), oldest first.
    pub(crate) fn requests(&self) -> Vec<(String, String)> {
        self.log.lock().unwrap().clone()
    }

    pub(crate) fn clear_requests(&self) {
        self.log.lock().unwrap().clear();
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// An address on this computer where nothing listens.
pub(crate) async fn closed_base() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    base
}

async fn serve(mut conn: TcpStream, routes: &Routes, log: &Log) -> std::io::Result<()> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 * 1024 || conn.read(&mut byte).await? == 0 {
            return Ok(());
        }
        head.push(byte[0]);
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut words = text.split_whitespace();
    let method = words.next().unwrap_or_default().to_owned();
    let path = words.next().unwrap_or_default().to_owned();
    log.lock().unwrap().push((method.clone(), path.clone()));
    let answer = routes.lock().unwrap().get(&path).cloned();
    let answer = answer.unwrap_or(Answer {
        status: 404,
        headers: Vec::new(),
        body: Body::Bytes(b"Not Found".to_vec()),
    });
    let mut out = format!("HTTP/1.1 {} Test\r\nConnection: close\r\n", answer.status);
    for (name, value) in &answer.headers {
        out.push_str(&format!("{name}: {value}\r\n"));
    }
    let length = match &answer.body {
        Body::Bytes(bytes) => Some(bytes.len() as u64),
        Body::Chunked(_) => None,
        Body::Stall { length, .. } | Body::Short { length, .. } => Some(*length),
        Body::Slow { pieces, .. } => Some(pieces.iter().map(|piece| piece.len() as u64).sum()),
    };
    match length {
        Some(length) => out.push_str(&format!("Content-Length: {length}\r\n")),
        None => out.push_str("Transfer-Encoding: chunked\r\n"),
    }
    out.push_str("\r\n");
    conn.write_all(out.as_bytes()).await?;
    if method == "HEAD" {
        return conn.flush().await;
    }
    match answer.body {
        Body::Bytes(bytes) => conn.write_all(&bytes).await?,
        Body::Chunked(chunks) => {
            for chunk in chunks {
                conn.write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                    .await?;
                conn.write_all(&chunk).await?;
                conn.write_all(b"\r\n").await?;
                conn.flush().await?;
            }
            conn.write_all(b"0\r\n\r\n").await?;
        }
        Body::Stall { first, .. } => {
            conn.write_all(&first).await?;
            conn.flush().await?;
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
        Body::Short { first, .. } => conn.write_all(&first).await?,
        Body::Slow { pieces, pause } => {
            for (index, piece) in pieces.into_iter().enumerate() {
                if index > 0 {
                    tokio::time::sleep(pause).await;
                }
                conn.write_all(&piece).await?;
                conn.flush().await?;
            }
        }
    }
    conn.flush().await?;
    conn.shutdown().await
}
