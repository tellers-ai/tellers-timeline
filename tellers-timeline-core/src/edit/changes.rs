//! Compare the actual writes of a staged operation. The time sweep compares
//! contributions at the same instant, so a head trim can keep the protected
//! part of a clip even though its item range changed.

use std::collections::HashMap;

use crate::{
    item_link_group_id, metadata::write_id_to_metadata, Animatable, Clip, Gap, IdMetadataExt, Item,
    Seconds, Timeline, Track, TrackKind, Transition,
};

use super::{
    item_id, locate_scope, locate_scope_mut,
    policy::{Ancestor, Site, Span, EPS},
    site, track_id, EditAction, EditCause, EditCommand, EditPolicy, EditSplit, EditViolation,
};

#[derive(Clone, Copy)]
pub(super) struct Placed<'a> {
    pub item: &'a Item,
    pub span: Span,
}

pub(super) fn placements(track: &Track) -> impl Iterator<Item = Placed<'_>> {
    let mut time = 0.0;
    track.items.iter().map(move |item| {
        let start = time;
        time += item.duration().max(0.0);
        Placed {
            item,
            span: Span::new(start, time),
        }
    })
}

pub(super) fn find_placed<'a>(tracks: &'a [Track], id: &str) -> Option<(&'a Track, Placed<'a>)> {
    tracks.iter().find_map(|track| {
        placements(track)
            .find(|placed| item_id(placed.item) == Some(id))
            .map(|placed| (track, placed))
    })
}

// A sweep needs every scope's end to be finite, including hidden contents.
pub(super) fn finite_clock(tracks: &[Track]) -> Option<Seconds> {
    let mut longest: Seconds = 0.0;
    for track in tracks {
        let mut end: Seconds = 0.0;
        for item in &track.items {
            let duration = match item {
                Item::Composite(composite) => {
                    let extent = finite_clock(&composite.children)?;
                    if !composite.source_start().is_finite() {
                        return None;
                    }
                    composite
                        .source_range
                        .as_ref()
                        .map_or(extent, |range| range.get_duration())
                }
                Item::Transition(transition) => {
                    if !transition.in_offset_seconds().is_finite()
                        || !(end + transition.out_offset_seconds()).is_finite()
                    {
                        return None;
                    }
                    0.0
                }
                _ => item.duration(),
            };
            if !duration.is_finite() {
                return None;
            }
            end += duration.max(0.0);
        }
        if !end.is_finite() {
            return None;
        }
        longest = longest.max(end);
    }
    Some(longest)
}

pub(super) fn transition_span(transition: &Transition, cut: Seconds) -> Span {
    let start = (cut - transition.in_offset_seconds().max(0.0)).max(0.0);
    let end = cut + transition.out_offset_seconds().max(0.0);
    Span::new(start, end.max(start + 2.0 * EPS))
}

pub(super) fn plain_gap(gap: &Gap) -> bool {
    gap.name.is_none()
        && gap.effects.is_empty()
        && gap.markers.is_empty()
        && gap.metadata.as_object().is_none_or(|meta| {
            meta.iter().all(|(key, value)| {
                key == "tellers.ai"
                    && value
                        .as_object()
                        .is_some_and(|ai| ai.keys().all(|key| key == "timeline_id"))
            })
        })
}

fn blank(item: Option<Placed<'_>>) -> bool {
    item.is_none_or(|placed| matches!(placed.item, Item::Gap(gap) if plain_gap(gap)))
}

/// A split or head/tail trim may use a different local effect clock. Only
/// recognize effects whose mapping through that change is known.
fn stable_trim_mapping(clip: &Clip) -> bool {
    if clip.is_generator_clip() {
        return false;
    }
    clip.effects.iter().all(|effect| {
        effect.enabled == Some(false)
            || (crate::is_time_warp(effect)
                && clip
                    .get_speed()
                    .is_some_and(|speed| matches!(speed.speed, Animatable::Value(_))))
            || frame_local_effect(effect)
    })
}

fn frame_local_effect(effect: &crate::Effect) -> bool {
    use crate::ParameterKind;
    let Some(tellers) = crate::TellersEffect::from_effect(effect) else {
        return false;
    };
    if !effect.other.is_empty()
        || !matches!(
            tellers.effect_name.as_str(),
            "Blur"
                | "Pixelate"
                | "Adjustment"
                | "ColorMatrix"
                | "ChromaKey"
                | "Transform"
                | "Volume"
                | "Pan"
        )
    {
        return false;
    }
    let Some(spec) = tellers.spec() else {
        return false;
    };
    tellers.parameters.iter().all(|(name, value)| {
        if matches!(name.as_str(), "fadeIn" | "fadeOut") {
            return value.as_f64() == Some(0.0);
        }
        match spec.parameter(name).map(|param| param.kind) {
            Some(ParameterKind::Animatable) => value.is_number(),
            Some(ParameterKind::Bool) => value.is_boolean(),
            Some(ParameterKind::Color | ParameterKind::String | ParameterKind::Choice(_)) => {
                value.is_string()
            }
            // Tracking recipes, animation, and other compound parameters
            // need their own mapping before the clip clock can change.
            _ => false,
        }
    })
}

fn equivalent_at(a: Option<Placed<'_>>, b: Option<Placed<'_>>, span: Span, split: bool) -> bool {
    if blank(a) && blank(b) {
        return true;
    }
    let (Some(a), Some(b)) = (a, b) else {
        return false;
    };
    let same_start = (a.span.start - b.span.start).abs() <= EPS;
    if same_start && a.item == b.item {
        return true;
    }
    match (a.item, b.item) {
        (Item::Clip(old), Item::Clip(new)) => {
            let same_metadata =
                old.metadata == new.metadata || (split && split_metadata_eq(old, new));
            let same_duration =
                (old.source_range.get_duration() - new.source_range.get_duration()).abs() <= EPS;
            same_metadata
                && old.otio_schema == new.otio_schema
                && old.enabled == new.enabled
                && old.name == new.name
                && old.effects == new.effects
                && old.markers == new.markers
                && old.active_media_reference_key == new.active_media_reference_key
                && old.media_references == new.media_references
                && (same_start && same_duration || stable_trim_mapping(old))
                && (same_start || !same_duration || split)
                && [span.start, span.end].into_iter().all(|time| {
                    (old.source_time_at(time - a.span.start)
                        - new.source_time_at(time - b.span.start))
                    .abs()
                        <= EPS
                })
        }
        (Item::Composite(old), Item::Composite(new)) => {
            same_start
                && (a.span.end - b.span.end).abs() <= EPS
                && composite_properties_equal(old, new)
        }
        _ => false,
    }
}

fn split_metadata_eq(old: &Clip, new: &Clip) -> bool {
    let mut metadata = new.metadata.clone();
    write_id_to_metadata(
        &mut metadata,
        crate::metadata::timeline_id(&old.metadata).map(str::to_owned),
    );
    if old.sync_clips_id().is_some() && new.sync_clips_id().is_some() {
        if let Some(value) = old.metadata.pointer("/Resolve_OTIO/Link Group ID") {
            if let Some(destination) = metadata.pointer_mut("/Resolve_OTIO/Link Group ID") {
                *destination = value.clone();
            }
        }
    }
    metadata == old.metadata
}

fn composite_properties_equal(a: &crate::CompositeStack, b: &crate::CompositeStack) -> bool {
    a.otio_schema == b.otio_schema
        && a.enabled == b.enabled
        && a.name == b.name
        && a.metadata == b.metadata
        && a.effects == b.effects
        && a.markers == b.markers
        && a.source_start() == b.source_start()
}

struct Check<'a> {
    policy: &'a EditPolicy,
    /// None for a change made outside the editor: every write is direct.
    command: Option<&'a EditCommand>,
    splits: &'a [EditSplit],
    violations: &'a mut Vec<EditViolation>,
}

pub(super) fn check(
    before: &Timeline,
    after: &Timeline,
    policy: &EditPolicy,
    command: Option<&EditCommand>,
    splits: &[EditSplit],
    violations: &mut Vec<EditViolation>,
) {
    let context = &mut Check {
        policy,
        command,
        splits,
        violations,
    };
    let global = before.metadata != after.metadata
        || before.name != after.name
        || before.otio_schema != after.otio_schema
        || before.tracks.metadata != after.tracks.metadata
        || before.tracks.markers != after.tracks.markers
        || before.tracks.name != after.tracks.name;
    if global {
        context.check(
            Site {
                ancestors: &[],
                track_id: None,
                item_id: None,
            },
            None,
            EditCause::Structure,
        );
    }
    if global || before.tracks.effects != after.tracks.effects {
        for track in &before.tracks.children {
            context.impact_track(track, &[], None, global, EditCause::Direct);
        }
        if before.tracks.children.is_empty() {
            context.check(
                Site {
                    ancestors: &[],
                    track_id: None,
                    item_id: None,
                },
                None,
                EditCause::Structure,
            );
        }
    }
    context.tracks(
        &before.tracks.children,
        &after.tracks.children,
        &mut Vec::new(),
        &mut Vec::new(),
    );
}

impl Check<'_> {
    fn check(&mut self, site: Site<'_>, range: Option<Span>, cause: EditCause) {
        self.policy.check(site, range, cause, self.violations);
    }

    fn cause(
        &self,
        before: Option<Placed<'_>>,
        after: Option<Placed<'_>>,
        path: &[Ancestor<'_>],
    ) -> EditCause {
        let Some(command) = self.command else {
            return EditCause::Direct;
        };
        if path.len() < command.composition_path.len() {
            return EditCause::ParentResize;
        }
        if before
            .into_iter()
            .chain(after)
            .any(|p| item_id(p.item) == command.action.target() && item_id(p.item).is_some())
        {
            return EditCause::Direct;
        }
        if command.action.may_ripple() {
            EditCause::Ripple
        } else if command.action.target().is_some() {
            EditCause::Linked
        } else {
            EditCause::Direct
        }
    }

    fn tracks<'a>(
        &mut self,
        before: &'a [Track],
        after: &'a [Track],
        old_path: &mut Vec<Ancestor<'a>>,
        new_path: &mut Vec<Ancestor<'a>>,
    ) {
        let mut order = Vec::new();
        let mut writes = vec![Vec::new(); before.len()];
        for (index, old) in before.iter().enumerate() {
            let Some((new_index, new)) = matching_track(old, index, after) else {
                self.impact_track(old, old_path, None, true, EditCause::Structure);
                writes[index].push(Span::new(0.0, Seconds::INFINITY));
                continue;
            };
            order.push((index, new_index));
            if old == new {
                continue;
            }
            if old.name != new.name
                || old.kind != new.kind
                || old.metadata != new.metadata
                || old.otio_schema != new.otio_schema
                || old.markers != new.markers
            {
                self.impact_track(old, old_path, None, true, EditCause::Structure);
                writes[index].push(Span::new(0.0, Seconds::INFINITY));
            }
            if old.enabled != new.enabled || old.effects != new.effects {
                self.impact_track(old, old_path, None, false, EditCause::Direct);
                self.impact_track(new, new_path, None, false, EditCause::Direct);
                writes[index].push(Span::new(
                    0.0,
                    old.total_duration().max(new.total_duration()),
                ));
            }
            self.items(old, new, old_path, new_path, &mut writes[index]);
            self.transitions(old, new, old_path, new_path, &mut writes[index]);
            self.composites(old, new, old_path, new_path, &mut writes[index]);
            self.ripple_paths(before, after, old, new, old_path);
        }
        for (index, track) in after.iter().enumerate() {
            if matching_track(track, index, before).is_none() {
                self.impact_track(track, new_path, None, true, EditCause::Structure);
            }
        }
        if !order.is_sorted_by_key(|(_, new)| *new) {
            // A change in the relative order of surviving layers can change
            // their compositing and requires authority over the moved layers.
            let mut sorted = order.clone();
            sorted.sort_unstable_by_key(|(_, index)| *index);
            for ((old, _), (expected, _)) in order.into_iter().zip(sorted) {
                if old != expected {
                    self.impact_track(&before[old], old_path, None, true, EditCause::Structure);
                }
            }
        }
        if writes.iter().any(|spans| !spans.is_empty()) {
            self.dependencies(before, after, old_path, new_path, &writes);
        }
    }

    fn items(
        &mut self,
        old: &Track,
        new: &Track,
        old_path: &[Ancestor<'_>],
        new_path: &[Ancestor<'_>],
        writes: &mut Vec<Span>,
    ) {
        let spans = |p: &Placed<'_>| p.span.end > p.span.start + EPS;
        let mut left = placements(old).filter(spans).peekable();
        let mut right = placements(new).filter(spans).peekable();
        let mut start = 0.0;
        loop {
            let a = left.peek().copied();
            let b = right.peek().copied();
            let end = a
                .map_or(Seconds::INFINITY, |p| p.span.end)
                .min(b.map_or(Seconds::INFINITY, |p| p.span.end));
            if !end.is_finite() {
                break;
            }
            if end > start + EPS {
                let span = Span::new(start, end);
                let split = a.zip(b).is_some_and(|(a, b)| {
                    self.splits.iter().any(|split| {
                        item_id(a.item) == Some(&split.original_id)
                            && (item_id(b.item) == Some(&split.left_id)
                                || item_id(b.item) == Some(&split.right_id))
                    })
                });
                if !equivalent_at(a, b, span, split) {
                    writes.push(span);
                    let cause = self.cause(a, b, old_path);
                    if let Some(a) = a {
                        self.check(site(old_path, old, Some(a.item)), Some(span), cause);
                    }
                    if b.is_some_and(|b| a.is_none_or(|a| item_id(a.item) != item_id(b.item))) {
                        self.check(site(new_path, new, b.map(|p| p.item)), Some(span), cause);
                    }
                } else if let Some((original, _)) = a
                    .zip(b)
                    .filter(|(a, b)| split && item_id(a.item) != item_id(b.item))
                {
                    // Matched playback does not authorize changing a protected ID.
                    self.check(
                        site(old_path, old, Some(original.item)),
                        Some(span),
                        EditCause::Structure,
                    );
                }
            }
            if a.is_some_and(|p| p.span.end <= end + EPS) {
                left.next();
            }
            if b.is_some_and(|p| p.span.end <= end + EPS) {
                right.next();
            }
            start = end;
        }
    }

    fn transitions(
        &mut self,
        old: &Track,
        new: &Track,
        old_path: &[Ancestor<'_>],
        new_path: &[Ancestor<'_>],
        writes: &mut Vec<Span>,
    ) {
        for (track, other, path) in [(old, new, old_path), (new, old, new_path)] {
            if !track.items.iter().any(Item::is_transition) {
                continue;
            }
            let other_transitions: HashMap<_, _> = placements(other)
                .enumerate()
                .filter(|(_, p)| p.item.is_transition())
                .filter_map(|(index, p)| Some((item_id(p.item)?, (index, p))))
                .collect();
            for (index, placed) in placements(track).enumerate() {
                let Item::Transition(transition) = placed.item else {
                    continue;
                };
                let range = transition_span(transition, placed.span.start);
                let equivalent = item_id(placed.item).and_then(|id| other_transitions.get(id));
                if equivalent.is_some_and(|&(i, replacement)| {
                    (replacement.span.start - placed.span.start).abs() <= EPS
                        && replacement.item == placed.item
                        && [-1, 1]
                            .into_iter()
                            .all(|delta| neighbor(track, index, delta) == neighbor(other, i, delta))
                }) {
                    continue;
                }
                writes.push(range);
                self.check(
                    site(path, track, Some(placed.item)),
                    Some(range),
                    EditCause::Transition,
                );
                for delta in [-1, 1] {
                    if let Some(item) = neighbor(track, index, delta) {
                        self.check(
                            site(path, track, Some(item)),
                            Some(range),
                            EditCause::Transition,
                        );
                    }
                }
            }
        }
    }

    fn ripple_paths(
        &mut self,
        before: &[Track],
        after: &[Track],
        old: &Track,
        new: &Track,
        path: &[Ancestor<'_>],
    ) {
        let Some(command) = self.command.filter(|command| command.action.may_ripple()) else {
            return;
        };
        let Some(id) = track_id(old) else { return };
        let composition_path = path
            .iter()
            .map(|layer| layer.composite_id.to_owned())
            .collect::<Vec<_>>();
        let Some(start) =
            super::ripple::edit_anchor(command, &composition_path, before, after, id)
        else {
            return;
        };
        let stop = self.policy.writable_until(site(path, old, None), start);
        if !stop.is_finite() {
            return;
        }
        // A locked blank interval also stops ripple into a later writable
        // interval. Source and destination slices alone would miss this.
        let downstream: HashMap<_, _> = placements(new)
            .filter_map(|p| Some((item_id(p.item)?, p)))
            .collect();
        for placed in placements(old).filter(|p| p.span.end > stop + EPS) {
            if matches!(placed.item, Item::Gap(_) | Item::Transition(_)) {
                continue;
            }
            let Some(id) = item_id(placed.item) else {
                continue;
            };
            if Some(id) == command.action.target() {
                continue;
            }
            if let Some(moved) = downstream.get(id) {
                if placed.item == moved.item && (placed.span.start - moved.span.start).abs() > EPS {
                    self.check(
                        site(path, old, Some(placed.item)),
                        Some(Span::new(start, placed.span.end.max(moved.span.end))),
                        EditCause::Ripple,
                    );
                    break;
                }
            }
        }
    }

    fn composites<'a>(
        &mut self,
        old: &'a Track,
        new: &'a Track,
        old_path: &mut Vec<Ancestor<'a>>,
        new_path: &mut Vec<Ancestor<'a>>,
        writes: &mut Vec<Span>,
    ) {
        if !old
            .items
            .iter()
            .chain(&new.items)
            .any(|item| matches!(item, Item::Composite(_)))
        {
            return;
        }
        let old_composites = indexed_composites(old);
        let new_composites = indexed_composites(new);
        for (track, other, path) in [
            (old, &new_composites, &mut *old_path),
            (new, &old_composites, &mut *new_path),
        ] {
            for placed in placements(track) {
                let Item::Composite(composite) = placed.item else {
                    continue;
                };
                let Some(id) = item_id(placed.item) else {
                    continue;
                };
                if !other.contains_key(id) {
                    path.push(layer(track, placed, composite, id));
                    for child in &composite.children {
                        self.impact_track(child, path, None, true, EditCause::Structure);
                    }
                    path.pop();
                }
            }
        }
        for placed in placements(old) {
            let Item::Composite(a) = placed.item else {
                continue;
            };
            let Some(id) = item_id(placed.item) else {
                continue;
            };
            let Some(&new_placed) = new_composites.get(id) else {
                continue;
            };
            let Item::Composite(b) = new_placed.item else {
                continue;
            };
            if placed.span == new_placed.span && a == b {
                continue;
            }
            old_path.push(layer(old, placed, a, id));
            new_path.push(layer(
                new,
                new_placed,
                b,
                item_id(new_placed.item).unwrap_or(id),
            ));
            if !composite_properties_equal(a, b) || placed.span.start != new_placed.span.start {
                for (composite, path) in [(a, &mut *old_path), (b, &mut *new_path)] {
                    let visible = Span::new(
                        composite.source_start(),
                        composite.source_start() + composite.duration(),
                    );
                    for track in &composite.children {
                        self.impact_track(
                            track,
                            path,
                            Some(visible),
                            false,
                            EditCause::ParentResize,
                        );
                    }
                }
            } else if (placed.span.end - new_placed.span.end).abs() > EPS {
                let (composite, path) = if placed.span.end > new_placed.span.end {
                    (a, &mut *old_path)
                } else {
                    (b, &mut *new_path)
                };
                let visible = Span::new(
                    composite.source_start() + a.duration().min(b.duration()),
                    composite.source_start() + a.duration().max(b.duration()),
                );
                for track in &composite.children {
                    self.impact_track(track, path, Some(visible), false, EditCause::ParentResize);
                }
            }
            if a.children != b.children {
                self.tracks(&a.children, &b.children, old_path, new_path);
                // A reference to this track sees content edits inside the
                // composite as well. Its effect's own span limits the impact.
                writes.push(placed.span);
            }
            old_path.pop();
            new_path.pop();
        }
    }

    fn impact_track<'a>(
        &mut self,
        track: &'a Track,
        path: &[Ancestor<'a>],
        range: Option<Span>,
        structural: bool,
        cause: EditCause,
    ) {
        self.impact_track_inner(track, &mut path.to_vec(), range, structural, cause);
    }

    fn impact_track_inner<'a>(
        &mut self,
        track: &'a Track,
        path: &mut Vec<Ancestor<'a>>,
        range: Option<Span>,
        structural: bool,
        cause: EditCause,
    ) {
        if structural || track.items.is_empty() && range.is_none() {
            self.check(site(path, track, None), None, cause);
        }
        for placed in placements(track) {
            let influence = match placed.item {
                Item::Transition(t) => transition_span(t, placed.span.start),
                _ => placed.span,
            };
            let Some(influence) = influence.intersect(range.unwrap_or(influence)) else {
                continue;
            };
            self.check(
                site(path, track, Some(placed.item)),
                (!structural).then_some(influence),
                cause,
            );
            if let (Item::Composite(composite), Some(id)) = (placed.item, item_id(placed.item)) {
                let child_range = influence.shifted(composite.source_start() - placed.span.start);
                path.push(layer(track, placed, composite, id));
                for child in &composite.children {
                    self.impact_track_inner(
                        child,
                        path,
                        (!structural).then_some(child_range),
                        structural,
                        cause,
                    );
                }
                path.pop();
            }
        }
    }

    fn dependencies(
        &mut self,
        before: &[Track],
        after: &[Track],
        old_path: &[Ancestor<'_>],
        new_path: &[Ancestor<'_>],
        writes: &[Vec<Span>],
    ) {
        for (tracks, path) in [(before, old_path), (after, new_path)] {
            let mut references = crate::track_refs::track_references(tracks);
            references.retain(|reference| reference.enabled);
            if references.is_empty() {
                continue;
            }
            let mut changed: Vec<_> = tracks
                .iter()
                .enumerate()
                .map(|(index, track)| {
                    matching_track(track, index, before).map_or_else(
                        || vec![Span::new(0.0, track.total_duration())],
                        |(i, _)| writes[i].clone(),
                    )
                })
                .collect();
            loop {
                let count = references.len();
                references.retain(|reference| {
                    let owner = &tracks[reference.track_index];
                    let item = reference.item_index.map(|index| &owner.items[index]);
                    let range = reference.item_index.map_or_else(
                        || Span::new(0.0, owner.total_duration()),
                        |index| {
                            let start = owner.start_time_of_item(index);
                            Span::new(start, start + owner.items[index].duration())
                        },
                    );
                    let affected = tracks.iter().enumerate().any(|(index, source)| {
                        index != reference.track_index
                            && source.kind == TrackKind::Video
                            && (track_id(source) == Some(&reference.track)
                                || source.name.as_deref() == Some(&reference.track))
                            && changed[index]
                                .iter()
                                .any(|span| range.intersect(*span).is_some())
                    });
                    if affected {
                        if let Some(item) = item {
                            self.check(
                                site(path, owner, Some(item)),
                                Some(range),
                                EditCause::Dependency,
                            );
                        } else {
                            self.impact_track(
                                owner,
                                path,
                                Some(range),
                                false,
                                EditCause::Dependency,
                            );
                        }
                        changed[reference.track_index].push(range);
                    }
                    !affected
                });
                if references.len() == count {
                    break;
                }
            }
        }
    }
}

fn indexed_composites(track: &Track) -> HashMap<&str, Placed<'_>> {
    placements(track)
        .filter(|p| matches!(p.item, Item::Composite(_)))
        .filter_map(|p| Some((item_id(p.item)?, p)))
        .collect()
}

fn neighbor(track: &Track, index: usize, delta: isize) -> Option<&Item> {
    index
        .checked_add_signed(delta)
        .and_then(|i| track.items.get(i))
}

fn matching_track<'a>(
    track: &Track,
    index: usize,
    tracks: &'a [Track],
) -> Option<(usize, &'a Track)> {
    let id = track_id(track);
    if let Some(same) = tracks.get(index).filter(|same| track_id(same) == id) {
        return Some((index, same));
    }
    id.and_then(|id| {
        tracks
            .iter()
            .enumerate()
            .find(|(_, track)| track_id(track) == Some(id))
    })
}

fn layer<'a>(
    track: &'a Track,
    placed: Placed<'a>,
    composite: &crate::CompositeStack,
    id: &'a str,
) -> Ancestor<'a> {
    Ancestor {
        composite_id: id,
        track_id: track_id(track),
        placement: placed.span,
        source_start: composite.source_start(),
    }
}

pub(super) fn finish_split(
    before: &Timeline,
    after: &mut Timeline,
    policy: &EditPolicy,
    command: &EditCommand,
    violations: &mut Vec<EditViolation>,
) -> Vec<EditSplit> {
    let EditAction::Split {
        item_id: selected,
        time,
    } = &command.action
    else {
        return Vec::new();
    };
    let Some((old_tracks, path)) = locate_scope(&before.tracks.children, &command.composition_path)
    else {
        return Vec::new();
    };
    let Some(new_tracks) = locate_scope_mut(&mut after.tracks.children, &command.composition_path)
    else {
        return Vec::new();
    };
    let sync_id = old_tracks
        .iter()
        .flat_map(|track| &track.items)
        .find(|item| item_id(item) == Some(selected))
        .and_then(item_link_group_id);
    let mut splits = Vec::new();
    for (old, new) in old_tracks.iter().zip(new_tracks) {
        let Some((placed, id)) = placements(old).find_map(|p| {
            let id = item_id(p.item)?;
            (id == selected || sync_id.is_some() && item_link_group_id(p.item) == sync_id)
                .then_some((p, id))
        }) else {
            continue;
        };
        if *time <= placed.span.start + EPS || *time >= placed.span.end - EPS {
            continue;
        }
        let Some((left, _)) = new.get_item_by_id(id) else {
            continue;
        };
        let Some(right_id) = new.items.get(left + 1).and_then(item_id).map(str::to_owned) else {
            continue;
        };
        let Some(track_id) = track_id(old) else {
            continue;
        };
        let where_ = site(&path, old, Some(placed.item));
        let protected = match check_split(policy, where_, placed.span, *time) {
            Ok(protected) => protected,
            Err(blocked) => {
                violations.extend(blocked);
                continue;
            }
        };
        let (left_id, right_id) = if protected == Some(ProtectedFragment::Right) {
            new.items[left].set_id(Some(right_id.clone()));
            new.items[left + 1].set_id(Some(id.to_owned()));
            (right_id, id.to_owned())
        } else {
            (id.to_owned(), right_id)
        };
        splits.push(EditSplit {
            composition_path: command.composition_path.clone(),
            track_id: track_id.to_owned(),
            original_id: id.to_owned(),
            left_id,
            right_id,
            time: *time,
        });
    }
    splits
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ProtectedFragment {
    Left,
    Right,
}

/// Verify each reported fragment has a distinct identity in the full draft,
/// including other compositions outside the scope that created it.
pub(super) fn split_ids_are_unique(timeline: &Timeline, splits: &[EditSplit]) -> bool {
    fn mark_ids(tracks: &[Track], ids: &mut HashMap<&str, bool>) -> bool {
        tracks.iter().flat_map(|track| &track.items).all(|item| {
            if let Some(seen) = item_id(item).and_then(|id| ids.get_mut(id)) {
                if std::mem::replace(seen, true) {
                    return false;
                }
            }
            match item {
                Item::Composite(composite) => mark_ids(&composite.children, ids),
                _ => true,
            }
        })
    }

    if splits.is_empty() {
        return true;
    }
    let mut ids: HashMap<_, _> = splits
        .iter()
        .flat_map(|split| [split.left_id.as_str(), split.right_id.as_str()])
        .map(|id| (id, false))
        .collect();
    ids.len() == 2 * splits.len()
        && mark_ids(&timeline.tracks.children, &mut ids)
        && ids.into_values().all(|seen| seen)
}

/// A split must leave all protected material in one fragment, which keeps
/// the original ID and passes the playback check. The cut may also fall in
/// writable time, for example when a sync partner has a different boundary.
pub(super) fn check_split(
    policy: &EditPolicy,
    site: Site<'_>,
    span: Span,
    time: Seconds,
) -> Result<Option<ProtectedFragment>, Vec<EditViolation>> {
    let mut left = Vec::new();
    let mut right = Vec::new();
    policy.check(
        site,
        Some(Span::new(span.start, time)),
        EditCause::Direct,
        &mut left,
    );
    policy.check(
        site,
        Some(Span::new(time, span.end)),
        EditCause::Direct,
        &mut right,
    );
    let left_locked = !left.is_empty();
    let right_locked = !right.is_empty();
    if !left_locked && !right_locked {
        return Ok(None);
    }
    if (left_locked && right_locked) || policy.identity_rule_matches(site) {
        left.extend(right);
        return Err(left);
    }
    Ok(Some(if left_locked {
        ProtectedFragment::Left
    } else {
        ProtectedFragment::Right
    }))
}
