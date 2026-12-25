//! What the server streams from: a [`MediaSource`] describes its tracks
//! and hands each client the same RTP packets through a [`Fanout`].
//!
//! A source packetizes once, whatever the number of clients, and runs only
//! while it is wanted: while a client is attached, for
//! [`DESCRIBE_LINGER`] after a `DESCRIBE` that no `SETUP` followed, and for
//! [`LINGER`] after the last client left (so a player reconnecting at once
//! does not restart it).
//!
//! Isolation: the fanout is a bounded broadcast ring. Sending never waits
//! for a client; a client that falls behind loses the oldest batches (its
//! session then waits for the next keyframe), never anyone else's, and a
//! source never slows down whatever feeds it.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use tokio::sync::{broadcast, watch};

use super::rtp::Payload;

/// How long a source stays up after its last client left.
pub const LINGER: Duration = Duration::from_secs(2);
/// How long a `DESCRIBE` alone keeps a source up.
pub const DESCRIBE_LINGER: Duration = Duration::from_secs(10);
/// Batches a fanout keeps for clients that fall behind.
pub const FANOUT_CAPACITY: usize = 512;
/// Longest a `DESCRIBE` waits for a source to know its tracks.
pub const DESCRIBE_TIMEOUT: Duration = Duration::from_secs(8);

/// A track's codec, with what its SDP needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Codec {
    /// Parameter sets (SPS, PPS) without start codes.
    H264 {
        parameter_sets: Vec<Vec<u8>>,
    },
    /// Parameter sets (VPS, SPS, PPS) without start codes.
    H265 {
        parameter_sets: Vec<Vec<u8>>,
    },
    Vp8,
    /// `config`: the AudioSpecificConfig.
    Aac {
        config: Vec<u8>,
        rate: u32,
        channels: u8,
    },
    Pcmu {
        rate: u32,
        channels: u8,
    },
    Pcma {
        rate: u32,
        channels: u8,
    },
}

impl Codec {
    pub fn is_video(&self) -> bool {
        matches!(self, Codec::H264 { .. } | Codec::H265 { .. } | Codec::Vp8)
    }

    pub fn clock_rate(&self) -> u32 {
        match self {
            Codec::H264 { .. } | Codec::H265 { .. } | Codec::Vp8 => 90_000,
            Codec::Aac { rate, .. } | Codec::Pcmu { rate, .. } | Codec::Pcma { rate, .. } => {
                (*rate).max(1)
            }
        }
    }

    pub fn payload(&self) -> Payload {
        match self {
            Codec::H264 { .. } => Payload::H264,
            Codec::H265 { .. } => Payload::H265,
            Codec::Vp8 => Payload::Vp8,
            Codec::Aac { .. } => Payload::Aac,
            Codec::Pcmu { channels, .. } | Codec::Pcma { channels, .. } => Payload::G711 {
                channels: *channels,
            },
        }
    }

    /// A short name for status and logs: `H.264`, `AAC`, …
    pub fn label(&self) -> &'static str {
        match self {
            Codec::H264 { .. } => "H.264",
            Codec::H265 { .. } => "H.265",
            Codec::Vp8 => "VP8",
            Codec::Aac { .. } => "AAC",
            Codec::Pcmu { .. } => "G.711 μ-law",
            Codec::Pcma { .. } => "G.711 A-law",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub codec: Codec,
    pub payload_type: u8,
    /// The SSRC of its packets (the `Transport` answer names it).
    pub ssrc: u32,
}

/// A source's tracks; the video track comes first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamDescription {
    pub tracks: Vec<Track>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchKind {
    Rtp,
    Rtcp,
    /// The source stopped or changed its tracks: sessions end, and players
    /// reconnect and describe it again.
    End,
}

/// One frame's packets for one track (or an RTCP report).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    pub track: usize,
    pub kind: BatchKind,
    /// A video keyframe: a client can start here.
    pub keyframe: bool,
    pub packets: Vec<Vec<u8>>,
}

impl Batch {
    pub fn rtp(track: usize, keyframe: bool, packets: Vec<Vec<u8>>) -> Self {
        Self {
            track,
            kind: BatchKind::Rtp,
            keyframe,
            packets,
        }
    }

    pub fn rtcp(track: usize, report: Vec<u8>) -> Self {
        Self {
            track,
            kind: BatchKind::Rtcp,
            keyframe: false,
            packets: vec![report],
        }
    }

    pub fn end() -> Self {
        Self {
            track: 0,
            kind: BatchKind::End,
            keyframe: false,
            packets: Vec::new(),
        }
    }
}

/// Where a source is in describing itself.
#[derive(Debug, Clone)]
pub enum Described {
    Pending,
    Ready(Arc<StreamDescription>),
    Failed(String),
}

/// A client's place at a source. Dropping it detaches.
pub struct Attachment {
    pub receiver: broadcast::Receiver<Arc<Batch>>,
    _detach: Detach,
}

struct Detach(Arc<Fanout>);

impl Drop for Detach {
    fn drop(&mut self) {
        self.0.detach();
    }
}

/// Something the server can stream.
pub trait MediaSource: Send + Sync {
    /// The source's tracks, starting it if it is not running (waits up to
    /// [`DESCRIBE_TIMEOUT`]). Keeps it up for [`DESCRIBE_LINGER`].
    fn describe(&self) -> BoxFuture<'_, Result<Arc<StreamDescription>, String>>;
    /// Its clients and packets.
    fn fanout(&self) -> &Arc<Fanout>;
    /// Start receiving its packets.
    fn attach(&self) -> Attachment {
        self.fanout().attach()
    }
    /// Clients attached now.
    fn clients(&self) -> usize {
        self.fanout().clients()
    }
    /// What encodes it, for composite views (status shows it).
    fn encoder(&self) -> Option<String> {
        None
    }
    /// Why a composite view could not be made (status shows it).
    fn problem(&self) -> Option<String> {
        None
    }
}

struct Inner {
    attached: usize,
    hold_until: Option<Instant>,
    running: bool,
    starts: u64,
    finishes: u64,
}

impl Inner {
    fn wanted(&self, now: Instant) -> bool {
        self.attached > 0 || self.hold_until.is_some_and(|until| now < until)
    }
}

/// Most batches, and bytes, of the start-up GOP a fanout keeps; a longer
/// GOP is not kept (clients then wait for the next keyframe).
const GOP_MAX_BATCHES: usize = 400;
const GOP_MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default)]
struct Gop {
    batches: Vec<Arc<Batch>>,
    bytes: usize,
}

/// A source's clients and its running state: what every source shares.
pub struct Fanout {
    tx: broadcast::Sender<Arc<Batch>>,
    described: watch::Sender<Described>,
    inner: Mutex<Inner>,
    gop: Mutex<Gop>,
    linger: Duration,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

/// A random number (an SSRC, a first sequence number or timestamp).
pub fn random_u32() -> u32 {
    let mut bytes = [0u8; 4];
    if getrandom::getrandom(&mut bytes).is_err() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        return now ^ 0x5bd1_e995;
    }
    u32::from_be_bytes(bytes)
}

impl Fanout {
    pub fn new() -> Arc<Self> {
        Self::with_linger(LINGER)
    }

    /// With another linger after the last client (tests).
    pub fn with_linger(linger: Duration) -> Arc<Self> {
        let (tx, _) = broadcast::channel(FANOUT_CAPACITY);
        let (described, _) = watch::channel(Described::Pending);
        Arc::new(Self {
            tx,
            described,
            inner: Mutex::new(Inner {
                attached: 0,
                hold_until: None,
                running: false,
                starts: 0,
                finishes: 0,
            }),
            gop: Mutex::default(),
            linger,
        })
    }

    pub fn attach(self: &Arc<Self>) -> Attachment {
        let receiver = self.tx.subscribe();
        lock(&self.inner).attached += 1;
        Attachment {
            receiver,
            _detach: Detach(Arc::clone(self)),
        }
    }

    fn detach(&self) {
        let mut inner = lock(&self.inner);
        inner.attached = inner.attached.saturating_sub(1);
        if inner.attached == 0 {
            let until = Instant::now() + self.linger;
            inner.hold_until = Some(inner.hold_until.map_or(until, |held| held.max(until)));
        }
    }

    /// Keep the source up for `how_long` from now, client or not.
    pub fn hold(&self, how_long: Duration) {
        let until = Instant::now() + how_long;
        let mut inner = lock(&self.inner);
        inner.hold_until = Some(inner.hold_until.map_or(until, |held| held.max(until)));
    }

    pub fn clients(&self) -> usize {
        lock(&self.inner).attached
    }

    pub fn running(&self) -> bool {
        lock(&self.inner).running
    }

    /// How many times the source was started.
    pub fn starts(&self) -> u64 {
        lock(&self.inner).starts
    }

    /// How many times the source ended on its own ([`Self::finish`]).
    pub fn finishes(&self) -> u64 {
        lock(&self.inner).finishes
    }

    pub fn wanted(&self) -> bool {
        lock(&self.inner).wanted(Instant::now())
    }

    /// Claim the start of the source: `true` when it was not running and
    /// the caller must now start it.
    pub fn start(&self) -> bool {
        let mut inner = lock(&self.inner);
        if inner.running {
            return false;
        }
        inner.running = true;
        inner.starts += 1;
        self.described.send_replace(Described::Pending);
        *lock(&self.gop) = Gop::default();
        true
    }

    /// For the source's own task: stop if nobody wants it any more (`true`:
    /// it must end now). Decided under the lock, so a client arriving at
    /// the same moment starts it again instead of finding it ending.
    pub fn finish_if_unwanted(&self) -> bool {
        let mut inner = lock(&self.inner);
        if inner.wanted(Instant::now()) {
            return false;
        }
        inner.running = false;
        self.described.send_replace(Described::Pending);
        *lock(&self.gop) = Gop::default();
        true
    }

    /// For the source's own task: it ended on its own (`error`: why it could
    /// not go on). Its clients' sessions end.
    pub fn finish(&self, error: Option<String>) {
        let mut inner = lock(&self.inner);
        inner.running = false;
        inner.finishes += 1;
        self.described.send_replace(match error {
            Some(error) => Described::Failed(error),
            None => Described::Pending,
        });
        drop(inner);
        *lock(&self.gop) = Gop::default();
        let _ = self.tx.send(Arc::new(Batch::end()));
    }

    pub fn set_described(&self, description: StreamDescription) {
        self.described
            .send_replace(Described::Ready(Arc::new(description)));
    }

    /// The description now, if ready.
    pub fn description(&self) -> Option<Arc<StreamDescription>> {
        match &*self.described.borrow() {
            Described::Ready(description) => Some(Arc::clone(description)),
            _ => None,
        }
    }

    /// Hand `batch` to every attached client; never waits. A keyframe batch
    /// starts the kept GOP again.
    pub fn send(&self, batch: Batch) {
        let batch = Arc::new(batch);
        // Kept and sent under one lock, so `resume` sees each batch either
        // in the GOP or in its receiver, never both or neither.
        let mut gop = lock(&self.gop);
        if batch.kind == BatchKind::Rtp {
            let size: usize = batch.packets.iter().map(Vec::len).sum();
            if batch.keyframe {
                gop.batches.clear();
                gop.bytes = 0;
            }
            if batch.keyframe || !gop.batches.is_empty() {
                if gop.batches.len() >= GOP_MAX_BATCHES || gop.bytes + size > GOP_MAX_BYTES {
                    *gop = Gop::default();
                } else {
                    gop.batches.push(Arc::clone(&batch));
                    gop.bytes += size;
                }
            }
        }
        let _ = self.tx.send(batch);
    }

    /// The batches since the last keyframe.
    pub fn gop(&self) -> Vec<Arc<Batch>> {
        lock(&self.gop).batches.clone()
    }

    /// For a client starting to play: a receiver of what comes from now on,
    /// and the batches since the last keyframe that come just before it
    /// (empty when none is kept: the client waits for the next keyframe).
    pub fn resume(&self) -> (broadcast::Receiver<Arc<Batch>>, Vec<Arc<Batch>>) {
        let gop = lock(&self.gop);
        (self.tx.subscribe(), gop.batches.clone())
    }

    /// The description, waiting up to `timeout` for the source to know it.
    pub async fn wait_described(
        &self,
        timeout: Duration,
    ) -> Result<Arc<StreamDescription>, String> {
        let mut rx = self.described.subscribe();
        let waited = tokio::time::timeout(
            timeout,
            rx.wait_for(|described| !matches!(described, Described::Pending)),
        )
        .await;
        match waited {
            Ok(Ok(described)) => match &*described {
                Described::Ready(description) => Ok(Arc::clone(description)),
                Described::Failed(error) => Err(error.clone()),
                Described::Pending => Err("the stream is not ready".into()),
            },
            Ok(Err(_)) => Err("the stream stopped".into()),
            Err(_) => Err("the stream did not start in time".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fanout_is_wanted_while_attached_and_for_its_linger_after() {
        let fanout = Fanout::with_linger(Duration::from_millis(50));
        assert!(!fanout.wanted());
        assert!(fanout.start());
        assert!(!fanout.start(), "claimed once");
        let first = fanout.attach();
        let second = fanout.attach();
        assert_eq!(fanout.clients(), 2);
        drop(first);
        assert!(fanout.wanted());
        drop(second);
        assert_eq!(fanout.clients(), 0);
        assert!(fanout.wanted(), "lingers");
        assert!(!fanout.finish_if_unwanted());
        std::thread::sleep(Duration::from_millis(80));
        assert!(!fanout.wanted());
        assert!(fanout.finish_if_unwanted());
        assert!(!fanout.running());
        assert!(fanout.start(), "and starts again");
        assert_eq!(fanout.starts(), 2);
    }

    #[test]
    fn a_describe_hold_keeps_it_wanted() {
        let fanout = Fanout::with_linger(Duration::ZERO);
        fanout.hold(Duration::from_millis(40));
        assert!(fanout.wanted());
        std::thread::sleep(Duration::from_millis(60));
        assert!(!fanout.wanted());
    }

    #[test]
    fn a_slow_client_loses_its_oldest_batches_and_never_blocks_the_sender() {
        let fanout = Fanout::new();
        let mut slow = fanout.attach();
        for i in 0..(FANOUT_CAPACITY + 10) {
            fanout.send(Batch::rtp(0, i % 10 == 0, vec![vec![i as u8]]));
        }
        assert!(matches!(
            slow.receiver.try_recv(),
            Err(broadcast::error::TryRecvError::Lagged(10))
        ));
        assert!(slow.receiver.try_recv().is_ok());
    }

    #[test]
    fn the_gop_since_the_last_keyframe_is_kept() {
        let fanout = Fanout::new();
        fanout.send(Batch::rtp(0, false, vec![vec![1]]));
        assert!(fanout.gop().is_empty(), "nothing before a keyframe");
        fanout.send(Batch::rtp(0, true, vec![vec![2]]));
        fanout.send(Batch::rtp(1, false, vec![vec![3]]));
        fanout.send(Batch::rtcp(0, vec![4]));
        fanout.send(Batch::rtp(0, false, vec![vec![5]]));
        let kept: Vec<u8> = fanout.gop().iter().map(|b| b.packets[0][0]).collect();
        assert_eq!(kept, [2, 3, 5], "RTCP is not kept");
        fanout.send(Batch::rtp(0, true, vec![vec![6]]));
        assert_eq!(fanout.gop().len(), 1);
        // Too long a GOP is dropped, not kept growing.
        for _ in 0..GOP_MAX_BATCHES {
            fanout.send(Batch::rtp(0, false, vec![vec![7]]));
        }
        assert!(fanout.gop().is_empty());
        assert!(fanout.start());
        fanout.send(Batch::rtp(0, true, vec![vec![8]]));
        fanout.finish(None);
        assert!(fanout.gop().is_empty(), "a stopped source keeps nothing");
    }

    #[test]
    fn resuming_hands_the_gop_then_exactly_what_follows() {
        let fanout = Fanout::new();
        fanout.send(Batch::rtp(0, true, vec![vec![1]]));
        fanout.send(Batch::rtp(0, false, vec![vec![2]]));
        let (mut receiver, gop) = fanout.resume();
        fanout.send(Batch::rtp(0, false, vec![vec![3]]));
        let early: Vec<u8> = gop.iter().map(|b| b.packets[0][0]).collect();
        assert_eq!(early, [1, 2]);
        assert_eq!(receiver.try_recv().unwrap().packets[0][0], 3);
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn describing_waits_for_the_source_or_its_failure() {
        let fanout = Fanout::new();
        assert!(fanout.start());
        let waiter = {
            let fanout = Arc::clone(&fanout);
            tokio::spawn(async move { fanout.wait_described(Duration::from_secs(5)).await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        fanout.set_described(StreamDescription { tracks: Vec::new() });
        assert!(waiter.await.unwrap().is_ok());
        assert!(fanout.description().is_some());
        fanout.finish(Some("camera not found".into()));
        assert_eq!(
            fanout
                .wait_described(Duration::from_secs(1))
                .await
                .unwrap_err(),
            "camera not found"
        );
        assert!(fanout.start());
        assert!(fanout
            .wait_described(Duration::from_millis(30))
            .await
            .unwrap_err()
            .contains("in time"));
    }

    #[test]
    fn codecs_know_their_rates_and_payloads() {
        let aac = Codec::Aac {
            config: vec![0x14, 0x08],
            rate: 16_000,
            channels: 1,
        };
        assert_eq!(aac.clock_rate(), 16_000);
        assert!(!aac.is_video());
        assert_eq!(Codec::Vp8.clock_rate(), 90_000);
        assert_eq!(
            Codec::Pcma {
                rate: 8000,
                channels: 2
            }
            .payload(),
            Payload::G711 { channels: 2 }
        );
        assert_ne!(random_u32(), random_u32());
    }
}
