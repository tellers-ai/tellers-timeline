use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::{Seconds, Track};

use super::{item_id, track_id, EditError};

pub(super) const EPS: Seconds = 1e-9;

/// What to do when a ripple would affect protected content.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RippleMode {
    #[default]
    Reject,
    SplitAtBoundary,
}

/// Policy supplied by the host for one agent's edits.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EditPolicy {
    pub ripple_mode: RippleMode,
    pub rules: Vec<EditRule>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditRuleKind {
    AllowOnly,
    Deny,
}

/// Regions in one rule are alternatives. All allow-only rules must pass,
/// and any matching deny rule blocks an edit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditRule {
    pub id: Option<String>,
    pub name: Option<String>,
    pub kind: EditRuleKind,
    pub regions: Vec<EditRegion>,
}

/// A selection within the root timeline or a composite instance. Track IDs
/// address tracks at the selected level, including their contents. An item ID
/// can select a descendant, and selecting a composite includes its contents.
/// Time is local to the selected level and bounds are half-open in seconds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EditRegion {
    pub composition_path: Vec<String>,
    pub track_ids: Option<Vec<String>>,
    pub item_ids: Option<Vec<String>>,
    pub start_seconds: Option<Seconds>,
    pub end_seconds: Option<Seconds>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EditCause {
    Direct,
    Ripple,
    Linked,
    Transition,
    ParentResize,
    Dependency,
    Structure,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EditViolation {
    pub rule_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_name: Option<String>,
    pub composition_path: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    /// Half-open range in the reported composition's clock.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub range_seconds: Option<[Seconds; 2]>,
    pub cause: EditCause,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Span {
    pub start: Seconds,
    pub end: Seconds,
}

impl Span {
    pub fn new(start: Seconds, end: Seconds) -> Self {
        Self { start, end }
    }

    pub fn intersect(self, other: Self) -> Option<Self> {
        let start = self.start.max(other.start);
        let end = self.end.min(other.end);
        (end > start + EPS).then(|| Self::new(start, end))
    }

    pub fn shifted(self, offset: Seconds) -> Self {
        Self::new(self.start + offset, self.end + offset)
    }

    pub fn same_range(self, other: Self) -> bool {
        (self.start - other.start).abs() <= EPS && (self.end - other.end).abs() <= EPS
    }
}

#[derive(Clone, Copy)]
pub(super) struct Ancestor<'a> {
    pub composite_id: &'a str,
    pub track_id: Option<&'a str>,
    pub placement: Span,
    pub source_start: Seconds,
}

#[derive(Clone, Copy)]
pub(super) struct Site<'a> {
    pub ancestors: &'a [Ancestor<'a>],
    pub track_id: Option<&'a str>,
    pub item_id: Option<&'a str>,
}

impl EditRegion {
    fn is_timed(&self) -> bool {
        self.start_seconds.is_some() || self.end_seconds.is_some()
    }

    fn matches(&self, site: Site<'_>) -> bool {
        let depth = self.composition_path.len();
        if depth > site.ancestors.len()
            || self
                .composition_path
                .iter()
                .zip(site.ancestors)
                .any(|(id, ancestor)| id != ancestor.composite_id)
        {
            return false;
        }
        let track = site
            .ancestors
            .get(depth)
            .map_or(site.track_id, |layer| layer.track_id);
        self.track_ids
            .as_ref()
            .is_none_or(|ids| track.is_some_and(|track| ids.iter().any(|id| id == track)))
            && self.item_ids.as_ref().is_none_or(|ids| {
                ids.iter().any(|id| {
                    site.item_id == Some(id.as_str())
                        || site.ancestors[depth..]
                            .iter()
                            .any(|layer| layer.composite_id == id)
                })
            })
    }

    /// Project the rule into the changed item's clock, through each visible
    /// source window. An all-time rule also addresses hidden content.
    fn range_on(&self, site: Site<'_>, changed: Span) -> Option<Span> {
        if !self.matches(site) {
            return None;
        }
        if !self.is_timed() {
            return Some(changed);
        }
        let mut range = Span::new(
            self.start_seconds.unwrap_or(0.0),
            self.end_seconds.unwrap_or(Seconds::INFINITY),
        );
        for layer in &site.ancestors[self.composition_path.len()..] {
            range = range
                .intersect(layer.placement)?
                .shifted(layer.source_start - layer.placement.start);
        }
        range.intersect(changed)
    }
}

impl EditPolicy {
    /// Check rule syntax and resolve selectors against the supplied timeline.
    /// A host can also call this when assigning a policy to an agent.
    pub fn validate(&self, timeline: &crate::Timeline) -> Result<(), EditError> {
        let mut ids = HashSet::new();
        for (index, rule) in self.rules.iter().enumerate() {
            let id = rule_id(rule, index);
            if id.trim().is_empty() || !ids.insert(id.clone()) {
                return Err(invalid(&id, "rule IDs must be unique and nonempty"));
            }
            if rule.regions.is_empty() {
                return Err(invalid(&id, "a rule needs at least one region"));
            }
            for region in &rule.regions {
                validate_region(region, &timeline.tracks.children)
                    .map_err(|why| invalid(&id, &why))?;
            }
        }
        Ok(())
    }

    /// First uncovered or explicitly protected part of the change, per rule.
    pub(super) fn check(
        &self,
        site: Site<'_>,
        range: Option<Span>,
        cause: EditCause,
        violations: &mut Vec<EditViolation>,
    ) {
        for (index, rule) in self.rules.iter().enumerate() {
            let blocked = match (rule.kind, range) {
                (EditRuleKind::Deny, Some(range)) => rule
                    .regions
                    .iter()
                    .find_map(|r| r.range_on(site, range))
                    .map(Some),
                (EditRuleKind::AllowOnly, Some(range)) => uncovered(rule, site, range).map(Some),
                (EditRuleKind::Deny, None) => {
                    rule.regions.iter().any(|r| r.matches(site)).then_some(None)
                }
                (EditRuleKind::AllowOnly, None) => (!rule
                    .regions
                    .iter()
                    .any(|r| !r.is_timed() && r.matches(site)))
                .then_some(None),
            };
            if let Some(blocked) = blocked {
                let violation = EditViolation {
                    rule_id: rule_id(rule, index),
                    rule_name: rule.name.clone(),
                    composition_path: site
                        .ancestors
                        .iter()
                        .map(|a| a.composite_id.to_owned())
                        .collect(),
                    track_id: site.track_id.map(str::to_owned),
                    item_id: site.item_id.map(str::to_owned),
                    range_seconds: blocked.map(|s| [s.start, s.end]),
                    cause,
                };
                if violations.last() != Some(&violation) {
                    violations.push(violation);
                }
            }
        }
    }

    /// The first point where this track or item stops being writable.
    pub(super) fn writable_until(&self, site: Site<'_>, start: Seconds) -> Seconds {
        let range = Span::new(start, Seconds::INFINITY);
        self.rules.iter().fold(Seconds::INFINITY, |end, rule| {
            let blocked = match rule.kind {
                EditRuleKind::AllowOnly => uncovered(rule, site, range).map(|s| s.start),
                EditRuleKind::Deny => rule
                    .regions
                    .iter()
                    .filter_map(|r| r.range_on(site, range).map(|s| s.start))
                    .min_by(Seconds::total_cmp),
            };
            end.min(blocked.unwrap_or(Seconds::INFINITY))
        })
    }

    pub(super) fn identity_rule_matches(&self, site: Site<'_>) -> bool {
        self.rules.iter().any(|rule| {
            rule.regions
                .iter()
                .any(|region| region.item_ids.is_some() && region.matches(site))
        })
    }

    pub(super) fn has_item_selectors(&self) -> bool {
        self.rules
            .iter()
            .flat_map(|rule| &rule.regions)
            .any(|region| region.item_ids.is_some())
    }

    pub(super) fn is_boundary(&self, site: Site<'_>, time: Seconds) -> bool {
        let before = self.writable_until(site, time - 4.0 * EPS) >= time - EPS;
        let after = self.writable_until(site, time) > time + EPS;
        before != after
    }

    /// Every site contributes its blocked intervals within its own extent.
    /// The first gap in their union is writable on all affected tracks.
    pub(super) fn first_writable_span(
        &self,
        sites: &[(Site<'_>, Span)],
        range: Span,
    ) -> Option<Span> {
        let mut blocked = Vec::new();
        for &(site, extent) in sites {
            let Some(span) = extent.intersect(range) else {
                continue;
            };
            self.collect_blocked_spans(site, span, &mut blocked);
        }
        blocked.sort_unstable_by(|a, b| a.start.total_cmp(&b.start));
        gaps_in_coverage(range, blocked).next()
    }

    pub(super) fn locked_spans(&self, site: Site<'_>, range: Span) -> Vec<Span> {
        let mut blocked = Vec::new();
        self.collect_blocked_spans(site, range, &mut blocked);
        blocked.sort_unstable_by(|a, b| a.start.total_cmp(&b.start));
        let mut merged: Vec<Span> = Vec::new();
        for span in blocked {
            if let Some(last) = merged
                .last_mut()
                .filter(|last| span.start <= last.end + EPS)
            {
                last.end = last.end.max(span.end);
            } else {
                merged.push(span);
            }
        }
        merged
    }

    fn collect_blocked_spans(&self, site: Site<'_>, span: Span, blocked: &mut Vec<Span>) {
        for rule in &self.rules {
            let covered = rule.regions.iter().filter_map(|r| r.range_on(site, span));
            match rule.kind {
                EditRuleKind::Deny => blocked.extend(covered),
                EditRuleKind::AllowOnly if rule.regions.len() == 1 => {
                    blocked.extend(gaps_in_coverage(span, covered));
                }
                EditRuleKind::AllowOnly => {
                    let mut covered: Vec<_> = covered.collect();
                    covered.sort_unstable_by(|a, b| a.start.total_cmp(&b.start));
                    blocked.extend(gaps_in_coverage(span, covered));
                }
            }
        }
    }
}

fn rule_id(rule: &EditRule, index: usize) -> String {
    rule.id
        .clone()
        .unwrap_or_else(|| format!("rule-{}", index + 1))
}

fn invalid(id: &str, detail: &str) -> EditError {
    EditError::InvalidPolicy {
        rule_id: id.to_owned(),
        detail: detail.to_owned(),
    }
}

fn uncovered(rule: &EditRule, site: Site<'_>, range: Span) -> Option<Span> {
    let projected = rule
        .regions
        .iter()
        .filter_map(|region| region.range_on(site, range));
    if let [region] = rule.regions.as_slice() {
        return match region.range_on(site, range) {
            None => Some(range),
            Some(covered) if covered.start > range.start + EPS => {
                Some(Span::new(range.start, covered.start))
            }
            Some(covered) if covered.end < range.end - EPS => {
                Some(Span::new(covered.end, range.end))
            }
            Some(_) => None,
        };
    }
    let mut projected: Vec<_> = projected.collect();
    projected.sort_unstable_by(|a, b| a.start.total_cmp(&b.start));
    gaps_in_coverage(range, projected).next()
}

fn gaps_in_coverage(
    range: Span,
    sorted: impl IntoIterator<Item = Span>,
) -> impl Iterator<Item = Span> {
    let mut start = range.start;
    sorted
        .into_iter()
        .chain([Span::new(range.end, range.end)])
        .filter_map(move |covered| {
            let gap = (covered.start > start + EPS).then_some(Span::new(start, covered.start));
            start = start.max(covered.end);
            gap
        })
}

fn validate_region(region: &EditRegion, mut tracks: &[Track]) -> Result<(), String> {
    let start = region.start_seconds.unwrap_or(0.0);
    if !start.is_finite()
        || start < 0.0
        || region
            .end_seconds
            .is_some_and(|end| !end.is_finite() || end <= start)
    {
        return Err("invalid half-open time range".into());
    }
    for id in &region.composition_path {
        let mut matches = tracks
            .iter()
            .flat_map(|t| &t.items)
            .filter_map(|item| match item {
                crate::Item::Composite(c) if item_id(item) == Some(id.as_str()) => Some(c),
                _ => None,
            });
        tracks = matches
            .next()
            .filter(|_| matches.next().is_none())
            .ok_or_else(|| format!("missing or ambiguous composite {id:?}"))?
            .children
            .as_slice();
    }
    if let Some(ids) = &region.track_ids {
        validate_ids(ids, "track", |id| {
            tracks.iter().filter(|t| track_id(t) == Some(id)).count()
        })?;
    }
    if let Some(ids) = &region.item_ids {
        validate_ids(ids, "item", |id| {
            tracks
                .iter()
                .filter(|track| {
                    region.track_ids.as_ref().is_none_or(|ids| {
                        track_id(track).is_some_and(|id| ids.iter().any(|allowed| allowed == id))
                    })
                })
                .map(|track| count_items(std::slice::from_ref(track), id))
                .sum()
        })?;
    }
    Ok(())
}

fn validate_ids(ids: &[String], kind: &str, count: impl Fn(&str) -> usize) -> Result<(), String> {
    let mut unique = HashSet::new();
    if ids.is_empty() {
        return Err(format!("{kind}_ids must be nonempty when supplied"));
    }
    for id in ids {
        if id.trim().is_empty() || !unique.insert(id) || count(id) != 1 {
            return Err(format!("missing, duplicate, or ambiguous {kind} {id:?}"));
        }
    }
    Ok(())
}

fn count_items(tracks: &[Track], id: &str) -> usize {
    tracks
        .iter()
        .flat_map(|t| &t.items)
        .map(|item| {
            usize::from(item_id(item) == Some(id))
                + match item {
                    crate::Item::Composite(c) => count_items(&c.children, id),
                    _ => 0,
                }
        })
        .sum()
}
