//! The real number of a stream's first packet.
//!
//! A camera answers `PLAY` with the sequence number of each stream's first
//! packet (`RTP-Info`, RFC 2326 section 12.33). GStreamer's jitter buffer
//! drops every packet before it. Some cameras announce a number that has
//! nothing to do with what they send: when it is ahead, the sound or the
//! picture is missing until the count gets there (up to 32768 packets).
//! Some depayloaders (`rtpmp4gdepay2`, AAC) read the announced number again,
//! from the format the source gives each stream, and drop packets the same way.
//! So it is corrected at both places.
//!
//! Over TCP packets arrive in the order they were sent, so the first one to
//! arrive is the first of the stream: its own number replaces the announced
//! one. A camera that announces it correctly sees no difference. Over UDP the
//! first to arrive need not be the first sent, so nothing is changed there.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use gstreamer::prelude::*;

/// The caps field that carries the announced number.
const ANNOUNCED: &str = "seqnum-base";

/// Apply to every `rtspsrc` in `bin`, including ones added later (the source
/// a `uridecodebin` makes).
pub fn correct(bin: &gstreamer::Bin) {
    // Set once the source connects over TCP, before any packet arrives.
    let tcp = Arc::new(AtomicBool::new(false));
    for element in bin.iterate_recurse().into_iter().flatten() {
        correct_element(&element, &tcp);
    }
    bin.connect_deep_element_added(move |_, _, element| correct_element(element, &tcp));
}

fn correct_element(element: &gstreamer::Element, tcp: &Arc<AtomicBool>) {
    let Some(factory) = element.factory() else {
        return;
    };
    if factory.name() == "rtspsrc" {
        correct_source(element, tcp);
    } else if factory.has_type(gstreamer::ElementFactoryType::DEPAYLOADER) {
        if let Some(pad) = element.static_pad("sink") {
            watch(&pad, tcp, false);
        }
    }
}

fn correct_source(source: &gstreamer::Element, tcp: &Arc<AtomicBool>) {
    let tcp = Arc::clone(tcp);
    source.connect("new-manager", false, move |args| {
        let source = args.first()?.get::<gstreamer::Element>().ok()?;
        let manager = args.get(1)?.get::<gstreamer::Element>().ok()?;
        let only_tcp = only_tcp(&source);
        tcp.store(only_tcp, Ordering::SeqCst);
        if !only_tcp || !has_signal(&manager, "new-jitterbuffer") {
            return None;
        }
        let tcp = Arc::clone(&tcp);
        manager.connect("new-jitterbuffer", false, move |args| {
            let buffer = args.get(1)?.get::<gstreamer::Element>().ok()?;
            if let Some(pad) = buffer.static_pad("sink") {
                watch(&pad, &tcp, true);
            }
            None
        });
        None
    });
}

/// Whether `source` may use nothing but TCP.
fn only_tcp(source: &gstreamer::Element) -> bool {
    gstreamer::glib::FlagsValue::from_value(&source.property_value("protocols"))
        .is_some_and(|(_, allowed)| matches!(allowed.as_slice(), [one] if one.nick() == "tcp"))
}

fn has_signal(element: &gstreamer::Element, name: &str) -> bool {
    gstreamer::glib::subclass::SignalId::lookup(name, element.type_()).is_some()
}

/// Hold the announced number back at an element's input and give it the first
/// arriving packet's instead, before that packet, when the source uses `tcp`.
/// One of the places a stream passes `tells` the log about a wrong number.
fn watch(pad: &gstreamer::Pad, tcp: &Arc<AtomicBool>, tells: bool) {
    let tcp = Arc::clone(tcp);
    let announced: Arc<Mutex<Option<gstreamer::Caps>>> = Arc::default();
    // The events sent from here pass through this probe too.
    let ours = AtomicBool::new(false);
    let send = move |pad: &gstreamer::Pad, caps: gstreamer::Caps, ours: &AtomicBool| {
        ours.store(true, Ordering::SeqCst);
        let taken = pad.send_event(gstreamer::event::Caps::new(&caps));
        ours.store(false, Ordering::SeqCst);
        taken
    };
    let kinds = gstreamer::PadProbeType::EVENT_DOWNSTREAM
        | gstreamer::PadProbeType::BUFFER
        | gstreamer::PadProbeType::BUFFER_LIST;
    pad.add_probe(kinds, move |pad, info| {
        if let Some(event) = info.event() {
            let gstreamer::EventView::Caps(event) = event.view() else {
                return gstreamer::PadProbeReturn::Ok;
            };
            if ours.load(Ordering::SeqCst) || !tcp.load(Ordering::SeqCst) {
                return gstreamer::PadProbeReturn::Ok;
            }
            let caps = event.caps_owned();
            if !caps.structure(0).is_some_and(|s| s.has_field(ANNOUNCED)) {
                return gstreamer::PadProbeReturn::Ok;
            }
            let mut unnumbered = caps.clone();
            unnumbered
                .make_mut()
                .iter_mut()
                .for_each(|structure| structure.remove_field(ANNOUNCED));
            *lock(&announced) = Some(caps);
            if send(pad, unnumbered, &ours) {
                return gstreamer::PadProbeReturn::Drop;
            }
            // Not taken: as the camera said, like before.
            lock(&announced).take();
            return gstreamer::PadProbeReturn::Ok;
        }
        let Some(mut caps) = lock(&announced).take() else {
            return gstreamer::PadProbeReturn::Ok;
        };
        let first = info.buffer().and_then(|buffer| number(buffer)).or_else(|| {
            info.buffer_list()
                .and_then(|list| list.get(0))
                .and_then(number)
        });
        let Some(first) = first else {
            return gstreamer::PadProbeReturn::Ok;
        };
        let said = caps
            .structure(0)
            .and_then(|structure| structure.get::<u32>(ANNOUNCED).ok());
        if tells && said != Some(u32::from(first)) {
            tracing::info!(
                announced = said,
                first,
                media = caps.structure(0).and_then(|s| s.get::<&str>("media").ok()),
                "The camera announced another first packet than it sent; using the one it sent"
            );
        }
        caps.make_mut()
            .iter_mut()
            .for_each(|structure| structure.set(ANNOUNCED, u32::from(first)));
        send(pad, caps, &ours);
        gstreamer::PadProbeReturn::Ok
    });
}

/// An RTP packet's sequence number.
fn number(packet: &gstreamer::BufferRef) -> Option<u16> {
    let mut bytes = [0u8; 2];
    packet.copy_to_slice(2, &mut bytes).ok()?;
    Some(u16::from_be_bytes(bytes))
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_tcp_connection_is_corrected() {
        let _ = gstreamer::init();
        for (protocols, corrected) in [("tcp", true), ("udp", false), ("tcp+udp", false)] {
            let source = gstreamer::ElementFactory::make("rtspsrc")
                .property_from_str("protocols", protocols)
                .build()
                .unwrap();
            assert_eq!(super::only_tcp(&source), corrected, "{protocols}");
        }
    }
}
