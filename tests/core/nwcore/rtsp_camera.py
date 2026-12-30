"""A mock RTSP camera for the core tests: a moving test picture, H.264, loopback only.

Run with the system Python (PyGObject and ``gir1.2-gst-rtsp-server-1.0``), not
the project's virtual environment::

    python3 rtsp_camera.py --port 18554 [--path /cam] [--kbps 400]

Prints ``ready <port>`` on stdout once it listens. Stops on SIGTERM/SIGKILL; the
tests stop and start it again to emulate a camera that drops out and returns.
SIGUSR1 makes it stop sending keyframes while every other picture keeps coming
(a camera whose stream can no longer be started, cut or shown); SIGUSR2
sends them again.
A PyGObject runtime without the RTSP server package can be pointed to with
``NW_CORE_GI_RUNTIME`` (a ``.../usr/lib`` directory holding ``*/girepository-1.0``);
a few checkout-local locations are tried too.
"""

from __future__ import annotations

import argparse
import contextlib
import os
import signal
import socket
import sys
import threading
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
    gi.require_version("GstRtsp", "1.0")
    gi.require_version("GstRtspServer", "1.0")
    from gi.repository import GLib, Gst, GstRtsp, GstRtspServer

    return GLib, Gst, GstRtsp, GstRtspServer


def _without_sound(port: int, camera: int) -> int:
    """Listen on ``port`` for the camera on ``camera`` and hold back its sound.

    Over TCP every RTP packet carries its channel; the sound, set up second, is
    channel 2.
    """

    def upstream(client: socket.socket, server: socket.socket) -> None:
        with contextlib.suppress(OSError):
            while data := client.recv(65536):
                server.sendall(data)
        with contextlib.suppress(OSError):
            server.shutdown(socket.SHUT_RDWR)

    def downstream(client: socket.socket, server: socket.socket) -> None:
        with contextlib.suppress(OSError), client, server, server.makefile("rb") as stream:
            while first := stream.read(1):
                if first == b"$":
                    header = stream.read(3)
                    packet = stream.read(int.from_bytes(header[1:], "big"))
                    if header[0] != 2:
                        client.sendall(first + header + packet)
                    continue
                head = first + stream.readline()
                while (line := stream.readline()).strip():
                    head += line
                length = 0
                for line in head.lower().splitlines():
                    if line.startswith(b"content-length:"):
                        length = int(line.split(b":")[1])
                client.sendall(head + b"\r\n" + stream.read(length))

    listener = socket.create_server(("127.0.0.1", port))

    def accept() -> None:
        while True:
            client, _ = listener.accept()
            server = socket.create_connection(("127.0.0.1", camera))
            for relay in (upstream, downstream):
                threading.Thread(target=relay, args=(client, server), daemon=True).start()

    threading.Thread(target=accept, daemon=True).start()
    return listener.getsockname()[1]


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
    parser.add_argument(
        "--audio",
        choices=("none", "on", "silent"),
        default="none",
        help="G.711 sound; silent: described like it, never sent (some cameras' sub streams)",
    )
    options = parser.parse_args()
    try:
        GLib, Gst, GstRtsp, GstRtspServer = _import_gi()  # noqa: N806 (GObject module names)
    except (ImportError, ValueError):
        _reexec_with_runtime()
        GLib, Gst, GstRtsp, GstRtspServer = _import_gi()  # noqa: N806 (GObject module names)
    Gst.init(None)
    server = GstRtspServer.RTSPServer()
    server.set_address("127.0.0.1")
    silent = options.audio == "silent"
    server.set_service("0" if silent else str(options.port))
    factory = GstRtspServer.RTSPMediaFactory()
    factory.set_launch(
        f"( videotestsrc is-live=true pattern={options.pattern} ! "
        f"video/x-raw,width={options.width},height={options.height},framerate={options.fps}/1 ! "
        f"videoconvert ! x264enc tune=zerolatency speed-preset=ultrafast bitrate={options.kbps} "
        f"key-int-max={options.gop} threads=1 ! h264parse name=parse ! "
        "rtph264pay name=pay0 pt=96 config-interval=1"
        + (
            " audiotestsrc is-live=true wave=ticks samplesperbuffer=160 ! "
            "audio/x-raw,rate=8000,channels=1 ! alawenc ! rtppcmapay name=pay1 pt=8"
            if options.audio != "none"
            else ""
        )
        + " )"
    )
    factory.set_shared(True)
    if silent:
        factory.set_protocols(GstRtsp.RTSPLowerTrans.TCP)
    keyframes = {"send": True}

    def without_keyframes(_pad, info):  # type: ignore[no-untyped-def]
        buffer = info.get_buffer()
        if not keyframes["send"] and not buffer.has_flags(Gst.BufferFlags.DELTA_UNIT):
            return Gst.PadProbeReturn.DROP
        return Gst.PadProbeReturn.OK

    def on_media(_factory, media):  # type: ignore[no-untyped-def]
        parser = media.get_element().get_by_name("parse")
        parser.get_static_pad("src").add_probe(Gst.PadProbeType.BUFFER, without_keyframes)

    def switch(send: bool) -> bool:
        keyframes["send"] = send
        print(f"keyframes {'on' if send else 'off'}", file=sys.stderr, flush=True)
        return True

    factory.connect("media-configure", on_media)
    GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, signal.SIGUSR1, switch, False)
    GLib.unix_signal_add(GLib.PRIORITY_DEFAULT, signal.SIGUSR2, switch, True)
    server.get_mount_points().add_factory(options.path, factory)
    if not server.attach(None):
        print("could not attach the RTSP server", file=sys.stderr)
        sys.exit(2)
    port = server.get_bound_port()
    if silent:
        port = _without_sound(options.port, port)
    print(f"ready {port}", flush=True)
    GLib.MainLoop().run()


if __name__ == "__main__":
    main()
