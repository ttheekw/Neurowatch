//! Camera discovery wire types, shared by the node and every UI.
//!
//! The node that owns the cameras runs discovery; the desktop asks it over
//! local JSON-RPC and the web portal through the node's configuration
//! channel. Candidates and streams are named by short-lived opaque ids: a UI
//! never sends a device or stream URL back to the node, and the node resolves
//! the real addresses from its own scan cache.

use serde::{Deserialize, Serialize};

/// Version of the `camera.discovery.*` request/result contract.
pub const DISCOVERY_PROTOCOL_VERSION: u32 = 1;
/// Most IPv4 addresses one search may probe.
pub const MAX_SCAN_ADDRESSES: u32 = 1024;

/// How a configured camera was found, kept so the same device and channel
/// are recognised by later searches. An NVR answers with one endpoint
/// reference for many channels, so `source` (the media profile token)
/// distinguishes its streams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryIdentity {
    /// WS-Discovery endpoint reference, e.g. `urn:uuid:…`.
    pub endpoint_reference: String,
    /// ONVIF media profile token of the main stream, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// A network interface a search can run on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveryInterface {
    /// Stable for the node's lifetime: the interface name.
    pub id: String,
    pub name: String,
    /// The interface's IPv4 address.
    pub address: String,
    pub prefix: u8,
    /// The network it is on, e.g. `192.168.1.0/24`.
    pub cidr: String,
    /// The interface of the default route: what `scope: "current"` searches.
    pub primary: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScanStatus {
    Running,
    Complete,
    Cancelled,
    Failed,
}

/// What adding a candidate would mean.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateState {
    /// Answers device queries without a password.
    Ready,
    /// Answers discovery but asks for a username and password.
    CredentialsNeeded,
    /// Same discovery identity or stream URL as a configured camera.
    AlreadyAdded,
    /// Same device or address as a configured camera, but maybe another stream.
    PossibleMatch,
    /// Answered discovery but its device service could not be reached.
    Unavailable,
}

/// A configured camera a candidate matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraRef {
    pub id: String,
    pub name: String,
}

/// One device that answered a search. Only what the device itself reported.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiscoveryCandidate {
    pub candidate_id: String,
    /// IPv4 address the device answered from, for display.
    pub address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manufacturer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub firmware: Option<String>,
    pub state: CandidateState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_camera: Option<CameraRef>,
    /// The device's WS-Discovery endpoint reference, stored with a camera
    /// added from it (see [`DiscoveryIdentity`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_reference: Option<String>,
    /// How the device was found: `onvif` (it speaks ONVIF), `sadp`
    /// (Hikvision's discovery, UDP 37020), `dahua` (Dahua's `DHDiscover`,
    /// UDP 37810), `xiongmai` (the Xiongmai / XMeye discovery, UDP 34569),
    /// `rtsp` (its RTSP port answered). A device several methods found, by
    /// address or by MAC address, lists each of them once.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub found_by: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mac: Option<String>,
    /// `false` for a device that must be activated (its admin password set,
    /// with its maker's tool or web page) before it can be added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activated: Option<bool>,
    /// `false` for a Dahua device that was never initialised (its admin
    /// password set): the Dahua form of `activated`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initialized: Option<bool>,
    /// The subnet mask, gateway and DHCP setting the device reported in its
    /// maker's discovery answer, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subnet_mask: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dhcp_enabled: Option<bool>,
    /// Heard on the recorder's local link, but its address is on another
    /// network: the recorder cannot reach it until its address changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub wrong_subnet: bool,
    /// The recorder's own address and prefix on the searched network
    /// (`192.168.50.10/24`), for a wrong-subnet device's explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorder_network: Option<String>,
    /// Whether NeuroWatch can give a wrong-subnet device an address on the
    /// recorder's network itself (see [`IpFixSupport`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip_fix_support: Option<IpFixSupport>,
    /// Answers RTSP, but the node does not know its stream addresses: it can
    /// only be added with a typed stream URL.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stream_url_needed: bool,
    /// A short explanation for the operator, e.g. why it cannot be added yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Whether the camera can pan, tilt or zoom: from its ONVIF media
    /// profiles once its streams were read; unknown otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ptz_supported: Option<bool>,
}

/// A search and what it found so far.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanResults {
    pub scan_id: String,
    pub status: ScanStatus,
    /// What was searched, normalized, e.g. `10.0.10.0/24` or
    /// `192.168.1.10-50, 192.168.1.64`.
    pub scope: String,
    /// Progress through the addresses probed one by one (a WS-Discovery
    /// probe and an RTSP port check each), and how many there are.
    pub probed: u32,
    pub total: u32,
    pub candidates: Vec<DiscoveryCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One stream a device offers, named by an opaque id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamChoice {
    pub stream_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
    /// The codec of the sound the stream carries (`AAC`, `G.711`…), when
    /// the camera says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    /// Its sample rate in Hz, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_sample_rate: Option<u32>,
    /// The ONVIF profile token: the `source` of a [`DiscoveryIdentity`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// The stream URL, without credentials. Local desktop answers only; the
    /// node leaves it out of every answer sent to the web portal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Whether a wrong-subnet device's address can be changed from NeuroWatch
/// (`camera.discovery.ip_fix*`, local desktop only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpFixSupport {
    /// Its maker's discovery protocol can change it, with its admin password.
    Supported,
    /// Its maker's discovery finds it, but NeuroWatch does not change its
    /// address yet: use the maker's tool or the camera's web page.
    DiscoveryOnly,
    /// It must be activated (or initialised) with its admin password first.
    NeedsActivation,
}

/// What an address change asks for: a fixed address, or DHCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpFixMode {
    Static,
    Dhcp,
}

/// What `camera.discovery.ip_fix_plan` proposes for one wrong-subnet device:
/// shown to the operator, who confirms it (or edits the address) first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpFixPlan {
    pub candidate_id: String,
    /// The camera family, e.g. `Hikvision / Annke / EZVIZ`.
    pub family: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub mac: String,
    pub current_address: String,
    /// The recorder's own address and prefix, e.g. `192.168.50.10/24`.
    pub recorder_network: String,
    /// The next free address on the recorder's network, its mask and the
    /// gateway to give the camera.
    pub proposed_address: String,
    pub subnet_mask: String,
    pub gateway: String,
    /// The modes this family supports from NeuroWatch.
    pub modes: Vec<IpFixMode>,
    /// The most times NeuroWatch sends one password to this camera in ten
    /// minutes (shared with the camera checks of the same address) before
    /// it stops, so the camera does not lock its account.
    pub max_attempts: u32,
    /// What is sent, in plain words: the password goes over the local
    /// network the way the maker's own tool sends it.
    pub how: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IpFixState {
    Running,
    Succeeded,
    /// The camera refused the password, or the change.
    Refused,
    /// No answer in time, or the request could not be sent.
    Failed,
    Cancelled,
}

/// An address change as it runs (`camera.discovery.ip_fix_status`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpFixStatus {
    pub fix_id: String,
    pub state: IpFixState,
    pub mac: String,
    pub mode: IpFixMode,
    /// The address asked for (static), when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_address: Option<String>,
    /// What happened, in plain words.
    pub message: String,
}
