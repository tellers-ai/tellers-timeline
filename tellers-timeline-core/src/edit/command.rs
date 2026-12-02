use serde::{Deserialize, Serialize};

use crate::{
    stack_methods::MoveTrim, CompositeItemEdit, Effect, InsertItemAtTimeResult, InsertPolicy, Item,
    OverlapPolicy, Seconds, Stack, Timeline, Track,
};

use super::{EditCause, EditPolicy, EditViolation};

/// One operation and the path to its containing stack. Use an empty path for
/// root tracks. Structural edits of a composite itself address its parent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditCommand {
    #[serde(default)]
    pub composition_path: Vec<String>,
    pub action: EditAction,
}

impl From<EditAction> for EditCommand {
    fn from(action: EditAction) -> Self {
        Self {
            composition_path: Vec::new(),
            action,
        }
    }
}

/// Operations accepted by the guarded editor. Add new operations here so they
/// run through the same transaction and check their actual writes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum EditAction {
    Delete {
        item_id: String,
        #[serde(default)]
        replace_with_gap: bool,
    },
    Split {
        item_id: String,
        time: Seconds,
    },
    Insert {
        track_id: String,
        time: Seconds,
        item: Box<Item>,
        overlap: OverlapPolicy,
        insert: InsertPolicy,
        #[serde(default)]
        synced_audio: Vec<Item>,
    },
    Move {
        item_id: String,
        track_id: String,
        time: Seconds,
        replace_with_gap: bool,
        overlap: OverlapPolicy,
        insert: InsertPolicy,
    },
    Replace {
        item_id: String,
        item: Box<Item>,
        #[serde(default)]
        synced_audio: Vec<Item>,
    },
    Resize {
        item_id: String,
        start: Seconds,
        duration: Seconds,
        overlap: OverlapPolicy,
        #[serde(default)]
        clamp_to_media: bool,
    },
    Trim {
        item_id: String,
        source_start: Seconds,
        duration: Seconds,
        #[serde(default)]
        from_start: bool,
        #[serde(default)]
        push_following: bool,
        #[serde(default)]
        with_sync_clips: bool,
        #[serde(default)]
        clamp_to_media: bool,
    },
    Slip {
        item_id: String,
        source_start: Seconds,
        #[serde(default)]
        with_sync_clips: bool,
    },
    SetItemSpeed {
        item_id: String,
        speed: f64,
        preserve_pitch: Option<bool>,
        #[serde(default)]
        with_sync_clips: bool,
    },
    SetItemEnabled {
        item_id: String,
        enabled: bool,
        #[serde(default)]
        with_sync_clips: bool,
    },
    SetItemEffects {
        item_id: String,
        effects: Vec<Effect>,
    },
    EditCompositeItem {
        item_id: String,
        edit: CompositeItemEdit,
    },
    SetTrackEffects {
        track_id: String,
        effects: Vec<Effect>,
    },
    SetTrackEnabled {
        track_id: String,
        enabled: bool,
    },
    SetTimelineEffects {
        effects: Vec<Effect>,
    },
    AddTrack {
        track: Box<Track>,
        index: isize,
    },
    DeleteTrack {
        track_id: String,
    },
    RenameTrack {
        track_id: String,
        name: Option<String>,
    },
    ReorderTrack {
        track_id: String,
        index: isize,
    },
    SyncItems {
        item_ids: Vec<String>,
    },
    UnsyncItems {
        item_ids: Vec<String>,
    },
    GroupItems {
        item_ids: Vec<String>,
    },
    UngroupItems {
        item_ids: Vec<String>,
    },
    Paste {
        time: Seconds,
        clipboard: crate::TimelineClipboard,
    },
}

impl EditAction {
    pub(super) fn target(&self) -> Option<&str> {
        match self {
            Self::Delete { item_id, .. }
            | Self::Split { item_id, .. }
            | Self::Move { item_id, .. }
            | Self::Replace { item_id, .. }
            | Self::Resize { item_id, .. }
            | Self::Trim { item_id, .. }
            | Self::Slip { item_id, .. }
            | Self::SetItemSpeed { item_id, .. }
            | Self::SetItemEnabled { item_id, .. }
            | Self::SetItemEffects { item_id, .. }
            | Self::EditCompositeItem { item_id, .. } => Some(item_id),
            _ => None,
        }
    }

    pub(super) fn may_ripple(&self) -> bool {
        matches!(
            self,
            Self::Delete {
                replace_with_gap: false,
                ..
            } | Self::Insert {
                overlap: OverlapPolicy::Push,
                ..
            } | Self::Move {
                replace_with_gap: false,
                ..
            } | Self::Move {
                overlap: OverlapPolicy::Push,
                ..
            } | Self::Resize { .. }
                | Self::Trim {
                    push_following: true,
                    ..
                }
                | Self::Replace { .. }
        )
    }

    fn validate(&self) -> Result<(), String> {
        let valid_time = |time: Seconds| time.is_finite() && time >= 0.0;
        let valid = match self {
            Self::Split { time, .. }
            | Self::Insert { time, .. }
            | Self::Move { time, .. }
            | Self::Paste { time, .. } => valid_time(*time),
            Self::Resize {
                start, duration, ..
            } => valid_time(*start) && valid_time(*duration),
            Self::Trim {
                source_start,
                duration,
                ..
            } => valid_time(*source_start) && valid_time(*duration),
            Self::Slip { source_start, .. } => valid_time(*source_start),
            Self::SetItemSpeed { speed, .. } => speed.is_finite(),
            _ => true,
        };
        valid
            .then_some(())
            .ok_or_else(|| "invalid edit time, duration, or speed".into())
    }

    fn apply_to_stack(
        &self,
        stack: &mut Stack,
        baseline: Option<&Stack>,
        move_trim: Option<MoveTrim>,
    ) -> Result<Vec<String>, String> {
        let applied = match self {
            Self::Delete {
                item_id,
                replace_with_gap,
            } => with_sync_check(stack, baseline, false, |stack| {
                !stack
                    .delete_item_unchecked(item_id, *replace_with_gap, true)
                    .is_empty()
            }),
            Self::Split { item_id, time } => with_sync_check(stack, baseline, false, |stack| {
                stack.split_item_at_time_unchecked(item_id, *time)
            }),
            Self::Insert {
                track_id,
                time,
                item,
                overlap,
                insert,
                synced_audio,
            } => {
                let result = with_sync_check(stack, baseline, None, |stack| {
                    stack.insert_item_at_time_by_id_unchecked(
                        track_id,
                        *time,
                        *item.clone(),
                        *overlap,
                        *insert,
                        audio(synced_audio),
                        None,
                    )
                })
                .ok_or("the timeline engine refused the insertion")?;
                return Ok(match result {
                    InsertItemAtTimeResult::ItemId(id) => vec![id],
                    InsertItemAtTimeResult::Synced(column) => {
                        std::iter::once(column.primary_clip_id)
                            .chain(column.audio_clips.into_iter().map(|(id, _)| id))
                            .chain(column.synced_video_clip_id)
                            .collect()
                    }
                });
            }
            Self::Move {
                item_id,
                track_id,
                time,
                replace_with_gap,
                overlap,
                insert,
            } => with_sync_check(stack, baseline, false, |stack| {
                stack.move_item_at_time_with_trim(
                    item_id,
                    track_id,
                    *time,
                    *replace_with_gap,
                    *insert,
                    *overlap,
                    move_trim,
                )
            }),
            Self::Replace {
                item_id,
                item,
                synced_audio,
            } => stack.replace_item(item_id, *item.clone(), audio(synced_audio)),
            Self::Resize {
                item_id,
                start,
                duration,
                overlap,
                clamp_to_media,
            } => stack.resize_item(item_id, *start, *duration, *overlap, *clamp_to_media),
            Self::Trim {
                item_id,
                source_start,
                duration,
                from_start,
                push_following,
                with_sync_clips,
                clamp_to_media,
            } => with_sync_check(stack, baseline, false, |stack| {
                stack.modify_item_staged(
                    item_id,
                    *source_start,
                    *duration,
                    *clamp_to_media,
                    *from_start,
                    *push_following,
                    *with_sync_clips,
                )
            }),
            Self::Slip {
                item_id,
                source_start,
                with_sync_clips,
            } => {
                if !matches!(stack.get_item(item_id), Some((_, _, Item::Clip(_)))) {
                    return Err(format!("no media clip {item_id:?}"));
                }
                stack.slip_item(item_id, *source_start, *with_sync_clips);
                true
            }
            Self::SetItemSpeed {
                item_id,
                speed,
                preserve_pitch,
                with_sync_clips,
            } => {
                stack
                    .set_item_speed(item_id, *speed, *preserve_pitch, *with_sync_clips)
                    .map_err(|error| error.to_string())?
                    > 0
            }
            Self::SetItemEnabled {
                item_id,
                enabled,
                with_sync_clips,
            } => stack.set_item_enabled(item_id, *enabled, *with_sync_clips) > 0,
            Self::SetItemEffects { item_id, effects } => {
                let Some((track, item, Item::Clip(_) | Item::Composite(_))) =
                    stack.get_item(item_id)
                else {
                    return Err(format!("no item with effects {item_id:?}"));
                };
                stack.children[track].items[item].set_effects(effects.clone());
                true
            }
            Self::SetTrackEffects { track_id, effects } => {
                track_mut(stack, track_id)?.effects.clone_from(effects);
                true
            }
            Self::SetTrackEnabled { track_id, enabled } => {
                track_mut(stack, track_id)?.enabled = *enabled;
                true
            }
            Self::AddTrack { track, index } => stack.add_track_at(*track.clone(), *index),
            Self::DeleteTrack { track_id } => stack.delete_track(track_id).is_some(),
            Self::RenameTrack { track_id, name } => stack.rename_track(track_id, name.clone()),
            Self::ReorderTrack { track_id, index } => stack.reorder_track(track_id, *index),
            Self::SyncItems { item_ids } => stack.sync_item(item_ids).is_some(),
            Self::UnsyncItems { item_ids } => stack.unsync_item(item_ids) > 0,
            Self::GroupItems { item_ids } => stack.group_item(item_ids).is_some(),
            Self::UngroupItems { item_ids } => stack.ungroup_item(item_ids) > 0,
            Self::SetTimelineEffects { .. }
            | Self::EditCompositeItem { .. }
            | Self::Paste { .. } => {
                return Err("this operation requires the timeline's editing context".into())
            }
        };
        applied
            .then(Vec::new)
            .ok_or_else(|| "the timeline engine refused the operation".into())
    }
}

fn with_sync_check<R>(
    stack: &mut Stack,
    baseline: Option<&Stack>,
    refused: R,
    edit: impl FnOnce(&mut Stack) -> R,
) -> R {
    match baseline {
        Some(baseline) => stack
            .edit_staged_with_sync(baseline, edit)
            .unwrap_or(refused),
        None => stack.keeping_sync_columns(refused, edit),
    }
}

fn track_mut<'a>(stack: &'a mut Stack, id: &str) -> Result<&'a mut Track, String> {
    let (index, _) = stack
        .get_track_by_id(id)
        .ok_or_else(|| format!("no track {id:?}"))?;
    Ok(&mut stack.children[index])
}

fn audio(items: &[Item]) -> Option<Vec<Item>> {
    (!items.is_empty()).then(|| items.to_vec())
}

impl EditCommand {
    pub(super) fn apply(
        &self,
        timeline: &mut Timeline,
        baseline: &Timeline,
        move_trim: Option<MoveTrim>,
    ) -> Result<Vec<String>, String> {
        self.action.validate()?;
        if self.composition_path.is_empty() {
            match &self.action {
                EditAction::SetTimelineEffects { effects } => {
                    timeline.tracks.effects.clone_from(effects);
                    return Ok(Vec::new());
                }
                EditAction::Paste { time, clipboard } => {
                    let ids = timeline.paste_items(clipboard, *time);
                    return (!ids.is_empty())
                        .then_some(ids)
                        .ok_or_else(|| "nothing could be pasted".into());
                }
                _ => {}
            }
        }
        if let EditAction::EditCompositeItem { item_id, edit } = &self.action {
            let actual_path = timeline.tracks.composite_path(item_id);
            if actual_path.as_ref() != Some(&self.composition_path) {
                return Err(format!("no item {item_id:?} in the given composite"));
            }
            return timeline
                .edit_composite_item(item_id, edit)
                .map(|()| Vec::new())
                .map_err(|error| error.to_string());
        }
        let Some(composite_id) = self.composition_path.last() else {
            return self.action.apply_to_stack(
                &mut timeline.tracks,
                Some(&baseline.tracks),
                move_trim,
            );
        };
        let expected = &self.composition_path[..self.composition_path.len() - 1];
        if !timeline
            .tracks
            .composite_path(composite_id)
            .is_some_and(|path| path == expected)
        {
            return Err(format!("no composite at path {:?}", self.composition_path));
        }
        timeline
            .tracks
            .with_composite_mut(composite_id, |inner| {
                self.action.apply_to_stack(inner, None, move_trim)
            })
            .ok_or_else(|| format!("no composite {composite_id:?}"))?
    }

    /// Check the whole selected slot, including gaps that can compare equal
    /// to empty space. A split-mode clip edit can retry with a validated
    /// fragment as its target.
    pub(super) fn check_direct(
        &self,
        before: &Timeline,
        policy: &EditPolicy,
        violations: &mut Vec<EditViolation>,
    ) {
        use super::{
            locate_scope,
            policy::{Site, Span},
        };
        let item_id = match &self.action {
            EditAction::Delete { item_id, .. }
            | EditAction::Move { item_id, .. }
            | EditAction::Replace { item_id, .. } => item_id,
            _ => return,
        };
        let Some((tracks, ancestors)) =
            locate_scope(&before.tracks.children, &self.composition_path)
        else {
            return;
        };
        for track in tracks {
            let Some((index, item)) = track.get_item_by_id(item_id) else {
                continue;
            };
            let start = track.start_time_of_item(index);
            let changed = match item {
                Item::Transition(t) => super::changes::transition_span(t, start),
                _ => Span::new(start, start + item.duration()),
            };
            policy.check(
                Site {
                    ancestors: &ancestors,
                    track_id: super::track_id(track),
                    item_id: Some(item_id),
                },
                Some(changed),
                EditCause::Direct,
                violations,
            );
        }
    }
}
