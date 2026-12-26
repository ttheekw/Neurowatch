//! The restreaming addresses: one per camera stream and one per combined
//! stream, and the path → [`Target`] lookup the server answers with.
//!
//! - `/cameras/<slug>` (the main stream), `/cameras/<slug>/main`,
//!   `/cameras/<slug>/sub` (only where a sub stream is configured);
//!   `/cameras/<camera id>[/main|/sub]` too, an address that survives a
//!   rename.
//! - `/views/<path>`, the combined streams ([`super::streams`]).
//!
//! No address ever holds camera or restreaming credentials.

use nw_core::camera::{CameraConfig, CameraId, MAIN_STREAM, SUB_STREAM};
use serde::{Deserialize, Serialize};

use super::net::bracketed;
use super::streams::CombinedStream;

/// What a combined stream shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewKind {
    /// Every included camera, all the time.
    Stitched,
    /// Cameras with recent motion.
    Motion,
    /// Cameras with recent motion or object detection.
    Smart,
}

impl ViewKind {
    pub const ALL: [ViewKind; 3] = [ViewKind::Stitched, ViewKind::Motion, ViewKind::Smart];

    /// The settings' word for it: `stitched`, `motion`, `smart`.
    pub fn key(self) -> &'static str {
        match self {
            ViewKind::Stitched => "stitched",
            ViewKind::Motion => "motion",
            ViewKind::Smart => "smart",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ViewKind::Stitched => "Stitched View",
            ViewKind::Motion => "Motion View",
            ViewKind::Smart => "Smart View",
        }
    }
}

/// What a path names.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Target {
    Camera {
        camera_id: CameraId,
        /// [`MAIN_STREAM`] or [`SUB_STREAM`].
        stream: &'static str,
    },
    /// A combined stream, by the last part of its address (which may not
    /// exist).
    View(String),
}

/// Longest slug, in characters.
const MAX_SLUG: usize = 48;

/// `name` as a path segment: lowercase ASCII letters and digits, every
/// other run of characters one `-`, none at either end; `camera` when
/// nothing is left.
pub fn url_slug(name: &str) -> String {
    let mut slug = String::with_capacity(name.len().min(MAX_SLUG));
    let mut dash = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            if dash && !slug.is_empty() {
                slug.push('-');
            }
            dash = false;
            slug.push(c.to_ascii_lowercase());
            if slug.len() >= MAX_SLUG {
                break;
            }
        } else {
            dash = true;
        }
    }
    if slug.is_empty() {
        "camera".into()
    } else {
        slug
    }
}

/// Each camera's slug, in configuration order; a slug already taken gets
/// `-2`, `-3`, … so every one is unique.
pub fn camera_slugs(cameras: &[CameraConfig]) -> Vec<(CameraId, String)> {
    let mut taken: Vec<(CameraId, String)> = Vec::with_capacity(cameras.len());
    for camera in cameras {
        let base = url_slug(&camera.name);
        let mut slug = base.clone();
        let mut n = 2u32;
        while taken.iter().any(|(_, used)| *used == slug) {
            slug = format!("{base}-{n}");
            n = n.saturating_add(1);
        }
        taken.push((camera.id.clone(), slug));
    }
    taken
}

/// Whether `camera` has a sub stream of its own.
fn has_sub(camera: &CameraConfig) -> bool {
    camera
        .sub_url
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty())
}

/// The path part of a request URI: no scheme, host or query, no trailing
/// `/`. `rtsp://h:8554/views/smart/?x` → `/views/smart`. `None` for one that
/// is not a path (`*`).
pub fn uri_path(uri: &str) -> Option<String> {
    let scheme = |prefix: &str| {
        uri.get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    };
    let rest = if scheme("rtsp://") || scheme("rtspu://") {
        let after = uri.split_once("://").map_or("", |(_, after)| after);
        match after.find('/') {
            Some(at) => after.get(at..).unwrap_or("/"),
            None => "/",
        }
    } else if uri.starts_with('/') {
        uri
    } else {
        return None;
    };
    let path = rest.split(['?', '#']).next().unwrap_or("");
    let trimmed = path.trim_end_matches('/');
    Some(if trimmed.is_empty() {
        "/".to_owned()
    } else {
        trimmed.to_owned()
    })
}

/// What `path` (as from [`uri_path`]) names among `cameras`.
pub fn resolve(path: &str, cameras: &[CameraConfig]) -> Option<Target> {
    let mut segments = path.trim_matches('/').split('/');
    let first = segments.next()?;
    let second = segments.next()?;
    let third = segments.next();
    if segments.next().is_some() {
        return None;
    }
    match first {
        "views" if third.is_none() && !second.is_empty() => {
            Some(Target::View(second.to_ascii_lowercase()))
        }
        "cameras" => {
            let name = second.to_ascii_lowercase();
            let camera_id = camera_slugs(cameras)
                .into_iter()
                .find(|(_, slug)| *slug == name)
                .map(|(id, _)| id)
                .or_else(|| {
                    cameras
                        .iter()
                        .find(|camera| camera.id.to_ascii_lowercase() == name)
                        .map(|camera| camera.id.clone())
                })?;
            let stream = match third.map(str::to_ascii_lowercase).as_deref() {
                None | Some(MAIN_STREAM) => MAIN_STREAM,
                Some(SUB_STREAM) => {
                    let camera = cameras.iter().find(|camera| camera.id == camera_id)?;
                    if !has_sub(camera) {
                        return None;
                    }
                    SUB_STREAM
                }
                Some(_) => return None,
            };
            Some(Target::Camera { camera_id, stream })
        }
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RestreamUrls {
    pub views: Vec<ViewUrl>,
    pub cameras: Vec<CameraUrls>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ViewUrl {
    /// The combined stream's id.
    pub key: String,
    /// Its name.
    pub label: String,
    pub path: String,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CameraUrls {
    pub camera_id: CameraId,
    pub name: String,
    pub slug: String,
    pub main: String,
    /// Only for a camera with a sub stream of its own.
    pub sub: Option<String>,
    /// Why `main` or `sub` cannot be played now (`None`: it can). Set by
    /// `restream.get`, which knows what is being recorded.
    pub main_unavailable: Option<String>,
    pub sub_unavailable: Option<String>,
}

/// Every address, for `host` (as [`super::net::advertised_host`] gives it)
/// and `port`.
pub fn build_urls(
    host: &str,
    port: u16,
    cameras: &[CameraConfig],
    streams: &[&CombinedStream],
) -> RestreamUrls {
    let base = format!("rtsp://{}:{port}", bracketed(host.trim()));
    let views = streams
        .iter()
        .map(|stream| ViewUrl {
            key: stream.id.clone(),
            label: stream.name.clone(),
            path: stream.address(),
            url: format!("{base}{}", stream.address()),
        })
        .collect();
    let slugs = camera_slugs(cameras);
    let cameras = cameras
        .iter()
        .zip(slugs)
        .map(|(camera, (camera_id, slug))| CameraUrls {
            main: format!("{base}/cameras/{slug}"),
            sub: has_sub(camera).then(|| format!("{base}/cameras/{slug}/sub")),
            main_unavailable: None,
            sub_unavailable: None,
            camera_id,
            name: camera.name.clone(),
            slug,
        })
        .collect();
    RestreamUrls { views, cameras }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera(name: &str, sub: bool) -> CameraConfig {
        let mut camera = CameraConfig::new(name, "rtsp://admin:secret@192.0.2.5/main");
        if sub {
            camera.sub_url = Some("rtsp://admin:secret@192.0.2.5/sub".into());
        }
        camera
    }

    fn stream(id: &str, path: &str) -> CombinedStream {
        serde_json::from_value(
            serde_json::json!({"id": id, "name": "Shop", "kind": "smart", "path": path}),
        )
        .unwrap()
    }

    #[test]
    fn slugs_are_lowercase_ascii_with_single_dashes() {
        assert_eq!(url_slug("Front Door"), "front-door");
        assert_eq!(url_slug("  Back -- Yard #2 "), "back-yard-2");
        assert_eq!(url_slug("Café"), "caf");
        assert_eq!(url_slug("日本"), "camera");
        assert_eq!(url_slug(""), "camera");
        assert_eq!(url_slug(&"a".repeat(100)).len(), 48);
    }

    #[test]
    fn colliding_slugs_get_a_number_in_configuration_order() {
        let cameras = [
            camera("Gate", false),
            camera("gate", false),
            camera("GATE!", false),
            camera("Gate 2", false),
        ];
        let slugs: Vec<String> = camera_slugs(&cameras).into_iter().map(|(_, s)| s).collect();
        assert_eq!(slugs, ["gate", "gate-2", "gate-3", "gate-2-2"]);
    }

    #[test]
    fn every_address_is_unique_and_well_formed() {
        let cameras = [
            camera("Front Door", true),
            camera("Front Door", false),
            camera("Garage", true),
        ];
        let streams = [stream("a", "shop"), stream("b", "shop-2")];
        let streams: Vec<&CombinedStream> = streams.iter().collect();
        let urls = build_urls("192.168.1.20", 8554, &cameras, &streams);
        assert_eq!(urls.views[0].key, "a");
        assert_eq!(urls.views[0].label, "Shop");
        assert_eq!(urls.views[0].url, "rtsp://192.168.1.20:8554/views/shop");
        assert_eq!(urls.cameras.len(), 3);
        assert_eq!(
            urls.cameras[0].main,
            "rtsp://192.168.1.20:8554/cameras/front-door"
        );
        assert_eq!(
            urls.cameras[0].sub.as_deref(),
            Some("rtsp://192.168.1.20:8554/cameras/front-door/sub")
        );
        assert_eq!(urls.cameras[1].sub, None);
        let mut all: Vec<&str> = urls.views.iter().map(|v| v.url.as_str()).collect();
        for camera in &urls.cameras {
            all.push(&camera.main);
            all.extend(camera.sub.as_deref());
        }
        assert_eq!(all.len(), 2 + 3 + 2);
        let mut unique = all.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), all.len(), "{all:?}");
        for url in &all {
            let rest = url.strip_prefix("rtsp://192.168.1.20:8554/").unwrap();
            assert!(!rest.is_empty() && !url.contains("secret") && !url.contains('@'));
            // Each one leads back to what it was built for.
            let path = uri_path(url).unwrap();
            assert!(resolve(&path, &cameras).is_some(), "{url}");
        }
    }

    #[test]
    fn an_ipv6_host_is_bracketed() {
        let urls = build_urls("fd00::5", 9554, &[], &[&stream("a", "shop")]);
        assert_eq!(urls.views[0].url, "rtsp://[fd00::5]:9554/views/shop");
        assert!(urls.cameras.is_empty());
    }

    #[test]
    fn paths_resolve_to_cameras_views_and_the_id_alias() {
        let cameras = [camera("Front Door", true), camera("Garage", false)];
        let front = cameras[0].id.clone();
        let garage = cameras[1].id.clone();
        let main = |id: &str| {
            Some(Target::Camera {
                camera_id: id.to_owned(),
                stream: MAIN_STREAM,
            })
        };
        assert_eq!(resolve("/cameras/front-door", &cameras), main(&front));
        assert_eq!(resolve("/cameras/front-door/main", &cameras), main(&front));
        assert_eq!(resolve("/cameras/FRONT-DOOR", &cameras), main(&front));
        assert_eq!(
            resolve("/cameras/front-door/sub", &cameras),
            Some(Target::Camera {
                camera_id: front.clone(),
                stream: SUB_STREAM
            })
        );
        assert_eq!(
            resolve(&format!("/cameras/{garage}"), &cameras),
            main(&garage)
        );
        assert_eq!(
            resolve(
                &format!("/cameras/{}/main", garage.to_uppercase()),
                &cameras
            ),
            main(&garage)
        );
        assert_eq!(
            resolve("/views/Shop-Front", &cameras),
            Some(Target::View("shop-front".into()))
        );
    }

    #[test]
    fn unknown_paths_resolve_to_nothing() {
        let cameras = [camera("Front Door", true), camera("Garage", false)];
        for path in [
            "/",
            "/cameras",
            "/cameras/",
            "/cameras/attic",
            "/cameras/garage/sub",
            "/cameras/garage/main/extra",
            "/cameras/garage/third",
            "/views",
            "/views/stitched/main",
            "/other/garage",
        ] {
            assert_eq!(resolve(path, &cameras), None, "{path}");
        }
    }

    #[test]
    fn request_uris_give_their_path() {
        assert_eq!(
            uri_path("rtsp://192.168.1.20:8554/views/smart").as_deref(),
            Some("/views/smart")
        );
        assert_eq!(
            uri_path("RTSP://host/cameras/a/?token=x").as_deref(),
            Some("/cameras/a")
        );
        assert_eq!(
            uri_path("rtsp://[fd00::5]:8554/cameras/a/trackID=0").as_deref(),
            Some("/cameras/a/trackID=0")
        );
        assert_eq!(uri_path("rtsp://host").as_deref(), Some("/"));
        assert_eq!(uri_path("rtsp://").as_deref(), Some("/"));
        assert_eq!(uri_path("rtsps://host/x"), None);
        assert_eq!(uri_path("/views/motion/").as_deref(), Some("/views/motion"));
        assert_eq!(uri_path("*"), None);
        assert_eq!(uri_path("http://host/x"), None);
        assert_eq!(uri_path("rtsp://hö"), Some("/".to_owned()));
        assert_eq!(uri_path("rtsé://x/y"), None);
    }
}
