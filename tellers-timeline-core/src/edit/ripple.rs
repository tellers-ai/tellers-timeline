//! Bound a staged ripple at a protected boundary. Reattach a tail only when
//! the existing editor moved that tail as a unit. The requested edit and
//! its other writes stay in the prefix and go through the full policy check.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::{
    item_link_group_id, metadata::set_sync_offset, stack_methods::set_resolve_sync_clips_id, Gap,
    IdMetadataExt, Item, MetadataExt, Seconds, Timeline, Track,
};

use super::{
    changes::{check_split, placements, plain_gap, split_ids_are_unique, ProtectedFragment},
    item_id, locate_scope, locate_scope_mut,
    policy::{Ancestor, EPS},
    site, track_id, EditAction, EditCause, EditCommand, EditPolicy, EditSplit, EditViolation,
};

pub(super) fn bound(
    before: &Timeline,
    draft: &mut Timeline,
    policy: &EditPolicy,
    command: &EditCommand,
    inserted: &[String],
    violations: &[EditViolation],
) -> Option<Vec<EditSplit>> {
    if !command.action.may_ripple() {
        return None;
    }
    let mut scopes = BTreeMap::<_, BTreeSet<_>>::new();
    for violation in violations {
        if matches!(
            violation.cause,
            EditCause::Ripple | EditCause::ParentResize | EditCause::Transition
        ) {
            scopes
                .entry(violation.composition_path.clone())
                .or_default()
                .insert(violation.track_id.as_deref()?);
        }
    }
    if scopes.is_empty() {
        return None;
    }

    let requested = requested_writes(before, draft, command, inserted)?;
    let mut splits = Vec::new();
    // Work outward. Repairing a composite's own tracks can affect its extent.
    for (path, blocked_tracks) in scopes.into_iter().rev() {
        let (original, ancestors) = locate_scope(&before.tracks.children, &path)?;
        let (staged, _) = locate_scope(&draft.tracks.children, &path)?;
        let cuts = cuts_for_scope(
            command,
            &path,
            &ancestors,
            original,
            staged,
            policy,
            blocked_tracks,
        )?;
        let mut next_sync_id = staged
            .iter()
            .flat_map(|track| &track.items)
            .filter_map(item_link_group_id)
            .max()
            .unwrap_or(0);
        let tracks = locate_scope_mut(&mut draft.tracks.children, &path)?;
        let mut split_groups = HashMap::new();
        for (index, cut) in cuts {
            let id = track_id(&original[index])?;
            let target = tracks
                .iter_mut()
                .find(|track| track_id(track) == Some(id))?;
            let orig = &original[index];
            if let Some(placed) = placements(orig)
                .find(|p| p.span.start + EPS < cut.time && p.span.end > cut.time + EPS)
            {
                if matches!(placed.item, Item::Clip(_)) {
                    let protected = check_split(
                        policy,
                        site(&ancestors, orig, Some(placed.item)),
                        placed.span,
                        cut.time,
                    )
                    .ok()?;
                    // This operation pins the right, and may ripple the left.
                    if protected == Some(ProtectedFragment::Left) {
                        return None;
                    }
                }
            }
            let Some((mut prefix, mut tail, split)) = bounded_track(orig, target, cut) else {
                return None;
            };
            if let Some((original_id, new_id)) = split {
                let first = tail.first_mut()?;
                let fragment = prefix
                    .iter_mut()
                    .find(|item| item_id(item) == Some(&original_id))?;
                if let Some(sync_id) = item_link_group_id(first) {
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        split_groups.entry(sync_id)
                    {
                        next_sync_id = next_sync_id.checked_add(1)?;
                        entry.insert(next_sync_id);
                    }
                    set_resolve_sync_clips_id(fragment.get_metadata_mut(), split_groups[&sync_id]);
                    set_sync_offset(first.get_metadata_mut(), 0.0);
                }
                fragment.set_id(Some(new_id.clone()));
                first.set_id(Some(original_id.clone()));
                splits.push(EditSplit {
                    composition_path: path.clone(),
                    track_id: id.to_owned(),
                    original_id: original_id.clone(),
                    left_id: new_id,
                    right_id: original_id,
                    time: cut.time,
                });
            }
            prefix.append(&mut tail);
            target.items = prefix;
            target.merge_adjacent_gaps();
        }
        if !crate::stack_methods::misaligned_sync_tracks(tracks)
            .is_subset(&crate::stack_methods::misaligned_sync_tracks(original))
        {
            return None;
        }
    }
    (split_ids_are_unique(draft, &splits)
        && requested_writes_match(&requested, draft, &command.composition_path))
    .then_some(splits)
}

struct RequestedPlacement {
    track: Option<String>,
    start: Seconds,
    item: Item,
}

fn requested_writes(
    before: &Timeline,
    draft: &Timeline,
    command: &EditCommand,
    inserted: &[String],
) -> Option<Vec<(String, Option<RequestedPlacement>)>> {
    let path = &command.composition_path;
    let (old, _) = locate_scope(&before.tracks.children, path)?;
    let (new, _) = locate_scope(&draft.tracks.children, path)?;
    let target = command.action.target();
    let selected = target.and_then(|id| find_item(old, id).map(|(_, p)| p.item));
    let sync_id = selected.and_then(item_link_group_id);
    let group_id = selected.and_then(crate::item_tellers_group_id);
    let partners = old
        .iter()
        .flat_map(|track| &track.items)
        .filter_map(|item| {
            let linked = sync_id.is_some() && item_link_group_id(item) == sync_id;
            let grouped = matches!(command.action, EditAction::Move { .. })
                && group_id.is_some()
                && crate::item_tellers_group_id(item) == group_id;
            (linked || grouped).then(|| item_id(item)).flatten()
        });
    Some(
        target
            .into_iter()
            .chain(partners)
            .chain(inserted.iter().map(String::as_str))
            .map(|id| {
                let value = find_item(new, id).map(|(track, placed)| RequestedPlacement {
                    track: track.map(str::to_owned),
                    start: placed.span.start,
                    item: placed.item.clone(),
                });
                (id.to_owned(), value)
            })
            .collect(),
    )
}

fn requested_writes_match(
    requested: &[(String, Option<RequestedPlacement>)],
    draft: &Timeline,
    path: &[String],
) -> bool {
    let Some((tracks, _)) = locate_scope(&draft.tracks.children, path) else {
        return false;
    };
    requested
        .iter()
        .all(|(id, expected)| match (expected, find_item(tracks, id)) {
            (None, None) => true,
            (Some(a), Some((track, placed))) => {
                a.track.as_deref() == track
                    && &a.item == placed.item
                    && (a.start - placed.span.start).abs() <= EPS
            }
            _ => false,
        })
}

fn find_item<'a>(
    tracks: &'a [Track],
    id: &str,
) -> Option<(Option<&'a str>, super::changes::Placed<'a>)> {
    tracks.iter().find_map(|track| {
        placements(track)
            .find(|p| item_id(p.item) == Some(id))
            .map(|p| (track_id(track), p))
    })
}

#[derive(Clone, Copy)]
struct Cut {
    time: Seconds,
    gap_floor: Seconds,
}

fn cuts_for_scope(
    command: &EditCommand,
    path: &[String],
    ancestors: &[Ancestor<'_>],
    original: &[Track],
    staged: &[Track],
    policy: &EditPolicy,
    blocked_tracks: BTreeSet<&str>,
) -> Option<BTreeMap<usize, Cut>> {
    let mut cuts = BTreeMap::new();
    for id in blocked_tracks {
        let (index, track) = original
            .iter()
            .enumerate()
            .find(|(_, track)| track_id(track) == Some(id))?;
        let start = edit_anchor(command, path, original, staged, id)?;
        let mut time = policy.writable_until(site(ancestors, track, None), start);
        for placed in placements(track).filter(|p| p.span.end > start + EPS) {
            let item_start = placed.span.start.max(start);
            let bound =
                policy.writable_until(site(ancestors, track, Some(placed.item)), item_start);
            if bound < placed.span.end - EPS {
                time = time.min(bound);
            }
        }
        if !time.is_finite() {
            return None;
        }
        cuts.insert(
            index,
            Cut {
                time,
                gap_floor: start,
            },
        );
    }

    // If a translated tail contains synced clips, pin their partners too,
    // even on tracks whose permissions would allow the original ripple.
    let mut columns = HashMap::<_, Vec<_>>::new();
    for (index, track) in original.iter().enumerate() {
        for placed in placements(track) {
            if let Some(sync) = item_link_group_id(placed.item) {
                columns.entry(sync).or_default().push((index, placed));
            }
        }
    }
    if columns.is_empty() {
        return Some(cuts);
    }
    let current_starts: HashMap<_, _> = staged
        .iter()
        .flat_map(placements)
        .filter_map(|p| Some((item_id(p.item)?, p.span.start)))
        .collect();
    let shifted = |p: super::changes::Placed<'_>| {
        item_id(p.item)
            .and_then(|id| current_starts.get(id))
            .is_some_and(|start| (*start - p.span.start).abs() > EPS)
    };
    loop {
        let mut required = BTreeMap::new();
        for (&index, &cut) in &cuts {
            for placed in placements(&original[index]).filter(|p| p.span.end > cut.time + EPS) {
                let Some(sync) = item_link_group_id(placed.item) else {
                    continue;
                };
                if !shifted(placed) {
                    continue;
                }
                let crossing = cut.time > placed.span.start + EPS;
                for &(other, partner) in &columns[&sync] {
                    if other == index || !shifted(partner) {
                        continue;
                    }
                    let time = if crossing {
                        cut.time.clamp(partner.span.start, partner.span.end)
                    } else {
                        partner.span.start
                    };
                    if cuts
                        .get(&other)
                        .is_none_or(|current| time < current.time - EPS)
                    {
                        let gap_floor = edit_anchor(
                            command,
                            path,
                            original,
                            staged,
                            track_id(&original[other])?,
                        )?;
                        required
                            .entry(other)
                            .and_modify(|cut: &mut Cut| cut.time = cut.time.min(time))
                            .or_insert(Cut { time, gap_floor });
                    }
                }
            }
        }
        if required.is_empty() {
            return Some(cuts);
        }
        cuts.extend(required);
    }
}

pub(super) fn edit_anchor(
    command: &EditCommand,
    path: &[String],
    before: &[Track],
    after: &[Track],
    track: &str,
) -> Option<Seconds> {
    if !command.composition_path.starts_with(path) {
        return None;
    }
    let position = |tracks: &[Track], id: &str| {
        tracks.iter().find_map(|track| {
            placements(track)
                .find(|p| item_id(p.item) == Some(id))
                .map(|p| p.span)
        })
    };
    if let Some(id) = command.composition_path.get(path.len()) {
        let old = position(before, id)?;
        return Some(position(after, id).map_or(old.end, |p| p.end.min(old.end)));
    }
    let source = command.action.target().and_then(|id| position(before, id));
    match &command.action {
        EditAction::Insert { time, .. } => Some(*time),
        EditAction::Move { time, track_id, .. } if track_id == track => {
            let on_dest = before
                .iter()
                .find(|t| super::track_id(t) == Some(track))
                .is_some_and(|t| {
                    command
                        .action
                        .target()
                        .and_then(|id| t.get_item_by_id(id))
                        .is_some()
                });
            Some(if on_dest {
                source.map_or(*time, |p| p.start.min(*time))
            } else {
                *time
            })
        }
        EditAction::Resize { start, .. } => source.map(|p| p.start.min(*start)),
        _ => source.map(|p| p.start),
    }
}

fn material(item: &Item) -> bool {
    !matches!(item, Item::Gap(gap) if plain_gap(gap))
}

fn bounded_track(
    before: &Track,
    after: &Track,
    cut: Cut,
) -> Option<(Vec<Item>, Vec<Item>, Option<(String, String)>)> {
    let after_by_id: HashMap<_, _> = placements(after)
        .filter_map(|p| Some((item_id(p.item)?, p)))
        .collect();
    // A clip whose shifted slot touches the boundary identifies the time
    // translation. Trying the nearby offsets also covers a boundary in a gap.
    let mut deltas = Vec::new();
    for old in placements(before).filter(|p| material(p.item)) {
        let Some(new) = item_id(old.item).and_then(|id| after_by_id.get(id)) else {
            continue;
        };
        let delta = new.span.start - old.span.start;
        if old.item == new.item
            && delta.abs() > EPS
            && old.span.end.max(new.span.end) >= cut.time - EPS
            && !deltas.iter().any(|d: &Seconds| (*d - delta).abs() <= EPS)
        {
            deltas.push(delta);
        }
    }
    // An unrestricted edit can move a clip through an otherwise empty tail.
    // A result with a different suffix would discard requested work.
    for delta in deltas {
        let mapped = cut.time + delta;
        if mapped < 0.0 || !same_tail(before, after, cut.time, mapped) {
            continue;
        }
        let (mut prefix, _, split) = cut_track(after, mapped)?;
        let (_, tail, _) = cut_track(before, cut.time)?;
        if delta < -EPS {
            prefix.push(Item::Gap(Gap::make_gap(-delta)));
        } else if !consume_gap_time(&mut prefix, cut.gap_floor, delta) {
            continue;
        }
        return Some((prefix, tail, split));
    }
    None
}

fn same_tail(before: &Track, after: &Track, cut: Seconds, mapped: Seconds) -> bool {
    let old = placements(before).filter(|p| {
        material(p.item)
            && (p.span.end > cut + EPS || p.item.is_transition() && p.span.start >= cut - EPS)
    });
    let mut new = placements(after).filter(|p| {
        material(p.item)
            && (p.span.end > mapped + EPS || p.item.is_transition() && p.span.start >= mapped - EPS)
    });
    for a in old {
        let Some(b) = new.next() else { return false };
        if a.item != b.item || ((a.span.start - cut) - (b.span.start - mapped)).abs() > EPS {
            return false;
        }
    }
    new.next().is_none()
}

fn cut_track(
    track: &Track,
    time: Seconds,
) -> Option<(Vec<Item>, Vec<Item>, Option<(String, String)>)> {
    let mut track = track.clone();
    let crossing =
        placements(&track).find(|p| p.span.start + EPS < time && p.span.end > time + EPS);
    if crossing.is_some_and(|p| matches!(p.item, Item::Composite(_))) {
        return None;
    }
    let split = track
        .split_at_time(time)
        .and_then(|split| Some((split.old_clip_id, split.right_clip_id?)));
    let total = track.total_duration();
    if time > total + EPS {
        track.items.push(Item::Gap(Gap::make_gap(time - total)));
    }
    let index = placements(&track)
        .position(|p| p.span.start >= time - EPS)
        .unwrap_or(track.items.len());
    let tail = track.items.split_off(index);
    Some((track.items, tail, split))
}

fn consume_gap_time(items: &mut Vec<Item>, floor: Seconds, mut duration: Seconds) -> bool {
    let mut end: Seconds = items.iter().map(Item::duration).sum();
    for item in items.iter_mut().rev() {
        let start = end - item.duration();
        if let Item::Gap(gap) = item {
            if plain_gap(gap) {
                let take = (end - floor.max(start)).max(0.0).min(duration);
                gap.source_range.set_duration(end - start - take);
                duration -= take;
            }
        }
        end = start;
    }
    items.retain(|item| !matches!(item, Item::Gap(_) if item.duration() <= EPS));
    duration <= EPS
}
