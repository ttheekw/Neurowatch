//! What a paired owner approved the cloud to use on this recorder: the key
//! Cloud Backup is encrypted to, and the hosted plugins that get cameras.
//!
//! The portal names both (backup tickets, `service-tickets`), but its word is
//! not enough: backup seals only to the approved key ([`Approvals::backup_key`])
//! and a hosted plugin runs only with the approved server key, permissions and
//! cameras ([`Approvals::review`]). An owner approves over the sealed channel
//! (`approvals.*`, `remote_config`), so a compromised portal can neither put
//! its own key in a ticket nor point cameras at a server of its own.
//!
//! Approvals are kept beside the cloud node's state and belong to the
//! recorder's current device list: unlinking, or a local reset of the list,
//! ends them. While the list cannot be read they stay as they are (footage
//! goes on), and cannot be changed, as no device is accepted.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::sync::watch;

use super::link::devices::{read_private, write_private};
use super::link::services::{ServiceEntry, BACKUP_SERVICE};
use super::link::CloudNode;
use super::services::{approved_permissions, label};
use crate::audit::{Action, AuditLog, Caller, NewEntry};

const FILE: &str = "approvals.json";
const MAX_SERVICES: usize = 64;
const MAX_CAMERAS: usize = 1024;
const MAX_ID: usize = 128;
/// Reading the approvals asks the portal again, at most this often.
const LOOK_AGAIN: Duration = Duration::from_secs(5);

/// The link and device list approvals belong to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trust {
    pub node_id: String,
    /// `None` while the list cannot be read.
    pub list: Option<String>,
}

type TrustSource = Box<dyn Fn() -> Option<Trust> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovedKey {
    public_key: String,
    by: String,
    at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApprovedPlugin {
    public_key: String,
    cameras: Vec<String>,
    permissions: Vec<String>,
    by: String,
    at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    node_id: String,
    list: String,
    #[serde(default)]
    backup_key: Option<ApprovedKey>,
    #[serde(default)]
    plugins: BTreeMap<String, ApprovedPlugin>,
}

/// A hosted plugin as the portal offers it now (all its parts together).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Offer {
    label: Option<String>,
    /// More than one while its parts have different keys.
    public_keys: Vec<String>,
    permissions: Vec<String>,
    cameras: Vec<String>,
}

#[derive(Default)]
struct Inner {
    saved: Option<Saved>,
    plugins: BTreeMap<String, Offer>,
    backup_key: Option<String>,
    looked: Option<std::time::Instant>,
}

pub struct Approvals {
    dir: PathBuf,
    trust: TrustSource,
    audit: Option<Arc<AuditLog>>,
    inner: Mutex<Inner>,
    /// Counts changes (and requests to look again): wakes the loops.
    changed: watch::Sender<u64>,
}

fn is_id(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_ID && !text.chars().any(char::is_control)
}

/// A 32-byte key as lowercase hex.
fn key_text(value: Option<&Value>) -> Result<String, String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(str::to_ascii_lowercase)
        .ok_or_else(|| "public_key must be 64 hexadecimal characters".to_owned())
}

fn ids(params: &Map<String, Value>, field: &str, most: usize) -> Result<Vec<String>, String> {
    let list = params
        .get(field)
        .and_then(Value::as_array)
        .filter(|list| list.len() <= most)
        .ok_or_else(|| format!("{field} must be a list of at most {most}"))?;
    let mut out: Vec<String> = Vec::with_capacity(list.len());
    for item in list {
        let id = item
            .as_str()
            .filter(|id| is_id(id))
            .ok_or_else(|| format!("{field} has an invalid entry"))?;
        out.push(id.to_owned());
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

fn only(params: &Map<String, Value>, known: &[&str]) -> Result<(), String> {
    match params.keys().find(|key| !known.contains(&key.as_str())) {
        Some(key) => Err(format!("{key} is not expected")),
        None => Ok(()),
    }
}

impl Approvals {
    /// The approvals of `node`'s current link and device list.
    pub fn of_node(node: CloudNode, audit: Option<Arc<AuditLog>>) -> Self {
        let dir = node.state_dir();
        Self::new(dir, Box::new(move || node.trust()), audit)
    }

    pub fn new(dir: PathBuf, trust: TrustSource, audit: Option<Arc<AuditLog>>) -> Self {
        let saved = match read_private(&dir.join(FILE)) {
            Ok(None) => None,
            Ok(Some(bytes)) => match serde_json::from_slice(&bytes) {
                Ok(saved) => Some(saved),
                Err(error) => {
                    tracing::error!(%error, "The approvals for the cloud cannot be read: nothing is approved");
                    None
                }
            },
            Err(error) => {
                tracing::error!(%error, "The approvals for the cloud cannot be read: nothing is approved");
                None
            }
        };
        Self {
            dir,
            trust,
            audit,
            inner: Mutex::new(Inner {
                saved,
                ..Inner::default()
            }),
            changed: watch::channel(0).0,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// What wakes a loop that follows the approvals.
    pub fn changes(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    fn wake(&self) {
        self.changed.send_modify(|count| *count += 1);
    }

    /// What was approved under the current link and device list.
    fn current(&self) -> Option<Saved> {
        // Outside our own lock: it takes the cloud node's.
        let trust = (self.trust)()?;
        self.lock().saved.clone().filter(|saved| {
            saved.node_id == trust.node_id && trust.list.is_none_or(|list| list == saved.list)
        })
    }

    /// The one key Cloud Backup may encrypt to.
    pub fn backup_key(&self) -> Option<[u8; 32]> {
        nw_backup_protocol::seal::checked_public_key(&self.current()?.backup_key?.public_key).ok()
    }

    /// The key the newest backup ticket names (for `approvals.get`).
    pub fn offered_backup_key(&self, key: Option<String>) {
        self.lock().backup_key = key;
    }

    /// The portal's entries as they may be used: a plugin with exactly the
    /// approved server key and no permission beyond the approved ones keeps
    /// its approved cameras; any other is left out. Also what is waiting for
    /// an owner, in plain words, by service.
    pub fn review(&self, entries: Vec<ServiceEntry>) -> (Vec<ServiceEntry>, Vec<(String, String)>) {
        let mut offers: BTreeMap<String, Offer> = BTreeMap::new();
        for entry in entries.iter().filter(|e| e.service != BACKUP_SERVICE) {
            let offer = offers.entry(entry.service.clone()).or_default();
            offer.label = offer.label.take().or_else(|| label(entry));
            let mut add = |list: fn(&mut Offer) -> &mut Vec<String>, value: String| {
                let list = list(offer);
                if !list.contains(&value) {
                    list.push(value);
                }
            };
            if let Some(key) = &entry.public_key {
                add(|o| &mut o.public_keys, key.to_ascii_lowercase());
            }
            for permission in approved_permissions(entry) {
                add(|o| &mut o.permissions, permission);
            }
            for camera in &entry.cameras {
                add(|o| &mut o.cameras, camera.clone());
            }
        }
        let approved = self
            .current()
            .map(|saved| saved.plugins)
            .unwrap_or_default();
        let mut waiting: Vec<(String, String)> = Vec::new();
        let mut wait = |service: &str, why: &str| {
            let note = (service.to_owned(), why.to_owned());
            if !waiting.contains(&note) {
                waiting.push(note);
            }
        };
        let allowed = entries
            .into_iter()
            .filter_map(|mut entry| {
                if entry.service == BACKUP_SERVICE {
                    return Some(entry);
                }
                let Some(plugin) = approved.get(&entry.service) else {
                    wait(&entry.service, WAITING);
                    return None;
                };
                let same_key = entry
                    .public_key
                    .as_ref()
                    .is_some_and(|key| key.eq_ignore_ascii_case(&plugin.public_key));
                let same_permissions = approved_permissions(&entry)
                    .iter()
                    .all(|permission| plugin.permissions.contains(permission));
                if !same_key || !same_permissions {
                    wait(&entry.service, CHANGED);
                    return None;
                }
                let offered = entry.cameras.len();
                entry
                    .cameras
                    .retain(|camera| plugin.cameras.contains(camera));
                if entry.cameras.len() < offered {
                    wait(&entry.service, MORE_CAMERAS);
                }
                Some(entry)
            })
            .collect();
        self.lock().plugins = offers;
        (allowed, waiting)
    }

    /// Nothing is offered any more (unlinked, or refused by the portal).
    pub fn forget_offers(&self) {
        let mut inner = self.lock();
        inner.plugins.clear();
        inner.backup_key = None;
    }

    /// `approvals.get`: what is offered and what is approved. `name`: a
    /// camera's name on this recorder.
    pub fn get(&self, name: impl Fn(&str) -> Option<String>) -> Value {
        let approved = self.current().unwrap_or_default();
        let (offers, backup_key, look) = {
            let mut inner = self.lock();
            let look = inner.looked.is_none_or(|at| at.elapsed() >= LOOK_AGAIN);
            if look {
                inner.looked = Some(std::time::Instant::now());
            }
            (inner.plugins.clone(), inner.backup_key.clone(), look)
        };
        if look {
            self.wake();
        }
        let named = |cameras: &[String]| -> Vec<Value> {
            cameras
                .iter()
                .map(|id| json!({"id": id, "name": name(id)}))
                .collect()
        };
        let mut services: Vec<&String> = offers.keys().chain(approved.plugins.keys()).collect();
        services.sort_unstable();
        services.dedup();
        let plugins: Vec<Value> = services
            .into_iter()
            .map(|service| {
                json!({
                    "service": service,
                    "offered": offers.get(service).map(|offer| json!({
                        "label": offer.label,
                        // Parts with different keys cannot be approved as one.
                        "public_key": match offer.public_keys.as_slice() { [key] => Some(key), _ => None },
                        "permissions": offer.permissions,
                        "cameras": named(&offer.cameras),
                    })),
                    "approved": approved.plugins.get(service).map(|plugin| json!({
                        "public_key": plugin.public_key,
                        "permissions": plugin.permissions,
                        "cameras": named(&plugin.cameras),
                        "at": plugin.at,
                    })),
                })
            })
            .collect();
        json!({
            "backup_key": {
                "offered": backup_key,
                "approved": approved.backup_key.as_ref().map(|key| &key.public_key),
                "at": approved.backup_key.as_ref().map(|key| key.at),
            },
            "plugins": plugins,
        })
    }

    /// `approvals.set_backup_key {public_key}` (`null`: none).
    pub fn set_backup_key(
        &self,
        params: &Map<String, Value>,
        caller: &Caller,
        by: &str,
    ) -> Result<(), String> {
        only(params, &["public_key"])?;
        let key = match params.get("public_key") {
            Some(Value::Null) => None,
            value => {
                let text = key_text(value)?;
                nw_backup_protocol::seal::checked_public_key(&text).map_err(|e| e.to_string())?;
                Some(ApprovedKey {
                    public_key: text,
                    by: by.to_owned(),
                    at: now_ms(),
                })
            }
        };
        let details = json!({"approved": key.is_some(), "key": key.as_ref().and_then(|k| k.public_key.get(..16))});
        self.change(caller, "cloud_backup_key", details, |saved| {
            saved.backup_key = key;
            Ok(())
        })
    }

    /// `approvals.set_plugin {service, public_key, permissions, cameras}`, or
    /// `{service, approved: false}` to withdraw it.
    pub fn set_plugin(
        &self,
        params: &Map<String, Value>,
        caller: &Caller,
        by: &str,
    ) -> Result<(), String> {
        let service = params
            .get("service")
            .and_then(Value::as_str)
            .filter(|service| is_id(service) && *service != BACKUP_SERVICE)
            .ok_or("service is missing or invalid")?
            .to_owned();
        let plugin = if params.get("approved") == Some(&Value::Bool(false)) {
            only(params, &["service", "approved"])?;
            None
        } else {
            only(params, &["service", "public_key", "permissions", "cameras"])?;
            Some(ApprovedPlugin {
                public_key: key_text(params.get("public_key"))?,
                cameras: ids(params, "cameras", MAX_CAMERAS)?,
                permissions: ids(params, "permissions", 16)?,
                by: by.to_owned(),
                at: now_ms(),
            })
        };
        let details = json!({
            "approved": plugin.is_some(),
            "server": plugin.as_ref().and_then(|p| p.public_key.get(..16)),
            "cameras": plugin.as_ref().map(|p| p.cameras.len()),
        });
        let target = format!("hosted_plugin:{service}");
        self.change(caller, &target, details, |saved| {
            match plugin {
                Some(plugin) => {
                    if saved.plugins.len() >= MAX_SERVICES && !saved.plugins.contains_key(&service)
                    {
                        return Err("too many approved plugins".to_owned());
                    }
                    saved.plugins.insert(service, plugin);
                }
                None => {
                    saved.plugins.remove(&service);
                }
            }
            Ok(())
        })
    }

    fn change(
        &self,
        caller: &Caller,
        target: &str,
        details: Value,
        edit: impl FnOnce(&mut Saved) -> Result<(), String>,
    ) -> Result<(), String> {
        let Some(Trust {
            node_id,
            list: Some(list),
        }) = (self.trust)()
        else {
            return Err("The recorder's device list is not available.".into());
        };
        {
            let mut inner = self.lock();
            // What an earlier link or list approved is gone with it.
            let mut next = inner
                .saved
                .clone()
                .filter(|saved| saved.node_id == node_id && saved.list == list)
                .unwrap_or(Saved {
                    node_id,
                    list,
                    ..Saved::default()
                });
            edit(&mut next)?;
            let bytes = serde_json::to_vec(&next).map_err(|e| e.to_string())?;
            write_private(&self.dir, FILE, &bytes).map_err(|error| {
                tracing::error!(%error, "An approval for the cloud could not be saved");
                "The approval could not be saved on the recorder.".to_owned()
            })?;
            inner.saved = Some(next);
        }
        if let Some(audit) = &self.audit {
            audit.record(NewEntry::new(
                caller,
                Action::SettingChanged,
                target.to_owned(),
                details,
                true,
            ));
        }
        self.wake();
        Ok(())
    }
}

/// Why an offered plugin does not run (`plugins.status` `hosted.problems`).
pub const WAITING: &str = "waiting for an owner to approve it in NeuroWatch Cloud";
pub const CHANGED: &str =
    "stopped: its server key or permissions changed, so an owner has to approve it again";
pub const MORE_CAMERAS: &str = "some of its cameras wait for an owner's approval";

fn now_ms() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

#[cfg(test)]
mod tests {
    use super::super::link::services::ServiceEndpoint;
    use super::*;

    const KEY: &str = "0900000000000000000000000000000000000000000000000000000000000000";
    const OTHER: &str = "0a00000000000000000000000000000000000000000000000000000000000000";

    type Now = Arc<Mutex<Option<Trust>>>;

    fn trust(node: &str, list: Option<&str>) -> Option<Trust> {
        Some(Trust {
            node_id: node.into(),
            list: list.map(str::to_owned),
        })
    }

    fn open(dir: &std::path::Path, now: &Now) -> Approvals {
        let now = Arc::clone(now);
        Approvals::new(
            dir.to_owned(),
            Box::new(move || now.lock().unwrap().clone()),
            None,
        )
    }

    fn fresh() -> (Approvals, Now, PathBuf) {
        let dir = std::env::temp_dir().join(format!("nw-approvals-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let now: Now = Arc::new(Mutex::new(trust("node", Some("list"))));
        (open(&dir, &now), now, dir)
    }

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    fn approve_key(approvals: &Approvals, key: Value) -> Result<(), String> {
        approvals.set_backup_key(&map(json!({"public_key": key})), &Caller::portal(), "d")
    }

    fn approve_plugin(approvals: &Approvals, params: Value) -> Result<(), String> {
        approvals.set_plugin(&map(params), &Caller::portal(), "d")
    }

    fn entry(service: &str, key: &str, cameras: &[&str], part: u32) -> ServiceEntry {
        ServiceEntry {
            service: service.into(),
            instance: format!("{service}-{part}"),
            endpoint: ServiceEndpoint {
                quic: Some("plugin.example.com:443".into()),
                ..Default::default()
            },
            public_key: Some(key.into()),
            ca_pem: None,
            ticket: "a.b".into(),
            cameras: cameras.iter().map(|c| (*c).to_owned()).collect(),
            label: Some("People counter".into()),
            permissions: Vec::new(),
            part,
            container: None,
        }
    }

    fn all_permissions() -> Value {
        json!(["video", "events", "overlays", "web_ui"])
    }

    #[test]
    fn the_backup_key_is_the_one_an_owner_approved_until_they_withdraw_it() {
        let (approvals, now, dir) = fresh();
        let mut changes = approvals.changes();
        assert_eq!(approvals.backup_key(), None);
        // The portal naming a key approves nothing.
        approvals.offered_backup_key(Some(OTHER.into()));
        assert_eq!(approvals.backup_key(), None);

        approve_key(&approvals, KEY.into()).unwrap();
        assert!(changes.has_changed().unwrap());
        changes.mark_unchanged();
        assert_eq!(approvals.backup_key().unwrap()[0], 9);
        // Kept over a restart.
        assert_eq!(open(&dir, &now).backup_key().unwrap()[0], 9);
        let answer = approvals.get(|_| None);
        assert_eq!(answer["backup_key"]["offered"], OTHER);
        assert_eq!(answer["backup_key"]["approved"], KEY);

        approve_key(&approvals, Value::Null).unwrap();
        assert_eq!(approvals.backup_key(), None);
        assert_eq!(open(&dir, &now).backup_key(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_key_that_is_none_is_refused_and_changes_nothing() {
        let (approvals, _, dir) = fresh();
        approve_key(&approvals, KEY.into()).unwrap();
        for bad in [
            json!("00"),
            json!("0".repeat(64)),
            json!("z".repeat(64)),
            json!(9),
        ] {
            assert!(approve_key(&approvals, bad.clone()).is_err(), "{bad}");
        }
        assert!(approvals
            .set_backup_key(&map(json!({})), &Caller::portal(), "d")
            .is_err());
        assert!(approvals.backup_key().is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Another link, or a device list started anew at the recorder, begins
    /// with nothing approved; a list that cannot be read keeps footage going.
    #[test]
    fn approvals_end_with_the_link_and_the_device_list_they_were_given_under() {
        let (approvals, now, dir) = fresh();
        approve_key(&approvals, KEY.into()).unwrap();
        *now.lock().unwrap() = trust("node", None);
        assert!(approvals.backup_key().is_some());
        assert!(approve_key(&approvals, Value::Null).is_err());
        for other in [
            None,
            trust("node", Some("reset")),
            trust("other", Some("list")),
        ] {
            *now.lock().unwrap() = other;
            assert_eq!(approvals.backup_key(), None);
        }
        // Approving under the new list does not bring the old ones back.
        *now.lock().unwrap() = trust("node", Some("reset"));
        approve_plugin(
            &approvals,
            json!({"service": "count", "public_key": KEY, "permissions": all_permissions(), "cameras": ["a"]}),
        )
        .unwrap();
        assert_eq!(approvals.backup_key(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_hosted_plugin_gets_only_what_an_owner_approved() {
        let (approvals, _, dir) = fresh();
        let mut backup = entry(BACKUP_SERVICE, KEY, &[], 0);
        backup.label = None;
        let offered = || {
            vec![
                entry("count", KEY, &["a", "b"], 0),
                entry("count", KEY, &["c"], 1),
                backup.clone(),
            ]
        };
        // Offered, not approved: nothing of it is used; backup is not a plugin.
        let (used, waiting) = approvals.review(offered());
        assert_eq!(used, [backup.clone()]);
        assert_eq!(waiting, [("count".to_owned(), WAITING.to_owned())]);
        let answer = approvals.get(|id| (id == "a").then(|| "Gate".to_owned()));
        assert_eq!(
            answer["plugins"],
            json!([{"service": "count", "approved": null, "offered": {
                "label": "People counter", "public_key": KEY, "permissions": all_permissions(),
                "cameras": [{"id": "a", "name": "Gate"}, {"id": "b", "name": null}, {"id": "c", "name": null}]}}])
        );

        // Approved for two of the three cameras.
        let plugin = json!({"service": "count", "public_key": KEY, "permissions": all_permissions(), "cameras": ["a", "c"]});
        approve_plugin(&approvals, plugin).unwrap();
        let (used, waiting) = approvals.review(offered());
        let cameras: Vec<_> = used.iter().map(|e| e.cameras.clone()).collect();
        assert_eq!(
            cameras,
            [vec!["a".to_owned()], vec!["c".to_owned()], vec![]]
        );
        assert_eq!(waiting, [("count".to_owned(), MORE_CAMERAS.to_owned())]);

        // Another server's key, or a permission nobody approved: stopped.
        let mut asks_more = entry("count", KEY, &["a"], 0);
        asks_more.permissions = vec!["audio".into()];
        for changed in [entry("count", OTHER, &["a"], 0), asks_more] {
            let (used, waiting) = approvals.review(vec![changed]);
            assert_eq!(used, []);
            assert_eq!(waiting, [("count".to_owned(), CHANGED.to_owned())]);
        }

        approve_plugin(&approvals, json!({"service": "count", "approved": false})).unwrap();
        assert_eq!(approvals.review(offered()).0, [backup]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_malformed_plugin_approval_is_refused() {
        let (approvals, _, dir) = fresh();
        for bad in [
            json!({}),
            json!({"service": "count"}),
            json!({"service": BACKUP_SERVICE, "public_key": KEY, "permissions": [], "cameras": []}),
            json!({"service": "count", "public_key": KEY, "permissions": [], "cameras": "all"}),
            json!({"service": "count", "public_key": KEY, "permissions": [], "cameras": [1]}),
            json!({"service": "count", "public_key": KEY, "permissions": [], "cameras": [], "until": 5}),
            json!({"service": "count", "approved": false, "cameras": []}),
        ] {
            assert!(approve_plugin(&approvals, bad.clone()).is_err(), "{bad}");
        }
        assert_eq!(approvals.get(|_| None)["plugins"], json!([]));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_damaged_file_approves_nothing() {
        let (approvals, now, dir) = fresh();
        approve_key(&approvals, KEY.into()).unwrap();
        write_private(&dir, FILE, b"{\"node_id\":\"node\"").unwrap();
        assert_eq!(open(&dir, &now).backup_key(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
