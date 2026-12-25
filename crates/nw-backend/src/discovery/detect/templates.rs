//! The usual RTSP stream paths of camera makers, main stream first, then
//! its lower-resolution grid stream when the maker has one.
//!
//! Paths that carry the user name or password in the URL (some makers
//! accept `?user=…&password=…`) are left out on purpose: they would put the
//! password into the saved stream URL and into logs.

/// A main stream path and the grid stream path that goes with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PathPair {
    pub main: &'static str,
    pub sub: Option<&'static str>,
}

/// One maker (or family of makers sharing firmware) and its paths.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Brand {
    pub id: &'static str,
    /// Shown to the user ("the usual Hikvision stream addresses").
    pub label: &'static str,
    /// Lower-case words that name it in an ONVIF manufacturer, an RTSP
    /// `Server` header or a SADP reply.
    pub hints: &'static [&'static str],
    /// Tried in order; the first whose main stream answers is used.
    pub pairs: &'static [PathPair],
    /// Further streams of a camera whose main stream answered (more sensors
    /// of a multi-sensor camera). Offered, never chosen as the pair.
    pub extras: &'static [&'static str],
}

const fn pair(main: &'static str, sub: &'static str) -> PathPair {
    PathPair {
        main,
        sub: Some(sub),
    }
}

const fn single(main: &'static str) -> PathPair {
    PathPair { main, sub: None }
}

pub(crate) static BRANDS: &[Brand] = &[
    Brand {
        id: "hikvision",
        label: "Hikvision",
        hints: &["hikvision", "annke", "ezviz", "dvrdvs"],
        pairs: &[
            pair("/Streaming/Channels/101", "/Streaming/Channels/102"),
            pair("/h264/ch1/main/av_stream", "/h264/ch1/sub/av_stream"),
            // EZVIZ firmware names the channel with a leading zero.
            pair("/h264/ch01/main/av_stream", "/h264/ch01/sub/av_stream"),
        ],
        extras: &[],
    },
    Brand {
        id: "dahua",
        label: "Dahua",
        hints: &["dahua", "amcrest", "lorex"],
        pairs: &[pair(
            "/cam/realmonitor?channel=1&subtype=0",
            "/cam/realmonitor?channel=1&subtype=1",
        )],
        extras: &[],
    },
    Brand {
        id: "axis",
        label: "Axis",
        hints: &["axis"],
        pairs: &[pair(
            "/axis-media/media.amp",
            "/axis-media/media.amp?resolution=640x360",
        )],
        extras: &[
            "/axis-media/media.amp?camera=2",
            "/axis-media/media.amp?camera=3",
            "/axis-media/media.amp?camera=4",
        ],
    },
    Brand {
        id: "reolink",
        label: "Reolink",
        hints: &["reolink"],
        pairs: &[
            pair("/h264Preview_01_main", "/h264Preview_01_sub"),
            pair("/h265Preview_01_main", "/h265Preview_01_sub"),
        ],
        extras: &[],
    },
    Brand {
        id: "uniview",
        label: "Uniview",
        hints: &["uniview"],
        pairs: &[
            pair("/unicast/c1/s0/live", "/unicast/c1/s1/live"),
            pair("/media/video1", "/media/video2"),
        ],
        extras: &[],
    },
    Brand {
        id: "tplink",
        label: "TP-Link",
        hints: &["tp-link", "tplink", "tapo"],
        pairs: &[pair("/stream1", "/stream2")],
        extras: &[],
    },
    Brand {
        id: "hanwha",
        label: "Hanwha",
        hints: &["hanwha", "wisenet", "samsung techwin"],
        pairs: &[pair("/profile2/media.smp", "/profile3/media.smp")],
        extras: &[],
    },
    Brand {
        id: "foscam",
        label: "Foscam",
        hints: &["foscam"],
        pairs: &[pair("/videoMain", "/videoSub")],
        extras: &[],
    },
    Brand {
        id: "vivotek",
        label: "Vivotek",
        hints: &["vivotek"],
        pairs: &[pair("/live.sdp", "/live2.sdp")],
        extras: &[],
    },
    Brand {
        id: "ubiquiti",
        label: "Ubiquiti",
        hints: &["ubiquiti", "unifi", "ubnt"],
        pairs: &[pair("/s0", "/s1")],
        extras: &[],
    },
    Brand {
        id: "bosch",
        label: "Bosch",
        hints: &["bosch"],
        pairs: &[pair("/?inst=1", "/?inst=2")],
        extras: &[],
    },
    Brand {
        id: "generic",
        label: "generic",
        hints: &[],
        pairs: &[
            single("/live"),
            pair("/ch0_0.h264", "/ch0_1.h264"),
            pair("/11", "/12"),
            pair("/onvif1", "/onvif2"),
            pair("/live/ch00_0", "/live/ch00_1"),
            pair("/av0_0", "/av0_1"),
            pair("/1", "/2"),
        ],
        extras: &[],
    },
];

/// Does `hint` (a manufacturer, `Server` header…) name `brand`?
pub(crate) fn names(brand: &Brand, hint: &str) -> bool {
    let lowered = hint.to_ascii_lowercase();
    brand.hints.iter().any(|word| lowered.contains(word))
}

/// The brands in the order to try: the ones `hint` names first, then the
/// rest in table order, each once.
pub(crate) fn ordered(hint: Option<&str>) -> Vec<&'static Brand> {
    let (hinted, rest): (Vec<&'static Brand>, Vec<&'static Brand>) = BRANDS
        .iter()
        .partition(|brand| hint.is_some_and(|hint| names(brand, hint)));
    hinted.into_iter().chain(rest).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn every_path(brand: &Brand) -> Vec<&'static str> {
        brand
            .pairs
            .iter()
            .flat_map(|p| std::iter::once(p.main).chain(p.sub))
            .chain(brand.extras.iter().copied())
            .collect()
    }

    #[test]
    fn every_brand_has_paths_that_carry_no_credentials() {
        let mut seen = HashSet::new();
        for brand in BRANDS {
            assert!(!brand.pairs.is_empty(), "{}", brand.id);
            for path in every_path(brand) {
                assert!(path.starts_with('/'), "{path}");
                let lowered = path.to_ascii_lowercase();
                for word in ["user=", "password=", "pwd=", "@", "pass="] {
                    assert!(!lowered.contains(word), "{path}");
                }
                assert!(seen.insert((brand.id, path)), "duplicate {path}");
                assert!(!path.contains(char::is_whitespace), "{path}");
            }
        }
        let ids: HashSet<&str> = BRANDS.iter().map(|b| b.id).collect();
        assert_eq!(ids.len(), BRANDS.len());
    }

    #[test]
    fn a_hinted_brand_is_tried_first_and_the_rest_keep_their_order() {
        let order = ordered(Some("Hikvision-Webs"));
        assert_eq!(order.first().map(|b| b.id), Some("hikvision"));
        assert_eq!(order.len(), BRANDS.len());
        let order = ordered(Some("Dahua Rtsp Server/3.0"));
        assert_eq!(order.first().map(|b| b.id), Some("dahua"));
        assert_eq!(order.get(1).map(|b| b.id), Some("hikvision"));
        let plain: Vec<&str> = ordered(None).iter().map(|b| b.id).collect();
        let table: Vec<&str> = BRANDS.iter().map(|b| b.id).collect();
        assert_eq!(plain, table);
        assert_eq!(
            ordered(Some("GStreamer RTSP server"))
                .iter()
                .map(|b| b.id)
                .collect::<Vec<_>>(),
            table
        );
        assert_eq!(ordered(Some("Amcrest"))[0].id, "dahua");
        assert_eq!(ordered(Some("TP-LINK"))[0].id, "tplink");
        assert_eq!(ordered(Some("EZVIZ"))[0].id, "hikvision");
    }

    #[test]
    fn ezviz_cameras_get_their_zero_padded_channel_paths() {
        let hikvision = BRANDS
            .iter()
            .find(|b| b.id == "hikvision")
            .expect("hikvision");
        assert!(hikvision.pairs.contains(&pair(
            "/h264/ch01/main/av_stream",
            "/h264/ch01/sub/av_stream"
        )));
    }

    #[test]
    fn the_generic_brand_is_last_and_names_nothing() {
        assert_eq!(BRANDS.last().map(|b| b.id), Some("generic"));
        assert!(!names(BRANDS.last().unwrap(), "anything"));
    }
}
