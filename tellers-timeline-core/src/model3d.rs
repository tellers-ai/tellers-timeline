//! 3D clips: a `GeneratorReference.1` whose `generator_kind` is `"Model3D"`.
//!
//! The player (`video-player-js`, `core/model3d-clip.ts`) draws a glTF model
//! or a built-in primitive with three.js, full frame and placed like a video
//! clip by the clip's effects. Its object, camera and light, and changes to
//! its colors, are keyframable, in seconds from the clip's start.
//!
//! The model is one of:
//!
//! - `url`: a `.glb` / `.gltf` file on the net, loaded as written;
//! - `asset_id`: an uploaded model. Like an uploaded font's, its `target_url`
//!   is resolved from the asset by the host (list the ids with
//!   [`Timeline::model3d_asset_ids`], set them with
//!   [`Timeline::set_model3d_target_urls`]) and stripped by
//!   [`Timeline::clear_target_urls`], so an ephemeral (presigned) URL is never
//!   saved. The player reads `target_url` for a model with an `asset_id`;
//! - neither: the `primitive` is drawn.
//!
//! ```json
//! { "OTIO_SCHEMA": "GeneratorReference.1", "generator_kind": "Model3D",
//!   "parameters": { "asset_id": "a1b2", "animation": "Walk", "spin_y": 45,
//!     "camera_distance": { "keyframes": [{ "t": 0, "v": 2.5 }, { "t": 1.5, "v": 1 }] } } }
//! ```

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::generators::{generator_reference, lenient_str_enum, to_object, Extra, GeneratorError};
use crate::{Animatable, Clip, MediaReference, Seconds, TimeRange, Timeline};

pub const MODEL3D_GENERATOR_KIND: &str = "Model3D";

/// Key of the resolved URL of an uploaded model, in the generator's
/// `parameters`.
pub const MODEL3D_TARGET_URL_KEY: &str = "target_url";

lenient_str_enum! {
    /// The object drawn when the clip has no model.
    Model3dPrimitive (default Box) {
        Box => "box",
        Sphere => "sphere",
        Cylinder => "cylinder",
        Cone => "cone",
        Torus => "torus",
        TorusKnot => "torus_knot",
        Icosahedron => "icosahedron",
        Plane => "plane",
    }
}

lenient_str_enum! {
    /// `solid` draws the object lit; `edges` as a technical drawing (outline
    /// and creases, hidden lines removed); `wireframe` every triangle's sides.
    Model3dStyle (default Solid) {
        Solid => "solid",
        Edges => "edges",
        Wireframe => "wireframe",
    }
}

lenient_str_enum! {
    /// `studio` lights the object with a soft room shiny materials reflect;
    /// `none` keeps a key light and a fill only.
    Model3dEnvironment (default Studio) {
        Studio => "studio",
        None => "none",
    }
}

/// The model's animation to play: its index, or its name (`"none"` plays
/// none). Any other value is kept as written; the player plays the first.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(untagged)]
pub enum Model3dAnimation {
    Index(u64),
    Name(String),
    Other(serde_json::Value),
}

/// A material of the model: its index in the file, or its name. Any other
/// value is kept as written; the player skips the recolor.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(untagged)]
pub enum Model3dMaterial {
    Index(u64),
    Name(String),
    Other(serde_json::Value),
}

/// A change of one of the model's colors that keeps its light and dark.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Model3dRecolor {
    /// The material to recolor (all of them).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub material: Option<Model3dMaterial>,
    /// The CSS color to replace, in any brightness (all the material's
    /// colors).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// How far from `from` a color still counts, 0 to 1 (0.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tolerance: Option<f64>,
    /// The new CSS color.
    pub to: String,
    /// 0 leaves the model as it is, 1 recolors it fully (1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<serde_json::Value>")]
    pub amount: Option<Animatable>,
    #[serde(flatten)]
    pub other: Extra,
}

/// `parameters` of a `generator_kind: "Model3D"` reference. The object is
/// centred and scaled to a sphere of radius 1 (`fit`): x to the right, y up,
/// z towards the camera, angles in degrees. Keyframable values are a number
/// or `{ "keyframes": [{ "t", "v", "ease"? }] }`, `t` in seconds from the
/// clip's start.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq, Default)]
pub struct Model3dParameters {
    /// A `.glb` or `.gltf` file on the net. Not with `asset_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// An uploaded model. Not with `url`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
    /// The resolved URL of `asset_id`, set by the host before playing and
    /// never saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_url: Option<String>,
    /// Drawn without a model (`box`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primitive: Option<Model3dPrimitive>,
    /// The primitive's CSS color (`#c8ccd4`); a model keeps its materials.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// The primitive's, 0 to 1 (0.1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metalness: Option<f64>,
    /// The primitive's, 0 to 1 (0.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roughness: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<serde_json::Value>")]
    pub rotation_x: Option<Animatable>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<serde_json::Value>")]
    pub rotation_y: Option<Animatable>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<serde_json::Value>")]
    pub rotation_z: Option<Animatable>,
    /// Degrees per second added to `rotation_x`: a turntable (0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spin_x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spin_y: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spin_z: Option<f64>,
    /// In radii (0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<serde_json::Value>")]
    pub position_x: Option<Animatable>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<serde_json::Value>")]
    pub position_y: Option<Animatable>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<serde_json::Value>")]
    pub position_z: Option<Animatable>,
    /// (1)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<serde_json::Value>")]
    pub scale: Option<Animatable>,
    /// 0 to 1 (1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<serde_json::Value>")]
    pub opacity: Option<Animatable>,
    /// The camera's turn around the object, from the front towards its
    /// right side (0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<serde_json::Value>")]
    pub camera_orbit: Option<Animatable>,
    /// The camera's height above the object's equator, -89 to 89 (0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<serde_json::Value>")]
    pub camera_elevation: Option<Animatable>,
    /// 1 frames the whole object, smaller is closer (1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<serde_json::Value>")]
    pub camera_distance: Option<Animatable>,
    /// The camera's vertical field of view, 5 to 120 (35).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fov: Option<f64>,
    /// The model's animation (the first one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub animation: Option<Model3dAnimation>,
    /// (1)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub animation_speed: Option<f64>,
    /// (true)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub animation_loop: Option<bool>,
    /// Seconds of the animation already played at the clip's start (0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub animation_offset: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<Model3dStyle>,
    /// The CSS color of the `edges` and `wireframe` lines (`#ffffff`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<Model3dEnvironment>,
    /// Scales the lighting, at least 0 (1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<serde_json::Value>")]
    pub light_intensity: Option<Animatable>,
    /// Color changes of the model, applied in order (none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recolors: Option<Vec<Model3dRecolor>>,
    /// `false` keeps the model's own size and origin (true).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fit: Option<bool>,
    #[serde(flatten)]
    pub other: Extra,
}

fn values_of(value: &Animatable) -> Vec<f64> {
    match value {
        Animatable::Value(v) => vec![*v],
        Animatable::Keyframes { keyframes } => keyframes.iter().map(|k| k.v).collect(),
    }
}

fn non_empty(value: &Option<String>) -> Option<&str> {
    value.as_deref().map(str::trim).filter(|v| !v.is_empty())
}

impl Model3dParameters {
    /// An uploaded model.
    pub fn with_asset(asset_id: impl Into<String>) -> Self {
        Model3dParameters {
            asset_id: Some(asset_id.into()),
            ..Default::default()
        }
    }

    /// A model file on the net.
    pub fn with_url(url: impl Into<String>) -> Self {
        Model3dParameters {
            url: Some(url.into()),
            ..Default::default()
        }
    }

    /// A built-in primitive.
    pub fn with_primitive(primitive: Model3dPrimitive) -> Self {
        Model3dParameters {
            primitive: Some(primitive),
            ..Default::default()
        }
    }

    /// The uploaded model's asset id, trimmed; `None` when unset or empty.
    pub fn model_asset_id(&self) -> Option<&str> {
        non_empty(&self.asset_id)
    }

    /// Checks what the schema says beyond types: one model source at most,
    /// and the bounded numbers in range.
    pub fn validate(&self) -> Result<(), String> {
        if self.url.is_some() && self.asset_id.is_some() {
            return Err("a 3D clip takes url or asset_id, not both".to_string());
        }
        if self.url.is_some() && non_empty(&self.url).is_none() {
            return Err("url must not be empty".to_string());
        }
        if self.asset_id.is_some() && self.model_asset_id().is_none() {
            return Err("asset_id must not be empty".to_string());
        }
        let in_range = |name: &str, value: Option<f64>, min: f64, max: f64| match value {
            Some(v) if !(v.is_finite() && v >= min && v <= max) => {
                Err(format!("{name} must be between {min} and {max}, got {v}"))
            }
            _ => Ok(()),
        };
        in_range("metalness", self.metalness, 0.0, 1.0)?;
        in_range("roughness", self.roughness, 0.0, 1.0)?;
        in_range("fov", self.fov, 5.0, 120.0)?;
        for v in self.light_intensity.iter().flat_map(values_of) {
            in_range("light_intensity", Some(v), 0.0, f64::MAX)?;
        }
        for recolor in self.recolors.iter().flatten() {
            if recolor.to.trim().is_empty() {
                return Err("a recolor needs the color it changes to".to_string());
            }
            in_range("tolerance", recolor.tolerance, 0.0, 1.0)?;
            for v in recolor.amount.iter().flat_map(values_of) {
                in_range("amount", Some(v), 0.0, 1.0)?;
            }
        }
        for (name, value) in [
            ("spin_x", self.spin_x),
            ("spin_y", self.spin_y),
            ("spin_z", self.spin_z),
            ("animation_speed", self.animation_speed),
            ("animation_offset", self.animation_offset),
        ] {
            if let Some(v) = value {
                if !v.is_finite() {
                    return Err(format!("{name} must be a finite number, got {v}"));
                }
            }
        }
        Ok(())
    }
}

impl MediaReference {
    pub fn is_model3d_generator(&self) -> bool {
        self.generator_kind().map(String::as_str) == Some(MODEL3D_GENERATOR_KIND)
    }

    /// A `generator_kind: "Model3D"` reference.
    pub fn new_model3d(
        parameters: &Model3dParameters,
        name: Option<String>,
    ) -> Result<Self, GeneratorError> {
        parameters.validate().map_err(GeneratorError::Invalid)?;
        Ok(generator_reference(
            MODEL3D_GENERATOR_KIND,
            to_object(parameters)?,
            name,
        ))
    }

    /// The typed parameters of a Model3D generator.
    pub fn model3d_parameters(&self) -> Result<Model3dParameters, GeneratorError> {
        let object = self.generator_object(MODEL3D_GENERATOR_KIND)?;
        serde_json::from_value(serde_json::Value::Object(object.clone()))
            .map_err(|e| GeneratorError::Invalid(e.to_string()))
    }

    /// Replaces the parameters of a Model3D generator; keys the struct keeps
    /// in `other` are written back as they are. Changing the model's
    /// `asset_id` drops the `target_url` resolved for the previous one, unless
    /// `parameters` brings a new one.
    pub fn set_model3d_parameters(
        &mut self,
        parameters: &Model3dParameters,
    ) -> Result<(), GeneratorError> {
        parameters.validate().map_err(GeneratorError::Invalid)?;
        let previous = self.model3d_parameters().ok();
        let mut parameters = parameters.clone();
        if let Some(previous) = previous {
            if previous.model_asset_id() != parameters.model_asset_id()
                && previous.target_url == parameters.target_url
            {
                parameters.target_url = None;
            }
        }
        if parameters.model_asset_id().is_none() {
            parameters.target_url = None;
        }
        let object = to_object(&parameters)?;
        *self.generator_object_mut(MODEL3D_GENERATOR_KIND)? = object;
        Ok(())
    }

    /// The asset id of the uploaded model a Model3D generator draws.
    pub fn model3d_asset_id(&self) -> Option<&str> {
        let object = self.generator_object(MODEL3D_GENERATOR_KIND).ok()?;
        object
            .get("asset_id")?
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
    }

    /// Set the resolved `target_url` of a Model3D generator drawing an
    /// uploaded model. Returns whether it was set.
    pub fn set_model3d_target_url(&mut self, url: &str) -> bool {
        let url = url.trim();
        if url.is_empty() || self.model3d_asset_id().is_none() {
            return false;
        }
        match self.generator_object_mut(MODEL3D_GENERATOR_KIND) {
            Ok(object) => {
                object.insert(
                    MODEL3D_TARGET_URL_KEY.to_string(),
                    serde_json::Value::String(url.to_string()),
                );
                true
            }
            Err(_) => false,
        }
    }

    /// Remove the `target_url` of a Model3D generator, keeping its asset id.
    /// Returns whether it had one.
    pub fn clear_model3d_target_url(&mut self) -> bool {
        match self.generator_object_mut(MODEL3D_GENERATOR_KIND) {
            Ok(object) => object.remove(MODEL3D_TARGET_URL_KEY).is_some(),
            Err(_) => false,
        }
    }
}

impl Clip {
    /// A clip of `duration` seconds playing a Model3D generator.
    pub fn new_model3d(
        duration: Seconds,
        parameters: &Model3dParameters,
        name: Option<String>,
        id: Option<String>,
    ) -> Result<Self, GeneratorError> {
        let reference = MediaReference::new_model3d(parameters, Some("3D model".to_string()))?;
        Ok(Clip::new_single_media_reference(
            TimeRange::new(duration, 0.0),
            reference,
            name,
            id,
        ))
    }

    pub fn is_model3d_clip(&self) -> bool {
        self.active_reference()
            .is_ok_and(MediaReference::is_model3d_generator)
    }

    pub fn model3d_parameters(&self) -> Result<Model3dParameters, GeneratorError> {
        self.active_reference()?.model3d_parameters()
    }

    pub fn set_model3d_parameters(
        &mut self,
        parameters: &Model3dParameters,
    ) -> Result<(), GeneratorError> {
        self.active_reference_mut()?
            .set_model3d_parameters(parameters)
    }
}

impl Timeline {
    /// Every distinct asset id of the uploaded models the 3D clips draw
    /// (each clip's active reference, clips inside composites included), in
    /// timeline order: the ids to resolve for
    /// [`Timeline::set_model3d_target_urls`].
    pub fn model3d_asset_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        self.for_each_clip(&mut |clip| {
            if let Some(id) = clip
                .active_reference()
                .ok()
                .and_then(MediaReference::model3d_asset_id)
            {
                if !ids.iter().any(|known| known == id) {
                    ids.push(id.to_string());
                }
            }
        });
        ids
    }

    /// Set the `target_url` of every 3D clip whose uploaded model's asset id
    /// is in `urls` (asset id → URL). Empty URLs and unknown ids are ignored.
    /// Returns how many clips were updated.
    pub fn set_model3d_target_urls(&mut self, urls: &HashMap<String, String>) -> usize {
        let mut updated = 0;
        self.for_each_clip_mut(&mut |clip| {
            let Ok(reference) = clip.active_reference_mut() else {
                return;
            };
            let Some(url) = reference
                .model3d_asset_id()
                .and_then(|id| urls.get(id))
                .cloned()
            else {
                return;
            };
            if reference.set_model3d_target_url(&url) {
                updated += 1;
            }
        });
        updated
    }

    /// [`Timeline::set_model3d_target_urls`] for the single asset `asset_id`.
    pub fn set_model3d_target_url(&mut self, asset_id: &str, url: &str) -> usize {
        let urls = HashMap::from([(asset_id.trim().to_string(), url.to_string())]);
        self.set_model3d_target_urls(&urls)
    }

    /// Remove the `target_url` of every 3D clip's references, keeping the
    /// asset ids. Returns how many had one. [`Timeline::clear_target_urls`]
    /// does this along with the media references, effects and fonts.
    pub fn clear_model3d_target_urls(&mut self) -> usize {
        let mut cleared = 0;
        self.for_each_clip_mut(&mut |clip| {
            for reference in clip.media_references.values_mut() {
                if reference.clear_model3d_target_url() {
                    cleared += 1;
                }
            }
        });
        cleared
    }
}
