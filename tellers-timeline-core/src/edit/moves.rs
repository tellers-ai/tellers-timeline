use crate::{item_link_group_id, stack_methods::MoveTrim, Item, Timeline};

use super::{
    changes::{find_placed, placements},
    item_id, locate_scope, occupied_sites,
    policy::Span,
    site,
    source::aligned,
    track_id, EditAction, EditCommand, EditPlacementTrim, EditPolicy,
};

pub(super) struct BoundaryMove {
    requested: Span,
    retained: Span,
    members: Vec<(String, String)>,
}

impl BoundaryMove {
    pub fn is_trimmed(&self) -> bool {
        !self.requested.same_range(self.retained)
    }

    pub fn trim(&self) -> MoveTrim {
        MoveTrim {
            start: self.retained.start,
            from_offset: self.retained.start - self.requested.start,
            to_offset: self.retained.end - self.requested.start,
        }
    }

    pub fn landings(&self) -> impl Iterator<Item = (&str, Span)> {
        self.members
            .iter()
            .map(|(_, track)| (track.as_str(), self.retained))
    }

    pub fn matches(&self, timeline: &Timeline, path: &[String]) -> bool {
        locate_scope(&timeline.tracks.children, path).is_some_and(|(tracks, _)| {
            self.members.iter().all(|(item, track)| {
                find_placed(tracks, item).is_some_and(|(destination, placed)| {
                    track_id(destination) == Some(track) && placed.span.same_range(self.retained)
                })
            })
        })
    }

    pub fn outcome(&self, command_index: usize) -> EditPlacementTrim {
        EditPlacementTrim {
            command_index,
            item_id: self.members[0].0.clone(),
            requested_range_seconds: [self.requested.start, self.requested.end],
            retained_range_seconds: [self.retained.start, self.retained.end],
        }
    }
}

/// Use the actual planned landing so snapping and source ripple are resolved
/// by the regular move engine. A synced column keeps the same window on every
/// channel. Offset partners require a different source range per partner.
pub(super) fn prepare(
    before: &Timeline,
    draft: &Timeline,
    policy: &EditPolicy,
    command: &EditCommand,
) -> Option<BoundaryMove> {
    let EditAction::Move {
        item_id: selected,
        track_id: destination,
        ..
    } = &command.action
    else {
        return None;
    };
    let path = &command.composition_path;
    let (from, original_ancestors) = locate_scope(&before.tracks.children, path)?;
    let (to, ancestors) = locate_scope(&draft.tracks.children, path)?;
    let (_, original) = find_placed(from, selected)?;
    if matches!(original.item, Item::Gap(_) | Item::Transition(_)) {
        return None;
    }
    let (track, placed) = find_placed(to, selected)?;
    if track_id(track) != Some(destination) {
        return None;
    }
    let requested = placed.span;
    let mut sites = vec![(site(&ancestors, track, Some(placed.item)), requested)];
    let mut members = vec![(selected.clone(), destination.clone())];
    if let Some(sync_id) = item_link_group_id(original.item) {
        for partner in from.iter().flat_map(placements) {
            if item_link_group_id(partner.item) != Some(sync_id) {
                continue;
            }
            let id = item_id(partner.item)?;
            if !aligned(original, partner) {
                return None;
            }
            if id == selected {
                continue;
            }
            let (track, placed) = find_placed(to, id)?;
            if !requested.same_range(placed.span) {
                return None;
            }
            sites.push((site(&ancestors, track, Some(placed.item)), requested));
            members.push((id.to_owned(), track_id(track)?.to_owned()));
        }
    }
    // A clip lock on material already on the destination also limits the
    // landing, even when the moved clip itself has permission there.
    if policy.has_item_selectors() {
        for track in from.iter().filter(|track| {
            members
                .iter()
                .any(|(_, destination)| track_id(track) == Some(destination))
        }) {
            sites.extend(occupied_sites(&original_ancestors, track, requested));
        }
    }
    let retained = policy.first_writable_span(&sites, requested)?;
    Some(BoundaryMove {
        requested,
        retained,
        members,
    })
}
