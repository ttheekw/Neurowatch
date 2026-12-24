//! Tiered licenses: how many cameras may be added.
//!
//! Without a license the recorder is the Free tier ([`FREE_CAMERA_LIMIT`]
//! cameras). A license (a signed token, [`token`]) raises the limit to its
//! tier: 32, 64, 96, 128 or 256 cameras. It is bound to this installation's
//! machine ID ([`machine_id`]) and kept as [`LICENSE_FILE`] in the data
//! directory (beside the configuration; under `/data` in Docker).
//!
//! # Isolation
//!
//! A license only decides whether a camera may be **added** (or a camera
//! held by an older free version may run again). It never stops, removes or
//! holds back a camera that is already configured: a recorder with more
//! cameras than its tier keeps them all running (grandfathered). A missing,
//! damaged or foreign license file never stops startup: it is logged, shown
//! as a warning, and the last good copy (or the Free tier) applies to new
//! cameras only. Online activation ([`activate`]) runs on its own task with
//! a strict timeout and touches the recorder's state only once it is done.

pub mod activate;
pub mod machine_id;
pub mod token;

use std::path::{Path, PathBuf};

use serde_json::{json, Value};

pub use machine_id::MachineId;
pub use token::{Mode, TokenError, VerifiedLicense, Verifier};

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
    /// A license that verified for this machine.
    Active,
    /// A license file that did not verify (and no good copy to fall back to).
    Invalid,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Free => "free",
            Status::Active => "active",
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
    active: Option<VerifiedLicense>,
    status: Status,
    /// A problem with the license file, for the UI's banner.
    warning: Option<String>,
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
                    tracing::info!(
                        license_id = %license.payload.license_id,
                        tier = license.payload.tier,
                        mode = license.payload.mode.as_str(),
                        "License active"
                    );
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
                self.warning = Some(format!(
                    "{problem} The last valid license ({} cameras) is used until this is fixed.",
                    license.payload.max_cameras
                ));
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

    /// The most cameras that may run: the license's tier, else Free.
    pub fn camera_limit(&self) -> usize {
        self.active
            .as_ref()
            .map_or(FREE_CAMERA_LIMIT, VerifiedLicense::camera_limit)
    }

    pub fn status(&self) -> Status {
        self.status
    }

    pub fn active(&self) -> Option<&VerifiedLicense> {
        self.active.as_ref()
    }

    pub fn machine_id(&self) -> Option<&MachineId> {
        self.machine.as_ref()
    }

    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    /// `"free"` or `"licensed"`, as `system.status` reports it.
    pub fn edition(&self) -> &'static str {
        if self.active.is_some() {
            "licensed"
        } else {
            "free"
        }
    }

    /// The license's tier (cameras), `None` for Free.
    pub fn tier(&self) -> Option<u32> {
        self.active.as_ref().map(|license| license.payload.tier)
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

    /// Check, store and use `token`. On any failure nothing changes.
    pub fn install(&mut self, token: &str) -> Result<&VerifiedLicense, String> {
        let license = self.verify(token)?;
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
            mode = license.payload.mode.as_str(),
            "License installed"
        );
        self.status = Status::Active;
        self.warning = None;
        Ok(self.active.insert(license))
    }

    /// Delete the license: new cameras are limited to the Free tier again.
    /// Cameras already added are not touched.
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
        let limit = self.camera_limit();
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
            "status": self.status.as_str(),
            "edition": self.edition(),
            "tier": self.tier(),
            "max_cameras": limit,
            "camera_count": camera_count,
            "grandfathered": grandfathered,
            "machine_id": self.machine.as_ref().map(MachineId::display),
            "license_id": payload.map(|p| p.license_id.as_str()),
            "activation_id": payload.map(|p| p.activation_id.as_str()),
            "mode": payload.map(|p| p.mode.as_str()),
            "serial": payload.map(|p| p.serial),
            "issued_at": payload.map(|p| p.issued_at.as_str()),
            "warning": warning,
            "free_camera_limit": FREE_CAMERA_LIMIT,
            "paid_tiers": token::PAID_TIERS,
            "pricing_url": PRICING_URL,
        })
    }

    /// What the cloud inventory carries as proof of the license: its ids,
    /// tier and the signed token (the portal verifies it with the same public
    /// key). `None` on the Free tier, and for a license file that did not
    /// verify.
    pub fn cloud_proof(&self) -> Option<Value> {
        let license = self.active.as_ref()?;
        Some(json!({
            "license_id": license.payload.license_id,
            "activation_id": license.payload.activation_id,
            "tier": license.payload.tier,
            "token": license.token,
        }))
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

    #[test]
    fn the_cloud_proof_is_there_only_with_a_valid_license() {
        let dir = temp_dir("proof");
        let mut state = state(&dir);
        assert!(state.cloud_proof().is_none(), "Free: nothing to prove");
        state.install(&token(32)).unwrap();
        let proof = state.cloud_proof().unwrap();
        assert_eq!(proof["license_id"], "lic-test-1");
        assert_eq!(proof["activation_id"], "act-test-1");
        assert_eq!(proof["tier"], 32);
        assert_eq!(proof["token"], token(32));
        crate::cloud::link::validate_cloud_data(&proof).unwrap();
        state.remove().unwrap();
        assert!(state.cloud_proof().is_none());

        std::fs::write(dir.join(LICENSE_FILE), "NW1-damaged").unwrap();
        assert!(
            testing::state(&dir).cloud_proof().is_none(),
            "an invalid file proves nothing"
        );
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
