//! Finding a typed-in camera's streams from its address and credentials:
//! ONVIF first, else a bounded check of the usual RTSP stream addresses.

// Used by the detection job; until it lands, only by tests.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod pairing;
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod rtsp_client;
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod sdp;
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) mod templates;

#[cfg(test)]
mod tests;
