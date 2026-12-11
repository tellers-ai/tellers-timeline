use std::collections::HashSet;
use tellers_timeline_core::{
    Clip, Gap, IdMetadataExt, Item, MediaReference, RationalTime, Stack, TimeRange, Timeline,
    Track, TrackKind,
};

fn clip(duration: f64, id: Option<&str>) -> Clip {
    Clip::new_single_media_reference(
        tellers_timeline_core::TimeRange {
            otio_schema: "TimeRange.1".to_string(),
            start_time: tellers_timeline_core::RationalTime {
                otio_schema: "RationalTime.1".to_string(),
                rate: 1.0,
                value: 0.0,
            },
            duration: tellers_timeline_core::RationalTime {
                otio_schema: "RationalTime.1".to_string(),
                rate: 1.0,
                value: duration,
            },
        },
        MediaReference::ExternalReference {
            target_url: "file:///media.mov".to_string(),
            available_range: None,
            name: None,
            available_image_bounds: Some(serde_json::Value::Null),
            metadata: serde_json::json!({}),
        },
        None,
        id.map(str::to_string),
    )
}

fn clip_with_missing_active_default_reference() -> Clip {
    let mut clip = clip(5.0, Some("clip-1"));
    clip.active_media_reference_key = None;
    clip.source_range.duration.value = 5.0;
    clip.media_references.insert(
        "ALT".to_string(),
        MediaReference::ExternalReference {
            target_url: "file:///alt.mov".to_string(),
            available_range: None,
            name: None,
            available_image_bounds: Some(serde_json::Value::Null),
            metadata: serde_json::json!({}),
        },
    );
    clip.media_references.insert(
        "DEFAULT_MEDIA".to_string(),
        MediaReference::ExternalReference {
            target_url: "file:///media.mov".to_string(),
            available_range: Some(TimeRange {
                otio_schema: "TimeRange.1".to_string(),
                start_time: RationalTime {
                    otio_schema: "RationalTime.1".to_string(),
                    rate: 1.0,
                    value: 0.0,
                },
                duration: RationalTime {
                    otio_schema: "RationalTime.1".to_string(),
                    rate: 1.0,
                    value: 3.0,
                },
            }),
            name: None,
            available_image_bounds: Some(serde_json::Value::Null),
            metadata: serde_json::json!({}),
        },
    );
    clip
}

fn all_stack_ids(stack: &Stack) -> Vec<String> {
    let mut ids = Vec::new();
    for track in &stack.children {
        ids.push(track.get_id().expect("track should have a timeline id"));
        for item in &track.items {
            ids.push(item.get_id().expect("item should have a timeline id"));
        }
    }
    ids
}

fn set_sync_clips(clip: &mut Clip, sync_clips_id: i64) {
    clip.metadata = serde_json::json!({
        "Resolve_OTIO": {
            "Link Group ID": sync_clips_id
        }
    });
}

fn sync_clips_id(item: &Item) -> Option<i64> {
    match item {
        Item::Clip(clip) => clip
            .metadata
            .get("Resolve_OTIO")
            .and_then(|v| v.get("Link Group ID"))
            .and_then(|v| v.as_i64()),
        Item::Gap(_) | Item::Composite(_) | Item::Transition(_) => None,
    }
}

#[test]
fn stack_sanitize_removes_track_trailing_gap_after_merging() {
    let mut track = Track::new(TrackKind::Video, Some("video".to_string()));
    track.items.push(Item::Clip(clip(1.0, Some("clip-1"))));
    track.items.push(Item::Gap(Gap::make_gap(1.0)));
    track.items.push(Item::Gap(Gap::make_gap(2.0)));
    let mut stack = Stack {
        children: vec![track],
        ..Stack::default()
    };

    stack.sanitize();

    let track = &stack.children[0];
    assert_eq!(track.items.len(), 1);
    assert_eq!(track.items[0].get_id().as_deref(), Some("clip-1"));
}

#[test]
fn stack_sanitize_removes_all_gap_track_items() {
    let mut single_gap = Track::new(TrackKind::Video, Some("single-gap".to_string()));
    single_gap.items.push(Item::Gap(Gap::make_gap(1.0)));

    let mut adjacent_gaps = Track::new(TrackKind::Audio, Some("adjacent-gaps".to_string()));
    adjacent_gaps.items.push(Item::Gap(Gap::make_gap(1.0)));
    adjacent_gaps.items.push(Item::Gap(Gap::make_gap(2.0)));

    let mut stack = Stack {
        children: vec![single_gap, adjacent_gaps],
        ..Stack::default()
    };

    stack.sanitize();

    assert!(stack.children[0].items.is_empty());
    assert!(stack.children[1].items.is_empty());
}

#[test]
fn stack_sanitize_keeps_track_interior_gap() {
    let mut track = Track::new(TrackKind::Video, Some("video".to_string()));
    track.items.push(Item::Clip(clip(1.0, Some("clip-1"))));
    track.items.push(Item::Gap(Gap::make_gap(2.0)));
    track.items.push(Item::Clip(clip(1.0, Some("clip-2"))));
    let mut stack = Stack {
        children: vec![track],
        ..Stack::default()
    };

    stack.sanitize();

    let track = &stack.children[0];
    assert_eq!(track.items.len(), 3);
    assert!(matches!(track.items[1], Item::Gap(_)));
    assert_eq!(track.items[1].duration(), 2.0);
}

#[test]
fn stack_sanitize_missing_active_key_does_not_clamp_to_default_media() {
    let mut track = Track::new(TrackKind::Video, Some("video".to_string()));
    track
        .items
        .push(Item::Clip(clip_with_missing_active_default_reference()));
    let mut stack = Stack {
        children: vec![track],
        ..Stack::default()
    };

    stack.sanitize();

    let track = &stack.children[0];
    match &track.items[0] {
        Item::Clip(clip) => {
            assert_eq!(clip.active_media_reference_key.as_deref(), None);
            assert_eq!(clip.source_range.duration.value, 5.0);
        }
        _ => panic!("expected sanitized clip"),
    }
}

#[test]
fn stack_sanitize_assigns_missing_timeline_ids_and_repairs_duplicates() {
    let mut first = Track::new(TrackKind::Video, Some("same-id".to_string()));
    first.set_id(None);
    first.items.push(Item::Clip(clip(2.0, Some("same-id"))));
    first.items.push(Item::Gap(Gap::make_gap(1.0)));
    first.items[1].set_id(None);

    let mut second = Track::new(TrackKind::Audio, Some("same-id".to_string()));
    second.items.push(Item::Clip(clip(2.0, Some("same-id"))));

    let mut stack = Stack::default();
    stack.children.push(first);
    stack.children.push(second);

    stack.sanitize();

    let ids = all_stack_ids(&stack);
    let unique: HashSet<_> = ids.iter().collect();
    assert_eq!(ids.len(), unique.len());
    assert!(ids.iter().all(|id| !id.is_empty()));
    assert_eq!(
        stack.children[0].items[0].get_id().as_deref(),
        Some("same-id")
    );
}

#[test]
fn stack_track_mutators_sanitize_after_mutation() {
    let mut stack = Stack::default();
    stack.add_track(Track::new(TrackKind::Video, Some("same-id".to_string())));

    let mut inserted = Track::new(TrackKind::Audio, Some("same-id".to_string()));
    inserted
        .items
        .push(Item::Clip(clip(1.0, Some("same-id"))));
    inserted.items.push(Item::Gap(Gap::make_gap(2.0)));

    stack.add_track_at(inserted, 0);

    let ids = all_stack_ids(&stack);
    let unique: HashSet<_> = ids.iter().collect();
    assert_eq!(ids.len(), unique.len());
    assert_eq!(stack.children[0].items.len(), 1);
    assert!(matches!(stack.children[0].items[0], Item::Clip(_)));
}

#[test]
fn timeline_sanitize_uses_stack_timeline_id_repair() {
    let mut timeline = Timeline::default();
    let mut track = Track::new(TrackKind::Video, Some("duplicate".to_string()));
    track.items.push(Item::Clip(clip(1.0, Some("duplicate"))));
    timeline.tracks.children.push(track);

    timeline.sanitize();

    let ids = all_stack_ids(&timeline.tracks);
    let unique: HashSet<_> = ids.iter().collect();
    assert_eq!(ids.len(), unique.len());
}

#[test]
fn stack_sanitize_removes_dangling_sync_clips() {
    let mut linked = clip(2.0, Some("dangling"));
    set_sync_clips(&mut linked, 42);
    let mut track = Track::new(TrackKind::Video, Some("video".to_string()));
    track.items.push(Item::Clip(linked));

    let mut stack = Stack {
        children: vec![track],
        ..Stack::default()
    };

    stack.sanitize();

    assert_eq!(sync_clips_id(&stack.children[0].items[0]), None);
}

#[test]
fn stack_sanitize_keeps_non_dangling_sync_clips() {
    let mut video_clip = clip(2.0, Some("video"));
    let mut audio_clip = clip(2.0, Some("audio"));
    set_sync_clips(&mut video_clip, 42);
    set_sync_clips(&mut audio_clip, 42);

    let mut video = Track::new(TrackKind::Video, Some("video-track".to_string()));
    video.items.push(Item::Clip(video_clip));
    let mut audio = Track::new(TrackKind::Audio, Some("audio-track".to_string()));
    audio.items.push(Item::Clip(audio_clip));

    let mut stack = Stack {
        children: vec![audio, video],
        ..Stack::default()
    };

    stack.sanitize();

    assert_eq!(sync_clips_id(&stack.children[0].items[0]), Some(42));
    assert_eq!(sync_clips_id(&stack.children[1].items[0]), Some(42));
}

/// A clip whose active media lasts `media` seconds.
fn clip_with_media(duration: f64, media: f64, id: &str) -> Clip {
    let mut clip = clip(duration, Some(id));
    if let Some(MediaReference::ExternalReference {
        available_range, ..
    }) = clip.media_references.get_mut("DEFAULT_MEDIA")
    {
        *available_range = Some(TimeRange {
            otio_schema: "TimeRange.1".to_string(),
            start_time: RationalTime {
                otio_schema: "RationalTime.1".to_string(),
                rate: 1.0,
                value: 0.0,
            },
            duration: RationalTime {
                otio_schema: "RationalTime.1".to_string(),
                rate: 1.0,
                value: media,
            },
        });
    }
    clip
}

fn start_of(track: &Track, id: &str) -> f64 {
    let index = track
        .items
        .iter()
        .position(|item| item.get_id().as_deref() == Some(id))
        .unwrap_or_else(|| panic!("{id} is on the track"));
    track.start_time_of_item(index)
}

#[test]
fn stack_sanitize_shortening_a_clip_leaves_a_gap_and_moves_nothing() {
    let mut track = Track::new(TrackKind::Video, Some("video".to_string()));
    track.items.push(Item::Clip(clip_with_media(5.0, 3.0, "short")));
    track.items.push(Item::Clip(clip(2.0, Some("next"))));
    let mut stack = Stack {
        children: vec![track],
        ..Stack::default()
    };

    stack.sanitize();

    let track = &stack.children[0];
    assert_eq!(track.items[0].duration(), 3.0);
    assert!(matches!(track.items[1], Item::Gap(_)));
    assert_eq!(track.items[1].duration(), 2.0);
    assert_eq!(start_of(track, "next"), 5.0);
}

/// An audio clip copied from a video whose media has no length (a stock
/// clip not yet probed) is dropped by sanitize, and its video with it: synced
/// clips go together. Both leave their time as gaps, so the pairs after them
/// stay where they were, in sync.
#[test]
fn stack_sanitize_dropping_an_empty_audio_clip_keeps_its_partners_in_sync() {
    let mut video = Track::new(TrackKind::Video, Some("video".to_string()));
    let mut audio = Track::new(TrackKind::Audio, Some("audio".to_string()));
    for (index, (duration, media)) in [(4.0, 0.0), (3.5, 10.0), (3.5, 0.0), (3.5, 20.0)]
        .into_iter()
        .enumerate()
    {
        let link = index as i64 + 1;
        let mut v = clip(duration, None);
        set_sync_clips(&mut v, link);
        v.set_id(Some(format!("v{link}")));
        video.items.push(Item::Clip(v));
        let mut a = clip_with_media(duration, media, "a");
        set_sync_clips(&mut a, link);
        a.set_id(Some(format!("a{link}")));
        audio.items.push(Item::Clip(a));
    }
    let mut stack = Stack {
        children: vec![audio, video],
        ..Stack::default()
    };

    stack.sanitize();

    let (audio, video) = (&stack.children[0], &stack.children[1]);
    for link in [2, 4] {
        assert_eq!(
            start_of(audio, &format!("a{link}")),
            start_of(video, &format!("v{link}")),
            "a{link} stays under v{link}"
        );
    }
    for id in ["a1", "a3"] {
        assert!(audio.get_item_by_id(id).is_none(), "{id} has no media");
    }
    for id in ["v1", "v3"] {
        assert!(video.get_item_by_id(id).is_none(), "{id} goes with its sound");
    }
    assert_eq!(start_of(audio, "a2"), 4.0);
    assert_eq!(start_of(video, "v2"), 4.0);
    assert_eq!(start_of(audio, "a4"), 11.0);
    assert_eq!(start_of(video, "v4"), 11.0);
}
