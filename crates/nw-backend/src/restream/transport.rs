//! How a client asks for its RTP (`Transport` header, RFC 2326 section
//! 12.39) and the UDP sockets that send it.
//!
//! Supported: unicast RTP over the RTSP connection (`RTP/AVP/TCP`,
//! interleaved channels) and over UDP (`RTP/AVP[/UDP]`, the client's port
//! pair). Multicast and recording are not. UDP goes only to the address
//! the RTSP connection comes from, whatever `destination` says, so the
//! server cannot be made to send a stream to a third party.

use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};

/// What a client asked for, as the server will deliver it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Requested {
    /// Interleaved channels (RTP, RTCP); `None`: the server picks.
    Tcp { interleaved: Option<(u8, u8)> },
    /// The client's RTP and RTCP ports.
    Udp { client_ports: (u16, u16) },
}

/// `a-b` or `a` (then `b` is `a + 1`).
fn pair<T>(text: &str) -> Option<(T, T)>
where
    T: std::str::FromStr + Copy + TryFrom<u32>,
    u32: From<T>,
{
    match text.split_once('-') {
        Some((a, b)) => Some((a.trim().parse().ok()?, b.trim().parse().ok()?)),
        None => {
            let a: T = text.trim().parse().ok()?;
            let b = T::try_from(u32::from(a).checked_add(1)?).ok()?;
            Some((a, b))
        }
    }
}

/// One alternative of a `Transport` header, if the server supports it.
fn alternative(spec: &str) -> Option<Requested> {
    let mut params = spec.split(';').map(str::trim);
    let protocol = params.next()?.to_ascii_uppercase();
    let tcp = match protocol.as_str() {
        "RTP/AVP" | "RTP/AVP/UDP" => false,
        "RTP/AVP/TCP" => true,
        _ => return None,
    };
    let mut interleaved = None;
    let mut client_ports = None;
    for param in params {
        let (name, value) = param.split_once('=').unwrap_or((param, ""));
        let value = value.trim().trim_matches('"');
        match name.trim().to_ascii_lowercase().as_str() {
            "multicast" => return None,
            "mode" if !value.to_ascii_uppercase().contains("PLAY") => return None,
            "interleaved" => interleaved = Some(pair::<u8>(value)?),
            "client_port" => {
                let ports = pair::<u16>(value)?;
                if ports.0 == 0 || ports.1 == 0 {
                    return None;
                }
                client_ports = Some(ports);
            }
            _ => {}
        }
    }
    if tcp {
        Some(Requested::Tcp { interleaved })
    } else {
        client_ports.map(|client_ports| Requested::Udp { client_ports })
    }
}

/// The first alternative of a `Transport` header the server supports.
pub fn choose(header: &str) -> Option<Requested> {
    header.split(',').take(8).find_map(alternative)
}

/// The `Transport` answer for interleaved channels.
pub fn tcp_reply(channels: (u8, u8), ssrc: u32) -> String {
    format!(
        "RTP/AVP/TCP;unicast;interleaved={}-{};ssrc={ssrc:08X}",
        channels.0, channels.1
    )
}

/// The `Transport` answer for UDP.
pub fn udp_reply(client: (u16, u16), server: (u16, u16), ssrc: u32) -> String {
    format!(
        "RTP/AVP;unicast;client_port={}-{};server_port={}-{};ssrc={ssrc:08X}",
        client.0, client.1, server.0, server.1
    )
}

/// One track's UDP sockets: RTP from an even port, RTCP from the next.
///
/// They are plain non-blocking sockets, not Tokio ones: a Tokio socket's
/// `try_send_to` refuses to send until the runtime has seen the socket
/// become writable, so the first packets after a `SETUP` could be dropped
/// for no reason (and a single-threaded runtime that never yields between
/// the bind and the send drops them all). Sending and draining here never
/// wait: a full send buffer drops the packet, an empty receive buffer
/// returns at once.
#[derive(Debug)]
pub struct UdpPair {
    rtp: UdpSocket,
    rtcp: UdpSocket,
    pub server_ports: (u16, u16),
    rtp_to: SocketAddr,
    rtcp_to: SocketAddr,
    peer: IpAddr,
}

/// Send buffer asked for on each socket, so a large keyframe fits (the
/// system may cap it lower).
const SEND_BUFFER: usize = 4 * 1024 * 1024;

/// A non-blocking UDP socket on `address`.
fn bind_nonblocking(address: SocketAddr) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind(address)?;
    socket.set_nonblocking(true)?;
    let _ = socket2::SockRef::from(&socket).set_send_buffer_size(SEND_BUFFER);
    Ok(socket)
}

impl UdpPair {
    /// Sockets on `local` (the address the RTSP connection reached) sending
    /// to `peer`'s `client_ports`.
    pub async fn bind(local: IpAddr, peer: IpAddr, client_ports: (u16, u16)) -> io::Result<Self> {
        for _ in 0..32 {
            let rtp = bind_nonblocking(SocketAddr::new(local, 0))?;
            let port = rtp.local_addr()?.port();
            if port % 2 != 0 || port == u16::MAX {
                continue;
            }
            let Ok(rtcp) = bind_nonblocking(SocketAddr::new(local, port + 1)) else {
                continue;
            };
            return Ok(Self {
                rtp,
                rtcp,
                server_ports: (port, port + 1),
                rtp_to: SocketAddr::new(peer, client_ports.0),
                rtcp_to: SocketAddr::new(peer, client_ports.1),
                peer,
            });
        }
        Err(io::Error::other("no free UDP port pair"))
    }

    /// Send one RTP packet; dropped when the socket is busy (never waits).
    /// `false`: it was not sent.
    pub fn send_rtp(&self, packet: &[u8]) -> bool {
        self.rtp.send_to(packet, self.rtp_to).is_ok()
    }

    /// Send one RTCP packet; dropped when the socket is busy.
    pub fn send_rtcp(&self, packet: &[u8]) {
        let _ = self.rtcp.send_to(packet, self.rtcp_to);
    }

    /// Read what the client sent to the RTCP port (receiver reports);
    /// whether anything came from it. Never waits.
    pub fn drain_rtcp(&self) -> bool {
        let mut buf = [0u8; 1500];
        let mut heard = false;
        for _ in 0..64 {
            match self.rtcp.recv_from(&mut buf) {
                Ok((_, from)) => heard |= from.ip() == self.peer,
                Err(_) => break,
            }
        }
        heard
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tcp_and_udp_requests_are_understood() {
        assert_eq!(
            choose("RTP/AVP/TCP;unicast;interleaved=0-1"),
            Some(Requested::Tcp {
                interleaved: Some((0, 1))
            })
        );
        assert_eq!(
            choose("RTP/AVP/TCP;unicast"),
            Some(Requested::Tcp { interleaved: None })
        );
        assert_eq!(
            choose("RTP/AVP;unicast;client_port=5000-5001"),
            Some(Requested::Udp {
                client_ports: (5000, 5001)
            })
        );
        assert_eq!(
            choose("rtp/avp/udp;unicast;client_port=6970;mode=\"PLAY\""),
            Some(Requested::Udp {
                client_ports: (6970, 6971)
            })
        );
        assert_eq!(
            choose("RTP/AVP/TCP;interleaved=4"),
            Some(Requested::Tcp {
                interleaved: Some((4, 5))
            })
        );
    }

    #[test]
    fn the_first_supported_alternative_wins() {
        assert_eq!(
            choose(
                "RTP/AVP;multicast;port=7000-7001, RTP/AVP/TCP;unicast;interleaved=2-3, \
                 RTP/AVP;unicast;client_port=5000-5001"
            ),
            Some(Requested::Tcp {
                interleaved: Some((2, 3))
            })
        );
    }

    #[test]
    fn multicast_recording_and_broken_requests_are_refused() {
        for header in [
            "RTP/AVP;multicast",
            "RTP/AVP;unicast",
            "RTP/AVP;unicast;client_port=0-1",
            "RTP/AVP;unicast;client_port=x-y",
            "RTP/AVP;unicast;client_port=65535",
            "RTP/AVP/TCP;interleaved=255",
            "RTP/AVP/TCP;interleaved=300-301",
            "RTP/AVP/TCP;mode=record",
            "RAW/RAW/UDP;unicast;client_port=5000-5001",
            "",
            "ö;;;=",
        ] {
            assert_eq!(choose(header), None, "{header}");
        }
    }

    #[test]
    fn replies_name_the_channels_and_ports() {
        assert_eq!(
            tcp_reply((0, 1), 0xab),
            "RTP/AVP/TCP;unicast;interleaved=0-1;ssrc=000000AB"
        );
        assert_eq!(
            udp_reply((5000, 5001), (40000, 40001), 1),
            "RTP/AVP;unicast;client_port=5000-5001;server_port=40000-40001;ssrc=00000001"
        );
    }

    /// The next datagram on `socket`, failing the test instead of waiting
    /// for ever when none comes.
    async fn receive(socket: &tokio::net::UdpSocket, buf: &mut [u8]) -> (usize, SocketAddr) {
        tokio::time::timeout(std::time::Duration::from_secs(5), socket.recv_from(buf))
            .await
            .expect("a datagram within 5 s")
            .unwrap()
    }

    /// Sending right after the bind, with no chance for the runtime to run
    /// in between (a single-threaded test runtime), must still send: the
    /// packets used to be dropped there and the client waited for ever.
    #[tokio::test]
    async fn a_udp_pair_sends_to_the_client_and_hears_its_reports() {
        let localhost: IpAddr = "127.0.0.1".parse().unwrap();
        let client_rtp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let client_rtcp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let ports = (
            client_rtp.local_addr().unwrap().port(),
            client_rtcp.local_addr().unwrap().port(),
        );
        let pair = UdpPair::bind(localhost, localhost, ports).await.unwrap();
        assert_eq!(pair.server_ports.0 % 2, 0);
        assert_eq!(pair.server_ports.1, pair.server_ports.0 + 1);
        pair.send_rtp(&[1, 2, 3]);
        pair.send_rtcp(&[4]);
        let mut buf = [0u8; 16];
        let (n, from) = receive(&client_rtp, &mut buf).await;
        assert_eq!(&buf[..n], &[1, 2, 3]);
        assert_eq!(from.port(), pair.server_ports.0);
        let (n, _) = receive(&client_rtcp, &mut buf).await;
        assert_eq!(&buf[..n], &[4]);
        assert!(!pair.drain_rtcp());
        client_rtcp
            .send_to(&[0x81, 201], ("127.0.0.1", pair.server_ports.1))
            .await
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut heard = false;
        while !heard && std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            heard = pair.drain_rtcp();
        }
        assert!(heard, "the receiver report reached the RTCP port");
        // Drained: nothing more to hear.
        assert!(!pair.drain_rtcp());
    }

    #[tokio::test]
    async fn a_report_from_another_address_is_not_a_sign_of_life() {
        let localhost: IpAddr = "127.0.0.1".parse().unwrap();
        let elsewhere: IpAddr = "127.0.0.2".parse().unwrap();
        // The pair sends to (and listens for) 127.0.0.2; the report comes
        // from 127.0.0.1.
        let pair = UdpPair::bind(localhost, elsewhere, (5000, 5001))
            .await
            .unwrap();
        let stranger = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        stranger
            .send_to(&[0x81, 201], ("127.0.0.1", pair.server_ports.1))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!pair.drain_rtcp());
    }
}
