use crate::{
    stack_methods::insertion_start_or_end_for_policy,
    track_methods::track_item_split::retain_item_range, InsertPolicy, Item, OverlapPolicy, Seconds,
    Timeline,
};

use super::{
    changes::{find_placed, placements},
    item_id, locate_scope, occupied_sites,
    policy::{Span, EPS},
    site, track_id, EditAction, EditCause, EditCommand, EditPolicy, EditViolation, RippleMode,
};

pub(super) struct Insertion {
    pub command: EditCommand,
    pub trim: Option<(Span, Span)>,
}

/// Check the intended insertion before ripple. A split insertion limits the
/// incoming material itself. Existing material is still checked separately.
pub(super) fn prepare(
    timeline: &Timeline,
    policy: &EditPolicy,
    command: &EditCommand,
) -> Result<Option<Insertion>, Vec<EditViolation>> {
    let EditAction::Insert {
        track_id: id,
        time,
        item,
        overlap,
        insert,
        synced_audio,
    } = &command.action
    else {
        return Ok(None);
    };
    if policy.rules.is_empty() || !time.is_finite() || *time < 0.0 {
        return Ok(None);
    }
    let Some((tracks, ancestors)) =
        locate_scope(&timeline.tracks.children, &command.composition_path)
    else {
        return Ok(None);
    };
    let Some(track) = tracks.iter().find(|track| track_id(track) == Some(id)) else {
        return Ok(None);
    };
    let Some(start) = insertion_start_or_end_for_policy(track, *time, *insert) else {
        return Ok(None);
    };
    let mut primary = *item.clone();
    primary.clamp_to_active_available_range();
    let duration = primary.duration();
    if duration <= EPS || !(start + duration).is_finite() {
        return Ok(None);
    }
    let requested = Span::new(start, start + duration);
    let where_ = site(&ancestors, track, Some(&primary));
    let mut blocked = Vec::new();
    policy.check(where_, Some(requested), EditCause::Direct, &mut blocked);
    let mut sites = Vec::new();
    if policy.ripple_mode == RippleMode::SplitAtBoundary && policy.has_item_selectors() {
        sites.extend(occupied_sites(&ancestors, track, requested));
        for &(occupant, span) in &sites {
            policy.check(occupant, Some(span), EditCause::Direct, &mut blocked);
        }
    }
    if blocked.is_empty() {
        if *insert != InsertPolicy::SplitAndInsert
            && policy.ripple_mode == RippleMode::SplitAtBoundary
        {
            // Anchor both boundary cuts and ripple repair at the snapped time.
            return Ok(Some(Insertion {
                command: EditCommand {
                    composition_path: command.composition_path.clone(),
                    action: EditAction::Insert {
                        track_id: id.clone(),
                        time: start,
                        item: Box::new(primary),
                        overlap: *overlap,
                        insert: InsertPolicy::SplitAndInsert,
                        synced_audio: synced_audio.clone(),
                    },
                },
                trim: None,
            }));
        }
        return Ok(None);
    }
    if policy.ripple_mode == RippleMode::Reject {
        return Err(blocked);
    }
    sites.push((where_, requested));
    let Some(retained) = policy.first_writable_span(&sites, requested) else {
        return Err(blocked);
    };
    trim_insertion(command, requested, retained)
        .map(Some)
        .ok_or(blocked)
}

fn trim_insertion(command: &EditCommand, requested: Span, retained: Span) -> Option<Insertion> {
    let EditAction::Insert {
        track_id,
        item,
        overlap,
        synced_audio,
        ..
    } = &command.action
    else {
        return None;
    };
    let trim = |mut item: Item| {
        item.clamp_to_active_available_range();
        retain_item_range(
            item,
            retained.start - requested.start,
            retained.end - requested.start,
        )
    };
    let primary = trim(*item.clone())?;
    let synced_audio = synced_audio
        .iter()
        .cloned()
        .map(trim)
        .collect::<Option<Vec<_>>>()?;
    Some(Insertion {
        command: EditCommand {
            composition_path: command.composition_path.clone(),
            action: EditAction::Insert {
                track_id: track_id.clone(),
                time: retained.start,
                item: Box::new(primary),
                overlap: *overlap,
                insert: InsertPolicy::SplitAndInsert,
                synced_audio,
            },
        },
        trim: Some((requested, retained)),
    })
}

pub(super) struct LinkedInsertion {
    pub insertion: Insertion,
    pub retained: Span,
    pub tracks: Vec<String>,
}

impl LinkedInsertion {
    pub fn matches(&self, timeline: &Timeline, ids: &[String]) -> bool {
        let path = &self.insertion.command.composition_path;
        locate_scope(&timeline.tracks.children, path).is_some_and(|(tracks, _)| {
            self.tracks.len() == ids.len()
                && self.tracks.iter().zip(ids).all(|(expected, id)| {
                    find_placed(tracks, id).is_some_and(|(track, placed)| {
                        track_id(track) == Some(expected) && placed.span.same_range(self.retained)
                    })
                })
        })
    }
}

/// Audio routing belongs to the timeline engine. On a conflict, use the
/// actual landed tracks to find a single window for the whole column.
pub(super) fn prepare_linked(
    before: &Timeline,
    draft: &Timeline,
    policy: &EditPolicy,
    command: &EditCommand,
    inserted: &[String],
) -> Option<LinkedInsertion> {
    let EditAction::Insert { synced_audio, .. } = &command.action else {
        return None;
    };
    if synced_audio.is_empty() || inserted.len() != 1 + synced_audio.len() {
        return None;
    }
    let path = &command.composition_path;
    let (to, ancestors) = locate_scope(&draft.tracks.children, path)?;
    let (from, original_ancestors) = locate_scope(&before.tracks.children, path)?;
    let requested = find_placed(to, &inserted[0])?.1.span;
    let mut tracks = Vec::with_capacity(inserted.len());
    let mut sites = Vec::with_capacity(inserted.len());
    let check_occupants = policy.has_item_selectors();
    for id in inserted {
        let (track, placed) = find_placed(to, id)?;
        if !placed.span.same_range(requested) {
            return None;
        }
        let track_id = track_id(track)?;
        tracks.push(track_id.to_owned());
        sites.push((site(&ancestors, track, Some(placed.item)), requested));
        if check_occupants {
            if let Some(track) = from
                .iter()
                .find(|track| super::track_id(track) == Some(track_id))
            {
                sites.extend(occupied_sites(&original_ancestors, track, requested));
            }
        }
    }
    let retained = policy.first_writable_span(&sites, requested)?;
    let insertion = if requested.same_range(retained) {
        Insertion {
            command: command.clone(),
            trim: None,
        }
    } else {
        trim_insertion(command, requested, retained)?
    };
    Some(LinkedInsertion {
        insertion,
        retained,
        tracks,
    })
}

/// Generate a boundary split for existing media that an override would trim.
/// The editor validates each split before it uses the resulting fragments.
pub(super) fn override_landing<'a>(
    timeline: &Timeline,
    policy: &EditPolicy,
    command: &'a EditCommand,
) -> Option<(&'a str, Span)> {
    let EditAction::Insert {
        track_id: id,
        time,
        item,
        overlap: OverlapPolicy::Override,
        insert,
        ..
    } = &command.action
    else {
        return None;
    };
    if policy.rules.is_empty()
        || policy.ripple_mode != RippleMode::SplitAtBoundary
        || !time.is_finite()
        || *time < 0.0
    {
        return None;
    }
    let (tracks, _) = locate_scope(&timeline.tracks.children, &command.composition_path)?;
    let track = tracks.iter().find(|track| track_id(track) == Some(id))?;
    let start = insertion_start_or_end_for_policy(track, *time, *insert)?;
    let mut item = *item.clone();
    item.clamp_to_active_available_range();
    Some((id, Span::new(start, start + item.duration())))
}

/// A replacement wholly within writable time can still give the remaining
/// tail a new ID. Cut at the actual lock first to keep its protected ID.
pub(super) fn landing_cuts(
    timeline: &Timeline,
    policy: &EditPolicy,
    path: &[String],
    destination: &str,
    range: Span,
) -> [Seconds; 2] {
    let protected_tail =
        locate_scope(&timeline.tracks.children, path).and_then(|(tracks, ancestors)| {
            let track = tracks
                .iter()
                .find(|track| track_id(track) == Some(destination))?;
            let placed = placements(track).find(|placed| {
                placed.span.start + EPS < range.end && range.end < placed.span.end - EPS
            })?;
            let end = policy.writable_until(site(&ancestors, track, Some(placed.item)), range.end);
            (end < placed.span.end - EPS).then_some(end)
        });
    [range.start, protected_tail.unwrap_or(range.end)]
}

pub(super) fn split_at(
    timeline: &Timeline,
    policy: &EditPolicy,
    path: &[String],
    destination: &str,
    time: Seconds,
) -> Option<EditCommand> {
    let (tracks, ancestors) = locate_scope(&timeline.tracks.children, path)?;
    let track = tracks
        .iter()
        .find(|track| track_id(track) == Some(destination))?;
    let p = placements(track).find(|p| p.span.start + EPS < time && p.span.end > time + EPS)?;
    let item_id = match p.item {
        Item::Clip(_) | Item::Composite(_) => item_id(p.item)?,
        _ => return None,
    };
    policy
        .is_boundary(site(&ancestors, track, Some(p.item)), time)
        .then(|| EditCommand {
            composition_path: path.to_vec(),
            action: EditAction::Split {
                item_id: item_id.to_owned(),
                time,
            },
        })
}
