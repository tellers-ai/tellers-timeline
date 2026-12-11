use crate::{
    strip_moved_detection_settings, Gap, IdMetadataExt, Item, Stack,
    Timeline, Track,
};
use std::collections::{HashMap, HashSet};

impl Timeline {
    /// Clean the timeline up after an edit. An images timeline also loses
    /// any audio an edit brought in (see [`Timeline::accepts_audio`]), before
    /// the dangling sync links that leaves are cleared.
    pub fn sanitize(&mut self) {
        if !self.accepts_audio() {
            self.remove_audio();
        }
        self.tracks.sanitize();
    }
}

impl Track {
    pub(crate) fn sanitize(&mut self) {
        self.sanitize_composites();
        self.clamp_clips_to_available_ranges();
        self.clamp_negative_durations();
        self.remove_zero_length_items();
        self.remove_invalid_transitions();
        self.merge_adjacent_gaps();
        self.remove_trailing_gap();
    }

    pub(crate) fn sanitize_preserving_all_gap_track(&mut self) {
        self.sanitize_composites();
        self.clamp_clips_to_available_ranges();
        self.clamp_negative_durations();
        self.remove_zero_length_items();
        self.remove_invalid_transitions();
        self.merge_adjacent_gaps();
        if !self.items.iter().all(|item| matches!(item, Item::Gap(_))) {
            self.remove_trailing_gap();
        }
    }

    /// [`Track::sanitize`] for a composite's track: its trailing gap stays,
    /// being part of the composite's length.
    pub(crate) fn sanitize_composite_track(&mut self) {
        self.sanitize_composites();
        self.clamp_clips_to_available_ranges();
        self.clamp_negative_durations();
        self.remove_zero_length_items();
        self.remove_invalid_transitions();
        self.merge_adjacent_gaps();
    }

    /// Sanitize the tracks of every composite on this track. Their trailing
    /// gaps stay: without a source range they are part of the composite's
    /// length.
    fn sanitize_composites(&mut self) {
        for item in &mut self.items {
            let Item::Composite(stack) = item else {
                continue;
            };
            for track in &mut stack.children {
                track.sanitize_composites();
                track.clamp_clips_to_available_ranges();
                track.clamp_negative_durations();
                track.remove_zero_length_items();
                track.merge_adjacent_gaps();
            }
        }
    }

    /// Shorten every clip to the media it has. The time a clip loses becomes a
    /// gap right after it, so nothing later on the track moves: closing the
    /// space would pull every following clip earlier and out of sync with its
    /// partners on the other tracks (an audio clip copied with a zero-length
    /// media range used to vanish this way and drag the rest of its track
    /// along). A clip shortened to nothing is then dropped by
    /// [`Track::remove_zero_length_items`], leaving that gap in its place.
    pub(crate) fn clamp_clips_to_available_ranges(&mut self) {
        let mut items = Vec::with_capacity(self.items.len());
        for mut item in self.items.drain(..) {
            let before = item.duration();
            item.clamp_to_active_available_range();
            let lost = before - item.duration();
            let is_clip = matches!(item, Item::Clip(_));
            items.push(item);
            if is_clip && lost > 1e-9 {
                items.push(Item::Gap(Gap::new(lost, None)));
            }
        }
        self.items = items;
    }

    pub(crate) fn clamp_negative_durations(&mut self) {
        for it in &mut self.items {
            if it.duration() < 0.0 {
                it.set_duration(0.0);
            }
        }
    }

    /// Drop clips and gaps with no duration. Transitions are zero-length by
    /// design and are kept; [`Track::remove_invalid_transitions`] handles them.
    pub(crate) fn remove_zero_length_items(&mut self) {
        self.items
            .retain(|it| it.is_transition() || it.duration() > 0.0);
    }

    /// Drop transitions that no longer sit between two regular items: OTIO
    /// forbids two adjacent transitions, and a transition needs a neighbour on
    /// at least one side to have anything to dissolve.
    pub(crate) fn remove_invalid_transitions(&mut self) {
        let mut keep = Vec::with_capacity(self.items.len());
        for (i, item) in self.items.iter().enumerate() {
            if !item.is_transition() {
                keep.push(true);
                continue;
            }
            let prev_is_transition = i > 0 && self.items[i - 1].is_transition();
            let alone = self.items.len() == 1;
            keep.push(!prev_is_transition && !alone);
        }
        let mut keep = keep.into_iter();
        self.items.retain(|_| keep.next().unwrap_or(true));
    }

    pub(crate) fn merge_adjacent_gaps(&mut self) {
        if self.items.is_empty() {
            return;
        }
        let mut merged: Vec<Item> = Vec::with_capacity(self.items.len());
        for item in self.items.drain(..) {
            match (merged.last_mut(), &item) {
                (Some(Item::Gap(prev)), Item::Gap(next)) => {
                    let duration =
                        prev.source_range.duration.to_seconds() + next.source_range.duration.to_seconds();
                    prev.source_range.duration.set_from_seconds(duration);
                }
                _ => merged.push(item),
            }
        }
        self.items = merged;
    }

    pub(crate) fn remove_trailing_gap(&mut self) {
        if self
            .items
            .last()
            .is_some_and(|item| matches!(item, Item::Gap(_)))
        {
            self.items.pop();
        }
    }
}

impl Stack {
    pub fn sanitize(&mut self) {
        self.drop_emptied_sync_groups();
        for t in &mut self.children {
            if self.composite_content {
                t.sanitize_composite_track();
            } else {
                t.sanitize();
            }
        }
        self.strip_moved_detection_settings();
        self.ensure_unique_timeline_ids();
        self.cleanup_dangling_sync_clips();
    }

    pub(crate) fn sanitize_preserving_all_gap_tracks(&mut self) {
        self.drop_emptied_sync_groups();
        for t in &mut self.children {
            if self.composite_content {
                t.sanitize_composite_track();
            } else {
                t.sanitize_preserving_all_gap_track();
            }
        }
        self.strip_moved_detection_settings();
        self.ensure_unique_timeline_ids();
        self.cleanup_dangling_sync_clips();
    }

    /// Synced clips go together: when sanitize is about to drop a clip
    /// because it has no length left (no media for it, a negative duration),
    /// every clip of its link group on every track is replaced with a gap as
    /// long as that clip. A video never loses its sound alone, nor a sound its
    /// picture, and since each partner leaves its time as a gap, nothing else
    /// on any track moves.
    fn drop_emptied_sync_groups(&mut self) {
        let mut emptied: HashSet<i64> = HashSet::new();
        for track in &mut self.children {
            track.clamp_clips_to_available_ranges();
            for item in &track.items {
                if let Item::Clip(clip) = item {
                    if clip.source_range.duration.to_seconds() <= 0.0 {
                        if let Some(sync_clips_id) = clip.sync_clips_id() {
                            emptied.insert(sync_clips_id);
                        }
                    }
                }
            }
        }
        if emptied.is_empty() {
            return;
        }
        for track in &mut self.children {
            for item in &mut track.items {
                let Item::Clip(clip) = item else {
                    continue;
                };
                if clip
                    .sync_clips_id()
                    .is_some_and(|sync_clips_id| emptied.contains(&sync_clips_id))
                {
                    let duration = clip.source_range.duration.to_seconds().max(0.0);
                    *item = Item::Gap(Gap::new(duration, None));
                }
            }
        }
    }

    /// Drop the detection settings now the player's (video-player-js #690)
    /// from the effects of the stack, its tracks and their items, at any
    /// depth; see [`strip_moved_detection_settings`].
    fn strip_moved_detection_settings(&mut self) {
        fn strip_tracks(tracks: &mut [Track]) {
            for track in tracks {
                strip_moved_detection_settings(&mut track.effects);
                for item in &mut track.items {
                    match item {
                        Item::Clip(clip) => {
                            strip_moved_detection_settings(&mut clip.effects);
                        }
                        Item::Composite(stack) => {
                            strip_moved_detection_settings(&mut stack.effects);
                            strip_tracks(&mut stack.children);
                        }
                        _ => {}
                    }
                }
            }
        }
        strip_moved_detection_settings(&mut self.effects);
        strip_tracks(&mut self.children);
    }

    fn ensure_unique_timeline_ids(&mut self) {
        let mut used_ids = HashSet::new();
        for track in &mut self.children {
            ensure_unique_timeline_id(track, &mut used_ids);
            ensure_unique_item_ids(&mut track.items, &mut used_ids);
        }
    }

    fn cleanup_dangling_sync_clips(&mut self) {
        let mut counts: HashMap<i64, usize> = HashMap::new();
        for track in &self.children {
            for item in &track.items {
                let Item::Clip(clip) = item else {
                    continue;
                };
                if let Some(sync_clips_id) = clip.sync_clips_id() {
                    *counts.entry(sync_clips_id).or_default() += 1;
                }
            }
        }

        for track in &mut self.children {
            for item in &mut track.items {
                let Item::Clip(clip) = item else {
                    continue;
                };
                let Some(sync_clips_id) = clip.sync_clips_id() else {
                    continue;
                };
                if counts.get(&sync_clips_id).copied().unwrap_or_default() < 2 {
                    remove_resolve_sync_clips_id(&mut clip.metadata);
                }
            }
        }
    }
}

/// Unique ids for `items`, and for the tracks and items nested in composites.
fn ensure_unique_item_ids(items: &mut [Item], used_ids: &mut HashSet<String>) {
    for item in items {
        ensure_unique_timeline_id(item, used_ids);
        if let Item::Composite(stack) = item {
            for track in &mut stack.children {
                ensure_unique_timeline_id(track, used_ids);
                ensure_unique_item_ids(&mut track.items, used_ids);
            }
        }
    }
}

fn ensure_unique_timeline_id<T: IdMetadataExt>(value: &mut T, used_ids: &mut HashSet<String>) {
    if let Some(id) = value.get_id().filter(|id| !id.is_empty()) {
        if used_ids.insert(id) {
            return;
        }
    }

    value.set_id(Some(new_unused_timeline_id(used_ids)));
}

fn new_unused_timeline_id(used_ids: &mut HashSet<String>) -> String {
    loop {
        let id = crate::types::gen_hex_id_12();
        if used_ids.insert(id.clone()) {
            return id;
        }
    }
}

fn remove_resolve_sync_clips_id(metadata: &mut serde_json::Value) -> bool {
    let Some(resolve) = metadata
        .get_mut("Resolve_OTIO")
        .and_then(|value| value.as_object_mut())
    else {
        return false;
    };
    resolve.remove("Link Group ID").is_some()
}
