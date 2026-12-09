mod common;

use common::*;
use serde_json::json;
use tellers_timeline_core::{check_change, EditCause, EditError, EditPolicy};

fn video(id: &str, duration: f64) -> Item {
    Item::Clip(clip(duration, Some(id)))
}

fn timeline(tracks: Vec<(&str, Vec<Item>)>) -> Timeline {
    let mut timeline = Timeline::default();
    timeline.tracks.children = tracks
        .into_iter()
        .map(|(id, items)| {
            let mut track = Track::new(TrackKind::Video, Some(id.into()));
            track.items = items;
            track
        })
        .collect();
    timeline
}

fn policy(rules: serde_json::Value) -> EditPolicy {
    serde_json::from_value(json!({"rules": rules})).unwrap()
}

fn locked_b_after_ten() -> EditPolicy {
    policy(json!([
        {"id":"lock-1", "name":"Ana's lock", "kind":"deny",
         "regions":[{"track_ids":["B"], "start_seconds":10.0}]}
    ]))
}

fn before() -> Timeline {
    timeline(vec![
        ("A", vec![video("a1", 5.0), video("a2", 5.0)]),
        ("B", vec![video("b1", 5.0), video("b2", 5.0), video("b3", 5.0)]),
    ])
}

fn violation_causes(error: EditError, rule_id: &str) -> Vec<EditCause> {
    let EditError::ChangePolicyViolation { violations } = error else {
        panic!("expected a change policy violation, got {error:?}");
    };
    assert!(violations.iter().all(|v| v.rule_id == rule_id), "{violations:?}");
    violations.into_iter().map(|v| v.cause).collect()
}

#[test]
fn an_empty_policy_or_an_unchanged_timeline_passes() {
    let before = before();
    let mut after = before.clone();
    after.tracks.children[1].items.remove(2);
    assert_eq!(check_change(&before, &after, &EditPolicy::default()), Ok(()));
    assert_eq!(check_change(&before, &before, &locked_b_after_ten()), Ok(()));
}

#[test]
fn edits_outside_the_locked_zone_pass() {
    let before = before();
    let mut after = before.clone();
    // Another track, and B before the locked zone without moving later clips.
    after.tracks.children[0].items.remove(1);
    after.tracks.children[1].items[0] = Item::Gap(Gap::make_gap(5.0));
    assert_eq!(check_change(&before, &after, &locked_b_after_ten()), Ok(()));
}

#[test]
fn a_write_inside_the_locked_zone_is_blocked() {
    let before = before();
    let mut after = before.clone();
    after.tracks.children[1].items[2] = Item::Gap(Gap::make_gap(5.0));
    let error = check_change(&before, &after, &locked_b_after_ten()).unwrap_err();
    assert!(error.to_string().contains("Ana's lock"), "{error}");
    assert!(violation_causes(error, "lock-1").contains(&EditCause::Direct));
}

#[test]
fn a_ripple_that_moves_locked_material_is_blocked() {
    let before = before();
    let mut after = before.clone();
    // Deleting b1 without a gap pulls b3 out of its locked place.
    after.tracks.children[1].items.remove(0);
    let error = check_change(&before, &after, &locked_b_after_ten()).unwrap_err();
    assert!(!violation_causes(error, "lock-1").is_empty());
}

#[test]
fn allow_only_rules_scope_the_whole_change() {
    let before = before();
    let scope = policy(json!([
        {"id":"agent-scope", "kind":"allow_only", "regions":[{"track_ids":["A"]}]}
    ]));
    let mut inside = before.clone();
    inside.tracks.children[0].items.remove(1);
    assert_eq!(check_change(&before, &inside, &scope), Ok(()));
    let mut outside = before.clone();
    outside.tracks.children[1].items[0] = Item::Gap(Gap::make_gap(5.0));
    violation_causes(check_change(&before, &outside, &scope).unwrap_err(), "agent-scope");
}

#[test]
fn a_rule_on_a_missing_track_is_an_invalid_policy() {
    let gone = policy(json!([
        {"id":"stale", "kind":"deny", "regions":[{"track_ids":["Z"]}]}
    ]));
    let error = check_change(&before(), &before(), &gone).unwrap_err();
    assert!(matches!(error, EditError::InvalidPolicy { ref rule_id, .. } if rule_id == "stale"));
}
