# VA decoder reliability

GStreamer 1.24.0–1.24.5's `va` plugin can leak DMA-BUF descriptors while
discovering a surface's DRM modifier. Page cycling, playback segment changes and
thumbnail requests can repeatedly create decoders. Exhaustion can abort GLib and
stop the entire backend, including recording.

The upstream fix closes exported descriptors both after successful modifier
discovery and on export setup failures. It shipped in
[GStreamer 1.24.6](https://gstreamer.freedesktop.org/releases/1.24/#1.24.6).

## What NeuroWatch does

At startup the backend checks the version of the `va` plugin and excludes an
affected one from decoder selection. Desktop live view then stays blocked until
the runtime is updated, and the status and Diagnostics pages say why. Recording
and browser live view continue. Release packages bundle GStreamer 1.28.8, which
has the fix. A source checkout needs its own fixed runtime: 1.24.6 or later
(`gst-inspect-1.0 va` shows the plugin's version, which is the one that counts).

## Source checkouts

Ubuntu 24.04's official repositories currently retain the affected 1.24.2 VA
plugin. For a source checkout on that release, install the verified private
1.24.13 component without changing `/usr`:

```bash
scripts/install_gstreamer_va_runtime.sh
```

The script verifies upstream's published SHA-256 checksum, builds only the VA
plugin plus the support libraries from the same `gst-plugins-bad` release, and
installs them under the ignored `.cache/gstreamer-1.24.13` directory. The
supported launcher and dev service select that component while retaining the
distribution's other plugins. Run the script independently on each source
checkout.

To run a checkout on the same GStreamer the release packages bundle instead
(all of it, not only the VA plugin), build it once and opt in:

```bash
scripts/install_gstreamer_dev_sdk.sh      # Docker; --native builds on this machine
./neurowatch.sh                       # on it once built; NW_GSTREAMER_SDK=0 for the system's
```

The backend then uses only that build's plugins and libraries; `cargo build`
still uses the system's development files, and the private VA component above
is not used. (Plugins such as NeuroWatch Motion are separate programs with
their own GStreamer; the backend starts none of them.) Release packages bundle
their own matched GStreamer 1.28.8, built by the same script
([Bundled media runtime](releasing.md#bundled-media-runtime)); this
checkout-local install is not copied into them.

On Linux, startup raises only the backend's open-file soft limit to its existing
hard limit. The before/after values or failure are logged. This does not repair
a leak, guarantee sufficient capacity, or change the system-wide limit. Do not
use periodic backend restarts or permanently running hidden decoders to conceal
resource growth.

## Verification

Fast regression tests cover affected/fixed version boundaries, registry
exclusion for explicit and automatic decoder selection, and file-limit changes
in isolated child processes:

```bash
CXX=clang++-21 cargo test -p nw-backend --bin nw-backend pipeline::hwaccel::tests
CXX=clang++-21 cargo test -p nw-backend --bin nw-backend resource_limits::tests
```

To check that repeated decoder creation leaks no open files on your GPU, driver
and runtime, run this test alone:

```bash
CXX=clang++-21 cargo test -p nw-backend --bin nw-backend \
  pipeline::hwaccel::tests::decoder_recreation_keeps_descriptors_bounded \
  -- --exact --ignored --nocapture
```

It decodes generated H.264 video, recreates the pipeline 1,000 times and fails
if open files grow by more than eight. It prints the decoder it used. It needs
`x264enc`, `h264parse` and a working decoder; it opens no camera or recording.
