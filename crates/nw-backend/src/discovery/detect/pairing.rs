//! Which of the streams found is the main stream and which the grid stream.

use super::sdp::SdpInfo;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    Main,
    Sub,
    /// Another stream of the camera (another sensor), never the pair.
    Extra,
}

/// A stream path that answered with a video SDP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Found {
    pub brand: &'static str,
    pub port: u16,
    pub path: &'static str,
    /// The main path of the pair it belongs to (itself for a main stream).
    pub pair_main: &'static str,
    pub role: Role,
    pub info: SdpInfo,
}

impl Found {
    fn area(&self) -> Option<u64> {
        Some(u64::from(self.info.width?) * u64::from(self.info.height?))
    }
}

/// Drop aliases: two paths of one brand on one port with the same known
/// size and codec are one stream. The first found stays.
pub(crate) fn dedup(found: Vec<Found>) -> Vec<Found> {
    let mut kept: Vec<Found> = Vec::with_capacity(found.len());
    for stream in found {
        let alias = stream.area().is_some()
            && kept.iter().any(|k| {
                k.brand == stream.brand
                    && k.port == stream.port
                    && k.info.width == stream.info.width
                    && k.info.height == stream.info.height
                    && k.info.codec == stream.info.codec
            });
        if !alias {
            kept.push(stream);
        }
    }
    kept
}

/// The indexes of the main and grid streams in `found`:
/// 1. a brand's main stream and its own grid stream, when both answered;
/// 2. else the largest known picture as main and the smallest other as grid;
/// 3. else the first main stream found, without a grid stream.
pub(crate) fn pair(found: &[Found]) -> (Option<usize>, Option<usize>) {
    for (main_at, main) in found.iter().enumerate() {
        if main.role != Role::Main {
            continue;
        }
        let sub = found.iter().position(|s| {
            s.role == Role::Sub
                && s.brand == main.brand
                && s.port == main.port
                && s.pair_main == main.path
        });
        if let Some(sub_at) = sub {
            return (Some(main_at), Some(sub_at));
        }
    }
    let sized: Vec<(usize, u64)> = found
        .iter()
        .enumerate()
        .filter_map(|(at, stream)| Some((at, stream.area()?)))
        .collect();
    // Ties keep the order found: the first is the main stream.
    let largest = sized
        .iter()
        .rev()
        .max_by_key(|(_, area)| *area)
        .map(|(at, area)| (*at, *area));
    if let Some((main_at, main_area)) = largest {
        let sub = sized
            .iter()
            .filter(|(at, area)| *at != main_at && *area < main_area)
            .min_by_key(|(_, area)| *area)
            .map(|(at, _)| *at);
        return (Some(main_at), sub);
    }
    let main = found
        .iter()
        .position(|s| s.role == Role::Main)
        .or((!found.is_empty()).then_some(0));
    (main, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(
        brand: &'static str,
        path: &'static str,
        pair_main: &'static str,
        role: Role,
        size: Option<(u32, u32)>,
    ) -> Found {
        Found {
            brand,
            port: 554,
            path,
            pair_main,
            role,
            info: SdpInfo {
                codec: Some("H264".into()),
                width: size.map(|s| s.0),
                height: size.map(|s| s.1),
                has_video: true,
                ..SdpInfo::default()
            },
        }
    }

    #[test]
    fn a_brand_pair_wins_over_sizes() {
        let streams = [
            found("axis", "/a", "/a", Role::Main, Some((1280, 720))),
            found(
                "axis",
                "/a?camera=2",
                "/a?camera=2",
                Role::Extra,
                Some((3840, 2160)),
            ),
            found("axis", "/a?res", "/a", Role::Sub, Some((640, 360))),
        ];
        assert_eq!(pair(&streams), (Some(0), Some(2)));
    }

    #[test]
    fn without_a_pair_the_largest_is_main_and_the_smallest_grid() {
        let streams = [
            found("generic", "/1", "/1", Role::Main, Some((640, 360))),
            found("generic", "/live", "/live", Role::Main, Some((1920, 1080))),
            found("generic", "/x", "/x", Role::Main, Some((1280, 720))),
            found("generic", "/y", "/y", Role::Main, None),
        ];
        assert_eq!(pair(&streams), (Some(1), Some(0)));
    }

    #[test]
    fn a_main_stream_alone_has_no_grid_stream() {
        let streams = [found("generic", "/live", "/live", Role::Main, None)];
        assert_eq!(pair(&streams), (Some(0), None));
        let streams = [found(
            "generic",
            "/live",
            "/live",
            Role::Main,
            Some((640, 480)),
        )];
        assert_eq!(pair(&streams), (Some(0), None));
        // Unknown sizes everywhere: the first main stream.
        let streams = [
            found("x", "/e", "/e", Role::Extra, None),
            found("x", "/m", "/m", Role::Main, None),
        ];
        assert_eq!(pair(&streams), (Some(1), None));
        assert_eq!(pair(&[]), (None, None));
    }

    #[test]
    fn a_grid_stream_of_another_pair_is_not_this_pairs() {
        let streams = [
            found("hikvision", "/101", "/101", Role::Main, None),
            found("hikvision", "/sub", "/other", Role::Sub, None),
        ];
        assert_eq!(pair(&streams), (Some(0), None));
    }

    #[test]
    fn aliases_of_one_brand_collapse_to_the_first() {
        let streams = vec![
            found("axis", "/a", "/a", Role::Main, Some((1920, 1080))),
            found(
                "axis",
                "/a?camera=2",
                "/a?camera=2",
                Role::Extra,
                Some((1920, 1080)),
            ),
            found("axis", "/a?res", "/a", Role::Sub, Some((640, 360))),
            found("generic", "/live", "/live", Role::Main, Some((1920, 1080))),
            found("axis", "/u1", "/u1", Role::Extra, None),
            found("axis", "/u2", "/u2", Role::Extra, None),
        ];
        let kept = dedup(streams);
        let paths: Vec<&str> = kept.iter().map(|f| f.path).collect();
        assert_eq!(paths, ["/a", "/a?res", "/live", "/u1", "/u2"]);
    }
}
