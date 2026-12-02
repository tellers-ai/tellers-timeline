mod common;

use common::*;
use serde_json::json;
use tellers_timeline_core::{
    item_link_group_id, CompositeItemEdit, CompositeItemEffect, CompositeStack, EditAction,
    EditCause, EditCommand, EditError, EditOutcome, EditPolicy, EditRevision, TellersEffect,
    TimelineEditor, Transition,
};

fn video(id: &str, duration: f64) -> Item {
    Item::Clip(clip(duration, Some(id)))
}

fn track(id: &str, items: Vec<Item>) -> Track {
    let mut track = Track::new(TrackKind::Video, Some(id.into()));
    track.items = items;
    track
}

fn editor(tracks: Vec<Track>) -> TimelineEditor {
    let mut timeline = Timeline::default();
    timeline.tracks.children = tracks;
    TimelineEditor::new(timeline)
}

fn policy(rules: serde_json::Value, mode: &str) -> EditPolicy {
    serde_json::from_value(json!({"ripple_mode": mode, "rules": rules})).unwrap()
}

fn window(end: f64, mode: &str) -> EditPolicy {
    policy(
        json!([
            {"kind":"allow_only", "name":"Cut window", "regions":[{"track_ids":["video"], "end_seconds":end}]}
        ]),
        mode,
    )
}

fn half_clip_window(protect_head: bool, mode: &str) -> EditPolicy {
    let region = if protect_head {
        json!({"start_seconds":4.0,"end_seconds":8.0})
    } else {
        json!({"end_seconds":4.0})
    };
    policy(
        json!([{"kind":"allow_only", "name":"Cut window", "regions":[region]}]),
        mode,
    )
}

fn apply(
    editor: &mut TimelineEditor,
    policy: &EditPolicy,
    action: EditAction,
) -> Result<EditOutcome, EditError> {
    editor.apply(editor.revision(), policy, &[action.into()])
}

fn enable(id: &str, enabled: bool) -> EditAction {
    EditAction::SetItemEnabled {
        item_id: id.into(),
        enabled,
        with_sync_clips: false,
    }
}

fn delete(id: &str) -> EditAction {
    EditAction::Delete {
        item_id: id.into(),
        replace_with_gap: false,
    }
}

fn assert_blocked(error: EditError, expected_name: &str) {
    let EditError::EditPolicyViolation { violations, .. } = error else {
        panic!("expected a policy violation, got {error:?}");
    };
    assert!(
        violations
            .iter()
            .any(|v| v.rule_name.as_deref() == Some(expected_name)),
        "{violations:?}"
    );
}

fn at<'a>(editor: &'a TimelineEditor, id: &str) -> (f64, &'a Item) {
    let stack = &editor.timeline().tracks;
    let (track, index, item) = stack.get_item(id).unwrap();
    (stack.children[track].start_time_of_item(index), item)
}

#[test]
fn named_regions_combine_and_deny_rules_win() {
    let mut editor = editor(vec![
        track(
            "A",
            vec![
                Item::Gap(Gap::make_gap(12.0)),
                video("allowed-A", 3.0),
                video("after-A", 2.0),
            ],
        ),
        track(
            "B",
            vec![Item::Gap(Gap::make_gap(13.0)), video("locked-B", 1.0)],
        ),
        track(
            "C",
            vec![
                Item::Gap(Gap::make_gap(16.0)),
                video("allowed-C", 1.0),
                video("clip-C", 1.0),
            ],
        ),
    ]);
    let policy = policy(
        json!([
            {"kind":"allow_only", "name":"After four", "regions":[{"start_seconds":4.0}]},
            {"kind":"allow_only", "name":"Assigned tracks", "regions":[
                {"track_ids":["A"], "start_seconds":12.0, "end_seconds":15.0},
                {"track_ids":["B","C"], "start_seconds":12.0}
            ]},
            {"kind":"deny", "name":"Track B lock", "regions":[{"track_ids":["B"], "start_seconds":12.0, "end_seconds":15.0}]},
            {"kind":"deny", "name":"Approved clip C", "regions":[{"item_ids":["clip-C"]}]}
        ]),
        "reject",
    );
    apply(&mut editor, &policy, enable("allowed-A", false)).unwrap();
    apply(&mut editor, &policy, enable("allowed-C", false)).unwrap();
    for (id, name) in [
        ("after-A", "Assigned tracks"),
        ("locked-B", "Track B lock"),
        ("clip-C", "Approved clip C"),
    ] {
        assert_blocked(
            apply(&mut editor, &policy, enable(id, false)).unwrap_err(),
            name,
        );
    }
}

#[test]
fn request_and_policy_revisions_and_batch_writes_are_atomic() {
    let mut editor = editor(vec![track(
        "video",
        vec![video("early", 4.0), video("late", 4.0)],
    )]);
    let policy = window(4.0, "reject");
    let initial = editor.timeline().clone();
    let epoch = editor.revision();
    let error = editor
        .apply(
            epoch,
            &policy,
            &[enable("early", false).into(), enable("late", false).into()],
        )
        .unwrap_err();
    assert!(matches!(
        error,
        EditError::EditPolicyViolation {
            command_index: 1,
            ..
        }
    ));
    assert_eq!(editor.timeline(), &initial);
    assert_eq!(editor.revision(), epoch);
    let winner = apply(&mut editor, &policy, enable("early", false)).unwrap();
    assert_eq!(winner.revision.timeline, 1);
    assert!(matches!(
        editor.apply(epoch, &policy, &[]),
        Err(EditError::StaleRevision { .. })
    ));
    editor.advance_policy_revision().unwrap();
    assert!(matches!(
        editor.apply(winner.revision, &policy, &[]),
        Err(EditError::StaleRevision { .. })
    ));
    assert_eq!(
        editor.revision(),
        EditRevision {
            timeline: 1,
            policy: 1
        }
    );
}

#[test]
fn bounded_delete_keeps_the_locked_tail_and_its_source() {
    for first in [
        video("remove", 2.0),
        Item::Gap(Gap::new(2.0, Some("remove".into()))),
    ] {
        let mut editor = editor(vec![track(
            "video",
            vec![first, video("editable", 4.0), video("pinned", 3.0)],
        )]);
        let initial = editor.timeline().clone();
        let error = apply(&mut editor, &window(6.0, "reject"), delete("remove")).unwrap_err();
        assert!(
            matches!(&error, EditError::EditPolicyViolation { violations, .. }
            if violations.iter().any(|v| v.cause == EditCause::Ripple))
        );
        assert_blocked(error, "Cut window");
        assert_eq!(editor.timeline(), &initial);

        apply(
            &mut editor,
            &window(6.0, "split_at_boundary"),
            delete("remove"),
        )
        .unwrap();
        assert_eq!(at(&editor, "editable").0, 0.0);
        assert_eq!(at(&editor, "pinned").0, 6.0);
        assert_eq!(
            at(&editor, "pinned").1,
            &initial.tracks.children[0].items[2]
        );
    }
}

#[test]
fn bounded_delete_splits_a_crossing_clip_and_preserves_the_original_id() {
    let mut editor = editor(vec![track(
        "video",
        vec![
            video("remove", 2.0),
            video("crosses", 8.0),
            video("later", 3.0),
        ],
    )]);
    let outcome = apply(
        &mut editor,
        &window(6.0, "split_at_boundary"),
        delete("remove"),
    )
    .unwrap();
    let [split] = outcome.splits.as_slice() else {
        panic!("{:?}", outcome.splits)
    };
    assert_eq!(split.right_id, "crosses");
    let (start, protected) = at(&editor, "crosses");
    assert_eq!(start, 6.0);
    assert_eq!(protected.get_source_range().get_start_time(), 4.0);
    assert_eq!(at(&editor, &split.left_id).0, 0.0);
    assert_eq!(at(&editor, "later").0, 10.0);
}

fn push(id: &str, time: f64, duration: f64) -> EditAction {
    EditAction::Insert {
        track_id: "video".into(),
        time,
        item: Box::new(video(id, duration)),
        overlap: OverlapPolicy::Push,
        insert: InsertPolicy::SplitAndInsert,
        synced_audio: vec![],
    }
}

#[test]
fn bounded_push_uses_editable_gap_and_rejects_an_overflow() {
    let mut editor = editor(vec![track(
        "video",
        vec![
            video("editable", 2.0),
            Item::Gap(Gap::make_gap(3.0)),
            video("pinned", 3.0),
        ],
    )]);
    let policy = window(5.0, "split_at_boundary");
    assert_blocked(
        apply(&mut editor, &policy, push("too-long", 0.0, 4.0)).unwrap_err(),
        "Cut window",
    );
    let outcome = apply(&mut editor, &policy, push("new", 0.0, 2.0)).unwrap();
    assert_eq!(outcome.inserted_ids, ["new"]);
    assert_eq!(at(&editor, "new").0, 0.0);
    assert_eq!(at(&editor, "editable").0, 2.0);
    assert_eq!(at(&editor, "pinned").0, 5.0);
}

#[test]
fn inserting_across_an_upper_boundary_trims_the_incoming_clip() {
    let mut editor = editor(vec![track(
        "video",
        vec![
            video("early", 4.0),
            Item::Gap(Gap::make_gap(2.0)),
            video("approved", 4.0),
        ],
    )]);
    let result = apply(
        &mut editor,
        &window(6.0, "reject"),
        push("incoming", 4.0, 5.0),
    );
    assert_blocked(result.unwrap_err(), "Cut window");
    let result = apply(
        &mut editor,
        &window(6.0, "split_at_boundary"),
        push("incoming", 4.0, 5.0),
    )
    .unwrap();
    assert_eq!(
        result.trimmed_insertions[0].requested_range_seconds,
        [4.0, 9.0]
    );
    assert_eq!(
        result.trimmed_insertions[0].retained_range_seconds,
        [4.0, 6.0]
    );
    assert_eq!(at(&editor, "incoming").0, 4.0);
    assert_eq!(at(&editor, "incoming").1.duration(), 2.0);
    assert_eq!(at(&editor, "approved").0, 6.0);
}

#[test]
fn an_override_can_trim_the_incoming_head_and_keep_existing_protected_fragments() {
    let mut editor = editor(vec![track(
        "video",
        vec![video("existing-head", 5.0), video("existing-tail", 5.0)],
    )]);
    let policy = policy(
        json!([
            {"kind":"allow_only", "name":"Middle window", "regions":[{"start_seconds":4.0,"end_seconds":7.0}]}
        ]),
        "split_at_boundary",
    );
    let outcome = apply(
        &mut editor,
        &policy,
        EditAction::Insert {
            track_id: "video".into(),
            time: 3.0,
            item: Box::new(video("inserted", 6.0)),
            overlap: OverlapPolicy::Override,
            insert: InsertPolicy::SplitAndInsert,
            synced_audio: vec![],
        },
    )
    .unwrap();
    let (start, inserted) = at(&editor, "inserted");
    assert_eq!(start, 4.0);
    assert_eq!(inserted.duration(), 3.0);
    assert_eq!(inserted.get_source_range().get_start_time(), 1.0);
    assert_eq!(
        outcome.trimmed_insertions[0].retained_range_seconds,
        [4.0, 7.0]
    );
    assert_eq!(outcome.splits[0].left_id, "existing-head");
    assert_eq!(at(&editor, "existing-head").1.duration(), 4.0);
    assert_eq!(outcome.splits[1].right_id, "existing-tail");
    let (start, right) = at(&editor, "existing-tail");
    assert_eq!(start, 7.0);
    assert_eq!(right.get_source_range().get_start_time(), 2.0);
}

#[test]
fn ripple_cannot_cross_a_locked_gap_between_two_editable_windows() {
    let mut editor = editor(vec![track(
        "video",
        vec![
            video("remove", 1.0),
            video("early", 2.0),
            Item::Gap(Gap::make_gap(8.0)),
            video("later", 3.0),
        ],
    )]);
    let rules = json!([
        {"kind":"deny", "name":"Locked blank", "regions":[{"start_seconds":4.0,"end_seconds":8.0}]}
    ]);
    assert_blocked(
        apply(
            &mut editor,
            &policy(rules.clone(), "reject"),
            delete("remove"),
        )
        .unwrap_err(),
        "Locked blank",
    );
    apply(
        &mut editor,
        &policy(rules, "split_at_boundary"),
        delete("remove"),
    )
    .unwrap();
    assert_eq!(at(&editor, "early").0, 0.0);
    assert_eq!(at(&editor, "later").0, 11.0);
}

#[test]
fn bounded_resize_and_replace_keep_the_following_clip_pinned() {
    let operations = [
        EditAction::Resize {
            item_id: "editable".into(),
            start: 0.0,
            duration: 2.0,
            overlap: OverlapPolicy::Push,
            clamp_to_media: true,
        },
        EditAction::Replace {
            item_id: "editable".into(),
            item: Box::new(video("replacement", 2.0)),
            synced_audio: vec![],
        },
    ];
    for action in operations {
        let mut editor = editor(vec![track(
            "video",
            vec![video("editable", 4.0), video("pinned", 4.0)],
        )]);
        assert_blocked(
            apply(&mut editor, &window(4.0, "reject"), action.clone()).unwrap_err(),
            "Cut window",
        );
        apply(&mut editor, &window(4.0, "split_at_boundary"), action).unwrap();
        assert_eq!(at(&editor, "editable").1.duration(), 2.0);
        assert_eq!(at(&editor, "pinned").0, 4.0);
    }
}

#[test]
fn a_boundary_split_refuses_to_reanchor_an_existing_animation() {
    let animated_blur = TellersEffect::new("Blur")
        .with_parameter(
            "strength",
            json!({"keyframes": [{"t":0,"v":0},{"t":8,"v":5}]}),
        )
        .to_effect();
    let fade = TellersEffect::new("Volume")
        .with_parameter("volume", 0.8)
        .with_parameter("fadeIn", 6.0)
        .to_effect();
    for (effect, kind) in [(animated_blur, TrackKind::Video), (fade, TrackKind::Audio)] {
        let mut animated = video("animated", 8.0);
        animated.set_effects(vec![effect]);
        let mut track = track("video", vec![animated]);
        track.kind = kind;
        let mut editor = editor(vec![track]);
        let before = editor.timeline().clone();
        for action in [
            EditAction::Split {
                item_id: "animated".into(),
                time: 4.0,
            },
            EditAction::SetItemEffects {
                item_id: "animated".into(),
                effects: vec![],
            },
        ] {
            assert_blocked(
                apply(&mut editor, &window(4.0, "split_at_boundary"), action).unwrap_err(),
                "Cut window",
            );
            assert_eq!(editor.timeline(), &before);
        }
    }
}

#[test]
fn safe_head_trim_and_manual_boundary_split_both_preserve_source() {
    let mut media = clip(8.0, Some("crosses"));
    media.source_range.duration = RationalTime {
        otio_schema: "RationalTime.1".into(),
        rate: 24.0,
        value: 192.0,
    };
    let mut editor = editor(vec![track("video", vec![Item::Clip(media)])]);
    let policy = window(4.0, "reject");
    let apply_effect = |id: &str| EditAction::SetItemEffects {
        item_id: id.into(),
        effects: vec![TellersEffect::new("Blur")
            .with_parameter("strength", 2.0)
            .to_effect()],
    };
    assert_blocked(
        apply(&mut editor, &policy, apply_effect("crosses")).unwrap_err(),
        "Cut window",
    );
    apply(
        &mut editor,
        &policy,
        EditAction::Trim {
            item_id: "crosses".into(),
            source_start: 1.0,
            duration: 7.0,
            from_start: true,
            push_following: false,
            with_sync_clips: false,
            clamp_to_media: true,
        },
    )
    .unwrap();
    assert_eq!(at(&editor, "crosses").0, 1.0);
    let outcome = apply(
        &mut editor,
        &policy,
        EditAction::Split {
            item_id: "crosses".into(),
            time: 4.0,
        },
    )
    .unwrap();
    let split = &outcome.splits[0];
    assert_eq!(split.right_id, "crosses");
    apply(&mut editor, &policy, apply_effect(&split.left_id)).unwrap();
    assert_eq!(at(&editor, "crosses").0, 4.0);
    assert_eq!(
        at(&editor, "crosses").1.get_source_range().get_start_time(),
        4.0
    );
    assert!(at(&editor, "crosses").1.get_effects().is_empty());
    assert_eq!(at(&editor, &split.left_id).1.get_effects().len(), 1);
}

#[test]
fn clip_properties_apply_only_to_the_writable_fragment() {
    let blur = |strength| {
        TellersEffect::new("Blur")
            .with_parameter("strength", strength)
            .to_effect()
    };
    let existing_effect = blur(2.0);
    let actions = [
        EditAction::SetItemEffects {
            item_id: "crossing".into(),
            effects: vec![blur(6.0)],
        },
        EditAction::SetItemEffects {
            item_id: "crossing".into(),
            effects: vec![],
        },
        enable("crossing", false),
        EditAction::SetItemSpeed {
            item_id: "crossing".into(),
            speed: 2.0,
            preserve_pitch: Some(false),
            with_sync_clips: false,
        },
        EditAction::Slip {
            item_id: "crossing".into(),
            source_start: 12.0,
            with_sync_clips: false,
        },
    ];
    for protect_head in [false, true] {
        let strict = half_clip_window(protect_head, "reject");
        let bounded = half_clip_window(protect_head, "split_at_boundary");
        for action in &actions {
            let mut original = video("crossing", 8.0);
            original.set_source_range(TimeRange::new(8.0, 10.0));
            original.set_effects(vec![existing_effect.clone()]);
            let mut editor = editor(vec![track("video", vec![original])]);
            let before = editor.timeline().clone();
            assert_blocked(
                apply(&mut editor, &strict, action.clone()).unwrap_err(),
                "Cut window",
            );
            assert_eq!(editor.timeline(), &before);

            let outcome = apply(&mut editor, &bounded, action.clone()).unwrap();
            let split = &outcome.splits[0];
            let (protected, writable, protected_time) = if protect_head {
                (&split.left_id, &split.right_id, 0.0)
            } else {
                (&split.right_id, &split.left_id, 4.0)
            };
            assert_eq!(protected, "crossing");
            assert_ne!(writable, protected);
            let (start, clip) = at(&editor, protected);
            assert_eq!((start, clip.duration()), (protected_time, 4.0));
            assert_eq!(
                clip.get_source_range().get_start_time(),
                10.0 + protected_time
            );
            assert!(clip.get_enabled());
            assert_eq!(clip.get_effects(), std::slice::from_ref(&existing_effect));

            let (start, clip) = at(&editor, writable);
            assert_eq!((start, clip.duration()), (4.0 - protected_time, 4.0));
            match action {
                EditAction::SetItemEffects { effects, .. } => {
                    assert_eq!(clip.get_effects(), effects.as_slice())
                }
                EditAction::SetItemEnabled { .. } => assert!(!clip.get_enabled()),
                EditAction::SetItemSpeed { .. } => {
                    let Item::Clip(clip) = clip else {
                        panic!("expected a clip");
                    };
                    assert_eq!(clip.source_duration(), 8.0);
                }
                EditAction::Slip { .. } => {
                    assert_eq!(clip.get_source_range().get_start_time(), 12.0 + start)
                }
                _ => unreachable!(),
            }
        }
    }
}

#[test]
fn deleting_a_crossing_clip_removes_only_the_writable_fragment() {
    for protect_head in [false, true] {
        for replace_with_gap in [false, true] {
            let mut editor = editor(vec![track(
                "video",
                vec![video("crossing", 8.0), video("following", 2.0)],
            )]);
            let before = editor.timeline().clone();
            let action = EditAction::Delete {
                item_id: "crossing".into(),
                replace_with_gap,
            };
            assert_blocked(
                apply(
                    &mut editor,
                    &half_clip_window(protect_head, "reject"),
                    action.clone(),
                )
                .unwrap_err(),
                "Cut window",
            );
            assert_eq!(editor.timeline(), &before);
            let outcome = apply(
                &mut editor,
                &half_clip_window(protect_head, "split_at_boundary"),
                action,
            )
            .unwrap_or_else(|error| {
                panic!("head lock {protect_head}, gap {replace_with_gap}: {error:?}")
            });
            let split = &outcome.splits[0];
            let (protected, deleted, expected_start) = if protect_head {
                (&split.left_id, &split.right_id, 0.0)
            } else {
                (&split.right_id, &split.left_id, 4.0)
            };
            assert_eq!(protected, "crossing");
            assert!(editor.timeline().tracks.get_item(deleted).is_none());
            let (start, clip) = at(&editor, protected);
            assert_eq!((start, clip.duration()), (expected_start, 4.0));
            assert_eq!(clip.get_source_range().get_start_time(), expected_start);
            assert_eq!(at(&editor, "following").0, 8.0);
        }
    }
}

#[test]
fn replacing_a_crossing_clip_crops_the_incoming_media_to_the_writable_fragment() {
    for protect_head in [false, true] {
        let mut editor = editor(vec![track(
            "video",
            vec![video("crossing", 8.0), video("following", 2.0)],
        )]);
        let mut replacement = video("replacement", 8.0);
        replacement.set_source_range(TimeRange::new(8.0, 20.0));
        let outcome = apply(
            &mut editor,
            &half_clip_window(protect_head, "split_at_boundary"),
            EditAction::Replace {
                item_id: "crossing".into(),
                item: Box::new(replacement),
                synced_audio: vec![],
            },
        )
        .unwrap();
        let split = &outcome.splits[0];
        let id = if protect_head {
            &split.right_id
        } else {
            &split.left_id
        };
        let (start, replaced) = at(&editor, id);
        assert_eq!(replaced.get_source_range().get_start_time(), 20.0 + start);
        assert_eq!(replaced.duration(), 4.0);
        let (start, protected) = at(&editor, "crossing");
        assert_eq!(protected.get_source_range().get_start_time(), start);
        assert_eq!(protected.duration(), 4.0);
        assert_eq!(at(&editor, "following").0, 8.0);
    }
}

#[test]
fn trimming_and_resizing_a_crossing_clip_preserve_the_locked_frames() {
    for (protect_head, requested_start, requested_duration, start, duration) in
        [(false, 1.0, 2.0, 1.0, 2.0), (true, 2.0, 4.0, 4.0, 2.0)]
    {
        for action in [
            EditAction::Trim {
                item_id: "crossing".into(),
                source_start: requested_start,
                duration: requested_duration,
                from_start: true,
                push_following: false,
                with_sync_clips: false,
                clamp_to_media: false,
            },
            EditAction::Resize {
                item_id: "crossing".into(),
                start: requested_start,
                duration: requested_duration,
                overlap: OverlapPolicy::Override,
                clamp_to_media: false,
            },
        ] {
            let mut editor = editor(vec![track(
                "video",
                vec![video("crossing", 8.0), video("following", 2.0)],
            )]);
            let outcome = apply(
                &mut editor,
                &half_clip_window(protect_head, "split_at_boundary"),
                action.clone(),
            )
            .unwrap_or_else(|error| panic!("{action:?}: {error:?}"));
            let split = &outcome.splits[0];
            let id = if protect_head {
                &split.right_id
            } else {
                &split.left_id
            };
            let (actual, edited) = at(&editor, id);
            assert_eq!((actual, edited.duration()), (start, duration), "{action:?}");
            if matches!(action, EditAction::Trim { .. }) {
                assert_eq!(edited.get_source_range().get_start_time(), start);
            }
            let (actual, protected) = at(&editor, "crossing");
            assert_eq!(actual, if protect_head { 0.0 } else { 4.0 });
            assert_eq!(protected.get_source_range().get_start_time(), actual);
            assert_eq!(protected.duration(), 4.0);
            assert_eq!(at(&editor, "following").0, 8.0);
        }
    }
}

#[test]
fn a_split_requires_all_protected_ranges_to_keep_one_clip_id() {
    let mut editor = editor(vec![track("video", vec![video("crossing", 12.0)])]);
    let rules = json!([
        {"kind":"deny", "name":"Opening lock", "regions":[{"end_seconds":2.0}]},
        {"kind":"deny", "name":"Ending lock", "regions":[{"start_seconds":8.0,"end_seconds":10.0}]}
    ]);
    let split = |time| EditAction::Split {
        item_id: "crossing".into(),
        time,
    };
    let before = editor.timeline().clone();
    for mode in ["reject", "split_at_boundary"] {
        let policy = policy(rules.clone(), mode);
        for time in [2.0, 5.0, 8.0] {
            let error = apply(&mut editor, &policy, split(time)).unwrap_err();
            let EditError::EditPolicyViolation { violations, .. } = error else {
                panic!("expected a policy violation, got {error:?}");
            };
            for (name, range) in [("Opening lock", [0.0, 2.0]), ("Ending lock", [8.0, 10.0])] {
                assert!(
                    violations.iter().any(|v| {
                        v.rule_name.as_deref() == Some(name)
                            && v.item_id.as_deref() == Some("crossing")
                            && v.range_seconds == Some(range)
                    }),
                    "{violations:?}"
                );
            }
            assert_eq!(editor.timeline(), &before);
            assert_eq!(editor.revision(), EditRevision::default());
        }
    }

    let outcome = apply(
        &mut editor,
        &policy(rules, "split_at_boundary"),
        split(10.0),
    )
    .unwrap();
    let split = &outcome.splits[0];
    assert_eq!(split.left_id, "crossing");
    assert_ne!(split.left_id, split.right_id);
    assert_eq!(at(&editor, "crossing").1.duration(), 10.0);
    assert_eq!(at(&editor, &split.right_id).0, 10.0);
}

#[test]
fn matching_composite_scopes_allow_children_and_check_the_parent() {
    let nested = |id: &str, child_id: &str, fixed: bool| {
        let mut value = CompositeStack::new(
            vec![track("child-track", vec![video(child_id, 5.0)])],
            None,
            Some(id.into()),
        );
        if fixed {
            value.set_duration(5.0);
        }
        Item::Composite(value)
    };
    let mut editor = editor(vec![track(
        "video",
        vec![
            nested("A", "A-item", true),
            nested("Z", "Z-item", false),
            video("after", 2.0),
        ],
    )]);
    let policy = policy(
        json!([
            {"kind":"allow_only","name":"Nested assignment","regions":[{"composition_path":["A"]},{"composition_path":["Z"]}]}
        ]),
        "reject",
    );
    let mut apply_inside = |scope: &str, action: EditAction| {
        let revision = editor.revision();
        editor.apply(
            revision,
            &policy,
            &[EditCommand {
                composition_path: vec![scope.into()],
                action,
            }],
        )
    };
    apply_inside("A", enable("A-item", false)).unwrap();
    apply_inside("Z", enable("Z-item", false)).unwrap();
    let error = apply_inside("Z", delete("Z-item")).unwrap_err();
    assert_blocked(error, "Nested assignment");
    assert_eq!(at(&editor, "after").0, 10.0);
}

#[test]
fn a_transition_extends_the_footprint_past_the_editable_clip() {
    let mut editor = editor(vec![track(
        "video",
        vec![
            video("a", 4.0),
            Item::Transition(Transition::new(1.0, 1.0, None, Some("crossfade".into()))),
            video("b", 4.0),
        ],
    )]);
    let error = apply(&mut editor, &window(4.0, "reject"), enable("a", false)).unwrap_err();
    assert!(
        matches!(error, EditError::EditPolicyViolation { violations, .. }
        if violations.iter().any(|v| v.cause == EditCause::Transition))
    );
}

#[test]
fn linked_ripple_splits_audio_and_video_at_the_same_boundary() {
    let mut timeline = Timeline::default();
    let mut audio = track(
        "audio",
        vec![video("a-remove", 2.0), video("a-pinned", 8.0)],
    );
    audio.kind = TrackKind::Audio;
    timeline.tracks.children = vec![
        track(
            "video",
            vec![video("v-remove", 2.0), video("v-pinned", 8.0)],
        ),
        audio,
    ];
    timeline
        .tracks
        .sync_item(&["v-remove".into(), "a-remove".into()])
        .unwrap();
    timeline
        .tracks
        .sync_item(&["v-pinned".into(), "a-pinned".into()])
        .unwrap();
    let original_group = item_link_group_id(timeline.tracks.get_item("v-pinned").unwrap().2);
    let mut editor = TimelineEditor::new(timeline);
    let policy = policy(
        json!([
            {"kind":"deny", "name":"Audio handoff", "regions":[{"track_ids":["audio"], "start_seconds":6.0}]}
        ]),
        "split_at_boundary",
    );
    let outcome = apply(&mut editor, &policy, delete("v-remove")).unwrap();
    assert_eq!(outcome.splits.len(), 2);
    let (a_start, a) = at(&editor, "a-pinned");
    let (v_start, v) = at(&editor, "v-pinned");
    assert_eq!((a_start, v_start), (6.0, 6.0));
    assert_eq!(item_link_group_id(a), original_group);
    assert_eq!(item_link_group_id(v), original_group);
    let group = item_link_group_id(at(&editor, &outcome.splits[0].left_id).1);
    assert_ne!(group, original_group);
    assert_eq!(
        item_link_group_id(at(&editor, &outcome.splits[1].left_id).1),
        group
    );
}

#[test]
fn an_identity_lock_pins_the_clip_and_blocks_boundary_splits() {
    let mut editor = editor(vec![track(
        "video",
        vec![
            video("remove", 2.0),
            video("other", 2.0),
            video("locked", 6.0),
        ],
    )]);
    let policy = policy(
        json!([
            {"kind":"deny", "name":"Approved shot", "regions":[{"item_ids":["locked"]}]}
        ]),
        "split_at_boundary",
    );
    assert_blocked(
        apply(
            &mut editor,
            &policy,
            EditAction::Split {
                item_id: "locked".into(),
                time: 6.0,
            },
        )
        .unwrap_err(),
        "Approved shot",
    );
    apply(&mut editor, &policy, delete("remove")).unwrap();
    assert_eq!(at(&editor, "other").0, 0.0);
    assert_eq!(at(&editor, "locked").0, 4.0);
}

#[test]
fn cross_track_moves_check_source_and_destination() {
    let mut editor = editor(vec![
        track("A", vec![video("cut", 2.0)]),
        track("B", vec![]),
    ]);
    let policy = policy(
        json!([
            {"kind":"deny", "name":"Keep B empty", "regions":[{"track_ids":["B"], "end_seconds":4.0}]}
        ]),
        "reject",
    );
    let move_to = |time| EditAction::Move {
        item_id: "cut".into(),
        track_id: "B".into(),
        time,
        replace_with_gap: true,
        overlap: OverlapPolicy::Override,
        insert: InsertPolicy::SplitAndInsert,
    };
    assert_blocked(
        apply(&mut editor, &policy, move_to(3.0)).unwrap_err(),
        "Keep B empty",
    );
    apply(&mut editor, &policy, move_to(4.0)).unwrap();
    assert_eq!(at(&editor, "cut").0, 4.0);
}

fn move_clip(item_id: &str, track_id: &str, time: f64) -> EditAction {
    EditAction::Move {
        item_id: item_id.into(),
        track_id: track_id.into(),
        time,
        replace_with_gap: true,
        overlap: OverlapPolicy::Override,
        insert: InsertPolicy::SplitAndInsert,
    }
}

#[test]
fn move_trims_the_landing_and_preserves_a_crossing_destination_clip() {
    let mut editor = editor(vec![track(
        "video",
        vec![
            video("moving", 2.0),
            Item::Gap(Gap::make_gap(5.0)),
            video("crosses", 3.0),
            video("outro", 2.0),
        ],
    )]);
    let before = editor.timeline().clone();
    let action = move_clip("moving", "video", 7.5);
    assert_blocked(
        apply(&mut editor, &window(8.0, "reject"), action.clone()).unwrap_err(),
        "Cut window",
    );
    assert_eq!(editor.timeline(), &before);

    let outcome = apply(&mut editor, &window(8.0, "split_at_boundary"), action).unwrap();
    let trim = &outcome.trimmed_moves[0];
    assert_eq!(trim.item_id, "moving");
    assert_eq!(trim.requested_range_seconds, [7.5, 9.5]);
    assert_eq!(trim.retained_range_seconds, [7.5, 8.0]);
    assert_eq!(at(&editor, "moving").0, 7.5);
    assert_eq!(at(&editor, "moving").1.duration(), 0.5);
    assert_eq!(at(&editor, "crosses").0, 8.0);
    assert_eq!(
        at(&editor, "crosses").1.get_source_range().get_start_time(),
        1.0
    );
    assert_eq!(at(&editor, "outro").0, 10.0);
}

#[test]
fn moving_across_a_lower_boundary_advances_the_retained_source() {
    let mut moving = video("moving", 2.0);
    moving.set_source_range(TimeRange::new(2.0, 5.0));
    let mut editor = editor(vec![
        track("source", vec![Item::Gap(Gap::make_gap(5.0)), moving]),
        track("dest", vec![video("intro", 3.0)]),
    ]);
    let policy = policy(
        json!([{"kind":"deny", "name":"Approved intro", "regions":[{"track_ids":["dest"], "end_seconds":3.0}]}]),
        "split_at_boundary",
    );
    let outcome = apply(&mut editor, &policy, move_clip("moving", "dest", 2.0)).unwrap();
    assert_eq!(outcome.trimmed_moves[0].retained_range_seconds, [3.0, 4.0]);
    assert_eq!(at(&editor, "moving").0, 3.0);
    assert_eq!(
        at(&editor, "moving").1.get_source_range().get_start_time(),
        6.0
    );
    assert_eq!(at(&editor, "moving").1.duration(), 1.0);
    assert_eq!(at(&editor, "intro").0, 0.0);
    assert_eq!(at(&editor, "intro").1.duration(), 3.0);
}

#[test]
fn a_push_uses_the_retained_start_when_the_drop_begins_in_locked_time() {
    let mut editor = editor(vec![
        track("source", vec![video("moving", 2.0)]),
        track("dest", vec![video("intro", 3.0), video("editable", 2.0)]),
    ]);
    let policy = policy(
        json!([{"kind":"deny", "name":"Approved intro", "regions":[{"track_ids":["dest"], "end_seconds":3.0}]}]),
        "split_at_boundary",
    );
    let action = EditAction::Move {
        item_id: "moving".into(),
        track_id: "dest".into(),
        time: 2.0,
        replace_with_gap: true,
        overlap: OverlapPolicy::Push,
        insert: InsertPolicy::SplitAndInsert,
    };
    let outcome = apply(&mut editor, &policy, action).unwrap();
    assert_eq!(outcome.trimmed_moves[0].retained_range_seconds, [3.0, 4.0]);
    assert_eq!(at(&editor, "intro").0, 0.0);
    assert_eq!(at(&editor, "intro").1.duration(), 3.0);
    assert_eq!(at(&editor, "editable").0, 4.0);
}

#[test]
fn a_move_with_no_writable_landing_or_source_is_rejected() {
    for (start, target) in [(0.0, 6.0), (6.0, 2.0), (5.0, 9.0)] {
        let mut editor = editor(vec![track(
            "video",
            vec![Item::Gap(Gap::make_gap(start)), video("moving", 2.0)],
        )]);
        let before = editor.timeline().clone();
        assert_blocked(
            apply(
                &mut editor,
                &window(6.0, "split_at_boundary"),
                move_clip("moving", "video", target),
            )
            .unwrap_err(),
            "Cut window",
        );
        assert_eq!(editor.timeline(), &before);
    }
}

#[test]
fn dragging_a_crossing_clip_left_moves_only_its_editable_head() {
    for overlap in [OverlapPolicy::Override, OverlapPolicy::Push] {
        for replace_with_gap in [true, false] {
            let mut editor = editor(vec![track(
                "video",
                vec![
                    video("intro", 5.0),
                    Item::Gap(Gap::make_gap(2.0)),
                    video("crossing", 3.0),
                    video("outro", 2.0),
                ],
            )]);
            let before = editor.timeline().clone();
            let action = EditAction::Move {
                item_id: "crossing".into(),
                track_id: "video".into(),
                time: 6.0,
                replace_with_gap,
                overlap,
                insert: InsertPolicy::SplitAndInsert,
            };
            assert_blocked(
                apply(&mut editor, &window(8.0, "reject"), action.clone()).unwrap_err(),
                "Cut window",
            );
            assert_eq!(editor.timeline(), &before);
            let outcome = apply(&mut editor, &window(8.0, "split_at_boundary"), action)
                .unwrap_or_else(|error| panic!("{overlap:?}, gap {replace_with_gap}: {error:?}"));
            assert_eq!(outcome.splits.len(), 1);
            let split = &outcome.splits[0];
            assert_eq!((split.original_id.as_str(), split.time), ("crossing", 8.0));
            assert_eq!(split.right_id, "crossing");
            let (start, moved) = at(&editor, &split.left_id);
            assert_eq!((start, moved.duration()), (6.0, 1.0));
            assert_eq!(moved.get_source_range().get_start_time(), 0.0);
            let (start, protected) = at(&editor, "crossing");
            assert_eq!((start, protected.duration()), (8.0, 2.0));
            assert_eq!(protected.get_source_range().get_start_time(), 1.0);
            assert_eq!(at(&editor, "outro").0, 10.0);
        }
    }
}

#[test]
fn moving_an_editable_source_after_a_lock_can_also_trim_the_landing() {
    let mut editor = editor(vec![
        track("source", vec![video("crossing", 4.0)]),
        track(
            "dest",
            vec![Item::Gap(Gap::make_gap(4.0)), video("pinned", 2.0)],
        ),
    ]);
    let policy = policy(
        json!([
            {"kind":"allow_only", "name":"Cut window", "regions":[
                {"track_ids":["source"], "start_seconds":1.0, "end_seconds":4.0},
                {"track_ids":["dest"], "end_seconds":4.0}
            ]}
        ]),
        "split_at_boundary",
    );
    let outcome = apply(&mut editor, &policy, move_clip("crossing", "dest", 2.0)).unwrap();
    let [split] = outcome.splits.as_slice() else {
        panic!("expected one source split: {:?}", outcome.splits);
    };
    assert_eq!(split.time, 1.0);
    assert_eq!(split.left_id, "crossing");
    assert_eq!(at(&editor, "crossing").0, 0.0);
    assert_eq!(at(&editor, "crossing").1.duration(), 1.0);
    let (start, moved) = at(&editor, &split.right_id);
    assert_eq!((start, moved.duration()), (3.0, 1.0));
    assert_eq!(moved.get_source_range().get_start_time(), 1.0);
    assert_eq!(outcome.trimmed_moves[0].item_id, split.right_id);
    assert_eq!(outcome.trimmed_moves[0].retained_range_seconds, [3.0, 4.0]);
    assert_eq!(at(&editor, "pinned").0, 4.0);
}

#[test]
fn automatic_edits_cannot_split_a_clip_between_locks() {
    let mut editor = editor(vec![
        track("video", vec![video("crossing", 12.0)]),
        track("other", vec![video("moving", 2.0)]),
    ]);
    let policy = policy(
        json!([
            {"kind":"allow_only", "name":"Cut window", "regions":[
                {"track_ids":["video"],"start_seconds":2.0,"end_seconds":8.0},
                {"track_ids":["other"]}
            ]}
        ]),
        "split_at_boundary",
    );
    let before = editor.timeline().clone();
    for action in [
        move_clip("crossing", "other", 1.0),
        move_clip("moving", "video", 4.0),
        enable("crossing", false),
        delete("crossing"),
        EditAction::SetItemEffects {
            item_id: "crossing".into(),
            effects: vec![TellersEffect::new("Blur").to_effect()],
        },
        EditAction::Insert {
            track_id: "video".into(),
            time: 4.0,
            item: Box::new(video("incoming", 2.0)),
            overlap: OverlapPolicy::Override,
            insert: InsertPolicy::SplitAndInsert,
            synced_audio: vec![],
        },
        push("incoming", 4.0, 2.0),
    ] {
        let error = apply(&mut editor, &policy, action.clone())
            .expect_err(&format!("{action:?} must preserve the locked clip ID"));
        assert_blocked(error, "Cut window");
        assert_eq!(editor.timeline(), &before);
        assert_eq!(editor.revision(), EditRevision::default());
    }
}

#[test]
fn placement_respects_every_snap_and_overlap_policy_at_a_time_boundary() {
    let modes = [
        (InsertPolicy::SplitAndInsert, 6.5, 6.5),
        (InsertPolicy::InsertBefore, 6.0, 5.0),
        (InsertPolicy::InsertAfter, 4.7, 5.0),
        (InsertPolicy::InsertBeforeOrAfter, 4.8, 5.0),
    ];
    for (insert, time, landed) in modes {
        for overlap in [OverlapPolicy::Override, OverlapPolicy::Push] {
            let make_editor = || {
                editor(vec![
                    track("source", vec![video("move", 4.0)]),
                    track(
                        "video",
                        vec![
                            video("early", 5.0),
                            Item::Gap(Gap::make_gap(3.0)),
                            video("pinned", 2.0),
                        ],
                    ),
                ])
            };
            let actions = [
                EditAction::Insert {
                    item: Box::new(video("add", 4.0)),
                    track_id: "video".into(),
                    time,
                    overlap,
                    insert,
                    synced_audio: vec![],
                },
                EditAction::Move {
                    item_id: "move".into(),
                    track_id: "video".into(),
                    time,
                    replace_with_gap: true,
                    overlap,
                    insert,
                },
                EditAction::Move {
                    item_id: "move".into(),
                    track_id: "video".into(),
                    time,
                    replace_with_gap: false,
                    overlap,
                    insert,
                },
            ];
            for action in actions {
                let id = if matches!(action, EditAction::Move { .. }) {
                    "move"
                } else {
                    "add"
                };
                let mut editor = make_editor();
                let before = editor.timeline().clone();
                let pinned = at(&editor, "pinned").1.clone();
                let rules = json!([
                    {"kind":"deny", "name":"Pinned tail", "regions":[{"track_ids":["video"], "start_seconds":8.0}]}
                ]);
                assert_blocked(
                    apply(
                        &mut editor,
                        &policy(rules.clone(), "reject"),
                        action.clone(),
                    )
                    .unwrap_err(),
                    "Pinned tail",
                );
                assert_eq!(editor.timeline(), &before);
                let outcome = apply(
                    &mut editor,
                    &policy(rules, "split_at_boundary"),
                    action.clone(),
                )
                .unwrap_or_else(|error| panic!("{insert:?}, {overlap:?}, {action:?}: {error:?}"));
                let trim = outcome
                    .trimmed_insertions
                    .first()
                    .or(outcome.trimmed_moves.first())
                    .unwrap();
                assert_eq!(trim.requested_range_seconds, [landed, landed + 4.0]);
                assert_eq!(trim.retained_range_seconds, [landed, 8.0]);
                let (start, placed) = at(&editor, id);
                assert_eq!((start, placed.duration()), (landed, 8.0 - landed));
                assert_eq!(at(&editor, "pinned"), (8.0, &pinned));
            }
        }
    }
}

#[test]
fn insertions_stop_at_an_individually_locked_clip() {
    for overlap in [OverlapPolicy::Override, OverlapPolicy::Push] {
        let mut editor = editor(vec![track(
            "video",
            vec![Item::Gap(Gap::make_gap(4.0)), video("approved", 2.0)],
        )]);
        let protected = at(&editor, "approved").1.clone();
        let rules = json!([
            {"kind":"deny", "name":"Approved clip", "regions":[{"item_ids":["approved"]}]}
        ]);
        let action = EditAction::Insert {
            track_id: "video".into(),
            time: 3.0,
            item: Box::new(video("incoming", 2.0)),
            overlap,
            insert: InsertPolicy::SplitAndInsert,
            synced_audio: vec![],
        };
        assert_blocked(
            apply(
                &mut editor,
                &policy(rules.clone(), "reject"),
                action.clone(),
            )
            .unwrap_err(),
            "Approved clip",
        );
        let outcome = apply(&mut editor, &policy(rules, "split_at_boundary"), action).unwrap();
        assert_eq!(
            outcome.trimmed_insertions[0].retained_range_seconds,
            [3.0, 4.0]
        );
        assert_eq!(at(&editor, "approved"), (4.0, &protected));
    }
}

#[test]
fn overriding_inside_a_window_preserves_a_crossing_destination_clip() {
    let policy = policy(
        json!([
            {"kind":"deny", "name":"Protected tail", "regions":[{"track_ids":["dest"], "start_seconds":8.0}]}
        ]),
        "split_at_boundary",
    );
    for time in [6.0, 5.0] {
        for action in [
            move_clip("incoming", "dest", time),
            EditAction::Insert {
                track_id: "dest".into(),
                time,
                item: Box::new(video("incoming", 2.0)),
                overlap: OverlapPolicy::Override,
                insert: InsertPolicy::SplitAndInsert,
                synced_audio: vec![],
            },
        ] {
            let source = if matches!(action, EditAction::Move { .. }) {
                vec![video("incoming", 2.0)]
            } else {
                vec![]
            };
            let mut editor = editor(vec![
                track("source", source),
                track("dest", vec![video("crosses", 10.0)]),
            ]);
            let outcome = apply(&mut editor, &policy, action).unwrap();
            assert!(outcome.trimmed_moves.is_empty());
            assert!(outcome.trimmed_insertions.is_empty());
            assert_eq!(at(&editor, "incoming").0, time);
            let (start, protected) = at(&editor, "crosses");
            assert_eq!((start, protected.duration()), (8.0, 2.0));
            assert_eq!(protected.get_source_range().get_start_time(), 8.0);
        }
    }
}

#[test]
fn a_synced_insertion_trims_to_its_audio_tracks_writable_window() {
    let mut timeline = Timeline::default();
    timeline.tracks.children = vec![track("video", vec![])];
    timeline
        .tracks
        .insert_item_at_time_by_id(
            "video",
            0.0,
            video("first-picture", 2.0),
            OverlapPolicy::Override,
            InsertPolicy::SplitAndInsert,
            Some(vec![video("first-sound", 2.0)]),
            None,
        )
        .unwrap();
    let (audio_index, _, _) = timeline.tracks.get_item("first-sound").unwrap();
    let audio_track_id = timeline.tracks.children[audio_index].get_id().unwrap();
    let rules = json!([
        {"kind":"allow_only", "name":"Picture handoff", "regions":[{"end_seconds":9.0}]},
        {"kind":"deny", "name":"Audio handoff", "regions":[{"track_ids":[audio_track_id], "start_seconds":8.0}]}
    ]);
    for overlap in [OverlapPolicy::Override, OverlapPolicy::Push] {
        let mut editor = TimelineEditor::new(timeline.clone());
        let action = EditAction::Insert {
            track_id: "video".into(),
            time: 7.0,
            item: Box::new(video("new-picture", 3.0)),
            overlap,
            insert: InsertPolicy::SplitAndInsert,
            synced_audio: vec![video("new-sound", 3.0)],
        };
        assert_blocked(
            apply(
                &mut editor,
                &policy(rules.clone(), "reject"),
                action.clone(),
            )
            .unwrap_err(),
            "Picture handoff",
        );
        assert_eq!(editor.timeline(), &timeline);
        let outcome = apply(
            &mut editor,
            &policy(rules.clone(), "split_at_boundary"),
            action,
        )
        .unwrap_or_else(|error| panic!("{overlap:?}: {error:?}"));
        let trim = &outcome.trimmed_insertions[0];
        assert_eq!(trim.requested_range_seconds, [7.0, 10.0]);
        assert_eq!(trim.retained_range_seconds, [7.0, 8.0]);
        let (start, picture) = at(&editor, "new-picture");
        assert_eq!((start, picture.duration()), (7.0, 1.0));
        let (start, sound) = at(&editor, "new-sound");
        assert_eq!((start, sound.duration()), (7.0, 1.0));
        assert!(item_link_group_id(sound).is_some());
        assert_eq!(item_link_group_id(sound), item_link_group_id(picture));
    }
}

#[test]
fn a_synced_move_trims_both_channels_to_their_shared_window() {
    let mut audio = track("audio", vec![video("sound", 2.0)]);
    audio.kind = TrackKind::Audio;
    let mut timeline = Timeline::default();
    timeline.tracks.children = vec![track("video", vec![video("picture", 2.0)]), audio];
    timeline
        .tracks
        .sync_item(&["picture".into(), "sound".into()])
        .unwrap();
    let policy = policy(
        json!([
            {"kind":"allow_only", "name":"Cut window", "regions":[{"end_seconds":8.0}]},
            {"kind":"deny", "name":"Audio handoff", "regions":[{"track_ids":["audio"], "start_seconds":7.5}]}
        ]),
        "split_at_boundary",
    );
    let mut editor = TimelineEditor::new(timeline);
    let outcome = apply(&mut editor, &policy, move_clip("picture", "video", 7.0)).unwrap();
    assert_eq!(outcome.trimmed_moves[0].retained_range_seconds, [7.0, 7.5]);
    let (a_start, sound) = at(&editor, "sound");
    let (v_start, picture) = at(&editor, "picture");
    assert_eq!((a_start, v_start), (7.0, 7.0));
    assert_eq!((sound.duration(), picture.duration()), (0.5, 0.5));
    assert!(item_link_group_id(sound).is_some());
    assert_eq!(item_link_group_id(sound), item_link_group_id(picture));
}

#[test]
fn a_source_move_splits_both_channels_when_only_the_audio_crosses_a_lock() {
    let make_items = |id| vec![Item::Gap(Gap::make_gap(5.0)), video(id, 3.0)];
    let mut audio = track("audio", make_items("sound"));
    audio.kind = TrackKind::Audio;
    let mut timeline = Timeline::default();
    timeline.tracks.children = vec![track("video", make_items("picture")), audio];
    timeline
        .tracks
        .sync_item(&["picture".into(), "sound".into()])
        .unwrap();
    let mut editor = TimelineEditor::new(timeline);
    let policy = policy(
        json!([
            {"kind":"deny", "name":"Audio handoff", "regions":[{"track_ids":["audio"],"start_seconds":6.0}]}
        ]),
        "split_at_boundary",
    );
    let outcome = apply(&mut editor, &policy, move_clip("picture", "video", 3.0)).unwrap();
    assert_eq!(outcome.splits.len(), 2);
    let sound = outcome
        .splits
        .iter()
        .find(|split| split.original_id == "sound")
        .unwrap();
    assert_eq!(sound.right_id, "sound");
    let (start, protected) = at(&editor, "sound");
    assert_eq!((start, protected.duration()), (6.0, 2.0));
    assert_eq!(protected.get_source_range().get_start_time(), 1.0);
    let (_, audio) = at(&editor, &sound.left_id);
    let (start, picture) = at(&editor, "picture");
    assert_eq!(
        (start, audio.duration(), picture.duration()),
        (3.0, 1.0, 1.0)
    );
    assert!(item_link_group_id(audio).is_some());
    assert_eq!(item_link_group_id(audio), item_link_group_id(picture));
    assert_ne!(item_link_group_id(audio), item_link_group_id(protected));
}

#[test]
fn clip_edits_keep_linked_audio_and_video_at_a_shared_boundary() {
    let mut audio = track("audio", vec![video("sound", 8.0)]);
    audio.kind = TrackKind::Audio;
    let mut timeline = Timeline::default();
    timeline.tracks.children = vec![track("video", vec![video("picture", 8.0)]), audio];
    timeline
        .tracks
        .sync_item(&["picture".into(), "sound".into()])
        .unwrap();
    let policy = policy(
        json!([
            {"kind":"deny", "name":"Picture lock", "regions":[{"track_ids":["video"],"start_seconds":6.0}]},
            {"kind":"deny", "name":"Audio lock", "regions":[{"track_ids":["audio"],"start_seconds":4.0}]}
        ]),
        "split_at_boundary",
    );
    for action in [
        EditAction::SetItemEffects {
            item_id: "picture".into(),
            effects: vec![TellersEffect::new("Blur").to_effect()],
        },
        EditAction::SetItemEnabled {
            item_id: "picture".into(),
            enabled: false,
            with_sync_clips: true,
        },
        delete("picture"),
    ] {
        let mut editor = TimelineEditor::new(timeline.clone());
        let outcome = apply(&mut editor, &policy, action.clone())
            .unwrap_or_else(|error| panic!("{action:?}: {error:?}"));
        assert_eq!(outcome.splits.len(), 2);
        for split in &outcome.splits {
            assert_eq!(split.time, 4.0);
            assert_eq!(split.right_id, split.original_id);
            let (start, clip) = at(&editor, &split.right_id);
            assert_eq!((start, clip.duration()), (4.0, 4.0));
            assert_eq!(clip.get_source_range().get_start_time(), 4.0);
            assert!(clip.get_enabled());
            assert!(clip.get_effects().is_empty());
            match action {
                EditAction::Delete { .. } => {
                    assert!(editor.timeline().tracks.get_item(&split.left_id).is_none())
                }
                EditAction::SetItemEnabled { .. } => {
                    assert!(!at(&editor, &split.left_id).1.get_enabled())
                }
                EditAction::SetItemEffects { .. } => {
                    let effects = at(&editor, &split.left_id).1.get_effects();
                    assert_eq!(effects.len(), usize::from(split.original_id == "picture"));
                }
                _ => unreachable!(),
            }
        }
        assert_eq!(
            item_link_group_id(at(&editor, "picture").1),
            item_link_group_id(at(&editor, "sound").1)
        );
    }
}

#[test]
fn a_ripple_move_removes_the_full_source_slot_and_keeps_both_tails_pinned() {
    let mut editor = editor(vec![
        track(
            "source",
            vec![
                video("moving", 2.0),
                video("following", 2.0),
                Item::Gap(Gap::make_gap(4.0)),
                video("source-tail", 2.0),
            ],
        ),
        track(
            "dest",
            vec![Item::Gap(Gap::make_gap(8.0)), video("dest-tail", 2.0)],
        ),
    ]);
    let policy = policy(
        json!([{"kind":"allow_only", "name":"Cut window", "regions":[{"end_seconds":8.0}]}]),
        "split_at_boundary",
    );
    let action = EditAction::Move {
        item_id: "moving".into(),
        track_id: "dest".into(),
        time: 7.0,
        replace_with_gap: false,
        overlap: OverlapPolicy::Push,
        insert: InsertPolicy::SplitAndInsert,
    };
    let outcome = apply(&mut editor, &policy, action).unwrap();
    assert_eq!(outcome.trimmed_moves[0].retained_range_seconds, [7.0, 8.0]);
    assert_eq!(at(&editor, "following").0, 0.0);
    assert_eq!(at(&editor, "source-tail").0, 8.0);
    assert_eq!(at(&editor, "dest-tail").0, 8.0);
}

#[test]
fn a_move_can_trim_at_the_start_of_an_individually_locked_clip() {
    let mut editor = editor(vec![
        track("source", vec![video("moving", 2.0)]),
        track(
            "dest",
            vec![Item::Gap(Gap::make_gap(4.0)), video("approved", 2.0)],
        ),
    ]);
    let protected = at(&editor, "approved").1.clone();
    let rules = json!([
        {"kind":"deny", "name":"Approved clip", "regions":[{"item_ids":["approved"]}]}
    ]);
    let action = move_clip("moving", "dest", 3.0);
    assert_blocked(
        apply(
            &mut editor,
            &policy(rules.clone(), "reject"),
            action.clone(),
        )
        .unwrap_err(),
        "Approved clip",
    );
    let outcome = apply(&mut editor, &policy(rules, "split_at_boundary"), action).unwrap();
    assert_eq!(outcome.trimmed_moves[0].retained_range_seconds, [3.0, 4.0]);
    assert_eq!(at(&editor, "approved"), (4.0, &protected));
}

#[test]
fn trimming_a_group_move_keeps_other_members_at_their_resolved_positions() {
    let mut timeline = Timeline::default();
    timeline.tracks.children = vec![
        track(
            "picture",
            vec![Item::Gap(Gap::make_gap(2.0)), video("moving", 2.0)],
        ),
        track("overlay", vec![video("graphic", 1.0)]),
    ];
    timeline
        .tracks
        .group_item(&["moving".into(), "graphic".into()])
        .unwrap();
    let mut editor = TimelineEditor::new(timeline);
    let policy = policy(
        json!([{"kind":"allow_only", "name":"Cut window", "regions":[{"end_seconds":8.0}]}]),
        "split_at_boundary",
    );
    let outcome = apply(&mut editor, &policy, move_clip("moving", "picture", 7.0)).unwrap();
    assert_eq!(outcome.trimmed_moves[0].retained_range_seconds, [7.0, 8.0]);
    assert_eq!(at(&editor, "graphic").0, 5.0);
    assert_eq!(at(&editor, "graphic").1.duration(), 1.0);
}

#[test]
fn root_locks_project_through_a_composites_source_window() {
    let composite = CompositeStack::new(
        vec![track(
            "child",
            vec![video("hidden", 2.0), video("visible", 2.0)],
        )],
        None,
        Some("A".into()),
    );
    let mut composite = composite;
    composite.source_range = Some(TimeRange::new(2.0, 2.0));
    let mut editor = editor(vec![track(
        "video",
        vec![Item::Gap(Gap::make_gap(10.0)), Item::Composite(composite)],
    )]);
    let policy = policy(
        json!([
            {"kind":"deny", "name":"Root window", "regions":[{"track_ids":["video"], "start_seconds":10.0, "end_seconds":12.0}]},
            {"kind":"allow_only", "name":"Nested assignment", "regions":[{"composition_path":["A"]}]}
        ]),
        "reject",
    );
    let command = |id| EditCommand {
        composition_path: vec!["A".into()],
        action: enable(id, false),
    };
    editor
        .apply(editor.revision(), &policy, &[command("hidden")])
        .unwrap();
    assert_blocked(
        editor
            .apply(editor.revision(), &policy, &[command("visible")])
            .unwrap_err(),
        "Root window",
    );
}

#[test]
fn the_composite_clip_editor_respects_a_root_lock_through_an_automatic_split() {
    let composite = CompositeStack::new(
        vec![track("child-track", vec![video("child", 8.0)])],
        None,
        Some("composition".into()),
    );
    let mut editor = editor(vec![track(
        "video",
        vec![Item::Gap(Gap::make_gap(10.0)), Item::Composite(composite)],
    )]);
    let command = EditCommand {
        composition_path: vec!["composition".into()],
        action: EditAction::EditCompositeItem {
            item_id: "child".into(),
            edit: CompositeItemEdit {
                effects: Some(vec![CompositeItemEffect {
                    name: "Blur".into(),
                    parameters: serde_json::Map::new(),
                }]),
                ..CompositeItemEdit::default()
            },
        },
    };
    let outcome = editor
        .apply(
            editor.revision(),
            &window(14.0, "split_at_boundary"),
            &[command],
        )
        .unwrap();
    let split = &outcome.splits[0];
    assert_eq!(split.time, 4.0);
    assert_eq!(split.right_id, "child");
    let stack = &editor.timeline().tracks;
    let protected = stack.get_nested_item("child").unwrap();
    assert!(protected.get_effects().is_empty());
    assert_eq!(protected.get_source_range().get_start_time(), 4.0);
    let effects = stack.get_nested_item(&split.left_id).unwrap().get_effects();
    assert_eq!(effects[0].effect_name, "tellers.ai.Blur");
    assert_eq!(at(&editor, "composition").0, 10.0);
    assert_eq!(at(&editor, "composition").1.duration(), 8.0);
}

#[test]
fn modifying_a_matte_source_can_violate_a_lock_on_the_dependent_clip() {
    let mut dependent = video("approved", 4.0);
    dependent.set_effects(vec![TellersEffect::new("TrackMatte")
        .with_parameter("track", "matte")
        .to_effect()]);
    let mut editor = editor(vec![
        track("matte", vec![video("source", 4.0)]),
        track("video", vec![dependent]),
    ]);
    let policy = policy(
        json!([
            {"kind":"deny", "name":"Approved composite output", "regions":[{"item_ids":["approved"]}]}
        ]),
        "reject",
    );
    let error = apply(&mut editor, &policy, enable("source", false)).unwrap_err();
    assert!(
        matches!(error, EditError::EditPolicyViolation { violations, .. }
        if violations.iter().any(|v| v.cause == EditCause::Dependency))
    );
}
