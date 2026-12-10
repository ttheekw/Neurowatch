//! Privacy masks burned into a camera's shared connection.
//!
//! A camera with masks (`CameraConfig::privacy_masks`) is decoded once on
//! its shared connection ([`super::source`]), the masked areas of every
//! picture are set to black, and the pictures are encoded again as H.264
//! before any unit leaves the hub. Everything that reads the camera through
//! the hub (recording, live view, browsers, plugins, snapshots, cloud) then
//! only ever gets masked pictures. A camera without masks is not decoded
//! here: its pipeline is exactly the one it had before masks existed.
//!
//! The encoder is one of the hardware encoders the browser transcode uses
//! ([`super::transcode::ENCODERS`], never a GPL or patent-encumbered one).
//! Without one that works, a masked camera's connection fails with
//! [`NO_ENCODER`] and nothing of it is shown or recorded: never the unmasked
//! picture.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gstreamer::prelude::*;
use gstreamer_video::{VideoColorRange, VideoFormat, VideoFrameExt, VideoInfo};
use nw_core::camera::CameraConfig;
use nw_core::privacy::{MaskRaster, PrivacyMask};

use super::transcode;

/// The element whose output is masked: decoded NV12 pictures.
pub(super) const MASK_POINT: &str = "hub_mask";
/// The encoder after it.
pub(super) const MASK_ENCODER: &str = "hub_mask_enc";
/// A masked camera's encoder that took pictures in and gave nothing out for
/// this long is given up (as a browser transcode's is).
pub(super) const ENCODER_TRIAL: Duration = transcode::TRIAL;
/// Pictures between keyframes of a masked camera's stream: two seconds at
/// 25 a second, so recordings can be cut and viewers can join quickly.
const MASKED_GOP: u32 = 50;

/// Why a masked camera has no picture on a computer without a usable
/// encoder.
pub const NO_ENCODER: &str = "Privacy masks need a hardware H.264 encoder (VA-API, NVENC, \
     Quick Sync, Media Foundation or V4L2) and none works on this computer: \
     this camera is not shown or recorded until one does";

/// What identifies a camera's masks: empty for none.
pub fn mask_key(camera: &CameraConfig) -> String {
    if camera.privacy_masks.is_empty() {
        return String::new();
    }
    serde_json::to_string(&camera.privacy_masks).unwrap_or_else(|_| "masked".to_owned())
}

/// The id a camera's cached pictures (snapshot and thumbnail keyframes) are
/// kept under: its id, and for a masked camera its masks as well. A picture
/// cached before the masks changed is then never found under the new ones.
/// Camera ids never contain `#` (`valid_camera_id`).
pub fn picture_cache_id(camera: &CameraConfig) -> String {
    let key = mask_key(camera);
    if key.is_empty() {
        return camera.id.clone();
    }
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    format!("{}#{:016x}", camera.id, hasher.finish())
}

/// Whether a picture cache entry under `cached` belongs to camera `id`
/// (unmasked, or under any of its masks).
pub fn cache_id_of(cached: &str, id: &str) -> bool {
    cached == id
        || cached
            .strip_prefix(id)
            .is_some_and(|rest| rest.starts_with('#'))
}

/// The pipeline after a masked camera's parsed video, up to the hub's
/// video appsink: decode, convert to NV12, mask ([`install`] on
/// [`MASK_POINT`]), then `encoder` ([`encoder_chain`]). The second
/// `videoconvert` passes the masked pictures through as they are to an
/// encoder that takes NV12 and converts them for one that does not.
pub(super) fn masked_video_tail(encoder: &str, video_sink: &str) -> String {
    format!(
        "decodebin ! videoconvert ! capsfilter name={MASK_POINT} caps=video/x-raw,format=NV12 ! \
         videoconvert ! {encoder} ! appsink name={video_sink}"
    )
}

/// The encoder `factory`, named [`MASK_ENCODER`], and its parser.
pub(super) fn encoder_chain(factory: &str) -> String {
    format!("{factory} name={MASK_ENCODER} ! h264parse config-interval=-1")
}

/// The first installed encoder not in `failed`, in [`transcode::ENCODERS`]
/// order.
pub(crate) fn next_encoder(
    installed: impl Fn(&str) -> bool,
    failed: &[&'static str],
) -> Option<&'static str> {
    transcode::ENCODERS
        .iter()
        .map(|encoder| encoder.factory)
        .find(|factory| installed(factory) && !failed.contains(factory))
}

/// Settings for a masked camera's encoder once its picture size is known:
/// the browser transcode's low latency settings at a bit rate for the size,
/// and a keyframe every [`MASKED_GOP`] pictures.
pub(super) fn configure_encoder(encoder: &gstreamer::Element) {
    let Some(pad) = encoder.static_pad("sink") else {
        return;
    };
    let target = encoder.downgrade();
    pad.add_probe(gstreamer::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        let Some(gstreamer::EventView::Caps(caps)) = info.event().map(|e| e.view()) else {
            return gstreamer::PadProbeReturn::Ok;
        };
        if let (Some(encoder), Ok(video)) = (target.upgrade(), VideoInfo::from_caps(caps.caps())) {
            let kbps = transcode::target_kbps(video.width(), video.height(), 0);
            transcode::configure_with_gop(&encoder, kbps, MASKED_GOP);
        }
        gstreamer::PadProbeReturn::Ok
    });
}

/// The rasters of one picture size: the full-size plane and the 2 × 2
/// colour planes.
struct Rasters {
    width: u32,
    height: u32,
    luma: MaskRaster,
    chroma: MaskRaster,
}

/// Blacks out a camera's masks in decoded pictures.
pub struct Masker {
    masks: Vec<PrivacyMask>,
    rasters: Option<Rasters>,
}

impl Masker {
    pub fn new(masks: Vec<PrivacyMask>) -> Self {
        Self {
            masks,
            rasters: None,
        }
    }

    fn rasters(&mut self, width: u32, height: u32) -> &Rasters {
        if self
            .rasters
            .as_ref()
            .is_some_and(|r| (r.width, r.height) != (width, height))
        {
            self.rasters = None;
        }
        let masks = &self.masks;
        self.rasters.get_or_insert_with(|| {
            let luma = MaskRaster::new(masks, width, height);
            let chroma = luma.subsampled(2, 2);
            Rasters {
                width,
                height,
                luma,
                chroma,
            }
        })
    }

    /// `picture` (as `info` describes it) copied into new system memory, with
    /// the masks blacked out in the copy. `picture` is only read: a hardware
    /// decoder's picture is GPU memory the decoder still holds as a reference,
    /// and writing to it in place makes GStreamer copy that memory through
    /// the GPU's allocator, which can give an empty surface (the masks drawn
    /// on a green picture).
    pub fn masked_copy(
        &mut self,
        picture: &gstreamer::BufferRef,
        info: &VideoInfo,
    ) -> Result<gstreamer::Buffer, String> {
        let mut copy = gstreamer::Buffer::with_size(info.size())
            .map_err(|_| "no memory for the masked picture".to_owned())?;
        let target = copy
            .get_mut()
            .ok_or_else(|| "the masked picture cannot be written".to_owned())?;
        picture
            .copy_into(
                target,
                gstreamer::BufferCopyFlags::FLAGS | gstreamer::BufferCopyFlags::TIMESTAMPS,
                ..,
            )
            .map_err(|_| "the picture's timing cannot be copied".to_owned())?;
        {
            let source = gstreamer_video::VideoFrameRef::from_buffer_ref_readable(picture, info)
                .map_err(|_| "the picture cannot be read".to_owned())?;
            let mut frame = gstreamer_video::VideoFrameRef::from_buffer_ref_writable(target, info)
                .map_err(|_| "the masked picture cannot be written".to_owned())?;
            source
                .copy(&mut frame)
                .map_err(|_| "the picture cannot be copied".to_owned())?;
        }
        self.apply(target, info)?;
        Ok(copy)
    }

    /// Black out the masks in `buffer`, a picture as `info` describes it
    /// (NV12 or I420), in place: only for a picture in memory the caller
    /// owns ([`Self::masked_copy`]). `Err` for any other format: the caller
    /// must not let such a picture through.
    pub fn apply(
        &mut self,
        buffer: &mut gstreamer::BufferRef,
        info: &VideoInfo,
    ) -> Result<(), String> {
        let format = info.format();
        if !matches!(format, VideoFormat::Nv12 | VideoFormat::I420) {
            return Err(format!("cannot mask {format:?} pictures"));
        }
        // Black: the lowest luma of the picture's range, no colour.
        let black = if info.colorimetry().range() == VideoColorRange::Range0_255 {
            0
        } else {
            16
        };
        let rasters = self.rasters(info.width(), info.height());
        let mut frame = gstreamer_video::VideoFrameRef::from_buffer_ref_writable(buffer, info)
            .map_err(|_| "the picture cannot be written".to_owned())?;
        fill(&mut frame, 0, &rasters.luma, 1, &[black])?;
        if format == VideoFormat::Nv12 {
            fill(&mut frame, 1, &rasters.chroma, 2, &[128, 128])?;
        } else {
            fill(&mut frame, 1, &rasters.chroma, 1, &[128])?;
            fill(&mut frame, 2, &rasters.chroma, 1, &[128])?;
        }
        Ok(())
    }
}

/// Set every covered sample of `plane` (`bytes` per sample) to `value`.
fn fill(
    frame: &mut gstreamer_video::VideoFrameRef<&mut gstreamer::BufferRef>,
    plane: u32,
    raster: &MaskRaster,
    bytes: usize,
    value: &[u8],
) -> Result<(), String> {
    let stride = frame
        .plane_stride()
        .get(plane as usize)
        .and_then(|&stride| usize::try_from(stride).ok())
        .ok_or_else(|| "a plane of the picture has no usable stride".to_owned())?;
    let data = frame
        .plane_data_mut(plane)
        .map_err(|_| "a plane of the picture cannot be written".to_owned())?;
    for y in 0..raster.height() {
        let row = y as usize * stride;
        for &(start, end) in raster.row(y) {
            let from = row + start as usize * bytes;
            let to = row + end as usize * bytes;
            let Some(span) = data.get_mut(from..to) else {
                return Err("a mask reaches outside the picture's memory".into());
            };
            if let [one] = value {
                span.fill(*one);
            } else {
                for sample in span.chunks_exact_mut(bytes) {
                    sample.copy_from_slice(value);
                }
            }
        }
    }
    Ok(())
}

/// Mask every picture that leaves `pad`: each is replaced by its masked copy
/// ([`Masker::masked_copy`]). A picture that cannot be masked is dropped,
/// never passed on. `masked` counts the pictures masked.
pub(super) fn install(pad: &gstreamer::Pad, masks: Vec<PrivacyMask>, masked: Arc<AtomicU64>) {
    let masker = Mutex::new(Masker::new(masks));
    let info: Mutex<Option<(gstreamer::Caps, VideoInfo)>> = Mutex::new(None);
    pad.add_probe(gstreamer::PadProbeType::BUFFER, move |pad, probe| {
        let Some(caps) = pad.current_caps() else {
            return gstreamer::PadProbeReturn::Drop;
        };
        let mut known = super::lock(&info);
        if known.as_ref().is_none_or(|(seen, _)| seen != &caps) {
            match VideoInfo::from_caps(&caps) {
                Ok(video) => *known = Some((caps, video)),
                Err(_) => return gstreamer::PadProbeReturn::Drop,
            }
        }
        let Some((_, video)) = known.as_ref() else {
            return gstreamer::PadProbeReturn::Drop;
        };
        let Some(buffer) = probe.buffer_mut() else {
            return gstreamer::PadProbeReturn::Drop;
        };
        match super::lock(&masker).masked_copy(buffer, video) {
            Ok(copy) => {
                *buffer = copy;
                masked.fetch_add(1, Ordering::Relaxed);
                gstreamer::PadProbeReturn::Ok
            }
            Err(error) => {
                tracing::warn!(%error, "A picture of a masked camera was dropped");
                gstreamer::PadProbeReturn::Drop
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera(masks: Vec<PrivacyMask>) -> CameraConfig {
        let mut camera = CameraConfig::new("Cam", "rtsp://cam/main");
        camera.id = "cam-1".into();
        camera.privacy_masks = masks;
        camera
    }

    #[test]
    fn cached_pictures_of_a_masked_camera_are_kept_apart_per_masks() {
        let plain = camera(Vec::new());
        assert_eq!(mask_key(&plain), "");
        assert_eq!(picture_cache_id(&plain), "cam-1");
        let one = camera(vec![PrivacyMask::rect(0.0, 0.0, 0.5, 0.5)]);
        let two = camera(vec![
            PrivacyMask::rect(0.0, 0.0, 0.5, 0.5),
            PrivacyMask::rect(0.5, 0.5, 1.0, 1.0),
        ]);
        let (first, second) = (picture_cache_id(&one), picture_cache_id(&two));
        assert!(first.starts_with("cam-1#") && second.starts_with("cam-1#"));
        assert_ne!(first, second, "a change of masks is a new cache id");
        assert_eq!(first, picture_cache_id(&one.clone()));
        for cached in ["cam-1", first.as_str(), second.as_str()] {
            assert!(cache_id_of(cached, "cam-1"), "{cached}");
        }
        assert!(!cache_id_of("cam-10", "cam-1"));
        assert!(!cache_id_of("cam-10#00", "cam-1"));
    }

    #[test]
    fn encoders_are_hardware_ones_in_the_transcode_order() {
        let all = |_: &str| true;
        assert_eq!(next_encoder(all, &[]), Some("vah264enc"));
        assert_eq!(
            next_encoder(all, &["vah264enc", "vah264lpenc"]),
            Some("nvh264enc")
        );
        let software = |name: &str| matches!(name, "x264enc" | "openh264enc");
        assert_eq!(next_encoder(software, &[]), None, "never a CPU encoder");
        let only_nvenc = |name: &str| name == "nvh264enc";
        assert_eq!(next_encoder(only_nvenc, &["nvh264enc"]), None);
    }

    #[test]
    fn the_masked_tail_decodes_masks_and_encodes_to_the_hub_sink() {
        let tail = masked_video_tail(&encoder_chain("vah264enc"), "hub_video");
        assert_eq!(
            tail,
            "decodebin ! videoconvert ! capsfilter name=hub_mask caps=video/x-raw,format=NV12 ! \
             videoconvert ! vah264enc name=hub_mask_enc ! h264parse config-interval=-1 ! \
             appsink name=hub_video"
        );
    }

    /// A real NV12 picture from `videotestsrc` (white), masked in place.
    #[test]
    fn masked_pixels_of_a_real_picture_are_black_and_the_rest_untouched() {
        gstreamer::init().unwrap();
        // Colorimetry `range:matrix:transfer:primaries`; range 2 is 16..235
        // (black luma 16), range 1 is 0..255 (black luma 0).
        for (format, range, black) in [("NV12", "2:4:0:0", 16u8), ("I420", "1:4:0:0", 0u8)] {
            let pipeline = crate::pipeline::builder::build(&format!(
                "videotestsrc num-buffers=1 pattern=white ! \
                 video/x-raw,format={format},width=64,height=36,colorimetry={range} ! \
                 appsink name=out sync=false"
            ))
            .unwrap();
            let sink = pipeline
                .by_name("out")
                .unwrap()
                .downcast::<gstreamer_app::AppSink>()
                .unwrap();
            pipeline.set_state(gstreamer::State::Playing).unwrap();
            let sample = sink
                .try_pull_sample(gstreamer::ClockTime::from_seconds(5))
                .unwrap();
            pipeline.set_state(gstreamer::State::Null).unwrap();
            let info = VideoInfo::from_caps(sample.caps().unwrap()).unwrap();
            let mut buffer = sample.buffer().unwrap().copy();
            // The left half, and a triangle at the bottom right.
            let mut masker = Masker::new(vec![
                PrivacyMask::rect(0.0, 0.0, 0.5, 1.0),
                PrivacyMask::polygon(vec![[1.0, 0.5], [1.0, 1.0], [0.75, 1.0]]),
            ]);
            masker.apply(buffer.make_mut(), &info).unwrap();
            let frame = gstreamer_video::VideoFrame::from_buffer_readable(buffer, &info).unwrap();
            let stride = frame.plane_stride()[0] as usize;
            let luma = frame.plane_data(0).unwrap();
            let at = |x: usize, y: usize| luma[y * stride + x];
            assert_eq!(at(0, 0), black, "{format}");
            assert_eq!(at(31, 35), black, "{format}");
            assert_eq!(at(63, 35), black, "{format}: the triangle's corner");
            assert!(at(32, 0) > 200, "{format}: unmasked stays white");
            assert!(at(63, 0) > 200, "{format}");
            assert!(at(40, 35) > 200, "{format}: left of the triangle");
            let chroma_stride = frame.plane_stride()[1] as usize;
            let chroma = frame.plane_data(1).unwrap();
            assert_eq!(chroma[0], 128, "{format}: no colour where masked");
            assert_eq!(chroma[chroma_stride * 17], 128, "{format}");
        }
    }

    fn wait_for(limit: Duration, done: impl Fn() -> bool) -> bool {
        let deadline = std::time::Instant::now() + limit;
        while std::time::Instant::now() < deadline {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        done()
    }

    /// Sessions opened before an administrator added a mask hold the
    /// camera's old settings: they must not go on reading it unmasked.
    #[test]
    fn a_change_of_masks_closes_the_old_connection_and_masks_every_new_one() {
        use crate::streams::{Phase, StreamHubs, SubscriberPolicy};
        // Nothing answers there: the connections only retry.
        let old = CameraConfig {
            id: "cam-mask-change".into(),
            ..CameraConfig::new("Cam", "rtsp://127.0.0.1:9/none")
        };
        let hubs = StreamHubs::default();
        hubs.set_privacy_masks(&old.id, &[]);
        let before = hubs
            .subscribe(&old, SubscriberPolicy::recorder(), None)
            .unwrap();
        assert!(!before.hub.camera.is_masked());
        let masks = vec![PrivacyMask::rect(0.0, 0.0, 0.5, 0.5)];
        hubs.set_privacy_masks(&old.id, &masks);
        assert_eq!(
            before.state().phase,
            Phase::Closed,
            "the unmasked one is closed"
        );
        assert_eq!(hubs.open_count(), 0);
        // A subscriber still holding the old settings gets a masked one.
        let after = hubs
            .subscribe(&old, SubscriberPolicy::recorder(), None)
            .unwrap();
        assert_eq!(after.hub.camera.privacy_masks, masks);
        // The same masks again change nothing.
        hubs.set_privacy_masks(&old.id, &masks);
        assert_ne!(after.state().phase, Phase::Closed);
        // Another camera is not touched.
        let other = CameraConfig {
            id: "cam-other".into(),
            ..CameraConfig::new("Other", "rtsp://127.0.0.1:9/other")
        };
        let untouched = hubs
            .subscribe(&other, SubscriberPolicy::recorder(), None)
            .unwrap();
        hubs.set_privacy_masks(&old.id, &[]);
        assert_ne!(untouched.state().phase, Phase::Closed);
        assert_eq!(after.state().phase, Phase::Closed);
        hubs.shutdown();
    }

    /// A subscriber that read the camera's masks just before an
    /// administrator changed them must not open a connection with the old
    /// ones after the change closed theirs: it would stay open, unmasked.
    #[test]
    fn a_subscription_racing_a_change_of_masks_never_keeps_the_old_masks() {
        use crate::streams::{StreamHubs, SubscriberPolicy};
        let camera = CameraConfig {
            id: "cam-mask-race".into(),
            ..CameraConfig::new("Cam", "rtsp://127.0.0.1:9/none")
        };
        let hubs = Arc::new(StreamHubs::default());
        let masks = [
            vec![],
            vec![PrivacyMask::rect(0.0, 0.0, 0.5, 0.5)],
            vec![PrivacyMask::rect(0.5, 0.5, 1.0, 1.0)],
        ];
        for round in 0..3000 {
            let wanted = &masks[round % masks.len()];
            let start = Arc::new(std::sync::Barrier::new(2));
            let subscriber = {
                let (hubs, camera, start) = (Arc::clone(&hubs), camera.clone(), Arc::clone(&start));
                std::thread::spawn(move || {
                    start.wait();
                    hubs.subscribe(&camera, SubscriberPolicy::recorder(), None)
                })
            };
            start.wait();
            hubs.set_privacy_masks(&camera.id, wanted);
            let subscription = subscriber.join().unwrap().unwrap();
            // Subscribed before the change: closed by it. After: new masks.
            assert!(
                subscription.hub.closed.load(Ordering::SeqCst)
                    || &subscription.hub.camera.privacy_masks == wanted,
                "round {round}: a connection with replaced masks is still open"
            );
        }
        hubs.shutdown();
    }

    /// Without an encoder that works, a masked camera gives nothing at all,
    /// and says why; never the camera's own, unmasked video.
    #[test]
    fn a_masked_camera_without_an_encoder_gives_no_video() {
        use crate::streams::{Delivery, Phase, StreamHubs, SubscriberPolicy};
        gstreamer::init().unwrap();
        if next_encoder(|name| gstreamer::ElementFactory::find(name).is_some(), &[]).is_some() {
            eprintln!("skipping: this computer has a hardware H.264 encoder");
            return;
        }
        let file = crate::streams::testing::CameraFile::white_mjpeg(100);
        let mut camera = file.camera.clone();
        camera.privacy_masks = vec![PrivacyMask::rect(0.0, 0.0, 0.5, 0.5)];
        let hubs = StreamHubs::default();
        let subscription = hubs
            .subscribe(&camera, SubscriberPolicy::recorder(), None)
            .unwrap();
        assert!(wait_for(Duration::from_secs(5), || {
            subscription.state().phase == Phase::Retrying
        }));
        assert_eq!(subscription.state().reason.as_deref(), Some(NO_ENCODER));
        let mut units = 0;
        while let Some(delivery) = subscription.recv(Duration::from_millis(300)) {
            units += usize::from(matches!(delivery, Delivery::Unit { .. }));
        }
        assert_eq!(units, 0, "nothing of the camera is shared");
        // The same camera without masks streams (the file is fine).
        let plain = hubs
            .subscribe(&file.camera, SubscriberPolicy::recorder(), None)
            .unwrap();
        assert!(wait_for(Duration::from_secs(5), || {
            plain.state().phase == Phase::Streaming
        }));
        hubs.shutdown();
    }

    #[test]
    fn only_a_masked_camera_is_decoded_on_its_connection() {
        let plain = CameraConfig::new("Cam", "rtsp://cam/main");
        let (description, _) = super::super::source::description(&plain).unwrap();
        assert!(!description.contains("decodebin") && !description.contains(MASK_POINT));
        let mut masked = plain.clone();
        masked.privacy_masks = vec![PrivacyMask::rect(0.0, 0.0, 0.5, 0.5)];
        let (with_masks, paced) =
            super::super::source::masked_description(&masked, &encoder_chain("nvh264enc")).unwrap();
        assert!(!paced);
        // The camera's video goes through the mask before the shared sink,
        // and its sound as it is.
        assert!(with_masks.contains(
            "funnel name=hub_video_in ! decodebin ! videoconvert ! capsfilter name=hub_mask"
        ));
        assert!(with_masks.contains(
            "nvh264enc name=hub_mask_enc ! h264parse config-interval=-1 ! appsink name=hub_video"
        ));
        assert!(with_masks
            .contains("application/x-rtp,media=audio ! parsebin ! appsink name=hub_audio"));
        assert_eq!(
            with_masks.replace(
                &format!(
                    " ! {}",
                    masked_video_tail(&encoder_chain("nvh264enc"), "hub_video")
                ),
                " ! appsink name=hub_video"
            ),
            description,
            "nothing else changes"
        );
    }

    /// Memory standing in for a hardware decoder's picture (a GPU surface
    /// that system memory caps describe): it reads as the decoded picture,
    /// but a copy made by its allocator is a new surface the picture was
    /// never copied into, all zeros (green in YUV).
    mod surface {
        use std::{alloc, ptr};

        use gstreamer::glib;
        use gstreamer::prelude::*;
        use gstreamer::subclass::prelude::*;

        #[repr(C)]
        struct Surface {
            mem: gstreamer::ffi::GstMemory,
            data: *mut u8,
            layout: alloc::Layout,
        }

        const SURFACE: alloc::Layout = alloc::Layout::new::<Surface>();

        #[derive(Default)]
        pub struct Imp;

        #[glib::object_subclass]
        impl ObjectSubclass for Imp {
            const NAME: &'static str = "NwTestSurfaceAllocator";
            type Type = SurfaceAllocator;
            type ParentType = gstreamer::Allocator;

            fn instance_init(obj: &glib::subclass::InitializingObject<Self>) {
                static MEMORY_TYPE: &[u8] = b"NwTestSurface\0";
                // SAFETY: the allocator is being initialised; these are its
                // own function slots.
                unsafe {
                    let allocator = obj.as_ptr() as *mut gstreamer::ffi::GstAllocator;
                    (*allocator).mem_type = MEMORY_TYPE.as_ptr() as *const _;
                    (*allocator).mem_map = Some(map);
                    (*allocator).mem_unmap = Some(unmap);
                    (*allocator).mem_copy = Some(copy);
                    (*allocator).mem_share = Some(share);
                }
            }
        }

        impl ObjectImpl for Imp {}
        impl GstObjectImpl for Imp {}

        // SAFETY: memories are `Surface`s made and freed only here.
        unsafe impl AllocatorImpl for Imp {
            unsafe fn alloc(
                &self,
                size: usize,
                _params: &gstreamer::AllocationParams,
            ) -> *mut gstreamer::ffi::GstMemory {
                unsafe {
                    let Ok(layout) = alloc::Layout::from_size_align(size.max(1), 64) else {
                        return ptr::null_mut();
                    };
                    let data = alloc::alloc_zeroed(layout);
                    if data.is_null() {
                        return ptr::null_mut();
                    }
                    let surface = alloc::alloc(SURFACE) as *mut Surface;
                    if surface.is_null() {
                        alloc::dealloc(data, layout);
                        return ptr::null_mut();
                    }
                    gstreamer::ffi::gst_memory_init(
                        ptr::addr_of_mut!((*surface).mem),
                        0,
                        self.obj().as_ptr() as *mut gstreamer::ffi::GstAllocator,
                        ptr::null_mut(),
                        size,
                        0,
                        0,
                        size,
                    );
                    ptr::write(ptr::addr_of_mut!((*surface).data), data);
                    ptr::write(ptr::addr_of_mut!((*surface).layout), layout);
                    surface as *mut gstreamer::ffi::GstMemory
                }
            }

            unsafe fn free(&self, memory: *mut gstreamer::ffi::GstMemory) {
                unsafe {
                    let surface = memory as *mut Surface;
                    alloc::dealloc((*surface).data, (*surface).layout);
                    alloc::dealloc(surface as *mut u8, SURFACE);
                }
            }
        }

        unsafe extern "C" fn map(
            memory: *mut gstreamer::ffi::GstMemory,
            _maxsize: usize,
            _flags: gstreamer::ffi::GstMapFlags,
        ) -> glib::ffi::gpointer {
            unsafe { (*(memory as *mut Surface)).data as glib::ffi::gpointer }
        }

        unsafe extern "C" fn unmap(_memory: *mut gstreamer::ffi::GstMemory) {}

        /// A new surface of the same size; the picture is not copied into it.
        unsafe extern "C" fn copy(
            memory: *mut gstreamer::ffi::GstMemory,
            offset: isize,
            size: isize,
        ) -> *mut gstreamer::ffi::GstMemory {
            unsafe {
                let size = if size < 0 {
                    (*memory).size.saturating_sub(offset.max(0) as usize)
                } else {
                    size as usize
                };
                gstreamer::ffi::gst_allocator_alloc((*memory).allocator, size, ptr::null_mut())
            }
        }

        unsafe extern "C" fn share(
            _memory: *mut gstreamer::ffi::GstMemory,
            _offset: isize,
            _size: isize,
        ) -> *mut gstreamer::ffi::GstMemory {
            ptr::null_mut()
        }

        glib::wrapper! {
            pub struct SurfaceAllocator(ObjectSubclass<Imp>)
                @extends gstreamer::Allocator, gstreamer::Object;
        }

        impl Default for SurfaceAllocator {
            fn default() -> Self {
                glib::Object::new()
            }
        }
    }

    /// A camera decoded by a hardware decoder: its decoded picture lives in
    /// the decoder's memory, which the decoder keeps as a reference for the
    /// pictures after it. The masked picture keeps the camera's colours
    /// outside the masks (it was green there: only the masks were drawn into
    /// an empty copy), is black inside them, and the decoder's own picture is
    /// never written.
    #[test]
    fn a_hardware_decoded_picture_keeps_its_colours_outside_the_masks() {
        use gstreamer::prelude::*;
        gstreamer::init().unwrap();
        let (width, height) = (64usize, 36usize);
        // Colorimetry bt601 is limited range: black luma 16.
        let caps: gstreamer::Caps = format!(
            "video/x-raw,format=NV12,width={width},height={height},framerate=25/1,\
             colorimetry=bt601,pixel-aspect-ratio=1/1"
        )
        .parse()
        .unwrap();
        let info = VideoInfo::from_caps(&caps).unwrap();
        let pipeline = crate::pipeline::builder::build(&format!(
            "appsrc name=decoder format=time ! \
             capsfilter name={MASK_POINT} caps=video/x-raw,format=NV12 ! appsink name=out sync=false"
        ))
        .unwrap();
        let source = pipeline
            .by_name("decoder")
            .unwrap()
            .downcast::<gstreamer_app::AppSrc>()
            .unwrap();
        source.set_caps(Some(&caps));
        let sink = pipeline
            .by_name("out")
            .unwrap()
            .downcast::<gstreamer_app::AppSink>()
            .unwrap();
        let masked = Arc::new(AtomicU64::new(0));
        install(
            &pipeline
                .by_name(MASK_POINT)
                .unwrap()
                .static_pad("src")
                .unwrap(),
            vec![PrivacyMask::rect(0.0, 0.0, 0.5, 1.0)],
            Arc::clone(&masked),
        );
        pipeline.set_state(gstreamer::State::Playing).unwrap();

        // An orange picture: luma 150, colour (70, 190).
        let (luma, blue, red) = (150u8, 70u8, 190u8);
        let allocator = surface::SurfaceAllocator::default();
        let memory = allocator.alloc(info.size(), None).unwrap();
        let mut picture = gstreamer::Buffer::new();
        {
            let picture = picture.get_mut().unwrap();
            picture.append_memory(memory);
            picture.set_pts(gstreamer::ClockTime::ZERO);
            let mut frame =
                gstreamer_video::VideoFrameRef::from_buffer_ref_writable(picture, &info).unwrap();
            frame.plane_data_mut(0).unwrap().fill(luma);
            for (index, sample) in frame.plane_data_mut(1).unwrap().iter_mut().enumerate() {
                *sample = if index % 2 == 0 { blue } else { red };
            }
        }
        // The decoder holds on to it while it goes downstream.
        let reference = picture.clone();
        source.push_buffer(picture).unwrap();
        let sample = sink
            .try_pull_sample(gstreamer::ClockTime::from_seconds(5))
            .expect("the masked picture is passed on");
        pipeline.set_state(gstreamer::State::Null).unwrap();
        assert_eq!(masked.load(Ordering::Relaxed), 1);

        let out_info = VideoInfo::from_caps(sample.caps().unwrap()).unwrap();
        let frame = gstreamer_video::VideoFrame::from_buffer_readable(
            sample.buffer_owned().unwrap(),
            &out_info,
        )
        .unwrap();
        let pixel = |x: usize, y: usize| {
            let (luma_stride, chroma_stride) = (
                frame.plane_stride()[0] as usize,
                frame.plane_stride()[1] as usize,
            );
            let chroma = frame.plane_data(1).unwrap();
            let at = (y / 2) * chroma_stride + (x / 2) * 2;
            (
                frame.plane_data(0).unwrap()[y * luma_stride + x],
                chroma[at],
                chroma[at + 1],
            )
        };
        for (x, y) in [(32, 0), (48, 18), (63, 35)] {
            assert_eq!(
                pixel(x, y),
                (luma, blue, red),
                "outside the mask at ({x}, {y}): the camera's picture, not green"
            );
        }
        for (x, y) in [(0, 0), (16, 18), (31, 35)] {
            assert_eq!(
                pixel(x, y),
                (16, 128, 128),
                "inside the mask at ({x}, {y}): black"
            );
        }
        let reference =
            gstreamer_video::VideoFrame::from_buffer_readable(reference, &info).unwrap();
        assert!(
            reference.plane_data(0).unwrap().iter().all(|&y| y == luma),
            "the decoder's own picture is not written"
        );
    }

    #[test]
    fn a_picture_in_a_format_it_cannot_mask_is_refused() {
        gstreamer::init().unwrap();
        let info = VideoInfo::builder(VideoFormat::Rgb, 8, 8).build().unwrap();
        let mut buffer = gstreamer::Buffer::with_size(info.size()).unwrap();
        let mut masker = Masker::new(vec![PrivacyMask::rect(0.0, 0.0, 1.0, 1.0)]);
        assert!(masker.apply(buffer.make_mut(), &info).is_err());
    }
}
