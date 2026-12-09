# Edit locks

Use the Rust or Python `TimelineEditor` as the write boundary for a shared
timeline. The host resolves an agent’s policy, reads the timeline and policy
revisions, and submits a batch of `EditCommand`s. The editor checks each command’s
direct and propagated changes, then commits the batch atomically. Use a
compare-and-swap on both revisions when storing the result across processes.
When lock assignments change, advance the policy revision.

## Rules

Each rule has a `kind`, a list of alternative `regions`, and an optional `id`
and `name`. Every `allow_only` rule must permit the change. Any matching `deny`
rule blocks it. A policy with only deny rules grants access outside those rules.

| Region field | Meaning |
| --- | --- |
| `track_ids` | Stable IDs of tracks in the selected composition |
| `item_ids` | Stable IDs of clips or other items, including descendants of a selected composite |
| `composition_path` | Composite clip IDs, outermost first. An empty path selects the root. |
| `start_seconds`, `end_seconds` | Half-open window in the selected composition’s clock. Omit the end for an open window. |

Combine fields in one region to constrain the same change. A root time rule
also checks visible descendant footage at its projected root time. A
composite grant covers its contents. Changes to its placement or displayed
length also need permission on its parent track. Structural changes, such
as track removal or reordering, require a whole-track grant.

## Boundaries

`reject` is the default ripple mode. A ripple that would touch protected
clips, tracks, or time rejects the command. `split_at_boundary` can stop a
pull at the boundary with a gap, or absorb a push using writable gap time.
The editor checks both sync and protected playback after the adjustment.
Edits whose requested result cannot fit are rejected.

An insertion that overlaps a time lock or an individually locked clip is
rejected in `reject` mode. In `split_at_boundary` mode, the editor inserts
the portion in the first contiguous writable window after resolving the
insertion policy. The result reports the new item ID and the requested and
retained ranges in `trimmed_insertions`. If a push still needs more room
after trimming the incoming clip, it needs writable gap time to keep the
protected tail pinned.

A move can also cross a lock at its source. In `split_at_boundary` mode,
the editor can split the source and move its first contiguous writable
fragment when all protected material stays together at its original time.
If a protected head stays behind, the moved fragment keeps its offset from
the requested drop time. The `splits` result identifies the fragments. At
the resolved destination, the same clipping rule as insertion applies,
and `trimmed_moves` reports any additional trimming there. Aligned audio
and video must fit a common writable window for both insertions and moves.
`reject` mode refuses a move whose source or destination overlaps a lock.

In `split_at_boundary` mode, a crossing clip can split automatically for
deletion, effects, enabled state, playback speed, slip, replacement, trim,
resize, and clip edits inside a composition. The editor applies the change
to the writable fragment and reports its ID in `splits`. A ripple delete
can close the gap within writable time and keeps later locked material at
its original time. Trim and resize can proceed directly when the requested
edit already preserves protected playback. A bounded retry clips the trim
or resize at the locked edge and requires a change on the writable side.

A split keeps the original clip ID on the fragment containing protected
material. If a cut would put protected material from the same clip in both
fragments, the editor rejects the entire edit because both fragments would
need that ID. Linked clips split at a shared cut that preserves each
partner’s protected playback and ID. The editor checks clip-relative
effects, transitions, sync, and source mapping before accepting an edit.
Track-wide and group-wide edits still require permission for every change
they make. Rejections report the applicable rules and protected ranges.

## Checking a change made elsewhere

A host with its own patch engine can check the finished result instead:
`check_change(before, after, policy)` in Rust, `check_timeline_change` in
Python. Every difference counts as a direct write, so nothing is split or
bounded: a ripple that moves protected material fails with
`change_policy_violation` and the broken rules. Rules must resolve in
`before`, or the check fails with `invalid_policy`. Rules combine the same
way as in the editor, so a host may also check each rule on its own.

## Debugger

The [visual test UI](../DEVELOPMENT.md#visual-test-ui) exposes rules and modes
in **Locks**. The editor projects protected time into the open composition
for shading. Use the **Result** tab to see what the engine blocked, split,
or trimmed. The policy belongs to the debugger session. Loading a new
document clears its rules. Changing rules or modes with locks active starts
a new undo history, so undo restores only states reached under the current
policy.

While locks are active, inserts and drags use the time-based editor, including
Shift-drag for a push. Linked items still follow the edit. Raw debugger
operations are available with an empty policy, including index drops,
unlinked multi-selection drags, marker edits, manual transition edits, resync,
and track cleanup.

## Python example

```python
from tellers_timeline import TimelineEditError, TimelineEditor

editor = TimelineEditor(timeline)
revision = editor.revision
policy = {
    "ripple_mode": "split_at_boundary",
    "rules": [{
        "id": "scene-12",
        "name": "Scene 12 assignment",
        "kind": "allow_only",
        "regions": [
            {"track_ids": ["video", "dialogue"], "start_seconds": 600, "end_seconds": 900},
        ],
    }],
}

try:
    result = editor.apply(revision, policy, [
        {"action": {"op": "delete", "item_id": "extra-take", "replace_with_gap": False}},
    ])
except TimelineEditError as error:
    print(error.code, error.details)
else:
    updated = editor.timeline
```

In Rust, the corresponding types are `TimelineEditor`, `EditRevision`,
`EditPolicy`, and `EditCommand`. Commands and policies deserialize from
JSON, and outcomes and errors serialize to JSON for host bridges. Load
policy rules from trusted host state. A Flutter editing bridge can expose
the same commands. The JavaScript player consumes the committed OTIO
document through its existing playback interface.

## Adding an editing operation

Add it to `EditAction` and dispatch it through the guarded transaction.
The staged comparison checks its resulting writes, including effects,
track dependencies, linked items, composites, transitions, and cleanup.
Declare whether it can ripple and use the existing bounded-ripple path.
Add a regression test that passes an allowed policy and exercises a
named rejection and rollback.

## Scaling

The guard copies and compares timeline spans in memory. With a fixed set
of rules, the comparison on a flat timeline is linear in the number of
items on the tracks it checks. Native edit, sync, and dependency work also
contribute to total latency. An isolated clip effect or enabled-state edit
uses a clip-scoped write and avoids a document copy.

For `R` alternatives in one allow rule, a coverage check takes up to
`O(R log R)` after projecting regions through the composition tree. Boundary
placement projects the rules onto each affected item and merges the resulting
`B` blocked intervals in `O(B log B)` time. Boundary splits and any bounded
ripple result are compared against the policy before commit. Batches retain
a bounded number of document snapshots and stage commands sequentially.
