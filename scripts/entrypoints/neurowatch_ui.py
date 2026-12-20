import os
import sys

from neurowatch.service.paths import restore_host_environment

# Programs this packaged app starts (systemctl, loginctl, the URL opener) get
# the system's own libraries, not the bundle's (see host_environment).
restore_host_environment()

# The window starts the tray, and the tray the window, as a new process of this
# same program. Without this PyInstaller takes it for a part of this process
# and leaves the bundle's libraries out of its path: on a system without its
# own copies (Flatpak, Snap) the tray then never starts.
if sys.platform.startswith("linux"):
    os.environ["PYINSTALLER_RESET_ENVIRONMENT"] = "1"

from neurowatch.main import main  # noqa: E402

if __name__ == "__main__":
    main()
