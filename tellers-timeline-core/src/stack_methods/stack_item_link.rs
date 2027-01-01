use crate::{IdMetadataExt, InsertPolicy, Item, OverlapPolicy, Stack, TrackKind};
use std::collections::HashSet;

impl Stack {
    /// Unlink the given clips from their sync columns (Resolve "Link Group
    /// ID"). A column left with one clip is dissolved too. An audio clip that
    /// is no longer synced but sits on a video group's audio track (a lane
    /// reserved for that video's sound) is moved, at the same time, to a
    /// plain audio track: an existing one free over the clip, else a new one
    /// at the bottom of the stack. A track the library created that this
    /// leaves without a clip is removed. Returns the number of clips unlinked.
    pub fn unsync_item(&mut self, item_ids: &[String]) -> usize {
        let mut targets = Vec::new();
        let mut seen_targets = HashSet::new();
        let mut touched_sync_clips = Vec::new();

        for item_id in item_ids {
            let Some((track_index, item_index)) = self.clip_target(item_id) else {
                continue;
            };
            if !seen_targets.insert((track_index, item_index)) {
                continue;
            }
            if let Item::Clip(clip) = &self.children[track_index].items[item_index] {
                if let Some(sync_clips_id) = super::resolve_sync_clips_id(&clip.metadata) {
                    touched_sync_clips.push(sync_clips_id);
                    targets.push((track_index, item_index));
                }
            }
        }

        // Every clip of the touched columns: those left unsynced may move.
        let column_clip_ids: Vec<String> = touched_sync_clips
            .iter()
            .flat_map(|&sync_clips_id| self.synced_clips_targets(sync_clips_id))
            .filter_map(|(track_index, item_index)| {
                self.children[track_index].items[item_index].get_id()
            })
            .collect();

        let mut count = 0;
        for (track_index, item_index) in targets {
            let Some(Item::Clip(clip)) = self
                .children
                .get_mut(track_index)
                .and_then(|track| track.items.get_mut(item_index))
            else {
                continue;
            };
            if super::remove_resolve_sync_clips_id(&mut clip.metadata) {
                count += 1;
            }
        }
        count += self.cleanup_singleton_sync_clips(&touched_sync_clips);
        let filled_auto_tracks = self.auto_audio_tracks_with_clips();
        self.move_unsynced_audio_off_video_groups(&column_clip_ids);
        self.drop_auto_tracks_emptied_since(&filled_auto_tracks);
        count
    }

    /// Move each of `clip_ids` that is an unsynced audio clip on a video
    /// group's track to a plain audio track, at the same time (see
    /// [`Self::unsync_item`]).
    fn move_unsynced_audio_off_video_groups(&mut self, clip_ids: &[String]) {
        for clip_id in clip_ids {
            let Some((track_index, item_index)) = self.clip_target(clip_id) else {
                continue;
            };
            let track = &self.children[track_index];
            let Item::Clip(clip) = &track.items[item_index] else {
                continue;
            };
            if track.kind != TrackKind::Audio
                || super::resolve_sync_clips_id(&clip.metadata).is_some()
                || !self.track_in_video_group(track_index)
            {
                continue;
            }
            let start = track.start_time_of_item(item_index);
            let duration = track.items[item_index].duration().max(0.0);
            let Some(item) = self.children[track_index].delete_clip(item_index, true) else {
                continue;
            };
            let dest_index = match self
                .free_audio_track_for(start, duration)
                .and_then(|id| self.get_track_by_id(&id).map(|(index, _)| index))
            {
                Some(index) => index,
                None => {
                    let track = self.new_numbered_track(TrackKind::Audio);
                    self.children.insert(0, track);
                    0
                }
            };
            self.children[dest_index].insert_at_time(
                start,
                item,
                OverlapPolicy::Override,
                InsertPolicy::SplitAndInsert,
            );
        }
    }

    /// Group the given clips together under a fresh Tellers group id. Each
    /// clip's sync partners (Resolve "Link Group ID") are pulled into the group
    /// as well, so a group always contains whole sync columns. Any prior group
    /// membership of the selected clips is replaced. Returns the new group id,
    /// or `None` when fewer than two clips would be grouped.
    pub fn group_item(&mut self, item_ids: &[String]) -> Option<i64> {
        let mut targets = Vec::new();
        let mut seen_targets = HashSet::new();
        for item_id in item_ids {
            let Some(target) = self.clip_target(item_id) else {
                continue;
            };
            if seen_targets.insert(target) {
                targets.push(target);
            }
            if let Item::Clip(clip) = &self.children[target.0].items[target.1] {
                if let Some(sync_clips_id) = super::resolve_sync_clips_id(&clip.metadata) {
                    for partner in self.synced_clips_targets(sync_clips_id) {
                        if seen_targets.insert(partner) {
                            targets.push(partner);
                        }
                    }
                }
            }
        }
        if targets.len() < 2 {
            return None;
        }

        let group_id = self.next_tellers_group_id();
        for (track_index, item_index) in targets {
            let Some(Item::Clip(clip)) = self
                .children
                .get_mut(track_index)
                .and_then(|track| track.items.get_mut(item_index))
            else {
                continue;
            };
            crate::set_tellers_group_id(&mut clip.metadata, group_id);
        }
        Some(group_id)
    }

    /// Ungroup the whole Tellers group(s) that the given clips belong to. The
    /// group id is removed from every member, not just the clips passed in.
    /// Sync (Link Group ID) membership is left untouched. Returns the number of
    /// clips that had a group id removed.
    pub fn ungroup_item(&mut self, item_ids: &[String]) -> usize {
        let mut group_ids = HashSet::new();
        for item_id in item_ids {
            let Some((track_index, item_index)) = self.clip_target(item_id) else {
                continue;
            };
            if let Item::Clip(clip) = &self.children[track_index].items[item_index] {
                if let Some(group_id) = crate::resolve_tellers_group_id(&clip.metadata) {
                    group_ids.insert(group_id);
                }
            }
        }

        let mut count = 0;
        for group_id in group_ids {
            for (track_index, item_index) in self.tellers_group_targets(group_id) {
                let Some(Item::Clip(clip)) = self
                    .children
                    .get_mut(track_index)
                    .and_then(|track| track.items.get_mut(item_index))
                else {
                    continue;
                };
                if crate::remove_tellers_group_id(&mut clip.metadata) {
                    count += 1;
                }
            }
        }
        count
    }

    /// Link the given clips into one new sync column (see
    /// [`Self::gather_sync_targets_into_one_group`] for where they move). A
    /// track the library created that this leaves without a clip is removed.
    /// Returns the new column's id, or `None` (nothing changed) when the
    /// clips cannot be linked.
    pub fn sync_item(&mut self, item_ids: &[String]) -> Option<i64> {
        let mut targets = Vec::new();
        let mut seen_targets = HashSet::new();
        for item_id in item_ids {
            let target = self.clip_target(item_id)?;
            if seen_targets.insert(target) {
                targets.push(target);
            }
        }
        if targets.len() < 2 {
            return None;
        }

        let backup = self.clone();
        let filled_auto_tracks = self.auto_audio_tracks_with_clips();
        let Some(targets) = self.gather_sync_targets_into_one_group(targets) else {
            *self = backup;
            return None;
        };
        let mut touched_sync_clips = Vec::new();
        for (track_index, item_index) in &targets {
            let Some(Item::Clip(clip)) = self
                .children
                .get_mut(*track_index)
                .and_then(|track| track.items.get_mut(*item_index))
            else {
                *self = backup;
                return None;
            };
            if let Some(sync_clips_id) = super::resolve_sync_clips_id(&clip.metadata) {
                touched_sync_clips.push(sync_clips_id);
                super::remove_resolve_sync_clips_id(&mut clip.metadata);
            }
        }
        self.cleanup_singleton_sync_clips(&touched_sync_clips);

        let sync_clips_id = self.next_sync_clips_id();
        for (track_index, item_index) in targets {
            let Some(Item::Clip(clip)) = self
                .children
                .get_mut(track_index)
                .and_then(|track| track.items.get_mut(item_index))
            else {
                *self = backup;
                return None;
            };
            super::set_resolve_sync_clips_id(&mut clip.metadata, sync_clips_id);
        }
        // Last, so the targets' indices above stay valid.
        self.drop_auto_tracks_emptied_since(&filled_auto_tracks);

        Some(sync_clips_id)
    }

    /// Clips synced by hand must end up in one group. The column's owner is
    /// its video track (two video clips cannot be synced: that would need a
    /// second video track), or the owner of the group of the highest audio
    /// track among the clips. A clip on a track of that group stays; one on a
    /// free track makes the owner adopt the track; one on a track of another
    /// group is moved, at the same time, to a track of the owner's group free
    /// over it and holding no other clip of the column, else to a new partner
    /// track created for the owner.
    /// Returns the updated targets, or `None` when the clips cannot be
    /// grouped.
    fn gather_sync_targets_into_one_group(
        &mut self,
        targets: Vec<(usize, usize)>,
    ) -> Option<Vec<(usize, usize)>> {
        let clip_ids: Vec<String> = targets
            .iter()
            .map(|&(track_index, item_index)| self.children[track_index].items[item_index].get_id())
            .collect::<Option<Vec<_>>>()?;
        let video_tracks: Vec<usize> = targets
            .iter()
            .map(|&(track_index, _)| track_index)
            .filter(|&track_index| self.children[track_index].kind == TrackKind::Video)
            .collect();
        if video_tracks.len() > 1 {
            return None;
        }
        let owner_index = match video_tracks.first() {
            Some(&video) => video,
            None => {
                let highest = targets.iter().map(|&(track_index, _)| track_index).max()?;
                self.group_owner_of(highest)
            }
        };
        let owner_id = self.children[owner_index].get_id()?;

        for clip_id in &clip_ids {
            let (track_index, item_index) = self.clip_target(clip_id)?;
            let (owner_index, _) = self.get_track_by_id(&owner_id)?;
            if track_index == owner_index || self.group_owner_of(track_index) == owner_index {
                continue;
            }
            let on_free_track = self.track_is_free(track_index);
            // Move the clip into the owner's group, at the same time.
            let start = self.children[track_index].start_time_of_item(item_index);
            let duration = self.children[track_index].items[item_index]
                .duration()
                .max(0.0);
            let kind = self.children[track_index].kind.clone();
            let taken: Vec<usize> = clip_ids
                .iter()
                .filter(|id| *id != clip_id)
                .filter_map(|id| self.clip_target(id).map(|(index, _)| index))
                .collect();
            let reusable = self
                .associated_track_indices(owner_index)
                .into_iter()
                .find(|&index| {
                    index != track_index
                        && self.children[index].kind == kind
                        && !taken.contains(&index)
                        && Stack::track_range_is_free(
                            &self.children[index],
                            start,
                            start + duration,
                        )
                })
                .and_then(|index| self.children[index].get_id());
            // A clip on a free track joins the group where it is, unless the
            // owner already has a track of its kind free over its range: it
            // then goes back there instead of adding another partner track.
            if on_free_track && reusable.is_none() {
                continue;
            }
            let item = self.children[track_index].delete_clip(item_index, true)?;
            let new_index = match reusable.and_then(|id| self.get_track_by_id(&id)) {
                Some((index, _)) => index,
                None => {
                    let (owner_index, _) = self.get_track_by_id(&owner_id)?;
                    let mut created = Vec::new();
                    self.create_partner_track(owner_index, kind, &[], &mut created)
                }
            };
            let inserted = self.children[new_index].insert_at_time(
                start,
                item,
                OverlapPolicy::Override,
                InsertPolicy::SplitAndInsert,
            );
            if !inserted.success {
                return None;
            }
        }
        // Free tracks are adopted by the sync id itself; nothing to record.
        clip_ids.iter().map(|id| self.clip_target(id)).collect()
    }
}
