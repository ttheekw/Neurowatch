"""A mock RTSP camera for the core tests: a moving test picture, H.264, loopback only.

Run with the system Python (PyGObject and ``gir1.2-gst-rtsp-server-1.0``), not
the project's virtual environment::

    python3 rtsp_camera.py --port 18554 [--path /cam] [--kbps 400]

Prints ``ready <port>`` on stdout once it listens. Stops on SIGTERM/SIGKILL; the
tests stop and start it again to emulate a camera that drops out and returns.
A PyGObject runtime without the RTSP server package can be pointed to with
``NW_CORE_GI_RUNTIME`` (a ``.../usr/lib`` directory holding ``*/girepository-1.0``);
a few checkout-local locations are tried too.
"""

from __future__ import annotations

import argparse
import os
import sys
from pathlib import Path


def _reexec_with_runtime() -> None:
    """Make an unpacked GstRtspServer runtime loadable (needs a fresh interpreter)."""
    roots: list[Path] = []
    if os.environ.get("NW_CORE_GI_RUNTIME"):
        roots.append(Path(os.environ["NW_CORE_GI_RUNTIME"]))
    here = Path(__file__).resolve()
    for base in (here.parents[3], here.parents[4]):
        roots.append(base / "mock-ip-camera/.cache/runtime/usr/lib")
        roots.append(base / ".cache/cctv-mock/usr/lib")
    for root in roots:
        for typelibs in sorted(root.glob("*/girepository-1.0")):
            lib = str(typelibs.parent)
            os.environ["GI_TYPELIB_PATH"] = str(typelibs)
            if lib not in os.environ.get("LD_LIBRARY_PATH", "").split(":"):
                os.environ["LD_LIBRARY_PATH"] = lib + ":" + os.environ.get("LD_LIBRARY_PATH", "")
                os.execv(sys.executable, [sys.executable, *sys.argv])
            return


def _import_gi():  # type: ignore[no-untyped-def]
    import gi

    gi.require_version("Gst", "1.0")
    gi.require_version("GstRtspServer", "1.0")
    from gi.repository import GLib, Gst, GstRtspServer

    return GLib, Gst, GstRtspServer


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--path", default="/cam")
    parser.add_argument("--kbps", type=int, default=400)
    parser.add_argument("--width", type=int, default=640)
    parser.add_argument("--height", type=int, default=360)
    parser.add_argument("--fps", type=int, default=15)
    parser.add_argument("--gop", type=int, default=30, help="frames between keyframes")
    parser.add_argument("--pattern", default="ball")
    options = parser.parse_args()
    try:
        GLib, Gst, GstRtspServer = _import_gi()  # noqa: N806 (GObject module names)
    except (ImportError, ValueError):
        _reexec_with_runtime()
        GLib, Gst, GstRtspServer = _import_gi()  # noqa: N806 (GObject module names)
    Gst.init(None)
    server = GstRtspServer.RTSPServer()
    server.set_address("127.0.0.1")
    server.set_service(str(options.port))
    factory = GstRtspServer.RTSPMediaFactory()
    factory.set_launch(
        f"( videotestsrc is-live=true pattern={options.pattern} ! "
        f"video/x-raw,width={options.width},height={options.height},framerate={options.fps}/1 ! "
        f"videoconvert ! x264enc tune=zerolatency speed-preset=ultrafast bitrate={options.kbps} "
        f"key-int-max={options.gop} threads=1 ! h264parse ! "
        "rtph264pay name=pay0 pt=96 config-interval=1 )"
    )
    factory.set_shared(True)
    server.get_mount_points().add_factory(options.path, factory)
    if not server.attach(None):
        print("could not attach the RTSP server", file=sys.stderr)
        sys.exit(2)
    print(f"ready {server.get_bound_port()}", flush=True)
    GLib.MainLoop().run()


if __name__ == "__main__":
    main()
