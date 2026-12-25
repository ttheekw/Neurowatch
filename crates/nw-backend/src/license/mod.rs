//! Tiered licenses: how many cameras may be added.
//!
//! Without a license the recorder is the Free tier ([`FREE_CAMERA_LIMIT`]
//! cameras); there is no built-in trial. A license (a signed token,
//! [`token`]) raises the limit to its tier: 32, 64, 96, 128 or 256 cameras.
//! It is bound to this installation's machine ID ([`machine_id`]) and kept as
//! [`LICENSE_FILE`] in the data directory (beside the configuration; under
//! `/data` in Docker).
//!
//! A license is paid (it never ends) or a signed trial with an end
//! (`expires_at`). The end is checked each time the limit is read, so a trial
//! that ends while the recorder runs takes effect without a restart: new
//! cameras are limited to the Free tier again ([`Status::Expired`]).
//!
//! # Isolation
//!
//! A license only decides whether a camera may be **added** (or a held camera
//! may run again). It never stops, removes or holds back a camera that is
//! already configured: a recorder with more cameras than its tier keeps them
//! all running (grandfathered). The one exception is a trial: 14 days after
//! it ends, cameras over the limit stop ([`trial`]). A missing, damaged or
//! foreign license file never stops startup: it is logged, shown as a
//! warning, and the last good copy (or the Free tier) applies to new cameras
//! only. Online activation ([`activate`]) runs on its own task with a strict
//! timeout and touches the recorder's state only once it is done.

pub mod activate;
pub mod checkin;
pub mod machine_id;
pub mod token;
pub mod trial;

use std::path::{Path, PathBuf};

use nw_core::camera::CameraConfig;
use serde_json::{json, Value};

pub use machine_id::MachineId;
pub use token::{now_epoch, LicenseKind, Mode, TokenError, VerifiedLicense, Verifier};

/// Cameras the Free tier runs.
pub const FREE_CAMERA_LIMIT: usize = 16;

/// The license token, in the data directory.
pub const LICENSE_FILE: &str = "license.nwlic";

/// The last license that verified, kept in case [`LICENSE_FILE`] is damaged.
pub const LAST_GOOD_FILE: &str = "license.nwlic.last-good";

/// Where licenses are bought or upgraded.
pub const PRICING_URL: &str = "https://neurowatch.app/pricing";

/// What `license.status` reports as `status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// No license: the Free tier.
    Free,
    /// A license that verified for this machine: paid, or a trial that has
    /// not ended.
    Active,
    /// A trial license that verified but has ended: new cameras are limited
    /// to the Free tier; cameras already added keep running.
    Expired,
    /// A license file that did not verify (and no good copy to fall back to).
    Invalid,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Free => "free",
            Status::Active => "active",
            Status::Expired => "expired",
            Status::Invalid => "invalid",
        }
    }
}

/// The recorder's license: what it allows, and anything to warn about.
#[derive(Debug, Clone)]
pub struct LicenseState {
    /// Where the license and install ID are kept; `None`: not loaded (tests,
    /// and the moments before startup reads them), the Free tier.
    data_dir: Option<PathBuf>,
    machine: Option<MachineId>,
    verifier: Verifier,
    /// The license that verified, ended trials included.
    active: Option<VerifiedLicense>,
    /// Free, Active or Invalid; Active becomes Expired once a trial ends
    /// ([`Self::status_at`]).
    status: Status,
    /// A problem with the license file, for the UI's banner.
    warning: Option<String>,
    /// What is remembered of this recorder's trials ([`trial`]).
    trial: Option<trial::TrialRecord>,
    /// The limit of a paid license a trial took the place of.
    paid_before: usize,
}

impl Default for LicenseState {
    fn default() -> Self {
        Self::unloaded()
    }
}

/// The data directory of the configuration at `config_path`: its folder.
pub fn data_dir_for(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

impl LicenseState {
    /// The Free tier, nothing read from disk.
    pub fn unloaded() -> Self {
        Self {
            data_dir: None,
            machine: None,
            verifier: Verifier::embedded(),
            active: None,
            status: Status::Free,
            warning: None,
            trial: None,
            paid_before: 0,
        }
    }

    /// Read the license in `data_dir` (made with the embedded keys). Never
    /// fails: any problem leaves the Free tier (or the last good license)
    /// with a warning.
    pub fn load(data_dir: &Path) -> Self {
        Self::load_with(data_dir, Verifier::embedded())
    }

    /// [`Self::load`] with the given keys.
    pub fn load_with(data_dir: &Path, verifier: Verifier) -> Self {
        let machine = machine_id::load_or_create(data_dir);
        Self::load_for(data_dir, machine, verifier)
    }

    /// [`Self::load_with`] for a known machine ID.
    pub fn load_for(data_dir: &Path, machine: MachineId, verifier: Verifier) -> Self {
        let mut state = Self {
            data_dir: Some(data_dir.to_path_buf()),
            machine: Some(machine),
            verifier,
            active: None,
            status: Status::Free,
            warning: None,
            trial: trial::TrialRecord::load(data_dir),
            paid_before: 0,
        };
        state.read_files();
        state
    }

    fn read_files(&mut self) {
        let (Some(dir), Some(machine)) = (&self.data_dir, &self.machine) else {
            return;
        };
        let path = dir.join(LICENSE_FILE);
        let problem = match std::fs::read_to_string(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // No license: the Free tier, nothing to warn about. A last
                // good copy without its license was left by a removal that
                // did not finish: not used.
                return;
            }
            Err(error) => format!("The license file could not be read ({error})."),
            Ok(text) => match self.verifier.verify(&text, machine) {
                Ok(license) => {
                    if license.is_expired() {
                        tracing::info!(
                            license_id = %license.payload.license_id,
                            tier = license.payload.tier,
                            free_limit = FREE_CAMERA_LIMIT,
                            "The trial license has ended; new cameras are limited to the Free \
                             tier. Cameras over the limit stop 14 days after its end"
                        );
                    } else {
                        tracing::info!(
                            license_id = %license.payload.license_id,
                            tier = license.payload.tier,
                            kind = license.effective_kind().as_str(),
                            mode = license.payload.mode.as_str(),
                            "License active"
                        );
                    }
                    self.active = Some(license);
                    self.status = Status::Active;
                    return;
                }
                Err(error) => error.to_string(),
            },
        };
        let fallback = std::fs::read_to_string(dir.join(LAST_GOOD_FILE))
            .ok()
            .and_then(|text| self.verifier.verify(&text, machine).ok());
        match fallback {
            Some(license) => {
                tracing::warn!(
                    path = %path.display(),
                    %problem,
                    license_id = %license.payload.license_id,
                    "The license file has a problem; using the last license that was valid"
                );
                self.warning = Some(if license.is_expired() {
                    format!(
                        "{problem} The last valid license is a trial that has ended: new cameras \
                         are limited to the Free tier ({FREE_CAMERA_LIMIT}); cameras already \
                         added keep running."
                    )
                } else {
                    format!(
                        "{problem} The last valid license ({} cameras) is used until this is \
                         fixed.",
                        license.payload.max_cameras
                    )
                });
                self.active = Some(license);
                self.status = Status::Active;
            }
            None => {
                tracing::warn!(
                    path = %path.display(),
                    %problem,
                    free_limit = FREE_CAMERA_LIMIT,
                    "The license file has a problem; new cameras are limited to the Free tier. \
                     Cameras already added keep running"
                );
                self.warning = Some(format!(
                    "{problem} New cameras are limited to the Free tier ({FREE_CAMERA_LIMIT}); \
                     cameras already added keep running."
                ));
                self.status = Status::Invalid;
            }
        }
    }

    /// The license in effect at `now` (Unix seconds): the one that
    /// verified, unless it is a trial that has ended.
    fn in_effect_at(&self, now: i64) -> Option<&VerifiedLicense> {
        self.active
            .as_ref()
            .filter(|license| !license.is_expired_at(now))
    }

    /// The most cameras that may be added up to: the license's tier, else
    /// Free (also once a trial has ended). Only adding is limited.
    pub fn camera_limit(&self) -> usize {
        self.camera_limit_at(now_epoch())
    }

    /// [`Self::camera_limit`] at `now` (Unix seconds).
    pub fn camera_limit_at(&self, now: i64) -> usize {
        self.in_effect_at(now)
            .map_or(FREE_CAMERA_LIMIT, VerifiedLicense::camera_limit)
    }

    pub fn status(&self) -> Status {
        self.status_at(now_epoch())
    }

    /// [`Self::status`] at `now` (Unix seconds).
    pub fn status_at(&self, now: i64) -> Status {
        match &self.active {
            Some(license) if self.status == Status::Active && license.is_expired_at(now) => {
                Status::Expired
            }
            _ => self.status,
        }
    }

    /// The license that verified, an ended trial included.
    pub fn active(&self) -> Option<&VerifiedLicense> {
        self.active.as_ref()
    }

    pub fn machine_id(&self) -> Option<&MachineId> {
        self.machine.as_ref()
    }

    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    /// `"free"` or `"licensed"`, as `system.status` reports it (`"free"`
    /// once a trial has ended).
    pub fn edition(&self) -> &'static str {
        Self::edition_of(self.in_effect_at(now_epoch()))
    }

    fn edition_of(license: Option<&VerifiedLicense>) -> &'static str {
        if license.is_some() {
            "licensed"
        } else {
            "free"
        }
    }

    /// The tier (cameras) in effect, `None` for Free and an ended trial.
    pub fn tier(&self) -> Option<u32> {
        self.in_effect_at(now_epoch())
            .map(|license| license.payload.tier)
    }

    /// The installed license's kind (`"paid"` or `"trial"`, `None` without
    /// one), its whole days left (`None` without an end; 0 once ended) and
    /// whether it has ended, at `now` (Unix seconds). `system.status` carries
    /// them so the app can show a trial's days left without asking again.
    pub fn kind_and_days_at(&self, now: i64) -> (Option<&'static str>, Option<u64>, bool) {
        match &self.active {
            Some(license) => (
                Some(license.effective_kind().as_str()),
                license.days_remaining_at(now),
                license.is_expired_at(now),
            ),
            None => (None, None, false),
        }
    }

    /// Check `token` for this machine, without storing it.
    pub fn verify(&self, token: &str) -> Result<VerifiedLicense, String> {
        let machine = self
            .machine
            .as_ref()
            .ok_or_else(|| "The license storage is not ready yet; try again.".to_owned())?;
        self.verifier
            .verify(token, machine)
            .map_err(|error| error.to_string())
    }

    /// Check, store and use `token`. On any failure nothing changes. A trial
    /// that has already ended is refused, so it never replaces a license.
    pub fn install(&mut self, token: &str) -> Result<&VerifiedLicense, String> {
        let license = self.verify(token)?;
        if license.is_expired() {
            let ended = license
                .payload
                .expires_at_rfc3339()
                .map_or_else(String::new, |end| {
                    format!(" on {}", end.get(..10).unwrap_or(&end))
                });
            return Err(format!(
                "This trial license ended{ended}. Nothing was changed: new cameras stay limited \
                 to the current tier, and cameras already added keep running. Enter a license \
                 key for your camera tier to add more."
            ));
        }
        let dir = self
            .data_dir
            .as_ref()
            .ok_or_else(|| "The license storage is not ready yet; try again.".to_owned())?;
        std::fs::create_dir_all(dir)
            .and_then(|()| write_atomic(&dir.join(LICENSE_FILE), license.token.as_bytes()))
            .map_err(|error| format!("The license could not be saved ({error})."))?;
        if let Err(error) = write_atomic(&dir.join(LAST_GOOD_FILE), license.token.as_bytes()) {
            tracing::warn!(%error, "The backup copy of the license could not be saved");
        }
        tracing::info!(
            license_id = %license.payload.license_id,
            tier = license.payload.tier,
            kind = license.effective_kind().as_str(),
            expires_at = license.payload.expires_at,
            mode = license.payload.mode.as_str(),
            "License installed"
        );
        if license.is_trial() {
            self.paid_before = self
                .active
                .as_ref()
                .filter(|before| !before.is_trial())
                .map_or(0, VerifiedLicense::camera_limit);
        }
        self.status = Status::Active;
        self.warning = None;
        Ok(self.active.insert(license))
    }

    /// Bring the trial record up to date with the installed license, on a
    /// recorder running `cameras`: a trial starts (or renews) it, a paid
    /// license that covers every camera ends it.
    pub fn note_installed(&mut self, cameras: &[CameraConfig]) {
        let Some(license) = &self.active else { return };
        if let Some(ends_at) = license.payload.expires_at.filter(|_| license.is_trial()) {
            let record = trial::TrialRecord::installed(
                self.trial.take(),
                ends_at,
                cameras,
                std::mem::take(&mut self.paid_before),
            );
            self.trial = Some(record);
            self.save_trial();
        } else {
            self.settle_trial(cameras.len());
        }
    }

    /// With a paid license: forget the trial once the license covers
    /// `camera_count` cameras, else remember its limit.
    fn settle_trial(&mut self, camera_count: usize) {
        let Some(license) = self.active.as_ref().filter(|l| !l.is_trial()) else {
            return;
        };
        let limit = license.camera_limit();
        if camera_count <= limit {
            if self.trial.take().is_some() {
                if let Some(dir) = &self.data_dir {
                    trial::TrialRecord::delete(dir);
                }
            }
        } else if let Some(record) = &mut self.trial {
            record.paid(limit);
            self.save_trial();
        }
    }

    fn save_trial(&self) {
        if let (Some(record), Some(dir)) = (&self.trial, &self.data_dir) {
            record.save(dir);
        }
    }

    /// The cameras that stop because a trial ended, and when, at `now` (Unix
    /// seconds); `None` when none will.
    pub fn trial_pending(&self, cameras: &[CameraConfig], now: i64) -> Option<trial::Pending> {
        self.trial
            .as_ref()?
            .pending_at(cameras, self.camera_limit_at(now), now)
    }

    /// Count `ran` of running time against an ended trial's grace, and say
    /// what is due. Nothing until the license has been read.
    pub fn check_trial(
        &mut self,
        cameras: &[CameraConfig],
        now: i64,
        ran: std::time::Duration,
    ) -> Option<trial::Step> {
        self.machine.as_ref()?;
        self.settle_trial(cameras.len());
        let limit = self.camera_limit_at(now);
        let record = self.trial.as_mut()?;
        let before = record.clone();
        let step = record.check(cameras, limit, now, ran);
        if *record != before {
            self.save_trial();
        }
        step
    }

    /// Delete the license: new cameras are limited to the Free tier again.
    /// Cameras already added are not touched here; the record of a trial
    /// stays, so removing an ended trial does not undo its end.
    pub fn remove(&mut self) -> Result<(), String> {
        if let Some(dir) = &self.data_dir {
            for name in [LICENSE_FILE, LAST_GOOD_FILE] {
                match std::fs::remove_file(dir.join(name)) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(format!("The license file could not be deleted ({error})."))
                    }
                }
            }
        }
        if let Some(license) = self.active.take() {
            tracing::info!(license_id = %license.payload.license_id, "License removed");
        }
        self.status = Status::Free;
        self.warning = None;
        Ok(())
    }

    /// The `license.status` answer for a recorder running `camera_count`
    /// cameras.
    pub fn status_json(&self, camera_count: usize) -> Value {
        self.status_json_at(camera_count, now_epoch())
    }

    /// [`Self::status_json`] at `now` (Unix seconds).
    ///
    /// Besides the tier in effect, it reports the installed license's
    /// `kind` (`"paid"` or `"trial"`), its end (`expires_at`, RFC 3339 UTC;
    /// `null` for a paid license), `days_remaining` (whole days, a part day
    /// counted as one; 0 once ended; `null` without an end) and `is_expired`.
    /// An ended trial is `"status": "expired"`, with the Free tier's limit.
    pub fn status_json_at(&self, camera_count: usize, now: i64) -> Value {
        let limit = self.camera_limit_at(now);
        let in_effect = self.in_effect_at(now);
        let payload = self.active.as_ref().map(|license| &license.payload);
        let grandfathered = camera_count > limit;
        let mut warning = self.warning.clone();
        if grandfathered {
            let note = format!(
                "{camera_count} cameras are configured, more than this tier's {limit}. They all \
                 keep running; new cameras can be added after upgrading or removing some."
            );
            warning = Some(match warning {
                Some(problem) => format!("{problem} {note}"),
                None => note,
            });
        }
        json!({
            "status": self.status_at(now).as_str(),
            "edition": Self::edition_of(in_effect),
            "tier": in_effect.map(|license| license.payload.tier),
            "max_cameras": limit,
            "camera_count": camera_count,
            "grandfathered": grandfathered,
            "machine_id": self.machine.as_ref().map(MachineId::display),
            "license_id": payload.map(|p| p.license_id.as_str()),
            "activation_id": payload.map(|p| p.activation_id.as_str()),
            "mode": payload.map(|p| p.mode.as_str()),
            "serial": payload.map(|p| p.serial),
            "issued_at": payload.map(|p| p.issued_at.as_str()),
            "kind": payload.map(|p| p.effective_kind().as_str()),
            "expires_at": payload.and_then(token::LicensePayload::expires_at_rfc3339),
            "days_remaining": payload.and_then(|p| p.days_remaining_at(now)),
            "is_expired": payload.is_some_and(|p| p.is_expired_at(now)),
            "warning": warning,
            "free_camera_limit": FREE_CAMERA_LIMIT,
            "paid_tiers": token::PAID_TIERS,
            "pricing_url": PRICING_URL,
        })
    }
}

/// Write `bytes` to `path` through a temporary file and a rename, private
/// to this user.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = PathBuf::from(format!("{}.tmp-{}", path.display(), std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    crate::config::write_private(&tmp, bytes)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

#[cfg(test)]
pub(crate) mod testing {
    //! License states for tests: a temporary data directory and test keys.
    use super::token::testing as keys;
    use super::*;

    pub fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nw-license-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    pub fn machine() -> MachineId {
        machine_id::from_os_identifier("license-tests").unwrap()
    }

    /// The Free tier in `dir`, verifying with the test key `k1` (seed 1).
    pub fn state(dir: &Path) -> LicenseState {
        LicenseState::load_for(
            dir,
            machine(),
            keys::verifier(&[("k1", &keys::signing_key(1))]),
        )
    }

    /// A token of `tier` for [`machine`], signed with the test key.
    pub fn token(tier: u32) -> String {
        keys::token(&keys::signing_key(1), &machine(), tier)
    }

    /// A trial token of `tier` for [`machine`] ending at `expires_at` (Unix
    /// seconds), signed with the test key.
    pub fn trial_token(tier: u32, expires_at: i64) -> String {
        keys::trial_token(&keys::signing_key(1), &machine(), tier, expires_at)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;

    #[test]
    fn without_a_license_file_the_free_tier_applies_without_a_warning() {
        let dir = temp_dir("free");
        let state = state(&dir);
        assert_eq!(state.status(), Status::Free);
        assert_eq!(state.camera_limit(), FREE_CAMERA_LIMIT);
        assert!(state.warning().is_none());
        let status = state.status_json(3);
        assert_eq!(status["status"], "free");
        assert_eq!(status["max_cameras"], 16);
        assert_eq!(status["grandfathered"], false);
        assert_eq!(status["machine_id"], machine().display());
        assert!(status["license_id"].is_null());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_installed_license_is_stored_and_read_back() {
        let dir = temp_dir("install");
        let mut state = state(&dir);
        state.install(&token(64)).unwrap();
        assert_eq!(state.camera_limit(), 64);
        assert_eq!(
            std::fs::read_to_string(dir.join(LICENSE_FILE)).unwrap(),
            token(64)
        );
        let again = testing::state(&dir);
        assert_eq!(again.status(), Status::Active);
        assert_eq!(again.camera_limit(), 64);
        let status = again.status_json(10);
        assert_eq!(status["tier"], 64);
        assert_eq!(status["license_id"], "lic-test-1");
        assert_eq!(status["activation_id"], "act-test-1");
        assert_eq!(status["mode"], "offline");
        assert_eq!(status["serial"], 1);
        assert_eq!(status["edition"], "licensed");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_refused_token_changes_nothing() {
        let dir = temp_dir("refused");
        let mut state = state(&dir);
        state.install(&token(32)).unwrap();
        assert!(state.install("NW1-garbage.garbage").is_err());
        assert!(state.install(&token(48)).is_err());
        assert_eq!(state.camera_limit(), 32);
        assert_eq!(
            std::fs::read_to_string(dir.join(LICENSE_FILE)).unwrap(),
            token(32)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_damaged_license_file_falls_back_to_the_last_good_copy() {
        let dir = temp_dir("last-good");
        state(&dir).install(&token(96)).unwrap();
        std::fs::write(dir.join(LICENSE_FILE), "NW1-damaged").unwrap();
        let state = state(&dir);
        assert_eq!(state.status(), Status::Active);
        assert_eq!(state.camera_limit(), 96);
        assert!(state.warning().unwrap().contains("last valid license"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_damaged_or_foreign_license_without_a_good_copy_is_invalid_and_free() {
        let other = machine_id::from_os_identifier("someone-else").unwrap();
        let foreign = token::testing::token(&token::testing::signing_key(1), &other, 128);
        let unsigned = token::testing::token(&token::testing::signing_key(7), &machine(), 128);
        for (name, text) in [
            ("corrupt", "this is not a license".to_owned()),
            ("foreign", foreign),
            ("unsigned", unsigned),
        ] {
            let dir = temp_dir(name);
            std::fs::write(dir.join(LICENSE_FILE), text).unwrap();
            let state = state(&dir);
            assert_eq!(state.status(), Status::Invalid, "{name}");
            assert_eq!(state.camera_limit(), FREE_CAMERA_LIMIT, "{name}");
            let warning = state.warning().unwrap();
            assert!(warning.contains("keep running"), "{name}: {warning}");
            assert_eq!(state.status_json(0)["status"], "invalid");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn removing_the_license_returns_to_free_and_deletes_both_files() {
        let dir = temp_dir("remove");
        let mut state = state(&dir);
        state.install(&token(32)).unwrap();
        state.remove().unwrap();
        assert_eq!(state.status(), Status::Free);
        assert_eq!(state.camera_limit(), FREE_CAMERA_LIMIT);
        assert!(!dir.join(LICENSE_FILE).exists());
        assert!(!dir.join(LAST_GOOD_FILE).exists());
        // Removing again is fine.
        state.remove().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn more_cameras_than_the_tier_are_reported_as_grandfathered() {
        let dir = temp_dir("grandfathered");
        let status = state(&dir).status_json(20);
        assert_eq!(status["grandfathered"], true);
        assert_eq!(status["camera_count"], 20);
        assert!(status["warning"].as_str().unwrap().contains("keep running"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_unloaded_state_is_free_and_refuses_to_install() {
        let mut state = LicenseState::unloaded();
        assert_eq!(state.camera_limit(), FREE_CAMERA_LIMIT);
        assert!(state.install(&token(32)).is_err());
        assert!(state.remove().is_ok());
        assert!(state.status_json(0)["machine_id"].is_null());
    }

    /// 2027-01-23T00:00:00Z.
    const END: i64 = 1_800_662_400;
    const DAY: i64 = 24 * 60 * 60;

    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn an_unlicensed_install_stays_free_with_no_trial_and_writes_nothing() {
        let dir = temp_dir("no-trial");
        let state = state(&dir);
        assert_eq!(state.status(), Status::Free);
        assert_eq!(state.camera_limit(), FREE_CAMERA_LIMIT);
        assert_eq!(state.camera_limit(), 16);
        assert_eq!(state.edition(), "free");
        assert_eq!(state.tier(), None);
        assert!(
            names_in(&dir).is_empty(),
            "no trial or license file is made"
        );
        assert!(!dir.join("trial.json").exists());
        // Months later: still the Free tier, nothing started by itself.
        assert_eq!(state.status_at(END + 365 * DAY), Status::Free);
        assert_eq!(state.camera_limit_at(END + 365 * DAY), 16);
        let status = state.status_json_at(3, END);
        assert_eq!(status["status"], "free");
        assert!(status["kind"].is_null());
        assert!(status["expires_at"].is_null());
        assert!(status["days_remaining"].is_null());
        assert_eq!(status["is_expired"], false);
        assert_eq!(state.kind_and_days_at(END), (None, None, false));
        assert!(names_in(&dir).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_paid_license_reports_its_kind_and_no_end() {
        let dir = temp_dir("paid-kind");
        let mut state = state(&dir);
        state.install(&token(64)).unwrap();
        let status = state.status_json_at(10, END + 3650 * DAY);
        assert_eq!(status["status"], "active");
        assert_eq!(status["kind"], "paid");
        assert!(status["expires_at"].is_null());
        assert!(status["days_remaining"].is_null());
        assert_eq!(status["is_expired"], false);
        assert_eq!(status["max_cameras"], 64);
        assert_eq!(status["issued_at"], "2026-12-24T00:00:00Z");
        assert_eq!(
            state.kind_and_days_at(END + 3650 * DAY),
            (Some("paid"), None, false)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_active_signed_trial_unlocks_its_tier() {
        let dir = temp_dir("trial-active");
        let mut state = state(&dir);
        let end = now_epoch() + 30 * DAY;
        let license = state.install(&trial_token(64, end)).unwrap();
        assert!(license.is_trial());
        assert_eq!(state.status(), Status::Active);
        assert_eq!(state.camera_limit(), 64);
        assert_eq!(state.edition(), "licensed");
        assert_eq!(state.tier(), Some(64));

        let status = state.status_json(20);
        assert_eq!(status["status"], "active");
        assert_eq!(status["kind"], "trial");
        assert_eq!(status["is_expired"], false);
        assert_eq!(status["days_remaining"], 30);
        assert_eq!(status["max_cameras"], 64);
        assert_eq!(status["grandfathered"], false);
        let expires_at = status["expires_at"].as_str().unwrap();
        assert!(expires_at.ends_with('Z'), "{expires_at}");

        // Read back from disk: the same trial, still active.
        let again = testing::state(&dir);
        assert_eq!(again.status(), Status::Active);
        assert_eq!(again.camera_limit(), 64);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_ended_signed_trial_is_expired_not_invalid_and_limits_only_new_cameras() {
        let dir = temp_dir("trial-ended");
        let text = trial_token(128, END);
        std::fs::write(dir.join(LICENSE_FILE), &text).unwrap();
        let state = state(&dir);

        // The day before the end: the trial's tier.
        assert_eq!(state.status_at(END - DAY), Status::Active);
        assert_eq!(state.camera_limit_at(END - 1), 128);
        let before = state.status_json_at(40, END - DAY);
        assert_eq!(before["days_remaining"], 1);
        assert_eq!(before["is_expired"], false);
        assert_eq!(before["grandfathered"], false);
        assert_eq!(
            state.kind_and_days_at(END - DAY),
            (Some("trial"), Some(1), false)
        );
        assert_eq!(
            state.kind_and_days_at(END + DAY),
            (Some("trial"), Some(0), true)
        );

        // From its end: an ended trial, the Free tier for new cameras.
        assert_eq!(state.status_at(END), Status::Expired);
        assert_eq!(state.camera_limit_at(END), FREE_CAMERA_LIMIT);
        assert!(
            state.warning().is_none(),
            "an ended trial is not a damaged file"
        );
        let status = state.status_json_at(40, END + DAY);
        assert_eq!(status["status"], "expired");
        assert_eq!(status["edition"], "free");
        assert_eq!(status["kind"], "trial");
        assert_eq!(status["is_expired"], true);
        assert_eq!(status["days_remaining"], 0);
        assert_eq!(status["expires_at"], "2027-01-23T00:00:00Z");
        assert_eq!(status["max_cameras"], 16);
        assert!(status["tier"].is_null());
        assert_eq!(status["license_id"], "lic-test-1");
        assert_eq!(status["camera_count"], 40);
        assert_eq!(status["grandfathered"], true, "all 40 keep running");
        assert!(status["warning"].as_str().unwrap().contains("keep running"));

        // Nothing on disk is touched: the trial stays as it was.
        assert_eq!(
            std::fs::read_to_string(dir.join(LICENSE_FILE)).unwrap(),
            text
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_ended_trial_without_a_record_never_holds_back_running_cameras() {
        let dir = temp_dir("trial-ended-cameras");
        // Ended long ago, whatever the clock of the test machine says.
        std::fs::write(dir.join(LICENSE_FILE), trial_token(64, 1_000_000)).unwrap();
        let license = state(&dir);
        assert_eq!(license.status(), Status::Expired);
        assert_eq!(license.camera_limit(), FREE_CAMERA_LIMIT);

        let mut config = crate::config::AppConfig::default();
        for n in 0..40 {
            let id = format!("cam-{n:02}");
            let mut camera =
                nw_core::camera::CameraConfig::new(&id, format!("rtsp://cam.invalid/{n}"));
            camera.id = id;
            config.cameras.push(camera);
        }
        let held_before = config.cameras_over_limit.len();
        assert!(crate::edition::promote_held(&mut config, license.camera_limit()).is_empty());
        assert_eq!(config.cameras.len(), 40, "every camera stays configured");
        assert_eq!(
            config.cameras_over_limit.len(),
            held_before,
            "none held back"
        );
        assert_eq!(license.status_json(40)["grandfathered"], true);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn installing_a_trial_that_already_ended_is_refused_and_changes_nothing() {
        let dir = temp_dir("trial-install-ended");
        let mut state = state(&dir);
        state.install(&token(32)).unwrap();
        let error = state
            .install(&trial_token(256, END - 400 * DAY))
            .unwrap_err();
        assert!(error.contains("ended on 2025-"), "{error}");
        assert!(error.contains("keep running"), "{error}");
        assert_eq!(state.status(), Status::Active);
        assert_eq!(state.camera_limit(), 32);
        assert_eq!(
            std::fs::read_to_string(dir.join(LICENSE_FILE)).unwrap(),
            token(32)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_damaged_file_with_an_ended_trial_as_last_good_says_so() {
        let dir = temp_dir("trial-last-good");
        std::fs::write(dir.join(LAST_GOOD_FILE), trial_token(64, 1_000_000)).unwrap();
        std::fs::write(dir.join(LICENSE_FILE), "NW1-damaged").unwrap();
        let state = state(&dir);
        assert_eq!(state.status(), Status::Expired);
        assert_eq!(state.camera_limit(), FREE_CAMERA_LIMIT);
        let warning = state.warning().unwrap();
        assert!(warning.contains("trial that has ended"), "{warning}");
        assert!(warning.contains("keep running"), "{warning}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_data_directory_is_the_configurations_folder() {
        assert_eq!(
            data_dir_for(Path::new("/data/config/neurowatch/config.json")),
            PathBuf::from("/data/config/neurowatch")
        );
        assert_eq!(data_dir_for(Path::new("config.json")), PathBuf::from("."));
    }
}
