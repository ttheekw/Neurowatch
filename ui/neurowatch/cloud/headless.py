"""NeuroWatch Cloud in the headless commands.

Called by ``neurowatch.headless``:

- a ``Cloud: …`` status line, reprinted by the monitor when it changes;
- ``--link CODE [--name NAME]`` for ``--headless``: link on startup;
- ``neurowatch cloud (status | link CODE [--name NAME] | unlink --yes)``;
- the approved browsers and phones: ``neurowatch cloud pair [--role ROLE]
  [--kind KIND] [--cancel]``, ``cloud devices [--reset --yes]``,
  ``cloud revoke DEVICE_ID`` and ``cloud set-role DEVICE_ID ROLE``.

This module must not import Qt, so it also runs on servers without a display.
"""

from __future__ import annotations

import argparse
import getpass
import os
import sys
from collections.abc import Callable
from typing import Any

from neurowatch import headless
from neurowatch.cloud.cloud_link import (
    DEVICE_ROLES,
    PAIRING_KINDS,
    ApprovedDevice,
    CloudLinkStatus,
    DeviceList,
    PairingCode,
    begin_params,
    clock_warning,
    cloud_indicator,
    device_error,
    kind_label,
    operator_error,
    parse_enrollment_code,
    role_label,
)
from neurowatch.headless import Rpc

_STATUS_TIMEOUT_S = 5.0
_DEVICES_TIMEOUT_S = 15.0  # a reset replaces keys and writes the database
_CONFIRM_TIMEOUT_S = 45.0  # backend allows 10 s connect + 20 s request
_BEGIN_TIMEOUT_S = 2 * _CONFIRM_TIMEOUT_S  # cloud.begin also confirms the claim
# The command line is used by whoever installs and runs the node, so it may
# name the setting to change; the desktop UI deliberately does not.
_NOT_CONFIGURED = (
    "NeuroWatch Cloud is not available in this backend (a development build's "
    "NW_CLOUD_ENDPOINT may be unusable; details in the backend log)."
)
_CODE_REFUSED = (
    "The web portal did not accept this enrollment code. It may have expired "
    "(codes last five minutes), been used already, or been mistyped. Create a new "
    "enrollment code in the web portal and try again."
)


def cloud_line(cloud: dict[str, Any] | None) -> str:
    line = _cloud_state(cloud)
    warning = clock_warning(cloud)
    return f"{line}. {warning}" if warning else line


def _cloud_state(cloud: dict[str, Any] | None) -> str:
    if cloud is None:
        return "Cloud: status unavailable from this backend"
    status = CloudLinkStatus.from_result(cloud)
    if not status.cloud_configured:
        return "Cloud: not configured for this backend"
    if status.pending_expired:
        return "Cloud: link expired before it finished; create a new enrollment code"
    if status.phase == "unlinked":
        return "Cloud: not linked (link with: neurowatch cloud link CODE --name NAME)"
    if status.phase == "awaiting_claim":
        return "Cloud: linking, waiting for the cloud to accept the claim"
    if status.phase == "awaiting_local_confirmation":
        return "Cloud: linking did not finish; run the link command again to finish it"
    if status.phase != "linked":
        return f"Cloud: {status.phase}"
    indicator = cloud_indicator(cloud)
    if indicator.state == "offline":
        return f"Cloud: linked, but {_unreachable_reason(cloud)}"
    text = indicator.tooltip.removeprefix("NeuroWatch Cloud: ")
    return f"Cloud: {text}"


def _unreachable_reason(cloud: dict[str, Any]) -> str:
    problem = cloud.get("cloud_problem")
    endpoint = str(cloud.get("cloud_endpoint") or "")
    if problem == "link_refused":
        return (
            "the cloud refused this node (it may have been removed in the web portal); "
            "unlink and link again"
        )
    if problem == "endpoint_unusable":
        if endpoint.startswith(("http://127.", "http://localhost", "http://[::1]")):
            return (
                "this local development address is only allowed with "
                "NW_CLOUD_DEV_ALLOW_LOOPBACK_HTTP=1 (a development build)"
            )
        return "the saved cloud address is not usable (details in the backend log)"
    return "cannot reach it"


def _optional_status(rpc: Rpc) -> dict[str, Any] | None:
    try:
        cloud = rpc("cloud.status", {}, _STATUS_TIMEOUT_S)
    except Exception:
        return None
    return cloud if isinstance(cloud, dict) else None


def _error_text(exc: Exception) -> str:
    message = str(exc)
    if "NW_CLOUD" in message.upper() or "NOT LINKED TO A CLOUD" in message.upper():
        return _NOT_CONFIGURED
    if "HTTP 404" in message.upper():
        return _CODE_REFUSED
    # An expired code (perhaps a wrong clock) gets the desktop's plain advice.
    return operator_error(message)


def _code_problem(text: str) -> str:
    """What is wrong with a would-be enrollment code, without echoing its secret part."""
    parts = text.strip().split(".")
    if len(parts) != 3:
        shown = text.strip()[:12] or "nothing"
        return f"got {len(parts)} part(s) starting {shown!r}, expected 3 separated by dots"
    return "its first two parts must be IDs like 1f0e8c2a-…, and the last part a token"


#: The environment variable that carries an enrollment code without a process
#: argument (arguments are visible to every user in the process list).
CODE_ENV = "NW_CLOUD_ENROLLMENT_CODE"
_ARGUMENT_WARNING = (
    "Cloud link: an enrollment code on the command line is visible to other users "
    "of this computer in the process list. Prefer the prompt, standard input "
    f"(`--link -`) or the {CODE_ENV} variable."
)


def resolve_code(
    value: str | None,
    say: Callable[[str], None],
    *,
    stdin: Any = None,
    environ: Any = None,
    prompt: Callable[[str], str] = getpass.getpass,
) -> str:
    """The enrollment code to use, without it having to be a process argument.

    ``value`` is the argument given: a code (works, with a warning), ``-`` or
    nothing (read it from the ``NW_CLOUD_ENROLLMENT_CODE`` variable, else a
    hidden prompt on a terminal, else one line of standard input).
    """
    if value not in (None, "", "-"):
        say(_ARGUMENT_WARNING)
        return str(value)
    env = os.environ if environ is None else environ
    from_env = str(env.get(CODE_ENV, "")).strip()
    if value in (None, "") and from_env:
        return from_env
    stream = sys.stdin if stdin is None else stdin
    try:
        interactive = bool(stream.isatty())
    except (AttributeError, ValueError):
        interactive = False
    if interactive:
        return prompt("Enrollment code: ").strip()
    return str(stream.readline()).strip()


def default_name() -> str:
    return (os.uname().nodename.split(".")[0] or "NeuroWatch")[:64]


def link(rpc: Rpc, code_text: str, name: str, say: Callable[[str], None]) -> int:
    """Link to NeuroWatch Cloud. Returns a process exit code."""
    try:
        code = parse_enrollment_code(code_text)
    except ValueError:
        say(
            "Cloud link: that is not an enrollment code "
            f"({_code_problem(code_text)}). Create a one-time enrollment code on the "
            "Recorders page of NeuroWatch Cloud, copy the whole code it shows (valid "
            "5 minutes), and pass it in quotes: "
            "neurowatch --headless --link '<code>' --name 'My node'"
        )
        return 2
    try:
        params = begin_params(code, name)
    except ValueError as exc:
        say(f"Cloud link: {exc}")
        return 2
    try:
        status = CloudLinkStatus.from_result(rpc("cloud.status", {}, _STATUS_TIMEOUT_S))
    except Exception as exc:
        say(f"Cloud link: cannot read the cloud status: {_error_text(exc)}")
        return 1
    if not status.cloud_configured:
        say(f"Cloud link: {_NOT_CONFIGURED}")
        return 1
    if status.phase == "linked":
        say("Cloud link: already linked; nothing to do (unlink first to link elsewhere)")
        return 0
    if not status.can_begin and not status.can_confirm:
        say(f"Cloud link: cannot start now ({status.summary})")
        return 1
    try:
        if status.can_begin:
            say(f"Cloud link: linking as {params['display_label']!r}…")
            result = rpc("cloud.begin", params, _BEGIN_TIMEOUT_S)
        else:
            # The claim was accepted earlier; finish it without spending the code.
            say("Cloud link: finishing the earlier link…")
            result = rpc("cloud.confirm", {}, _CONFIRM_TIMEOUT_S)
    except Exception as exc:
        say(f"Cloud link failed: {_error_text(exc)}")
        # The attempt may have shown that this computer's clock is off.
        warning = clock_warning(_optional_status(rpc))
        if warning:
            say(f"Cloud link: {warning}")
        return 1
    say(cloud_line(result if isinstance(result, dict) else None))
    return 0


def unlink(rpc: Rpc, confirmed: bool, say: Callable[[str], None]) -> int:
    if not confirmed:
        say("Unlinking turns off cloud services for this node. Re-run with --yes to confirm.")
        return 2
    try:
        rpc("cloud.unlink", {}, _STATUS_TIMEOUT_S)
    except Exception as exc:
        say(f"Cloud unlink failed: {_error_text(exc)}")
        return 1
    say("Cloud: unlinked; local capture, recording and playback keep working")
    return 0


# ---------------------------------------------------------------------------
# Approved browsers and phones
# ---------------------------------------------------------------------------

_RESET_HINT = "Reset it with: neurowatch cloud devices --reset --yes"


def device_status_lines(cloud: dict[str, Any] | None) -> list[str]:
    """The recorder's fingerprint and its approved devices in short, from
    ``cloud.status`` (nothing that it does not report)."""
    if cloud is None:
        return []
    status = CloudLinkStatus.from_result(cloud)
    lines = []
    if status.fingerprint:
        lines.append(f"Recorder fingerprint: {status.fingerprint}")
    summary = status.devices
    if summary is not None and status.phase == "linked":
        lines.append(f"Devices: {summary.text}")
        if summary.problem_text:
            lines.append(f"Warning: {summary.problem_text} {_RESET_HINT}")
        elif summary.count == 0:
            lines.append(
                "Devices: pair a browser or phone with: neurowatch cloud pair "
                "(the web portal cannot change this recorder's settings until one is)"
            )
    return lines


def cloud_status(rpc: Rpc, say: Callable[[str], None]) -> int:
    """``cloud status``: cameras, recording and the cloud's line, then the
    recorder's fingerprint and its approved devices."""
    code = headless.print_status(rpc, say)
    if code == 0:
        for line in device_status_lines(_optional_status(rpc)):
            say(line)
    return code


def _device_failure(doing: str, exc: Exception, say: Callable[[str], None]) -> int:
    say(f"{doing}: {device_error(exc)}")
    return 1


def _device_row(device: ApprovedDevice) -> list[str]:
    return [
        device.device_id,
        device.label or "—",
        kind_label(device.kind).lower(),
        role_label(device.role).lower(),
        device.user_id or "—",
        device.status_text(),
    ]


def device_table(devices: tuple[ApprovedDevice, ...]) -> list[str]:
    """Aligned lines: a header, then one line per device."""
    rows = [["ID", "LABEL", "KIND", "ROLE", "USER", "STATUS"]]
    rows += [_device_row(device) for device in devices]
    widths = [max(len(row[column]) for row in rows) for column in range(len(rows[0]))]
    return [
        "  ".join(cell.ljust(width) for cell, width in zip(row, widths, strict=True)).rstrip()
        for row in rows
    ]


def print_devices(rpc: Rpc, say: Callable[[str], None]) -> int:
    """``cloud devices``: the recorder's fingerprint and its approved devices."""
    try:
        listed = DeviceList.from_result(rpc("cloud.devices.list", {}, _DEVICES_TIMEOUT_S))
    except Exception as exc:
        return _device_failure("Cannot read the approved devices", exc, say)
    if listed.fingerprint:
        say(f"Recorder fingerprint: {listed.fingerprint}")
    if listed.problem_text:
        say(f"Warning: {listed.problem_text} {_RESET_HINT}")
    if listed.pairing:
        role = str(listed.pairing.get("role") or "")
        kind = str(listed.pairing.get("kind") or "")
        say(
            f"A pairing code is active (role {role}, {kind}); "
            "end it with: neurowatch cloud pair --cancel"
        )
    if not listed.devices:
        say("No browser or phone is approved yet; pair one with: neurowatch cloud pair")
        return 0
    for line in device_table(listed.devices):
        say(line)
    return 0


def reset_devices(rpc: Rpc, confirmed: bool, say: Callable[[str], None]) -> int:
    if not confirmed:
        say(
            "Resetting the approved device list removes every browser and phone; all of them "
            "must be paired again before the web portal can change this recorder's settings, "
            "manage its cameras or read its events and plugins. Re-run with --reset --yes "
            "to confirm."
        )
        return 2
    try:
        rpc("cloud.devices.reset", {}, _DEVICES_TIMEOUT_S)
    except Exception as exc:
        return _device_failure("Cannot reset the approved device list", exc, say)
    say(
        "Approved devices: the list was reset; pair browsers and phones again with: "
        "neurowatch cloud pair"
    )
    return 0


def pair(
    rpc: Rpc,
    say: Callable[[str], None],
    *,
    role: str | None = None,
    kind: str = "browser",
    cancel: bool = False,
) -> int:
    """``cloud pair``: a one-time pairing code with its QR code, or ``--cancel``."""
    if cancel:
        try:
            rpc("cloud.devices.pair_cancel", {}, _DEVICES_TIMEOUT_S)
        except Exception as exc:
            return _device_failure("Cannot cancel the pairing code", exc, say)
        say("Pairing code cancelled")
        return 0
    params: dict[str, Any] = {"kind": kind}
    if role:
        params["role"] = role
    try:
        result = rpc("cloud.devices.pair_code", params, _DEVICES_TIMEOUT_S)
    except Exception as exc:
        return _device_failure("Cannot create a pairing code", exc, say)
    code = PairingCode.from_result(result)
    if code is None:
        say("Cannot create a pairing code: the recorder's answer has no code")
        return 1
    if code.terminal:
        say(
            "Scan this QR code with the phone, or open the pairing link on the browser to "
            "approve:\n" + code.terminal.rstrip("\n")
        )
    say(f"Pairing code: {code.code}")
    if code.url:
        say(f"Pairing link: {code.url}")
    if code.fingerprint:
        say(f"Recorder fingerprint: {code.fingerprint} (the web portal must show the same)")
    say(f"Role: {code.role} · Device: {code.kind}")
    say(f"{code.expiry_text}; end it sooner with: neurowatch cloud pair --cancel")
    return 0


def revoke(rpc: Rpc, device_id: str, say: Callable[[str], None]) -> int:
    try:
        result = rpc("cloud.devices.revoke", {"device_id": device_id}, _DEVICES_TIMEOUT_S)
    except Exception as exc:
        return _device_failure(f"Cannot remove device {device_id}", exc, say)
    if isinstance(result, dict) and result.get("result") == "no_change":
        say(f"Device {device_id} was already removed")
    else:
        say(f"Device {device_id} removed from the approved devices")
    return 0


def set_role(rpc: Rpc, device_id: str, role: str, say: Callable[[str], None]) -> int:
    params = {"device_id": device_id, "role": role}
    try:
        result = rpc("cloud.devices.set_role", params, _DEVICES_TIMEOUT_S)
    except Exception as exc:
        return _device_failure(f"Cannot change the role of device {device_id}", exc, say)
    if isinstance(result, dict) and result.get("result") == "no_change":
        say(f"Device {device_id} already has the role {role}")
    else:
        say(f"Device {device_id} now has the role {role}")
    return 0


# ---------------------------------------------------------------------------
# Called by neurowatch.headless
# ---------------------------------------------------------------------------


def status_line(rpc: Rpc) -> str:
    return cloud_line(_optional_status(rpc))


def add_monitor_arguments(parser: argparse.ArgumentParser) -> None:
    parser.add_argument(
        "--link",
        metavar="CODE",
        nargs="?",
        const="",
        help=(
            "link to NeuroWatch Cloud first; without a code (or with -) it is read from "
            f"{CODE_ENV}, a prompt or standard input"
        ),
    )
    parser.add_argument("--name", help="node name shown in the web portal (with --link)")


def before_monitor(args: argparse.Namespace, rpc: Rpc, say: Callable[[str], None]) -> int | None:
    if args.name and args.link is None:
        say("--name needs --link")
        return 2
    if args.link is not None:
        result = link(rpc, resolve_code(args.link, say), args.name or default_name(), say)
        # Bad input stops at once; a cloud failure must not stop local
        # capture and recording, so the node keeps running unlinked.
        if result == 2:
            return result
    return None


def add_commands(subparsers: Any) -> None:
    cloud = subparsers.add_parser(
        "cloud", help="NeuroWatch Cloud: status, link, unlink, approved browsers and phones"
    )
    actions = cloud.add_subparsers(dest="cloud_command", required=True)
    actions.add_parser(
        "status",
        help="print camera, recording and cloud status once, with the recorder fingerprint "
        "and approved devices",
    )
    join = actions.add_parser("link", help="link to NeuroWatch Cloud with an enrollment code")
    join.add_argument(
        "code",
        nargs="?",
        help=(
            "a one-time enrollment code from the Recorders page of NeuroWatch Cloud; "
            f"leave it out (or give -) to read it from {CODE_ENV}, a prompt or standard "
            "input, which keeps it out of the process list"
        ),
    )
    join.add_argument("--name", help="node name shown in the web portal (default: host name)")
    leave = actions.add_parser("unlink", help="unlink from NeuroWatch Cloud")
    leave.add_argument("--yes", action="store_true", help="confirm unlinking")
    pairing = actions.add_parser(
        "pair",
        help="approve a browser or phone: print a one-time pairing code and its QR code",
    )
    pairing.add_argument(
        "--role",
        choices=DEVICE_ROLES,
        help="the new device's role (default: owner while there is none, else viewer)",
    )
    pairing.add_argument(
        "--kind", choices=PAIRING_KINDS, default="browser", help="the device (default: browser)"
    )
    pairing.add_argument("--cancel", action="store_true", help="end the active pairing code")
    listing = actions.add_parser(
        "devices", help="list the approved browsers and phones, or reset the list"
    )
    listing.add_argument(
        "--reset",
        action="store_true",
        help="remove every browser and phone (all must be paired again); needs --yes",
    )
    listing.add_argument("--yes", action="store_true", help="confirm --reset")
    removal = actions.add_parser("revoke", help="remove an approved browser or phone")
    removal.add_argument(
        "device_id", help="the device's ID, as listed by: neurowatch cloud devices"
    )
    roles = actions.add_parser("set-role", help="change an approved browser's or phone's role")
    roles.add_argument("device_id", help="the device's ID, as listed by: neurowatch cloud devices")
    roles.add_argument("role", choices=DEVICE_ROLES, help="the new role")


def run_command(args: argparse.Namespace, rpc: Rpc, say: Callable[[str], None]) -> int | None:
    if args.command != "cloud":
        return None
    command = args.cloud_command
    if command == "status":
        return cloud_status(rpc, say)
    if command == "link":
        return link(rpc, resolve_code(args.code, say), args.name or default_name(), say)
    if command == "pair":
        if args.cancel and args.role:
            say("--cancel takes no --role")
            return 2
        return pair(rpc, say, role=args.role, kind=args.kind, cancel=args.cancel)
    if command == "devices":
        if args.yes and not args.reset:
            say("--yes only confirms --reset")
            return 2
        if args.reset:
            return reset_devices(rpc, bool(args.yes), say)
        return print_devices(rpc, say)
    if command == "revoke":
        return revoke(rpc, args.device_id, say)
    if command == "set-role":
        return set_role(rpc, args.device_id, args.role, say)
    return unlink(rpc, bool(args.yes), say)
