"""Exercise locks through the debugger's HTTP operation dispatcher."""

import unittest

import server as ui
from tellers_timeline import Gap, Item, Stack, TimelineEditError, Track


def clip(item_id, duration):
    return Item.from_clip(ui.make_item({
        "id": item_id, "name": item_id, "duration": duration,
        "media_duration": duration * 4,
    }))


def fixture():
    return ui.State(Stack([Track(kind="video", id="video", children=[
        Item.from_gap(Gap(4)), clip("crossing", 6), clip("following", 2),
    ])]))


def window(start=8, end=None, mode="reject"):
    region = {"track_ids": ["video"], "start_seconds": start}
    if end is not None:
        region["end_seconds"] = end
    return {
        "ripple_mode": mode,
        "rules": [{"kind": "deny", "name": "Approved picture", "regions": [region]}],
    }


def run(state, op, **params):
    return ui.perform_operation(state, op, params)[0]


def items(state):
    return {i["id"]: i for t in state.view()["tracks"] for i in t["items"]}


class LockDebuggerTests(unittest.TestCase):
    def test_policy_lifecycle_preview_and_named_rejection(self):
        state = fixture()
        policy = run(state, "set_edit_policy", policy=window())
        self.assertTrue(policy["rules"][0]["id"])
        ranges = {r["item_id"]: (r["start_seconds"], r["end_seconds"])
                  for r in state.view()["locked_ranges"]}
        self.assertEqual(ranges, {None: (8, None), "crossing": (8, 10), "following": (10, 12)})
        before, revision = state.snapshot(), state.edit_revision
        with self.assertRaises(TimelineEditError) as error:
            run(state, "delete_item", id="crossing", replace_with_gap=False)
        self.assertEqual(error.exception.code, "edit_policy_violation")
        self.assertEqual(error.exception.violations[0]["rule_name"], "Approved picture")
        self.assertEqual(state.snapshot(), before)
        self.assertEqual(state.edit_revision, revision)

        run(state, "set_edit_policy", policy={**policy, "rules": []})
        with self.assertRaisesRegex(ValueError, "changed"):
            run(state, "delete_item", id="crossing", edit_revision=revision)
        self.assertEqual(state.snapshot(), before)
        self.assertFalse(state.view()["locked_ranges"])
        self.assertTrue(run(state, "delete_item", id="crossing"))

    def test_split_mode_keeps_the_protected_id_for_effect_move_and_delete(self):
        for operation, params in [
            ("push_effect", {"item_id": "crossing", "effect_name": "Blur"}),
            ("move_item", {"id": "crossing", "track_id": "video", "time": 0.0,
                           "insert_policy": "split_and_insert"}),
            ("delete_item", {"id": "crossing", "replace_with_gap": False}),
        ]:
            with self.subTest(operation=operation):
                state = fixture()
                run(state, "set_edit_policy", policy=window(mode="split_at_boundary"))
                outcome = run(state, operation, **params)
                split, = outcome["splits"]
                self.assertEqual((split["time"], split["right_id"]), (8, "crossing"))
                result = items(state)
                self.assertEqual((result["crossing"]["start"], result["crossing"]["source_start"]), (8, 4))
                self.assertEqual(result["crossing"]["effects"], [])
                self.assertEqual(result["following"]["start"], 10)
                if operation == "push_effect":
                    self.assertTrue(result[split["left_id"]]["effects"])
                elif operation == "move_item":
                    self.assertEqual(result[split["left_id"]]["start"], 0)
                else:
                    self.assertNotIn(split["left_id"], result)
                self.assertTrue(run(state, "undo"))
                self.assertEqual(items(state)["crossing"]["duration"], 6)

    def test_crossing_insert_trims_only_in_split_mode(self):
        for mode in ("reject", "split_at_boundary"):
            with self.subTest(mode=mode):
                state = fixture()
                run(state, "set_edit_policy", policy=window(mode=mode))
                insert = dict(track_index=0, time=7, item={"id": "new", "duration": 3})
                if mode == "reject":
                    with self.assertRaises(TimelineEditError):
                        run(state, "insert_item", **insert)
                    self.assertNotIn("new", items(state))
                else:
                    outcome = run(state, "insert_item", **insert)
                    self.assertEqual(outcome["trimmed_insertions"][0]["retained_range_seconds"], [7, 8])
                    result = items(state)
                    self.assertEqual(result["crossing"]["start"], 8)
                    self.assertEqual(result["following"]["start"], 10)

    def test_multiple_allowed_regions_shade_only_the_complement(self):
        state = fixture()
        run(state, "set_edit_policy", policy={"rules": [{
            "kind": "allow_only", "name": "Two cut windows",
            "regions": [
                {"track_ids": ["video"], "end_seconds": 6},
                {"track_ids": ["video"], "start_seconds": 8, "end_seconds": 9},
            ],
        }]})
        ranges = [(r["start_seconds"], r["end_seconds"])
                  for r in state.view()["locked_ranges"] if r["item_id"] == "crossing"]
        self.assertEqual(ranges, [(6, 8), (9, 10)])

    def test_nested_edits_use_parent_locks_before_closing(self):
        nested = Item.from_composite(
            [Track(kind="video", id="inside", children=[clip("child", 6)])],
            name="Scene", id="scene",
        )
        state = ui.State(Stack([Track(kind="video", id="video", children=[
            Item.from_gap(Gap(4)), nested, clip("following", 2),
        ])]))
        run(state, "open_compound", id="scene")
        run(state, "set_edit_policy", policy=window())
        ranges = [r for r in state.view()["locked_ranges"] if r["item_id"] == "child"]
        self.assertEqual([(r["start_seconds"], r["end_seconds"]) for r in ranges], [(4, 6)])
        with self.assertRaises(TimelineEditError):
            run(state, "delete_item", id="child", replace_with_gap=False)
        run(state, "set_edit_policy", policy=window(mode="split_at_boundary"))
        run(state, "set_item_enabled", id="child", enabled=False)
        self.assertEqual(items(state)["child"]["start"], 4)
        revision = state.edit_revision
        run(state, "close_compound")
        self.assertEqual(items(state)["following"]["start"], 10)
        self.assertEqual(state.edit_revision, revision)

    def test_raw_edits_and_failed_load_cannot_change_a_locked_document(self):
        state = fixture()
        run(state, "set_edit_policy", policy=window())
        before = state.snapshot()
        for op in ("sanitize", "prune_tracks", "resync_item", "add_marker", "add_transition"):
            with self.subTest(op=op), self.assertRaisesRegex(ValueError, "unlocked"):
                run(state, op)
        with self.assertRaises(ValueError):
            run(state, "load_json", json="{")
        self.assertEqual(state.snapshot(), before)
        self.assertTrue(state.edit_policy["rules"])
        run(state, "reset")
        self.assertEqual(state.edit_policy["rules"], [])


if __name__ == "__main__":
    unittest.main()
