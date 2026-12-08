use crate::{
    item_link_group_id, resolve_sync_offset, track_methods::track_item_split::retain_item_range,
    Clip, Item, Seconds, Timeline,
};

use super::{
    changes::{find_placed, placements, Placed},
    item_id, locate_scope,
    policy::{Span, EPS},
    site, track_id, EditAction, EditCommand, EditPolicy,
};

pub(super) struct SourceEdit<'a> {
    original: Span,
    pub retained: Span,
    clip: &'a Clip,
}

impl SourceEdit<'_> {
    pub fn cuts(&self) -> impl Iterator<Item = (Seconds, bool)> {
        [
            self.protects_head().then_some((self.retained.start, true)),
            self.protects_tail().then_some((self.retained.end, false)),
        ]
        .into_iter()
        .flatten()
    }

    pub fn retarget(
        &self,
        action: &mut EditAction,
        fragment_id: String,
        clip: &Clip,
    ) -> Option<()> {
        let head_offset = self.retained.start - self.original.start;
        let item_id = match action {
            EditAction::Move { item_id, time, .. } => {
                *time += head_offset;
                item_id
            }
            EditAction::Replace {
                item_id,
                item,
                synced_audio,
            } => {
                let end = if self.protects_tail() {
                    self.retained.end - self.original.start
                } else {
                    Seconds::INFINITY
                };
                let trim = |mut item: Item| {
                    item.clamp_to_active_available_range();
                    retain_item_range(item, head_offset, end)
                };
                **item = trim((**item).clone())?;
                for audio in synced_audio {
                    *audio = trim(audio.clone())?;
                }
                item_id
            }
            EditAction::Slip {
                item_id,
                source_start,
                ..
            } => {
                // Preserve the requested source shift after a cut or a reverse split.
                *source_start +=
                    clip.source_range.get_start_time() - self.clip.source_range.get_start_time();
                item_id
            }
            EditAction::Resize {
                item_id,
                start,
                duration,
                ..
            } => {
                let span = self.bound(Span::new(*start, *start + *duration))?;
                if span.same_range(self.retained) {
                    return None;
                }
                *start = span.start;
                *duration = span.end - span.start;
                item_id
            }
            EditAction::Trim {
                item_id,
                source_start,
                duration,
                from_start,
                ..
            } => {
                (*source_start, *duration) =
                    self.trim(*source_start, *duration, *from_start, clip)?;
                if self.protects_head()
                    && self.clip.get_speed().is_none()
                    && (*source_start - clip.source_range.get_start_time()).abs() <= EPS
                {
                    // The clamped head stays in place. The length change
                    // is a tail trim and keeps the requested ripple mode.
                    *from_start = false;
                }
                item_id
            }
            EditAction::Delete { item_id, .. }
            | EditAction::SetItemEffects { item_id, .. }
            | EditAction::SetItemEnabled { item_id, .. }
            | EditAction::SetItemSpeed { item_id, .. }
            | EditAction::EditCompositeItem { item_id, .. } => item_id,
            _ => return None,
        };
        *item_id = fragment_id;
        Some(())
    }

    fn protects_head(&self) -> bool {
        self.retained.start > self.original.start + EPS
    }

    fn protects_tail(&self) -> bool {
        self.retained.end < self.original.end - EPS
    }

    fn bound(&self, mut span: Span) -> Option<Span> {
        if self.protects_head() {
            span.start = span.start.max(self.retained.start);
        }
        if self.protects_tail() {
            span.end = span.end.min(self.retained.end);
        }
        (span.end > span.start + EPS).then_some(span)
    }

    fn trim(
        &self,
        source_start: Seconds,
        duration: Seconds,
        from_start: bool,
        fragment: &Clip,
    ) -> Option<(Seconds, Seconds)> {
        let fragment_start = fragment.source_range.get_start_time();
        let original_start = self.clip.source_range.get_start_time();
        // The native trim of a retimed clip is measured from the opposite
        // timeline edge. An ordinary trim addresses a range of source media.
        let (start, retimed) = if self.clip.get_speed().is_some() {
            let start = if from_start {
                self.original.end - duration
            } else {
                self.original.start
            };
            (start, true)
        } else {
            (self.original.start + source_start - original_start, false)
        };
        let span = self.bound(Span::new(start, start + duration))?;
        let source_start = if retimed {
            fragment_start
        } else {
            original_start + (span.start - self.original.start)
        };
        let duration = span.end - span.start;
        let unchanged = (source_start - fragment_start).abs() <= EPS
            && (duration - fragment.source_range.get_duration()).abs() <= EPS;
        (!unchanged).then_some((source_start, duration))
    }
}

/// Plan a cut only for commands with a defined edit on the resulting clip.
/// A split of an aligned sync column also creates fragments on its partners.
pub(super) fn prepare<'a>(
    before: &'a Timeline,
    policy: &EditPolicy,
    command: &EditCommand,
) -> Option<SourceEdit<'a>> {
    if !matches!(
        command.action,
        EditAction::Move { .. }
            | EditAction::Delete { .. }
            | EditAction::Replace { .. }
            | EditAction::Resize { .. }
            | EditAction::Trim { .. }
            | EditAction::Slip { .. }
            | EditAction::SetItemEffects { .. }
            | EditAction::SetItemEnabled { .. }
            | EditAction::SetItemSpeed { .. }
            | EditAction::EditCompositeItem { .. }
    ) {
        return None;
    }
    let selected = command.action.target()?;
    let (tracks, ancestors) = locate_scope(&before.tracks.children, &command.composition_path)?;
    let (track, original) = find_placed(tracks, selected)?;
    let Item::Clip(clip) = original.item else {
        return None;
    };
    if matches!(&command.action, EditAction::Move { track_id: destination, time, .. }
        if track_id(track) == Some(destination) && (*time - original.span.start).abs() <= EPS)
    {
        return None;
    }
    let mut sites = vec![(site(&ancestors, track, Some(original.item)), original.span)];
    if let Some(sync_id) = item_link_group_id(original.item) {
        for track in tracks {
            for placed in placements(track).filter(|p| item_link_group_id(p.item) == Some(sync_id))
            {
                if !aligned(original, placed) {
                    return None;
                }
                if item_id(placed.item) != Some(selected) {
                    sites.push((site(&ancestors, track, Some(placed.item)), placed.span));
                }
            }
        }
    }
    let retained = policy.first_writable_span(&sites, original.span)?;
    (!original.span.same_range(retained)).then_some(SourceEdit {
        original: original.span,
        retained,
        clip,
    })
}

pub(super) fn aligned(original: Placed<'_>, partner: Placed<'_>) -> bool {
    original.span.same_range(partner.span)
        && !matches!(partner.item, Item::Clip(clip) if resolve_sync_offset(&clip.metadata).abs() > EPS)
}
