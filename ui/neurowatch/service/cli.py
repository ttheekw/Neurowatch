"""``neurowatch service ...``: control the background service from a terminal.

    status              is it running, how it is run, starts at login?
    start               start it (and register it to start at login)
    stop                stop it (cameras stop recording)
    restart             stop, then start
    install             register it (and the tray) to start at login;
                        --at-boot: also record from boot, before anyone signs in
    uninstall           stop registering it; a running service keeps running
    supervise           development only: the dev supervisor itself

Windows only, run by NeuroWatch itself: ``boot`` (what the startup task of
"Record from boot" runs), ``register-boot-task`` / ``remove-boot-task``
(run with an administrator's permission to register or remove that task).

``--no-autostart`` with ``start``/``restart``: start for this session only,
registering nothing with systemd or Windows startup. ``--headless`` /
``--desktop`` choose the service's mode (default: the last one used).
"""

from __future__ import annotations

import argparse
import json
import logging
import logging.handlers
import sys
from dataclasses import replace

from neurowatch.service.boot_task import EXIT_FAILED, BootTask
from neurowatch.service.failure import start_failure, with_reason
from neurowatch.service.manager import (
    DESKTOP,
    HEADLESS,
    ServiceController,
    ServiceError,
    boot_command,
    boot_log,
)
from neurowatch.service.paths import IS_WINDOWS, log_path, source_root
from neurowatch.service.startup import load_prefs, save_prefs
from neurowatch.utils.private_files import open_private

#: Run by NeuroWatch itself on Windows, never shown in the help.
_WINDOWS_TASK_COMMANDS = ("boot", "register-boot-task", "remove-boot-task")


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="neurowatch service", description="Control the NeuroWatch background service."
    )
    parser.add_argument(
        "command",
        choices=[
            "status",
            "start",
            "stop",
            "restart",
            "install",
            "uninstall",
            "supervise",
            *_WINDOWS_TASK_COMMANDS,
        ],
        metavar="{status,start,stop,restart,install,uninstall}",
    )
    parser.add_argument(
        "--no-autostart",
        action="store_true",
        help="start for this session only; do not register with systemd / Windows startup",
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--headless",
        dest="mode",
        action="store_const",
        const=HEADLESS,
        help="run without a desktop UI (start/restart/install; starts at boot)",
    )
    mode.add_argument(
        "--desktop", dest="mode", action="store_const", const=DESKTOP, help="for the desktop UI"
    )
    parser.add_argument("--json", action="store_true", help="status as JSON")
    parser.add_argument(
        "--at-boot",
        action="store_true",
        help="install: also start recording when the computer starts, before anyone signs in"
        " (asks for an administrator's permission)",
    )
    parser.add_argument("--sid", help=argparse.SUPPRESS)
    parser.add_argument("--name", default="", help=argparse.SUPPRESS)
    return parser


def main(argv: list[str] | None = None, controller: ServiceController | None = None) -> int:
    args = build_parser().parse_args(argv)
    if args.command == "supervise":
        return _supervise()
    if args.command in _WINDOWS_TASK_COMMANDS:
        return _windows_task_command(args, controller)
    logging.basicConfig(level=logging.INFO, format="%(message)s")
    service = controller or ServiceController()
    try:
        return _run(service, args)
    except ServiceError as error:
        print(f"error: {error}", file=sys.stderr)
        return 1


def _run(service: ServiceController, args: argparse.Namespace) -> int:
    autostart = not args.no_autostart
    if args.command == "status":
        info = service.describe()
        if args.json:
            print(json.dumps(info, indent=2))
        else:
            print(_status_text(info))
        return 0 if info["running"] else 3
    if args.command == "start":
        if service.ensure_running(autostart=autostart, mode=args.mode):
            print(f"NeuroWatch service is running ({service.endpoint})")
            return 0
        print(_did_not_start(), file=sys.stderr)
        return 1
    if args.command == "stop":
        if service.stop():
            print("NeuroWatch service stopped")
            return 0
        print("NeuroWatch service did not stop in time", file=sys.stderr)
        return 1
    if args.command == "restart":
        service.stop()
        if service.ensure_running(autostart=autostart, mode=args.mode):
            print("NeuroWatch service restarted")
            return 0
        print(_did_not_start(), file=sys.stderr)
        return 1
    if args.command == "install":
        prefs = replace(load_prefs(), at_login=True)
        if args.at_boot:
            prefs = replace(prefs, at_boot=True)
        save_prefs(prefs)
        service.install(autostart=True, mode=args.mode)
        if args.at_boot and IS_WINDOWS:
            problem = service.set_start_at_boot(True)
            if problem:
                print(problem, file=sys.stderr)
                return 1
        info = service.describe()
        if info["mode"] == HEADLESS:
            when = "at boot" if info["starts_at_boot"] else "at login"
            print(f"NeuroWatch service (headless) starts {when}")
        elif info["starts_at_boot"]:
            print("NeuroWatch records from boot; the tray starts at login")
        else:
            print("NeuroWatch service and tray start at login")
        return 0
    save_prefs(replace(load_prefs(), at_login=False))
    service.uninstall()
    print("NeuroWatch no longer starts at login (a running service keeps running)")
    return 0


def _did_not_start() -> str:
    return with_reason(f"NeuroWatch service did not start; see {log_path('service')}.")


def _status_text(info: dict) -> str:
    lines = [
        f"NeuroWatch service: {'running' if info['running'] else 'stopped'}",
        f"  endpoint:        {info['endpoint']}",
        f"  run as:          {info['manager']}{' (development build)' if info['dev'] else ''}",
        f"  mode:            {info['mode']}",
        f"  starts at login: {'yes' if info['starts_at_login'] else 'no'}"
        + (" (and at boot)" if info.get("starts_at_boot") else ""),
    ]
    if not info["running"]:
        reason = start_failure()
        if reason:
            lines.append(f"  could not start: {reason}")
    status = info.get("status") or {}
    if status:
        lines.append(f"  site:            {status.get('site_name', '')}")
        lines.append(f"  cameras:         {status.get('cameras', 0)}")
        if "pid" in status:
            lines.append(f"  pid:             {status['pid']}")
        if "version" in status:
            lines.append(f"  version:         {status['version']}")
    return "\n".join(lines)


def _windows_task_command(
    argparse_args: argparse.Namespace, controller: ServiceController | None
) -> int:
    """``boot``, ``register-boot-task``, ``remove-boot-task`` (Windows).

    They run without a console (the startup task, or the administrator
    permission prompt): what they say goes to ``<state>/logs/boot-task.log``.
    """
    if not IS_WINDOWS and controller is None:
        print("error: this command is for Windows only", file=sys.stderr)
        return 2
    log = open_private(boot_log(), "a", encoding="utf-8")
    handler = logging.StreamHandler(log)
    handler.setFormatter(logging.Formatter("%(asctime)s %(levelname)-7s boot-task: %(message)s"))
    root = logging.getLogger()
    root.addHandler(handler)
    root.setLevel(logging.INFO)
    try:
        command = argparse_args.command
        if command == "boot":
            # It runs for as long as the recorder (days, across sign-outs):
            # holding the window's rotating log open would stop the window
            # from rotating it on Windows. Its own log is enough.
            for existing in list(root.handlers):
                if isinstance(existing, logging.handlers.RotatingFileHandler):
                    root.removeHandler(existing)
                    existing.close()
            return (controller or ServiceController()).run_at_boot()
        sid = argparse_args.sid
        if not sid or not sid.startswith("S-1-"):
            logging.getLogger(__name__).error("%s needs --sid", command)
            return 2
        task = controller.boot_task if controller is not None else BootTask()
        if command == "register-boot-task":
            return task.register(boot_command(), sid, argparse_args.name)
        return task.remove(sid, argparse_args.name)
    except Exception:
        logging.getLogger(__name__).exception("%s failed", argparse_args.command)
        return EXIT_FAILED
    finally:
        root.removeHandler(handler)
        log.close()


def _supervise() -> int:
    from neurowatch.service.dev import DevSupervisor

    root = source_root()
    if root is None:
        print("error: supervise runs only from a source checkout", file=sys.stderr)
        return 2
    logging.basicConfig(
        level=logging.INFO, format="%(asctime)s %(levelname)-7s dev-service: %(message)s"
    )
    return DevSupervisor(root).run()
