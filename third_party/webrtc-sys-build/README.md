# webrtc-sys-build (vendored, one dependency changed)

LiveKit's `webrtc-sys-build` crate from [livekit/rust-sdks](https://github.com/livekit/rust-sdks)
at commit `5a656c4bc4bc5c4f7fad17ab69044db3b487dfeb` (the revision `nw-backend`
pins for `livekit`), Apache-2.0 (`LICENSE`). The workspace `Cargo.toml`
substitutes it for the git crate with `[patch]`.

## Why

It runs only while NeuroWatch is compiled: `webrtc-sys`'s build script uses it
to download LiveKit's prebuilt libwebrtc and unpack the archive. Upstream pins
`zip = "0.6"`, which has open security advisories (archive parsing and
extraction; the last is fixed in zip 9.0.5). The archive comes from LiveKit's
GitHub release over HTTPS and nothing of `zip` is in a NeuroWatch binary, but
the advisories are about exactly what this crate does with it, on the machines
that build NeuroWatch.

## The change

`Cargo.toml` only: `zip = "9.0.5"` with one deflate backend, instead of
`zip = "0.6"`. `src/lib.rs` is upstream's file unchanged (`ZipArchive::new`
and `extract` are the same calls).

## Updating

When the `livekit` revision in `crates/nw-backend/Cargo.toml` changes, copy
`webrtc-sys/build/src/lib.rs` from that revision again, keep the version in
step with upstream's `webrtc-sys/build/Cargo.toml`, and delete this crate (and
its `[patch]` line) once upstream's own `zip` is 9.0.5 or newer.
