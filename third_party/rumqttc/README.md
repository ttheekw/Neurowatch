# rumqttc (vendored, one dependency changed)

The MQTT client `rumqttc` 0.25.1 as published on crates.io, from
`bytebeamio/rumqtt` revision `f1e9e8d558783f942993046679cdf3c8c3a3d36b`,
Apache-2.0 (LICENSE). NeuroWatch's MQTT / Home Assistant service uses it.

**The one change:** `Cargo.toml` asks for `rustls-webpki` 0.103.13 or newer
instead of 0.102.8, which has known vulnerabilities (RUSTSEC-2026-0049, -0098,
-0099, -0104 and -0382). 0.25.1 is the newest release and does not accept 0.103.
rumqttc uses the crate for one error type only (`src/tls.rs`,
`Error::WebPki`); a broker's certificate is checked by rustls, which already
used 0.103.

`src/` is unchanged, so it can be compared with the released crate. The
manifest leaves out the examples, tests and their dependencies, which are not
copied.

**Remove this folder**, with its `[patch.crates-io]` entry in the workspace's
`Cargo.toml`, when a rumqttc release accepts `rustls-webpki` 0.103. Until then,
look for rumqttc's own advisories by hand: `cargo audit` checks only crates
that come from crates.io.
