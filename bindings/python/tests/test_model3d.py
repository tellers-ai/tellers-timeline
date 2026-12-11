"""Tests for 3D clips: a `Model3D` generator drawing an uploaded model
(`asset_id`, resolved into `target_url` by the host), a model on the net
(`url`) or a primitive."""
import json

import pytest

from tellers_timeline import Clip, MediaReference, Timeline


def media_ref(clip: Clip) -> dict:
    return json.loads(clip.to_json())["media_references"]["DEFAULT_MEDIA"]


def model_clip(parameters: dict) -> dict:
    return json.loads(Clip.new_model3d(4.0, parameters).to_json())


def timeline() -> Timeline:
    def range_(seconds: float) -> dict:
        def time(value: float) -> dict:
            return {"OTIO_SCHEMA": "RationalTime.1", "rate": 1, "value": value}

        return {"OTIO_SCHEMA": "TimeRange.1", "start_time": time(0), "duration": time(seconds)}

    composite = {
        "OTIO_SCHEMA": "Stack.1",
        "children": [{"OTIO_SCHEMA": "Track.1", "kind": "Video", "children": [model_clip({"asset_id": "m2"})]}],
    }
    return Timeline.parse_json(
        json.dumps(
            {
                "OTIO_SCHEMA": "Timeline.1",
                "tracks": {
                    "OTIO_SCHEMA": "Stack.1",
                    "children": [
                        {
                            "OTIO_SCHEMA": "Track.1",
                            "kind": "Video",
                            "children": [
                                model_clip({"asset_id": "m1", "spin_y": 45}),
                                composite,
                                model_clip({"url": "https://cdn.example/robot.glb"}),
                                model_clip({"primitive": "sphere"}),
                            ],
                        }
                    ],
                },
            }
        )
    )


def test_new_model3d_clip_writes_the_player_shape():
    clip = Clip.new_model3d(
        5.0,
        {
            "asset_id": "m1",
            "spin_y": 30,
            "camera_distance": {"keyframes": [{"t": 0, "v": 2.5, "ease": "easeOut"}, {"t": 1.5, "v": 1}]},
            "animation": "Walk",
            "style": "edges",
        },
        name="Robot",
    )
    assert clip.is_model3d_clip()
    assert not clip.is_text_clip()
    ref = media_ref(clip)
    assert ref["OTIO_SCHEMA"] == "GeneratorReference.1"
    assert ref["generator_kind"] == "Model3D"
    assert ref["parameters"] == {
        "asset_id": "m1",
        "spin_y": 30.0,
        "camera_distance": {"keyframes": [{"t": 0.0, "v": 2.5, "ease": "easeOut"}, {"t": 1.5, "v": 1.0}]},
        "animation": "Walk",
        "style": "edges",
    }

    params = clip.get_model3d_parameters()
    params.update({"rotation_x": 15, "environment": "none"})
    clip.set_model3d_parameters(params)
    assert clip.get_model3d_parameters()["environment"] == "none"
    assert media_ref(clip)["parameters"]["rotation_x"] == 15.0


def test_reference_and_unknown_keys():
    ref = MediaReference.create_model3d_reference({"primitive": "torus_knot", "newer_key": [1, 2]})
    assert ref.is_model3d_generator()
    assert ref.get_generator_kind() == "Model3D"
    assert ref.get_model3d_parameters() == {"primitive": "torus_knot", "newer_key": [1, 2]}


def test_invalid_parameters_raise():
    with pytest.raises(ValueError):
        Clip.new_model3d(1.0, {"asset_id": "m1", "url": "https://cdn.example/a.glb"})
    with pytest.raises(ValueError):
        Clip.new_model3d(1.0, {"primitive": "box", "metalness": 2})
    with pytest.raises(ValueError):
        Clip.new_model3d(1.0, {"primitive": "box", "fov": 1})
    with pytest.raises(ValueError):
        Clip.new_text(1.0, {"text": "x"}).get_model3d_parameters()


def test_uploaded_models_resolve_and_are_stripped():
    tl = timeline()
    assert tl.model3d_asset_ids() == ["m1", "m2"]
    assert tl.set_model3d_target_urls({"m1": "https://s3.example/m1.glb?sig", "m2": "https://s3.example/m2.glb"}) == 2
    served = tl.to_json()
    assert "https://s3.example/m1.glb?sig" in served
    assert "https://s3.example/m2.glb" in served
    assert "https://cdn.example/robot.glb" in served

    tl.clear_target_urls()
    saved = tl.to_json()
    assert "s3.example" not in saved
    assert "https://cdn.example/robot.glb" in saved
    assert tl.model3d_asset_ids() == ["m1", "m2"]

    assert tl.set_model3d_target_url("m2", "https://s3.example/m2.glb") == 1
    assert tl.clear_model3d_target_urls() == 1
