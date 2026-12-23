use crate::metadata::{item_link_group_id, item_tellers_group_id, resolve_tellers_group_id};
use crate::{
    Clip, Gap, IdMetadataExt, InsertPolicy, Item, OverlapPolicy, Seconds, Stack, Track, TrackKind,
    TrackInsertResult,
};
use std::collections::{HashMap, HashSet};

mod stack_composite;
mod stack_insert_propagate;
mod stack_item_delete;
mod stack_item_enable;
mod stack_item_get;
mod stack_item_insert;
mod stack_item_link;
mod stack_item_move;
mod stack_item_replace;
mod stack_item_slip;
mod stack_item_speed;
mod stack_item_split;
mod stack_partner_tracks;
#[cfg(test)]
mod stack_partner_move_tests;
mod stack_resync;
mod stack_ripple;
mod stack_snap;
mod stack_split_edit_move;
mod stack_sync_guard;
pub(crate) use stack_sync_guard::misaligned_sync_tracks;
mod stack_track;
mod stack_transition_cuts;

pub use stack_snap::{SnapEdge, SnapMatch, SnapTarget};

use stack_item_split::SyncSplitIdPolicy;

const EPS: Seconds = 1e-9;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncedInsertResult {
    pub primary_clip_id: String,
    pub audio_clips: Vec<(String, usize)>,
    pub synced_video_clip_id: Option<String>,
    pub sync_clips_id: Option<i64>,
    pub created_track_indices: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InsertItemAtTimeResult {
    ItemId(String),
    Synced(SyncedInsertResult),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncTrackInfo {
    pub track_indices: Vec<usize>,
    pub track_ids: Vec<Option<String>>,
}

#[derive(Debug, Clone)]
struct SyncedInputs {
    audio: Vec<Item>,
    video: Option<Item>,
}

#[derive(Debug, Clone)]
struct SyncedMoveItem {
    track_index: usize,
    item_index: usize,
    track_kind: TrackKind,
    item: Item,
    is_selected: bool,
}

/// An already resolved landing position and the portion of a lifted clip
/// to place there. The move still lifts the clip's full original source slot.
#[derive(Clone, Copy)]
pub(crate) struct MoveTrim {
    pub(crate) start: Seconds,
    pub(crate) from_offset: Seconds,
    pub(crate) to_offset: Seconds,
}

fn move_item_for_placement(item: &Item, trim: Option<MoveTrim>) -> Option<Item> {
    match trim {
        Some(trim) => crate::track_methods::track_item_split::retain_item_range(
            item.clone(),
            trim.from_offset,
            trim.to_offset,
        ),
        None => Some(item.clone()),
    }
}

#[derive(Debug, Clone)]
struct SyncedClipState {
    track_index: usize,
    start: Seconds,
    duration: Seconds,
    source_start: Seconds,
    sync_clips_id: i64,
}

#[derive(Debug, Clone)]
struct FlattenedBoundary {
    track_indices: Vec<usize>,
}

fn shift_track_index_after_insert(track_index: &mut usize, inserted_track_index: usize) {
    if inserted_track_index <= *track_index {
        *track_index += 1;
    }
}

fn shift_track_indices_after_insert(track_indices: &mut [usize], inserted_track_index: usize) {
    for track_index in track_indices {
        shift_track_index_after_insert(track_index, inserted_track_index);
    }
}

fn shift_move_placements_after_insert(
    placements: &mut [(usize, Item, bool)],
    inserted_track_index: usize,
) {
    for (track_index, _, _) in placements {
        shift_track_index_after_insert(track_index, inserted_track_index);
    }
}

fn clamp_insertion_index(len: usize, index: isize) -> usize {
    if index < 0 {
        let pos = len as isize + index;
        if pos <= 0 {
            0
        } else if pos >= len as isize {
            len
        } else {
            pos as usize
        }
    } else {
        let idx = index as usize;
        if idx > len {
            len
        } else {
            idx
        }
    }
}

impl Stack {
    fn collect_timeline_ids(&self) -> HashSet<String> {
        let mut ids = HashSet::new();
        for track in &self.children {
            if let Some(id) = track.get_id() {
                if !id.is_empty() {
                    ids.insert(id);
                }
            }
            for item in &track.items {
                if let Some(id) = item.get_id() {
                    if !id.is_empty() {
                        ids.insert(id);
                    }
                }
            }
        }
        ids
    }

    fn ensure_unique_item_id(item: &mut Item, used_ids: &mut HashSet<String>) -> String {
        let current = item.get_id().filter(|id| !id.is_empty());
        if let Some(id) = current {
            if used_ids.insert(id.clone()) {
                return id;
            }
        }

        loop {
            let id = crate::types::gen_hex_id_12();
            if used_ids.insert(id.clone()) {
                item.set_id(Some(id.clone()));
                return id;
            }
        }
    }

    fn next_sync_clips_id(&self) -> i64 {
        self.children
            .iter()
            .flat_map(|track| track.items.iter())
            .filter_map(|item| match item {
                Item::Clip(clip) => resolve_sync_clips_id(&clip.metadata),
                Item::Gap(_) | Item::Composite(_) | Item::Transition(_) => None,
            })
            .max()
            .unwrap_or(0)
            + 1
    }

    pub(crate) fn next_tellers_group_id(&self) -> i64 {
        self.children
            .iter()
            .flat_map(|track| track.items.iter())
            .filter_map(|item| match item {
                Item::Clip(clip) => resolve_tellers_group_id(&clip.metadata),
                Item::Gap(_) | Item::Composite(_) | Item::Transition(_) => None,
            })
            .max()
            .unwrap_or(0)
            + 1
    }

    fn insert_gap_only(&mut self, track_index: usize, dest_time: Seconds, item: Item) -> bool {
        if track_index >= self.children.len() || item.duration() <= EPS {
            return false;
        }

        let duration = item.duration().max(0.0);
        let mut start = dest_time;
        let total = self.children[track_index].total_duration();
        if start < 0.0 {
            start = total - start;
        }
        if start < 0.0 {
            return false;
        }
        let end = start + duration;

        if start >= total - EPS {
            self.children[track_index].insert_at_time(
                start,
                item,
                OverlapPolicy::Override,
                InsertPolicy::InsertBefore,
            );
            return true;
        }

        if !range_is_gap_backed(&self.children[track_index], start, end) {
            return false;
        }

        let track = &mut self.children[track_index];
        split_gap_boundary(track, end);
        split_gap_boundary(track, start);

        self.children[track_index].insert_at_time(
            start,
            item,
            OverlapPolicy::Override,
            InsertPolicy::InsertBefore,
        );
        true
    }

    fn apply_sync_splits_for_column_insert(
        &mut self,
        start: Seconds,
        duration: Seconds,
        insert_policy: InsertPolicy,
        overlap_policy: OverlapPolicy,
        id_policy: SyncSplitIdPolicy,
        scope_track_indices: Option<&[usize]>,
    ) -> bool {
        let mut split_times = Vec::new();
        if matches!(insert_policy, InsertPolicy::SplitAndInsert) {
            split_times.push(start);
        }
        if overlap_policy == OverlapPolicy::Override && duration > EPS {
            if !split_times
                .iter()
                .any(|time| (*time - start).abs() <= EPS)
            {
                split_times.push(start);
            }
            if matches!(id_policy, SyncSplitIdPolicy::KeepShared) {
                split_times.push(start + duration);
            }
        }
        split_times.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
        split_times.dedup_by(|left, right| (*left - *right).abs() <= EPS);
        for split_time in split_times {
            if !self.split_sync_clips_at_time(split_time, id_policy, scope_track_indices) {
                return false;
            }
        }
        true
    }

    fn insert_at_time_with_sync_splits(
        &mut self,
        track_index: usize,
        insert_time: Seconds,
        item: Item,
        overlap_policy: OverlapPolicy,
        insert_policy: InsertPolicy,
    ) {
        if overlap_policy == OverlapPolicy::Push {
            let _ = self.children[track_index].insert_at_time(
                insert_time,
                item,
                overlap_policy,
                insert_policy,
            );
            return;
        }

        let prefer_cluster_with_video = self.children.get(track_index).is_some_and(|track| {
            track.kind == TrackKind::Video
        });
        let cluster = self.preferred_cluster_indices(track_index, prefer_cluster_with_video);
        let start = insertion_start_or_end_for_policy(
            &self.children[track_index],
            insert_time,
            insert_policy,
        )
        .unwrap_or(insert_time);
        let duration = item.duration().max(0.0);

        let primary_result = self.children[track_index].insert_at_time(
            insert_time,
            item,
            overlap_policy,
            insert_policy,
        );
        if primary_result.success {
            let updates = [(track_index, &primary_result)];
            let _ = self.propagate_insert_to_cluster(
                start,
                duration,
                overlap_policy,
                &updates,
                &cluster,
                None,
            );
        }
    }

    /// Video tracks other than `dest_track_index` free over `[start, end]`,
    /// nearest first, tracks nobody lists as a partner first.
    fn nearest_free_video_tracks(
        &self,
        dest_track_index: usize,
        start: Seconds,
        end: Seconds,
        exclude: &[usize],
    ) -> Vec<usize> {
        self.nearest_free_tracks_of_kind(TrackKind::Video, dest_track_index, start, end, exclude)
    }

    pub(super) fn nearest_free_tracks_of_kind(
        &self,
        kind: TrackKind,
        dest_track_index: usize,
        start: Seconds,
        end: Seconds,
        exclude: &[usize],
    ) -> Vec<usize> {
        let mut candidates: Vec<usize> = self
            .children
            .iter()
            .enumerate()
            .filter(|(track_index, track)| {
                *track_index != dest_track_index
                    && track.kind == kind
                    && !exclude.contains(track_index)
                    && (track_is_empty_boundary(track) || range_is_gap_backed(track, start, end))
            })
            .map(|(track_index, _)| track_index)
            .collect();
        candidates.sort_by_key(|&track_index| {
            (
                !self.track_is_free(track_index),
                track_index.abs_diff(dest_track_index),
                track_index,
            )
        });
        candidates
    }

    /// Whether `[start, end]` on `track` holds nothing (an empty or gap-only
    /// track, or a gap-backed range).
    pub(crate) fn track_range_is_free(track: &Track, start: Seconds, end: Seconds) -> bool {
        track_is_empty_boundary(track) || range_is_gap_backed(track, start, end)
    }

    pub(super) fn try_reuse_video_track_for_audio_move(
        &self,
        track_index: usize,
        audio_track_index: usize,
        dest_time: Seconds,
        end_time: Seconds,
        sync_clips_id: Option<i64>,
        use_sync_backed_track: bool,
        overlap_policy: OverlapPolicy,
        insert_policy: InsertPolicy,
    ) -> Option<usize> {
        if self.children.get(track_index)?.kind != TrackKind::Video {
            return None;
        }
        if range_is_gap_backed(&self.children[track_index], dest_time, end_time) {
            return Some(track_index);
        }
        let has_blocking_clip = range_has_blocking_clip(
            &self.children[track_index],
            dest_time,
            end_time,
            sync_clips_id,
        );
        let can_push_existing_boundary = overlap_policy == OverlapPolicy::Push
            && self.track_matches_primary_sync_boundary(audio_track_index, track_index);
        // Override + SplitAndInsert splits destination clips at the insert
        // point before the column lands, so an occupied cluster video track
        // is still the correct target (e.g. cut into link group 7 on Video 2).
        let will_split_for_override = overlap_policy == OverlapPolicy::Override
            && matches!(insert_policy, InsertPolicy::SplitAndInsert);
        if !has_blocking_clip || can_push_existing_boundary || will_split_for_override {
            return use_sync_backed_track.then_some(track_index);
        }
        None
    }

    pub(super) fn find_or_create_video_track_for_audio(
        &mut self,
        audio_track_index: usize,
        dest_time: Seconds,
        duration: Seconds,
        created_track_indices: &mut Vec<usize>,
        sync_clips_id: Option<i64>,
        use_sync_backed_track: bool,
        overlap_policy: OverlapPolicy,
        insert_policy: InsertPolicy,
    ) -> Option<usize> {
        let end_time = dest_time + duration;

        // Prefer the destination boundary cluster's own video track before a
        // physically adjacent video from a neighboring cluster (e.g. reuse
        // Video 2 when inserting on A9, not Main Video sitting above A9).
        let cluster = self.boundary_group_indices(audio_track_index);
        let mut cluster_video_tracks: Vec<usize> = cluster
            .iter()
            .copied()
            .filter(|&track_index| {
                self.children
                    .get(track_index)
                    .is_some_and(|track| track.kind == TrackKind::Video)
            })
            .collect();
        // Prefer the cluster video below the destination audio (Resolve
        // audio-over-video layout) before any video above the group.
        cluster_video_tracks.sort_by_key(|track_index| {
            if *track_index > audio_track_index {
                0
            } else {
                1
            }
        });
        for track_index in cluster_video_tracks {
            if let Some(track_index) = self.try_reuse_video_track_for_audio_move(
                track_index,
                audio_track_index,
                dest_time,
                end_time,
                sync_clips_id,
                use_sync_backed_track,
                overlap_policy,
                insert_policy,
            ) {
                return Some(track_index);
            }
        }

        // No cluster video can take the partner; any other video track that is
        // free over the column is still better than a brand-new one.
        if let Some(track_index) = self
            .nearest_free_video_tracks(audio_track_index, dest_time, end_time, &[])
            .into_iter()
            .next()
        {
            return Some(track_index);
        }

        let mut audio_end = audio_track_index + 1;
        while audio_end < self.children.len() && self.children[audio_end].kind == TrackKind::Audio {
            audio_end += 1;
        }

        // Create the new video track directly below the moving audio group.
        let insert_at = audio_end;
        let track = self.new_numbered_track(TrackKind::Video);
        self.children.insert(insert_at, track);
        created_track_indices.push(insert_at);
        Some(insert_at)
    }

    fn item_occupies_column(
        &self,
        track_index: usize,
        item_index: usize,
        column_start: Seconds,
        column_duration: Seconds,
    ) -> bool {
        let Some(track) = self.children.get(track_index) else {
            return false;
        };
        if item_index >= track.items.len() {
            return false;
        }
        (track.start_time_of_item(item_index) - column_start).abs() <= EPS
            && (track.items[item_index].duration() - column_duration).abs() <= EPS
    }

    fn delete_clips_at_indices(
        &mut self,
        targets: Vec<(usize, usize)>,
        replace_with_gap: bool,
    ) -> Vec<(usize, Item)> {
        self.delete_selected_items(targets, replace_with_gap, false)
    }

    fn delete_selected_items(
        &mut self,
        mut targets: Vec<(usize, usize)>,
        replace_with_gap: bool,
        keep_neighbor_ids: bool,
    ) -> Vec<(usize, Item)> {
        targets.sort_by(|a, b| b.cmp(a));
        targets.dedup();
        let mut removed = Vec::new();
        let mut used_ids = replace_with_gap.then(|| self.collect_timeline_ids());
        for (ti, ii) in targets {
            if ti >= self.children.len() {
                continue;
            }
            let track = &mut self.children[ti];
            if ii >= track.items.len() {
                continue;
            }
            if matches!(track.items[ii], Item::Gap(_)) && replace_with_gap {
                continue;
            }
            if track.items[ii].is_transition() {
                // Transitions take no track time, so the time-range delete below
                // would be a no-op; drop the item directly instead.
                let removed_item = track.items.remove(ii);
                removed.push((ti, removed_item));
                continue;
            }
            let start = track.start_time_of_item(ii);
            let removed_item = if keep_neighbor_ids {
                // A guarded split assigned the surviving fragment its ID.
                // Delete the selected item without inferring a shared identity.
                track.delete_clip_at(ii, replace_with_gap)
            } else {
                let end = start + track.items[ii].duration().max(0.0);
                track.delete_range(start, end, replace_with_gap).pop()
            };
            let Some(removed_item) = removed_item else {
                continue;
            };
            if replace_with_gap {
                if let (Some(used_ids), Some(item)) = (
                    &mut used_ids,
                    track
                        .get_item_at_time(start)
                        .and_then(|gap_index| track.items.get_mut(gap_index)),
                ) {
                    if matches!(item, Item::Gap(_)) {
                        Self::ensure_unique_item_id(item, used_ids);
                    }
                }
            }
            removed.push((ti, removed_item));
        }
        removed.reverse();
        removed
    }

    fn delete_item_targets(&self, item_id: &str) -> Option<Vec<(usize, usize)>> {
        let (track_index, item_index, item) = self.get_item(item_id)?;
        if matches!(item, Item::Gap(_)) {
            return None;
        }
        let sync_clips_id = match &item {
            Item::Clip(clip) => resolve_sync_clips_id(&clip.metadata),
            Item::Gap(_) | Item::Composite(_) | Item::Transition(_) => None,
        };
        if let Some(sync_id) = sync_clips_id {
            Some(self.synced_clips_targets(sync_id))
        } else {
            Some(vec![(track_index, item_index)])
        }
    }

    /// Like [`delete_item_targets`], but expands to the whole Tellers group when
    /// the item belongs to one (including each member's sync partners). Used only
    /// by the public delete entry points; the internal synced-move path keeps
    /// using the sync-only [`delete_item_targets`].
    fn delete_item_group_targets(&self, item_id: &str) -> Option<Vec<(usize, usize)>> {
        let mut targets = self.delete_item_targets(item_id)?;
        let (_, _, item) = self.get_item(item_id)?;
        if let Item::Clip(clip) = item {
            if let Some(group_id) = resolve_tellers_group_id(&clip.metadata) {
                for member in self.tellers_group_targets(group_id) {
                    targets.push(member);
                    if let Some(Item::Clip(member_clip)) = self
                        .children
                        .get(member.0)
                        .and_then(|track| track.items.get(member.1))
                    {
                        if let Some(sync_id) = resolve_sync_clips_id(&member_clip.metadata) {
                            targets.extend(self.synced_clips_targets(sync_id));
                        }
                    }
                }
            }
        }
        Some(targets)
    }

    fn delete_item_replace_with_gap(
        &mut self,
        item_id: &str,
        keep_neighbor_ids: bool,
    ) -> Vec<(usize, Item)> {
        let Some(targets) = self.delete_item_group_targets(item_id) else {
            return Vec::new();
        };
        let removed = self.delete_selected_items(targets, true, keep_neighbor_ids);
        if !removed.is_empty() {
            self.sanitize();
        }
        removed
    }

    fn sync_groups_behind_clips(&self, clips_to_delete: &[(usize, usize)]) -> HashSet<i64> {
        let mut sync_groups = HashSet::new();
        for &(ti, ii) in clips_to_delete {
            let Some(track) = self.children.get(ti) else {
                continue;
            };
            for item in track.items.iter().skip(ii + 1) {
                if let Item::Clip(clip) = item {
                    if let Some(sync_id) = resolve_sync_clips_id(&clip.metadata) {
                        sync_groups.insert(sync_id);
                    }
                }
            }
        }
        sync_groups
    }

    fn collapse_mutation_tracks(
        &self,
        clips_to_delete: &[(usize, usize)],
        sync_groups_behind: &HashSet<i64>,
    ) -> HashSet<usize> {
        let mut tracks: HashSet<usize> = clips_to_delete.iter().map(|(ti, _)| *ti).collect();
        for (sync_id, sync_tracks) in self.tracks_by_sync_clips_id() {
            if sync_groups_behind.contains(&sync_id) {
                tracks.extend(sync_tracks);
            }
        }
        tracks
    }

    fn delete_item_collapse(&mut self, item_id: &str, keep_neighbor_ids: bool) -> Vec<(usize, Item)> {
        let Some((track_index, item_index, item)) = self.get_item(item_id) else {
            return Vec::new();
        };

        if matches!(item, Item::Gap(_)) {
            let removed = self.delete_selected_items(
                vec![(track_index, item_index)],
                false,
                keep_neighbor_ids,
            );
            if !removed.is_empty() {
                self.sanitize();
            }
            return removed;
        }

        let Some(clips_to_delete) = self.delete_item_group_targets(item_id) else {
            return Vec::new();
        };
        if clips_to_delete.is_empty() {
            return Vec::new();
        }

        let column_start = self.children[track_index].start_time_of_item(item_index);
        let column_end = column_start + item.duration().max(0.0);
        let sync_groups_behind = self.sync_groups_behind_clips(&clips_to_delete);
        let tracks_to_mutate =
            self.collapse_mutation_tracks(&clips_to_delete, &sync_groups_behind);

        let mut removed = self.delete_selected_items(clips_to_delete, false, keep_neighbor_ids);
        let mutated_tracks: HashSet<usize> = removed.iter().map(|(ti, _)| *ti).collect();

        let mut pending_range_tracks: Vec<_> = tracks_to_mutate
            .into_iter()
            .filter(|ti| !mutated_tracks.contains(ti))
            .collect();
        pending_range_tracks.sort_unstable();
        pending_range_tracks.dedup();

        for ti in pending_range_tracks {
            let Some(track) = self.children.get_mut(ti) else {
                continue;
            };
            for removed_item in track.delete_range(column_start, column_end, false) {
                removed.push((ti, removed_item));
            }
        }

        if !removed.is_empty() {
            self.sanitize();
        }
        removed
    }

    fn delete_sync_clips(
        &mut self,
        sync_clips_id: i64,
        replace_with_gap: bool,
    ) -> Vec<(usize, Item)> {
        self.delete_clips_at_indices(self.synced_clips_targets(sync_clips_id), replace_with_gap)
    }

    fn clip_target(&self, item_id: &str) -> Option<(usize, usize)> {
        let (track_index, item_index, item) = self.get_item(item_id)?;
        matches!(item, Item::Clip(_)).then_some((track_index, item_index))
    }

    /// The tracks each sync column sits on, in stack order. For edits that
    /// follow many columns: [`Self::synced_clips_targets`] searches the whole
    /// stack for each one.
    fn tracks_by_sync_clips_id(&self) -> HashMap<i64, Vec<usize>> {
        let mut tracks: HashMap<i64, Vec<usize>> = HashMap::new();
        for (track_index, track) in self.children.iter().enumerate() {
            for item in &track.items {
                let Item::Clip(clip) = item else {
                    continue;
                };
                let Some(sync_clips_id) = resolve_sync_clips_id(&clip.metadata) else {
                    continue;
                };
                let on = tracks.entry(sync_clips_id).or_default();
                if on.last() != Some(&track_index) {
                    on.push(track_index);
                }
            }
        }
        tracks
    }

    fn synced_clips_targets(&self, sync_clips_id: i64) -> Vec<(usize, usize)> {
        let mut targets = Vec::new();
        for (ti, track) in self.children.iter().enumerate() {
            for (ii, item) in track.items.iter().enumerate() {
                if let Item::Clip(clip) = item {
                    if resolve_sync_clips_id(&clip.metadata) == Some(sync_clips_id) {
                        targets.push((ti, ii));
                    }
                }
            }
        }
        targets
    }

    fn tellers_group_targets(&self, group_id: i64) -> Vec<(usize, usize)> {
        let mut targets = Vec::new();
        for (ti, track) in self.children.iter().enumerate() {
            for (ii, item) in track.items.iter().enumerate() {
                if let Item::Clip(clip) = item {
                    if resolve_tellers_group_id(&clip.metadata) == Some(group_id) {
                        targets.push((ti, ii));
                    }
                }
            }
        }
        targets
    }

    /// Build the list of moves for a grouped move of `item_id` to
    /// `dest_track_id` / `dest_time`. Returns `None` when the selected clip is
    /// not part of a Tellers group.
    ///
    /// Each entry is `(representative_item_id, dest_track_id, dest_time)`. A
    /// sub-unit is one aligned sync column or a single clip, including offset
    /// linked partners. Only one representative per aligned column is emitted. The selected
    /// clip's sub-unit moves to the requested destination track; every other
    /// sub-unit shifts by the same delta on its own track.
    ///
    /// The transaction lifts all sources before ordering destination insertions.
    fn tellers_group_move_plan(
        &self,
        item_id: &str,
        dest_track_id: &str,
        dest_time: Seconds,
    ) -> Option<Vec<(String, String, Seconds)>> {
        let (_, _, selected_item) = self.get_item(item_id)?;
        item_tellers_group_id(selected_item)?;
        self.offset_move_plan(item_id, &[], dest_track_id, dest_time)
    }

    /// Like [`Stack::tellers_group_move_plan`], for the selected clip plus
    /// `other_ids`: every sub-unit of each of them (and of their Tellers
    /// groups) shifts by the selected clip's delta. Returns `None` when the
    /// selected item is missing or is a gap.
    fn offset_move_plan(
        &self,
        item_id: &str,
        other_ids: &[String],
        dest_track_id: &str,
        dest_time: Seconds,
    ) -> Option<Vec<(String, String, Seconds)>> {
        let (selected_track_index, selected_item_index, _) = self.get_item(item_id)?;
        let selected_start =
            self.children[selected_track_index].start_time_of_item(selected_item_index);
        let delta = dest_time - selected_start;

        let column_ids = |id: &str| -> Vec<String> {
            self.synced_move_items(id)
                .map(|items| items.into_iter().filter_map(|m| m.item.get_id()).collect())
                .unwrap_or_else(|| vec![id.to_string()])
        };

        // (rep_id, dest_track_id, dest_time). The selected sub-unit
        // goes to the requested destination track; the rest stay on their own.
        let mut moves = vec![(
            item_id.to_string(),
            dest_track_id.to_string(),
            dest_time,
        )];
        let mut seen_ids: HashSet<String> = column_ids(item_id).into_iter().collect();
        let mut targets = self.delete_item_group_targets(item_id)?;
        for id in other_ids {
            if matches!(self.get_item(id), Some((_, _, Item::Clip(_)))) {
                targets.extend(self.delete_item_group_targets(id).unwrap_or_default());
            }
        }
        for (track_index, item_index) in targets {
            let Some(Item::Clip(clip)) = self
                .children
                .get(track_index)
                .and_then(|track| track.items.get(item_index))
            else {
                continue;
            };
            let Some(rep_id) = clip.get_id() else {
                continue;
            };
            if seen_ids.contains(&rep_id) {
                continue;
            }
            seen_ids.extend(column_ids(&rep_id));
            let Some(track_id) = self.children[track_index].get_id() else {
                continue;
            };
            let rep_start = self.children[track_index].start_time_of_item(item_index);
            moves.push((rep_id, track_id, rep_start + delta));
        }

        Some(moves)
    }

    fn sync_column_targets_at(
        &self,
        sync_clips_id: i64,
        column_start: Seconds,
        column_duration: Seconds,
    ) -> Vec<(usize, usize)> {
        self.synced_clips_targets(sync_clips_id)
            .into_iter()
            .filter(|(track_index, item_index)| {
                self.item_occupies_column(*track_index, *item_index, column_start, column_duration)
            })
            .collect()
    }

    fn is_independent_sync_column(
        &self,
        sync_clips_id: i64,
        column_start: Seconds,
        column_duration: Seconds,
    ) -> bool {
        self.sync_column_targets_at(sync_clips_id, column_start, column_duration)
            .len()
            > 1
    }

    fn item_is_unsynced(item: &Item) -> bool {
        match item {
            Item::Clip(clip) => resolve_sync_clips_id(&clip.metadata).is_none(),
            Item::Gap(_) | Item::Composite(_) | Item::Transition(_) => true,
        }
    }

    /// Every track in the cluster has an unsynced item at `column_start` with `duration`.
    /// This is the column shape produced by `insert_synced_item_at_time` padding.
    fn is_cluster_column_at(
        &self,
        cluster: &[usize],
        column_start: Seconds,
        duration: Seconds,
    ) -> bool {
        cluster.len() > 1
            && cluster.iter().all(|&track_index| {
                let Some(track) = self.children.get(track_index) else {
                    return false;
                };
                let Some(item_index) = track.get_item_at_time(column_start) else {
                    return false;
                };
                (track.start_time_of_item(item_index) - column_start).abs() <= EPS
                    && Self::item_is_unsynced(&track.items[item_index])
                    && (track.items[item_index].duration() - duration).abs() <= EPS
            })
    }

    /// Resize an insert-style cluster column: unsynced items at the same start on
    /// every bound track, then realign synced assets across the cluster.
    fn apply_cluster_column_duration_change(
        &mut self,
        item_id: &str,
        cluster: &[usize],
        column_start: Seconds,
        old_duration: Seconds,
        new_duration: Seconds,
        source_start_time: Seconds,
        clamp_to_media: bool,
    ) -> bool {
        for &track_index in cluster {
            let Some(track) = self.children.get_mut(track_index) else {
                return false;
            };
            let Some(item_index) = track.get_item_at_time(column_start) else {
                return false;
            };
            if (track.start_time_of_item(item_index) - column_start).abs() > EPS {
                return false;
            }
            let item = &mut track.items[item_index];
            if !Self::item_is_unsynced(item) {
                return false;
            }
            if (item.duration() - old_duration).abs() > EPS {
                return false;
            }
            if item.get_id().as_deref() == Some(item_id) {
                if let Item::Clip(clip) = item {
                    let _ = clip;
                    set_item_source_start(item, source_start_time);
                }
            }
            item.set_duration(new_duration);
            if clamp_to_media {
                item.clamp_to_active_available_range();
            }
            track.sanitize_preserving_all_gap_track();
        }

        true
    }

    fn synced_clip_states(&self) -> HashMap<String, SyncedClipState> {
        let mut states = HashMap::new();
        for (track_index, track) in self.children.iter().enumerate() {
            let mut end: Seconds = 0.0;
            for item in &track.items {
                let start = end;
                end += item.duration().max(0.0);
                let Item::Clip(clip) = item else {
                    continue;
                };
                let Some(sync_clips_id) = resolve_sync_clips_id(&clip.metadata) else {
                    continue;
                };
                let Some(id) = item.get_id() else {
                    continue;
                };
                states.insert(
                    id,
                    SyncedClipState {
                        track_index,
                        start,
                        duration: item.duration().max(0.0),
                        source_start: item_source_start(item),
                        sync_clips_id,
                    },
                );
            }
        }
        states
    }

    fn cleanup_singleton_sync_clips(&mut self, sync_clips_ids: &[i64]) -> usize {
        let mut count = 0;
        let mut seen = HashSet::new();
        for sync_clips_id in sync_clips_ids {
            if !seen.insert(*sync_clips_id) {
                continue;
            }
            let targets = self.synced_clips_targets(*sync_clips_id);
            if targets.len() > 1 {
                continue;
            }
            for (track_index, item_index) in targets {
                let Some(Item::Clip(clip)) = self
                    .children
                    .get_mut(track_index)
                    .and_then(|track| track.items.get_mut(item_index))
                else {
                    continue;
                };
                if remove_resolve_sync_clips_id(&mut clip.metadata) {
                    count += 1;
                }
            }
        }
        count
    }

    fn set_item_sync_clips(item: &mut Item, sync_clips_id: Option<i64>) {
        let Item::Clip(clip) = item else {
            return;
        };
        if let Some(sync_clips_id) = sync_clips_id {
            set_resolve_sync_clips_id(&mut clip.metadata, sync_clips_id);
        } else {
            remove_resolve_sync_clips_id(&mut clip.metadata);
        }
    }

    pub(crate) fn new_numbered_track(&self, kind: TrackKind) -> Track {
        let prefix = match kind {
            TrackKind::Audio => "A",
            TrackKind::Video => "V",
            TrackKind::Other => "T",
        };
        let used: HashSet<_> = self
            .children
            .iter()
            .flat_map(|track| [track.get_id(), track.name.clone()])
            .flatten()
            .collect();
        let id = (1..=99)
            .map(|index| format!("{prefix}{index}"))
            .find(|candidate| !used.contains(candidate))
            .unwrap_or_else(crate::types::gen_hex_id_12);
        let mut track = Track::new(kind, Some(id.clone()));
        track.name = Some(id);
        track.set_auto_created(true);
        track
    }

    fn prepare_synced_item(
        item: Item,
        duration: Seconds,
        sync_clips_id: Option<i64>,
        used_ids: &mut HashSet<String>,
    ) -> Option<(Item, String)> {
        let Item::Clip(mut clip) = item else {
            return None;
        };
        clip.source_range.duration.set_from_seconds(duration);
        clamp_clip_to_active_available_range(&mut clip);
        let clamped_duration = clip.source_range.duration.to_seconds();
        if clamped_duration + EPS < duration || clamped_duration <= EPS
        {
            return None;
        }

        let mut item = Item::Clip(clip);
        Self::set_item_sync_clips(&mut item, sync_clips_id);
        let id = Self::ensure_unique_item_id(&mut item, used_ids);
        Some((item, id))
    }

    fn prepare_synced_item_preserve_duration(
        item: Item,
        sync_clips_id: Option<i64>,
        used_ids: &mut HashSet<String>,
    ) -> Option<(Item, String)> {
        let Item::Clip(mut clip) = item else {
            return None;
        };
        clamp_clip_to_active_available_range(&mut clip);
        if clip.source_range.duration.to_seconds() <= EPS {
            return None;
        }

        let mut item = Item::Clip(clip);
        Self::set_item_sync_clips(&mut item, sync_clips_id);
        let id = Self::ensure_unique_item_id(&mut item, used_ids);
        Some((item, id))
    }

    fn synced_insert_column_span(primary_duration: Seconds, inputs: &SyncedInputs) -> Seconds {
        let mut span = primary_duration;
        for item in &inputs.audio {
            if let Some(duration) = Self::sanitized_clip_duration(item) {
                span = span.max(duration);
            }
        }
        if let Some(video_item) = &inputs.video {
            if let Some(duration) = Self::sanitized_clip_duration(video_item) {
                span = span.max(duration);
            }
        }
        span
    }

    fn sanitized_clip_duration(item: &Item) -> Option<Seconds> {
        let Item::Clip(mut clip) = item.clone() else {
            return None;
        };
        clamp_clip_to_active_available_range(&mut clip);
        let duration = clip.source_range.duration.to_seconds().max(0.0);
        (duration > EPS).then_some(duration)
    }

    fn synced_inputs_match_duration(duration: Seconds, inputs: &SyncedInputs) -> bool {
        for audio_item in &inputs.audio {
            let Some(audio_duration) = Self::sanitized_clip_duration(audio_item) else {
                return false;
            };
            if (audio_duration - duration).abs() > EPS {
                return false;
            }
        }
        if let Some(video_item) = &inputs.video {
            let Some(video_duration) = Self::sanitized_clip_duration(video_item) else {
                return false;
            };
            if (video_duration - duration).abs() > EPS {
                return false;
            }
        }

        true
    }

    fn normalize_synced_inputs(
        synced_audio_clips: Option<Vec<Item>>,
        synced_video_clip: Option<Item>,
    ) -> SyncedInputs {
        let mut inputs = SyncedInputs {
            audio: synced_audio_clips.unwrap_or_default(),
            video: synced_video_clip,
        };
        for item in &mut inputs.audio {
            item.clamp_to_active_available_range();
        }
        if let Some(video) = &mut inputs.video {
            video.clamp_to_active_available_range();
        }
        inputs
    }

    pub(super) fn shift_insert_track_indices_after_create(
        inserted_at: usize,
        dest_track_index: &mut usize,
        cluster: &mut [usize],
        audio_slots: &mut [usize],
        created_track_indices: &mut [usize],
    ) {
        if inserted_at <= *dest_track_index {
            *dest_track_index += 1;
        }
        for index in cluster.iter_mut() {
            if *index >= inserted_at {
                *index += 1;
            }
        }
        for index in audio_slots.iter_mut() {
            if *index >= inserted_at {
                *index += 1;
            }
        }
        for index in created_track_indices.iter_mut() {
            if *index >= inserted_at {
                *index += 1;
            }
        }
    }

    /// Sync ids of the clips on `track_index` overlapping `[start, end]`.
    pub(super) fn sync_clips_ids_in_range(
        &self,
        track_index: usize,
        start: Seconds,
        end: Seconds,
    ) -> HashSet<i64> {
        let mut ids = HashSet::new();
        let Some(track) = self.children.get(track_index) else {
            return ids;
        };
        let mut pos: Seconds = 0.0;
        for item in &track.items {
            let item_start = pos;
            let item_end = pos + item.duration().max(0.0);
            pos = item_end;
            if item_end <= start + EPS || item_start >= end - EPS {
                continue;
            }
            if let Item::Clip(clip) = item {
                if let Some(sync_clips_id) = resolve_sync_clips_id(&clip.metadata) {
                    ids.insert(sync_clips_id);
                }
            }
        }
        ids
    }

    /// True when every clip on `track_index` overlapping `[start, end]` belongs
    /// to one of `sync_clips_ids` (gaps never block).
    pub(super) fn range_only_holds_sync_clips(
        &self,
        track_index: usize,
        start: Seconds,
        end: Seconds,
        sync_clips_ids: &HashSet<i64>,
    ) -> bool {
        let Some(track) = self.children.get(track_index) else {
            return false;
        };
        let mut pos: Seconds = 0.0;
        for item in &track.items {
            let item_start = pos;
            let item_end = pos + item.duration().max(0.0);
            pos = item_end;
            if item_end <= start + EPS || item_start >= end - EPS {
                continue;
            }
            if let Item::Clip(clip) = item {
                if !resolve_sync_clips_id(&clip.metadata)
                    .is_some_and(|sync_clips_id| sync_clips_ids.contains(&sync_clips_id))
                {
                    return false;
                }
            }
        }
        true
    }

    pub(super) fn track_sync_clips_ids(&self, track_index: usize) -> HashSet<i64> {
        let Some(track) = self.children.get(track_index) else {
            return HashSet::new();
        };
        track
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Clip(clip) => resolve_sync_clips_id(&clip.metadata),
                Item::Gap(_) | Item::Composite(_) | Item::Transition(_) => None,
            })
            .collect()
    }

    pub(super) fn tracks_share_sync_clips(
        &self,
        left_track_index: usize,
        right_track_index: usize,
    ) -> bool {
        if left_track_index == right_track_index {
            return true;
        }
        let left_groups = self.track_sync_clips_ids(left_track_index);
        !left_groups.is_empty()
            && self
                .track_sync_clips_ids(right_track_index)
                .iter()
                .any(|sync_clips_id| left_groups.contains(sync_clips_id))
    }

    fn flatten_boundary_for_sync_clips(
        &self,
        anchor_track_index: usize,
        sync_clips: &[i64],
    ) -> FlattenedBoundary {
        if anchor_track_index >= self.children.len() {
            return FlattenedBoundary {
                track_indices: Vec::new(),
            };
        }

        let mut track_indices = Vec::new();
        match self.children[anchor_track_index].kind {
            TrackKind::Video => {
                for track_index in (0..anchor_track_index).rev() {
                    if self.children[track_index].kind != TrackKind::Audio {
                        break;
                    }
                    if track_is_empty_boundary(&self.children[track_index]) {
                        track_indices.push(track_index);
                        break;
                    }
                    if !self
                        .track_matches_primary_sync_boundary(anchor_track_index, track_index)
                    {
                        break;
                    }
                    track_indices.push(track_index);
                }
                track_indices.reverse();
                track_indices.push(anchor_track_index);
                if !sync_clips.is_empty() {
                    for track_index in (anchor_track_index + 1)..self.children.len() {
                        if self.children[track_index].kind != TrackKind::Audio {
                            break;
                        }
                        if track_is_empty_boundary(&self.children[track_index]) {
                            track_indices.push(track_index);
                            break;
                        }
                        if !self
                            .track_matches_primary_sync_boundary(anchor_track_index, track_index)
                        {
                            break;
                        }
                        track_indices.push(track_index);
                    }
                }
            }
            TrackKind::Audio => {
                let mut audio_start = anchor_track_index;
                while audio_start > 0 && self.children[audio_start - 1].kind == TrackKind::Audio {
                    let previous = audio_start - 1;
                    if track_is_empty_boundary(&self.children[previous])
                        || !self.track_matches_primary_sync_boundary(anchor_track_index, previous)
                    {
                        break;
                    }
                    audio_start = previous;
                }
                if !sync_clips.is_empty() {
                    let previous_video_index = audio_start.checked_sub(1);
                    if let Some(video_index) = previous_video_index {
                        if self.children[video_index].kind == TrackKind::Video
                            && self
                                .track_matches_primary_sync_boundary(anchor_track_index, video_index)
                        {
                            track_indices.push(video_index);
                        }
                    }
                }
                for track_index in audio_start..self.children.len() {
                    if self.children[track_index].kind != TrackKind::Audio {
                        break;
                    }
                    if track_index != anchor_track_index
                        && !track_is_empty_boundary(&self.children[track_index])
                        && !self.track_matches_primary_sync_boundary(
                            anchor_track_index,
                            track_index,
                        )
                    {
                        break;
                    }
                    track_indices.push(track_index);
                    if track_index != anchor_track_index
                        && track_is_empty_boundary(&self.children[track_index])
                    {
                        break;
                    }
                }
                let video_index = track_indices.last().copied().unwrap_or(anchor_track_index) + 1;
                if video_index < self.children.len()
                    && self.children[video_index].kind == TrackKind::Video
                    && self.track_matches_primary_sync_boundary(anchor_track_index, video_index)
                {
                    track_indices.push(video_index);
                }
            }
            TrackKind::Other => track_indices.push(anchor_track_index),
        }

        FlattenedBoundary { track_indices }
    }

    fn track_matches_primary_sync_boundary(
        &self,
        primary_track_index: usize,
        candidate_track_index: usize,
    ) -> bool {
        self.tracks_share_sync_clips(primary_track_index, candidate_track_index)
    }

    fn boundary_track_indices_for_anchors(
        &self,
        sync_clips: &[i64],
        anchor_track_indices: &[usize],
        excluded_track_indices: &[usize],
    ) -> Vec<usize> {
        let mut track_indices = Vec::new();
        for anchor_track_index in anchor_track_indices {
            for track_index in &self
                .flatten_boundary_for_sync_clips(*anchor_track_index, sync_clips)
                .track_indices
            {
                if excluded_track_indices.contains(track_index) {
                    continue;
                }
                if !track_indices.contains(track_index) {
                    track_indices.push(*track_index);
                }
            }
        }
        track_indices
    }

    /// After a resize on `modified_track_indices`, make every sync column that
    /// changed there carry the same change on its partner tracks. The change
    /// is read from the clip itself (or its surviving fragment), never from
    /// the overlap policy, so partners mirror what actually happened:
    ///
    /// - a clip that moved by `start_delta` with its length kept (it was
    ///   pushed, or pulled back) ripples its partner tracks by the same delta
    ///   at its position, once per track and position, so unrelated content
    ///   after it on the partner track moves along as it did on the primary;
    /// - a clip that got shorter inside its old span (trimmed at either end)
    ///   is trimmed in place on the partners, gaps filling what it left and
    ///   the media offset following a head trim;
    /// - a clip that grew past its old end overrides what follows on the
    ///   partners, as it did on the primary.
    fn sync_changed_groups_after_resize(
        &mut self,
        before_states: &HashMap<String, SyncedClipState>,
        modified_track_indices: &[usize],
        excluded_ids: &HashSet<String>,
        _overlap_policy: OverlapPolicy,
    ) -> bool {
        struct GroupChange {
            sync_clips_id: i64,
            primary_start: Seconds,
            start_delta: Seconds,
            old_duration: Seconds,
            new_duration: Seconds,
            source_delta: Seconds,
        }
        // Every synced clip is looked at, so each lookup below is one in an
        // index: searching the stack for each made an edit quadratic in the
        // number of synced clips.
        let mut places: HashMap<String, (usize, usize, Seconds)> = HashMap::new();
        for (track_index, track) in self.children.iter().enumerate() {
            let mut end: Seconds = 0.0;
            for (item_index, item) in track.items.iter().enumerate() {
                let start = end;
                end += item.duration().max(0.0);
                if let Some(id) = item.get_id() {
                    places.entry(id).or_insert((track_index, item_index, start));
                }
            }
        }
        // The synced clips of the tracks the edit left alone, by sync id.
        let mut partners_by_sync_id: HashMap<i64, Vec<(&String, &SyncedClipState)>> =
            HashMap::new();
        for (id, state) in before_states {
            if !modified_track_indices.contains(&state.track_index) {
                partners_by_sync_id
                    .entry(state.sync_clips_id)
                    .or_default()
                    .push((id, state));
            }
        }
        let partners_of = |sync_clips_id: i64| {
            partners_by_sync_id
                .get(&sync_clips_id)
                .map_or(&[][..], Vec::as_slice)
        };

        let mut seen = HashSet::new();
        let mut changes: Vec<GroupChange> = Vec::new();
        let mut removed_groups: Vec<i64> = Vec::new();
        for (id, before) in before_states {
            if excluded_ids.contains(id) || !modified_track_indices.contains(&before.track_index) {
                continue;
            }
            let place = places.get(id).copied().or_else(|| {
                self.surviving_sync_fragment(before)
                    .map(|(track_index, item_index, _)| {
                        let start = self.children[track_index].start_time_of_item(item_index);
                        (track_index, item_index, start)
                    })
            });
            let Some((track_index, item_index, start)) = place else {
                // The clip was wiped out entirely: its column goes with it.
                if seen.insert(before.sync_clips_id) {
                    removed_groups.push(before.sync_clips_id);
                }
                continue;
            };
            let item = &self.children[track_index].items[item_index];
            let duration = item.duration().max(0.0);
            let start_delta = start - before.start;
            if (start_delta.abs() > EPS || (duration - before.duration).abs() > EPS)
                && seen.insert(before.sync_clips_id)
            {
                changes.push(GroupChange {
                    sync_clips_id: before.sync_clips_id,
                    primary_start: before.start,
                    start_delta,
                    old_duration: before.duration,
                    new_duration: duration,
                    source_delta: item_source_start(item) - before.source_start,
                });
            }
        }
        changes.sort_by(|a, b| a.primary_start.total_cmp(&b.primary_start));

        // Partners of a removed column leave a gap where they were, as the
        // overridden clip did on the primary track.
        for sync_clips_id in removed_groups {
            for (partner_id, _) in partners_of(sync_clips_id) {
                let Some((track_index, item_index, _)) = self.get_item(partner_id) else {
                    continue;
                };
                self.children[track_index].delete_clip(item_index, true);
                self.children[track_index].sanitize_preserving_all_gap_track();
            }
        }

        // Ripple already applied on a partner track: (from time, delta).
        let mut applied: HashMap<usize, Vec<(Seconds, Seconds)>> = HashMap::new();
        // Partner tracks sanitized since they were last changed.
        let mut clean: HashSet<usize> = HashSet::new();
        for change in changes {
            for (partner_id, before) in partners_of(change.sync_clips_id) {
                // Nothing below moves a clip to another track, so its track is
                // still the one it was on; the clip itself may be gone.
                let Some(&(track_index, _, _)) = places.get(*partner_id) else {
                    continue;
                };
                // How far earlier ripples on this track already moved it.
                let already_shifted = applied
                    .get(&track_index)
                    .map(|gaps| {
                        gaps.iter()
                            .filter(|(from, _)| *from <= before.start + EPS)
                            .map(|(_, delta)| *delta)
                            .sum::<Seconds>()
                    })
                    .unwrap_or(0.0);
                let old_start = before.start + already_shifted;
                let old_end = old_start + before.duration;
                let new_end_rel = change.start_delta + change.new_duration;
                let trimmed_in_place = change.start_delta >= -EPS
                    && new_end_rel <= change.old_duration + EPS
                    && change.new_duration < change.old_duration - EPS;
                let delta = change.start_delta - already_shifted;

                // A ripple carries every later column along: those partners
                // are in place already, on a track with nothing to clean up.
                let in_place = !trimmed_in_place
                    && delta.abs() <= EPS
                    && (change.new_duration - change.old_duration).abs() <= EPS
                    && change.source_delta.abs() <= EPS;
                if in_place && clean.contains(&track_index) {
                    continue;
                }
                let Some((track_index, item_index, _)) = self.get_item(partner_id) else {
                    continue;
                };
                clean.remove(&track_index);

                if trimmed_in_place {
                    if change.start_delta > EPS {
                        self.resize_synced_clips_with_leading_gap(
                            vec![(track_index, item_index)],
                            change.start_delta,
                            change.start_delta,
                            change.new_duration,
                        );
                        // The leading gap moved the clip one slot to the right.
                        let trailing = change.old_duration - new_end_rel;
                        if trailing > EPS {
                            self.resize_synced_clips_with_trailing_gap(
                                vec![(track_index, item_index + 1)],
                                change.new_duration,
                            );
                            // resize_synced_clips_with_trailing_gap adds the gap
                            // for whatever the clip exceeds `duration`; the clip
                            // is already at `new_duration`, so add it directly.
                            self.children[track_index]
                                .items
                                .insert(item_index + 2, Item::Gap(Gap::make_gap(trailing)));
                        }
                    } else {
                        self.resize_synced_clips_with_trailing_gap(
                            vec![(track_index, item_index)],
                            change.new_duration,
                        );
                    }
                    if change.source_delta.abs() > EPS && change.start_delta <= EPS {
                        let Some((t, i, _)) = self.get_item(partner_id) else {
                            continue;
                        };
                        let shifted = item_source_start(&self.children[t].items[i]) + change.source_delta;
                        set_item_source_start(&mut self.children[t].items[i], shifted);
                    }
                    self.children[track_index].sanitize_preserving_all_gap_track();
                    clean.insert(track_index);
                    continue;
                }

                // Ripple: the whole column moved (pushed or pulled); unrelated
                // content after it on the partner track follows, once per track.
                // An earlier column's ripple already carried this partner part
                // of the way, so only the rest is applied.
                if delta.abs() > EPS {
                    let track = &mut self.children[track_index];
                    if delta > 0.0 {
                        track.insert_at_time(
                            old_start,
                            Item::Gap(Gap::make_gap(delta)),
                            OverlapPolicy::Push,
                            InsertPolicy::SplitAndInsert,
                        );
                    } else {
                        let from = (old_start + delta).max(0.0);
                        track.delete_range(from, old_start, false);
                    }
                    applied
                        .entry(track_index)
                        .or_default()
                        .push((before.start, delta));
                }

                // Length: shorter fills with a gap in place, longer overrides what follows.
                let Some((t, i, item)) = self.get_item(partner_id) else {
                    continue;
                };
                let current_start = self.children[t].start_time_of_item(i);
                if change.new_duration < change.old_duration - EPS {
                    self.resize_synced_clips_with_trailing_gap(vec![(t, i)], change.new_duration);
                } else if change.new_duration > change.old_duration + EPS {
                    let mut item = item.clone();
                    item.set_duration(change.new_duration);
                    replace_track_range_with_item(
                        &mut self.children[t],
                        current_start,
                        current_start + change.new_duration,
                        item,
                    );
                }
                if change.source_delta.abs() > EPS {
                    let Some((t, i, _)) = self.get_item(partner_id) else {
                        continue;
                    };
                    let shifted = item_source_start(&self.children[t].items[i]) + change.source_delta;
                    set_item_source_start(&mut self.children[t].items[i], shifted);
                }
                let _ = old_end;
                self.children[track_index].sanitize_preserving_all_gap_track();
                clean.insert(track_index);
            }
        }
        true
    }

    /// The fragment that survived an edit of a synced clip whose id is gone:
    /// a clip on the same track with the same sync id overlapping the clip's
    /// former range.
    fn surviving_sync_fragment(&self, before: &SyncedClipState) -> Option<(usize, usize, &Item)> {
        let track = self.children.get(before.track_index)?;
        let old_end = before.start + before.duration;
        let mut position: Seconds = 0.0;
        for (item_index, item) in track.items.iter().enumerate() {
            let item_start = position;
            let item_end = position + item.duration().max(0.0);
            position = item_end;
            let Item::Clip(clip) = item else {
                continue;
            };
            if resolve_sync_clips_id(&clip.metadata) != Some(before.sync_clips_id) {
                continue;
            }
            if item_end > before.start + EPS && item_start < old_end - EPS {
                return Some((before.track_index, item_index, item));
            }
        }
        None
    }

    fn insert_synced_item_at_time(
        &mut self,
        dest_track_index: usize,
        dest_time: Seconds,
        dest_index: Option<usize>,
        item: Item,
        overlap_policy: OverlapPolicy,
        insert_policy: InsertPolicy,
        synced_audio_clips: Option<Vec<Item>>,
        synced_video_clip: Option<Item>,
        column_video_placed_separately: bool,
        preferred_video_track_id: Option<&str>,
        preferred_audio_track_indices: Option<&[usize]>,
        move_source_track_indices: Option<&[usize]>,
    ) -> Option<InsertItemAtTimeResult> {
        let mut primary_item = item;
        primary_item.clamp_to_active_available_range();
        let synced_inputs =
            Self::normalize_synced_inputs(synced_audio_clips, synced_video_clip);
        let has_synced_clips =
            !synced_inputs.audio.is_empty() || synced_inputs.video.is_some();
        if has_synced_clips && !matches!(primary_item, Item::Clip(_)) {
            return None;
        }
        if matches!(synced_inputs.video, Some(Item::Gap(_))) {
            return None;
        }
        if !self.column_may_land_on(
            dest_track_index,
            matches!(primary_item, Item::Gap(_)),
            synced_inputs.video.is_some() || column_video_placed_separately,
        ) {
            return None;
        }

        let modified_duration = primary_item.duration().max(0.0);
        if modified_duration <= EPS {
            return None;
        }
        let column_span = Self::synced_insert_column_span(modified_duration, &synced_inputs);

        // Resolved start on the primary track; every column member lands here.
        let start = if let Some(dest_index) = dest_index {
            self.children[dest_track_index].start_time_of_item(dest_index)
        } else {
            insertion_start_or_end_for_policy(
                &self.children[dest_track_index],
                dest_time,
                insert_policy,
            )?
        };

        let backup = self.clone();
        let mut used_ids = self.collect_timeline_ids();
        let sync_clips_id = has_synced_clips.then(|| self.next_sync_clips_id());
        let mut created_track_indices = Vec::new();

        // Pick the best sync cluster for the destination: prefer video when inserting
        // on a video track or supplying a synced video clip, otherwise prefer most tracks.
        let prefer_cluster_with_video = self.children.get(dest_track_index).is_some_and(|track| {
            track.kind == TrackKind::Video
        }) || synced_inputs.video.is_some();
        let mut dest_track_index = dest_track_index;
        let mut cluster = self.resolve_insert_cluster(
            dest_track_index,
            prefer_cluster_with_video,
            if synced_inputs.video.is_some() {
                preferred_video_track_id
            } else {
                None
            },
        );

        // The video partner first: it owns the column, so the audio slots come
        // from its association even when an audio clip is the primary (a moved
        // audio partner).
        let mut audio_slots: Vec<usize> = Vec::new();
        let mut synced_video_clip_id = None;
        let mut column_video = None;
        // An audio-only column on a partner track of an audio group is recorded
        // on the group's owner; on a video track or a free track the
        // destination itself owns the column.
        let mut owner_track_index = self.group_owner_of(dest_track_index);
        if let Some(video_item) = synced_inputs.video {
            let video_span = Self::sanitized_clip_duration(&video_item).unwrap_or(column_span);
            let track_count_before = self.children.len();
            let video_track_index = self.pick_video_partner_track(
                dest_track_index,
                start,
                start + video_span,
                preferred_video_track_id,
                &[],
                sync_clips_id,
                overlap_policy,
                insert_policy,
                &mut created_track_indices,
            );
            let Some(video_track_index) = video_track_index else {
                *self = backup;
                return None;
            };
            if self.children.len() > track_count_before {
                Self::shift_insert_track_indices_after_create(
                    video_track_index,
                    &mut dest_track_index,
                    &mut cluster,
                    &mut audio_slots,
                    &mut [],
                );
            }
            let Some((video_item, video_id)) = Self::prepare_synced_item_preserve_duration(
                video_item,
                sync_clips_id,
                &mut used_ids,
            ) else {
                *self = backup;
                return None;
            };
            synced_video_clip_id = Some(video_id);
            column_video = Some((video_track_index, video_item));
            owner_track_index = video_track_index;
        }

        // The owner's associated tracks join the working cluster so insert
        // propagation applies to them even while they are empty.
        if has_synced_clips {
            for track_index in self
                .associated_track_indices(dest_track_index)
                .into_iter()
                .chain(self.associated_track_indices(owner_track_index))
                .chain(std::iter::once(owner_track_index))
            {
                if !cluster.contains(&track_index) {
                    cluster.push(track_index);
                }
            }
            cluster.sort_unstable();
        }

        // Audio slots: the owner's associated tracks, then created tracks (see
        // `stack_partner_tracks`). Override replaces whatever sits under the
        // column on the destination track together with the partners of those
        // clips; an associated track holding anything else there (unrelated
        // music, another video track's audio) must not lose it, so it is not a
        // slot for this column.
        let audio_durations: Vec<Seconds> = synced_inputs
            .audio
            .iter()
            .map(|item| Self::sanitized_clip_duration(item).unwrap_or(modified_duration))
            .collect();
        let column_end = start + column_span;
        let overridden_sync_ids: HashSet<i64> = if overlap_policy == OverlapPolicy::Override {
            self.sync_clips_ids_in_range(dest_track_index, start, column_end)
        } else {
            HashSet::new()
        };
        audio_slots = self.assign_audio_partner_slots(
            &mut dest_track_index,
            &mut owner_track_index,
            &mut cluster,
            &mut created_track_indices,
            start,
            &audio_durations,
            preferred_audio_track_indices,
            move_source_track_indices.unwrap_or(&[]),
            overlap_policy,
            &overridden_sync_ids,
        );
        if let Some((video_track_index, _)) = column_video.as_mut() {
            // Audio slot creation may have shifted the video track.
            *video_track_index = owner_track_index;
        }

        // Primary clip/gap on the destination track.
        let (primary_item, primary_id) = match primary_item {
            Item::Clip(_) => Self::prepare_synced_item(
                primary_item,
                modified_duration,
                sync_clips_id,
                &mut used_ids,
            )?,
            Item::Gap(mut gap) => {
                gap.source_range.duration.set_from_seconds(modified_duration);
                let mut item = Item::Gap(gap);
                let id = Self::ensure_unique_item_id(&mut item, &mut used_ids);
                (item, id)
            }
            // A composite cannot be synced: it lands as is, under a unique id.
            mut item @ Item::Composite(_) => {
                let id = Self::ensure_unique_item_id(&mut item, &mut used_ids);
                (item, id)
            }
            Item::Transition(_) => {
                *self = backup;
                return None;
            }
        };
        let mut column = Vec::new();

        // Audio clips onto their slots, in partner order.
        let mut audio_clips = Vec::new();
        for (audio_item, &audio_track_index) in synced_inputs.audio.into_iter().zip(&audio_slots) {
            let Some((audio_item, audio_id)) = Self::prepare_synced_item_preserve_duration(
                audio_item,
                sync_clips_id,
                &mut used_ids,
            ) else {
                *self = backup;
                return None;
            };
            column.push((audio_track_index, audio_item));
            audio_clips.push((audio_id, audio_track_index));
        }
        if let Some(video_placement) = column_video {
            column.push(video_placement);
        }
        column.sort_by_key(|(track_index, _)| *track_index);

        let mut full_column = vec![(dest_track_index, primary_item)];
        full_column.extend(column);
        if overlap_policy == OverlapPolicy::Push {
            full_column.sort_by_key(|(track_index, _)| *track_index);
        } else {
            let (mut dest_items, mut partners): (Vec<_>, Vec<_>) = full_column
                .into_iter()
                .partition(|(track_index, _)| *track_index == dest_track_index);
            partners.sort_by_key(|(track_index, _)| *track_index);
            dest_items.extend(partners);
            full_column = dest_items;
        }

        let mut insert_updates: Vec<(usize, TrackInsertResult)> = Vec::new();
        for (track_index, item) in full_column {
            let result = self.children[track_index].insert_at_time(
                start,
                item,
                overlap_policy,
                InsertPolicy::SplitAndInsert,
            );
            if !result.success {
                *self = backup;
                return None;
            }
            insert_updates.push((track_index, result));
        }

        let update_refs: Vec<_> = insert_updates
            .iter()
            .map(|(track_index, result)| (*track_index, result))
            .collect();
        if !self.propagate_insert_to_cluster(
            start,
            modified_duration,
            overlap_policy,
            &update_refs,
            &cluster,
            sync_clips_id,
        ) {
            *self = backup;
            return None;
        }
        if overlap_policy == OverlapPolicy::Push
            && !self.propagate_push_to_cluster(start, modified_duration, &update_refs)
        {
            *self = backup;
            return None;
        }

        self.sanitize_preserving_all_gap_tracks();

        if sync_clips_id.is_some()
            && matches!(self.get_item(&primary_id), Some((_, _, Item::Clip(_))))
        {
            Some(InsertItemAtTimeResult::Synced(SyncedInsertResult {
                primary_clip_id: primary_id,
                audio_clips,
                synced_video_clip_id,
                sync_clips_id,
                created_track_indices,
            }))
        } else {
            Some(InsertItemAtTimeResult::ItemId(primary_id))
        }
    }

    fn resize_item_inner(
        &mut self,
        item_id: &str,
        new_start_time: Seconds,
        new_duration: Seconds,
        overlap_policy: OverlapPolicy,
        clamp_to_media: bool,
    ) -> bool {
        let Some((selected_track_index, selected_item_index, selected_item)) =
            self.get_item(item_id)
        else {
            return false;
        };
        let before_states = self.synced_clip_states();
        let target_ids: Vec<String> = match selected_item {
            Item::Clip(clip) => resolve_sync_clips_id(&clip.metadata)
                .map(|sync_clips_id| {
                    self.synced_clips_targets(sync_clips_id)
                        .into_iter()
                        .filter_map(|(track_index, item_index)| {
                            self.children
                                .get(track_index)
                                .and_then(|track| track.items.get(item_index))
                                .and_then(Item::get_id)
                        })
                        .collect()
                })
                .filter(|ids: &Vec<String>| ids.len() > 1)
                .unwrap_or_else(|| vec![item_id.to_string()]),
            Item::Gap(_) | Item::Composite(_) => vec![item_id.to_string()],
            // Transitions have no duration of their own to resize.
            Item::Transition(_) => return false,
        };
        if target_ids.is_empty() {
            return false;
        }
        if matches!(selected_item, Item::Gap(_)) {
            let backup = self.clone();
            let Some(track) = self.children.get_mut(selected_track_index) else {
                return false;
            };
            let Some(item) = track.items.get_mut(selected_item_index) else {
                return false;
            };
            item.set_duration(new_duration.max(0.0));
            track.sanitize_preserving_all_gap_track();
            if !self.sync_changed_groups_after_resize(
                &before_states,
                &[selected_track_index],
                &HashSet::new(),
                overlap_policy,
            ) {
                *self = backup;
                return false;
            }
            self.sanitize_preserving_all_gap_tracks();
            return true;
        }
        let excluded_ids: HashSet<_> = target_ids.iter().cloned().collect();
        let selected_start =
            self.children[selected_track_index].start_time_of_item(selected_item_index);
        let start_delta = new_start_time - selected_start;

        let effective_duration = target_ids
            .iter()
            .filter_map(|id| {
                self.get_item(id).map(|(_, _, item)| {
                    resize_effective_duration(item, new_duration, clamp_to_media)
                })
            })
            .fold(new_duration.max(0.0), Seconds::min);

        let backup = self.clone();
        if start_delta.abs() <= EPS {
            if overlap_policy != OverlapPolicy::Push {
                let mut resized_items = Vec::new();
                let mut modified_track_indices = Vec::new();

                for id in &target_ids {
                    let Some((track_index, item_index, item)) = self.get_item(id) else {
                        *self = backup;
                        return false;
                    };
                    if matches!(item, Item::Gap(_)) {
                        resized_items.clear();
                        modified_track_indices.clear();
                        break;
                    }

                    let old_start = self.children[track_index].start_time_of_item(item_index);
                    let old_duration = item.duration().max(0.0);
                    if effective_duration <= old_duration + EPS {
                        resized_items.clear();
                        modified_track_indices.clear();
                        break;
                    }

                    let mut item = item.clone();
                    item.set_duration(effective_duration);
                    if clamp_to_media {
                        item.clamp_to_active_available_range();
                    }
                    resized_items.push((
                        track_index,
                        old_start,
                        old_start + effective_duration,
                        item,
                    ));
                    modified_track_indices.push(track_index);
                }

                if !resized_items.is_empty() {
                    for (track_index, range_start, range_end, item) in resized_items {
                        let Some(track) = self.children.get_mut(track_index) else {
                            *self = backup;
                            return false;
                        };
                        replace_track_range_with_item(track, range_start, range_end, item);
                    }
                    modified_track_indices.sort_unstable();
                    modified_track_indices.dedup();
                    if !self.sync_changed_groups_after_resize(
                        &before_states,
                        &modified_track_indices,
                        &excluded_ids,
                        overlap_policy,
                    ) {
                        *self = backup;
                        return false;
                    }
                    self.sanitize_preserving_all_gap_tracks();
                    return true;
                }
            }

            let mut modified_track_indices = Vec::new();
            for id in &target_ids {
                let Some((track_index, item_index, _)) = self.get_item(id) else {
                    *self = backup;
                    return false;
                };
                let Some(track) = self.children.get_mut(track_index) else {
                    *self = backup;
                    return false;
                };
                let Some(item) = track.items.get_mut(item_index) else {
                    *self = backup;
                    return false;
                };
                item.set_duration(effective_duration);
                if clamp_to_media {
                    item.clamp_to_active_available_range();
                }
                track.sanitize_preserving_all_gap_track();
                modified_track_indices.push(track_index);
            }
            modified_track_indices.sort_unstable();
            modified_track_indices.dedup();
            if !self.sync_changed_groups_after_resize(
                &before_states,
                &modified_track_indices,
                &excluded_ids,
                overlap_policy,
            ) {
                *self = backup;
                return false;
            }
            self.sanitize_preserving_all_gap_tracks();
            return true;
        }

        if start_delta < -EPS {
            let mut resized_items = Vec::new();
            let mut modified_track_indices = Vec::new();

            for id in &target_ids {
                let Some((track_index, item_index, item)) = self.get_item(id) else {
                    *self = backup;
                    return false;
                };
                let old_start = self.children[track_index].start_time_of_item(item_index);
                let target_start = old_start + start_delta;
                let old_duration = item.duration().max(0.0);
                let old_end = old_start + old_duration;

                modified_track_indices.push(track_index);
                let mut item = item.clone();
                item.set_duration(effective_duration);
                if clamp_to_media {
                    item.clamp_to_active_available_range();
                }
                resized_items.push((
                    track_index,
                    item_index,
                    target_start,
                    old_duration,
                    old_end,
                    item,
                ));
            }

            let mut removals = resized_items
                .iter()
                .map(|(track_index, item_index, _, old_duration, _, _)| {
                    (*track_index, *item_index, *old_duration)
                })
                .collect::<Vec<_>>();
            removals.sort_unstable_by(|a, b| (b.0, b.1).cmp(&(a.0, a.1)));

            for (track_index, item_index, old_duration) in removals {
                let Some(track) = self.children.get_mut(track_index) else {
                    *self = backup;
                    return false;
                };
                if item_index >= track.items.len() {
                    *self = backup;
                    return false;
                }
                track.items.remove(item_index);
                track
                    .items
                    .insert(item_index, Item::Gap(Gap::make_gap(old_duration)));
            }

            for (track_index, _, target_start, _, old_end, item) in resized_items {
                let Some(track) = self.children.get_mut(track_index) else {
                    *self = backup;
                    return false;
                };
                replace_track_range_with_item(track, target_start, old_end, item);
            }
            modified_track_indices.sort_unstable();
            modified_track_indices.dedup();
            if !self.sync_changed_groups_after_resize(
                &before_states,
                &modified_track_indices,
                &excluded_ids,
                overlap_policy,
            ) {
                *self = backup;
                return false;
            }
            self.sanitize_preserving_all_gap_tracks();
            return true;
        }

        // start_delta > 0: the clip starts later. Within its old span (a trim
        // from the left) it is replaced in place: a gap, the shorter clip, and
        // a gap for whatever is left at the end; nothing else moves. Past its
        // old end it is lifted (a gap keeps the positions) and lands with the
        // overlap policy: Override cuts into what follows, Push moves it.
        let mut resized_items = Vec::new();
        let mut modified_track_indices = Vec::new();
        for id in &target_ids {
            let Some((track_index, item_index, item)) = self.get_item(id) else {
                *self = backup;
                return false;
            };
            modified_track_indices.push(track_index);
            let old_start = self.children[track_index].start_time_of_item(item_index);
            let old_end = old_start + item.duration().max(0.0);
            let target_start = old_start + start_delta;
            let mut item = item.clone();
            item.set_duration(effective_duration);
            if clamp_to_media {
                item.clamp_to_active_available_range();
            }
            resized_items.push((track_index, old_start, old_end, target_start, item));
        }

        for (track_index, old_start, old_end, target_start, item) in resized_items {
            let Some(id) = item.get_id() else {
                *self = backup;
                return false;
            };
            let Some((_, item_index, _)) = self.get_item(&id) else {
                *self = backup;
                return false;
            };
            let new_end = target_start + item.duration().max(0.0);
            let Some(track) = self.children.get_mut(track_index) else {
                *self = backup;
                return false;
            };
            if new_end <= old_end + EPS {
                track.items.remove(item_index);
                let trailing = old_end - new_end;
                if trailing > EPS {
                    track
                        .items
                        .insert(item_index, Item::Gap(Gap::make_gap(trailing)));
                }
                track.items.insert(item_index, item);
                track
                    .items
                    .insert(item_index, Item::Gap(Gap::make_gap(start_delta)));
                track.sanitize_preserving_all_gap_track();
            } else if overlap_policy == OverlapPolicy::Override {
                track.items.remove(item_index);
                track
                    .items
                    .insert(item_index, Item::Gap(Gap::make_gap(old_end - old_start)));
                replace_track_range_with_item(track, target_start, new_end, item);
            } else {
                // Lifted with a gap like Override: removing it outright would
                // pull what follows back under `target_start`, and the insert
                // would then split the next column.
                track.items.remove(item_index);
                track
                    .items
                    .insert(item_index, Item::Gap(Gap::make_gap(old_end - old_start)));
                track.sanitize_preserving_all_gap_track();
                track.insert_at_time(
                    target_start,
                    item,
                    overlap_policy,
                    InsertPolicy::SplitAndInsert,
                );
            }
        }
        modified_track_indices.sort_unstable();
        modified_track_indices.dedup();
        if !self.sync_changed_groups_after_resize(
            &before_states,
            &modified_track_indices,
            &excluded_ids,
            overlap_policy,
        ) {
            *self = backup;
            return false;
        }
        self.sanitize_preserving_all_gap_tracks();
        true
    }

    fn modify_item_inner(
        &mut self,
        item_id: &str,
        source_start_time: Seconds,
        duration: Seconds,
        clamp_to_media: bool,
        resize_from_start: bool,
        push_following: bool,
    ) -> bool {
        let Some((track_index, item_index, _)) = self.get_item(item_id) else {
            return false;
        };

        // A clip with a speed effect: the timeline change comes from the
        // new duration and the source shift from its speed.
        let speed_trim = self.speed_trim(item_id, duration, clamp_to_media, resize_from_start);
        let (source_start_time, duration) = speed_trim
            .as_ref()
            .map_or((source_start_time, duration), |trim| (trim.source_start, trim.duration));

        // A generator (Text, Shape, Rich Text) has no media to run out of:
        // its head extends as far as asked, its source start held at 0.
        let is_generator = matches!(
            &self.children[track_index].items[item_index],
            Item::Clip(clip) if clip.is_generator_clip()
        );
        let mut effective_source_start = source_start_time;
        let mut effective_duration = duration;
        let mut generator_head_extension = 0.0;
        if effective_source_start < 0.0 {
            if is_generator && speed_trim.is_none() {
                generator_head_extension = effective_source_start;
            } else {
                effective_duration += effective_source_start;
            }
            effective_source_start = 0.0;
        }

        if effective_duration < 0.0 {
            let replace_with_gap =
                !matches!(self.children[track_index].items[item_index], Item::Gap(_));
            self.delete_item(item_id, replace_with_gap);
            self.sanitize_preserving_all_gap_tracks();
            return true;
        }

        let old_timeline_start = self.children[track_index].start_time_of_item(item_index);
        let old_source_start = match &self.children[track_index].items[item_index] {
            Item::Clip(clip) => clip.source_range.start_time.to_seconds(),
            Item::Composite(stack) => stack.source_start(),
            Item::Gap(_) | Item::Transition(_) => 0.0,
        };
        let old_duration = self.children[track_index].items[item_index].duration();
        let mut source_delta = effective_source_start - old_source_start;
        let mut timeline_delta = speed_trim
            .as_ref()
            .map_or(source_delta + generator_head_extension, |trim| trim.timeline_delta);
        let new_timeline_start = (old_timeline_start + timeline_delta).max(0.0);
        let is_gap = matches!(self.children[track_index].items[item_index], Item::Gap(_));
        let is_clip = matches!(self.children[track_index].items[item_index], Item::Clip(_));
        if is_clip && resize_from_start && !push_following {
            let unclamped_timeline_start = old_timeline_start + timeline_delta;
            if unclamped_timeline_start < 0.0 {
                timeline_delta = -old_timeline_start;
                source_delta = match &self.children[track_index].items[item_index] {
                    Item::Clip(clip) if speed_trim.is_some() => {
                        head_trim_source_delta(clip, timeline_delta)
                    }
                    _ if is_generator => (old_source_start + timeline_delta).max(0.0) - old_source_start,
                    _ => timeline_delta,
                };
                effective_source_start = old_source_start + source_delta;
                effective_duration = old_duration - timeline_delta;
            }
        }
        let effective_push_following =
            push_following || (is_gap && effective_duration < old_duration);

        let cluster = self.boundary_group_indices(track_index);
        let is_cluster_column = self.is_cluster_column_at(
            &cluster,
            old_timeline_start,
            old_duration,
        );
        if is_cluster_column
            && (new_timeline_start - old_timeline_start).abs() <= EPS
            && (effective_duration - old_duration).abs() > EPS
        {
            let backup = self.clone();
            let before_states = self.synced_clip_states();
            if !self.apply_cluster_column_duration_change(
                item_id,
                &cluster,
                old_timeline_start,
                old_duration,
                effective_duration,
                effective_source_start,
                clamp_to_media,
            ) {
                return false;
            }
            self.sanitize_preserving_all_gap_tracks();
            let overlap_policy = if effective_push_following {
                OverlapPolicy::Push
            } else {
                OverlapPolicy::Override
            };
            if !self.sync_changed_groups_after_resize(
                &before_states,
                &cluster,
                &HashSet::new(),
                overlap_policy,
            ) {
                *self = backup;
                return false;
            }
            return true;
        }

        if is_gap && effective_duration < old_duration {
            let backup = self.clone();
            let before_states = self.synced_clip_states();
            self.children[track_index].items[item_index].set_duration(effective_duration);
            self.sanitize_preserving_all_gap_tracks();
            if !self.sync_changed_groups_after_resize(
                &before_states,
                &[track_index],
                &HashSet::new(),
                OverlapPolicy::Push,
            ) {
                *self = backup;
                return false;
            }
            return true;
        }

        if is_clip && !effective_push_following {
            // A head trim that stays inside the old span: a gap where the
            // head was, the shorter clip, and a gap for whatever is left of
            // the old span, so nothing after it moves. A clip that would now
            // run past its old end takes the general path below.
            let trimmed_end = timeline_delta + effective_duration;
            if resize_from_start
                && timeline_delta > 0.0
                && effective_duration < old_duration
                && trimmed_end <= old_duration + EPS
            {
                let targets = self.synced_clip_targets_for_item(item_id);
                self.resize_synced_clips_with_leading_gap(
                    targets.clone(),
                    source_delta,
                    timeline_delta,
                    effective_duration,
                );
                let tail = old_duration - trimmed_end;
                if tail > EPS {
                    // Each clip moved one slot right behind its leading gap.
                    let mut tails: Vec<(usize, usize)> =
                        targets.into_iter().map(|(t, i)| (t, i + 1)).collect();
                    tails.sort_unstable_by(|a, b| b.cmp(a));
                    for (track_index, item_index) in tails {
                        if let Some(track) = self.children.get_mut(track_index) {
                            let at = (item_index + 1).min(track.items.len());
                            track.items.insert(at, Item::Gap(Gap::make_gap(tail)));
                        }
                    }
                }
                self.sanitize_preserving_all_gap_tracks();
                return true;
            }

            let duration_delta = old_duration - effective_duration;
            if !resize_from_start && duration_delta > 0.0 {
                if source_delta.abs() > EPS {
                    // A reversed clip keeps its first frame, the top of its
                    // source range.
                    self.offset_synced_clip_source_starts(item_id, source_delta);
                }
                let targets = self.synced_clip_targets_for_item(item_id);
                self.resize_synced_clips_with_trailing_gap(targets, effective_duration);
                self.sanitize_preserving_all_gap_tracks();
                return true;
            }
        }

        let resize_timeline_start = if is_clip && effective_push_following && resize_from_start {
            old_timeline_start
        } else {
            new_timeline_start
        };

        let resized = self.resize_item_with_source_start(
            item_id,
            resize_timeline_start,
            effective_source_start,
            effective_duration,
            if effective_push_following {
                OverlapPolicy::Push
            } else {
                OverlapPolicy::Override
            },
            clamp_to_media,
        );
        self.sanitize_preserving_all_gap_tracks();
        resized
    }

    pub fn resize_item_with_source_start(
        &mut self,
        item_id: &str,
        new_start_time: Seconds,
        source_start_time: Seconds,
        new_duration: Seconds,
        overlap_policy: OverlapPolicy,
        clamp_to_media: bool,
    ) -> bool {
        let Some((_, _, item)) = self.get_item(item_id) else {
            return false;
        };
        let source_delta = match item {
            Item::Clip(clip) => source_start_time - clip.source_range.start_time.to_seconds(),
            Item::Composite(stack) => source_start_time - stack.source_start(),
            Item::Gap(_) | Item::Transition(_) => 0.0,
        };
        if source_delta.abs() > EPS {
            self.offset_synced_clip_source_starts(item_id, source_delta);
        }
        self.resize_item_keeping_source_start(
            item_id,
            new_start_time,
            new_duration,
            overlap_policy,
            clamp_to_media,
        )
    }

    fn resize_synced_clips_with_leading_gap(
        &mut self,
        mut targets: Vec<(usize, usize)>,
        source_delta: Seconds,
        gap_duration: Seconds,
        duration: Seconds,
    ) {
        targets.sort_unstable_by(|a, b| b.cmp(a));
        for (track_index, item_index) in targets {
            let Some(track) = self.children.get_mut(track_index) else {
                continue;
            };
            if item_index >= track.items.len() {
                continue;
            }
            let source_start_time = item_source_start(&track.items[item_index]) + source_delta;
            set_item_source_start(&mut track.items[item_index], source_start_time);
            track.items[item_index].set_duration(duration);
            track
                .items
                .insert(item_index, Item::Gap(Gap::make_gap(gap_duration)));
        }
    }

    fn resize_synced_clips_with_trailing_gap(
        &mut self,
        mut targets: Vec<(usize, usize)>,
        duration: Seconds,
    ) {
        targets.sort_unstable_by(|a, b| b.cmp(a));
        for (track_index, item_index) in targets {
            let Some(track) = self.children.get_mut(track_index) else {
                continue;
            };
            if item_index >= track.items.len() {
                continue;
            }
            let gap_duration = (track.items[item_index].duration() - duration).max(0.0);
            track.items[item_index].set_duration(duration);
            if gap_duration > 0.0 {
                track
                    .items
                    .insert(item_index + 1, Item::Gap(Gap::make_gap(gap_duration)));
            }
        }
    }

    fn synced_clip_targets_for_item(&self, item_id: &str) -> Vec<(usize, usize)> {
        let Some((selected_track_index, selected_item_index, selected_item)) =
            self.get_item(item_id)
        else {
            return Vec::new();
        };
        let Some(sync_clips_id) = (match selected_item {
            Item::Clip(clip) => resolve_sync_clips_id(&clip.metadata),
            Item::Gap(_) | Item::Composite(_) | Item::Transition(_) => None,
        }) else {
            return vec![(selected_track_index, selected_item_index)];
        };

        let targets = self.synced_clips_targets(sync_clips_id);
        if targets.len() > 1 {
            targets
        } else {
            vec![(selected_track_index, selected_item_index)]
        }
    }

    /// How [`Self::modify_item`] trims the clip `item_id` when it has a speed
    /// effect, `None` otherwise. Its source start cannot say how much timeline
    /// a trim takes (a freeze plays no source, a reversed clip's head is the
    /// top of its source), so the new duration does: a head trim moves the
    /// start by the time it removes and advances the source start by what
    /// that time played; a tail trim keeps the source start, or for a
    /// reversed clip its first frame.
    fn speed_trim(
        &self,
        item_id: &str,
        duration: Seconds,
        clamp_to_media: bool,
        resize_from_start: bool,
    ) -> Option<SpeedTrim> {
        let (_, _, Item::Clip(clip)) = self.get_item(item_id)? else {
            return None;
        };
        clip.get_speed()?;
        let source_start = clip.source_range.start_time.to_seconds();
        if !resize_from_start {
            let (source_start, duration) = if clip.is_reversed() {
                reversed_tail_trim(clip, duration, clamp_to_media)
            } else {
                (source_start, duration)
            };
            return Some(SpeedTrim { source_start, duration, timeline_delta: 0.0 });
        }

        let old_duration = clip.source_range.duration.to_seconds();
        let mut timeline_delta = old_duration - duration;
        if timeline_delta < 0.0 {
            // Room before the head: the source before the start, or for a
            // reversed clip the media above the top of its range.
            let bounds = clip.source_start_bounds().filter(|_| clamp_to_media);
            let room = if clip.is_reversed() {
                bounds.map(|(_, latest)| (latest - source_start).max(0.0))
            } else {
                Some(source_start - bounds.map_or(0.0, |(media_start, _)| media_start))
            };
            if let Some(max_extension) =
                room.and_then(|room| clip.timeline_duration_for_source(room.max(0.0)))
            {
                timeline_delta = timeline_delta.max(-max_extension);
            }
        }
        Some(SpeedTrim {
            source_start: (source_start + head_trim_source_delta(clip, timeline_delta)).max(0.0),
            duration: old_duration - timeline_delta,
            timeline_delta,
        })
    }

    fn offset_synced_clip_source_starts(&mut self, item_id: &str, source_delta: Seconds) {
        for (track_index, item_index) in self.synced_clip_targets_for_item(item_id) {
            let Some(item) = self
                .children
                .get_mut(track_index)
                .and_then(|track| track.items.get_mut(item_index))
            else {
                continue;
            };
            let source_start_time = (item_source_start(item) + source_delta).max(0.0);
            set_item_source_start(item, source_start_time);
        }
    }

    fn delete_one_item(&mut self, item_id: &str, replace_with_gap: bool) -> Option<(usize, Item)> {
        for ti in 0..self.children.len() {
            if let Some((ii, item)) = self.children[ti].get_item_by_id(item_id) {
                // A ripple delete of an unsynced clip pulls every track whose
                // sync columns shift with it, by the clip's duration.
                if !replace_with_gap
                    && (matches!(item, Item::Clip(clip) if clip.sync_clips_id().is_none())
                        || matches!(item, Item::Composite(_)))
                {
                    let (mut removed, _) = self.ripple_remove_items(&[(ti, ii)])?;
                    return removed.pop();
                }
                let backup = self.clone();
                let before_states = self.synced_clip_states();
                // Use the track API for deletion and optional gap insertion/merge behavior
                let Some(removed) = self.children[ti].delete_clip(ii, replace_with_gap) else {
                    return None;
                };
                if !replace_with_gap {
                    let excluded_ids = removed.get_id().into_iter().collect();
                    if !self.sync_changed_groups_after_resize(
                        &before_states,
                        &[ti],
                        &excluded_ids,
                        OverlapPolicy::Override,
                    ) {
                        *self = backup;
                        return None;
                    }
                }
                return Some((ti, removed));
            }
        }
        None
    }

    fn remove_item_at_for_move(
        &mut self,
        track_index: usize,
        item_index: usize,
        replace_with_gap: bool,
        used_ids: &mut HashSet<String>,
    ) -> bool {
        let Some(track) = self.children.get_mut(track_index) else {
            return false;
        };
        if item_index >= track.items.len() {
            return false;
        }
        let removed = track.items.remove(item_index);
        let duration = removed.duration().max(0.0);
        if replace_with_gap && duration > EPS {
            let mut gap = Item::Gap(crate::Gap::make_gap(duration));
            Self::ensure_unique_item_id(&mut gap, used_ids);
            track.items.insert(item_index.min(track.items.len()), gap);
            track.merge_adjacent_gaps();
        }
        true
    }

    fn synced_move_items(&self, item_id: &str) -> Option<Vec<SyncedMoveItem>> {
        let (selected_track_index, selected_item_index, selected_item) = self.get_item(item_id)?;
        let sync_clips_id = match selected_item {
            Item::Clip(clip) => resolve_sync_clips_id(&clip.metadata),
            Item::Gap(_) | Item::Composite(_) | Item::Transition(_) => None,
        }?;
        let selected_start = self.children[selected_track_index]
            .start_time_of_item(selected_item_index);
        let selected_duration = selected_item.duration().max(0.0);
        if selected_duration <= EPS {
            return None;
        }
        let targets =
            self.sync_column_targets_at(sync_clips_id, selected_start, selected_duration);
        if targets.len() <= 1 {
            return None;
        }

        // Resolve exports often misalign video/audio columns, and a split edit
        // (J / L cut) gives a partner its own start or length. Defer to the
        // linked-move path so each partner keeps its own offset and duration.
        let has_misaligned_partner = self
            .synced_clips_targets(sync_clips_id)
            .into_iter()
            .any(|(track_index, item_index)| {
                !targets
                    .iter()
                    .any(|(ti, ii)| ti == &track_index && ii == &item_index)
            });
        if has_misaligned_partner {
            return None;
        }

        let mut items = Vec::new();
        for (track_index, item_index) in targets {
            let track_kind = self.children.get(track_index)?.kind.clone();
            let item = self
                .children
                .get(track_index)?
                .items
                .get(item_index)?
                .clone();
            let is_selected =
                track_index == selected_track_index && item_index == selected_item_index;
            items.push(SyncedMoveItem {
                track_index,
                item_index,
                track_kind,
                item,
                is_selected,
            });
        }

        Some(items)
    }

    /// Whether the selected member of a column may be moved onto
    /// `dest_track_index` over `[start, end]`: a video clip only onto a video
    /// track; the audio partner of a video column only within its own group,
    /// onto a sibling track whose range is empty or holds clips of the same
    /// column (a swap), or with Push onto any sibling track (the columns there
    /// are pushed whole, never overwritten); a member of an audio-only column
    /// onto its own group or another audio group, never a video group.
    fn partner_move_target_allowed(
        &self,
        selected: &SyncedMoveItem,
        column_has_video: bool,
        dest_track_index: usize,
        start: Seconds,
        end: Seconds,
        overlap_policy: OverlapPolicy,
    ) -> bool {
        let Some(dest) = self.children.get(dest_track_index) else {
            return false;
        };
        if selected.track_kind == TrackKind::Video {
            return dest.kind == TrackKind::Video;
        }
        if selected.track_kind != TrackKind::Audio || dest.kind != TrackKind::Audio {
            return selected.track_kind == dest.kind;
        }
        if dest_track_index == selected.track_index {
            return true;
        }
        let sync_clips_id = match &selected.item {
            Item::Clip(clip) => resolve_sync_clips_id(&clip.metadata),
            Item::Gap(_) | Item::Composite(_) | Item::Transition(_) => None,
        };
        let source_owner = self.group_owner_of(selected.track_index);
        let dest_owner = self.group_owner_of(dest_track_index);
        if source_owner == dest_owner {
            if overlap_policy == OverlapPolicy::Push {
                return true;
            }
            let allowed: HashSet<i64> = sync_clips_id.into_iter().collect();
            return self.range_only_holds_sync_clips(dest_track_index, start, end, &allowed);
        }
        if column_has_video {
            // The audio partner of a video column stays in its video's group:
            // it moves in time, or swaps with a sibling, never to another track.
            return false;
        }
        // An audio-only column never joins a video group.
        !self.track_in_video_group(dest_track_index)
    }

    fn is_intra_cluster_sync_move(
        &self,
        dest_track_index: usize,
        items_to_move: &[SyncedMoveItem],
    ) -> bool {
        let cluster: HashSet<usize> = self
            .boundary_group_indices(dest_track_index)
            .into_iter()
            .collect();
        cluster.contains(&dest_track_index)
            && items_to_move
                .iter()
                .all(|item| cluster.contains(&item.track_index))
    }

    /// Whether `[start, start + duration]` on the track holds no clip other
    /// than `moving_ids` (the items being moved, still in place).
    fn move_landing_is_free(
        &self,
        track_index: usize,
        start: Seconds,
        duration: Seconds,
        moving_ids: &[String],
    ) -> bool {
        let Some(track) = self.children.get(track_index) else {
            return true;
        };
        let end = start + duration.max(0.0);
        let mut cursor = 0.0;
        track.items.iter().all(|item| {
            let (item_start, item_end) = (cursor, cursor + item.duration());
            cursor = item_end;
            matches!(item, Item::Gap(_) | Item::Transition(_))
                || item_end <= start + EPS
                || item_start >= end - EPS
                || item.get_id().is_some_and(|id| moving_ids.contains(&id))
        })
    }

    fn stack_item_start_time(&self, item_id: &str) -> Option<Seconds> {
        let (track_index, item_index, _) = self.get_item(item_id)?;
        Some(self.children[track_index].start_time_of_item(item_index))
    }

    /// Where `insert_policy` puts a drop at `time` relative to the clip (other
    /// than `moving_ids`) that strictly contains it on the track, or `None`
    /// when no such clip exists or the policy splits it.
    fn move_snap_to_clip_at(
        &self,
        track_index: usize,
        time: Seconds,
        insert_policy: InsertPolicy,
        moving_ids: &[String],
    ) -> Option<Seconds> {
        let track = self.children.get(track_index)?;
        let mut cursor = 0.0;
        track.items.iter().find_map(|item| {
            let (start, end) = (cursor, cursor + item.duration());
            cursor = end;
            let contains = !matches!(item, Item::Gap(_) | Item::Transition(_))
                && start + EPS < time
                && time < end - EPS
                && !item.get_id().is_some_and(|id| moving_ids.contains(&id));
            if !contains {
                return None;
            }
            match insert_policy {
                InsertPolicy::SplitAndInsert => None,
                InsertPolicy::InsertBefore => Some(start),
                InsertPolicy::InsertAfter => Some(end),
                InsertPolicy::InsertBeforeOrAfter => {
                    Some(if time - start <= end - time { start } else { end })
                }
            }
        })
    }

    /// A move that lands on free space (only gaps once the moved items are
    /// lifted) goes exactly where it was dropped. Snapping to an item boundary
    /// would snap to the edge of the gap the lifted items leave behind.
    fn effective_move_insert_policy(insert_policy: InsertPolicy, landing_is_free: bool) -> InsertPolicy {
        if landing_is_free {
            InsertPolicy::SplitAndInsert
        } else {
            insert_policy
        }
    }

    /// A move that lands on free space has nothing to push: Push would shove
    /// unrelated tail content on that track rightward, so use Override for the
    /// insert itself. When it lands on another clip, keep Push: Override would
    /// delete that clip instead of rippling it.
    fn effective_move_overlap_policy(
        overlap_policy: OverlapPolicy,
        previous_start: Option<Seconds>,
        dest_time: Seconds,
        landing_is_free: bool,
    ) -> OverlapPolicy {
        if overlap_policy == OverlapPolicy::Push
            && landing_is_free
            && previous_start.is_some_and(|previous| (dest_time - previous).abs() > EPS)
        {
            OverlapPolicy::Override
        } else {
            overlap_policy
        }
    }

    fn linked_item_ids_for_move(&self, item_timeline_id: &str, item_to_move: &Item) -> Vec<String> {
        let Some((primary_track_index, primary_item_index, _)) = self.get_item(item_timeline_id)
        else {
            return Vec::new();
        };
        let primary_start = self.children[primary_track_index]
            .start_time_of_item(primary_item_index);
        let primary_duration = item_to_move.duration().max(0.0);
        let primary_sync_id = match item_to_move {
            Item::Clip(clip) => resolve_sync_clips_id(&clip.metadata),
            Item::Gap(_) | Item::Composite(_) | Item::Transition(_) => None,
        };

        let mut selected_ids = HashSet::from([item_timeline_id.to_string()]);
        let mut selected_link_group_ids = HashSet::<i64>::new();
        if let Some(link_group_id) = item_link_group_id(item_to_move) {
            selected_link_group_ids.insert(link_group_id);
        }
        if selected_link_group_ids.is_empty() {
            return Vec::new();
        }

        loop {
            let mut changed = false;
            for (track_index, track) in self.children.iter().enumerate() {
                let mut pos = 0.0;
                for (item_index, item) in track.items.iter().enumerate() {
                    if !matches!(item, Item::Clip(_)) {
                        pos += item.duration().max(0.0);
                        continue;
                    }
                    let linked = item_link_group_id(item)
                        .is_some_and(|id| selected_link_group_ids.contains(&id));
                    if !linked {
                        pos += item.duration().max(0.0);
                        continue;
                    }
                    if let Some(sync_id) = primary_sync_id {
                        if resolve_sync_clips_id(match item {
                            Item::Clip(clip) => &clip.metadata,
                            Item::Gap(_) | Item::Composite(_) | Item::Transition(_) => {
                                pos += item.duration().max(0.0);
                                continue;
                            }
                        }) == Some(sync_id)
                            && !self.item_occupies_column(
                                track_index,
                                item_index,
                                primary_start,
                                primary_duration,
                            )
                            && self.is_independent_sync_column(
                                sync_id,
                                pos,
                                item.duration().max(0.0),
                            )
                        {
                            pos += item.duration().max(0.0);
                            continue;
                        }
                    }
                    let Some(item_id) = item.get_id() else {
                        pos += item.duration().max(0.0);
                        continue;
                    };
                    if selected_ids.insert(item_id) {
                        changed = true;
                    }
                    if let Some(link_group_id) = item_link_group_id(item) {
                        changed |= selected_link_group_ids.insert(link_group_id);
                    }
                    pos += item.duration().max(0.0);
                }
            }
            if !changed {
                break;
            }
        }

        let mut linked_ids = Vec::new();
        for track in &self.children {
            for item in &track.items {
                let Some(item_id) = item.get_id() else {
                    continue;
                };
                if item_id != item_timeline_id && selected_ids.contains(&item_id) {
                    linked_ids.push(item_id);
                }
            }
        }
        linked_ids
    }

    /// Move a primary clip and its linked / grouped partners while preserving
    /// relative timeline offsets. Uses delete + insert so cluster column padding
    /// applies for unsynced inserts inside a sync cluster.
    fn sync_clips_id_from_insert_result(
        &self,
        result: &InsertItemAtTimeResult,
    ) -> Option<i64> {
        match result {
            InsertItemAtTimeResult::Synced(synced) => synced.sync_clips_id,
            InsertItemAtTimeResult::ItemId(id) => self
                .get_item(id)
                .and_then(|(_, _, item)| item_link_group_id(item)),
        }
    }

    fn place_link_group_video_partner(
        &mut self,
        dest_audio_track_index: usize,
        dest_time: Seconds,
        video_item: Item,
        sync_clips_id: Option<i64>,
        preferred_cluster_video_id: Option<&str>,
        insert_policy: InsertPolicy,
        overlap_policy: OverlapPolicy,
    ) -> bool {
        let video_duration = video_item.duration().max(0.0);
        if video_duration <= EPS {
            return false;
        }
        let Some(start) = insertion_start_or_end_for_policy(
            &self.children[dest_audio_track_index],
            dest_time,
            insert_policy,
        ) else {
            return false;
        };
        let end_time = start + video_duration;

        let mut created_track_indices = Vec::new();
        let Some(video_track_index) = self.pick_video_partner_track(
            dest_audio_track_index,
            start,
            end_time,
            preferred_cluster_video_id,
            &[],
            sync_clips_id,
            overlap_policy,
            insert_policy,
            &mut created_track_indices,
        ) else {
            return false;
        };

        let mut used_ids = self.collect_timeline_ids();
        let mut video_item = video_item;
        Self::set_item_sync_clips(&mut video_item, sync_clips_id);
        Self::ensure_unique_item_id(&mut video_item, &mut used_ids);

        self.children[video_track_index].insert_at_time(
            dest_time,
            video_item,
            overlap_policy,
            insert_policy,
        );
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn move_linked_items_at_time(
        &mut self,
        item_id: &str,
        dest_track_id: &str,
        dest_time: Seconds,
        replace_with_gap: bool,
        insert_policy: InsertPolicy,
        overlap_policy: OverlapPolicy,
        trim: Option<MoveTrim>,
    ) -> bool {
        let Some((_, _, original)) = self.get_item(item_id) else {
            return false;
        };
        let Some(item_to_move) = move_item_for_placement(original, trim) else {
            return false;
        };
        let dest_track_index = match self.get_track_by_id(dest_track_id) {
            Some((index, _)) => index,
            None => return false,
        };
        let backup = self.clone();
        let dest_time = trim.map_or(dest_time, |trim| trim.start);
        let insert_policy = if trim.is_some() {
            InsertPolicy::SplitAndInsert
        } else {
            insert_policy
        };
        let primary_start_time = backup
            .stack_item_start_time(item_id)
            .unwrap_or(dest_time);
        let landing_is_free = backup.move_landing_is_free(
            dest_track_index,
            dest_time,
            item_to_move.duration(),
            &[item_id.to_string()],
        );
        // A ripple move closes the source slot, pulling the rest of the track
        // left, so the drop's free space is gone: Override would cut whatever
        // slid under the drop. Push reopens the slot instead.
        let overlap_policy = if replace_with_gap {
            Self::effective_move_overlap_policy(
                overlap_policy,
                Some(primary_start_time),
                dest_time,
                landing_is_free,
            )
        } else {
            overlap_policy
        };
        let insert_policy = Self::effective_move_insert_policy(insert_policy, landing_is_free);
        let preferred_cluster_video_id = backup
            .get_track_by_id(dest_track_id)
            .map(|(dest_track_index, _)| dest_track_index)
            .and_then(|dest_track_index| {
                backup
                    .boundary_group_indices(dest_track_index)
                    .into_iter()
                    .find_map(|track_index| {
                        let track = backup.children.get(track_index)?;
                        (track.kind == TrackKind::Video)
                            .then(|| track.get_id().clone())
                            .flatten()
                    })
            });
        let linked_item_ids = backup.linked_item_ids_for_move(item_id, original);
        let mut ids_to_remove: Vec<String> = std::iter::once(item_id.to_string())
            .chain(linked_item_ids.into_iter())
            .collect();
        ids_to_remove.sort_by(|left, right| {
            let left_pos = backup.get_item(left).map(|(ti, ii, _)| (ti, ii));
            let right_pos = backup.get_item(right).map(|(ti, ii, _)| (ti, ii));
            right_pos.cmp(&left_pos)
        });
        ids_to_remove.dedup();

        let mut removed_items = Vec::new();
        for remove_id in ids_to_remove {
            if let Some(removed) = self.delete_one_item(&remove_id, replace_with_gap) {
                removed_items.push(removed);
            }
        }
        if removed_items.is_empty() {
            return false;
        }

        let mut linked_audio_items = Vec::new();
        let mut preferred_audio_track_indices = Vec::new();
        let mut linked_video_item = None;
        let dest_is_audio = self.children.get(dest_track_index).is_some_and(|track| {
            track.kind == TrackKind::Audio
        });
        for (source_track_index, item) in removed_items {
            if item
                .get_id()
                .as_deref()
                .is_some_and(|id| id == item_id)
            {
                continue;
            }
            let item_destination_time = item
                .get_id()
                .as_deref()
                .and_then(|id| backup.stack_item_start_time(id))
                .map(|start_time| dest_time + start_time - primary_start_time)
                .unwrap_or(dest_time);
            let source_track_kind = backup
                .children
                .get(source_track_index)
                .map(|track| track.kind.clone());
            let is_same_time = (item_destination_time - dest_time).abs() <= EPS;
            let is_same_time_audio_clip = is_same_time
                && matches!(item, Item::Clip(_))
                && matches!(source_track_kind, Some(TrackKind::Audio));
            if is_same_time_audio_clip {
                if let Item::Clip(clip) = item {
                    linked_audio_items.push(Item::Clip(clip));
                    preferred_audio_track_indices.push(source_track_index);
                }
            } else if dest_is_audio
                && matches!(source_track_kind, Some(TrackKind::Video))
                && matches!(item, Item::Clip(_))
            {
                // Resolve link groups often misalign video/audio columns; when
                // moving onto an audio destination, keep the video partner for
                // the synced insert instead of leaving it on the source track.
                // The audio partner of a video column stays in its video's
                // group, so the destination must belong to that video.
                if linked_video_item.is_some()
                    || backup.group_owner_of(dest_track_index) != source_track_index
                {
                    *self = backup;
                    return false;
                }
                linked_video_item = Some(item);
            } else if is_same_time && matches!(item, Item::Gap(_)) {
                // Drop same-time gaps left behind by sync deletion.
            } else if let Some(source_track_id) = backup
                .children
                .get(source_track_index)
                .and_then(|track| track.get_id())
            {
                let Some((target_track_index, _)) = self.get_track_by_id(&source_track_id) else {
                    *self = backup;
                    return false;
                };
                self.insert_at_time_with_sync_splits(
                    target_track_index,
                    item_destination_time,
                    item,
                    overlap_policy,
                    insert_policy,
                );
            }
        }

        let has_synced_partners =
            !linked_audio_items.is_empty() || linked_video_item.is_some();
        let insert_result = if !has_synced_partners {
            self.insert_synced_item_at_time(
                dest_track_index,
                dest_time,
                None,
                item_to_move,
                overlap_policy,
                insert_policy,
                None,
                None,
                false,
                None::<&str>,
                None::<&[usize]>,
                None::<&[usize]>,
            )
        } else {
            self.insert_synced_item_at_time(
                dest_track_index,
                dest_time,
                None,
                item_to_move,
                overlap_policy,
                insert_policy,
                (!linked_audio_items.is_empty()).then_some(linked_audio_items),
                None,
                linked_video_item.is_some(),
                preferred_cluster_video_id.as_deref(),
                (!preferred_audio_track_indices.is_empty())
                    .then_some(preferred_audio_track_indices.as_slice()),
                None::<&[usize]>,
            )
        };
        if has_synced_partners {
            let Some(insert_result) = insert_result else {
                *self = backup;
                return false;
            };
            if let Some(video_item) = linked_video_item {
                let sync_clips_id = self.sync_clips_id_from_insert_result(&insert_result);
                let dest_audio_track_index = self
                    .get_track_by_id(dest_track_id)
                    .map(|(index, _)| index)
                    .unwrap_or(dest_track_index);
                if !self.place_link_group_video_partner(
                    dest_audio_track_index,
                    dest_time,
                    video_item,
                    sync_clips_id,
                    preferred_cluster_video_id.as_deref(),
                    insert_policy,
                    overlap_policy,
                ) {
                    *self = backup;
                    return false;
                }
            }
        } else if insert_result.is_none() {
            *self = backup;
            return false;
        }

        self.sanitize();
        true
    }

    fn collect_placeholder_gap_ids(&self, targets: &[(usize, usize)]) -> Vec<String> {
        let mut gap_ids = Vec::new();
        for (track_index, item_index) in targets {
            let Some(track) = self.children.get(*track_index) else {
                continue;
            };
            let Some(item) = track.items.get(*item_index) else {
                continue;
            };
            if matches!(item, Item::Gap(_)) {
                if let Some(id) = item.get_id() {
                    gap_ids.push(id);
                }
            }
        }
        gap_ids
    }

    fn remove_gaps_by_id(&mut self, gap_ids: &[String]) {
        let mut gap_ids: Vec<_> = gap_ids.to_vec();
        gap_ids.sort();
        gap_ids.dedup();
        for gap_id in gap_ids {
            let Some((track_index, item_index, item)) = self.get_item(&gap_id) else {
                continue;
            };
            if !matches!(item, Item::Gap(_)) {
                continue;
            }
            let Some(track) = self.children.get_mut(track_index) else {
                continue;
            };
            if item_index < track.items.len() {
                track.items.remove(item_index);
                track.merge_adjacent_gaps();
            }
        }
    }

    fn replace_synced_item_via_insert(
        &mut self,
        items: Vec<SyncedMoveItem>,
        dest_track_index: usize,
        dest_time: Seconds,
        item: Item,
        synced_audio_clips: Option<Vec<Item>>,
    ) -> bool {
        let backup = self.clone();
        if dest_track_index >= self.children.len() {
            return false;
        }

        let Some(selected) = items.iter().find(|item| item.is_selected) else {
            return false;
        };
        let Some(selected_id) = selected.item.get_id() else {
            return false;
        };

        let synced_audio_input_provided = synced_audio_clips.is_some();
        let synced_inputs = Self::normalize_synced_inputs(synced_audio_clips, None);
        if !matches!(item, Item::Clip(_)) {
            return false;
        }
        let mut primary_item = item;
        primary_item.clamp_to_active_available_range();
        primary_item.set_id(Some(selected_id.clone()));
        let replacement_duration = primary_item.duration().max(0.0);
        if replacement_duration <= EPS {
            return false;
        }
        if synced_audio_input_provided
            && !Self::synced_inputs_match_duration(replacement_duration, &synced_inputs)
        {
            return false;
        }

        let mut synced_audio = Vec::new();
        let mut preferred_audio_track_indices = Vec::new();
        let mut gap_only_audio_tracks = Vec::new();
        let mut synced_video = None;
        let mut audio_partners: Vec<_> = items
            .iter()
            .filter(|item| !item.is_selected && item.track_kind == TrackKind::Audio)
            .collect();
        let member_tracks: Vec<usize> = items.iter().map(|item| item.track_index).collect();
        let owner = self
            .column_owner_track_index(&member_tracks)
            .unwrap_or(selected.track_index);
        audio_partners.sort_by_key(|item| self.partner_slot_order(owner, item.track_index));

        for item in &items {
            if item.is_selected {
                continue;
            }
            if item.track_kind == TrackKind::Video {
                let mut video_item = item.item.clone();
                video_item.set_duration(replacement_duration);
                synced_video = Some(video_item);
            }
        }

        if synced_audio_input_provided {
            let mut synced_audio_inputs = synced_inputs.audio.into_iter();
            for partner in audio_partners {
                if let Some(mut next_audio) = synced_audio_inputs.next() {
                    if let Some(audio_id) = partner.item.get_id() {
                        next_audio.set_id(Some(audio_id));
                    }
                    next_audio.set_duration(replacement_duration);
                    synced_audio.push(next_audio);
                    preferred_audio_track_indices.push(partner.track_index);
                } else {
                    gap_only_audio_tracks.push(partner.track_index);
                }
            }
            for audio_item in synced_audio_inputs {
                synced_audio.push(audio_item);
            }
        } else {
            for item in &items {
                if item.is_selected || item.track_kind != TrackKind::Audio {
                    continue;
                }
                let mut audio_item = item.item.clone();
                audio_item.set_duration(replacement_duration);
                synced_audio.push(audio_item);
                preferred_audio_track_indices.push(item.track_index);
            }
        }

        let Some(targets) = self.delete_item_targets(&selected_id) else {
            return false;
        };
        let removed = self.delete_clips_at_indices(targets.clone(), true);
        if removed.is_empty() {
            return false;
        }
        let placeholder_gap_ids = self.collect_placeholder_gap_ids(&targets);

        let synced_audio_clips = (!synced_audio.is_empty()).then_some(synced_audio);
        let gap_only_exclude = (!gap_only_audio_tracks.is_empty())
            .then_some(gap_only_audio_tracks.as_slice());
        if self
            .insert_synced_item_at_time(
                dest_track_index,
                dest_time,
                None,
                primary_item,
                OverlapPolicy::Override,
                InsertPolicy::SplitAndInsert,
                synced_audio_clips,
                synced_video,
                false,
                None,
                (!preferred_audio_track_indices.is_empty())
                    .then_some(preferred_audio_track_indices.as_slice()),
                gap_only_exclude,
            )
            .is_some()
        {
            self.remove_gaps_by_id(&placeholder_gap_ids);
            let mut used_ids = self.collect_timeline_ids();
            for &track_index in &gap_only_audio_tracks {
                let start = dest_time;
                let end = dest_time + replacement_duration;
                let Some(track) = self.children.get_mut(track_index) else {
                    *self = backup;
                    return false;
                };
                track.delete_range(start, end, false);
                let mut gap = Item::Gap(Gap::make_gap(replacement_duration));
                Self::ensure_unique_item_id(&mut gap, &mut used_ids);
                let result = track.insert_at_time(
                    start,
                    gap,
                    OverlapPolicy::Override,
                    InsertPolicy::InsertBefore,
                );
                if !result.success {
                    *self = backup;
                    return false;
                }
            }
            self.sanitize_preserving_all_gap_tracks();
            true
        } else {
            *self = backup;
            false
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn move_synced_items_at_time_via_insert(
        &mut self,
        items_to_move: Vec<SyncedMoveItem>,
        dest_track_index: usize,
        dest_time: Seconds,
        replace_with_gap: bool,
        insert_policy: InsertPolicy,
        overlap_policy: OverlapPolicy,
        trim: Option<MoveTrim>,
    ) -> bool {
        let backup = self.clone();
        if dest_track_index >= self.children.len() {
            return false;
        }

        let Some(selected) = items_to_move.iter().find(|item| item.is_selected) else {
            return false;
        };
        let Some(item_id) = selected.item.get_id() else {
            return false;
        };
        let Some(primary_item) = move_item_for_placement(&selected.item, trim) else {
            return false;
        };
        let dest_time = trim.map_or(dest_time, |trim| trim.start);
        let insert_policy = if trim.is_some() {
            InsertPolicy::SplitAndInsert
        } else {
            insert_policy
        };
        let moved_end = dest_time + primary_item.duration().max(0.0);
        let column_has_video = items_to_move
            .iter()
            .any(|item| item.track_kind == TrackKind::Video);
        if !self.partner_move_target_allowed(
            selected,
            column_has_video,
            dest_track_index,
            dest_time,
            moved_end,
            overlap_policy,
        ) {
            return false;
        }

        // Deleting the last column erases the sync-cluster evidence. Keep the
        // original video identity before deleting it: a moved audio partner
        // keeps its video on the video's own track, whichever audio track it
        // goes to.
        let preferred_video_track_id = items_to_move
            .iter()
            .find(|item| item.track_kind == TrackKind::Video)
            .and_then(|item| self.children[item.track_index].get_id());

        let mut synced_audio = Vec::new();
        let mut preferred_audio_track_indices = Vec::new();
        let mut synced_video = None;
        let mut audio_partners: Vec<_> = items_to_move
            .iter()
            .filter(|item| !item.is_selected && item.track_kind == TrackKind::Audio)
            .collect();
        let member_tracks: Vec<usize> = items_to_move.iter().map(|item| item.track_index).collect();
        let owner = self
            .column_owner_track_index(&member_tracks)
            .unwrap_or(selected.track_index);
        audio_partners.sort_by_key(|item| self.partner_slot_order(owner, item.track_index));
        for item in &items_to_move {
            if item.is_selected {
                continue;
            }
            match item.track_kind {
                TrackKind::Audio => continue,
                TrackKind::Video => {
                    if synced_video.is_some() {
                        return false;
                    }
                    let Some(video) = move_item_for_placement(&item.item, trim) else {
                        return false;
                    };
                    synced_video = Some(video);
                }
                TrackKind::Other => return false,
            }
        }
        for item in audio_partners {
            let Some(audio) = move_item_for_placement(&item.item, trim) else {
                return false;
            };
            synced_audio.push(audio);
            // A swap: the channel sitting on the destination takes the moved
            // channel's old track.
            preferred_audio_track_indices.push(if item.track_index == dest_track_index {
                selected.track_index
            } else {
                item.track_index
            });
        }
        let move_previous_start = backup.children[selected.track_index]
            .start_time_of_item(selected.item_index);
        let moving_ids: Vec<String> = items_to_move
            .iter()
            .filter_map(|item| item.item.get_id())
            .collect();
        // The whole column must land on free space: the selected item on the
        // destination, its partners on their own tracks. A video clip moved to
        // another video track takes its audio to that track's partner tracks,
        // so its own partner tracks say nothing about the landing (snapping on
        // them would drop the column mid-clip on the destination).
        let partners_change_tracks =
            selected.track_kind == TrackKind::Video && dest_track_index != selected.track_index;
        let column_tracks: Vec<usize> = std::iter::once(dest_track_index)
            .chain(
                items_to_move
                    .iter()
                    .filter(|item| !item.is_selected && !partners_change_tracks)
                    .map(|item| item.track_index),
            )
            .collect();
        let landing_is_free = column_tracks.iter().all(|&track_index| {
                backup.move_landing_is_free(
                    track_index,
                    dest_time,
                    primary_item.duration(),
                    &moving_ids,
                )
            });
        let requested_overlap_policy = overlap_policy;
        let mut overlap_policy = Self::effective_move_overlap_policy(
            overlap_policy,
            Some(move_previous_start),
            dest_time,
            landing_is_free,
        );
        // Snap to the clip the column lands on, on whichever column track holds
        // it. The lifted source leaves only a gap on its own track, so snapping
        // there would jump to that gap's edge and strand the partners.
        let dest_time = if landing_is_free {
            dest_time
        } else {
            column_tracks
                .iter()
                .find_map(|&track_index| {
                    backup.move_snap_to_clip_at(track_index, dest_time, insert_policy, &moving_ids)
                })
                .unwrap_or(dest_time)
        };
        if trim.is_none() && dest_track_index == selected.track_index && (dest_time - move_previous_start).abs() <= EPS {
            // Snapped back onto its own slot: nothing moves.
            return true;
        }
        let insert_policy = if landing_is_free || insert_policy != InsertPolicy::SplitAndInsert {
            InsertPolicy::SplitAndInsert
        } else {
            insert_policy
        };
        let move_source_track_indices: Vec<usize> =
            items_to_move.iter().map(|item| item.track_index).collect();
        let partner_ids: Vec<String> = items_to_move
            .iter()
            .filter(|item| !item.is_selected)
            .filter_map(|item| item.item.get_id())
            .collect();

        let Some(targets) = self.delete_item_targets(&item_id) else {
            return false;
        };
        // A ripple move along the column's own tracks closes the hole first:
        // every column track shifts by the same amount, so the drop time
        // (given on the timeline before the move) just shifts with it. Holding
        // placeholder gaps through the insert instead lost them whenever the
        // insert merged or split them, and the column came out misaligned.
        let ripple_in_place =
            !replace_with_gap && move_source_track_indices.contains(&dest_track_index);
        let original_dest_time = dest_time;
        let mut dest_time = dest_time;
        if ripple_in_place {
            let moved_duration = selected.item.duration().max(0.0);
            if dest_time >= move_previous_start + moved_duration - EPS {
                dest_time -= moved_duration;
            } else if dest_time > move_previous_start {
                dest_time = move_previous_start;
            }
        }
        // A ripple move closes the hole on every track the column's removal
        // shifts, linked or not, and drops at the same content it was aimed at.
        let mut rippled = false;
        if !replace_with_gap {
            let Some((_, spans)) = self.ripple_remove_items(&targets) else {
                *self = backup;
                return false;
            };
            dest_time = trim.map_or_else(
                || spans.map_time(dest_track_index, original_dest_time),
                |trim| trim.start,
            );
            rippled = true;
            // Closing the hole may have pulled a clip under the drop: the
            // landing is judged again on the stack as it is now.
            let landing_is_free = column_tracks.iter().all(|&track_index| {
                self.move_landing_is_free(track_index, dest_time, primary_item.duration(), &[])
            });
            overlap_policy = Self::effective_move_overlap_policy(
                requested_overlap_policy,
                Some(move_previous_start),
                dest_time,
                landing_is_free,
            );
        }
        if !rippled {
            let removed = self.delete_clips_at_indices(targets.clone(), !ripple_in_place);
            if removed.is_empty() {
                return false;
            }
        }
        let placeholder_gap_ids = if ripple_in_place || rippled {
            Vec::new()
        } else {
            self.collect_placeholder_gap_ids(&targets)
        };

        let synced_audio_clips = (!synced_audio.is_empty()).then_some(synced_audio);
        if self
            .insert_synced_item_at_time(
                dest_track_index,
                dest_time,
                None,
                primary_item,
                overlap_policy,
                insert_policy,
                synced_audio_clips,
                synced_video,
                false,
                preferred_video_track_id.as_deref(),
                (!preferred_audio_track_indices.is_empty())
                    .then_some(preferred_audio_track_indices.as_slice()),
                Some(move_source_track_indices.as_slice()),
            )
            .is_some()
        {
            if !replace_with_gap && !ripple_in_place && !rippled {
                self.remove_gaps_by_id(&placeholder_gap_ids);
                self.realign_moved_partners(&item_id, &partner_ids);
            }
            self.sanitize();
            true
        } else {
            *self = backup;
            false
        }
    }

    /// Ripple-closing the source holes shifts everything after them on the
    /// source tracks, including partners that were just re-inserted there,
    /// while a primary that landed on another track stays put. Pad (or trim
    /// the gap before) each partner so the column stays aligned on the primary.
    fn realign_moved_partners(&mut self, primary_id: &str, partner_ids: &[String]) {
        let Some(primary_start) = self.stack_item_start_time(primary_id) else {
            return;
        };
        let mut used_ids = self.collect_timeline_ids();
        for partner_id in partner_ids {
            let Some((track_index, item_index, _)) = self.get_item(partner_id) else {
                continue;
            };
            let partner_start = self.children[track_index].start_time_of_item(item_index);
            let delta = primary_start - partner_start;
            if delta > EPS {
                let mut gap = Item::Gap(Gap::make_gap(delta));
                Self::ensure_unique_item_id(&mut gap, &mut used_ids);
                self.children[track_index].items.insert(item_index, gap);
            } else if delta < -EPS {
                let Some(gap_index) = item_index.checked_sub(1) else {
                    continue;
                };
                let Some(Item::Gap(gap)) = self.children[track_index].items.get_mut(gap_index)
                else {
                    continue;
                };
                let available = gap.source_range.duration.to_seconds();
                let remaining = available - (-delta).min(available);
                if remaining <= EPS {
                    self.children[track_index].items.remove(gap_index);
                } else {
                    gap.source_range.duration.set_from_seconds(remaining);
                }
            }
        }
    }

    fn move_synced_items(
        &mut self,
        items_to_move: Vec<SyncedMoveItem>,
        mut dest_track_index: usize,
        replace_with_gap: bool,
        overlap_policy: OverlapPolicy,
        dest_index: usize,
    ) -> bool {
        let backup = self.clone();
        if dest_track_index >= self.children.len() {
            return false;
        }

        let Some(selected_position) = items_to_move.iter().position(|item| item.is_selected) else {
            return false;
        };
        let selected_item = &items_to_move[selected_position];
        let selected_source_track_index = selected_item.track_index;
        let Some(selected_id) = selected_item.item.get_id() else {
            return false;
        };
        let Some(sync_clips_id) = (match &selected_item.item {
            Item::Clip(clip) => resolve_sync_clips_id(&clip.metadata),
            Item::Gap(_) | Item::Composite(_) | Item::Transition(_) => None,
        }) else {
            return false;
        };
        let moved_duration = selected_item.item.duration().max(0.0);
        if moved_duration <= EPS
            || items_to_move
                .iter()
                .any(|item| (item.item.duration().max(0.0) - moved_duration).abs() > EPS)
        {
            return false;
        }
        // `dest_index` refers to the destination as it is now. Lifting a column
        // member that sits before it shifts the indices (its slot goes, or its
        // gap merges with a neighbour), and the column's sync splits shift them
        // again, so the drop is anchored on the start time `items[dest_index]`
        // has once the column is lifted. The landing check below still runs on
        // the track as it is now, so it takes the boundary as it is now.
        let current_start = self.children[dest_track_index].start_time_of_item(dest_index);
        {
            let column_has_video = items_to_move
                .iter()
                .any(|item| item.track_kind == TrackKind::Video);
            if !self.partner_move_target_allowed(
                selected_item,
                column_has_video,
                dest_track_index,
                current_start,
                current_start + moved_duration,
                overlap_policy,
            ) {
                return false;
            }
        }

        let mut used_ids = self.collect_timeline_ids();
        let mut targets: Vec<_> = items_to_move
            .iter()
            .map(|item| (item.track_index, item.item_index))
            .collect();
        let planned_start = if replace_with_gap {
            targets.sort_by(|a, b| b.cmp(a));
            for (track_index, item_index) in targets {
                if !self.remove_item_at_for_move(
                    track_index,
                    item_index,
                    replace_with_gap,
                    &mut used_ids,
                ) {
                    *self = backup;
                    return false;
                }
            }
            current_start
        } else {
            // Closing the hole pulls every track the column's removal shifts,
            // linked or not; the drop follows the content it was aimed at.
            let Some((_, spans)) = self.ripple_remove_items(&targets) else {
                *self = backup;
                return false;
            };
            spans.map_time(dest_track_index, current_start)
        };

        let insert_policy_for_video = InsertPolicy::SplitAndInsert;
        let moved_start = planned_start;

        let mut placements = vec![(
            dest_track_index,
            items_to_move[selected_position].item.clone(),
            true,
        )];
        let mut created_track_indices = Vec::new();
        let mut used_audio_track_indices = Vec::new();
        let mut used_video_track_indices = Vec::new();
        match self.children[dest_track_index].kind {
            TrackKind::Audio => used_audio_track_indices.push(dest_track_index),
            TrackKind::Video => used_video_track_indices.push(dest_track_index),
            TrackKind::Other => {}
        }

        let intra_cluster_move =
            backup.is_intra_cluster_sync_move(dest_track_index, &items_to_move);
        let source_member_tracks: Vec<usize> =
            items_to_move.iter().map(|item| item.track_index).collect();

        let mut sync_track_items: Vec<_> = items_to_move
            .into_iter()
            .enumerate()
            .filter(|(position, _)| *position != selected_position)
            .map(|(_, move_item)| move_item)
            .collect();
        // Video first (it owns the column), then audio in the owner's slot order.
        let source_owner = backup
            .column_owner_track_index(&source_member_tracks)
            .unwrap_or(selected_source_track_index);
        sync_track_items.sort_by_key(|move_item| {
            (
                move_item.track_kind != TrackKind::Video,
                backup.partner_slot_order(source_owner, move_item.track_index),
            )
        });
        let mut owner_track_index = dest_track_index;
        let moved_end = moved_start + moved_duration;
        let horizontal = selected_source_track_index == dest_track_index;
        // The column is already lifted: see `PartnerSlotRequest::may_keep_source`.
        let audio_sources: Vec<usize> = sync_track_items
            .iter()
            .filter(|move_item| move_item.track_kind == TrackKind::Audio)
            .map(|move_item| {
                if move_item.track_index == dest_track_index {
                    selected_source_track_index
                } else {
                    move_item.track_index
                }
            })
            .collect();
        let may_keep_source =
            matches!(audio_sources.as_slice(), [index] if self.track_is_free(*index));
        let mut source_track_indices: Vec<usize> = std::iter::once(selected_source_track_index)
            .chain(
                sync_track_items
                    .iter()
                    .map(|move_item| move_item.track_index),
            )
            .collect();

        for position in 0..sync_track_items.len() {
            let move_item = sync_track_items[position].clone();
            if intra_cluster_move {
                // A swap: the channel sitting on the destination takes the
                // moved channel's old track, so a track never holds two clips
                // of the column.
                let track_index = if move_item.track_index == dest_track_index {
                    selected_source_track_index
                } else {
                    move_item.track_index
                };
                match move_item.track_kind {
                    TrackKind::Audio => used_audio_track_indices.push(track_index),
                    TrackKind::Video => used_video_track_indices.push(track_index),
                    TrackKind::Other => {
                        *self = backup;
                        return false;
                    }
                }
                placements.push((track_index, move_item.item, false));
                continue;
            }

            let track_count_before = self.children.len();
            let track_index = match move_item.track_kind {
                TrackKind::Audio => {
                    let overridden_sync_ids: HashSet<i64> =
                        if overlap_policy == OverlapPolicy::Override {
                            self.sync_clips_ids_in_range(dest_track_index, moved_start, moved_end)
                        } else {
                            HashSet::new()
                        };
                    let primary = dest_track_index;
                    let owner = owner_track_index;
                    let usable = |stack: &Stack, index: usize| {
                        stack.partner_track_usable(
                            primary,
                            index,
                            moved_start,
                            moved_end,
                            overlap_policy,
                            &overridden_sync_ids,
                        ) || (owner != primary
                            && stack.partner_track_usable(
                                owner,
                                index,
                                moved_start,
                                moved_end,
                                overlap_policy,
                                &overridden_sync_ids,
                            ))
                    };
                    let track_index = self.pick_partner_track(
                        &stack_partner_tracks::PartnerSlotRequest {
                            primary_track_index: dest_track_index,
                            owner_track_index,
                            kind: TrackKind::Audio,
                            start: moved_start,
                            end: moved_end,
                            used: &used_audio_track_indices,
                            // A swap: the channel sitting on the destination
                            // takes the moved channel's old track.
                            preferred: Some(if move_item.track_index == dest_track_index {
                                selected_source_track_index
                            } else {
                                move_item.track_index
                            }),
                            horizontal,
                            exclude_fallback: &source_track_indices,
                            may_keep_source,
                        },
                        &usable,
                        &mut created_track_indices,
                    );
                    track_index
                }
                TrackKind::Video => {
                    let Some(mut track_index) = self.pick_video_partner_track(
                        dest_track_index,
                        moved_start,
                        moved_end,
                        None,
                        &used_video_track_indices,
                        Some(sync_clips_id),
                        overlap_policy,
                        insert_policy_for_video,
                        &mut created_track_indices,
                    ) else {
                        *self = backup;
                        return false;
                    };
                    if used_video_track_indices.contains(&track_index) {
                        let insert_at = track_index;
                        self.children
                            .insert(insert_at, self.new_numbered_track(TrackKind::Video));
                        created_track_indices.push(insert_at);
                        track_index = insert_at;
                    }
                    owner_track_index = track_index;
                    track_index
                }
                TrackKind::Other => {
                    *self = backup;
                    return false;
                }
            };
            if self.children.len() > track_count_before {
                // One track was inserted at `track_index`: every index this move
                // still holds that pointed at or past it moved up by one.
                shift_track_index_after_insert(&mut dest_track_index, track_index);
                shift_move_placements_after_insert(&mut placements, track_index);
                shift_track_indices_after_insert(&mut used_audio_track_indices, track_index);
                shift_track_indices_after_insert(&mut used_video_track_indices, track_index);
                shift_track_indices_after_insert(&mut source_track_indices, track_index);
                if owner_track_index != track_index {
                    shift_track_index_after_insert(&mut owner_track_index, track_index);
                }
                for pending in sync_track_items[position + 1..].iter_mut() {
                    shift_track_index_after_insert(&mut pending.track_index, track_index);
                }
            }
            match move_item.track_kind {
                TrackKind::Audio => used_audio_track_indices.push(track_index),
                _ => used_video_track_indices.push(track_index),
            }
            placements.push((track_index, move_item.item, false));
        }

        let mut boundary_track_indices =
            self.boundary_track_indices_for_anchors(&[sync_clips_id], &[dest_track_index], &[]);
        for (track_index, _, _) in &placements {
            if !boundary_track_indices.contains(track_index) {
                boundary_track_indices.push(*track_index);
            }
        }
        boundary_track_indices.sort_unstable();
        boundary_track_indices.dedup();

        for track_index in boundary_track_indices {
            if placements
                .iter()
                .any(|(placement_track_index, _, _)| *placement_track_index == track_index)
            {
                continue;
            }
            let mut gap = Item::Gap(crate::Gap::make_gap(moved_duration));
            Self::ensure_unique_item_id(&mut gap, &mut used_ids);
            placements.push((track_index, gap, false));
        }
        placements.sort_by_key(|(track_index, _, _)| *track_index);

        let insert_policy = InsertPolicy::SplitAndInsert;
        let cluster = self.boundary_group_indices(dest_track_index);
        let placed_ids: HashSet<String> = placements
            .iter()
            .filter_map(|(_, item, _)| item.get_id())
            .collect();
        if !self.apply_sync_splits_for_column_insert(
            moved_start,
            moved_duration,
            insert_policy,
            overlap_policy,
            SyncSplitIdPolicy::KeepShared,
            Some(&cluster),
        ) {
            *self = backup;
            return false;
        }

        let starts_before = self.clip_starts_from(moved_start);
        for (track_index, item, is_selected) in placements {
            // The selected item goes in at the boundary it was dropped on. When
            // the column stays in its own cluster and pushes, its other tracks
            // do the same, so whatever follows shifts by the same amount on
            // every track of the cluster (filling a gap on one while pushing on
            // another breaks the sync of the columns after it). A column moved
            // to another cluster leaves its old tracks' content in place.
            let at_boundary = is_selected
                || (intra_cluster_move
                    && overlap_policy == OverlapPolicy::Push
                    && moved_start <= self.children[track_index].total_duration() + EPS);
            if at_boundary {
                let track = &mut self.children[track_index];
                track.split_at_time(moved_start);
                let index = (0..=track.items.len())
                    .find(|&index| track.start_time_of_item(index) >= moved_start - EPS)
                    .unwrap_or(track.items.len());
                let _ = track.insert_at_index(index, item, overlap_policy);
            } else {
                let moved_end = moved_start + item.duration().max(0.0);
                if range_is_gap_backed(&self.children[track_index], moved_start, moved_end) {
                    if !self.insert_gap_only(track_index, moved_start, item) {
                        *self = backup;
                        return false;
                    }
                } else {
                    self.children[track_index].insert_at_time(
                        moved_start,
                        item,
                        overlap_policy,
                        InsertPolicy::SplitAndInsert,
                    );
                }
            }
        }
        if self.get_item(&selected_id).is_none() {
            *self = backup;
            return false;
        }
        // Whatever the placement pushed carries its sync partners along, on
        // every track holding them.
        if overlap_policy == OverlapPolicy::Push
            && !self.push_partners_of_shifted_clips(
                &starts_before,
                moved_start,
                moved_duration,
                &placed_ids,
                Some(sync_clips_id),
            )
        {
            *self = backup;
            return false;
        }

        self.sanitize_preserving_all_gap_tracks();
        true
    }
}

pub(super) fn range_is_gap_backed(track: &Track, start: Seconds, end: Seconds) -> bool {
    if start < -EPS || end < start - EPS {
        return false;
    }
    if end <= start + EPS {
        return true;
    }

    let total = track.total_duration();
    if start >= total - EPS {
        return true;
    }

    let mut pos: Seconds = 0.0;
    for item in &track.items {
        let item_start = pos;
        let item_end = pos + item.duration().max(0.0);
        if item_end > start + EPS && item_start < end - EPS {
            if !matches!(item, Item::Gap(_)) {
                return false;
            }
        }
        pos = item_end;
    }
    true
}

pub(super) fn track_is_empty_boundary(track: &Track) -> bool {
    track.items.iter().all(|item| matches!(item, Item::Gap(_)))
}

fn range_has_blocking_clip(
    track: &Track,
    start: Seconds,
    end: Seconds,
    sync_clips_id: Option<i64>,
) -> bool {
    if start < -EPS || end < start - EPS {
        return true;
    }
    if end <= start + EPS {
        return false;
    }

    let total = track.total_duration();
    if start >= total - EPS {
        return false;
    }

    let mut pos: Seconds = 0.0;
    for item in &track.items {
        let item_start = pos;
        let item_end = pos + item.duration().max(0.0);
        if item_end > start + EPS && item_start < end - EPS {
            match item {
                Item::Gap(_) | Item::Transition(_) => {}
                Item::Clip(clip)
                    if sync_clips_id.is_some()
                        && resolve_sync_clips_id(&clip.metadata) == sync_clips_id => {}
                Item::Clip(_) | Item::Composite(_) => return true,
            }
        }
        pos = item_end;
    }
    false
}

pub(super) fn split_gap_boundary(track: &mut Track, time: Seconds) {
    let Some(index) = track.get_item_at_time(time) else {
        return;
    };
    let item_start = track.start_time_of_item(index);
    let local = time - item_start;
    if local <= EPS {
        return;
    }

    let mut gap = match track.items.remove(index) {
        Item::Gap(gap) => gap,
        other => {
            track.items.insert(index, other);
            return;
        }
    };
    let total = gap.source_range.duration.to_seconds().max(0.0);
    if local >= total - EPS {
        track.items.insert(index, Item::Gap(gap));
        return;
    }

    let mut left = gap.clone();
    left.source_range.duration.set_from_seconds(local.max(0.0));
    gap.source_range
        .duration
        .set_from_seconds((total - local).max(0.0));
    gap.set_id(Some(crate::types::gen_hex_id_12()));
    track.items.insert(index, Item::Gap(left));
    track.items.insert(index + 1, Item::Gap(gap));
}

fn clamp_clip_to_active_available_range(clip: &mut Clip) {
    clip.clamp_to_active_available_range();
}

fn resize_effective_duration(
    item: &Item,
    requested_duration: Seconds,
    clamp_to_media: bool,
) -> Seconds {
    let mut item = item.clone();
    item.set_duration(requested_duration.max(0.0));
    if clamp_to_media {
        if let Item::Clip(clip) = &mut item {
            clamp_clip_to_active_available_range(clip);
        }
    }
    item.duration().max(0.0)
}

/// A [`Stack::modify_item`] of a clip with a speed effect, worked out by
/// [`Stack::speed_trim`].
struct SpeedTrim {
    source_start: Seconds,
    duration: Seconds,
    /// How far the clip's timeline start moves.
    timeline_delta: Seconds,
}

/// How far a head trim of `timeline_delta` (negative to extend) moves the
/// clip's source start: by the source that time plays, nothing for a freeze,
/// and nothing for a reversed clip, whose head is the top of its range.
fn head_trim_source_delta(clip: &Clip, timeline_delta: Seconds) -> Seconds {
    if clip.is_reversed() {
        0.0
    } else if timeline_delta >= 0.0 {
        clip.source_offset(timeline_delta)
    } else {
        -clip.source_offset(-timeline_delta)
    }
}

/// The source start and duration of a reversed clip whose tail is trimmed
/// to `duration`: it keeps its first frame, the top of its source range, and
/// is shortened when it would run below the media.
fn reversed_tail_trim(
    clip: &Clip,
    duration: Seconds,
    clamp_to_media: bool,
) -> (Seconds, Seconds) {
    let top = clip.source_range.start_time.to_seconds() + clip.source_duration();
    let mut duration = duration.max(0.0);
    let floor = clip
        .source_start_bounds()
        .filter(|_| clamp_to_media)
        .map_or(0.0, |(media_start, _)| media_start);
    if top - clip.source_offset(duration) < floor {
        if let Some(fits) = clip.timeline_duration_for_source((top - floor).max(0.0)) {
            duration = duration.min(fits);
        }
    }
    ((top - clip.source_offset(duration)).max(0.0), duration)
}

fn item_source_start(item: &Item) -> Seconds {
    match item {
        Item::Clip(clip) => clip.source_range.start_time.to_seconds(),
        Item::Gap(gap) => gap.source_range.start_time.to_seconds(),
        Item::Composite(stack) => stack.source_start(),
        Item::Transition(_) => 0.0,
    }
}

fn set_item_source_start(item: &mut Item, source_start_time: Seconds) {
    match item {
        Item::Clip(clip) => {
            clip.source_range
                .start_time
                .set_from_seconds(source_start_time);
        }
        Item::Gap(gap) => {
            gap.source_range
                .start_time
                .set_from_seconds(source_start_time);
        }
        Item::Composite(stack) => stack.set_source_start(source_start_time),
        Item::Transition(_) => {}
    }
}

fn replace_track_range_with_item(
    track: &mut Track,
    range_start: Seconds,
    range_end: Seconds,
    item: Item,
) {
    let start = range_start.max(0.0);
    let end = range_end.max(start);

    // Past the track's end, a gap fills up to `start`; without it the item
    // would land at the end, and its sync partners (each placed on its own
    // track) at different times.
    let total = track.total_duration();
    if start > total + EPS {
        track.items.push(Item::Gap(Gap::make_gap(start - total)));
    }

    track.split_at_time(start);
    let end_split = track.split_at_time(end);

    let start_index = track.get_item_at_time(start).unwrap_or(track.items.len());
    let end_index = track.get_item_at_time(end).unwrap_or(track.items.len());

    if end_index > start_index {
        track.items.drain(start_index..end_index);
    }
    track.items.insert(start_index, item);
    // A clip whose head was cut by the end boundary keeps its id on the tail.
    if let Some(mut split) = end_split {
        track.restore_trimmed_head_id(&mut split);
    }
    track.sanitize_preserving_all_gap_track();
}

pub(crate) fn insertion_start_or_end_for_policy(
    track: &Track,
    insert_time: Seconds,
    insert_policy: InsertPolicy,
) -> Option<Seconds> {
    let total = track.total_duration();
    let mut effective_time = insert_time;
    if effective_time < 0.0 {
        effective_time = total - effective_time;
    }
    if effective_time < 0.0 {
        return None;
    }
    if effective_time >= total - EPS {
        return Some(effective_time);
    }

    let Some(item_index) = track.get_item_at_time(effective_time) else {
        return Some(effective_time);
    };
    let item_start = track.start_time_of_item(item_index);
    let item_end = item_start + track.items[item_index].duration().max(0.0);
    let start = match insert_policy {
        InsertPolicy::SplitAndInsert => effective_time,
        InsertPolicy::InsertBefore => item_start,
        InsertPolicy::InsertAfter => item_end,
        InsertPolicy::InsertBeforeOrAfter => {
            let d_start = (effective_time - item_start).abs();
            let d_end = (item_end - effective_time).abs();
            if d_start <= d_end {
                item_start
            } else {
                item_end
            }
        }
    };
    Some(start)
}

fn resolve_sync_clips_id(metadata: &serde_json::Value) -> Option<i64> {
    Clip::resolve_otio_i64(metadata, "Link Group ID")
}

pub(crate) fn set_resolve_sync_clips_id(metadata: &mut serde_json::Value, sync_clips_id: i64) {
    if metadata.as_object().is_none() {
        *metadata = serde_json::Value::Object(serde_json::Map::new());
    }
    let map = metadata.as_object_mut().unwrap();
    let resolve = map
        .entry("Resolve_OTIO".to_string())
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    if resolve.as_object().is_none() {
        *resolve = serde_json::Value::Object(serde_json::Map::new());
    }
    resolve.as_object_mut().unwrap().insert(
        "Link Group ID".to_string(),
        serde_json::Value::Number(serde_json::Number::from(sync_clips_id)),
    );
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
