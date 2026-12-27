//! The combined streams a user added (`restream.streams`): each a Stitched,
//! Motion or Smart View of its own cameras, at its own address
//! (`/views/<path>`), with its own login and picture settings.
//!
//! Recording comes first: the settings file keeps every entry exactly as it
//! was written ([`super::config::RestreamConfig::streams`]), so nothing in
//! one can stop the recorder from starting. [`read`] looks at them later,
//! one by one, when restreaming runs; one that cannot be read is listed with
//! the reason and the others work.

use md5::{Digest as _, Md5};
use nw_core::camera::CameraConfig;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::config::{
    check_username, stored_password, CompositeConfig, RestreamAccess, KEPT_SECRET,
};
use super::layout::MAX_TILES;
use super::urls::{url_slug, ViewKind};

/// Most combined streams.
pub const MAX_STREAMS: usize = 32;
const MAX_NAME_CHARS: usize = 64;

/// Whose login a combined stream asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoginMode {
    /// The Restreaming page's, if it asks for one.
    #[default]
    Page,
    /// Its own user name and password.
    Own,
    /// None: anyone on the network may watch.
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct StreamAccess {
    pub mode: LoginMode,
    /// Only with [`LoginMode::Own`], like `password_ha1`.
    pub username: String,
    /// As [`RestreamAccess::password_ha1`]; the password is never stored.
    pub password_ha1: String,
}

/// Where a tile is on the desktop's video wall, as a camera's
/// `wall_position`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TilePosition {
    pub page: u32,
    pub row: u32,
    pub col: u32,
    pub row_span: u32,
    pub col_span: u32,
}

impl TilePosition {
    pub fn validate(&self) -> Result<(), String> {
        let spans = [self.row_span, self.col_span];
        let fits = self.page <= 9999
            && self.row < 64
            && self.col < 64
            && spans.iter().all(|span| (1..=64).contains(span));
        fits.then_some(())
            .ok_or_else(|| "A tile cannot be placed there".to_owned())
    }
}

/// A smart stream on the desktop's video wall ([`super::wall`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct WallTile {
    pub shown: bool,
    /// `None`: the first free place.
    pub position: Option<TilePosition>,
    /// The user plays it in its tile: its picture is made while a desktop
    /// shows that tile, also when nobody else watches it.
    pub play: bool,
}

/// One combined stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CombinedStream {
    /// Never changes, whatever is renamed.
    pub id: String,
    pub name: String,
    pub kind: ViewKind,
    /// The last part of its address.
    pub path: String,
    #[serde(default)]
    pub access: StreamAccess,
    #[serde(default)]
    pub wall: WallTile,
    /// Its cameras and picture.
    #[serde(flatten)]
    pub view: CompositeConfig,
}

impl CombinedStream {
    /// `/views/<path>`.
    pub fn address(&self) -> String {
        format!("/views/{}", self.path)
    }

    /// The login players need for it; `None`: the page's.
    pub fn login(&self) -> Option<RestreamAccess> {
        match self.access.mode {
            LoginMode::Page => None,
            LoginMode::Own => Some(RestreamAccess {
                require_login: true,
                username: self.access.username.clone(),
                password_ha1: self.access.password_ha1.clone(),
            }),
            LoginMode::None => Some(RestreamAccess::default()),
        }
    }

    /// How many of `cameras` it shows, and how many of those have no room.
    pub fn shown_of(&self, cameras: &[CameraConfig]) -> (usize, usize) {
        let included = cameras
            .iter()
            .filter(|camera| self.view.includes(&camera.id))
            .count();
        (included, included.saturating_sub(MAX_TILES))
    }

    /// As a client sees it: the HA1 replaced by a `password` that is
    /// [`KEPT_SECRET`] (one is stored) or empty.
    pub fn masked(&self) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or_default();
        if let Some(access) = value.get_mut("access").and_then(Value::as_object_mut) {
            access.remove("password_ha1");
            let password = if self.access.password_ha1.is_empty() {
                ""
            } else {
                KEPT_SECRET
            };
            access.insert("password".into(), password.into());
        }
        value
    }

    pub fn validate(&self) -> Result<(), String> {
        let count = self.name.chars().count();
        if count == 0 || self.name.trim().is_empty() {
            return Err("Enter a name for the combined stream".into());
        }
        if count > MAX_NAME_CHARS || self.name.chars().any(char::is_control) {
            return Err(format!(
                "A combined stream's name is at most {MAX_NAME_CHARS} printable characters"
            ));
        }
        if self.path.is_empty() || url_slug(&self.path) != self.path {
            return Err(
                "The address ends in up to 48 letters and digits, with single dashes between them"
                    .into(),
            );
        }
        if self.access.mode == LoginMode::Own {
            check_username(&self.access.username)?;
            let ha1 = &self.access.password_ha1;
            if ha1.is_empty() {
                return Err("Enter a password for this stream, or choose another login".into());
            }
            if ha1.len() != 32 || !ha1.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')) {
                return Err("The stored password is damaged; enter it again".into());
            }
        }
        if let Some(position) = self.wall.position {
            position.validate()?;
        }
        self.view.validate()
    }
}

/// What a client sends to add or change a combined stream.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct StreamChanges {
    #[serde(default)]
    pub name: String,
    pub kind: ViewKind,
    /// Empty: made from the name.
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub access: StreamAccessChanges,
    #[serde(default)]
    pub wall: WallTile,
    #[serde(flatten)]
    pub view: CompositeConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default)]
pub struct StreamAccessChanges {
    pub mode: LoginMode,
    pub username: String,
    /// As [`super::config::AccessChanges::password`].
    pub password: Option<String>,
}

impl StreamChanges {
    /// The checked stream `id` these make, replacing `previous`, beside
    /// `others` (whose addresses it may not take).
    pub fn into_stream(
        self,
        id: String,
        previous: Option<&CombinedStream>,
        others: &[Entry],
    ) -> Result<CombinedStream, String> {
        let name = self.name.trim().to_owned();
        let taken = |path: &str| {
            others
                .iter()
                .filter(|entry| entry.id != id)
                .filter_map(|entry| entry.stream.as_ref().ok())
                .any(|stream| stream.path == path)
        };
        let typed = self.path.trim().to_ascii_lowercase();
        let path = if typed.is_empty() {
            free_path(&name, self.kind, taken)
        } else if taken(&typed) {
            return Err(format!(
                "Another combined stream already uses the address /views/{typed}"
            ));
        } else {
            typed
        };
        let access = if self.access.mode == LoginMode::Own {
            let username = self.access.username.trim().to_owned();
            let stored = previous.map(|stream| &stream.access);
            StreamAccess {
                mode: LoginMode::Own,
                password_ha1: stored_password(
                    stored.map_or("", |access| &access.username),
                    stored.map_or("", |access| &access.password_ha1),
                    &username,
                    self.access.password.as_deref(),
                )?,
                username,
            }
        } else {
            StreamAccess {
                mode: self.access.mode,
                ..StreamAccess::default()
            }
        };
        let stream = CombinedStream {
            id,
            name,
            kind: self.kind,
            path,
            access,
            wall: self.wall,
            view: self.view.tidied(),
        };
        stream.validate()?;
        Ok(stream)
    }
}

/// An address made from `name` that is not `taken`.
fn free_path(name: &str, kind: ViewKind, taken: impl Fn(&str) -> bool) -> String {
    let base = if name.chars().any(|c| c.is_ascii_alphanumeric()) {
        url_slug(name)
    } else {
        kind.key().to_owned()
    };
    let mut path = base.clone();
    let mut n = 2u32;
    while taken(&path) {
        // Room for the number within the longest address.
        let short: String = base.chars().take(42).collect();
        path = format!("{}-{n}", short.trim_end_matches('-'));
        n = n.saturating_add(1);
    }
    path
}

/// One entry of the settings file, read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The stream's id; for one that has none, made from its content.
    pub id: String,
    /// Its name as far as it can be read.
    pub name: String,
    /// The stream, or why it cannot be used.
    pub stream: Result<CombinedStream, String>,
}

/// Every entry of the settings file, in order, each on its own: one that
/// cannot be read keeps its place with the reason. An id or address used
/// twice belongs to the first.
pub fn read(raw: &[Value]) -> Vec<Entry> {
    let mut entries: Vec<Entry> = Vec::with_capacity(raw.len());
    for (index, value) in raw.iter().enumerate() {
        let text = |key: &str| {
            value
                .get(key)
                .and_then(Value::as_str)
                .map(|text| text.chars().filter(|c| !c.is_control()).take(64).collect())
                .filter(|text: &String| !text.trim().is_empty())
        };
        let mut id = text("id").filter(|id| !entries.iter().any(|entry| entry.id == *id));
        let had_id = id.is_some();
        let id = id.take().unwrap_or_else(|| {
            let content = format!("{index} {value}");
            format!("damaged-{:x}", Md5::digest(content.as_bytes()))
        });
        let stream = if index >= MAX_STREAMS {
            Err(format!(
                "There can be at most {MAX_STREAMS} combined streams"
            ))
        } else if !had_id {
            Err("Its settings are damaged; edit it, or remove it and add it again".to_owned())
        } else {
            // The library's own message may quote the value: never shown.
            serde_json::from_value::<CombinedStream>(value.clone())
                .map_err(|_| {
                    "Its settings could not be read; edit it, or remove it and add it again"
                        .to_owned()
                })
                .and_then(|stream| stream.validate().map(|()| stream))
                .and_then(|stream| {
                    let twice = entries
                        .iter()
                        .filter_map(|entry| entry.stream.as_ref().ok())
                        .any(|other| other.path == stream.path);
                    if twice {
                        Err("Another combined stream already uses its address".to_owned())
                    } else {
                        Ok(stream)
                    }
                })
        };
        entries.push(Entry {
            id,
            name: text("name").unwrap_or_else(|| "Combined stream".to_owned()),
            stream,
        });
    }
    entries
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::config::password_ha1;
    use super::*;

    fn changes(value: Value) -> StreamChanges {
        serde_json::from_value(value).unwrap()
    }

    fn stream(id: &str, name: &str) -> CombinedStream {
        changes(json!({"name": name, "kind": "smart"}))
            .into_stream(id.into(), None, &[])
            .unwrap()
    }

    fn saved(streams: &[&CombinedStream]) -> Vec<Value> {
        streams
            .iter()
            .map(|stream| serde_json::to_value(stream).unwrap())
            .collect()
    }

    #[test]
    fn a_new_stream_shows_every_camera_with_the_pages_login() {
        let shop = stream("a", " Shop Front ");
        assert_eq!(shop.name, "Shop Front");
        assert_eq!(shop.address(), "/views/shop-front");
        assert_eq!(shop.login(), None, "the page's");
        assert_eq!(shop.view, CompositeConfig::default());
        assert_eq!(shop.view.cameras, None);
        let back = read(&saved(&[&shop]));
        assert_eq!(back[0].stream.as_ref().unwrap(), &shop);
    }

    #[test]
    fn a_damaged_entry_is_listed_and_the_others_work() {
        let good = stream("good", "Good");
        let last = stream("last", "Last");
        let mut raw = saved(&[&good]);
        raw.extend([
            json!("nonsense"),
            json!(null),
            json!({"id": "typo", "name": "Typo", "kind": "smrt", "path": "typo"}),
            json!({"id": "size", "name": "Size", "kind": "smart", "path": "size", "width": "abc"}),
            json!({"id": "fps", "name": "Fps", "kind": "smart", "path": "fps", "fps": 900}),
            json!({"id": "open", "name": "Open", "kind": "smart", "path": "open",
                "access": {"mode": "own", "username": "tv", "password_ha1": ""}}),
            json!({"id": "mode", "name": "Mode", "kind": "smart", "path": "mode",
                "access": {"mode": "everyone"}}),
            json!({"id": "good", "name": "Same id", "kind": "smart", "path": "other"}),
            json!({"id": "same", "name": "Same address", "kind": "smart", "path": "good"}),
        ]);
        raw.extend(saved(&[&last]));
        let entries = read(&raw);
        assert_eq!(entries.len(), raw.len());
        let working: Vec<&str> = entries
            .iter()
            .filter(|entry| entry.stream.is_ok())
            .map(|entry| entry.id.as_str())
            .collect();
        assert_eq!(working, ["good", "last"]);
        let mut ids: Vec<&str> = entries.iter().map(|entry| entry.id.as_str()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), raw.len(), "each can be named to remove it");
        assert_eq!(entries[3].name, "Typo");
        assert_eq!(read(&raw), entries, "the same ids every time");
    }

    #[test]
    fn at_most_32_are_used() {
        let raw: Vec<Value> = (0..40)
            .map(|n| serde_json::to_value(stream(&format!("s{n}"), &format!("s{n}"))).unwrap())
            .collect();
        let used = read(&raw).iter().filter(|e| e.stream.is_ok()).count();
        assert_eq!(used, MAX_STREAMS);
    }

    #[test]
    fn addresses_are_unique_and_well_formed() {
        let others = read(&saved(&[&stream("a", "Shop"), &stream("b", "Shop 2")]));
        let make = |value: Value| changes(value).into_stream("c".into(), None, &others);
        let third = make(json!({"name": "Shop", "kind": "motion"})).unwrap();
        assert_eq!(third.path, "shop-3", "made free");
        let refused = make(json!({"name": "x", "kind": "motion", "path": "Shop"})).unwrap_err();
        assert!(refused.contains("already uses"), "{refused}");
        for bad in ["a/b", "a b", "-a", "a--b", "../x", &"a".repeat(49)] {
            assert!(
                make(json!({"name": "x", "kind": "motion", "path": bad})).is_err(),
                "{bad}"
            );
        }
        let foreign = make(json!({"name": "店", "kind": "motion"})).unwrap();
        assert_eq!(foreign.path, "motion");
        let long = stream("l", &"a".repeat(60));
        let again = changes(json!({"name": "a".repeat(60), "kind": "smart"}))
            .into_stream("m".into(), None, &read(&saved(&[&long])))
            .unwrap();
        assert!(again.path.len() <= 48 && again.path.ends_with("-2"));
        // Its own address is not taken.
        let same = changes(json!({"name": "Shop", "kind": "smart", "path": "shop"}));
        assert!(same.into_stream("a".into(), None, &others).is_ok());
    }

    #[test]
    fn an_own_login_is_stored_hashed_and_kept_when_sent_back_masked() {
        let own = |password: Value, username: &str| {
            changes(json!({"name": "TV", "kind": "smart",
                "access": {"mode": "own", "username": username, "password": password}}))
        };
        let tv = own(json!("s3cret"), "tv")
            .into_stream("a".into(), None, &[])
            .unwrap();
        assert_eq!(tv.access.password_ha1, password_ha1("tv", "s3cret"));
        let login = tv.login().unwrap();
        assert!(login.require_login && login.username == "tv");
        let masked = tv.masked();
        assert_eq!(masked["access"]["password"], KEPT_SECRET);
        assert!(!masked.to_string().contains(&tv.access.password_ha1));
        assert!(!serde_json::to_string(&tv).unwrap().contains("s3cret"));
        let kept = changes(masked)
            .into_stream("a".into(), Some(&tv), &[])
            .unwrap();
        assert_eq!(kept, tv);
        // A kept password cannot follow a new name, nor be had from nowhere.
        assert!(own(json!(KEPT_SECRET), "other")
            .into_stream("a".into(), Some(&tv), &[])
            .is_err());
        assert!(own(json!(KEPT_SECRET), "tv")
            .into_stream("b".into(), None, &[])
            .is_err());
        assert!(own(json!(""), "tv")
            .into_stream("b".into(), None, &[])
            .is_err());
        assert!(own(json!("pw"), "")
            .into_stream("b".into(), None, &[])
            .is_err());
        // Another choice forgets it.
        let open = changes(json!({"name": "TV", "kind": "smart", "access": {"mode": "none"}}))
            .into_stream("a".into(), Some(&tv), &[])
            .unwrap();
        assert!(open.access.password_ha1.is_empty() && open.access.username.is_empty());
        assert!(!open.login().unwrap().require_login);
    }
}
