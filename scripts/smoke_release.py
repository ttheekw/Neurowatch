"""Exercise an installed bundle with no cameras, autostart or user state.

Run on the destination OS after installing/extracting the artifact. This checks
the actual packaged UI, its service runtime environment, backend IPC, media
plugins and shutdown. GPU/display/camera qualification is a separate test.
"""

from __future__ import annotations

import argparse
import json
import os
import socket
import subprocess
import tempfile
import time
from pathlib import Path


def rpc(port: int, method: str, auth: str | None = None) -> dict:
    request: dict = {"jsonrpc": "2.0", "id": 1, "method": method, "params": {}}
    if auth:
        request["auth"] = auth
    with socket.create_connection(("127.0.0.1", port), timeout=2) as connection:
        connection.sendall((json.dumps(request) + "\n").encode())
        reply = json.loads(connection.makefile("rb").readline())
    if "error" in reply:
        raise RuntimeError(f"{method}: {reply['error']}")
    return reply["result"]


def ipc_token(port: int, data_dirs: list[Path]) -> str:
    """The token the backend wrote for this user's TCP clients (ipc/token.rs)."""
    name = f"ipc-token-127.0.0.1-{port}"
    for directory in data_dirs:
        path = directory / "neurowatch" / name
        if path.is_file():
            return path.read_text(encoding="ascii").strip()
    raise RuntimeError(f"the backend wrote no IPC token ({name}) in {data_dirs}")


#: The only cloud a release build links to (`NEUROWATCH_CLOUD` in the backend).
NEUROWATCH_CLOUD = "https://neurowatch.app"


def check_token_required(port: int) -> None:
    """Over TCP every request needs this user's token (Windows always uses
    TCP): without it the backend answers nothing else."""
    for method in ("system.status", "cloud.status"):
        try:
            rpc(port, method)
        except RuntimeError:
            pass  # without the token: refused
        else:
            raise AssertionError(f"{method} answered over TCP without the token")


def check_cloud(port: int, data_dirs: list[Path]) -> None:
    """Every build carries the cloud, on and linking to NeuroWatch Cloud (a
    fresh install once had it off), reachable over TCP with this user's token."""
    status = rpc(port, "cloud.status", auth=ipc_token(port, data_dirs))
    assert status.get("cloud_configured") is True, status
    assert status.get("cloud_endpoint") == NEUROWATCH_CLOUD, status
    print("Cloud:", json.dumps(status), flush=True)


def _system_has(soname: str) -> bool:
    import ctypes

    try:
        ctypes.CDLL(soname)
    except OSError:
        return False
    return True


def check_qt_x11_dependencies(ui_dir: Path, env: dict[str, str]) -> None:
    """Check the packaged X11 plugins even when the UI runs offscreen.

    Use the frozen app's library directories so ldd resolves the bundled Qt
    libraries and their host dependencies without requiring a display server.
    """
    platforms = sorted(ui_dir.rglob("libqxcb.so"))
    if not platforms:
        raise RuntimeError(f"Packaged Qt X11 platform plugin is missing from {ui_dir}")
    plugins = set(platforms)
    for platform in platforms:
        plugins.update((platform.parent.parent / "xcbglintegrations").glob("libqxcb-*.so"))
    check_env = env.copy()
    check_env["LC_ALL"] = "C"
    check_env["LD_LIBRARY_PATH"] = os.pathsep.join(
        str(path) for path in (ui_dir / "_internal", ui_dir / "_internal/PySide6/Qt/lib")
    )
    for plugin in sorted(plugins):
        result = subprocess.run(
            ["ldd", str(plugin)],
            env=check_env,
            capture_output=True,
            text=True,
            timeout=30,
            check=False,
        )
        output = result.stdout + result.stderr
        if result.returncode or "not found" in output:
            raise RuntimeError(f"Packaged Qt X11 dependencies unresolved for {plugin}:\n{output}")
    print(f"Qt X11 dependencies resolved for {len(plugins)} packaged plugins", flush=True)


def smoke(bundle: Path) -> None:
    # Rust's Windows directory provider uses Known Folders rather than the
    # overridden APPDATA variables. Never run against a developer's user data.
    if os.name == "nt" and os.environ.get("GITHUB_ACTIONS") != "true":
        raise RuntimeError("Run Windows release smoke checks on a disposable GitHub Actions runner")
    suffix = ".exe" if os.name == "nt" else ""
    ui = bundle / "app" / "neurowatch-ui" / f"neurowatch-ui{suffix}"
    gst = bundle / "gstreamer"
    if os.name != "nt":
        check_qt_x11_dependencies(ui.parent, os.environ.copy())
    with tempfile.TemporaryDirectory(prefix="neurowatch-release-check-") as temp:
        state = Path(temp)
        env = {
            key: value
            for key, value in os.environ.items()
            if not key.startswith(("NW_", "GST_", "GSTREAMER_", "LIVEKIT_"))
        }
        for key in (
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_STATE_HOME",
            "XDG_CACHE_HOME",
            "XDG_RUNTIME_DIR",
            "LOCALAPPDATA",
            "APPDATA",
        ):
            directory = state / key.lower()
            directory.mkdir(mode=0o700)
            env[key] = str(directory)
        # Prevent a Linux developer machine's user manager from being selected.
        env["DBUS_SESSION_BUS_ADDRESS"] = "unix:path=/nonexistent-neurowatch-test-bus"
        env["NW_CONFIG"] = str(state / "config.json")
        (state / "config.json").write_text(
            json.dumps(
                {
                    "version": 3,
                    "site_name": "Release smoke check",
                    "cameras": [],
                    "wall": {"rows": 1, "cols": 1, "auto_fit": False, "page_interval_sec": 0},
                    "ui": {"theme": "dark", "fullscreen": False},
                    "recording": {
                        "storage_path": str(state / "recordings"),
                        "segment_minutes": 1,
                        "pre_buffer_sec": 0,
                        "disk_threshold_percent": 0,
                    },
                }
            ),
            encoding="utf-8",
        )
        env["NW_SOURCE_ROOT"] = str(state / "no-source-checkout")
        env["QT_QPA_PLATFORM"] = "offscreen"
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        env["NW_IPC_ENDPOINT"] = f"tcp:127.0.0.1:{port}"
        env.pop("LD_LIBRARY_PATH", None)

        def ui_command(*args: str, expected: int = 0) -> None:
            result = subprocess.run([str(ui), *args], env=env, timeout=90, check=False)
            if result.returncode != expected:
                raise RuntimeError(
                    f"packaged UI {args}: exit {result.returncode}, expected {expected}"
                )

        # Rust finds Windows' local app data through Known Folders,
        # not the LOCALAPPDATA override above.
        data_dirs = [Path(env["XDG_DATA_HOME"]), Path(env["LOCALAPPDATA"])]
        if os.environ.get("LOCALAPPDATA"):
            data_dirs.append(Path(os.environ["LOCALAPPDATA"]))

        try:
            ui_command("service", "status", "--json", expected=3)
            ui_command("service", "start", "--desktop", "--no-autostart")
            status = rpc(port, "system.status", auth=ipc_token(port, data_dirs))
            assert status["cameras"] == 0, status
            assert status["site_name"] == "Release smoke check", status
            assert status["pid"] > 0, status
            # NW_EXPECT_EDITION (the release workflow's matrix): an unlimited
            # package must never ship the free backend, or the other way round.
            expected_edition = os.environ.get("NW_EXPECT_EDITION")
            if expected_edition:
                assert status.get("edition") == expected_edition, status
                limit = None if expected_edition == "unlimited" else 16
                assert status.get("camera_limit") == limit, status
            print("Packaged backend:", json.dumps(status), flush=True)
            check_token_required(port)
            check_cloud(port, data_dirs)
            ui_command("service", "status", "--json")

            media_env = env.copy()
            media_env["PATH"] = os.pathsep.join(
                [str(gst / "bin"), str(bundle / "bin"), env["PATH"]]
            )
            # As the service manager does: the bundle's nettle 3 (for
            # librtmp) only on a system without nettle 3 of its own.
            library_path = [str(gst / "lib")]
            if (gst / "lib/nettle3").is_dir() and not _system_has("libnettle.so.8"):
                library_path.append(str(gst / "lib/nettle3"))
            media_env["LD_LIBRARY_PATH"] = os.pathsep.join(library_path)
            media_env["GST_PLUGIN_SYSTEM_PATH_1_0"] = str(gst / "lib/gstreamer-1.0")
            media_env["GST_PLUGIN_PATH_1_0"] = str(gst / "lib/gstreamer-1.0")
            media_env["GST_PLUGIN_SCANNER_1_0"] = str(
                gst / f"libexec/gstreamer-1.0/gst-plugin-scanner{suffix}"
            )
            media_env["GST_REGISTRY_1_0"] = str(state / "media-registry.bin")
            if os.name == "nt":
                media_env["GIO_MODULE_DIR"] = str(gst / "lib/gio/modules")
            inspect = str(gst / f"bin/gst-inspect-1.0{suffix}")
            for plugin in (
                "rtspsrc",
                "rtmpsrc",
                "souphttpsrc",
                "h264parse",
                "h265parse",
                "jpegparse",
                "jpegdec",
                "rtph264depay",
                "rtph265depay",
                "splitmuxsink",
                "matroskamux",
                "matroskademux",
                "mp4mux",
                "appsrc",
                "appsink",
                "decodebin",
                # Picture scaling and software decoding (snapshots, desktop
                # views; also what Motion's release builds against).
                "videoscale",
                "videoconvert",
                "avdec_h264",
                "avdec_h265",
                "avenc_aac",
                "alawdec",
                "mulawdec",
                "opusdec",
                # Talk: G.711 and AAC encoding and packing for camera speakers.
                "mulawenc",
                "alawenc",
                "rtppcmupay",
                "rtppcmapay",
                "aacparse",
                "rtpmp4gpay",
                "scaletempo",
                "autoaudiosink",
            ):
                subprocess.run([inspect, "--exists", plugin], env=media_env, check=True, timeout=30)
            if os.name != "nt":
                va = subprocess.check_output([inspect, "va"], env=media_env, text=True, timeout=30)
                assert release_gstreamer_version() in va, va
            subprocess.run(
                [
                    str(gst / f"bin/gst-launch-1.0{suffix}"),
                    "-q",
                    "videotestsrc",
                    "num-buffers=10",
                    "!",
                    "jpegenc",
                    "!",
                    "jpegdec",
                    "!",
                    "fakesink",
                ],
                env=media_env,
                check=True,
                timeout=30,
            )
            for codec in ("h264", "h265"):
                fixture = Path(__file__).resolve().parent / "packaging" / f"smoke.{codec}"
                subprocess.run(
                    [
                        str(gst / f"bin/gst-launch-1.0{suffix}"),
                        "-q",
                        "filesrc",
                        f'location="{fixture.as_posix()}"',
                        "!",
                        f"{codec}parse",
                        "!",
                        f"avdec_{codec}",
                        "!",
                        "fakesink",
                    ],
                    env=media_env,
                    check=True,
                    timeout=30,
                )
        finally:
            try:
                ui_command("service", "stop")
            except Exception:
                # Still ask the isolated backend to exit if the UI command failed.
                try:
                    rpc(port, "system.shutdown", auth=ipc_token(port, data_dirs))
                    time.sleep(1)
                except (OSError, RuntimeError):
                    pass
                raise
            finally:
                for log in state.rglob("*.log"):
                    print(log.name, log.read_text(errors="replace")[-12000:])
        ui_command("service", "status", "--json", expected=3)
        print("Release smoke check passed", flush=True)


def release_gstreamer_version() -> str:
    """The GStreamer version the Linux release builds (build_release_gstreamer.sh)."""
    script = Path(__file__).resolve().parent / "build_release_gstreamer.sh"
    for line in script.read_text(encoding="utf-8").splitlines():
        if line.startswith("GST_VERSION="):
            return line.split("=", 1)[1].strip()
    raise RuntimeError(f"no GST_VERSION in {script}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bundle", type=Path)
    smoke(parser.parse_args().bundle.resolve())
