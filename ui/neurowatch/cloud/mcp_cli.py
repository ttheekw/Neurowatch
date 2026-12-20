"""``neurowatch mcp``: the local assistant server and its setup.

Called by ``neurowatch.headless``:

- ``neurowatch mcp`` (or ``mcp serve``): the server, MCP over standard input
  and output, for an AI app on this computer to start. Off until a local
  administrator turns it on; while off it writes nothing to standard
  output, says why on standard error and exits with status 1.
- ``neurowatch mcp enable [--access view|manage] [--pictures] [--camera ID]
  [--days N] [--renew] [--name NAME]``: turn it on (approves a limited
  assistant device on the recorder).
- ``neurowatch mcp disable``: turn it off and remove that device.
- ``neurowatch mcp status``: whether it is on, what it may ask for, and
  what the recorder says.
- ``neurowatch mcp policy [--access ...] [--pictures | --no-pictures]
  [--camera ID ... | --all-cameras]``: show or change what it may ask for.

This module must not import Qt.
"""

from __future__ import annotations

import argparse
import sys
from collections.abc import Callable
from typing import IO, Any

from neurowatch.cloud.local_assistant import (
    ACCESS_LEVELS,
    MAX_DAYS,
    AssistantError,
    AssistantPolicy,
    AssistantStore,
    Rpc,
    disable,
    enable,
    expiry_text,
    read_status,
    set_policy,
)

#: The ``mcp`` subcommands that set it up (the rest is the server).
SETUP_COMMANDS = ("enable", "disable", "status", "policy")


def _policy_options(parser: argparse.ArgumentParser) -> None:
    parser.add_argument(
        "--access",
        choices=ACCESS_LEVELS,
        help=(
            "view: cameras, events and alert rules; manage: also rename cameras, change "
            "their recording, search for and add cameras, and change alert rules"
        ),
    )
    parser.add_argument(
        "--pictures",
        action=argparse.BooleanOptionalAction,
        default=None,
        help="whether it may see event pictures and camera snapshots (default: no)",
    )
    cameras = parser.add_mutually_exclusive_group()
    cameras.add_argument(
        "--camera",
        action="append",
        metavar="ID",
        help=(
            "only this camera (repeat for more; camera search and alert rules then stay "
            "unavailable)"
        ),
    )
    cameras.add_argument("--all-cameras", action="store_true", help="every camera (default)")


def add_commands(subparsers: Any) -> None:
    mcp = subparsers.add_parser(
        "mcp",
        help=(
            "the local assistant server for AI apps on this computer (MCP over standard input "
            "and output); enable, disable, status, policy"
        ),
        description=(
            "Without a subcommand: serve MCP over standard input and output, for an AI app on "
            "this computer to start. It is off until a local administrator turns it on with "
            "'neurowatch mcp enable'; the recorder checks every request against the policy "
            "chosen there."
        ),
    )
    actions = mcp.add_subparsers(dest="mcp_command")
    actions.add_parser("serve", help="serve MCP over standard input and output (the default)")
    actions.add_parser("status", help="whether it is on, and what it may ask for")
    on = actions.add_parser(
        "enable", help="turn it on: approve a limited assistant device on this recorder"
    )
    _policy_options(on)
    on.add_argument(
        "--days",
        type=int,
        default=MAX_DAYS,
        help=f"how long the approval lasts, 1 to {MAX_DAYS} days (default {MAX_DAYS})",
    )
    on.add_argument(
        "--renew",
        action="store_true",
        help="replace the approved device with a new one (a new approval period)",
    )
    on.add_argument(
        "--name",
        help="the assistant's name in the device list and audit log (a new name approves "
        "a new device)",
    )
    actions.add_parser("disable", help="turn it off and remove its device from the recorder")
    policy = actions.add_parser("policy", help="show or change what it may ask for")
    _policy_options(policy)


def _wanted_policy(args: argparse.Namespace, current: AssistantPolicy) -> AssistantPolicy | None:
    """The policy the options ask for, or ``None`` when they change nothing."""
    if args.access is None and args.pictures is None and not args.camera and not args.all_cameras:
        return None
    return current.with_changes(
        access=args.access,
        pictures=args.pictures,
        camera_ids=args.camera,
        all_cameras=args.all_cameras,
    )


def _current_policy(rpc: Rpc, store: AssistantStore) -> AssistantPolicy:
    """The recorder's policy for the assistant when it can be read (it may
    have been changed elsewhere), else the one kept here: what the options
    change."""
    return read_status(rpc, store).policy


def print_status(rpc: Rpc, store: AssistantStore, say: Callable[[str], None]) -> int:
    for line in read_status(rpc, store).lines():
        say(line)
    return 0


def _enable(
    args: argparse.Namespace, rpc: Rpc, store: AssistantStore, say: Callable[[str], None]
) -> int:
    try:
        policy = _wanted_policy(args, _current_policy(rpc, store))
        state = enable(
            rpc,
            store,
            policy=policy,
            days=args.days,
            renew=args.renew,
            label=args.name,
        )
    except AssistantError as exc:
        say(f"Local assistant server: not turned on: {exc}")
        return 1
    until = expiry_text(state.expires_at)
    say(
        "Local assistant server: on"
        + (f", approved until {until}" if until else "")
        + f" (device {state.device_id})"
    )
    say(f"May ask for: {state.policy.describe()}")
    say("In the AI app, add a local (stdio) MCP server with the command: neurowatch mcp")
    return 0


def _disable(rpc: Rpc, store: AssistantStore, say: Callable[[str], None]) -> int:
    try:
        disable(rpc, store)
    except AssistantError as exc:
        say(f"Local assistant server: off. {exc}")
        return 1
    say("Local assistant server: off; its device was removed from the recorder")
    return 0


def _policy(
    args: argparse.Namespace, rpc: Rpc, store: AssistantStore, say: Callable[[str], None]
) -> int:
    try:
        current = _current_policy(rpc, store)
        policy = _wanted_policy(args, current)
        if policy is None:
            say(f"May ask for: {current.describe()}")
            return 0
        state = set_policy(rpc, store, policy)
    except AssistantError as exc:
        say(f"Local assistant policy: not changed: {exc}")
        return 1
    where = "" if state.enabled else " (used when it is turned on)"
    say(f"May ask for: {state.policy.describe()}{where}")
    return 0


def run_command(
    args: argparse.Namespace,
    rpc: Rpc,
    say: Callable[[str], None],
    *,
    store: AssistantStore | None = None,
    stdin: IO[bytes] | None = None,
    stdout: IO[bytes] | None = None,
    stderr: IO[str] | None = None,
) -> int | None:
    """Run ``neurowatch mcp ...``; ``None`` for another command."""
    if args.command != "mcp":
        return None
    store = store or AssistantStore()
    command = args.mcp_command
    if command in (None, "serve"):
        from neurowatch.cloud import mcp_server

        return mcp_server.run(
            rpc,
            store,
            stdin=stdin,
            stdout=stdout,
            stderr=stderr if stderr is not None else sys.stderr,
        )
    if command == "status":
        return print_status(rpc, store, say)
    if command == "enable":
        return _enable(args, rpc, store, say)
    if command == "disable":
        return _disable(rpc, store, say)
    return _policy(args, rpc, store, say)
