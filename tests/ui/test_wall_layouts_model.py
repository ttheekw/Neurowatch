"""Saved wall layouts (``models.wall_layouts``): the file, the names and the
apply plan, without Qt."""

from __future__ import annotations

import json
import os
import stat
import sys
from pathlib import Path

import pytest

from neurowatch.models import wall_layouts as wl
from neurowatch.models.alarm_view import DEFAULT_ALARM_KINDS, AlarmViewSettings
from neurowatch.models.wall_layout import Placement
from neurowatch.models.wall_layouts import (
    FILE_NAME,
    MAX_LAYOUTS,
    MAX_NAME,
    MAX_WINDOWS,
    READ_ONLY_NOTE,
    LayoutNameError,
    MainWallSnapshot,
    WallLayout,
    WallLayoutsFile,
    load_layouts,
    normalize_name,
    parse_layouts,
    plan_apply,
    save_layouts,
    validate_name,
    with_alarm,
    with_current,
    with_deleted,
    with_renamed,
    with_replaced,
    with_saved,
)
from neurowatch.models.window_session import SavedGeometry, SavedTile, SavedWindow


def _layout(
    name: str = "Day",
    *,
    rows: int = 2,
    cols: int = 2,
    tiles: tuple[SavedTile, ...] = (),
    windows: tuple[SavedWindow, ...] = (),
    page: int = 0,
    interval: int = 0,
) -> WallLayout:
    return WallLayout(
        name=name,
        saved_at_ms=1,
        main=MainWallSnapshot(rows, cols, page, interval, tiles),
        windows=windows,
    )


def _window(number: int, *cams: str, size: int = 2, page: int = 0) -> SavedWindow:
    tiles = [SavedTile(cam, 0, i // size, i % size) for i, cam in enumerate(cams)]
    return SavedWindow(
        number=number,
        rows=size,
        cols=size,
        tiles=tiles,
        page=page,
        cycling=False,
        geometry=SavedGeometry("", 10, 20, 640, 360, "maximized"),
    )


# ---------------------------------------------------------------------------
# The file
# ---------------------------------------------------------------------------


def test_layouts_path_is_beside_config(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    monkeypatch.setenv("NW_CONFIG", str(tmp_path / "config.json"))
    assert wl.layouts_path() == tmp_path / FILE_NAME


def test_round_trip(tmp_path: Path) -> None:
    layout = _layout(
        tiles=(SavedTile("a", 0, 0, 0, 2, 2), SavedTile("b", 1, 0, 0)),
        windows=(_window(2, "c", "d"),),
        page=1,
        interval=15,
    )
    file = WallLayoutsFile(
        layouts=(layout,),
        current="Day",
        alarm=AlarmViewSettings(enabled=True, kinds=frozenset({"tamper"})),
    )
    path = tmp_path / FILE_NAME
    assert save_layouts(path, file) is None
    loaded = load_layouts(path)
    assert loaded == file
    raw = json.loads(path.read_text(encoding="utf-8"))
    assert raw["version"] == 1
    assert raw["alarm_view"] == {"enabled": True, "kinds": ["tamper"]}


@pytest.mark.skipif(sys.platform == "win32", reason="POSIX modes")
def test_saved_file_is_owner_only(tmp_path: Path) -> None:
    path = tmp_path / "sub" / FILE_NAME
    save_layouts(path, WallLayoutsFile(layouts=(_layout(),)))
    assert stat.S_IMODE(path.stat().st_mode) == 0o600
    assert not path.with_name(FILE_NAME + ".tmp").exists()


def test_missing_file_gives_defaults(tmp_path: Path) -> None:
    file = load_layouts(tmp_path / FILE_NAME)
    assert file == WallLayoutsFile()
    assert file.alarm.kinds == DEFAULT_ALARM_KINDS
    assert not file.unreadable


@pytest.mark.parametrize("content", [b"", b"{not json", b"\xff\xfe", b"[]", b"42", b'"x"'])
def test_damaged_file_is_unreadable(tmp_path: Path, content: bytes) -> None:
    path = tmp_path / FILE_NAME
    path.write_bytes(content)
    file = load_layouts(path)
    assert file.unreadable
    assert file.layouts == ()


def test_oversized_file_is_unreadable(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    monkeypatch.setattr(wl, "MAX_FILE_BYTES", 10)
    path = tmp_path / FILE_NAME
    path.write_text(json.dumps({"version": 1, "layouts": []}), encoding="utf-8")
    assert load_layouts(path).unreadable


def test_saving_over_an_unreadable_file_keeps_it_as_bad(tmp_path: Path) -> None:
    path = tmp_path / FILE_NAME
    path.write_bytes(b"{broken")
    file = load_layouts(path)
    kept = save_layouts(path, with_saved(file, _layout()))
    assert kept == tmp_path / (FILE_NAME + ".bad")
    assert kept.read_bytes() == b"{broken"
    assert load_layouts(path).names == ["Day"]


def test_bad_entries_are_skipped_and_the_rest_kept() -> None:
    good = _layout("Good").to_dict()
    data = {
        "version": 1,
        "current": "good",
        "layouts": [
            "nonsense",
            {"name": "No main"},
            {"name": "", "main": {"rows": 2, "cols": 2}},
            {"name": "Zero grid", "main": {"rows": 0, "cols": 2}},
            good,
            dict(good, name="GOOD"),
        ],
    }
    file = parse_layouts(data)
    assert file.names == ["Good"]
    assert file.current == "Good"
    assert not file.unreadable


def test_more_than_the_limit_is_trimmed() -> None:
    data = {"layouts": [_layout(f"L{i}").to_dict() for i in range(MAX_LAYOUTS + 5)]}
    assert len(parse_layouts(data).layouts) == MAX_LAYOUTS


def test_unknown_current_is_dropped() -> None:
    data = {"current": "Gone", "layouts": [_layout().to_dict()]}
    assert parse_layouts(data).current is None


def test_a_newer_file_is_read_only(tmp_path: Path) -> None:
    path = tmp_path / FILE_NAME
    data = {"version": 2, "layouts": [_layout().to_dict()], "future": {"x": 1}}
    path.write_text(json.dumps(data), encoding="utf-8")
    file = load_layouts(path)
    assert file.read_only
    assert file.names == ["Day"]
    with pytest.raises(PermissionError, match="newer NeuroWatch"):
        save_layouts(path, file)
    assert json.loads(path.read_text(encoding="utf-8")) == data
    assert READ_ONLY_NOTE.startswith("Saved by a newer NeuroWatch")


def test_failed_write_leaves_the_old_file(monkeypatch: pytest.MonkeyPatch, tmp_path: Path) -> None:
    path = tmp_path / FILE_NAME
    save_layouts(path, WallLayoutsFile(layouts=(_layout("Old"),)))
    before = path.read_bytes()

    def fail(*_args: object, **_kwargs: object) -> None:
        raise OSError("disk full")

    monkeypatch.setattr(os, "replace", fail)
    with pytest.raises(OSError, match="disk full"):
        save_layouts(path, WallLayoutsFile(layouts=(_layout("New"),)))
    assert path.read_bytes() == before
    assert not path.with_name(FILE_NAME + ".tmp").exists()


def test_main_snapshot_is_squared_and_bounded() -> None:
    snap = MainWallSnapshot.from_dict(
        {
            "rows": 4,
            "cols": 2,
            "page": -3,
            "page_interval_sec": 9999,
            "tiles": [
                {"camera_id": "a", "page": 0, "row": 0, "col": 0},
                {"camera_id": "a", "page": 0, "row": 0, "col": 1},
                {"page": 0},
            ],
        }
    )
    assert snap is not None
    assert (snap.rows, snap.cols) == (3, 3)
    assert snap.page == 0
    assert snap.page_interval_sec == wl.MAX_PAGE_INTERVAL
    assert [t.camera_id for t in snap.tiles] == ["a"]


def test_windows_keep_each_number_once_and_at_most_sixteen() -> None:
    windows = [_window(n, f"c{n}").to_dict() for n in range(2, 2 + MAX_WINDOWS + 3)]
    windows.insert(1, _window(2, "dup").to_dict())
    data = _layout().to_dict()
    data["windows"] = windows
    layout = WallLayout.from_dict(data)
    assert layout is not None
    assert len(layout.windows) == MAX_WINDOWS
    assert layout.windows[0].tiles[0].camera_id == "c2"


def _file_text(layout_json: str, version: str = "1") -> str:
    """The file's text, written by hand: ``json.dumps`` cannot write 1e400."""
    return '{"version": ' + version + ', "current": null, "layouts": [' + layout_json + "]}"


_GOOD_MAIN = '{"rows": 2, "cols": 2, "tiles": [{"camera_id": "a", "page": 0, "row": 0, "col": 0}]}'


def test_huge_and_non_finite_numbers_never_stop_reading(tmp_path: Path) -> None:
    path = tmp_path / FILE_NAME
    text = _file_text(
        ",".join(
            [
                '{"name": "Huge grid", "main": {"rows": 1e400, "cols": 2}}',
                '{"name": "NaN grid", "main": {"rows": NaN, "cols": 2}}',
                '{"name": "Kept", "saved_at_ms": NaN, "main": ' + _GOOD_MAIN + "}",
                '{"name": "Infinite", "saved_at_ms": Infinity, "main": ' + _GOOD_MAIN + "}",
            ]
        ),
        version="Infinity",
    )
    path.write_text(text, encoding="utf-8")
    file = load_layouts(path)
    assert not file.unreadable
    assert not file.read_only
    assert file.names == ["Kept", "Infinite"]
    assert [layout.saved_at_ms for layout in file.layouts] == [0, 0]


@pytest.mark.parametrize("number", ["1e400", "-1e400", "NaN", "Infinity", "-Infinity"])
def test_a_non_finite_window_tile_makes_the_file_unreadable(tmp_path: Path, number: str) -> None:
    path = tmp_path / FILE_NAME
    window = (
        '{"number": 2, "rows": 2, "cols": 2, "tiles": '
        '[{"camera_id": "w", "page": ' + number + ', "row": 0, "col": 0}]}'
    )
    text = _file_text('{"name": "Day", "main": ' + _GOOD_MAIN + ', "windows": [' + window + "]}")
    path.write_text(text, encoding="utf-8")
    file = load_layouts(path)
    assert file.unreadable
    assert file.layouts == ()


def test_deep_nesting_makes_the_file_unreadable(tmp_path: Path) -> None:
    path = tmp_path / FILE_NAME
    depth = 200_000
    path.write_text('{"layouts": ' + "[" * depth + "]" * depth + "}", encoding="utf-8")
    file = load_layouts(path)
    assert file.unreadable
    assert file.layouts == ()


def test_tiles_far_away_are_left_out() -> None:
    far = 100_000_000
    data = _layout().to_dict()
    data["main"] = {
        "rows": 2,
        "cols": 2,
        "page": far,
        "tiles": [
            {"camera_id": "a", "page": 0, "row": 0, "col": 0, "row_span": far, "col_span": 2},
            {"camera_id": "far page", "page": far, "row": 0, "col": 0},
            {"camera_id": "far row", "page": 0, "row": 16, "col": 0},
            {"camera_id": "far col", "page": 0, "row": 0, "col": far},
        ],
    }
    window = _window(2, "w").to_dict()
    window["page"] = far
    window["tiles"].append({"camera_id": "w far", "page": far, "row": 0, "col": 0})
    window["tiles"].append({"camera_id": "w last", "page": wl.MAX_WINDOW_TILES, "row": 15})
    data["windows"] = [window]
    layout = WallLayout.from_dict(data)
    assert layout is not None
    assert [t.camera_id for t in layout.main.tiles] == ["a"]
    assert layout.main.tiles[0].row_span == wl.MAX_TILE_CELL
    assert layout.main.page == wl.MAX_MAIN_TILES
    assert [t.camera_id for t in layout.windows[0].tiles] == ["w", "w last"]
    assert layout.windows[0].page == wl.MAX_WINDOW_TILES
    plan = plan_apply(layout, ["a", "w", "w last"], ())
    assert [p.cam_id for p in plan.main] == ["a"]
    assert plan.page == 0


# ---------------------------------------------------------------------------
# Names and changes
# ---------------------------------------------------------------------------


def test_name_rules() -> None:
    assert normalize_name("  Night   shift ") == "Night shift"
    assert validate_name(" Night\tshift ", []) == "Night shift"
    with pytest.raises(LayoutNameError, match="Give the layout a name"):
        validate_name("   ", [])
    with pytest.raises(LayoutNameError, match="control characters"):
        validate_name("a\x00b", [])
    with pytest.raises(LayoutNameError, match=f"at most {MAX_NAME}"):
        validate_name("x" * (MAX_NAME + 1), [])
    assert validate_name("x" * MAX_NAME, []) == "x" * MAX_NAME
    with pytest.raises(LayoutNameError, match="already exists"):
        validate_name("day", ["Day"])
    assert validate_name("DAY", ["Day"], renaming="Day") == "DAY"
    assert validate_name("Ünïcode ✓", []) == "Ünïcode ✓"


def test_save_replace_rename_delete() -> None:
    file = with_saved(WallLayoutsFile(), _layout("Day"))
    file = with_saved(file, _layout("Night"))
    assert file.names == ["Day", "Night"]
    assert file.current == "Night"
    with pytest.raises(LayoutNameError):
        with_saved(file, _layout("night"))

    file = with_replaced(file, _layout("day", rows=3, cols=3))
    assert file.names == ["Day", "Night"]
    assert file.current == "Day"
    day = file.get("DAY")
    assert day is not None and day.main.rows == 3

    file = with_renamed(file, "Day", "Morning")
    assert file.names == ["Morning", "Night"]
    assert file.current == "Morning"
    with pytest.raises(LayoutNameError):
        with_renamed(file, "Morning", "night")
    with pytest.raises(LayoutNameError):
        with_renamed(file, "Gone", "Other")

    file = with_deleted(file, "morning")
    assert file.names == ["Night"]
    assert file.current is None
    assert with_deleted(file, "gone") is file

    assert with_current(file, "NIGHT").current == "Night"
    assert with_current(file, "gone").current is None
    alarm = AlarmViewSettings(enabled=True)
    assert with_alarm(file, alarm).alarm == alarm


def test_the_layout_limit() -> None:
    file = WallLayoutsFile(layouts=tuple(_layout(f"L{i}") for i in range(MAX_LAYOUTS)))
    with pytest.raises(LayoutNameError, match="up to 50 layouts"):
        with_saved(file, _layout("One more"))
    # Replacing one at the limit still works.
    assert len(with_replaced(file, _layout("L3", rows=1, cols=1)).layouts) == MAX_LAYOUTS


# ---------------------------------------------------------------------------
# The apply plan
# ---------------------------------------------------------------------------


def test_plan_keeps_exact_places() -> None:
    layout = _layout(
        tiles=(
            SavedTile("b", 0, 0, 0),
            SavedTile("a", 0, 0, 1),
            SavedTile("c", 0, 1, 0, 1, 2),
        ),
        windows=(_window(2, "d"),),
    )
    plan = plan_apply(layout, ["a", "b", "c", "d"], open_windows=[])
    assert plan.main == (
        Placement("b", 0, 0, 0),
        Placement("a", 0, 0, 1),
        Placement("c", 0, 1, 0, 1, 2),
    )
    assert [w.number for w in plan.windows] == [2]
    assert plan.holders == {"a": None, "b": None, "c": None, "d": 2}
    assert plan.skipped == ()
    assert plan.close == frozenset()


def test_plan_skips_removed_cameras_and_adds_new_ones() -> None:
    layout = _layout(
        tiles=(SavedTile("a", 0, 0, 0), SavedTile("gone", 0, 0, 1)),
        windows=(_window(2, "old", "b"),),
    )
    plan = plan_apply(layout, ["a", "b", "new"], open_windows=[], spans={"new": (1, 2)})
    assert plan.skipped == ("old", "gone")
    assert [t.camera_id for t in plan.windows[0].tiles] == ["b"]
    main = {p.cam_id: p for p in plan.main}
    assert set(main) == {"a", "new"}
    assert main["new"].span == (1, 2)
    assert plan.holders["new"] is None
    assert plan.holders["b"] == 2


def test_plan_a_camera_claimed_twice_stays_with_the_first() -> None:
    layout = _layout(
        tiles=(SavedTile("a", 0, 0, 0),),
        windows=(_window(3, "a", "b"), _window(2, "a")),
    )
    plan = plan_apply(layout, ["a", "b"], open_windows=[])
    assert [w.number for w in plan.windows] == [2, 3]
    assert [t.camera_id for t in plan.windows[0].tiles] == ["a"]
    assert [t.camera_id for t in plan.windows[1].tiles] == ["b"]
    assert plan.main == ()
    assert plan.holders == {"a": 2, "b": 3}
    shown = [t.camera_id for w in plan.windows for t in w.tiles]
    shown += [p.cam_id for p in plan.main]
    assert len(shown) == len(set(shown))


def test_plan_drops_empty_windows_and_closes_the_rest() -> None:
    layout = _layout(windows=(_window(2, "gone"), _window(4, "a")))
    plan = plan_apply(layout, ["a", "b"], open_windows=[2, 3, 4])
    assert [w.number for w in plan.windows] == [4]
    assert plan.close == frozenset({2, 3})
    assert [p.cam_id for p in plan.main] == ["b"]


def test_plan_squares_grids_and_clamps_the_page() -> None:
    odd = SavedWindow(number=2, rows=3, cols=2, tiles=[SavedTile("w", 0, 0, 0)])
    layout = _layout(rows=4, cols=2, page=7, windows=(odd,))
    plan = plan_apply(layout, ["a", "b", "w"], open_windows=[])
    assert (plan.rows, plan.cols) == (3, 3)
    assert (plan.windows[0].rows, plan.windows[0].cols) == (3, 3)
    assert plan.page == 0


def test_plan_page_within_the_pages() -> None:
    layout = _layout(rows=1, cols=1, page=1)
    plan = plan_apply(layout, ["a", "b", "c"], open_windows=[])
    assert plan.page == 1
    assert plan_apply(_layout(page=5), [], open_windows=[]).page == 0


def test_plan_falls_back_to_packing_when_places_no_longer_fit() -> None:
    # "a" was at the second cell; with "b" gone, it moves up.
    layout = _layout(tiles=(SavedTile("b", 0, 0, 0), SavedTile("a", 0, 0, 1)))
    plan = plan_apply(layout, ["a"], open_windows=[])
    assert plan.main == (Placement("a", 0, 0, 0),)


def test_plan_caps_windows() -> None:
    windows = tuple(_window(n, f"c{n}") for n in range(2, 2 + MAX_WINDOWS + 2))
    cams = [t.camera_id for w in windows for t in w.tiles]
    plan = plan_apply(_layout(windows=windows), cams, open_windows=[])
    assert len(plan.windows) == MAX_WINDOWS
    assert {p.cam_id for p in plan.main} == set(cams[MAX_WINDOWS:])
