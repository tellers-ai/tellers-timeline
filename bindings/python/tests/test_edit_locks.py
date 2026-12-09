from concurrent.futures import ThreadPoolExecutor
from threading import Barrier

import pytest

from tellers_timeline import (
    Clip,
    MediaReference,
    Stack,
    Timeline,
    TimelineEditError,
    TimelineEditor,
    Track,
    check_timeline_change,
)


def test_guarded_editor_reports_named_ripple_and_commits_the_bounded_batch():
    stack = Stack([Track(kind="video", id="video")])
    for start, duration, name in [(0, 2, "remove"), (2, 4, "editable"), (6, 2, "pinned")]:
        clip = Clip(duration, {"DEFAULT_MEDIA": MediaReference("file:///sample.mov")}, id=name)
        stack.insert_item_at_time_by_id("video", start, clip, "override", "split_and_insert")
    editor = TimelineEditor(Timeline(stack))
    revision = editor.revision
    before = editor.timeline.to_json()
    policy = {
        "rules": [{
            "id": "window",
            "name": "Agent cut window",
            "kind": "allow_only",
            "regions": [{"track_ids": ["video"], "end_seconds": 6}],
        }],
    }
    commands = [{"action": {"op": "delete", "item_id": "remove"}}]

    with pytest.raises(TimelineEditError) as caught:
        editor.apply(revision, policy, commands)
    assert caught.value.code == "edit_policy_violation"
    assert caught.value.details["command_index"] == 0
    assert any(v["rule_name"] == "Agent cut window" and v["cause"] == "ripple" for v in caught.value.violations)
    assert editor.timeline.to_json() == before
    assert editor.revision == revision

    policy["ripple_mode"] = "split_at_boundary"
    outcome = editor.apply(revision, policy, commands)
    assert outcome["revision"] == {"timeline": 1, "policy": 0}
    with pytest.raises(TimelineEditError, match="stale edit revision") as stale:
        editor.apply(revision, policy, commands)
    assert stale.value.code == "stale_revision"


def test_simultaneous_commits_share_the_revision_check():
    stack = Stack([Track(kind="video", id="video")])
    for start, name in [(0, "a"), (2, "b")]:
        clip = Clip(2, {"DEFAULT_MEDIA": MediaReference("file:///sample.mov")}, id=name)
        stack.insert_item_at_time_by_id("video", start, clip, "override", "split_and_insert")
    editor = TimelineEditor(Timeline(stack))
    expected = editor.revision
    ready = Barrier(2)

    def edit(name):
        ready.wait(timeout=5)
        try:
            editor.apply(expected, {}, [
                {"action": {"op": "set_item_enabled", "item_id": name, "enabled": False}}
            ])
            return "committed"
        except TimelineEditError as error:
            return error.code

    with ThreadPoolExecutor(max_workers=2) as pool:
        assert sorted(pool.map(edit, ["a", "b"])) == ["committed", "stale_revision"]
    assert editor.revision == {"timeline": 1, "policy": 0}


def test_boundary_move_reports_its_retained_destination():
    stack = Stack([Track(kind="video", id="video")])
    clip = Clip(2, {"DEFAULT_MEDIA": MediaReference("file:///sample.mov")}, id="moving")
    stack.insert_item_at_time_by_id("video", 0, clip, "override", "split_and_insert")
    editor = TimelineEditor(Timeline(stack))
    rules = [{"name": "Cut window", "kind": "allow_only", "regions": [{"end_seconds": 8}]}]
    commands = [{"action": {
        "op": "move", "item_id": "moving", "track_id": "video", "time": 7,
        "replace_with_gap": True, "overlap": "override", "insert": "split_and_insert",
    }}]
    with pytest.raises(TimelineEditError, match="Cut window"):
        editor.apply(editor.revision, {"rules": rules}, commands)
    outcome = editor.apply(editor.revision, {"ripple_mode": "split_at_boundary", "rules": rules}, commands)
    assert outcome["trimmed_moves"] == [{
        "command_index": 0, "item_id": "moving",
        "requested_range_seconds": [7, 9], "retained_range_seconds": [7, 8],
    }]


def test_boundary_move_reports_the_split_source_fragments():
    stack = Stack([Track(kind="video", id="video")])
    clip = Clip(3, {"DEFAULT_MEDIA": MediaReference("file:///sample.mov")}, id="crossing")
    stack.insert_item_at_time_by_id("video", 7, clip, "override", "split_and_insert")
    editor = TimelineEditor(Timeline(stack))
    rules = [{"name": "Cut window", "kind": "allow_only", "regions": [{"end_seconds": 8}]}]
    commands = [{"action": {
        "op": "move", "item_id": "crossing", "track_id": "video", "time": 6,
        "replace_with_gap": True, "overlap": "override", "insert": "split_and_insert",
    }}]
    with pytest.raises(TimelineEditError, match="Cut window"):
        editor.apply(editor.revision, {"rules": rules}, commands)
    outcome = editor.apply(editor.revision, {"ripple_mode": "split_at_boundary", "rules": rules}, commands)
    split, = outcome["splits"]
    assert split["time"] == 8
    assert split["original_id"] == split["right_id"] == "crossing"
    assert split["left_id"] != "crossing"


def test_split_between_locks_reports_both_ranges_and_preserves_the_clip():
    stack = Stack([Track(kind="video", id="video")])
    clip = Clip(12, {"DEFAULT_MEDIA": MediaReference("file:///sample.mov")}, id="crossing")
    stack.insert_item_at_time_by_id("video", 0, clip, "override", "split_and_insert")
    editor = TimelineEditor(Timeline(stack))
    before = editor.timeline.to_json()
    revision = editor.revision
    policy = {
        "ripple_mode": "split_at_boundary",
        "rules": [{
            "name": "Cut window", "kind": "allow_only",
            "regions": [{"start_seconds": 2, "end_seconds": 8}],
        }],
    }
    commands = [{"action": {"op": "split", "item_id": "crossing", "time": 8}}]

    with pytest.raises(TimelineEditError, match="Cut window") as caught:
        editor.apply(revision, policy, commands)
    assert caught.value.code == "edit_policy_violation"
    assert [v["range_seconds"] for v in caught.value.violations] == [[0, 2], [8, 12]]
    assert all(v["item_id"] == "crossing" for v in caught.value.violations)
    assert editor.timeline.to_json() == before
    assert editor.revision == revision


@pytest.mark.parametrize("op", ["set_item_effects", "delete"])
def test_clip_edits_automatically_split_at_the_lock_boundary(op):
    stack = Stack([Track(kind="video", id="video")])
    clip = Clip(8, {"DEFAULT_MEDIA": MediaReference("file:///sample.mov")}, id="crossing")
    stack.insert_item_at_time_by_id("video", 0, clip, "override", "split_and_insert")
    editor = TimelineEditor(Timeline(stack))
    rules = [{"name": "Cut window", "kind": "allow_only", "regions": [{"end_seconds": 4}]}]
    action = {"op": op, "item_id": "crossing"}
    if op == "delete":
        action["replace_with_gap"] = True
    else:
        action["effects"] = [{"OTIO_SCHEMA": "Effect.1", "effect_name": "tellers.ai.Blur"}]

    with pytest.raises(TimelineEditError, match="Cut window"):
        editor.apply(editor.revision, {"rules": rules}, [{"action": action}])
    outcome = editor.apply(
        editor.revision, {"ripple_mode": "split_at_boundary", "rules": rules}, [{"action": action}],
    )
    split, = outcome["splits"]
    assert split["time"] == 4
    assert split["right_id"] == "crossing"
    assert outcome["revision"]["timeline"] == 1
    timeline = editor.timeline
    assert timeline.get_stack().get_item("crossing") is not None
    assert timeline.get_item_tellers_effects("crossing") == []
    if op == "delete":
        assert timeline.get_stack().get_item(split["left_id"]) is None
    else:
        assert len(timeline.get_item_tellers_effects(split["left_id"])) == 1


def _locked_track_timeline() -> Timeline:
    stack = Stack([Track(kind="video", id="video")])
    for start, name in [(0, "free"), (5, "locked")]:
        clip = Clip(5, {"DEFAULT_MEDIA": MediaReference("file:///sample.mov")}, id=name)
        stack.insert_item_at_time_by_id("video", start, clip, "override", "split_and_insert")
    return Timeline(stack)


def test_check_timeline_change_reports_the_broken_lock():
    policy = {"rules": [{"id": "lock-1", "name": "Ana's lock", "kind": "deny", "regions": [{"item_ids": ["locked"]}]}]}
    before = _locked_track_timeline()
    check_timeline_change(before, before, policy)

    rippled = Timeline.parse_json(before.to_json())
    stack = rippled.get_stack()
    stack.delete_item("free", False)
    rippled.set_stack(stack)
    with pytest.raises(TimelineEditError, match="Ana's lock") as caught:
        check_timeline_change(before, rippled, policy)
    assert caught.value.code == "change_policy_violation"
    assert caught.value.violations and all(v["rule_id"] == "lock-1" for v in caught.value.violations)

    with pytest.raises(TimelineEditError) as stale:
        check_timeline_change(before, before, {"rules": [{"id": "gone", "kind": "deny", "regions": [{"item_ids": ["missing"]}]}]})
    assert stale.value.code == "invalid_policy"
