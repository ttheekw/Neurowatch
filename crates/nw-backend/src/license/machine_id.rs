//! The machine ID a license is bound to.
//!
//! On first start the ID is derived from the operating system's own machine
//! identifier (Linux `/etc/machine-id`, the Windows `MachineGuid` registry
//! value, the macOS `IOPlatformUUID`), hashed with SHA-256 and a fixed salt
//! so the raw identifier never leaves the computer. Without one, and always
//! in a container (its `/etc/machine-id` comes from the image, the same for
//! everyone who runs it), a random ID is made. Either way it is then
//! written to [`INSTALL_ID_FILE`] in the data directory, and that file wins
//! from then on: recreating a container on the same `/data` volume, or an
//! operating system change that alters its identifier, keeps the ID and so
//! keeps an activation valid.
//!
//! Shown as four groups of four characters (`XXXX-XXXX-XXXX-XXXX`, Crockford
//! base32, 80 bits); compared without dashes, spaces or case.

use std::path::Path;

use sha2::{Digest, Sha256};

/// The install ID, beside the configuration.
pub const INSTALL_ID_FILE: &str = "install-id";

/// Salt of the hash of the operating system's identifier: the same
/// identifier gives a different ID in any other application.
const SALT: &[u8] = b"neurowatch-license-machine-id-v1";

/// Bytes of an ID: 80 bits, 16 base32 characters.
const ID_BYTES: usize = 10;

/// Characters of an ID in canonical form.
const ID_CHARS: usize = 16;

/// Crockford's base32: no I, L, O or U.
const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// A machine ID in canonical form: 16 upper-case base32 characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MachineId(String);

impl MachineId {
    /// Read an ID as shown or as stored: dashes, spaces and case are ignored.
    pub fn parse(text: &str) -> Option<Self> {
        let canonical: String = text
            .chars()
            .filter(|c| *c != '-' && !c.is_whitespace())
            .map(|c| c.to_ascii_uppercase())
            .collect();
        let valid =
            canonical.len() == ID_CHARS && canonical.bytes().all(|byte| ALPHABET.contains(&byte));
        valid.then_some(Self(canonical))
    }

    /// The ID of `bytes` (the first [`ID_BYTES`] of them).
    fn from_bytes(bytes: &[u8]) -> Self {
        let mut bits: u128 = 0;
        for byte in bytes.iter().take(ID_BYTES) {
            bits = (bits << 8) | u128::from(*byte);
        }
        let mut text = String::with_capacity(ID_CHARS);
        for index in (0..ID_CHARS).rev() {
            let digit = usize::try_from((bits >> (index * 5)) & 0x1f).unwrap_or(0);
            text.push(char::from(ALPHABET.get(digit).copied().unwrap_or(b'0')));
        }
        Self(text)
    }

    /// 16 characters, no dashes, upper case: what a license names.
    pub fn canonical(&self) -> &str {
        &self.0
    }

    /// `XXXX-XXXX-XXXX-XXXX`, as shown to the user.
    pub fn display(&self) -> String {
        let mut shown = String::with_capacity(ID_CHARS + 3);
        for (index, c) in self.0.chars().enumerate() {
            if index > 0 && index % 4 == 0 {
                shown.push('-');
            }
            shown.push(c);
        }
        shown
    }

    /// Whether `other` (in any of the accepted forms) is this ID.
    pub fn matches(&self, other: &str) -> bool {
        Self::parse(other).is_some_and(|other| other == *self)
    }
}

impl std::fmt::Display for MachineId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.display())
    }
}

/// The ID derived from the operating system's identifier `raw`; `None` when
/// it is empty.
pub fn from_os_identifier(raw: &str) -> Option<MachineId> {
    let raw = raw.trim().to_ascii_lowercase();
    if raw.is_empty() {
        return None;
    }
    let mut hash = Sha256::new();
    hash.update(SALT);
    hash.update(raw.as_bytes());
    Some(MachineId::from_bytes(&hash.finalize()))
}

/// The ID of this installation: the stored one, else a new one (derived from
/// the operating system's identifier, or random), stored for next time.
/// Never fails: an ID that cannot be stored is still returned (and logged).
pub fn load_or_create(data_dir: &Path) -> MachineId {
    load_or_create_with(data_dir, || {
        if in_container(
            |path| Path::new(path).exists(),
            |name| std::env::var_os(name).is_some(),
        ) {
            None
        } else {
            os_identifier()
        }
    })
}

/// [`load_or_create`] with `os` reading the operating system's identifier.
pub(crate) fn load_or_create_with(
    data_dir: &Path,
    os: impl FnOnce() -> Option<String>,
) -> MachineId {
    let path = data_dir.join(INSTALL_ID_FILE);
    if let Ok(text) = std::fs::read_to_string(&path) {
        if let Some(id) = MachineId::parse(&text) {
            return id;
        }
        tracing::warn!(path = %path.display(), "The install ID file is damaged; making a new one");
    }
    let id = os()
        .and_then(|raw| from_os_identifier(&raw))
        .unwrap_or_else(random);
    if let Err(error) = store(data_dir, &id) {
        tracing::warn!(path = %path.display(), %error, "The install ID could not be saved");
    }
    id
}

fn store(data_dir: &Path, id: &MachineId) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir)?;
    super::write_atomic(&data_dir.join(INSTALL_ID_FILE), id.canonical().as_bytes())
}

/// A random ID (from the time and process when no random bytes can be had).
fn random() -> MachineId {
    let mut bytes = [0u8; ID_BYTES];
    if getrandom::getrandom(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let mut hash = Sha256::new();
        hash.update(SALT);
        hash.update(nanos.to_le_bytes());
        hash.update(std::process::id().to_le_bytes());
        return MachineId::from_bytes(&hash.finalize());
    }
    MachineId::from_bytes(&bytes)
}

/// Whether this runs in a container: Docker's and Podman's marker files,
/// systemd's `container` variable, or a Kubernetes pod's environment.
fn in_container(exists: impl Fn(&str) -> bool, has_env: impl Fn(&str) -> bool) -> bool {
    ["/.dockerenv", "/run/.containerenv"]
        .into_iter()
        .any(exists)
        || ["container", "KUBERNETES_SERVICE_HOST"]
            .into_iter()
            .any(has_env)
}

/// The operating system's machine identifier, if it has one.
fn os_identifier() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        ["/etc/machine-id", "/var/lib/dbus/machine-id"]
            .iter()
            .filter_map(|path| std::fs::read_to_string(path).ok())
            .map(|text| text.trim().to_owned())
            .find(|text| !text.is_empty())
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let output = std::process::Command::new("reg")
            .args([
                "query",
                r"HKLM\SOFTWARE\Microsoft\Cryptography",
                "/v",
                "MachineGuid",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        parse_reg_machine_guid(&String::from_utf8_lossy(&output.stdout))
    }
    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("ioreg")
            .args(["-rd1", "-c", "IOPlatformExpertDevice"])
            .output()
            .ok()?;
        parse_ioreg_platform_uuid(&String::from_utf8_lossy(&output.stdout))
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        None
    }
}

/// `MachineGuid` from the output of `reg query ... /v MachineGuid`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn parse_reg_machine_guid(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        (words.next()? == "MachineGuid" && words.next()?.starts_with("REG_"))
            .then(|| words.next().map(str::to_owned))
            .flatten()
    })
}

/// `IOPlatformUUID` from the output of `ioreg -rd1 -c IOPlatformExpertDevice`.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn parse_ioreg_platform_uuid(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        (key.trim() == "\"IOPlatformUUID\"")
            .then(|| value.trim().trim_matches('"').to_owned())
            .filter(|value| !value.is_empty())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("nw-machine-id-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_same_os_identifier_gives_the_same_id_and_another_a_different_one() {
        let a = from_os_identifier("0123456789abcdef0123456789abcdef\n").unwrap();
        let again = from_os_identifier("0123456789ABCDEF0123456789ABCDEF").unwrap();
        let other = from_os_identifier("fedcba9876543210fedcba9876543210").unwrap();
        assert_eq!(a, again);
        assert_ne!(a, other);
        assert_eq!(a.canonical().len(), 16);
        assert!(from_os_identifier("  ").is_none());
        // The raw identifier is not in the ID.
        assert!(!a.canonical().to_lowercase().contains("0123"));
    }

    #[test]
    fn an_id_is_shown_in_groups_and_compared_without_dashes_or_case() {
        let id = from_os_identifier("machine").unwrap();
        let shown = id.display();
        assert_eq!(shown.len(), 19);
        assert_eq!(shown.matches('-').count(), 3);
        assert!(shown.split('-').all(|group| group.len() == 4));
        assert!(id.matches(&shown));
        assert!(id.matches(&shown.to_lowercase()));
        assert!(id.matches(id.canonical()));
        assert!(id.matches(&format!(" {} ", shown.replace('-', " "))));
        assert!(!id.matches("AAAA-AAAA-AAAA-AAAA"));
        assert!(MachineId::parse("too-short").is_none());
        assert!(MachineId::parse("IIII-LLLL-OOOO-UUUU").is_none());
        assert_eq!(MachineId::parse(&shown), Some(id));
    }

    #[test]
    fn a_new_id_is_stored_and_the_stored_one_wins_afterwards() {
        let dir = temp_dir();
        let first = load_or_create_with(&dir, || Some("first-os-id".into()));
        assert_eq!(first, from_os_identifier("first-os-id").unwrap());
        let stored = std::fs::read_to_string(dir.join(INSTALL_ID_FILE)).unwrap();
        assert_eq!(stored, first.canonical());

        // The operating system's identifier changed (a recreated container,
        // a reinstalled OS on the same data): the stored ID stays.
        let later = load_or_create_with(&dir, || Some("changed-os-id".into()));
        assert_eq!(later, first);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn without_an_os_identifier_a_random_id_is_made_and_kept() {
        let dir = temp_dir();
        let first = load_or_create_with(&dir, || None);
        let second = load_or_create_with(&dir, || None);
        assert_eq!(first, second, "the random ID is persistent");
        let elsewhere = temp_dir();
        let other = load_or_create_with(&elsewhere, || None);
        assert_ne!(first, other, "another installation has another ID");
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(elsewhere);
    }

    /// Every container made from one image has the image's `/etc/machine-id`:
    /// derived from it, they would all share one machine ID, and so one license.
    #[test]
    fn a_container_is_recognised_so_the_images_identifier_is_not_used() {
        assert!(in_container(|path| path == "/.dockerenv", |_| false));
        assert!(in_container(|path| path == "/run/.containerenv", |_| false));
        assert!(in_container(|_| false, |name| name == "container"));
        assert!(in_container(
            |_| false,
            |name| name == "KUBERNETES_SERVICE_HOST"
        ));
        assert!(!in_container(|_| false, |_| false));
    }

    #[test]
    fn a_damaged_install_id_file_is_replaced() {
        let dir = temp_dir();
        std::fs::write(dir.join(INSTALL_ID_FILE), "not an id").unwrap();
        let id = load_or_create_with(&dir, || Some("os".into()));
        assert_eq!(id, from_os_identifier("os").unwrap());
        assert_eq!(
            std::fs::read_to_string(dir.join(INSTALL_ID_FILE)).unwrap(),
            id.canonical()
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_id_that_cannot_be_stored_is_still_returned() {
        let dir = temp_dir();
        let blocked = dir.join("file-not-dir");
        std::fs::write(&blocked, "x").unwrap();
        let id = load_or_create_with(&blocked, || Some("os".into()));
        assert_eq!(id, from_os_identifier("os").unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_windows_and_macos_identifiers_are_read_from_their_tools() {
        let reg = "\r\nHKEY_LOCAL_MACHINE\\SOFTWARE\\Microsoft\\Cryptography\r\n    \
                   MachineGuid    REG_SZ    4c4c4544-0042-3510-8051-b4c04f565431\r\n\r\n";
        assert_eq!(
            parse_reg_machine_guid(reg).as_deref(),
            Some("4c4c4544-0042-3510-8051-b4c04f565431")
        );
        assert_eq!(parse_reg_machine_guid("ERROR: not found"), None);
        let ioreg = "+-o Mac  <class IOPlatformExpertDevice>\n    {\n      \
                     \"IOPlatformSerialNumber\" = \"C02X\"\n      \
                     \"IOPlatformUUID\" = \"564D1A3B-8F9C-4E2A-9B1D-2F3E4A5B6C7D\"\n    }\n";
        assert_eq!(
            parse_ioreg_platform_uuid(ioreg).as_deref(),
            Some("564D1A3B-8F9C-4E2A-9B1D-2F3E4A5B6C7D")
        );
        assert_eq!(parse_ioreg_platform_uuid("nothing"), None);
    }
}
