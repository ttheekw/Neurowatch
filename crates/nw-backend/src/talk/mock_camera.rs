//! Simulated RTSP cameras for the talk tests.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// A camera that answers RTSP `OPTIONS` and `DESCRIBE` with `sdp` (or 404
/// when none) and refuses everything else: enough for a backchannel to be
/// offered and the session to be abandoned afterwards.
pub(super) fn mock_camera(sdp: Option<&'static str>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut writer = stream.try_clone().unwrap();
                let mut reader = BufReader::new(stream);
                loop {
                    let mut method = String::new();
                    let mut cseq = String::from("0");
                    let mut first = true;
                    loop {
                        let mut line = String::new();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => return,
                            Ok(_) => {}
                        }
                        let line = line.trim_end();
                        if line.is_empty() {
                            break;
                        }
                        if first {
                            method = line.split(' ').next().unwrap_or("").to_owned();
                            first = false;
                        } else if let Some(value) = line.strip_prefix("CSeq:") {
                            cseq = value.trim().to_owned();
                        }
                    }
                    let reply = match (method.as_str(), sdp) {
                        ("OPTIONS", _) => format!(
                            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nPublic: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN\r\n\r\n"
                        ),
                        ("DESCRIBE", Some(sdp)) => format!(
                            "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Base: rtsp://127.0.0.1:{port}/cam/\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
                            sdp.len()
                        ),
                        ("DESCRIBE", None) => {
                            format!("RTSP/1.0 404 Not Found\r\nCSeq: {cseq}\r\n\r\n")
                        }
                        _ => format!(
                            "RTSP/1.0 461 Unsupported Transport\r\nCSeq: {cseq}\r\n\r\n"
                        ),
                    };
                    if writer.write_all(reply.as_bytes()).is_err() {
                        return;
                    }
                }
            });
        }
    });
    format!("rtsp://127.0.0.1:{port}/cam")
}

/// One RTP (or RTCP) packet the camera received on its RTSP connection.
#[derive(Debug, Clone)]
pub(super) struct Packet {
    /// Interleaved channel (0: the first stream's RTP).
    pub channel: u8,
    pub pt: u8,
    pub marker: bool,
    pub seq: u16,
    pub timestamp: u32,
    /// The first 64 bytes after the 12-byte RTP header.
    pub payload: Vec<u8>,
    /// The whole packet's length.
    pub len: usize,
}

/// What a [`recording_camera`] was sent.
#[derive(Debug, Default)]
pub(super) struct Seen {
    /// Requests in order: method and address.
    pub requests: Vec<(String, String)>,
    pub rtp: Vec<Packet>,
}

impl Seen {
    /// The addresses `SETUP` was sent to.
    pub fn setups(&self) -> Vec<String> {
        self.requests
            .iter()
            .filter(|(method, _)| method == "SETUP")
            .map(|(_, url)| url.clone())
            .collect()
    }

    /// RTP packets of the first stream.
    pub fn sound(&self) -> Vec<Packet> {
        self.rtp
            .iter()
            .filter(|p| p.channel == 0)
            .cloned()
            .collect()
    }
}

/// Packets kept at most.
const MAX_PACKETS: usize = 2000;

/// A camera that describes `sdp`, sets up and plays whatever it is asked to,
/// and records the requests and the interleaved packets it receives.
pub(super) fn recording_camera(sdp: &'static str) -> (String, Arc<Mutex<Seen>>) {
    camera_with(sdp, 0, false)
}

/// A [`recording_camera`] that takes sound only on a connection that carries
/// its video (`trackID=1`) too, and sends some once it plays.
pub(super) fn video_first_camera(sdp: &'static str) -> (String, Arc<Mutex<Seen>>) {
    camera_with(sdp, 0, true)
}

/// A [`recording_camera`] whose first `padded` answers to `SETUP` carry a
/// session number with a space in it, as an EZVIZ does for a short one.
/// Asked again on the same connection it refuses.
pub(super) fn padding_camera(sdp: &'static str, padded: usize) -> (String, Arc<Mutex<Seen>>) {
    camera_with(sdp, padded, false)
}

fn camera_with(sdp: &'static str, padded: usize, wants_video: bool) -> (String, Arc<Mutex<Seen>>) {
    let padded = Arc::new(AtomicUsize::new(padded));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let shared = Arc::clone(&seen);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (seen, padded) = (Arc::clone(&shared), Arc::clone(&padded));
            std::thread::spawn(move || serve(stream, sdp, port, &seen, &padded, wants_video));
        }
    });
    (format!("rtsp://127.0.0.1:{port}/cam"), seen)
}

/// One connection: RTSP requests and `$`-framed interleaved packets mixed.
fn serve(
    stream: TcpStream,
    sdp: &str,
    port: u16,
    seen: &Mutex<Seen>,
    padded: &AtomicUsize,
    wants_video: bool,
) {
    let mut refuses = false;
    let mut has_video = false;
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream);
    loop {
        let first = match reader.fill_buf() {
            Ok(buf) if !buf.is_empty() => buf[0],
            _ => return,
        };
        if first == b'$' {
            let mut header = [0u8; 4];
            if reader.read_exact(&mut header).is_err() {
                return;
            }
            let len = usize::from(u16::from_be_bytes([header[2], header[3]]));
            let mut packet = vec![0u8; len];
            if reader.read_exact(&mut packet).is_err() {
                return;
            }
            let mut seen = seen.lock().unwrap();
            if len >= 12 && seen.rtp.len() < MAX_PACKETS {
                seen.rtp.push(Packet {
                    channel: header[1],
                    pt: packet[1] & 0x7f,
                    marker: packet[1] & 0x80 != 0,
                    seq: u16::from_be_bytes([packet[2], packet[3]]),
                    timestamp: u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]),
                    payload: packet[12..].iter().take(64).copied().collect(),
                    len,
                });
            }
            continue;
        }
        let mut method = String::new();
        let mut url = String::new();
        let mut cseq = String::from("0");
        let mut transport = String::new();
        let mut body = 0usize;
        let mut first_line = true;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let line = line.trim_end();
            if line.is_empty() {
                break;
            }
            if first_line {
                let mut parts = line.split(' ');
                method = parts.next().unwrap_or("").to_owned();
                url = parts.next().unwrap_or("").to_owned();
                first_line = false;
            } else if let Some((name, value)) = line.split_once(':') {
                let value = value.trim().to_owned();
                match name.trim().to_ascii_lowercase().as_str() {
                    "cseq" => cseq = value,
                    "transport" => transport = value,
                    "content-length" => {
                        body = value.parse::<usize>().unwrap_or(0).min(65_536);
                    }
                    _ => {}
                }
            }
        }
        let mut ignored = vec![0u8; body];
        if reader.read_exact(&mut ignored).is_err() {
            return;
        }
        has_video |= method == "SETUP" && url.ends_with("trackID=1");
        let refuses_sound = wants_video && !has_video;
        seen.lock().unwrap().requests.push((method.clone(), url));
        let reply = match method.as_str() {
            "OPTIONS" => format!(
                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nPublic: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN, GET_PARAMETER, SET_PARAMETER\r\n\r\n"
            ),
            "DESCRIBE" => format!(
                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Base: rtsp://127.0.0.1:{port}/cam/\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
                sdp.len()
            ),
            "SETUP" if refuses || refuses_sound => format!("RTSP/1.0 403 Forbidden\r\nCSeq: {cseq}\r\n\r\n"),
            "SETUP" if padded.load(Ordering::SeqCst) > 0 => {
                padded.fetch_sub(1, Ordering::SeqCst);
                refuses = true;
                format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nTransport: {transport};ssrc= 2856eeb\r\nSession: 1234;timeout=60\r\n\r\n"
                )
            }
            "SETUP" => format!(
                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nTransport: {transport}\r\nSession: 1234;timeout=60\r\n\r\n"
            ),
            "PLAY" => format!(
                "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: 1234\r\nRange: npt=0.000-\r\n\r\n"
            ),
            _ => format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: 1234\r\n\r\n"),
        };
        if writer.write_all(reply.as_bytes()).is_err() {
            return;
        }
        if method == "PLAY" && wants_video {
            for seq in 0..50u8 {
                // An H.264 access unit delimiter in one RTP packet.
                let video = [
                    b'$', 0, 0, 14, 0x80, 0xe0, 0, seq, 0, 0, seq, 0, 0, 0, 0, 1, 0x09, 0x10,
                ];
                if writer.write_all(&video).is_err() {
                    return;
                }
            }
        }
    }
}
