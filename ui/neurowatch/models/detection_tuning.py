"""Detection tuning: one camera's recent events of one object kind, with
their score, box size and box shape, sorted and previewed against limits, so
a user can see which values would remove false alarms without losing real
objects.

Read-only: nothing here changes a detector's settings. The limits mirror
NeuroWatch Detect's per-kind settings, compared as the detector compares
them:

- **score**: the event's ``score``, the highest score the plugin gave the
  object while the event lasted (``Confidence (%)``: a sighting scored below
  it is ignored, so an event whose best score is below it would not start);
- **size**: the box's area as a percent of the picture, ``width × height``
  of its ``bbox`` (fractions of the picture) × 100 (``Smallest`` /
  ``Largest (% of picture)``);
- **shape**: ``width ÷ height`` of the same fractions (``Narrowest`` /
  ``Widest (width ÷ height)``).

The box is the object's box in the event's saved picture (the recorder
matches it to the picture when it saves one), else the last box the plugin
sent. No Qt: the desktop dialog and tests use it.
"""

from __future__ import annotations

import math
from collections.abc import Collection, Iterable, Sequence
from dataclasses import dataclass

from neurowatch.models.events import Event

#: The detector's setting labels (NeuroWatch Detect's settings form).
CONFIDENCE_LABEL = "Confidence (%)"
SMALLEST_LABEL = "Smallest (% of picture)"
LARGEST_LABEL = "Largest (% of picture)"
NARROWEST_LABEL = "Narrowest (width ÷ height)"
WIDEST_LABEL = "Widest (width ÷ height)"

#: Each limit's range, as the detector accepts it; the "no limit" end first.
SCORE_RANGE = (0.0, 95.0)
SIZE_RANGE = (0.0, 100.0)
SHAPE_RANGE = (0.0, 20.0)
#: The lowest Confidence the detector accepts (below it no limit is offered).
MIN_CONFIDENCE = 10

#: Events read for one camera (the recorder lists at most 1000 at a time).
RECENT_LIMIT = 1000

#: Sort orders: (id, label).
SORTS: tuple[tuple[str, str], ...] = (
    ("newest", "Newest first"),
    ("score_low", "Lowest score first"),
    ("score_high", "Highest score first"),
    ("size_small", "Smallest box first"),
    ("size_large", "Largest box first"),
    ("shape_narrow", "Narrowest box first"),
    ("shape_wide", "Widest box first"),
)


def recent_params(camera_id: str, limit: int = RECENT_LIMIT) -> dict[str, object]:
    """``events.list`` parameters: the camera's newest object events."""
    return {"camera_ids": [camera_id], "kinds": ["object"], "limit": limit}


@dataclass(frozen=True)
class Sample:
    """One event as the helper shows it."""

    event: Event

    @property
    def score(self) -> float | None:
        """Peak score in percent (0–100), or None when the plugin sent none."""
        return None if self.event.score is None else self.event.score * 100

    @property
    def width(self) -> float | None:
        """The box's width as a percent of the picture's width."""
        return None if self.event.bbox is None else self.event.bbox[2] * 100

    @property
    def height(self) -> float | None:
        """The box's height as a percent of the picture's height."""
        return None if self.event.bbox is None else self.event.bbox[3] * 100

    @property
    def size(self) -> float | None:
        """The box's area as a percent of the picture's area."""
        bbox = self.event.bbox
        return None if bbox is None else bbox[2] * bbox[3] * 100

    @property
    def shape(self) -> float | None:
        """Width ÷ height of the box's fractions of the picture."""
        bbox = self.event.bbox
        return None if bbox is None or bbox[3] <= 0 else bbox[2] / bbox[3]

    @property
    def foot(self) -> tuple[float, float] | None:
        """Where the object stands (the middle of its box's bottom edge), as
        fractions of the picture: the point watched and ignored areas test."""
        bbox = self.event.bbox
        return None if bbox is None else (bbox[0] + bbox[2] / 2, bbox[1] + bbox[3])


def score_text(sample: Sample) -> str:
    """``87%``, or ``No score``."""
    return "No score" if sample.score is None else f"{sample.score:.0f}%"


def size_text(sample: Sample) -> str:
    """``3.4% (18 × 19%)``: the area, then width × height, in percent of the
    picture; ``No box`` without one."""
    if sample.size is None or sample.width is None or sample.height is None:
        return "No box"
    return f"{_number(sample.size)}% ({sample.width:.0f} × {sample.height:.0f}%)"


def shape_text(sample: Sample) -> str:
    """``0.95``: width ÷ height; empty without a box."""
    return "" if sample.shape is None else f"{sample.shape:.2f}"


def _number(value: float) -> str:
    """Two significant decimals below 10, one up to 100: ``0.42``, ``3.4``, ``27``."""
    if value < 1:
        return f"{value:.2f}"
    if value < 10:
        return f"{value:.1f}"
    return f"{value:.0f}"


# ── Kinds ──────────────────────────────────────────────────────────────────


@dataclass(frozen=True)
class KindChoice:
    """One object kind found in the events: the plugin and its label."""

    plugin_id: str
    detail: str
    label: str
    count: int

    @property
    def key(self) -> tuple[str, str]:
        return self.plugin_id, self.detail


def kind_key(event: Event) -> tuple[str, str] | None:
    """(plugin id, kind) of an object event a plugin named, else None."""
    if event.kind != "object":
        return None
    detail = (event.detail or "").strip()
    if not detail:
        return None
    return event.plugin_id or "", detail


def object_kinds(events: Iterable[Event]) -> list[KindChoice]:
    """The kinds among ``events``, most events first. Two plugins naming the
    same kind are told apart by the plugin's name."""
    counts: dict[tuple[str, str], int] = {}
    names: dict[str, str] = {}
    for event in events:
        key = kind_key(event)
        if key is None:
            continue
        counts[key] = counts.get(key, 0) + 1
        if event.plugin_id:
            names.setdefault(event.plugin_id, event.plugin_name or event.plugin_id)
    details: dict[str, int] = {}
    for _plugin, detail in counts:
        details[detail] = details.get(detail, 0) + 1
    choices = []
    for (plugin, detail), count in counts.items():
        label = detail
        if details[detail] > 1:
            label = f"{detail} ({names.get(plugin, plugin) or 'older event'})"
        choices.append(KindChoice(plugin, detail, label, count))
    return sorted(choices, key=lambda c: (-c.count, c.label.casefold()))


def samples_of(events: Iterable[Event], key: tuple[str, str] | None) -> list[Sample]:
    """The events of one kind, newest first."""
    chosen = [e for e in events if key is not None and kind_key(e) == key]
    chosen.sort(key=lambda e: (e.start_ms, e.id), reverse=True)
    return [Sample(e) for e in chosen]


def sort_samples(samples: Iterable[Sample], order: str) -> list[Sample]:
    """``samples`` in ``order`` (an id of :data:`SORTS`); events without the
    value sorted on go last, and ties stay newest first."""
    newest = sorted(samples, key=lambda s: (s.event.start_ms, s.event.id), reverse=True)
    field, _, direction = order.partition("_")
    if field not in ("score", "size", "shape"):
        return newest
    sign = -1.0 if direction in ("high", "large", "wide") else 1.0
    known = [s for s in newest if getattr(s, field) is not None]
    unknown = [s for s in newest if getattr(s, field) is None]
    # A stable sort: equal values stay newest first.
    known.sort(key=lambda s: sign * getattr(s, field))
    return known + unknown


# ── Previewing limits ─────────────────────────────────────────────────────


@dataclass(frozen=True)
class Limits:
    """Limits to preview, in the detector settings' units. The defaults are
    "no limit"; a limit hides an event only when the event has the value
    it compares."""

    min_score: float = 0.0
    min_size: float = 0.0
    max_size: float = 100.0
    min_shape: float = 0.0
    max_shape: float = 20.0

    def reasons(self, sample: Sample) -> tuple[str, ...]:
        """Why the limits would hide ``sample`` (the settings' labels), or
        nothing when it would be kept."""
        found: list[str] = []
        if sample.score is not None and sample.score < self.min_score:
            found.append(CONFIDENCE_LABEL)
        size = sample.size
        if size is not None:
            if size < self.min_size:
                found.append(SMALLEST_LABEL)
            if size > self.max_size:
                found.append(LARGEST_LABEL)
        shape = sample.shape
        if shape is not None:
            if shape < self.min_shape:
                found.append(NARROWEST_LABEL)
            # The detector's Widest at its top (20) is "no limit".
            if self.max_shape < SHAPE_RANGE[1] and shape > self.max_shape:
                found.append(WIDEST_LABEL)
        return tuple(found)

    def hides(self, sample: Sample) -> bool:
        return bool(self.reasons(sample))

    @property
    def any(self) -> bool:
        return self != Limits()


@dataclass(frozen=True)
class Preview:
    """What limits would do to the events shown."""

    total: int
    hidden: int
    #: Events marked as false alarms, and how many of them would be hidden.
    marked: int = 0
    marked_hidden: int = 0

    @property
    def kept(self) -> int:
        return self.total - self.hidden

    @property
    def others_hidden(self) -> int:
        """Events not marked as false alarms that would be hidden too."""
        return self.hidden - self.marked_hidden


def preview(samples: Sequence[Sample], limits: Limits, marked: Collection[int] = ()) -> Preview:
    """Count what ``limits`` would hide among ``samples``; ``marked``: ids of
    events the user marked as false alarms."""
    hidden = [s for s in samples if limits.hides(s)]
    marks = {s.event.id for s in samples} & set(marked)
    return Preview(
        total=len(samples),
        hidden=len(hidden),
        marked=len(marks),
        marked_hidden=sum(1 for s in hidden if s.event.id in marks),
    )


def preview_text(result: Preview) -> str:
    """``Keeps 41 of 52 events and hides 11.``, then what happens to the
    events marked as false alarms."""
    if not result.total:
        return "No events to preview."
    noun = "event" if result.total == 1 else "events"
    text = (
        f"Keeps all {result.total} {noun}."
        if not result.hidden
        else f"Keeps {result.kept} of {result.total} {noun} and hides {result.hidden}."
    )
    if result.marked:
        text += (
            f" Hides {result.marked_hidden} of {result.marked} marked false "
            f"alarm{'s' if result.marked != 1 else ''}"
            f" and {result.others_hidden} other event{'s' if result.others_hidden != 1 else ''}."
        )
    return text


# ── Suggestions from marked false alarms ──────────────────────────────────


@dataclass(frozen=True)
class Suggestion:
    """A limit that would hide the marked false alarms: the setting's label,
    the value, and how many other events it would hide too."""

    setting: str
    value: float
    others_hidden: int
    limits: Limits

    @property
    def text(self) -> str:
        value = f"{self.value:g}"
        if self.others_hidden:
            also = (
                f"also hides {self.others_hidden} other "
                f"event{'s' if self.others_hidden != 1 else ''}"
            )
        else:
            also = "keeps every other event shown"
        return f"{self.setting}: {value} hides them and {also}."


@dataclass(frozen=True)
class AreaSuggestion:
    """An ignore area over where the marked false alarms stood, in percent of
    the picture, and how many other events stood in it."""

    left: float
    top: float
    right: float
    bottom: float
    others_inside: int

    @property
    def text(self) -> str:
        where = (
            f"x {self.left:.0f}–{self.right:.0f}%, y {self.top:.0f}–{self.bottom:.0f}% "
            "of the picture"
        )
        if self.others_inside:
            also = (
                f"{self.others_inside} other event{'s' if self.others_inside != 1 else ''} "
                "stood there too"
            )
        else:
            also = "no other event shown stood there"
        return (
            f"Ignore area: they stood within {where} (the bottom middle of their "
            f"boxes, the point areas test); {also}."
        )


def _nice_between(
    low: float, high: float, *, include_low: bool, include_high: bool, decimals: int = 2
) -> float | None:
    """A round number between ``low`` and ``high`` (the ends included as
    asked), near the middle: whole numbers first, then up to ``decimals``
    decimals; None when there is none."""
    middle = (low + high) / 2

    def inside(value: float) -> bool:
        above = value >= low if include_low else value > low
        below = value <= high if include_high else value < high
        return above and below

    for places in range(decimals + 1):
        step = 10.0**-places
        nearest = round(round(middle / step) * step, places)
        for value in (nearest, round(nearest + step, places), round(nearest - step, places)):
            if inside(value):
                return value
    return None


def _limit_for(
    marked: Sequence[float],
    others: Sequence[float],
    *,
    hides_below: bool,
    bounds: tuple[float, float],
    decimals: int = 2,
) -> tuple[float, int] | None:
    """A limit value (within ``bounds``, with at most ``decimals``) that
    hides every ``marked`` value: in the middle of the gap to the nearest
    of ``others`` when there is one, else just past the marked values; and
    how many of ``others`` it hides too.

    ``hides_below``: a minimum (values under it are hidden); else a maximum
    (values over it are hidden)."""
    if not marked:
        return None
    low, high = bounds
    step = 10.0**-decimals
    if hides_below:
        edge = max(marked)  # the limit must be above every marked value
        kept = [v for v in others if v > edge]
        value = (
            _nice_between(edge, min(kept), include_low=False, include_high=True, decimals=decimals)
            if kept
            else None
        )
        if value is None:
            value = round(math.floor(edge / step + 1) * step, decimals)
        value = max(value, low)
        if not edge < value <= high:
            return None
        return value, sum(1 for v in others if v < value)
    edge = min(marked)  # the limit must be below every marked value
    kept = [v for v in others if v < edge]
    value = (
        _nice_between(max(kept), edge, include_low=True, include_high=False, decimals=decimals)
        if kept
        else None
    )
    if value is None:
        value = round(math.ceil(edge / step - 1) * step, decimals)
    value = min(value, high)
    if not low <= value < edge:
        return None
    return value, sum(1 for v in others if v > value)


def suggest(samples: Sequence[Sample], marked: Collection[int]) -> list[Suggestion]:
    """Limits, one setting each, that would hide every marked false alarm
    (among those with the value it compares), fewest other events hidden
    first. A limit that would hide every other event as well is left out.
    A suggestion never changes a setting."""
    chosen = [s for s in samples if s.event.id in marked]
    others = [s for s in samples if s.event.id not in marked]
    if not chosen:
        return []
    found: list[Suggestion] = []

    def values(group: Sequence[Sample], field: str) -> list[float]:
        return [v for s in group if (v := getattr(s, field)) is not None]

    score = _limit_for(
        values(chosen, "score"),
        values(others, "score"),
        hides_below=True,
        bounds=(float(MIN_CONFIDENCE), SCORE_RANGE[1]),
        decimals=0,
    )
    if score is not None:
        found.append(Suggestion(CONFIDENCE_LABEL, score[0], score[1], Limits(min_score=score[0])))
    for label, field, below, bounds, make in (
        (SMALLEST_LABEL, "size", True, SIZE_RANGE, lambda v: Limits(min_size=v)),
        (LARGEST_LABEL, "size", False, SIZE_RANGE, lambda v: Limits(max_size=v)),
        (NARROWEST_LABEL, "shape", True, SHAPE_RANGE, lambda v: Limits(min_shape=v)),
        (WIDEST_LABEL, "shape", False, SHAPE_RANGE, lambda v: Limits(max_shape=v)),
    ):
        limit = _limit_for(
            values(chosen, field), values(others, field), hides_below=below, bounds=bounds
        )
        if limit is None:
            continue
        limits = make(limit[0])
        # Every marked false alarm with the value must really be hidden.
        if all(limits.hides(s) for s in chosen if getattr(s, field) is not None):
            found.append(Suggestion(label, limit[0], limit[1], limits))
    # A limit that hides every other event too is no help.
    found = [s for s in found if not s.others_hidden or any(not s.limits.hides(o) for o in others)]
    # Most useful first: fewest real events lost; a minimum before a maximum.
    return sorted(found, key=lambda s: s.others_hidden)


def suggest_area(samples: Sequence[Sample], marked: Collection[int]) -> AreaSuggestion | None:
    """The smallest rectangle (with a small margin) around where the marked
    false alarms stood, and how many other events stood inside it; None
    without a marked event with a box."""
    feet = [f for s in samples if s.event.id in marked and (f := s.foot) is not None]
    if not feet:
        return None
    margin = 0.02
    left = max(0.0, min(x for x, _ in feet) - margin)
    right = min(1.0, max(x for x, _ in feet) + margin)
    top = max(0.0, min(y for _, y in feet) - margin)
    bottom = min(1.0, max(y for _, y in feet) + margin)
    inside = sum(
        1
        for s in samples
        if s.event.id not in marked
        and (f := s.foot) is not None
        and left <= f[0] <= right
        and top <= f[1] <= bottom
    )
    return AreaSuggestion(left * 100, top * 100, right * 100, bottom * 100, inside)
