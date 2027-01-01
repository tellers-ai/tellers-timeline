// Tests for the player's 3D clips: a `GeneratorReference.1` with
// `generator_kind` "Model3D" (video-player-js `core/model3d-clip.ts`). An
// uploaded model is named by `asset_id`; its `target_url` is resolved by the
// host and never saved.

use std::collections::HashMap;

use serde_json::json;
use tellers_timeline_core::*;

fn range() -> serde_json::Value {
    json!({
        "OTIO_SCHEMA": "TimeRange.1",
        "start_time": { "OTIO_SCHEMA": "RationalTime.1", "value": 0, "rate": 1 },
        "duration": { "OTIO_SCHEMA": "RationalTime.1", "value": 4, "rate": 1 }
    })
}

fn model_clip(id: &str, parameters: serde_json::Value) -> serde_json::Value {
    json!({
        "OTIO_SCHEMA": "Clip.2",
        "metadata": { "tellers.ai": { "timeline_id": id } },
        "source_range": range(),
        "active_media_reference_key": "DEFAULT_MEDIA",
        "media_references": { "DEFAULT_MEDIA": {
            "OTIO_SCHEMA": "GeneratorReference.1",
            "generator_kind": "Model3D",
            "parameters": parameters
        } }
    })
}

fn composite(children: Vec<serde_json::Value>) -> serde_json::Value {
    json!({
        "OTIO_SCHEMA": "Stack.1",
        "children": [{ "OTIO_SCHEMA": "Track.1", "kind": "Video", "children": children }]
    })
}

/// Model `m1` twice, `m2` inside a composite, a model on the net and a
/// primitive.
fn timeline() -> Timeline {
    serde_json::from_value(json!({
        "OTIO_SCHEMA": "Timeline.1",
        "tracks": {
            "OTIO_SCHEMA": "Stack.1",
            "children": [{
                "OTIO_SCHEMA": "Track.1",
                "kind": "Video",
                "children": [
                    model_clip("1", json!({ "asset_id": "m1", "spin_y": 45 })),
                    composite(vec![model_clip("2", json!({ "asset_id": " m2 " }))]),
                    model_clip("3", json!({ "asset_id": "m1" })),
                    model_clip("4", json!({ "url": "https://cdn.example/robot.glb" })),
                    model_clip("5", json!({ "primitive": "torus_knot" })),
                ]
            }]
        }
    }))
    .unwrap()
}

fn target_urls(timeline: &Timeline) -> Vec<Option<String>> {
    let mut urls = Vec::new();
    timeline.for_each_clip(&mut |clip| urls.push(clip.model3d_parameters().unwrap().target_url));
    urls
}

#[test]
fn reads_every_parameter_of_the_player() {
    let clip: Clip = serde_json::from_value(model_clip(
        "1",
        json!({
            "url": "/models/robot.glb",
            "primitive": "torus_knot",
            "color": "#ff0000", "metalness": 0.3, "roughness": 0.7,
            "rotation_y": 30, "spin_y": 45,
            "position_x": { "keyframes": [{ "t": 0, "v": -1 }, { "t": 2, "v": 1, "ease": "easeOut" }] },
            "scale": 1.5, "opacity": 0.8,
            "camera_orbit": 20, "camera_elevation": 10,
            "camera_distance": { "keyframes": [{ "t": 0, "v": 2.5 }, { "t": 1.5, "v": 1 }] },
            "fov": 50, "animation": "Walk", "animation_speed": 2, "animation_loop": false,
            "animation_offset": 0.5, "style": "edges", "line_color": "#00ff00",
            "environment": "none", "fit": false,
            "light_intensity": { "keyframes": [{ "t": 0, "v": 1.2 }, { "t": 2, "v": 0 }] },
            "recolors": [
                { "material": "Hair", "from": "#00f", "to": "#f00", "newer": 1,
                  "amount": { "keyframes": [{ "t": 0, "v": 0 }, { "t": 2, "v": 1 }] } },
                { "material": 2, "tolerance": 0.4, "to": "red" }
            ],
            "newer_player_key": { "kept": true }
        }),
    ))
    .unwrap();

    assert!(clip.is_model3d_clip());
    assert!(clip.is_generator_clip());
    assert!(!clip.is_text_clip());
    let p = clip.model3d_parameters().unwrap();
    assert_eq!(p.url.as_deref(), Some("/models/robot.glb"));
    assert_eq!(p.primitive, Some(Model3dPrimitive::TorusKnot));
    assert_eq!(p.rotation_y, Some(Animatable::Value(30.0)));
    assert_eq!(p.spin_y, Some(45.0));
    assert!(
        matches!(&p.position_x, Some(Animatable::Keyframes { keyframes }) if keyframes.len() == 2)
    );
    assert_eq!(
        p.animation,
        Some(Model3dAnimation::Name("Walk".to_string()))
    );
    assert_eq!(p.style, Some(Model3dStyle::Edges));
    assert_eq!(p.environment, Some(Model3dEnvironment::None));
    assert_eq!(p.fit, Some(false));
    assert!(matches!(
        p.light_intensity,
        Some(Animatable::Keyframes { .. })
    ));
    let recolors = p.recolors.as_ref().unwrap();
    assert_eq!(
        recolors[0].material,
        Some(Model3dMaterial::Name("Hair".to_string()))
    );
    assert_eq!(recolors[0].other.get("newer"), Some(&json!(1)));
    assert_eq!(recolors[1].material, Some(Model3dMaterial::Index(2)));
    assert_eq!(recolors[1].amount, None);
    assert_eq!(
        p.other.get("newer_player_key"),
        Some(&json!({ "kept": true }))
    );

    // A read-modify-write keeps every key as written.
    let mut edited = clip.clone();
    edited.set_model3d_parameters(&p).unwrap();
    assert_eq!(
        serde_json::to_value(edited.model3d_parameters().unwrap()).unwrap(),
        serde_json::to_value(&p).unwrap()
    );
}

#[test]
fn unknown_values_are_kept_and_read_as_the_player_draws_them() {
    let clip: Clip = serde_json::from_value(model_clip(
        "1",
        json!({ "primitive": "teapot", "style": "toon", "animation": false }),
    ))
    .unwrap();
    let p = clip.model3d_parameters().unwrap();
    assert_eq!(
        p.primitive.as_ref().unwrap().resolved(),
        Model3dPrimitive::Box
    );
    assert_eq!(p.style.as_ref().unwrap().resolved(), Model3dStyle::Solid);
    assert_eq!(p.animation, Some(Model3dAnimation::Other(json!(false))));
    let written = serde_json::to_value(&p).unwrap();
    assert_eq!(written["primitive"], "teapot");
    assert_eq!(written["style"], "toon");
    assert_eq!(written["animation"], false);
}

#[test]
fn new_clip_serializes_like_the_player_expects() {
    let mut parameters = Model3dParameters::with_asset("m1");
    parameters.spin_y = Some(30.0);
    parameters.animation = Some(Model3dAnimation::Index(1));
    let clip = Clip::new_model3d(5.0, &parameters, Some("Robot".to_string()), None).unwrap();
    let value = serde_json::to_value(&clip).unwrap();
    let reference = &value["media_references"]["DEFAULT_MEDIA"];
    assert_eq!(reference["OTIO_SCHEMA"], "GeneratorReference.1");
    assert_eq!(reference["generator_kind"], "Model3D");
    assert_eq!(
        reference["parameters"],
        json!({ "asset_id": "m1", "spin_y": 30.0, "animation": 1 })
    );
    assert_eq!(value["name"], "Robot");

    let primitive = Clip::new_model3d(
        2.0,
        &Model3dParameters::with_primitive(Model3dPrimitive::Sphere),
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&primitive).unwrap()["media_references"]["DEFAULT_MEDIA"]
            ["parameters"],
        json!({ "primitive": "sphere" })
    );
}

#[test]
fn parameters_are_validated() {
    let mut both = Model3dParameters::with_asset("m1");
    both.url = Some("https://cdn.example/a.glb".to_string());
    assert!(Clip::new_model3d(1.0, &both, None, None).is_err());
    assert!(Clip::new_model3d(1.0, &Model3dParameters::with_asset("  "), None, None).is_err());
    assert!(Clip::new_model3d(1.0, &Model3dParameters::with_url(""), None, None).is_err());

    for (field, value) in [
        ("metalness", 1.5),
        ("roughness", -0.1),
        ("fov", 2.0),
        ("light_intensity", -1.0),
    ] {
        let mut p = Model3dParameters::with_primitive(Model3dPrimitive::Box);
        match field {
            "metalness" => p.metalness = Some(value),
            "roughness" => p.roughness = Some(value),
            "fov" => p.fov = Some(value),
            _ => p.light_intensity = Some(Animatable::Value(value)),
        }
        let error = Clip::new_model3d(1.0, &p, None, None)
            .unwrap_err()
            .to_string();
        assert!(error.contains(field), "{error}");
    }

    let mut clip =
        Clip::new_model3d(1.0, &Model3dParameters::with_asset("m1"), None, None).unwrap();
    assert!(clip.set_model3d_parameters(&both).is_err());
    assert_eq!(
        clip.model3d_parameters().unwrap().asset_id.as_deref(),
        Some("m1")
    );
}

#[test]
fn light_keyframes_and_recolors_are_validated() {
    for (parameters, wanted) in [
        (
            json!({ "light_intensity": { "keyframes": [{ "t": 0, "v": 1 }, { "t": 1, "v": -1 }] } }),
            "light_intensity",
        ),
        (
            json!({ "recolors": [{ "to": " " }] }),
            "color it changes to",
        ),
        (
            json!({ "recolors": [{ "to": "red", "tolerance": 2 }] }),
            "tolerance",
        ),
        (
            json!({ "recolors": [{ "to": "red", "amount": 1.5 }] }),
            "amount",
        ),
    ] {
        let p: Model3dParameters = serde_json::from_value(parameters).unwrap();
        let error = p.validate().unwrap_err();
        assert!(error.contains(wanted), "{error}");
    }
}

#[test]
fn accessors_refuse_other_clips() {
    let text = Clip::new_text(1.0, &TextParameters::with_text("Hi"), None, None).unwrap();
    assert!(!text.is_model3d_clip());
    assert!(matches!(
        text.model3d_parameters(),
        Err(GeneratorError::WrongKind {
            expected: "Model3D",
            ..
        })
    ));
}

#[test]
fn uploaded_models_resolve_and_clear_their_target_urls() {
    let mut timeline = timeline();
    assert_eq!(
        timeline.model3d_asset_ids(),
        vec!["m1".to_string(), "m2".to_string()]
    );

    let urls = HashMap::from([
        (
            "m1".to_string(),
            "https://s3.example/m1.glb?sig=1".to_string(),
        ),
        (
            "m2".to_string(),
            " https://s3.example/m2.glb?sig=2 ".to_string(),
        ),
        ("unused".to_string(), "https://s3.example/x.glb".to_string()),
    ]);
    assert_eq!(timeline.set_model3d_target_urls(&urls), 3);
    assert_eq!(
        target_urls(&timeline),
        vec![
            Some("https://s3.example/m1.glb?sig=1".to_string()),
            Some("https://s3.example/m2.glb?sig=2".to_string()),
            Some("https://s3.example/m1.glb?sig=1".to_string()),
            None,
            None,
        ]
    );
    // A model on the net keeps its url; nothing is resolved for it.
    let mut kept_url = None;
    timeline.for_each_clip(&mut |clip| {
        if let Some(url) = clip.model3d_parameters().unwrap().url {
            kept_url = Some(url);
        }
    });
    assert_eq!(kept_url.as_deref(), Some("https://cdn.example/robot.glb"));

    // An empty URL is ignored.
    assert_eq!(timeline.set_model3d_target_url("m1", "  "), 0);

    assert_eq!(timeline.clear_model3d_target_urls(), 3);
    assert_eq!(target_urls(&timeline), vec![None; 5]);
    assert_eq!(
        timeline.model3d_asset_ids(),
        vec!["m1".to_string(), "m2".to_string()]
    );
}

#[test]
fn clear_target_urls_strips_resolved_models_too() {
    let mut timeline = timeline();
    timeline.set_model3d_target_url("m2", "https://s3.example/m2.glb");
    timeline.set_model3d_target_url("m1", "https://s3.example/m1.glb");
    timeline.clear_target_urls();
    assert_eq!(target_urls(&timeline), vec![None; 5]);

    // An item's own clear covers a 3D clip inside a composite.
    let mut timeline = self::timeline();
    timeline.set_model3d_target_url("m2", "https://s3.example/m2.glb");
    let mut item = timeline.tracks.children[0].items[1].clone();
    item.clear_target_urls();
    assert!(!serde_json::to_string(&item).unwrap().contains("s3.example"));
}

#[test]
fn changing_the_model_drops_the_previous_target_url() {
    let mut clip =
        Clip::new_model3d(1.0, &Model3dParameters::with_asset("m1"), None, None).unwrap();
    clip.active_media_reference_mut()
        .unwrap()
        .set_model3d_target_url("https://s3.example/m1.glb");

    // Editing another parameter keeps the resolved URL.
    let mut p = clip.model3d_parameters().unwrap();
    p.spin_y = Some(10.0);
    clip.set_model3d_parameters(&p).unwrap();
    assert_eq!(
        clip.model3d_parameters().unwrap().target_url.as_deref(),
        Some("https://s3.example/m1.glb")
    );

    // Switching to another uploaded model drops it.
    p.asset_id = Some("m2".to_string());
    clip.set_model3d_parameters(&p).unwrap();
    assert_eq!(clip.model3d_parameters().unwrap().target_url, None);

    // So does switching to a primitive.
    clip.active_media_reference_mut()
        .unwrap()
        .set_model3d_target_url("https://s3.example/m2.glb");
    let mut p = clip.model3d_parameters().unwrap();
    p.asset_id = None;
    p.primitive = Some(Model3dPrimitive::Cone);
    clip.set_model3d_parameters(&p).unwrap();
    assert_eq!(clip.model3d_parameters().unwrap().target_url, None);

    // A primitive takes no resolved URL.
    assert!(!clip
        .active_media_reference_mut()
        .unwrap()
        .set_model3d_target_url("https://s3.example/x.glb"));
}

#[test]
fn round_trips_through_timeline_json() {
    let timeline = timeline();
    let json = serde_json::to_string(&timeline).unwrap();
    let parsed: Timeline = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed.model3d_asset_ids(), timeline.model3d_asset_ids());
    let parameters = |timeline: &Timeline| {
        let mut all = Vec::new();
        timeline.for_each_clip(&mut |clip| all.push(clip.model3d_parameters().unwrap()));
        all
    };
    assert_eq!(parameters(&parsed), parameters(&timeline));
}
