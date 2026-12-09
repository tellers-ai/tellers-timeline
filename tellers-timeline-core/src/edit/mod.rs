//! Authoritative edits of a shared timeline.
//!
//! A host resolves an agent's policy and sends commands to [`TimelineEditor`].
//! The committed document is read-only through this API. Every command, including
//! future ones, is checked against its complete staged changes before commit.
//! Hosts using a persistent store must also compare both revisions atomically
//! when installing the result in that store.

mod changes;
mod command;
mod insert;
mod moves;
mod policy;
mod ripple;
mod source;

use serde::{Deserialize, Serialize};

use crate::{
    metadata::timeline_id, stack_methods::MoveTrim, Item, MetadataExt, Seconds, Timeline, Track,
};

use self::policy::{Ancestor, Site, Span};
pub use command::{EditAction, EditCommand};
pub use policy::{
    EditCause, EditPolicy, EditRegion, EditRule, EditRuleKind, EditViolation, RippleMode,
};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditRevision {
    pub timeline: u64,
    pub policy: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EditSplit {
    pub composition_path: Vec<String>,
    pub track_id: String,
    pub original_id: String,
    pub left_id: String,
    pub right_id: String,
    pub time: Seconds,
}

/// A half-open protected span in the selected composition's clock.
/// A span without an item ID addresses empty space on the track.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EditLockRange {
    pub track_id: String,
    pub item_id: Option<String>,
    pub start_seconds: Seconds,
    pub end_seconds: Option<Seconds>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EditPlacementTrim {
    pub command_index: usize,
    pub item_id: String,
    pub requested_range_seconds: [Seconds; 2],
    pub retained_range_seconds: [Seconds; 2],
}

pub type EditInsertion = EditPlacementTrim;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EditOutcome {
    pub revision: EditRevision,
    pub splits: Vec<EditSplit>,
    pub inserted_ids: Vec<String>,
    pub trimmed_insertions: Vec<EditInsertion>,
    pub trimmed_moves: Vec<EditPlacementTrim>,
}

#[derive(Debug, Clone, PartialEq, Serialize, thiserror::Error)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum EditError {
    #[error("stale edit revision: expected {expected:?}, current {actual:?}")]
    StaleRevision {
        expected: EditRevision,
        actual: EditRevision,
    },
    #[error("invalid edit rule {rule_id:?}: {detail}")]
    InvalidPolicy { rule_id: String, detail: String },
    #[error("edit command {command_index} refused: {detail}")]
    InvalidEdit {
        command_index: usize,
        detail: String,
    },
    #[error("edit command {command_index} blocked by {rules}", rules = blocked_rules(.violations))]
    EditPolicyViolation {
        command_index: usize,
        violations: Vec<EditViolation>,
    },
    #[error("edit revision exhausted")]
    RevisionExhausted,
    #[error("timeline change blocked by {rules}", rules = blocked_rules(.violations))]
    ChangePolicyViolation { violations: Vec<EditViolation> },
}

fn blocked_rules(violations: &[EditViolation]) -> String {
    let mut names = Vec::new();
    for violation in violations {
        let name = violation.rule_name.as_deref().unwrap_or(&violation.rule_id);
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names.join(", ")
}

/// Check a change made outside [`TimelineEditor`], such as a host's own patch
/// engine, against `policy`. Every difference between `before` and `after`
/// counts as a direct write, so this never splits or bounds a ripple: a
/// ripple that moves protected material is reported as a violation. The
/// policy's regions must resolve in `before`.
pub fn check_change(
    before: &Timeline,
    after: &Timeline,
    policy: &EditPolicy,
) -> Result<(), EditError> {
    policy.validate(before)?;
    if policy.rules.is_empty() || before == after {
        return Ok(());
    }
    let mut violations = Vec::new();
    changes::check(before, after, policy, None, &[], &mut violations);
    if violations.is_empty() {
        Ok(())
    } else {
        Err(EditError::ChangePolicyViolation { violations })
    }
}

/// Owns the editable timeline and its revisions. Keep this at the host's
/// mutation boundary and supply an effective policy from trusted host state.
pub struct TimelineEditor {
    timeline: Timeline,
    revision: EditRevision,
}

impl TimelineEditor {
    pub fn new(timeline: Timeline) -> Self {
        Self::at_revision(timeline, EditRevision::default())
    }

    pub fn at_revision(timeline: Timeline, revision: EditRevision) -> Self {
        Self { timeline, revision }
    }

    pub fn timeline(&self) -> &Timeline {
        &self.timeline
    }

    pub fn revision(&self) -> EditRevision {
        self.revision
    }

    pub fn advance_policy_revision(&mut self) -> Result<EditRevision, EditError> {
        self.revision.policy = self
            .revision
            .policy
            .checked_add(1)
            .ok_or(EditError::RevisionExhausted)?;
        Ok(self.revision)
    }

    /// Preview protected spans for track space and existing items in a scope.
    /// The host supplies its validated policy. An open span has no end time.
    pub fn locked_ranges(
        &self,
        policy: &EditPolicy,
        composition_path: &[String],
    ) -> Result<Vec<EditLockRange>, EditError> {
        let (tracks, ancestors) = locate_scope(&self.timeline.tracks.children, composition_path)
            .ok_or_else(|| EditError::InvalidEdit {
                command_index: 0,
                detail: format!("no composition at {composition_path:?}"),
            })?;
        let mut ranges = Vec::new();
        if policy.rules.is_empty() {
            return Ok(ranges);
        }
        for track in tracks {
            let Some(id) = track_id(track) else { continue };
            let mut add_ranges = |item: Option<&Item>, span: Span| {
                ranges.extend(
                    policy
                        .locked_spans(site(&ancestors, track, item), span)
                        .into_iter()
                        .map(|span| EditLockRange {
                            track_id: id.to_owned(),
                            item_id: item.and_then(item_id).map(str::to_owned),
                            start_seconds: span.start,
                            end_seconds: span.end.is_finite().then_some(span.end),
                        }),
                );
            };
            add_ranges(None, Span::new(0.0, Seconds::INFINITY));
            for placed in changes::placements(track).filter(|p| item_id(p.item).is_some()) {
                let span = match placed.item {
                    Item::Transition(transition) => {
                        changes::transition_span(transition, placed.span.start)
                    }
                    _ => placed.span,
                };
                if span.end > span.start + policy::EPS {
                    add_ranges(Some(placed.item), span);
                }
            }
        }
        Ok(ranges)
    }

    /// Validate each operation on the preceding staged result. A failure
    /// discards the entire batch. Successful no-ops keep the same revision.
    pub fn apply(
        &mut self,
        expected: EditRevision,
        policy: &EditPolicy,
        commands: &[EditCommand],
    ) -> Result<EditOutcome, EditError> {
        if self.revision != expected {
            return Err(EditError::StaleRevision {
                expected,
                actual: self.revision,
            });
        }
        policy.validate(&self.timeline)?;
        if let [command] = commands {
            if let Some(result) = self.try_isolated_clip_edit(policy, command) {
                return result;
            }
        }
        let mut staged = None;
        let mut all_splits = Vec::new();
        let mut inserted_ids = Vec::new();
        let mut trimmed_insertions = Vec::new();
        let mut trimmed_moves = Vec::new();
        for (command_index, command) in commands.iter().enumerate() {
            let before = staged.as_ref().unwrap_or(&self.timeline);
            let insertion = insert::prepare(before, policy, command).map_err(|violations| {
                EditError::EditPolicyViolation {
                    command_index,
                    violations,
                }
            })?;
            let command = insertion
                .as_ref()
                .map_or(command, |trimmed| &trimmed.command);
            let (pre_split, splits) = stage_landing_boundaries(
                before,
                policy,
                &command.composition_path,
                insert::override_landing(before, policy, command),
                command_index,
            )?;
            all_splits.extend(splits);
            let result = stage_edit(
                pre_split.as_ref().unwrap_or(before),
                policy,
                command,
                command_index,
            )?;
            let primary_trim = insertion.and_then(|insertion| insertion.trim);
            let trim = match (primary_trim, result.insertion_trim) {
                (Some((requested, _)), Some((_, retained))) => Some((requested, retained)),
                (primary, linked) => primary.or(linked),
            };
            if let (Some((requested, retained)), Some(item_id)) = (trim, result.inserted.first()) {
                trimmed_insertions.push(EditInsertion {
                    command_index,
                    item_id: item_id.clone(),
                    requested_range_seconds: [requested.start, requested.end],
                    retained_range_seconds: [retained.start, retained.end],
                });
            }
            staged = Some(result.timeline);
            all_splits.extend(result.splits);
            inserted_ids.extend(result.inserted);
            trimmed_moves.extend(result.trimmed_move);
        }
        if let Some(staged) = staged.filter(|staged| *staged != self.timeline) {
            self.revision.timeline = self
                .revision
                .timeline
                .checked_add(1)
                .ok_or(EditError::RevisionExhausted)?;
            self.timeline = staged;
        }
        Ok(EditOutcome {
            revision: self.revision,
            splits: all_splits,
            inserted_ids,
            trimmed_insertions,
            trimmed_moves,
        })
    }

    /// Two frequent playback-only writes can be staged at the clip level
    /// when the clip has no transition, partner write, or track dependency.
    /// Other commands and dependent clips always use the full staged check.
    fn try_isolated_clip_edit(
        &mut self,
        policy: &EditPolicy,
        command: &EditCommand,
    ) -> Option<Result<EditOutcome, EditError>> {
        if !command.composition_path.is_empty() {
            return None;
        }
        let target = match &command.action {
            EditAction::SetItemEffects { item_id, .. }
            | EditAction::SetItemEnabled {
                item_id,
                with_sync_clips: false,
                ..
            } => item_id,
            _ => return None,
        };
        let tracks = &self.timeline.tracks.children;
        let (track_index, item_index, placed) =
            tracks.iter().enumerate().find_map(|(index, track)| {
                changes::placements(track)
                    .enumerate()
                    .find(|(_, p)| item_id(p.item) == Some(target.as_str()))
                    .map(|(item, placed)| (index, item, placed))
            })?;
        let Item::Clip(clip) = placed.item else {
            return None;
        };
        if !placed.span.start.is_finite() || !placed.span.end.is_finite() {
            return Some(Err(EditError::InvalidEdit {
                command_index: 0,
                detail: "the edited clip needs finite timeline times".into(),
            }));
        }
        let track = &tracks[track_index];
        if track.items.iter().any(Item::is_transition)
            || crate::track_refs::track_references(tracks)
                .iter()
                .any(|reference| {
                    reference.enabled
                        && reference.track_index != track_index
                        && (track_id(track) == Some(reference.track.as_str())
                            || track.name.as_deref() == Some(reference.track.as_str()))
                })
        {
            return None;
        }
        let changed = match &command.action {
            EditAction::SetItemEffects { effects, .. } => *effects != clip.effects,
            EditAction::SetItemEnabled { enabled, .. } => *enabled != clip.enabled,
            _ => unreachable!("only isolated clip edits reach this branch"),
        };
        if changed {
            let mut violations = Vec::new();
            policy.check(
                site(&[], track, Some(placed.item)),
                Some(placed.span),
                EditCause::Direct,
                &mut violations,
            );
            if !violations.is_empty() {
                if policy.ripple_mode == RippleMode::SplitAtBoundary {
                    // The transaction can retry against the writable fragment.
                    return None;
                }
                return Some(Err(EditError::EditPolicyViolation {
                    command_index: 0,
                    violations,
                }));
            }
            let Some(revision) = self.revision.timeline.checked_add(1) else {
                return Some(Err(EditError::RevisionExhausted));
            };
            let item = &mut self.timeline.tracks.children[track_index].items[item_index];
            match &command.action {
                EditAction::SetItemEffects { effects, .. } => item.set_effects(effects.clone()),
                EditAction::SetItemEnabled { enabled, .. } => item.set_enabled(*enabled),
                _ => unreachable!("only isolated clip edits reach this branch"),
            }
            self.revision.timeline = revision;
        }
        Some(Ok(EditOutcome {
            revision: self.revision,
            splits: Vec::new(),
            inserted_ids: Vec::new(),
            trimmed_insertions: Vec::new(),
            trimmed_moves: Vec::new(),
        }))
    }
}

struct StagedEdit {
    timeline: Timeline,
    splits: Vec<EditSplit>,
    inserted: Vec<String>,
    insertion_trim: Option<(Span, Span)>,
    trimmed_move: Option<EditPlacementTrim>,
}

enum PlacementAttempt {
    Requested,
    MoveRetry(MoveTrim),
    InsertRetry,
}

fn stage_edit(
    before: &Timeline,
    policy: &EditPolicy,
    command: &EditCommand,
    command_index: usize,
) -> Result<StagedEdit, EditError> {
    let result = stage_as_requested(
        before,
        policy,
        command,
        command_index,
        PlacementAttempt::Requested,
    );
    if matches!(result, Err(EditError::EditPolicyViolation { .. }))
        && policy.ripple_mode == RippleMode::SplitAtBoundary
    {
        if let Some(plan) = source::prepare(before, policy, command) {
            let retried = stage_split_source_edit(before, policy, command, command_index, plan);
            if !matches!(retried, Err(EditError::InvalidEdit { .. })) {
                return retried;
            }
        }
    }
    result
}

fn stage_as_requested(
    before: &Timeline,
    policy: &EditPolicy,
    command: &EditCommand,
    command_index: usize,
    attempt: PlacementAttempt,
) -> Result<StagedEdit, EditError> {
    let move_trim = match attempt {
        PlacementAttempt::MoveRetry(trim) => Some(trim),
        _ => None,
    };
    let invalid_clock = || EditError::InvalidEdit {
        command_index,
        detail: "timeline scopes need finite durations and placements".into(),
    };
    if changes::finite_clock(&before.tracks.children).is_none() {
        return Err(invalid_clock());
    }
    let mut violations = Vec::new();
    command.check_direct(before, policy, &mut violations);
    if !violations.is_empty() {
        return Err(EditError::EditPolicyViolation {
            command_index,
            violations,
        });
    }
    let mut timeline = before.clone();
    let inserted = command
        .apply(&mut timeline, before, move_trim)
        .map_err(|detail| EditError::InvalidEdit {
            command_index,
            detail,
        })?;
    if changes::finite_clock(&timeline.tracks.children).is_none() {
        return Err(invalid_clock());
    }
    let mut splits = changes::finish_split(before, &mut timeline, policy, command, &mut violations);
    if violations.is_empty() && !changes::split_ids_are_unique(&timeline, &splits) {
        return Err(EditError::InvalidEdit {
            command_index,
            detail: "split fragments must have unique clip IDs".into(),
        });
    }
    if !policy.rules.is_empty() && violations.is_empty() {
        // A clipped move ripples from where it lands, which can be later
        // than the drop time when the protected boundary trims its head.
        let resolved = move_trim.map(|trim| {
            let mut command = command.clone();
            if let EditAction::Move { time, .. } = &mut command.action {
                *time = trim.start;
            }
            command
        });
        let checked = resolved.as_ref().unwrap_or(command);
        changes::check(before, &timeline, policy, Some(checked), &splits, &mut violations);
        if policy.ripple_mode == RippleMode::SplitAtBoundary && !violations.is_empty() {
            if matches!(attempt, PlacementAttempt::Requested) {
                if let Some(plan) = moves::prepare(before, &timeline, policy, command) {
                    if let Some(retried) =
                        stage_trimmed_move(before, policy, command, command_index, plan)
                    {
                        return Ok(retried);
                    }
                }
                if let Some(plan) =
                    insert::prepare_linked(before, &timeline, policy, command, &inserted)
                {
                    if let Some(retried) =
                        stage_linked_insertion(before, policy, command_index, plan)
                    {
                        return Ok(retried);
                    }
                }
            }
            if let Some(boundary_splits) = ripple::bound(
                before,
                &mut timeline,
                policy,
                checked,
                &inserted,
                &violations,
            ) {
                let mut bounded_violations = Vec::new();
                changes::check(
                    before,
                    &timeline,
                    policy,
                    Some(checked),
                    &boundary_splits,
                    &mut bounded_violations,
                );
                if bounded_violations.is_empty() {
                    splits = boundary_splits;
                    violations.clear();
                }
            }
        }
    }
    if !violations.is_empty() {
        return Err(EditError::EditPolicyViolation {
            command_index,
            violations,
        });
    }
    Ok(StagedEdit {
        timeline,
        splits,
        inserted,
        insertion_trim: None,
        trimmed_move: None,
    })
}

fn stage_split_source_edit(
    before: &Timeline,
    policy: &EditPolicy,
    command: &EditCommand,
    command_index: usize,
    plan: source::SourceEdit<'_>,
) -> Result<StagedEdit, EditError> {
    let mut command = command.clone();
    let invalid_fragment = || EditError::InvalidEdit {
        command_index,
        detail: "the edit could not be applied to a writable fragment".into(),
    };
    let mut item_id = command
        .action
        .target()
        .ok_or_else(invalid_fragment)?
        .to_owned();
    let mut prepared = None;
    let mut splits = Vec::new();
    for (cut, keep_right) in plan.cuts() {
        let split = EditCommand {
            composition_path: command.composition_path.clone(),
            action: EditAction::Split {
                item_id: item_id.clone(),
                time: cut,
            },
        };
        let base = prepared.as_ref().unwrap_or(before);
        let result = stage_as_requested(
            base,
            policy,
            &split,
            command_index,
            PlacementAttempt::Requested,
        )?;
        let fragment = result
            .splits
            .iter()
            .find(|split| split.original_id == item_id)
            .ok_or_else(invalid_fragment)?;
        item_id = if keep_right {
            fragment.right_id.clone()
        } else {
            fragment.left_id.clone()
        };
        splits.extend(result.splits);
        prepared = Some(result.timeline);
    }
    let base = prepared.as_ref().unwrap_or(before);
    let (tracks, _) = locate_scope(&base.tracks.children, &command.composition_path)
        .ok_or_else(invalid_fragment)?;
    let (_, fragment) = changes::find_placed(tracks, &item_id).ok_or_else(invalid_fragment)?;
    let Item::Clip(clip) = fragment.item else {
        return Err(invalid_fragment());
    };
    if !fragment.span.same_range(plan.retained) {
        return Err(invalid_fragment());
    }
    plan.retarget(&mut command.action, item_id, clip)
        .ok_or_else(invalid_fragment)?;
    let mut result = stage_as_requested(
        base,
        policy,
        &command,
        command_index,
        PlacementAttempt::Requested,
    )?;
    if &result.timeline == base {
        return Err(invalid_fragment());
    }
    splits.append(&mut result.splits);
    result.splits = splits;
    Ok(result)
}

fn stage_trimmed_move(
    before: &Timeline,
    policy: &EditPolicy,
    command: &EditCommand,
    command_index: usize,
    plan: moves::BoundaryMove,
) -> Option<StagedEdit> {
    let (prepared, mut splits) = stage_landing_boundaries(
        before,
        policy,
        &command.composition_path,
        plan.landings(),
        command_index,
    )
    .ok()?;
    if prepared.is_none() && !plan.is_trimmed() {
        return None;
    }
    let base = prepared.as_ref().unwrap_or(before);
    let mut result = stage_as_requested(
        base,
        policy,
        command,
        command_index,
        PlacementAttempt::MoveRetry(plan.trim()),
    )
    .ok()?;
    if !plan.matches(&result.timeline, &command.composition_path) {
        return None;
    }
    splits.append(&mut result.splits);
    result.splits = splits;
    result.trimmed_move = plan.is_trimmed().then(|| plan.outcome(command_index));
    Some(result)
}

fn stage_linked_insertion(
    before: &Timeline,
    policy: &EditPolicy,
    command_index: usize,
    plan: insert::LinkedInsertion,
) -> Option<StagedEdit> {
    let command = &plan.insertion.command;
    let override_existing = matches!(
        command.action,
        EditAction::Insert {
            overlap: crate::OverlapPolicy::Override,
            ..
        }
    );
    let (prepared, mut splits) = stage_landing_boundaries(
        before,
        policy,
        &command.composition_path,
        plan.tracks
            .iter()
            .filter(|_| override_existing)
            .map(|id| (id.as_str(), plan.retained)),
        command_index,
    )
    .ok()?;
    if prepared.is_none() && plan.insertion.trim.is_none() {
        return None;
    }
    let base = prepared.as_ref().unwrap_or(before);
    let mut result = stage_as_requested(
        base,
        policy,
        command,
        command_index,
        PlacementAttempt::InsertRetry,
    )
    .ok()?;
    if !plan.matches(&result.timeline, &result.inserted) {
        return None;
    }
    splits.append(&mut result.splits);
    result.splits = splits;
    result.insertion_trim = plan.insertion.trim;
    Some(result)
}

fn stage_landing_boundaries<'a>(
    before: &Timeline,
    policy: &EditPolicy,
    path: &[String],
    landings: impl IntoIterator<Item = (&'a str, Span)>,
    command_index: usize,
) -> Result<(Option<Timeline>, Vec<EditSplit>), EditError> {
    let mut prepared = None;
    let mut splits = Vec::new();
    for (track_id, range) in landings {
        let cuts = insert::landing_cuts(
            prepared.as_ref().unwrap_or(before),
            policy,
            path,
            track_id,
            range,
        );
        for time in cuts {
            let base = prepared.as_ref().unwrap_or(before);
            if let Some(split) = insert::split_at(base, policy, path, track_id, time) {
                let result = stage_as_requested(
                    base,
                    policy,
                    &split,
                    command_index,
                    PlacementAttempt::Requested,
                )?;
                splits.extend(result.splits);
                prepared = Some(result.timeline);
            }
        }
    }
    Ok((prepared, splits))
}

fn item_id(item: &Item) -> Option<&str> {
    timeline_id(item.get_metadata())
}

fn track_id(track: &Track) -> Option<&str> {
    timeline_id(&track.metadata)
}

fn locate_scope<'a>(
    mut tracks: &'a [Track],
    path: &[String],
) -> Option<(&'a [Track], Vec<Ancestor<'a>>)> {
    let mut ancestors = Vec::with_capacity(path.len());
    for expected in path {
        let (track, start, id, composite) = tracks.iter().find_map(|track| {
            let mut start = 0.0;
            track.items.iter().find_map(|item| {
                let at = start;
                start += item.duration().max(0.0);
                let id = item_id(item)?;
                match item {
                    Item::Composite(composite) if id == expected => {
                        Some((track, at, id, composite))
                    }
                    _ => None,
                }
            })
        })?;
        ancestors.push(Ancestor {
            composite_id: id,
            track_id: track_id(track),
            placement: Span::new(start, start + composite.duration()),
            source_start: composite.source_start(),
        });
        tracks = &composite.children;
    }
    Some((tracks, ancestors))
}

fn locate_scope_mut<'a>(tracks: &'a mut [Track], path: &[String]) -> Option<&'a mut [Track]> {
    let Some((id, rest)) = path.split_first() else {
        return Some(tracks);
    };
    let composite = tracks
        .iter_mut()
        .flat_map(|track| &mut track.items)
        .find_map(|item| {
            if item_id(item) == Some(id.as_str()) {
                if let Item::Composite(composite) = item {
                    return Some(composite);
                }
            }
            None
        })?;
    locate_scope_mut(&mut composite.children, rest)
}

fn site<'a>(ancestors: &'a [Ancestor<'a>], track: &'a Track, item: Option<&'a Item>) -> Site<'a> {
    Site {
        ancestors,
        track_id: track_id(track),
        item_id: item.and_then(item_id),
    }
}

/// A placement over existing material also needs permission for those items.
/// Only item selectors can give an occupant a different window from its track.
fn occupied_sites<'a>(
    ancestors: &'a [Ancestor<'a>],
    track: &'a Track,
    range: Span,
) -> impl Iterator<Item = (Site<'a>, Span)> {
    changes::placements(track)
        .take_while(move |placed| placed.span.start < range.end)
        .filter_map(move |placed| {
            Some((
                site(ancestors, track, Some(placed.item)),
                placed.span.intersect(range)?,
            ))
        })
}
