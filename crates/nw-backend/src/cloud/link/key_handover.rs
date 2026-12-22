//! Handing the cloud key to a recorder that started without it.
//!
//! On Windows the node key (`node.key`) is encrypted for the user with DPAPI.
//! A recorder started at boot by Task Scheduler runs as that user but without
//! their sign-in (S4U), and DPAPI then cannot decrypt the key: the recorder
//! records, but cannot open NeuroWatch Cloud. The cloud then waits instead of
//! staying off, and the user's own app (tray or window, running in their
//! session, where DPAPI works) hands the key over through
//! `cloud.key_handover` on the protected IPC:
//!
//! 1. `{"step": "query"}`: whether this recorder waits for a key. When there
//!    is no key file yet (the recorder first ran before anyone signed in),
//!    there is nothing to hand over: the recorder makes its key itself now,
//!    which Windows allows once the user is signed in.
//! 2. `{"step": "prove", "id"}`: the app wrote a fresh random nonce to
//!    `<data_local_dir>/neurowatch/key-handover-<id>`, the folder of the IPC
//!    token that only this user (and administrators) can read. The recorder
//!    reads and deletes it and answers with an HMAC of it, so the app knows it
//!    talks to a process of its own account before it decrypts anything.
//!    A recorder that cannot check a key yet (no saved public key, see
//!    below) refuses here, so the app decrypts nothing for it, unless the
//!    app adds `"saves_public_key": true` (see below).
//! 3. `{"step": "key", "id", "node_id", "key_file_sha256", "seed", "proof"}`:
//!    the client's HMAC over every field shows the same; the recorder then
//!    checks that its link is still saved under that node id (empty when no
//!    link is saved, on both sides), that the key file on disk is the one
//!    the app decrypted, and that the key's public half is the one saved in
//!    `node.pub` ([`super::identity`]), and opens the node with the key, in
//!    memory only.
//!
//! The proofs only show that the caller runs as this user, as any program of
//! theirs does; the public key shows that the key is this recorder's own.
//! It was saved by a recorder that opened `node.key` itself, or by the app
//! from the key it decrypted from `node.key` itself (never from a key
//! handed to the recorder), so a wrong key is refused before anything
//! starts, and the recorder goes on waiting for the right one.
//!
//! A key file only ever opened by an older version has no saved public key.
//! With Record from boot every start of the recorder runs the startup task,
//! so such a recorder may never open its key file itself. The app of this
//! version then saves it: when `node.pub` does not exist, it says so at
//! `prove` (`"saves_public_key": true`), and once the recorder's proof is
//! verified and it has decrypted the key, it creates `node.pub` from that
//! key's public half (never replacing a file that is there) before it sends
//! the key. The recorder takes nothing on trust: `key` checks the key
//! against `node.pub` as always, and refuses when it is still missing or
//! cannot be read. An older app does not say so and is refused at `prove`.
//!
//! The handover writes the key nowhere and logs no secret. A recorder that
//! has its key (or got it) ignores it. It only opens the recorder's own key:
//! a recorder that is not linked stays so until someone enters a code from
//! the portal, so a handover can never link or relink a recorder.

use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ed25519_dalek::{SigningKey, VerifyingKey};
use hmac::{Hmac, Mac};
use nw_core::ipc::RpcError;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::{identity, saved_link, validate_private_file};

/// The IPC method (served only on the protected transport).
pub const METHOD: &str = "cloud.key_handover";
/// How long a proven challenge may wait for its key.
pub const CHALLENGE_TTL: Duration = Duration::from_secs(60);
/// Challenges kept at once; a new one drops the oldest.
pub const MAX_PENDING: usize = 4;
/// The nonce file's name before the challenge id.
pub const FILE_PREFIX: &str = "key-handover-";
/// Domain of the proofs, shared with the app (`neurowatch.cloud.key_handover`).
const LABEL: &[u8] = b"neurowatch key handover v1";

/// Opens and starts the cloud with a handed-over key, or (`None`) with the
/// recorder's own key file; the error explains (without any secret) why it
/// could not.
pub type Launch = Box<dyn Fn(Option<SigningKey>) -> Result<(), String> + Send + Sync>;

struct Challenge {
    id: String,
    nonce: Zeroizing<[u8; 32]>,
    issued: Instant,
}

#[derive(Default)]
struct State {
    pending: VecDeque<Challenge>,
    /// The key was accepted, or the recorder is stopping: nothing more.
    done: bool,
    /// Why no key can be checked (no saved public key) was logged; the app
    /// asks every half minute, so it is said once.
    told_unchecked: bool,
}

/// Why a recorder without a saved public key takes no key.
const UNCHECKED: &str = "this recorder cannot check a handed-over key yet: no public half of \
     its key is saved";

/// The waiting cloud's side of the handover (see the module docs).
pub struct KeyHandover {
    cloud_dir: PathBuf,
    proof_dir: Option<PathBuf>,
    state: Mutex<State>,
    launch: Launch,
}

/// The folder the app writes nonces to: the IPC token's (`ipc::token`).
pub fn default_proof_dir() -> Option<PathBuf> {
    Some(dirs::data_local_dir()?.join("neurowatch"))
}

impl KeyHandover {
    pub fn new(cloud_dir: PathBuf, proof_dir: Option<PathBuf>, launch: Launch) -> Self {
        Self {
            cloud_dir,
            proof_dir,
            state: Mutex::new(State::default()),
            launch,
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, State>, RpcError> {
        self.state
            .lock()
            .map_err(|_| RpcError::internal("key handover state lock poisoned"))
    }

    /// The recorder is stopping: forget every challenge, accept nothing more.
    pub fn close(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.pending.clear();
            state.done = true;
        }
    }

    fn needed(&self, state: &State) -> bool {
        !state.done && saved_link(&self.cloud_dir).is_some()
    }

    /// The public key this recorder's own key has, read from disk now: a
    /// handed-over key must have it. Without one, no key is taken.
    fn trusted_key(&self, state: &mut State) -> Result<VerifyingKey, RpcError> {
        match identity::read(&self.cloud_dir) {
            Ok(Some(key)) => Ok(key),
            Ok(None) => {
                if !std::mem::replace(&mut state.told_unchecked, true) {
                    tracing::warn!(
                        "NeuroWatch Cloud waits for its key, but its key's public half is not \
                         saved, so a key the app hands over cannot be checked. The app of this \
                         version saves it when it hands the key over; the recorder saves it \
                         when it opens its key file itself (started after sign-in with Record \
                         from boot off, or with \"Also connect to NeuroWatch Cloud before \
                         sign-in\" on)"
                    );
                } else {
                    tracing::debug!("Cloud key handover refused: no saved public key");
                }
                Err(RpcError::invalid_params(UNCHECKED))
            }
            Err(error) => {
                tracing::warn!(%error, "Cloud key handover: the saved public key could not be read");
                Err(refused(
                    "this recorder's saved public key could not be read",
                ))
            }
        }
    }

    pub fn dispatch(&self, params: &Value) -> Result<Value, RpcError> {
        let params = params
            .as_object()
            .ok_or_else(|| RpcError::invalid_params("params must be an object"))?;
        match params.get("step").and_then(Value::as_str) {
            Some("query") => {
                only(params, &["step"])?;
                let mut state = self.lock()?;
                self.make_first_key(&mut state);
                Ok(json!({"needed": self.needed(&state)}))
            }
            Some("prove") => {
                only(params, &["step", "id", "saves_public_key"])?;
                self.prove(params)
            }
            Some("key") => {
                only(
                    params,
                    &["step", "id", "node_id", "key_file_sha256", "seed", "proof"],
                )?;
                self.key(params)
            }
            _ => Err(RpcError::invalid_params("step must be query, prove or key")),
        }
    }

    /// No key file yet: the app has nothing to hand over, but it runs, so the
    /// user is signed in and the recorder can make its key itself.
    fn make_first_key(&self, state: &mut State) {
        let missing = matches!(
            fs::symlink_metadata(self.cloud_dir.join("node.key")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        );
        if !missing || !self.needed(state) {
            return;
        }
        match (self.launch)(None) {
            Ok(()) => {
                state.done = true;
                state.pending.clear();
                tracing::info!("Cloud key made after the sign-in; NeuroWatch Cloud started");
            }
            // Asked again with the app's next query.
            Err(error) => tracing::debug!(%error, "The cloud key could not be made yet"),
        }
    }

    fn prove(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let id = challenge_id(params)?;
        let app_saves = match params.get("saves_public_key") {
            None => false,
            Some(Value::Bool(saves)) => *saves,
            Some(_) => {
                return Err(RpcError::invalid_params(
                    "saves_public_key must be true or false",
                ))
            }
        };
        let mut state = self.lock()?;
        if !self.needed(&state) {
            return Ok(json!({"needed": false}));
        }
        // A key that cannot be checked is not taken: refused before the app
        // decrypts anything (the app removes its nonce file). Unless no
        // public key is saved and the app says it saves it: from the key it
        // decrypts from `node.key` itself, once this proof has shown it talks
        // to its own account, and only where none is saved. `key` checks the
        // key against what is saved then, as always.
        let saved_by_the_app = app_saves && matches!(identity::read(&self.cloud_dir), Ok(None));
        if !saved_by_the_app {
            self.trusted_key(&mut state)?;
        }
        let dir = self.proof_dir.as_deref().ok_or_else(|| {
            RpcError::internal("this recorder has no private folder for the key handover")
        })?;
        let nonce = read_nonce(dir, id).map_err(|reason| {
            tracing::warn!(reason, "Cloud key handover: the proof file was refused");
            RpcError::invalid_params("the key handover proof file could not be used")
        })?;
        let proof = recorder_proof(&nonce, id)
            .ok_or_else(|| RpcError::internal("the key handover proof failed"))?;
        state.pending.retain(|challenge| challenge.id != id);
        while state.pending.len() >= MAX_PENDING {
            state.pending.pop_front();
        }
        state.pending.push_back(Challenge {
            id: id.to_owned(),
            nonce,
            issued: Instant::now(),
        });
        Ok(json!({"needed": true, "proof": proof}))
    }

    fn key(&self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let id = challenge_id(params)?;
        let field = |name: &str| {
            params
                .get(name)
                .and_then(Value::as_str)
                .ok_or_else(|| RpcError::invalid_params(format!("{name} is missing")))
        };
        let node_id = field("node_id")?;
        let digest = field("key_file_sha256")?;
        let seed_hex = Zeroizing::new(field("seed")?.to_owned());
        let proof = field("proof")?;
        let mut state = self.lock()?;
        if !self.needed(&state) {
            // Has its key already, or stopping: ignored.
            state.pending.clear();
            return Ok(json!({"needed": false, "accepted": false}));
        }
        // Single use: whatever happens next, this challenge is gone.
        let position = state.pending.iter().position(|c| c.id == id);
        let challenge = position
            .and_then(|at| state.pending.remove(at))
            .ok_or_else(|| refused("no such key handover; start again"))?;
        if challenge.issued.elapsed() > CHALLENGE_TTL {
            return Err(refused("the key handover expired; start again"));
        }
        if !client_proof_matches(&challenge.nonce, id, node_id, digest, &seed_hex, proof) {
            return Err(refused("the key handover proof does not match"));
        }
        // Re-read from disk: unlinked or linked again since the recorder
        // started means this key is not for the link it would start.
        if saved_link(&self.cloud_dir).as_deref() != Some(node_id) {
            return Err(refused(
                "the key is not for this recorder's current cloud link",
            ));
        }
        match key_file_digest(&self.cloud_dir) {
            Ok(on_disk) if on_disk == digest => {}
            Ok(_) => return Err(refused("the key does not match this recorder's key file")),
            Err(reason) => {
                tracing::warn!(reason, "Cloud key handover: the key file could not be read");
                return Err(refused("this recorder's key file could not be read"));
            }
        }
        let trusted = self.trusted_key(&mut state)?;
        let seed = decode_hex32(&seed_hex)
            .ok_or_else(|| refused("the key must be 32 bytes in hexadecimal"))?;
        let key = SigningKey::from_bytes(&seed);
        drop(seed);
        // The proofs and the digest only show the caller runs as this user;
        // the public key shows the key is this recorder's own. Refused before
        // anything starts: the cloud goes on waiting for the right key.
        if key.verifying_key().as_bytes() != trusted.as_bytes() {
            return Err(refused("the key is not this recorder's own key"));
        }
        (self.launch)(Some(key)).map_err(|error| {
            tracing::warn!(%error, "Cloud key handover: NeuroWatch Cloud did not start");
            RpcError::internal(format!(
                "NeuroWatch Cloud could not start with the key: {error}"
            ))
        })?;
        state.done = true;
        state.pending.clear();
        tracing::info!("Cloud key handed over by this user's app; NeuroWatch Cloud started");
        Ok(json!({"accepted": true}))
    }
}

fn refused(message: &'static str) -> RpcError {
    tracing::warn!(reason = message, "Cloud key handover refused");
    RpcError::invalid_params(message)
}

fn only(params: &Map<String, Value>, allowed: &[&str]) -> Result<(), RpcError> {
    match params.keys().find(|key| !allowed.contains(&key.as_str())) {
        Some(key) => Err(RpcError::invalid_params(format!("unknown field {key}"))),
        None => Ok(()),
    }
}

/// A challenge id: 32 lowercase hexadecimal characters (it names a file).
fn challenge_id(params: &Map<String, Value>) -> Result<&str, RpcError> {
    params
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| id.len() == 32 && is_lower_hex(id))
        .ok_or_else(|| RpcError::invalid_params("id must be 32 lowercase hexadecimal characters"))
}

fn is_lower_hex(text: &str) -> bool {
    text.bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn decode_hex32(text: &str) -> Option<Zeroizing<[u8; 32]>> {
    let text = text.as_bytes();
    if text.len() != 64 {
        return None;
    }
    let digit = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let mut out = Zeroizing::new([0u8; 32]);
    for (at, byte) in out.iter_mut().enumerate() {
        let high = digit(*text.get(at * 2)?)?;
        let low = digit(*text.get(at * 2 + 1)?)?;
        *byte = (high << 4) | low;
    }
    Some(out)
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn mac(nonce: &[u8; 32], role: &[u8], fields: &[&[u8]]) -> Option<Hmac<Sha256>> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(nonce).ok()?;
    mac.update(LABEL);
    mac.update(b"\0");
    mac.update(role);
    for field in fields {
        mac.update(b"\0");
        mac.update(field);
    }
    Some(mac)
}

/// What the recorder answers to `prove` (lowercase hex).
pub fn recorder_proof(nonce: &[u8; 32], id: &str) -> Option<String> {
    Some(to_hex(
        &mac(nonce, b"recorder", &[id.as_bytes()])?
            .finalize()
            .into_bytes(),
    ))
}

/// What the app sends with the key (lowercase hex).
pub fn client_proof(
    nonce: &[u8; 32],
    id: &str,
    node_id: &str,
    digest: &str,
    seed_hex: &str,
) -> Option<String> {
    Some(to_hex(
        &client_mac(nonce, id, node_id, digest, seed_hex)?
            .finalize()
            .into_bytes(),
    ))
}

fn client_mac(
    nonce: &[u8; 32],
    id: &str,
    node_id: &str,
    digest: &str,
    seed_hex: &str,
) -> Option<Hmac<Sha256>> {
    mac(
        nonce,
        b"client",
        &[
            id.as_bytes(),
            node_id.as_bytes(),
            digest.as_bytes(),
            seed_hex.as_bytes(),
        ],
    )
}

/// Compared in constant time.
fn client_proof_matches(
    nonce: &[u8; 32],
    id: &str,
    node_id: &str,
    digest: &str,
    seed_hex: &str,
    proof: &str,
) -> bool {
    let Some(given) = decode_hex32(proof) else {
        return false;
    };
    client_mac(nonce, id, node_id, digest, seed_hex)
        .is_some_and(|mac| mac.verify_slice(&given[..]).is_ok())
}

fn open_private(path: &Path) -> Result<fs::File, &'static str> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path).map_err(|_| "missing or not openable")?;
    validate_private_file(&file, path).map_err(|_| "not a private regular file")?;
    Ok(file)
}

/// Reads and deletes the app's nonce file `key-handover-<id>` in `dir`.
fn read_nonce(dir: &Path, id: &str) -> Result<Zeroizing<[u8; 32]>, &'static str> {
    let path = dir.join(format!("{FILE_PREFIX}{id}"));
    let file = open_private(&path)?;
    let mut text = Zeroizing::new(String::new());
    let read = file.take(80).read_to_string(&mut text);
    let _ = fs::remove_file(&path);
    read.map_err(|_| "unreadable")?;
    decode_hex32(text.trim()).ok_or("not a 32-byte nonce in hexadecimal")
}

/// SHA-256 (lowercase hex) of the key file as stored (on Windows, the DPAPI
/// blob): the app hands over the key it decrypted from the same bytes.
fn key_file_digest(cloud_dir: &Path) -> Result<String, &'static str> {
    let file = open_private(&cloud_dir.join("node.key"))?;
    let mut stored = Zeroizing::new(Vec::new());
    file.take(64 * 1024)
        .read_to_end(&mut stored)
        .map_err(|_| "unreadable")?;
    Ok(to_hex(&Sha256::digest(&stored[..])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const SEED: [u8; 32] = [42u8; 32];
    const NODE: &str = "6f2c1f0e-1111-4222-8333-944455556666";

    struct Fixture {
        root: PathBuf,
        cloud_dir: PathBuf,
        proof_dir: PathBuf,
        /// The keys the cloud was started with; None: its own key file.
        launched: Arc<Mutex<Vec<Option<[u8; 32]>>>>,
        handover: KeyHandover,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn private_write(path: &Path, bytes: &[u8]) {
        use std::io::Write;
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path).unwrap().write_all(bytes).unwrap();
    }

    fn private_dir(path: &Path) {
        fs::create_dir_all(path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    fn write_state(cloud_dir: &Path, phase: &str, node_id: &str) {
        let state = json!({
            "status": {
                "phase": phase,
                "endpoint": "https://cloud.invalid",
                "tenant_id": "tenant",
                "node_id": node_id,
                "auth_epoch": 1,
                "last_check_in": null,
            },
            "pending": null,
        });
        private_write(
            &cloud_dir.join("cloud-state.json"),
            state.to_string().as_bytes(),
        );
    }

    fn fixture_with(launch_result: Result<(), String>) -> Fixture {
        let root = std::env::temp_dir().join(format!("nw-key-handover-{}", uuid::Uuid::new_v4()));
        let cloud_dir = root.join("cloud-node");
        let proof_dir = root.join("local").join("neurowatch");
        private_dir(&cloud_dir);
        private_dir(&proof_dir);
        // The key file as Unix stores it; on Windows it is the DPAPI blob,
        // which the digest covers just the same.
        private_write(&cloud_dir.join("node.key"), &SEED);
        // Its public half, as the recorder saved it when it last opened the
        // key file itself.
        save_public_key(&cloud_dir, &SEED);
        write_state(&cloud_dir, "linked", NODE);
        let launched = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&launched);
        let handover = KeyHandover::new(
            cloud_dir.clone(),
            Some(proof_dir.clone()),
            Box::new(move |key: Option<SigningKey>| {
                seen.lock().unwrap().push(key.map(|key| key.to_bytes()));
                launch_result.clone()
            }),
        );
        Fixture {
            root,
            cloud_dir,
            proof_dir,
            launched,
            handover,
        }
    }

    fn fixture() -> Fixture {
        fixture_with(Ok(()))
    }

    /// What a recorder that opened (or made) the key file with `seed` saves.
    fn save_public_key(cloud_dir: &Path, seed: &[u8; 32]) {
        identity::record(cloud_dir, &SigningKey::from_bytes(seed).verifying_key()).unwrap();
    }

    fn needed(f: &Fixture) -> bool {
        f.handover.dispatch(&json!({"step": "query"})).unwrap()["needed"] == true
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        to_hex(&Sha256::digest(bytes))
    }

    /// The app's side of `prove`: a nonce file, then the recorder's answer.
    fn prove(f: &Fixture, id: &str, nonce: [u8; 32]) -> Result<Value, RpcError> {
        private_write(
            &f.proof_dir.join(format!("{FILE_PREFIX}{id}")),
            to_hex(&nonce).as_bytes(),
        );
        f.handover.dispatch(&json!({"step": "prove", "id": id}))
    }

    /// `prove` from an app that saves the public key when none is saved.
    fn prove_saving(f: &Fixture, id: &str, nonce: [u8; 32]) -> Result<Value, RpcError> {
        private_write(
            &f.proof_dir.join(format!("{FILE_PREFIX}{id}")),
            to_hex(&nonce).as_bytes(),
        );
        f.handover
            .dispatch(&json!({"step": "prove", "id": id, "saves_public_key": true}))
    }

    /// `node.pub` as the app writes it for `SEED`; the app's tests
    /// (`tests/ui/cloud/test_key_handover.py`) check the same vector.
    const APP_PUBLIC_KEY_FILE: &str = "GX9rI-FshTLGq8g4-s1ep4m-DHaykgM0A5v6iz02jWE\n";

    fn key_request(id: &str, nonce: [u8; 32], node_id: &str, digest: &str, seed: &[u8]) -> Value {
        let seed_hex = to_hex(seed);
        json!({
            "step": "key",
            "id": id,
            "node_id": node_id,
            "key_file_sha256": digest,
            "seed": seed_hex,
            "proof": client_proof(&nonce, id, node_id, digest, &seed_hex).unwrap(),
        })
    }

    fn message(error: RpcError) -> String {
        error.message
    }

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const NONCE: [u8; 32] = [7u8; 32];

    #[test]
    fn the_whole_handover_starts_the_cloud_with_the_key_in_memory() {
        let f = fixture();
        let query = f.handover.dispatch(&json!({"step": "query"})).unwrap();
        assert_eq!(query, json!({"needed": true}));

        let proved = prove(&f, ID, NONCE).unwrap();
        assert_eq!(proved["needed"], true);
        assert_eq!(
            proved["proof"].as_str(),
            recorder_proof(&NONCE, ID).as_deref()
        );
        assert!(
            !f.proof_dir.join(format!("{FILE_PREFIX}{ID}")).exists(),
            "the nonce file is deleted once read"
        );

        let key_file = fs::read(f.cloud_dir.join("node.key")).unwrap();
        let state_file = fs::read(f.cloud_dir.join("cloud-state.json")).unwrap();
        let public_file = fs::read(f.cloud_dir.join(identity::FILE)).unwrap();
        let accepted = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &sha256_hex(&key_file), &SEED))
            .unwrap();
        assert_eq!(accepted, json!({"accepted": true}));
        assert_eq!(*f.launched.lock().unwrap(), vec![Some(SEED)]);
        // Nothing on disk changed: the key stays in memory, and a handed-over
        // key never saves its own public half.
        assert_eq!(fs::read(f.cloud_dir.join("node.key")).unwrap(), key_file);
        assert_eq!(
            fs::read(f.cloud_dir.join("cloud-state.json")).unwrap(),
            state_file
        );
        assert_eq!(
            fs::read(f.cloud_dir.join(identity::FILE)).unwrap(),
            public_file
        );

        // Has its key now: every later handover is ignored.
        assert_eq!(
            f.handover.dispatch(&json!({"step": "query"})).unwrap(),
            json!({"needed": false})
        );
        assert_eq!(
            prove(&f, "ffffffffffffffffffffffffffffffff", NONCE).unwrap(),
            json!({"needed": false})
        );
        let again = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &sha256_hex(&key_file), &SEED))
            .unwrap();
        assert_eq!(again["accepted"], false);
        assert_eq!(f.launched.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_recorder_that_is_not_linked_gets_its_key_and_stays_unlinked() {
        let digest = sha256_hex(&SEED);
        for phase in [
            None,
            Some("unlinked"),
            Some("awaiting_claim"),
            Some("awaiting_local_confirmation"),
        ] {
            let f = fixture();
            let state_file = f.cloud_dir.join("cloud-state.json");
            match phase {
                Some(phase) => write_state(&f.cloud_dir, phase, NODE),
                None => fs::remove_file(&state_file).unwrap(),
            }
            let state = fs::read(&state_file).ok();
            assert_eq!(
                f.handover.dispatch(&json!({"step": "query"})).unwrap(),
                json!({"needed": true}),
                "{phase:?}"
            );
            // A key named for a link this recorder does not have: refused.
            prove(&f, ID, NONCE).unwrap();
            let other = f
                .handover
                .dispatch(&key_request(ID, NONCE, NODE, &digest, &SEED))
                .unwrap_err();
            assert!(message(other).contains("current cloud link"), "{phase:?}");
            assert!(f.launched.lock().unwrap().is_empty());

            prove(&f, ID, NONCE).unwrap();
            let accepted = f
                .handover
                .dispatch(&key_request(ID, NONCE, "", &digest, &SEED))
                .unwrap();
            assert_eq!(accepted, json!({"accepted": true}), "{phase:?}");
            assert_eq!(*f.launched.lock().unwrap(), vec![Some(SEED)]);
            assert_eq!(fs::read(&state_file).ok(), state, "nothing was linked");
        }
    }

    #[test]
    fn with_an_unreadable_state_nothing_waits_and_nothing_is_read() {
        let f = fixture();
        private_write(&f.cloud_dir.join("cloud-state.json"), b"not json");
        assert_eq!(
            f.handover.dispatch(&json!({"step": "query"})).unwrap(),
            json!({"needed": false})
        );
        assert_eq!(prove(&f, ID, NONCE).unwrap(), json!({"needed": false}));
        // Not needed: the recorder did not touch the app's file.
        assert!(f.proof_dir.join(format!("{FILE_PREFIX}{ID}")).exists());
        assert!(f.launched.lock().unwrap().is_empty());
    }

    /// Installed, never opened, restarted: no key was ever made. Nothing can
    /// be handed over; the recorder makes its key at the app's first query.
    #[test]
    fn without_a_key_file_the_recorder_makes_its_key_when_the_app_asks() {
        let query = json!({"step": "query"});
        let f = fixture();
        fs::remove_file(f.cloud_dir.join("node.key")).unwrap();
        fs::remove_file(f.cloud_dir.join("cloud-state.json")).unwrap();
        assert_eq!(
            f.handover.dispatch(&query).unwrap(),
            json!({"needed": false})
        );
        assert_eq!(*f.launched.lock().unwrap(), vec![None]);
        f.handover.dispatch(&query).unwrap();
        assert_eq!(f.launched.lock().unwrap().len(), 1, "started once");

        // Windows still refuses: it waits and tries again when asked again.
        let f = fixture_with(Err("not yet".into()));
        fs::remove_file(f.cloud_dir.join("node.key")).unwrap();
        for tries in 1..=2 {
            assert_eq!(
                f.handover.dispatch(&query).unwrap(),
                json!({"needed": true})
            );
            assert_eq!(f.launched.lock().unwrap().len(), tries);
        }
        // Stopping: nothing more is made.
        f.handover.close();
        f.handover.dispatch(&query).unwrap();
        assert_eq!(f.launched.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_key_after_unlinking_or_relinking_is_refused() {
        let f = fixture();
        let digest = sha256_hex(&SEED);
        prove(&f, ID, NONCE).unwrap();
        // Linked again as another node while the recorder ran.
        write_state(&f.cloud_dir, "linked", "another-node");
        let refused = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &digest, &SEED))
            .unwrap_err();
        assert!(message(refused).contains("current cloud link"));

        // Unlinked after the challenge was proven: the key of the old link is
        // refused, nothing starts.
        write_state(&f.cloud_dir, "linked", NODE);
        prove(&f, ID, NONCE).unwrap();
        write_state(&f.cloud_dir, "unlinked", NODE);
        let refused = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &digest, &SEED))
            .unwrap_err();
        assert!(message(refused).contains("current cloud link"));
        assert!(f.launched.lock().unwrap().is_empty());
    }

    #[test]
    fn a_key_for_another_recorder_or_key_file_is_refused() {
        let f = fixture();
        let digest = sha256_hex(&SEED);
        prove(&f, ID, NONCE).unwrap();
        let other_node = f
            .handover
            .dispatch(&key_request(ID, NONCE, "another-node", &digest, &SEED))
            .unwrap_err();
        assert!(message(other_node).contains("current cloud link"));

        prove(&f, ID, NONCE).unwrap();
        let other_file = f
            .handover
            .dispatch(&key_request(
                ID,
                NONCE,
                NODE,
                &sha256_hex(b"another key file"),
                &SEED,
            ))
            .unwrap_err();
        assert!(message(other_file).contains("key file"));

        prove(&f, ID, NONCE).unwrap();
        let short = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &digest, &SEED[..31]))
            .unwrap_err();
        assert!(message(short).contains("32 bytes"));
        assert!(f.launched.lock().unwrap().is_empty());
    }

    /// Another program of this user can read the nonce file and make valid
    /// proofs, for this recorder's node id and key file: a key that is not
    /// the recorder's own is still refused, before anything starts, and the
    /// right key handed over afterwards is taken.
    #[test]
    fn a_key_that_is_not_the_recorders_own_is_refused_and_the_right_one_still_starts() {
        const OTHER: [u8; 32] = [43u8; 32];
        let digest = sha256_hex(&SEED);
        for node_id in [NODE, ""] {
            let f = fixture();
            if node_id.is_empty() {
                write_state(&f.cloud_dir, "unlinked", NODE);
            }
            for attempt in ["0123456789abcdef0123456789abcde0", ID] {
                prove(&f, attempt, NONCE).unwrap();
                let wrong = f
                    .handover
                    .dispatch(&key_request(attempt, NONCE, node_id, &digest, &OTHER))
                    .unwrap_err();
                assert!(
                    message(wrong).contains("not this recorder's own key"),
                    "{node_id:?}"
                );
                assert!(f.launched.lock().unwrap().is_empty(), "nothing started");
                assert!(!f.handover.state.lock().unwrap().done);
                assert!(needed(&f), "it still waits for its key");
            }

            prove(&f, ID, NONCE).unwrap();
            let accepted = f
                .handover
                .dispatch(&key_request(ID, NONCE, node_id, &digest, &SEED))
                .unwrap();
            assert_eq!(accepted, json!({"accepted": true}), "{node_id:?}");
            assert_eq!(*f.launched.lock().unwrap(), vec![Some(SEED)]);
            assert!(!needed(&f));
        }
    }

    /// A key file only ever opened by an older version has no saved public
    /// key: no key can be checked, so none is taken, and the app is refused
    /// before it decrypts anything. Once the recorder has opened its key file
    /// itself (and saved the public key), a handover works.
    #[test]
    fn without_a_saved_public_key_no_key_is_taken() {
        let f = fixture();
        let digest = sha256_hex(&SEED);
        fs::remove_file(f.cloud_dir.join(identity::FILE)).unwrap();
        assert!(needed(&f), "it waits for its key all the same");
        for _ in 0..2 {
            let refused = prove(&f, ID, NONCE).unwrap_err();
            assert!(message(refused).contains("cannot check"));
            // Refused before the nonce was read: the app removes its file.
            let nonce_file = f.proof_dir.join(format!("{FILE_PREFIX}{ID}"));
            assert!(nonce_file.exists());
            fs::remove_file(nonce_file).unwrap();
        }
        assert!(f.handover.state.lock().unwrap().told_unchecked);
        let unproven = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &digest, &SEED))
            .unwrap_err();
        assert!(message(unproven).contains("no such key handover"));

        // Saved between the proof and the key, then removed again: the key
        // is refused all the same.
        save_public_key(&f.cloud_dir, &SEED);
        prove(&f, ID, NONCE).unwrap();
        fs::remove_file(f.cloud_dir.join(identity::FILE)).unwrap();
        let refused = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &digest, &SEED))
            .unwrap_err();
        assert!(message(refused).contains("cannot check"));
        assert!(f.launched.lock().unwrap().is_empty());
        assert!(needed(&f));

        // The recorder opened its key file itself once: it is checked now.
        save_public_key(&f.cloud_dir, &SEED);
        prove(&f, ID, NONCE).unwrap();
        let accepted = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &digest, &SEED))
            .unwrap();
        assert_eq!(accepted, json!({"accepted": true}));
        assert_eq!(*f.launched.lock().unwrap(), vec![Some(SEED)]);
    }

    /// The app writes `node.pub` itself (from the key it decrypted) in the
    /// recorder's format: the same bytes, checked the same way.
    #[test]
    fn a_public_key_saved_in_the_apps_format_is_checked_like_the_recorders_own() {
        let f = fixture();
        assert_eq!(
            fs::read_to_string(f.cloud_dir.join(identity::FILE)).unwrap(),
            APP_PUBLIC_KEY_FILE,
            "the recorder writes what the app writes"
        );
        let digest = sha256_hex(&SEED);
        for (seed, accepted) in [([43u8; 32], false), (SEED, true)] {
            let f = fixture();
            fs::remove_file(f.cloud_dir.join(identity::FILE)).unwrap();
            private_write(
                &f.cloud_dir.join(identity::FILE),
                APP_PUBLIC_KEY_FILE.as_bytes(),
            );
            prove(&f, ID, NONCE).unwrap();
            let answer = f
                .handover
                .dispatch(&key_request(ID, NONCE, NODE, &digest, &seed));
            if accepted {
                assert_eq!(answer.unwrap(), json!({"accepted": true}));
                assert_eq!(*f.launched.lock().unwrap(), vec![Some(SEED)]);
            } else {
                let refused = answer.unwrap_err();
                assert!(message(refused).contains("not this recorder's own key"));
                assert!(f.launched.lock().unwrap().is_empty());
                assert!(needed(&f));
            }
        }
    }

    /// Record from boot, key file from an older version: no public key is
    /// saved. An older app is refused at `prove` as before; an app that says
    /// it saves the public key gets the proof, and its key is checked
    /// against what is saved when it arrives: nothing taken on trust.
    #[test]
    fn an_app_that_saves_the_public_key_gets_the_proof_and_its_key_is_still_checked() {
        let f = fixture();
        let digest = sha256_hex(&SEED);
        let public_file = f.cloud_dir.join(identity::FILE);
        fs::remove_file(&public_file).unwrap();

        let older_app = prove(&f, ID, NONCE).unwrap_err();
        assert!(message(older_app).contains("cannot check"));
        fs::remove_file(f.proof_dir.join(format!("{FILE_PREFIX}{ID}"))).unwrap();

        let proved = prove_saving(&f, ID, NONCE).unwrap();
        assert_eq!(
            proved["proof"].as_str(),
            recorder_proof(&NONCE, ID).as_deref()
        );
        assert!(!public_file.exists(), "the recorder writes nothing");
        // The app did not save it after all: refused, still waiting.
        let unsaved = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &digest, &SEED))
            .unwrap_err();
        assert!(message(unsaved).contains("cannot check"));
        assert!(f.launched.lock().unwrap().is_empty());
        assert!(!f.handover.state.lock().unwrap().done);
        assert!(needed(&f));

        // Saved for another key than the one handed over: refused.
        prove_saving(&f, ID, NONCE).unwrap();
        save_public_key(&f.cloud_dir, &[43u8; 32]);
        let other = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &digest, &SEED))
            .unwrap_err();
        assert!(message(other).contains("not this recorder's own key"));
        assert!(f.launched.lock().unwrap().is_empty());
        fs::remove_file(&public_file).unwrap();

        // Saved by the app from the key it decrypted: taken.
        prove_saving(&f, ID, NONCE).unwrap();
        private_write(&public_file, APP_PUBLIC_KEY_FILE.as_bytes());
        let accepted = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &digest, &SEED))
            .unwrap();
        assert_eq!(accepted, json!({"accepted": true}));
        assert_eq!(*f.launched.lock().unwrap(), vec![Some(SEED)]);
    }

    /// Saying it saves the public key changes nothing where one is saved
    /// (the app never replaces it), nor where it cannot be read.
    #[test]
    fn saving_the_public_key_is_offered_only_where_none_is_saved() {
        let f = fixture();
        let digest = sha256_hex(&SEED);
        prove_saving(&f, ID, NONCE).unwrap();
        let other = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &digest, &[43u8; 32]))
            .unwrap_err();
        assert!(message(other).contains("not this recorder's own key"));

        private_write(&f.cloud_dir.join(identity::FILE), b"damaged");
        let damaged = prove_saving(&f, ID, NONCE).unwrap_err();
        assert!(message(damaged).contains("could not be read"));

        fs::remove_file(f.cloud_dir.join(identity::FILE)).unwrap();
        for (value, error) in [
            (json!(false), "cannot check"),
            (json!("yes"), "true or false"),
        ] {
            private_write(
                &f.proof_dir.join(format!("{FILE_PREFIX}{ID}")),
                to_hex(&NONCE).as_bytes(),
            );
            let refused = f
                .handover
                .dispatch(&json!({"step": "prove", "id": ID, "saves_public_key": value}))
                .unwrap_err();
            assert!(message(refused).contains(error), "{value}");
        }
        assert!(f.launched.lock().unwrap().is_empty());
    }

    #[test]
    fn a_saved_public_key_that_cannot_be_read_takes_no_key() {
        let f = fixture();
        let digest = sha256_hex(&SEED);
        prove(&f, ID, NONCE).unwrap();
        private_write(&f.cloud_dir.join(identity::FILE), b"damaged");
        let refused = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &digest, &SEED))
            .unwrap_err();
        assert!(message(refused).contains("could not be read"));
        let refused = prove(&f, ID, NONCE).unwrap_err();
        assert!(message(refused).contains("could not be read"));
        assert!(f.launched.lock().unwrap().is_empty());
        assert!(needed(&f));
    }

    /// Unlinking keeps the key, and linking again (under a new node id) uses
    /// it again: the saved public key stays right, the key is taken for the
    /// new link and another key is still refused.
    #[test]
    fn the_saved_public_key_follows_the_key_across_unlinking_and_linking_again() {
        const RELINKED: &str = "7a1d2c3b-5555-4666-8777-988899990000";
        let digest = sha256_hex(&SEED);
        let f = fixture();
        write_state(&f.cloud_dir, "unlinked", NODE);
        write_state(&f.cloud_dir, "linked", RELINKED);
        prove(&f, ID, NONCE).unwrap();
        let old_link = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &digest, &SEED))
            .unwrap_err();
        assert!(message(old_link).contains("current cloud link"));
        prove(&f, ID, NONCE).unwrap();
        let other = f
            .handover
            .dispatch(&key_request(ID, NONCE, RELINKED, &digest, &[1u8; 32]))
            .unwrap_err();
        assert!(message(other).contains("not this recorder's own key"));
        prove(&f, ID, NONCE).unwrap();
        let accepted = f
            .handover
            .dispatch(&key_request(ID, NONCE, RELINKED, &digest, &SEED))
            .unwrap();
        assert_eq!(accepted, json!({"accepted": true}));
        assert_eq!(*f.launched.lock().unwrap(), vec![Some(SEED)]);
    }

    /// A key file made anew by something that did not save its public half
    /// (an older version, after the file was deleted): the saved public key
    /// names the old key, so the new one is refused until the recorder has
    /// opened the new file itself and saved its public half.
    #[test]
    fn a_saved_public_key_for_an_earlier_key_file_takes_no_other_key() {
        const NEW_SEED: [u8; 32] = [44u8; 32];
        let f = fixture();
        private_write(&f.cloud_dir.join("node.key"), &NEW_SEED);
        let digest = sha256_hex(&NEW_SEED);
        prove(&f, ID, NONCE).unwrap();
        let refused = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &digest, &NEW_SEED))
            .unwrap_err();
        assert!(message(refused).contains("not this recorder's own key"));
        assert!(f.launched.lock().unwrap().is_empty());

        save_public_key(&f.cloud_dir, &NEW_SEED);
        prove(&f, ID, NONCE).unwrap();
        let accepted = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &digest, &NEW_SEED))
            .unwrap();
        assert_eq!(accepted, json!({"accepted": true}));
        assert_eq!(*f.launched.lock().unwrap(), vec![Some(NEW_SEED)]);
    }

    #[test]
    fn the_client_proof_must_come_from_the_nonce_and_cover_every_field() {
        let f = fixture();
        let digest = sha256_hex(&SEED);
        // Signed with a nonce the caller made up (it could not read the
        // file): refused.
        prove(&f, ID, NONCE).unwrap();
        let forged = f
            .handover
            .dispatch(&key_request(ID, [9u8; 32], NODE, &digest, &SEED))
            .unwrap_err();
        assert!(message(forged).contains("proof does not match"));

        // A field changed after the proof was made: refused.
        prove(&f, ID, NONCE).unwrap();
        let mut request = key_request(ID, NONCE, NODE, &digest, &SEED);
        request["seed"] = json!(to_hex(&[1u8; 32]));
        let changed = f.handover.dispatch(&request).unwrap_err();
        assert!(message(changed).contains("proof does not match"));
        assert!(f.launched.lock().unwrap().is_empty());
    }

    #[test]
    fn a_challenge_is_used_once() {
        let f = fixture_with(Err("the cloud did not start".into()));
        let digest = sha256_hex(&SEED);
        prove(&f, ID, NONCE).unwrap();
        // Refused (here the start failed): the challenge is gone anyway.
        let failed = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &digest, &SEED))
            .unwrap_err();
        assert!(message(failed).contains("could not start"));
        let replay = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &digest, &SEED))
            .unwrap_err();
        assert!(message(replay).contains("no such key handover"));
        // A failed start leaves the cloud waiting for another try.
        assert_eq!(
            f.handover.dispatch(&json!({"step": "query"})).unwrap(),
            json!({"needed": true})
        );
    }

    #[test]
    fn an_expired_challenge_is_refused() {
        let f = fixture();
        prove(&f, ID, NONCE).unwrap();
        {
            let mut state = f.handover.state.lock().unwrap();
            let challenge = state.pending.back_mut().unwrap();
            challenge.issued = Instant::now() - CHALLENGE_TTL - Duration::from_secs(1);
        }
        let expired = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &sha256_hex(&SEED), &SEED))
            .unwrap_err();
        assert!(message(expired).contains("expired"));
        assert!(f.launched.lock().unwrap().is_empty());
    }

    #[test]
    fn at_most_a_few_challenges_wait() {
        let f = fixture();
        let ids: Vec<String> = (0..MAX_PENDING + 2).map(|n| format!("{n:032x}")).collect();
        for id in &ids {
            prove(&f, id, NONCE).unwrap();
        }
        let pending: Vec<String> = f
            .handover
            .state
            .lock()
            .unwrap()
            .pending
            .iter()
            .map(|c| c.id.clone())
            .collect();
        assert_eq!(pending, ids[2..].to_vec());
        // The dropped oldest cannot be used any more.
        let dropped = f
            .handover
            .dispatch(&key_request(
                &ids[0],
                NONCE,
                NODE,
                &sha256_hex(&SEED),
                &SEED,
            ))
            .unwrap_err();
        assert!(message(dropped).contains("no such key handover"));
    }

    #[test]
    fn a_bad_or_missing_proof_file_is_refused() {
        let f = fixture();
        // No file.
        let missing = f
            .handover
            .dispatch(&json!({"step": "prove", "id": ID}))
            .unwrap_err();
        assert!(message(missing).contains("could not be used"));
        // Not a nonce.
        private_write(&f.proof_dir.join(format!("{FILE_PREFIX}{ID}")), b"short");
        assert!(f
            .handover
            .dispatch(&json!({"step": "prove", "id": ID}))
            .is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Readable by others: not this user's private proof.
            let path = f.proof_dir.join(format!("{FILE_PREFIX}{ID}"));
            private_write(&path, to_hex(&NONCE).as_bytes());
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(f
                .handover
                .dispatch(&json!({"step": "prove", "id": ID}))
                .is_err());
            // A link to somewhere else is not followed.
            fs::remove_file(&path).unwrap();
            let elsewhere = f.root.join("elsewhere");
            private_write(&elsewhere, to_hex(&NONCE).as_bytes());
            std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
            assert!(f
                .handover
                .dispatch(&json!({"step": "prove", "id": ID}))
                .is_err());
        }
        // Ids name files: anything but 32 lowercase hex characters is refused.
        for id in [
            "../../etc/passwd",
            "ABCDEF0123456789ABCDEF0123456789",
            "",
            "0",
        ] {
            assert!(f
                .handover
                .dispatch(&json!({"step": "prove", "id": id}))
                .is_err());
        }
        let no_dir = KeyHandover::new(f.cloud_dir.clone(), None, Box::new(|_| Ok(())));
        assert!(no_dir
            .dispatch(&json!({"step": "prove", "id": ID}))
            .is_err());
    }

    #[test]
    fn requests_of_the_wrong_shape_are_refused() {
        let f = fixture();
        for params in [
            json!([]),
            json!({}),
            json!({"step": "other"}),
            json!({"step": "query", "seed": "00"}),
            json!({"step": "prove", "id": ID, "extra": 1}),
            json!({"step": "key", "id": ID}),
        ] {
            assert!(f.handover.dispatch(&params).is_err(), "{params}");
        }
    }

    #[test]
    fn after_close_nothing_is_accepted() {
        let f = fixture();
        prove(&f, ID, NONCE).unwrap();
        f.handover.close();
        assert_eq!(
            f.handover.dispatch(&json!({"step": "query"})).unwrap(),
            json!({"needed": false})
        );
        let ignored = f
            .handover
            .dispatch(&key_request(ID, NONCE, NODE, &sha256_hex(&SEED), &SEED))
            .unwrap();
        assert_eq!(ignored["accepted"], false);
        assert!(f.launched.lock().unwrap().is_empty());
    }

    #[test]
    fn no_error_carries_a_secret() {
        let f = fixture();
        let digest = sha256_hex(&SEED);
        let seed_hex = to_hex(&SEED);
        let nonce_hex = to_hex(&NONCE);
        let mut errors = Vec::new();
        prove(&f, ID, NONCE).unwrap();
        errors.push(
            f.handover
                .dispatch(&key_request(ID, NONCE, "other", &digest, &SEED))
                .unwrap_err(),
        );
        prove(&f, ID, NONCE).unwrap();
        errors.push(
            f.handover
                .dispatch(&key_request(ID, [1u8; 32], NODE, &digest, &SEED))
                .unwrap_err(),
        );
        // Another key: neither it nor its public half is told.
        let other = [43u8; 32];
        prove(&f, ID, NONCE).unwrap();
        errors.push(
            f.handover
                .dispatch(&key_request(ID, NONCE, NODE, &digest, &other))
                .unwrap_err(),
        );
        let other_hex = to_hex(&other);
        for error in errors {
            let text = format!("{} {:?}", error.message, error.data);
            assert!(
                !text.contains(&seed_hex)
                    && !text.contains(&nonce_hex)
                    && !text.contains(&other_hex),
                "{text}"
            );
        }
    }

    /// The same vector is checked by the app's tests
    /// (`tests/ui/cloud/test_key_handover.py`).
    #[test]
    fn the_proofs_match_the_apps() {
        let nonce: [u8; 32] = std::array::from_fn(|n| n as u8);
        assert_eq!(
            recorder_proof(&nonce, ID).unwrap(),
            "2c58e459bf619b49af0c8c528d58f450df777c0685cbdf05a7f67d58179679f2"
        );
        assert_eq!(
            client_proof(&nonce, ID, NODE, &sha256_hex(b"blob"), &to_hex(&SEED)).unwrap(),
            "2a9b6d4700b97e4ca123c8a661594b271afaa804c330cc6d7889268641f6b9c1"
        );
    }
}
