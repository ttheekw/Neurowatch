//! Request freshness without clocks, and the replay cache.
//!
//! The recorder keeps a random 16-byte value `rn`, new at every start and
//! every 120 s on a monotonic clock, and accepts the current and the two
//! previous values. A request carries the `rn` it was made with; the
//! recorder's wall clock (which the cloud can move) plays no part. A
//! restart makes every earlier request stale.
//!
//! The replay cache is keyed by `(device key, request id)`. Only requests
//! whose signature verified ([`VerifiedRequest`]) from a device on the
//! approved list ([`DeviceRecord`]) are admitted, so an unknown key can
//! never fill it. An entry is dropped when its `rn` leaves the window, and
//! one device holds at most [`MAX_REPLAY_PER_DEVICE`] entries: a busy
//! device is refused, others are not affected.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use super::envelope::VerifiedRequest;
use super::ops::DeviceRecord;
use super::wire;

pub const RN_BYTES: usize = 16;
/// How often `rn` changes.
pub const RN_ROTATION: Duration = Duration::from_secs(120);
/// How many `rn` values are accepted: the current one and two previous.
pub const RN_WINDOW: u64 = 3;
/// Most requests one device may have in the replay cache.
pub const MAX_REPLAY_PER_DEVICE: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FreshnessError {
    /// Made with an `rn` no longer accepted; `current` is sent back so the
    /// browser can retry once.
    #[error("the request is stale")]
    Stale { current: [u8; RN_BYTES] },
    #[error("the request was already used")]
    Replayed,
    #[error("this device has too many requests in flight")]
    DeviceBusy,
    #[error("the system's random numbers are not available")]
    NoRandomness,
    /// The request's key is not the approved device given with it.
    #[error("the device is not approved on this recorder")]
    NotApproved,
}

impl FreshnessError {
    /// The reply code.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Stale { .. } => "stale",
            Self::Replayed => "replayed",
            Self::DeviceBusy => "device_busy",
            Self::NoRandomness => "no_randomness",
            Self::NotApproved => "device_not_approved",
        }
    }
}

/// A new random `rn`.
pub fn random_rn() -> Result<[u8; RN_BYTES], FreshnessError> {
    let mut rn = [0u8; RN_BYTES];
    getrandom::getrandom(&mut rn).map_err(|_| FreshnessError::NoRandomness)?;
    Ok(rn)
}

/// The accepted `rn` values, each with its epoch (one per rotation).
#[derive(Debug, Clone)]
pub struct Freshness {
    /// Oldest first; never empty; at most [`RN_WINDOW`] values.
    values: VecDeque<(u64, [u8; RN_BYTES])>,
    epoch: u64,
    rotated_at: Instant,
}

impl Freshness {
    /// A random first value, made at `at`.
    pub fn new(at: Instant) -> Result<Self, FreshnessError> {
        Ok(Self::with_value(random_rn()?, at))
    }

    /// A given first value (tests and vectors).
    pub fn with_value(rn: [u8; RN_BYTES], at: Instant) -> Self {
        let mut values = VecDeque::with_capacity(3);
        values.push_back((0, rn));
        Self {
            values,
            epoch: 0,
            rotated_at: at,
        }
    }

    /// The value sent with every pull.
    pub fn current(&self) -> [u8; RN_BYTES] {
        self.values
            .back()
            .map(|(_, rn)| *rn)
            .unwrap_or([0u8; RN_BYTES])
    }

    /// The current value's epoch.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// The oldest epoch still accepted.
    pub fn oldest_epoch(&self) -> u64 {
        self.epoch.saturating_sub(RN_WINDOW - 1)
    }

    /// The accepted values, oldest first.
    pub fn window(&self) -> Vec<[u8; RN_BYTES]> {
        self.values.iter().map(|(_, rn)| *rn).collect()
    }

    /// Rotate with random values as many times as 120 s periods have
    /// passed since the last rotation. Returns whether anything changed.
    pub fn refresh(&mut self, at: Instant) -> Result<bool, FreshnessError> {
        self.refresh_with(at, random_rn)
    }

    /// [`Self::refresh`] with values from `next` (tests).
    pub fn refresh_with(
        &mut self,
        at: Instant,
        mut next: impl FnMut() -> Result<[u8; RN_BYTES], FreshnessError>,
    ) -> Result<bool, FreshnessError> {
        let elapsed = at.saturating_duration_since(self.rotated_at);
        let periods = elapsed.as_secs() / RN_ROTATION.as_secs();
        if periods == 0 {
            return Ok(false);
        }
        // Values that would already have left the window are never made.
        let fresh = periods.min(RN_WINDOW);
        let mut made = Vec::with_capacity(3);
        for _ in 0..fresh {
            made.push(next()?);
        }
        let mut epoch = self.epoch.saturating_add(periods - fresh);
        for rn in made {
            epoch = epoch.saturating_add(1);
            self.values.push_back((epoch, rn));
        }
        self.epoch = epoch;
        let oldest = self.oldest_epoch();
        self.values
            .retain(|(value_epoch, _)| *value_epoch >= oldest);
        let rest = elapsed.saturating_sub(Duration::from_secs(
            periods.saturating_mul(RN_ROTATION.as_secs()),
        ));
        self.rotated_at = at.checked_sub(rest).unwrap_or(at);
        Ok(true)
    }

    /// The epoch of `rn` if it is still accepted.
    pub fn epoch_of(&self, rn: &[u8; RN_BYTES]) -> Option<u64> {
        let mut found = None;
        for (epoch, value) in &self.values {
            if wire::ct_eq(value, rn) {
                found = Some(*epoch);
            }
        }
        found
    }

    pub fn accepts(&self, rn: &[u8; RN_BYTES]) -> bool {
        self.epoch_of(rn).is_some()
    }
}

/// Requests already accepted, per device, while their `rn` is accepted.
#[derive(Debug, Clone, Default)]
pub struct ReplayCache {
    devices: HashMap<[u8; 32], HashMap<String, u64>>,
}

impl ReplayCache {
    /// Admit a verified request from the approved device `approved`, made
    /// with an `rn` accepted at `at`, once. `freshness` is brought up to
    /// `at` first, so a value that has left the window is never accepted.
    pub fn admit(
        &mut self,
        request: &VerifiedRequest,
        approved: &DeviceRecord,
        freshness: &mut Freshness,
        at: Instant,
    ) -> Result<(), FreshnessError> {
        if !wire::ct_eq(&approved.public, request.device()) {
            return Err(FreshnessError::NotApproved);
        }
        freshness.refresh(at)?;
        let epoch = freshness
            .epoch_of(request.rn())
            .ok_or_else(|| FreshnessError::Stale {
                current: freshness.current(),
            })?;
        self.prune(freshness.oldest_epoch());
        let seen = self.devices.entry(*request.device()).or_default();
        if seen.contains_key(request.request_id()) {
            return Err(FreshnessError::Replayed);
        }
        if seen.len() >= MAX_REPLAY_PER_DEVICE {
            return Err(FreshnessError::DeviceBusy);
        }
        seen.insert(request.request_id().to_owned(), epoch);
        Ok(())
    }

    /// Drop entries made with an `rn` older than `oldest_epoch`.
    pub fn prune(&mut self, oldest_epoch: u64) {
        for seen in self.devices.values_mut() {
            seen.retain(|_, epoch| *epoch >= oldest_epoch);
        }
        self.devices.retain(|_, seen| !seen.is_empty());
    }

    /// How many entries `device` holds.
    pub fn len_for(&self, device: &[u8; 32]) -> usize {
        self.devices.get(device).map_or(0, HashMap::len)
    }

    /// How many entries the cache holds.
    pub fn len(&self) -> usize {
        self.devices.values().map(HashMap::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }
}
