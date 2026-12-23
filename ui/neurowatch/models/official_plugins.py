"""NeuroWatch's own plugins (Motion and Detect) on the Plugins page: what
``plugins.official.list``, ``plugins.official.job`` and
``plugins.official.check_update`` say, as the words and buttons of one card
per plugin (a full card, or one line of the compact row). No Qt here.

The recorder runs one job at a time (Install, Update, Uninstall or Enable);
a client starts one with ``plugins.official.run`` and reads it until its step
is ``done``, ``failed`` or ``cancelled``. The recorder's messages are already
plain words: they are shown as they are, with a fallback per error code for
a message that is missing.
"""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any

#: Steps after which a job has ended.
FINISHED_STEPS = frozenset({"done", "failed", "cancelled"})

#: Each step, in plain words.
STEP_TEXT = {
    "resolving": "Finding the latest release",
    "downloading": "Downloading",
    "verifying": "Checking the download against its signed checksum",
    "installing": "Installing",
    "removing": "Removing",
    "starting": "Starting the plugin",
    "adding": "Adding it to this recorder",
    "checking": "Checking the plugin",
    "approving": "Approving it",
    "done": "Done",
    "failed": "Failed",
    "cancelled": "Cancelled",
}

#: The steps a cancel stops, per action. Uninstall's only step removes the
#: copy and is not stopped; Install and Update start what they installed and
#: are not stopped once installing began.
CANCELLABLE_STEPS = {
    "install": frozenset({"resolving", "downloading", "verifying"}),
    "update": frozenset({"resolving", "downloading", "verifying"}),
    "enable": frozenset({"starting", "adding", "checking", "approving"}),
    "uninstall": frozenset(),
}

#: The step a job of each action starts with (as the recorder's ``first_step``).
FIRST_STEP = {
    "install": "resolving",
    "update": "resolving",
    "uninstall": "removing",
    "enable": "starting",
}

#: What each action does now ("Installing NeuroWatch Motion").
ACTION_VERB = {
    "install": "Installing",
    "update": "Updating",
    "uninstall": "Uninstalling",
    "enable": "Enabling",
}

#: Error codes whose job is not worth starting again as it was.
NOT_RETRIED = frozenset(
    {
        "already_installed",
        "not_managed",
        "up_to_date",
        "unsupported_platform",
        "added_elsewhere",
        "not_installed",
        "cancelled",
        "invalid_action",
        "not_available",
    }
)

#: Fallback words per error code, for a failure that came without a message.
ERROR_TEXT = {
    "offline": (
        "NeuroWatch could not reach GitHub. Check this computer's internet connection "
        "(and its proxy, if it uses one), then try again."
    ),
    "download_failed": "The download did not complete. Try again.",
    "too_large": "The release file is larger than NeuroWatch accepts; nothing was installed.",
    "verify_failed": "The download did not match its signed checksum; nothing was installed.",
    "identity_mismatch": (
        "The release was not signed by the plugin's own release process; nothing was installed."
    ),
    "disk_full": "There is not enough free disk space. Free some space, then try again.",
    "install_failed": "Installing did not work.",
    "already_installed": "It is already installed on this computer; choose Enable.",
    "not_managed": "It was installed outside NeuroWatch; update or remove it the same way.",
    "up_to_date": "It is up to date.",
    "blocked_by_windows": "Windows did not allow its installer to run.",
    "unsupported_platform": "It is not published for this computer.",
    "no_user_services": (
        "This computer has no user service manager to run it; start it yourself, then try again."
    ),
    "not_installed": "It is not installed on this computer.",
    "did_not_start": "The plugin did not start.",
    "added_elsewhere": "It is already added to this recorder at another address.",
    "add_failed": "It could not be added to this recorder.",
    "approve_failed": "It could not be approved.",
    "save_failed": "The recorder's settings could not be saved.",
    "credential_not_removed": "It was removed, but a stored credential was left behind.",
    "busy": "NeuroWatch is already working on a plugin; wait for it to finish.",
    "not_found": "The recorder no longer knows this job.",
    "not_available": "This recorder cannot install plugins.",
    "invalid_action": "The recorder does not know this action.",
    "cancelled": "Cancelled.",
    "stopped": "This stopped unexpectedly; try again.",
}
GENERIC_ERROR = "Something went wrong. Try again."

#: Where an installed copy is or came from.
SOURCE_TEXT = {
    "linux_package": "Installed by its Linux package",
    "windows_installer": "In the Windows install folder",
    "recorder_managed": "Installed by NeuroWatch",
}

#: Where an installed copy is or came from, in a few words (the compact row).
SOURCE_BRIEF = {
    "linux_package": "Linux package",
    "windows_installer": "Windows install folder",
    "recorder_managed": "Installed by NeuroWatch",
}

#: Each state as a short status.
STATE_TEXT = {
    "not_installed": "Not installed",
    "installed": "Installed",
    "added_pending": "Waiting for approval",
    "approved": "On",
    "other_computer": "On another computer",
}


def _text(value: object) -> str:
    return value if isinstance(value, str) else ""


def _optional_text(value: object) -> str | None:
    return value if isinstance(value, str) and value else None


def _count(value: object) -> int | None:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    return max(0, int(value))


def error_text(code: str, message: str) -> str:
    """The recorder's own words, else the fallback for ``code``."""
    message = message.strip()
    if message:
        return message if message.endswith((".", "!", "?")) else f"{message}."
    return ERROR_TEXT.get(code, GENERIC_ERROR)


def size_text(count: int) -> str:
    """Bytes as ``"12.3 MB"`` (decimal units, as file managers show them)."""
    if count >= 1_000_000_000:
        return f"{count / 1_000_000_000:.1f} GB"
    if count >= 1_000_000:
        return f"{count / 1_000_000:.1f} MB"
    if count >= 1_000:
        return f"{count / 1_000:.0f} kB"
    return f"{count} bytes"


@dataclass(frozen=True)
class JobProgress:
    """One ``plugins.official.job`` answer."""

    job: str
    plugin: str
    action: str
    step: str
    version: str | None = None
    done_bytes: int | None = None
    total_bytes: int | None = None
    server_id: str | None = None
    approved: bool | None = None
    reason: str | None = None
    error_code: str = ""
    error_message: str = ""

    @classmethod
    def from_dict(cls, raw: object) -> JobProgress | None:
        if not isinstance(raw, dict):
            return None
        step = _text(raw.get("step"))
        if not step:
            return None
        progress = raw.get("progress")
        if not isinstance(progress, dict):
            progress = {}
        error = raw.get("error")
        if not isinstance(error, dict):
            error = {}
        approved = raw.get("approved")
        return cls(
            job=_text(raw.get("job")),
            plugin=_text(raw.get("plugin")),
            action=_text(raw.get("action")),
            step=step,
            version=_optional_text(raw.get("version")),
            done_bytes=_count(progress.get("done")),
            total_bytes=_count(progress.get("total")),
            server_id=_optional_text(raw.get("server_id")),
            approved=approved if isinstance(approved, bool) else None,
            reason=_optional_text(raw.get("reason")),
            error_code=_text(error.get("code")),
            error_message=_text(error.get("message")),
        )

    @classmethod
    def starting(cls, plugin: str, action: str) -> JobProgress:
        """A job asked for and not read yet: its first step."""
        return cls(job="", plugin=plugin, action=action, step=FIRST_STEP.get(action, "starting"))

    @classmethod
    def refused(cls, plugin: str, action: str, code: str, message: str) -> JobProgress:
        """A job the recorder did not start (or that could not be read)."""
        return cls(
            job="",
            plugin=plugin,
            action=action,
            step="failed",
            error_code=code,
            error_message=message,
        )

    @property
    def finished(self) -> bool:
        return self.step in FINISHED_STEPS

    @property
    def running(self) -> bool:
        return not self.finished

    @property
    def cancellable(self) -> bool:
        """A cancel now stops it (see ``CANCELLABLE_STEPS``)."""
        return self.running and self.step in CANCELLABLE_STEPS.get(self.action, frozenset())

    @property
    def percent(self) -> int | None:
        """How much of the download arrived, when its size is known."""
        if self.step != "downloading" or not self.total_bytes or self.done_bytes is None:
            return None
        return max(0, min(100, self.done_bytes * 100 // self.total_bytes))

    def progress_text(self, name: str) -> str:
        """``"Installing NeuroWatch Motion 0.3.0: Downloading 4.2 MB of 10.0 MB (42%)"``."""
        verb = ACTION_VERB.get(self.action, "Working on")
        version = f" {self.version}" if self.version and self.action != "uninstall" else ""
        step = STEP_TEXT.get(self.step, self.step.replace("_", " ").capitalize() or "Working")
        if self.step == "downloading" and self.done_bytes is not None:
            if self.total_bytes:
                step += (
                    f" {size_text(self.done_bytes)} of {size_text(self.total_bytes)}"
                    f" ({self.percent}%)"
                )
            else:
                step += f" {size_text(self.done_bytes)}"
        return f"{verb} {name}{version}: {step}…"

    def error_text(self) -> str:
        return error_text(self.error_code, self.error_message)


@dataclass(frozen=True)
class InstalledCopy:
    source: str
    path: str
    version: str | None = None


@dataclass(frozen=True)
class ManagedCopy:
    """The copy NeuroWatch installed."""

    version: str
    path: str
    changed: bool = False


@dataclass(frozen=True)
class OfficialPlugin:
    """One ``plugins.official.list`` entry."""

    id: str
    name: str
    summary: str = ""
    supported: bool = True
    unsupported_reason: str | None = None
    installed: InstalledCopy | None = None
    running: bool = False
    server_id: str | None = None
    state: str = "not_installed"
    job: JobProgress | None = None
    managed: ManagedCopy | None = None
    notice: str | None = None
    latest: str | None = None
    update_available: bool | None = None

    @classmethod
    def from_dict(cls, raw: object) -> OfficialPlugin | None:
        if not isinstance(raw, dict):
            return None
        ident = _text(raw.get("id"))
        if not ident:
            return None
        installed_raw = raw.get("installed")
        installed = (
            InstalledCopy(
                source=_text(installed_raw.get("source")),
                path=_text(installed_raw.get("path")),
                version=_optional_text(installed_raw.get("version")),
            )
            if isinstance(installed_raw, dict)
            else None
        )
        managed_raw = raw.get("managed")
        managed = (
            ManagedCopy(
                version=_text(managed_raw.get("version")),
                path=_text(managed_raw.get("path")),
                changed=managed_raw.get("changed") is True,
            )
            if isinstance(managed_raw, dict)
            else None
        )
        update = raw.get("update_available")
        return cls(
            id=ident,
            name=_text(raw.get("name")) or ident,
            summary=_text(raw.get("summary")),
            supported=raw.get("supported") is not False,
            unsupported_reason=_optional_text(raw.get("unsupported_reason")),
            installed=installed,
            running=raw.get("running") is True,
            server_id=_optional_text(raw.get("server_id")),
            state=_text(raw.get("state")) or "not_installed",
            job=JobProgress.from_dict(raw.get("job")),
            managed=managed,
            notice=_optional_text(raw.get("notice")),
            latest=_optional_text(raw.get("latest")),
            update_available=update if isinstance(update, bool) else None,
        )

    @property
    def version(self) -> str | None:
        """The installed copy's version, when known."""
        if self.managed is not None and self.managed.version:
            return self.managed.version
        return self.installed.version if self.installed is not None else None


def parse_list(raw: object) -> list[OfficialPlugin]:
    """``plugins.official.list``'s plugins; nothing for an unexpected answer."""
    entries = raw.get("plugins") if isinstance(raw, dict) else None
    if not isinstance(entries, list):
        return []
    plugins = [OfficialPlugin.from_dict(entry) for entry in entries]
    return [plugin for plugin in plugins if plugin is not None]


@dataclass(frozen=True)
class UpdateCheck:
    """One ``plugins.official.check_update`` answer."""

    latest: str
    installed: str | None = None
    newer: bool = False

    @classmethod
    def from_dict(cls, raw: object) -> UpdateCheck | None:
        if not isinstance(raw, dict) or not _text(raw.get("latest")):
            return None
        return cls(
            latest=_text(raw.get("latest")),
            installed=_optional_text(raw.get("installed")),
            newer=raw.get("newer") is True,
        )


@dataclass(frozen=True)
class CardAction:
    """A button: ``key`` is the recorder's action (``install``, ``enable``,
    ``update``, ``uninstall``), or ``check_update`` or ``cancel``."""

    key: str
    text: str
    variant: str = "secondary"


INSTALL = CardAction("install", "Install and Enable", "primary")
ENABLE = CardAction("enable", "Enable", "primary")
CHECK = CardAction("check_update", "Check for Update")
UNINSTALL = CardAction("uninstall", "Uninstall…", "ghost")
CANCEL = CardAction("cancel", "Cancel")
#: The recorder's actions a ``CardAction.key`` may name.
JOB_ACTIONS = frozenset({"install", "enable", "update", "uninstall"})


@dataclass(frozen=True)
class OfficialPluginCard:
    """What one plugin's card shows."""

    plugin: str
    title: str
    #: The plugin's state (``not_installed``, ``installed``, ``added_pending``,
    #: ``approved``, ``other_computer``); ``status`` says it in words.
    state: str
    status: str
    detail: str
    #: The copy in a few words for the compact row ("Version 0.3.0 ·
    #: Installed by NeuroWatch"): empty when there is nothing to say.
    brief: str = ""
    #: A warning (two copies installed, a changed program): empty when none.
    note: str = ""
    #: The outcome of the plugin's last job or update check: empty when none.
    outcome: str = ""
    #: ``success``, ``info`` or ``warning``.
    outcome_tone: str = "info"
    error: str = ""
    #: The running job, in words: empty when none runs.
    progress: str = ""
    #: The download's percentage, when known (else a busy bar while running).
    percent: int | None = None
    busy: bool = False
    actions: tuple[CardAction, ...] = ()
    #: Nothing for the administrator to do: approved, added from another
    #: computer, or not available here and not added.
    settled: bool = False


def _detail(plugin: OfficialPlugin) -> str:
    version = plugin.version
    copy = ""
    if plugin.installed is not None:
        copy = SOURCE_TEXT.get(plugin.installed.source, "Installed")
    elif plugin.managed is not None:
        copy = SOURCE_TEXT["recorder_managed"]
    elif plugin.running:
        copy = "Running on this computer"
    if copy and version:
        copy += f" (version {version})"
    upkeep = ""
    # A copy in the Windows install folder that NeuroWatch did not install
    # (or that changed since) is never approved automatically: that folder is
    # the user's own, so only NeuroWatch's receipt vouches for its program.
    approve_yourself = False
    if plugin.managed is None and plugin.installed is not None:
        if plugin.installed.source == "linux_package":
            upkeep = " Updates come from your package manager."
        elif plugin.installed.source == "windows_installer":
            upkeep = " Update it with its own installer."
            approve_yourself = True
    if plugin.state == "not_installed":
        return plugin.summary
    if plugin.state == "installed":
        lead = f"{copy}. " if copy else ""
        if approve_yourself:
            return (
                f"{lead}Enable adds it to this recorder. NeuroWatch cannot confirm this is "
                "the copy it installed, so approve it yourself on its page if you trust "
                f"it.{upkeep}"
            )
        return (
            f"{lead}Enable adds it to this recorder and approves it once its checks pass.{upkeep}"
        )
    if plugin.state == "added_pending":
        if approve_yourself:
            return (
                "Added to this recorder and waiting for approval. NeuroWatch cannot "
                "confirm this is the copy it installed, so approve it yourself on its page "
                f"if you trust it.{upkeep}"
            )
        return (
            "Added to this recorder and waiting for approval. Enable checks it and "
            f"approves it.{upkeep}"
        )
    if plugin.state == "approved":
        lead = f" {copy}." if copy else ""
        return f"Added and approved.{lead}{upkeep}"
    if plugin.state == "other_computer":
        return (
            "Added from another computer. One-click setup looks after a copy on this "
            "computer only; this one is managed where it runs."
        )
    return plugin.summary


def _brief(plugin: OfficialPlugin) -> str:
    """The copy's version and installation label, for the compact row."""
    if plugin.state == "other_computer":
        return "Managed on another computer"
    parts: list[str] = []
    if plugin.version:
        parts.append(f"Version {plugin.version}")
    if plugin.installed is not None and plugin.installed.source in SOURCE_BRIEF:
        parts.append(SOURCE_BRIEF[plugin.installed.source])
    elif plugin.managed is not None:
        parts.append(SOURCE_BRIEF["recorder_managed"])
    return " · ".join(parts)


def _outcome(plugin: OfficialPlugin, job: JobProgress) -> tuple[str, str]:
    """A finished job's outcome and its tone (empty for a failure: see error)."""
    if job.step == "cancelled":
        return "Cancelled.", "info"
    if job.step != "done":
        return "", "info"
    if job.action == "uninstall":
        return f"{plugin.name} was uninstalled.", "success"
    if job.approved is False:
        reason = f" {error_text('', job.reason)}" if job.reason else ""
        return (
            f"Added, but not approved automatically.{reason} Review it on its page "
            "and approve it if you trust it.",
            "warning",
        )
    version = f" {job.version}" if job.version else ""
    if job.action == "update":
        return f"Updated to{version or ' the latest version'}; it is on.", "success"
    return f"{plugin.name}{version} is on.", "success"


def _approved_since(plugin: OfficialPlugin, job: JobProgress) -> bool:
    """The job ended without the approval, and the plugin has it now (an
    administrator reviewed it): what the job said is out of date."""
    return plugin.state == "approved" and (
        (job.step == "done" and job.approved is False)
        or (job.step == "failed" and job.error_code == "approve_failed")
    )


def card_for(
    plugin: OfficialPlugin,
    *,
    job: JobProgress | None = None,
    check: UpdateCheck | None = None,
    check_error: str = "",
    cancelling: bool = False,
) -> OfficialPluginCard:
    """One plugin's card. ``job``: a fresher view of its job than the list's
    (the one being followed); ``check``/``check_error``: the last update check
    from this page; ``cancelling``: a cancel was asked for."""
    job = job if job is not None else plugin.job
    if job is not None and _approved_since(plugin, job):
        job = None
    status = STATE_TEXT.get(plugin.state, "")
    if not plugin.supported and plugin.state in ("not_installed", "installed"):
        status = "Not available here"
    title = plugin.name
    detail = _detail(plugin)
    brief = _brief(plugin)
    if not plugin.supported:
        detail = plugin.unsupported_reason or "Not available for this computer."
        if not detail.endswith("."):
            detail += "."
    notes: list[str] = []
    if plugin.notice:
        notes.append(error_text("", plugin.notice))
    if plugin.managed is not None and plugin.managed.changed:
        notes.append(
            "Its program changed since NeuroWatch installed it, so NeuroWatch does not "
            "approve it automatically. Reinstall it to repair it."
        )
    settled = plugin.state in ("approved", "other_computer") or (
        not plugin.supported and plugin.state in ("not_installed", "installed")
    )

    if job is not None and job.running:
        cancel = CardAction("cancel", "Cancelling…") if cancelling else CANCEL
        return OfficialPluginCard(
            plugin=plugin.id,
            title=title,
            state=plugin.state,
            status=status,
            detail=detail,
            brief=brief,
            note=" ".join(notes),
            progress=job.progress_text(plugin.name),
            percent=job.percent,
            busy=True,
            actions=(cancel,) if job.cancellable or cancelling else (),
            settled=False,
        )

    outcome, tone, error = "", "info", ""
    retry: CardAction | None = None
    if job is not None and job.step == "failed":
        error = job.error_text()
        if job.action in JOB_ACTIONS and job.error_code not in NOT_RETRIED:
            retry = CardAction(job.action, "Retry", "primary")
    elif job is not None:
        outcome, tone = _outcome(plugin, job)

    latest = plugin.latest or (check.latest if check is not None else None)
    newer = plugin.update_available is True or (check is not None and check.newer)
    if check_error:
        error = f"Could not check for an update: {error_text('', check_error)}"
    elif newer and latest:
        outcome, tone = f"Version {latest} is available.", "info"
    elif check is not None:
        outcome, tone = f"Up to date: {check.latest} is the latest release.", "success"

    actions: list[CardAction] = []
    if plugin.supported and plugin.state != "other_computer":
        if plugin.state == "not_installed" and plugin.managed is None:
            actions.append(INSTALL)
        elif plugin.state in ("not_installed", "installed", "added_pending"):
            actions.append(ENABLE)
        if plugin.managed is not None:
            if plugin.managed.changed:
                actions.append(CardAction("install", "Reinstall"))
            if newer and latest:
                variant = "primary" if plugin.state == "approved" else "secondary"
                actions.append(CardAction("update", f"Update to {latest}", variant))
            else:
                actions.append(CHECK)
            actions.append(UNINSTALL)
    if retry is not None:
        # Retry stands in for the button of the same action.
        actions = [retry, *(a for a in actions if a.key != retry.key)]
    return OfficialPluginCard(
        plugin=plugin.id,
        title=title,
        state=plugin.state,
        status=status,
        detail=detail,
        brief=brief,
        note=" ".join(notes),
        outcome=outcome,
        outcome_tone=tone,
        error=error,
        actions=tuple(actions),
        settled=settled and not error,
    )


def needs_attention(cards: list[OfficialPluginCard]) -> bool:
    """Some card asks for something (not approved, a job runs, an error)."""
    return any(not card.settled or card.busy or card.error for card in cards)


def uninstall_question(plugin: OfficialPlugin) -> tuple[str, str]:
    """The Uninstall confirmation's title and text."""
    package = plugin.installed is not None and plugin.installed.source == "linux_package"
    if plugin.notice or package:
        return (
            f"Uninstall {plugin.name}",
            f"Remove NeuroWatch's copy of {plugin.name} from this computer? The copy "
            "installed by its Linux package stays, and this recorder keeps using it.",
        )
    return (
        f"Uninstall {plugin.name}",
        f"Remove {plugin.name} from this computer? It is removed from this recorder too, "
        "with its settings for each camera. Events already recorded stay.",
    )


def rpc_error(error: BaseException) -> tuple[str, str]:
    """``(code, message)`` of a failed recorder call: the official methods put
    their code in the error's ``data.code``."""
    data: Any = getattr(error, "data", None)
    code = data.get("code") if isinstance(data, dict) else None
    message = getattr(error, "message", None)
    return (
        code if isinstance(code, str) else "",
        message if isinstance(message, str) and message else str(error),
    )


def unknown_method(error: BaseException) -> bool:
    """The recorder is older and has no ``plugins.official.*`` methods."""
    return bool(getattr(error, "code", None) == -32601)
