//! Animation: curves and layers into clips of keyframe tracks.
//!
//! Ported from `legacy/src/lib/io/fbx/AnimationParser.ts`.
//!
//! FBX stores animation as four connected object kinds. An `AnimationCurve`
//! holds the keys for a single axis. An `AnimationCurveNode` groups the three
//! axes of one channel (`T`, `R`, `S`) and connects to the Model it drives. An
//! `AnimationLayer` collects curve nodes, and an `AnimationStack` is the clip.
//!
//! # Why the rotation path is the whole difficulty
//!
//! A rotation channel is stored as three independent Euler curves in degrees.
//! Turning them into quaternions means composing in the node's Euler order,
//! premultiplying its `PreRotation`, postmultiplying the inverse of its
//! `PostRotation`, and then unrolling sign flips so the track interpolates the
//! short way. Every one of those steps produces a smooth, unit-length,
//! entirely plausible track when it is wrong — so `tests/fbx_animation.rs`
//! diffs against the legacy's own output rather than checking properties.
//!
//! **43 of the 52 animated models in the reference rig carry a `PreRotation`.**
//!
//! # What the corpus does not exercise
//!
//! Measured over 8 Mixamo exports: no `PostRotation`, no scale or morph
//! channel, no curve node missing an axis, no two axes of a node disagreeing
//! in length, and no rotation step of 180° or more — so the sub-keyframe
//! interpolation below never fires on real data. Those paths are implemented
//! because other exporters produce them, and are covered synthetically.
//!
//! **Morph channels are the exception: they are counted, not parsed.** A
//! `DeformPercent` track drives a blend-shape weight, which needs the morph
//! target list from the geometry — and no geometry in this project carries
//! one yet. Rather than parse it into something with nowhere to go, the
//! channel is reported in [`AnimationReport::morph_channels_skipped`] so a
//! file that loses expression animation says so.

use crate::fbx::binary::FbxProperty;
use crate::fbx::dom::{Object, Scene};
use crate::fbx::model::ModelTree;
use crate::fbx::transform::EulerOrder;
use glam::{DQuat, DVec3};
use std::collections::{HashMap, HashSet};

/// Most keys one curve may carry.
///
/// The count comes from the file: a `KeyTime` array is bounded only by the
/// reader's 256 MB per-property inflate ceiling, which is 32 million keys, and
/// a few kilobytes of deflate can ask for a million. Even the linear matching below
/// would then allocate and walk millions of keys per axis per track. A minute
/// of animation at 120 fps is 7,200 keys; a quarter of a million is four hours
/// of it, and past that the file is not an animation.
const MAX_KEYS_PER_CURVE: usize = 262_144;

/// Most sub-keys one large rotation step may be split into.
///
/// The step count comes from a degree delta read straight out of the file, so
/// it is attacker-controlled: 1e7 degrees asks for 55,557 keys, and an
/// infinity saturates the float-to-int cast to `usize::MAX`, which is a loop
/// that never ends. 1024 sub-keys covers a rotation of 512 turns between two
/// adjacent keys, which is already far past anything an animation contains.
const MAX_SUBDIVISION: usize = 1024;

/// Most keys one scene may gain from [`pieces`]: about five minutes of a hundred
/// joints eased on every axis, or 128 MB. A crafted file could ask for 11 GB.
pub(crate) const MAX_ADDED_KEYS: usize = 1 << 23;

/// FBX counts time in units of 1/46186158000 of a second.
///
/// The constant is exact, not a rounding: it is 46186158000 = 2^4 × 3^4 × 5^3
/// × 7 × 11 × 13 × 17 × 19 × 23 × 29 × 31 × 37, chosen so every common frame
/// rate divides it evenly.
pub const FBX_TIME_UNIT: f64 = 46_186_158_000.0;

/// Converts an FBX key time to seconds.
pub fn seconds(fbx_time: i64) -> f64 {
    fbx_time as f64 / FBX_TIME_UNIT
}

/// What kind of value a track carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    /// Three floats per key.
    Position,
    /// Four floats per key, xyzw.
    Quaternion,
    /// Three floats per key.
    Scale,
}

impl TrackKind {
    /// Floats per key.
    pub fn stride(self) -> usize {
        match self {
            Self::Quaternion => 4,
            _ => 3,
        }
    }
}

/// One animated property of one Model.
#[derive(Debug, Clone)]
pub struct Track {
    /// The Model this drives.
    pub model: i64,
    /// Which property.
    pub kind: TrackKind,
    /// Key times in seconds.
    pub times: Vec<f32>,
    /// `times.len() * kind.stride()` values.
    pub values: Vec<f32>,
}

/// One animation clip, from an `AnimationStack`.
#[derive(Debug, Clone)]
pub struct Clip {
    /// The stack's name, e.g. `mixamo.com`.
    pub name: String,
    /// Longest track end time, in seconds. Zero when there are no tracks.
    pub duration: f64,
    /// Tracks in layer-connection order.
    pub tracks: Vec<Track>,
}

/// What parsing had to drop.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AnimationReport {
    /// Curves connected to nothing, or to a node that is not a curve node.
    ///
    /// **153 of the reference rig's 315 curves** are exactly this — an
    /// ordinary property of Mixamo exports, not a defect, which is why it is
    /// counted rather than warned about.
    pub unattached_curves: usize,
    /// Curve nodes in a layer that name no Model, so they drive nothing.
    pub curve_nodes_without_model: usize,
    /// Curve nodes whose Model is not in the scene.
    pub curve_nodes_with_missing_model: usize,
    /// Channels dropped for having no curve on any axis.
    pub empty_channels: usize,
    /// Morph (`DeformPercent`) channels, which this does not yet parse.
    ///
    /// Counted rather than ignored: a file whose facial animation vanished
    /// would otherwise load looking complete.
    pub morph_channels_skipped: usize,
    /// Curves truncated at [`MAX_KEYS_PER_CURVE`].
    pub curves_over_key_limit: usize,
    /// Keys dropped for holding a value that is not finite.
    ///
    /// A NaN or infinite Euler angle cannot become a quaternion — it becomes a
    /// NaN one, which spreads into every vertex the bone touches and surfaces
    /// as the mesh disappearing, a long way from the cause.
    pub non_finite_keys: usize,
    /// Rotation channels left with no usable key at all.
    pub channels_without_a_usable_key: usize,
    /// Rotation steps whose subdivision hit [`MAX_SUBDIVISION`].
    ///
    /// The step count comes from a degree delta in the file, so it is bounded
    /// rather than trusted.
    pub subdivisions_capped: usize,
    /// One if [`MAX_ADDED_KEYS`] ran out, leaving later eased curves straight.
    pub easing_cut_short: usize,
    /// Animation layers beyond the first in a stack, which are not applied.
    ///
    /// FBX allows a stack to blend several layers; the legacy takes the first
    /// and warns. Applying them all would double-transform every bone the
    /// layers share, so this matches the legacy and counts what it skipped.
    pub extra_layers_skipped: usize,
    /// Curves whose `KeyTime` and `KeyValueFloat` arrays disagreed in length.
    ///
    /// Truncated to the shorter, so a key always has both a time and a value.
    /// Without this a short value array indexes out of bounds while sampling —
    /// a panic reached straight from file content.
    pub mismatched_curve_arrays: usize,
}

/// One axis of one channel.
#[derive(Debug, Clone, Default)]
struct Curve {
    times: Vec<f64>,
    values: Vec<f64>,
}

/// The three axes of one channel of one Model.
#[derive(Debug, Clone, Default)]
struct CurveNode {
    channel: Channel,
    axes: [Option<Curve>; 3],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Channel {
    Translation,
    #[default]
    Rotation,
    Scale,
}

impl CurveNode {
    fn is_empty(&self) -> bool {
        self.axes.iter().all(Option::is_none)
    }
}

/// Reads every clip in the scene.
pub fn parse_all(scene: &Scene, models: &ModelTree) -> (Vec<Clip>, AnimationReport) {
    parse(scene, models, false)
}

/// [`parse_all`], with each clip's times counted from its own first key if `rebase`.
fn parse(scene: &Scene, models: &ModelTree, rebase: bool) -> (Vec<Clip>, AnimationReport) {
    let mut report = AnimationReport::default();
    let nodes = curve_nodes(scene, &mut report);

    // Stack order is the clip order, and it is ascending object id.
    //
    // That matches the legacy for every id below 2^32, because JavaScript
    // enumerates integer-like object keys in that range numerically. Above it
    // the key stops being an array index and V8 falls back to insertion order,
    // so a file with very large object ids would give the legacy file order
    // and this port id order. Ascending id is kept regardless: it is the
    // deterministic choice, and the alternative depends on how the file
    // happened to be written. The reference rig's stacks are 477116448 and
    // 485299280, both well under the limit, so no fixture can see this.
    let clips: Vec<Clip> = scene
        .objects_of_kind("AnimationStack")
        .into_iter()
        .map(|stack| {
            // Only the FIRST layer, matching the legacy. FBX lets a stack
            // blend several layers with per-layer weights and blend modes;
            // applying them all here would emit two tracks for the same bone
            // and property in one clip, which a player either double-applies
            // or resolves arbitrarily. Skipped layers are counted rather than
            // silently ignored.
            // An empty layer has nothing to apply or to skip.
            let mut layers = scene.children_of(stack.id, Some("AnimationLayer"));
            layers.retain(|&l| !scene.children_of(l, Some("AnimationCurveNode")).is_empty());
            report.extra_layers_skipped += layers.len().saturating_sub(1);
            let tracks: Vec<Track> = layers
                .first()
                .map(|&layer| layer_tracks(scene, models, &nodes, layer, rebase, &mut report))
                .unwrap_or_default();
            // three.js passes duration -1 and lets AnimationClip.resetDuration
            // take the longest track's last key; an empty clip gets zero.
            let duration = tracks
                .iter()
                .filter_map(|t| t.times.last())
                .fold(0.0f64, |acc, &t| acc.max(f64::from(t)));
            Clip {
                name: stack.name.clone(),
                duration,
                tracks,
            }
        })
        .collect();
    (clips, report)
}

/// The clips a player can be offered: each moves something, starts at zero, and
/// has a name of its own, because the app picks clips by name.
pub fn playable(scene: &Scene, models: &ModelTree) -> (Vec<Clip>, AnimationReport) {
    let (mut clips, report) = parse(scene, models, true);
    let mut taken = HashSet::new();
    for (i, clip) in clips.iter_mut().enumerate() {
        clip.tracks.retain(|t| !t.times.is_empty());
        if clip.tracks.is_empty() {
            continue;
        }
        if clip.name.is_empty() {
            clip.name = "Take".into();
        }
        let (name, mut n) = (clip.name.clone(), i + 1);
        while !taken.insert(clip.name.clone()) {
            clip.name = format!("{name} ({n})");
            n += 1;
        }
    }
    clips.retain(|c| !c.tracks.is_empty());
    (clips, report)
}

/// Reads the curve nodes and attaches each curve to its axis.
/// Classifies one `AnimationCurveNode` object into its `(id, CurveNode)`, or
/// `None` when it is a morph channel or names no `T`/`R`/`S` channel.
fn classify_curve_node(object: &Object, report: &mut AnimationReport) -> Option<(i64, CurveNode)> {
    // The name is the channel: `T`, `R`, `S`. The legacy tests it with
    // /S|R|T|DeformPercent/, so a name merely CONTAINING one of those
    // letters qualifies there too.
    // Checked before T/R/S: `DeformPercent` contains neither, but
    // naming it explicitly keeps the intent readable and survives a
    // channel name that happens to share a letter.
    if object.name.contains("DeformPercent") {
        report.morph_channels_skipped += 1;
        return None;
    }
    let channel = if object.name.contains('T') {
        Channel::Translation
    } else if object.name.contains('R') {
        Channel::Rotation
    } else if object.name.contains('S') {
        Channel::Scale
    } else {
        return None;
    };
    Some((
        object.id,
        CurveNode {
            channel,
            axes: Default::default(),
        },
    ))
}

/// Reads one `AnimationCurve`'s keys and attaches them to the axis of the curve
/// node it links to, counting the curves that do not attach cleanly.
fn attach_curve(
    curve: &Object,
    scene: &Scene,
    nodes: &mut HashMap<i64, CurveNode>,
    budget: &mut usize,
    report: &mut AnimationReport,
) {
    let times: Vec<f64> = curve
        .node
        .child("KeyTime")
        .and_then(|n| n.properties.first())
        .and_then(FbxProperty::as_i64_vec)
        .unwrap_or_default()
        .into_iter()
        .map(seconds)
        .collect();
    let mut values: Vec<f64> = curve
        .node
        .child("KeyValueFloat")
        .and_then(|n| n.properties.first())
        .and_then(FbxProperty::as_f64_vec)
        .unwrap_or_default();

    // A key needs both a time and a value. Keeping the leading pairs is
    // better than dropping the curve, and it keeps every later index in
    // range — sampling walks the time array and reads the value array at
    // the same position.
    let mut times = times;
    if times.len() != values.len() {
        report.mismatched_curve_arrays += 1;
        let keep = times.len().min(values.len());
        times.truncate(keep);
        values.truncate(keep);
    }
    // Cap here, before anything downstream is sized from the key count.
    if times.len() > MAX_KEYS_PER_CURVE {
        report.curves_over_key_limit += 1;
        times.truncate(MAX_KEYS_PER_CURVE);
        values.truncate(MAX_KEYS_PER_CURVE);
    }

    // The connection's property name carries the axis: `d|X`, `d|Y`, `d|Z`.
    let parent = scene.links.get(&curve.id).and_then(|l| l.parents.first());
    let axis = parent.and_then(|p| p.property.as_deref()).and_then(|p| {
        if p.contains('X') {
            Some(0)
        } else if p.contains('Y') {
            Some(1)
        } else if p.contains('Z') {
            Some(2)
        } else {
            None
        }
    });
    match (parent, axis) {
        (Some(parent), Some(axis)) => match nodes.get_mut(&parent.id) {
            Some(node) => {
                let (times, values) = between_keys(curve, times, values, budget);
                node.axes[axis] = Some(Curve { times, values });
            }
            None => report.unattached_curves += 1,
        },
        _ => report.unattached_curves += 1,
    }
}

/// How many straight pieces a curved gap between two keys, in seconds, is cut into:
/// one a frame, up to sixteen, which stays within 0.3% of a cubic. What that adds
/// comes off the scene's `budget`; with none left, gaps stay whole.
pub(crate) fn pieces(gap: f64, budget: &mut usize) -> usize {
    // A hair under, so a gap of one frame is not rounded up to two.
    let wanted = (gap * 30.0 - 0.01).ceil().clamp(1.0, 16.0) as usize;
    let pieces = wanted.min(*budget + 1);
    *budget -= pieces - 1;
    pieces
}

/// Adds the keys that make straight lines follow a stepped or eased curve.
///
/// Every track is played linearly, so a hold needs a key just before it ends and
/// an ease needs a few along its way. Curves baked to a key per frame, as Mixamo
/// writes them, gain none.
// ponytail: weighted tangents are read as unweighted, and "constant, next" as
// plain constant. Read the weights if a file's easing is visibly off.
fn between_keys(
    curve: &Object,
    times: Vec<f64>,
    values: Vec<f64>,
    budget: &mut usize,
) -> (Vec<f64>, Vec<f64>) {
    const CONSTANT: i64 = 0x2;
    const CUBIC: i64 = 0x8;
    /// How long a step takes. Short of a frame, and still distinct as an `f32`.
    const STEP: f64 = 1e-3;

    let array = |name: &str| curve.node.child(name).and_then(|n| n.properties.first());
    let whole = |name| {
        array(name)
            .and_then(FbxProperty::as_i64_vec)
            .unwrap_or_default()
    };
    let (flags, shared) = (whole("KeyAttrFlags"), whole("KeyAttrRefCount"));
    let slopes = array("KeyAttrDataFloat")
        .and_then(FbxProperty::as_f64_vec)
        .unwrap_or_default();

    let mut out = (
        Vec::with_capacity(times.len()),
        Vec::with_capacity(times.len()),
    );
    let mut add = |time: f64, value: f64| {
        out.0.push(time);
        out.1.push(value);
    };
    // Attributes are run-length encoded: each serves the next `shared` keys.
    let (mut attribute, mut left) = (0, shared.first().copied().unwrap_or(i64::MAX));
    for i in 0..times.len() {
        while left <= 0 && attribute < flags.len() {
            attribute += 1;
            left = shared.get(attribute).copied().unwrap_or(i64::MAX);
        }
        left -= 1;
        let (start, from) = (times[i], values[i]);
        add(start, from);
        let (Some(&end), Some(&to)) = (times.get(i + 1), values.get(i + 1)) else {
            break;
        };
        let gap = end - start;
        let flag = flags.get(attribute).copied().unwrap_or(0);
        if flag & CONSTANT != 0 && gap > STEP {
            add(end - STEP, from);
        } else if flag & CUBIC != 0 {
            let slope = |k| slopes.get(attribute * 4 + k).copied().unwrap_or(0.0) * gap;
            let (leaving, arriving) = (slope(0), slope(1));
            let pieces = pieces(gap, budget);
            for piece in 1..pieces {
                let t = piece as f64 / pieces as f64;
                let (t2, t3) = (t * t, t * t * t);
                let value = (2.0 * t3 - 3.0 * t2 + 1.0) * from
                    + (t3 - 2.0 * t2 + t) * leaving
                    + (3.0 * t2 - 2.0 * t3) * to
                    + (t3 - t2) * arriving;
                add(start + gap * t, value);
            }
        }
    }
    out
}

fn curve_nodes(scene: &Scene, report: &mut AnimationReport) -> HashMap<i64, CurveNode> {
    let mut nodes: HashMap<i64, CurveNode> = scene
        .objects_of_kind("AnimationCurveNode")
        .into_iter()
        .filter_map(|o| classify_curve_node(o, report))
        .collect();

    let mut budget = MAX_ADDED_KEYS;
    for curve in scene.objects_of_kind("AnimationCurve") {
        attach_curve(curve, scene, &mut nodes, &mut budget, report);
    }
    report.easing_cut_short = usize::from(budget == 0);
    nodes
}

/// Builds the tracks for one layer, in connection order.
fn layer_tracks(
    scene: &Scene,
    models: &ModelTree,
    nodes: &HashMap<i64, CurveNode>,
    layer: i64,
    rebase: bool,
    report: &mut AnimationReport,
) -> Vec<Track> {
    let mut driven = Vec::new();
    for child in scene.children_of(layer, Some("AnimationCurveNode")) {
        let Some(node) = nodes.get(&child) else {
            continue;
        };
        if node.is_empty() {
            report.empty_channels += 1;
            continue;
        }
        // The Model is the first parent reached through a *property*
        // connection; the other parent is the layer, which is object-to-object
        // and so has no property name.
        let Some(model_id) = scene
            .links
            .get(&child)
            .and_then(|l| l.parents.iter().find(|p| p.property.is_some()))
            .map(|p| p.id)
        else {
            report.curve_nodes_without_model += 1;
            continue;
        };
        let Some(model) = models.get(model_id) else {
            report.curve_nodes_with_missing_model += 1;
            continue;
        };

        driven.push((model_id, model, node));
    }

    // Taken off while times are still `f64`: ten hours into a timecode, an `f32`
    // cannot tell a stepped key from the one it follows. Only keys that end up in
    // a track count, or the clip would open on a wait for something not shown.
    // A rotation drops a key that is not a number; the others hold through it.
    let first = driven
        .iter()
        .flat_map(|(_, _, node)| {
            let held = node.channel != Channel::Rotation;
            let keys = node.axes.iter().flatten();
            let keys = keys.flat_map(|c| c.times.iter().zip(&c.values));
            keys.filter(move |(_, value)| held || value.is_finite())
        })
        .fold(f64::INFINITY, |first, (&time, _)| first.min(time));
    let origin = if rebase && first.is_finite() {
        first
    } else {
        0.0
    };

    let mut tracks = Vec::new();
    for (model_id, model, node) in driven {
        // Each curve node becomes its own track: the legacy keys its per-layer
        // table by the child's index, so a Model's T and R channels are
        // separate entries rather than being merged.
        let track = match node.channel {
            Channel::Translation => Some(vector_track(
                model_id,
                TrackKind::Position,
                node,
                model.transform.translation,
                origin,
                report,
            )),
            Channel::Scale => Some(vector_track(
                model_id,
                TrackKind::Scale,
                node,
                model.transform.scale,
                origin,
                report,
            )),
            Channel::Rotation => rotation_track(model_id, node, model, origin, report),
        };
        if let Some(track) = track {
            tracks.push(track);
        }
    }
    tracks
}

/// Every key time across the three axes, sorted, deduplicated.
fn merged_times(node: &CurveNode) -> Vec<f64> {
    let mut times: Vec<f64> = node
        .axes
        .iter()
        .flatten()
        .flat_map(|c| c.times.iter().copied())
        .collect();
    times.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    times.dedup();
    times
}

/// A position or scale track, in the file's own `Lcl` values.
///
/// An axis with no curve holds the Model's own value.
fn vector_track(
    model: i64,
    kind: TrackKind,
    node: &CurveNode,
    initial: DVec3,
    origin: f64,
    report: &mut AnimationReport,
) -> Track {
    let times = merged_times(node);
    let initial = initial.to_array();
    let axes: [Vec<f64>; 3] = std::array::from_fn(|axis| {
        let mut curve = node.axes[axis].clone();
        // A non-finite position or scale would place the bone nowhere and take
        // the mesh with it. Hold the last good value, and say a key was lost.
        let mut last = initial[axis];
        for value in curve.iter_mut().flat_map(|c| &mut c.values) {
            if value.is_finite() {
                last = *value;
            } else {
                report.non_finite_keys += 1;
                *value = last;
            }
        }
        synchronise(curve.as_ref(), &times, initial[axis])
    });
    let values = (0..times.len())
        .flat_map(|i| axes.each_ref().map(|axis| axis[i] as f32))
        .collect();
    Track {
        model,
        kind,
        times: times.into_iter().map(|t| (t - origin) as f32).collect(),
        values,
    }
}

/// Samples a curve at `time`, clamping outside its range.
///
/// `from` is a forward cursor: the caller walks target times in ascending
/// order, so each call resumes where the last left off instead of rescanning.
/// Without that this is O(targets x keys), and both counts come from the file.
fn sample(curve: &Curve, time: f64, from: &mut usize) -> f64 {
    let (times, values) = (&curve.times, &curve.values);
    let Some(&first) = values.first() else {
        return 0.0;
    };
    if time <= times[0] {
        return first;
    }
    if time >= *times.last().unwrap_or(&time) {
        return *values.last().unwrap_or(&first);
    }
    // Advance to the last key at or before `time`. A malformed curve whose
    // times are not sorted would leave the cursor early rather than looping.
    while *from + 1 < times.len() && times[*from + 1] <= time {
        *from += 1;
    }
    let i = *from;
    if times[i] == time {
        return values[i];
    }
    let Some(&next) = times.get(i + 1) else {
        return values[i];
    };
    let span = next - times[i];
    let alpha = if span == 0.0 {
        0.0
    } else {
        (time - times[i]) / span
    };
    let (a, b) = (values[i], values.get(i + 1).copied().unwrap_or(values[i]));
    a * (1.0 - alpha) + b * alpha
}

/// Puts one axis onto the merged time array.
///
/// An axis with no curve holds the Model's own resting value throughout —
/// which is why a rotation track needs `Lcl_Rotation` and not just the curves.
fn synchronise(curve: Option<&Curve>, times: &[f64], initial: f64) -> Vec<f64> {
    let Some(curve) = curve.filter(|c| !c.values.is_empty()) else {
        return vec![initial; times.len()];
    };
    // Compare the TIMES, not just their count. The legacy checks only
    // `curve.times.length === targetTimes.length` and assumes the times match,
    // which a curve with a duplicated `KeyTime` breaks: its values outnumber
    // its distinct times, so it can match the deduplicated merged length while
    // its keys sit elsewhere, and every value lands one slot late with the
    // last invented. The track then looks complete and reads wrong.
    if curve.times == times && curve.values.len() == times.len() {
        return curve.values.clone();
    }
    let mut cursor = 0usize;
    times
        .iter()
        .map(|&t| sample(curve, t, &mut cursor))
        .collect()
}

/// Euler angles in degrees to a quaternion, in the given order.
///
/// Built as the product of the three axis quaternions in the order's own
/// sequence, which is what three.js's `setFromEuler` expands to — including
/// its choice of sign, which matters because the track stores the components
/// and not just the rotation they represent.
fn euler_quat(degrees: [f64; 3], order: EulerOrder) -> DQuat {
    let [a, b, c] = order.axis_quats(degrees);
    a * b * c
}

/// Builds a quaternion track from three Euler curves.
/// How many slerp steps a rotation of `span` degrees needs so no single step
/// exceeds half a turn (which a quaternion cannot represent as one step),
/// capped and counting the cap. `budget` is what the whole track has left: the cap
/// alone lets every key of a long track multiply by a thousand.
fn subdivision_steps(span: f64, budget: usize, report: &mut AnimationReport) -> usize {
    let wanted = (span / 180.0).ceil();
    // `span` is finite here — the key filter dropped non-finite values — but
    // clamp regardless, because the cast saturates rather than wrapping and one
    // absurd key would otherwise allocate without bound.
    let steps = if wanted.is_finite() {
        wanted as usize
    } else {
        MAX_SUBDIVISION
    };
    let steps = steps.clamp(1, MAX_SUBDIVISION.min(budget.max(1)));
    if (steps as f64) < wanted || steps == MAX_SUBDIVISION {
        report.subdivisions_capped += 1;
    }
    steps
}

/// Applies the pre/post rotations to each quaternion and unrolls the sequence so
/// neighbours stay on one hemisphere, then flattens it to `xyzw` floats.
///
/// Unrolling is what stops a renderer interpolating the long way round and
/// spinning the bone; it has to run after pre/post, on the values actually
/// written.
fn finalise_quaternions(quats: Vec<DQuat>, pre: Option<DQuat>, post: Option<DQuat>) -> Vec<f32> {
    let mut values = Vec::with_capacity(quats.len() * 4);
    let mut previous: Option<DQuat> = None;
    for mut q in quats {
        if let Some(pre) = pre {
            q = pre * q;
        }
        if let Some(post) = post {
            q *= post;
        }
        if let Some(p) = previous {
            if p.dot(q) < 0.0 {
                q = -q;
            }
        }
        previous = Some(q);
        values.extend([q.x as f32, q.y as f32, q.z as f32, q.w as f32]);
    }
    values
}

fn rotation_track(
    model: i64,
    node: &CurveNode,
    model_data: &crate::fbx::model::Model,
    origin: f64,
    report: &mut AnimationReport,
) -> Option<Track> {
    let times = merged_times(node);
    if times.is_empty() {
        return None;
    }

    let initial = model_data.transform.rotation;
    let axes = [
        synchronise(node.axes[0].as_ref(), &times, initial.x),
        synchronise(node.axes[1].as_ref(), &times, initial.y),
        synchronise(node.axes[2].as_ref(), &times, initial.z),
    ];
    let order = model_data.transform.euler_order;

    // Pre- and post-rotation always use the DEFAULT Euler order, even when the
    // node declares another — the same rule the transform pipeline follows.
    let pre = (model_data.transform.pre_rotation != DVec3::ZERO).then(|| {
        euler_quat(
            model_data.transform.pre_rotation.to_array(),
            EulerOrder::default(),
        )
    });
    let post = (model_data.transform.post_rotation != DVec3::ZERO).then(|| {
        euler_quat(
            model_data.transform.post_rotation.to_array(),
            EulerOrder::default(),
        )
        .inverse()
    });

    let key = |i: usize| [axes[0][i], axes[1][i], axes[2][i]];

    // A key holding a non-finite value cannot become a quaternion — it becomes
    // a NaN one, which propagates into every vertex the bone touches and shows
    // up as the mesh vanishing, far from here. Drop such keys and say so.
    // The legacy skips them mid-track but emits key 0 unconditionally, so a
    // file whose first key is NaN poisons the track there.
    let usable: Vec<usize> = (0..times.len())
        .filter(|&i| key(i).iter().all(|v| v.is_finite()))
        .collect();
    report.non_finite_keys += times.len() - usable.len();
    let Some(&first) = usable.first() else {
        report.channels_without_a_usable_key += 1;
        return None;
    };

    let mut out_times: Vec<f64> = Vec::with_capacity(usable.len());
    let mut quats: Vec<DQuat> = Vec::with_capacity(usable.len());

    // Extra keys a track may gain: plenty for real spins, linear in the input.
    let mut budget = MAX_SUBDIVISION + usable.len() * 4;

    out_times.push(times[first]);
    quats.push(euler_quat(key(first), order));

    for w in usable.windows(2) {
        let (prev_i, i) = (w[0], w[1]);
        let (previous, current) = (key(prev_i), key(i));
        let span = (0..3)
            .map(|a| (current[a] - previous[a]).abs())
            .fold(0.0f64, f64::max);

        // A quaternion cannot represent a turn of more than half a revolution
        // as a single step, so an Euler pair that far apart has to be split or
        // the track interpolates the wrong way round.
        //
        // Two deliberate divergences from the legacy here, both unreachable on
        // any file in the corpus (measured: zero steps of 180° or more):
        // it slerps and then round-trips through Euler, which is lossy at
        // gimbal lock, where this stays in quaternion space; and its
        // subdivision loop stops before t = 1, dropping the final key of a
        // large step when no key follows it.
        if span >= 180.0 {
            let from = euler_quat(previous, order);
            let to = euler_quat(current, order);
            let steps = subdivision_steps(span, budget, report);
            budget = budget.saturating_sub(steps);
            for step in 1..=steps {
                let t = step as f64 / steps as f64;
                out_times.push(times[prev_i] + (times[i] - times[prev_i]) * t);
                quats.push(from.slerp(to, t));
            }
        } else {
            out_times.push(times[i]);
            quats.push(euler_quat(current, order));
        }
    }

    let values = finalise_quaternions(quats, pre, post);

    Some(Track {
        model,
        kind: TrackKind::Quaternion,
        times: out_times.into_iter().map(|t| (t - origin) as f32).collect(),
        values,
    })
}

#[cfg(test)]
mod tests {
    use super::pieces;

    /// Without this, 170 capped curves of eased keys ask for 11 GB.
    #[test]
    fn added_keys_come_out_of_one_budget() {
        let mut budget = 20;
        assert_eq!(pieces(10.0, &mut budget), 16);
        assert_eq!(pieces(10.0, &mut budget), 6, "what is left");
        assert_eq!(pieces(10.0, &mut budget), 1, "spent");
        assert_eq!(pieces(1.0 / 30.0, &mut 20), 1, "one frame is not cut");
    }
}
