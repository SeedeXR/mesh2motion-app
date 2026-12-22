//! Moving an animation from one skeleton onto another.
//!
//! # Why the rest pose cannot be ignored
//!
//! A rotation track is expressed in its bone's **local** frame, so copying it
//! from one rig to another only works if the two rigs hold that bone the same
//! way at rest. The legacy's default path does exactly that — it copies the key
//! times and values verbatim and renames the track
//! (`AnimationRetargetService.retarget_animation_clip`) — and reserves a
//! swing/twist path for humans.
//!
//! Measured between our human rig and a Mixamo rig, over the 65 bones their
//! table pairs:
//!
//! | | rest-orientation difference |
//! |---|---|
//! | median bone | **3.8°** |
//! | `thigh_l`, `thigh_r`, `calf_l`, `calf_r`, `foot_r` | **~180°** |
//!
//! A verbatim copy would put the legs on backwards. So this compensates for the
//! rest pose rather than treating it as an optional refinement.
//!
//! # What it does
//!
//! For each key, per mapped bone: take the motion the source made away from its
//! own rest pose, in world space, and apply that same motion to the target's
//! rest pose.
//!
//! ```text
//! motion       = source_animated_world * inverse(source_rest_world)
//! target_world = motion * inverse(arm_offset) * target_rest_world
//! target_local = inverse(target_parent_animated_world) * target_world
//! ```
//!
//! Working in world space is what makes the 180° legs come out right: the
//! difference between the two rest poses cancels, because each side is measured
//! against its own.
//!
//! `arm_offset` is identity except on the arms. Motion is measured from a rest
//! pose, so it only reproduces the source's *pose* when both rigs rest in the
//! same one. Arms are where they do not: the libraries are T-posed, and a mesh
//! bound in an A-pose already has its arms 45 degrees down, so the bare motion
//! lowers them twice and drives them into the body. The offset is the arc from
//! the source's rest direction to the target's.

use std::collections::{HashMap, HashSet};

use glam::{Mat3, Quat, Vec3};

use crate::automap::Skeleton;

/// A skeleton's rest rotations, one local rotation per bone.
///
/// Kept separate from [`Skeleton`], which carries positions, because
/// retargeting rotations needs the orientations and nothing else.
#[derive(Debug, Clone, PartialEq)]
pub struct RestRotations {
    /// Local rotation of each bone at rest.
    pub local: Vec<Quat>,
}

impl RestRotations {
    /// World rotation of each bone, composed down the hierarchy.
    ///
    /// A cycle in the parents yields identity for the bones caught in it rather
    /// than looping: a skeleton is untrusted input like any other file content.
    pub fn world(&self, skeleton: &Skeleton) -> Vec<Quat> {
        let mut world = vec![Quat::IDENTITY; self.local.len()];
        let mut done = vec![false; self.local.len()];
        for index in 0..self.local.len() {
            let mut chain = Vec::new();
            let mut cursor = Some(index);
            while let Some(current) = cursor {
                if done[current] || chain.contains(&current) {
                    break;
                }
                chain.push(current);
                cursor = skeleton.parents.get(current).copied().flatten();
            }
            for &bone in chain.iter().rev() {
                let parent = skeleton.parents.get(bone).copied().flatten();
                let base = parent
                    .filter(|p| done[*p])
                    .map_or(Quat::IDENTITY, |p| world[p]);
                world[bone] = base * self.local.get(bone).copied().unwrap_or(Quat::IDENTITY);
                done[bone] = true;
            }
        }
        world
    }
}

/// One bone's rotation over time.
#[derive(Debug, Clone, PartialEq)]
pub struct RotationTrack {
    /// Index of the bone this drives.
    pub bone: usize,
    /// Key times, in seconds.
    pub times: Vec<f32>,
    /// One rotation per key.
    pub rotations: Vec<Quat>,
}

/// An animation as a set of rotation tracks.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Clip {
    /// The clip's name.
    pub name: String,
    /// Its tracks.
    pub tracks: Vec<RotationTrack>,
}

impl Clip {
    /// Longest key time in the clip.
    pub fn duration(&self) -> f32 {
        self.tracks
            .iter()
            .filter_map(|t| t.times.last().copied())
            .fold(0.0, f32::max)
    }

    /// Every key time in the clip, sorted and deduplicated.
    fn key_times(&self) -> Vec<f32> {
        merged(self.tracks.iter().map(|t| &t.times))
    }
}

/// Every key time of several tracks, in order and once each.
fn merged<'a>(tracks: impl Iterator<Item = &'a Vec<f32>>) -> Vec<f32> {
    let mut times: Vec<f32> = tracks.flatten().copied().collect();
    times.sort_by(f32::total_cmp);
    times.dedup();
    times
}

/// What retargeting had to leave out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RetargetReport {
    /// Source tracks whose bone has no counterpart in the mapping.
    pub unmapped_tracks: usize,
    /// Tracks whose key times and rotations disagreed in length.
    pub malformed_tracks: usize,
}

/// The value of a keyed track at `time`, blended between the keys around it and
/// held at the ends. `None` for a track with no keys.
///
/// Tracks in one clip keep different keys: a bone that only eases from one pose
/// to another has two, while its neighbours have hundreds. Holding the nearest
/// key made such a bone jump halfway through.
pub fn sample<T: Copy>(
    times: &[f32],
    keys: &[T],
    time: f32,
    blend: impl Fn(T, T, f32) -> T,
) -> Option<T> {
    let after = times.partition_point(|t| *t <= time);
    let Some(before) = after.checked_sub(1) else {
        return keys.first().copied();
    };
    let from = *keys.get(before)?;
    Some(match (keys.get(after), times.get(after)) {
        (Some(&to), Some(end)) => blend(from, to, (time - times[before]) / (end - times[before])),
        _ => from,
    })
}

/// Moves a clip from the source skeleton onto the target skeleton.
///
/// `mapping` is source bone to target bone, as [`crate::automap::map_bones`]
/// produces. Bones the mapping does not cover keep their rest pose and are
/// counted in the report rather than guessed at.
pub fn retarget(
    source: &Skeleton,
    source_rest: &RestRotations,
    target: &Skeleton,
    target_rest: &RestRotations,
    mapping: &HashMap<usize, usize>,
    clip: &Clip,
) -> (Clip, RetargetReport) {
    transfer(
        source,
        source_rest,
        target,
        target_rest,
        mapping,
        clip,
        false,
    )
}

/// The driving source bone for each target bone.
///
/// Structural mapping may point several source bones at one target (a library's
/// `root` and `pelvis` both land on a rig rooted at its hips). The deepest one
/// wins, because it carries the motion of those above it; the index settles ties
/// so that the answer never depends on hash order.
fn drivers(
    source: &Skeleton,
    targets: usize,
    mapping: &HashMap<usize, usize>,
) -> Vec<Option<usize>> {
    let mut out = vec![None; targets];
    // Parents come first in this order, so a deeper bone overwrites a shallower.
    for from in hierarchy_order(source) {
        if let Some(slot) = mapping.get(&from).and_then(|&to| out.get_mut(to)) {
            *slot = Some(from);
        }
    }
    out
}

/// The rest-pose arm offset of every target bone (see the module docs).
///
/// Measured on the upper arm and forearm, and inherited by what hangs off them:
/// a hand has no direction of its own worth trusting, and turning the forearm
/// without it would bend the wrist.
fn arm_offsets(source: &Skeleton, target: &Skeleton, driver: &[Option<usize>]) -> Vec<Quat> {
    let named = |name: String| source.names.iter().position(|n| *n == name);
    let target_of = |from: usize| driver.iter().position(|d| *d == Some(from));
    let direction = |rig: &Skeleton, from: usize, to: usize| -> Option<Vec3> {
        (*rig.positions.get(to)? - *rig.positions.get(from)?).try_normalize()
    };

    let mut own: Vec<Option<Quat>> = vec![None; driver.len()];
    for side in ["l", "r"] {
        for (bone, child) in [("upperarm", "lowerarm"), ("lowerarm", "hand")] {
            let arc = || {
                let from = named(format!("{bone}_{side}"))?;
                let to = named(format!("{child}_{side}"))?;
                let (at, end) = (target_of(from)?, target_of(to)?);
                let offset = Quat::from_rotation_arc(
                    direction(source, from, to)?,
                    direction(target, at, end)?,
                );
                Some((at, offset))
            };
            if let Some((at, offset)) = arc() {
                own[at] = Some(offset);
            }
        }
    }

    let mut offsets = vec![Quat::IDENTITY; driver.len()];
    for bone in hierarchy_order(target) {
        let parent = target.parents.get(bone).copied().flatten();
        offsets[bone] = own[bone]
            .or_else(|| parent.map(|p| offsets[p]))
            .unwrap_or(Quat::IDENTITY);
    }
    offsets
}

/// Reflects a rotation across the sagittal (X) plane.
fn reflect(q: Quat) -> Quat {
    Quat::from_xyzw(q.x, -q.y, -q.z, q.w)
}

/// [`retarget`], optionally reflecting each bone's world-space motion across X.
fn transfer(
    source: &Skeleton,
    source_rest: &RestRotations,
    target: &Skeleton,
    target_rest: &RestRotations,
    mapping: &HashMap<usize, usize>,
    clip: &Clip,
    mirror: bool,
) -> (Clip, RetargetReport) {
    let mut report = RetargetReport::default();
    let times = clip.key_times();

    // Source tracks by bone, skipping any whose keys do not line up with their
    // values -- a file can say otherwise.
    let mut by_bone: HashMap<usize, &RotationTrack> = HashMap::new();
    for track in &clip.tracks {
        if track.times.len() != track.rotations.len() {
            report.malformed_tracks += 1;
            continue;
        }
        if !mapping.contains_key(&track.bone) {
            report.unmapped_tracks += 1;
        }
        by_bone.insert(track.bone, track);
    }

    let source_rest_world = source_rest.world(source);
    let target_rest_world = target_rest.world(target);

    // Target bones in parent-before-child order, so a bone's parent already has
    // its animated world rotation when the bone is converted to local.
    let order = hierarchy_order(target);
    let source_order = hierarchy_order(source);
    let driver = drivers(source, target.names.len(), mapping);
    let offsets = if mirror {
        vec![Quat::IDENTITY; target.names.len()]
    } else {
        arm_offsets(source, target, &driver)
    };

    let mut out: HashMap<usize, Vec<Quat>> = HashMap::new();
    for &time in &times {
        // The source's animated world rotation per bone at this instant.
        let mut source_world = vec![Quat::IDENTITY; source.names.len()];
        for &bone in &source_order {
            let local = by_bone
                .get(&bone)
                .and_then(|track| {
                    sample(&track.times, &track.rotations, time, |a, b, t| {
                        a.slerp(b, t)
                    })
                })
                .unwrap_or_else(|| {
                    source_rest
                        .local
                        .get(bone)
                        .copied()
                        .unwrap_or(Quat::IDENTITY)
                });
            let parent = source.parents.get(bone).copied().flatten();
            source_world[bone] = parent.map_or(Quat::IDENTITY, |p| source_world[p]) * local;
        }

        let mut target_world = vec![Quat::IDENTITY; target.names.len()];
        for &bone in &order {
            let world = match driver[bone] {
                Some(from) if by_bone.contains_key(&from) => {
                    // The motion the source made away from its own rest pose,
                    // applied to the target's rest pose.
                    let motion = source_world[from] * source_rest_world[from].inverse();
                    let motion = if mirror { reflect(motion) } else { motion };
                    motion * offsets[bone].inverse() * target_rest_world[bone]
                }
                // Nothing drives this bone, so it keeps its **local** rest
                // rotation and follows whatever its parent is doing. Pinning it
                // to its rest *world* rotation instead makes it fight the
                // parent: an unmapped hand would hang in the air while the arm
                // swings. Found by a fixture built to animate a parent, which
                // every earlier one had left at identity.
                _ => {
                    let parent = target.parents.get(bone).copied().flatten();
                    let base = parent.map_or(Quat::IDENTITY, |p| target_world[p]);
                    base * target_rest
                        .local
                        .get(bone)
                        .copied()
                        .unwrap_or(Quat::IDENTITY)
                }
            };
            target_world[bone] = world;

            let parent = target.parents.get(bone).copied().flatten();
            let local = parent.map_or(world, |p| target_world[p].inverse() * world);
            out.entry(bone).or_default().push(local.normalize());
        }
    }

    let mut tracks: Vec<RotationTrack> = out
        .into_iter()
        .map(|(bone, rotations)| RotationTrack {
            bone,
            times: times.clone(),
            rotations,
        })
        .collect();
    tracks.sort_by_key(|t| t.bone);

    (
        Clip {
            name: clip.name.clone(),
            tracks,
        },
        report,
    )
}

/// Where each bone's mirror image is, as a mapping onto the same skeleton.
///
/// By name where the name carries a side, and by rest position where it does not
/// (`Bone.014` says nothing, but it still has a twin across the body). A midline
/// bone is its own partner.
fn mirror_pairs(skeleton: &Skeleton) -> HashMap<usize, usize> {
    let height = skeleton.positions.iter().map(|p| p.y);
    let extent =
        height.clone().fold(f32::NEG_INFINITY, f32::max) - height.fold(f32::INFINITY, f32::min);
    let tolerance = (extent * 0.02).max(f32::EPSILON);
    let twin = |bone: usize| -> Option<usize> {
        let at = *skeleton.positions.get(bone)?;
        if at.x.abs() <= tolerance {
            return None;
        }
        let across = Vec3::new(-at.x, at.y, at.z);
        (0..skeleton.positions.len())
            .map(|other| (skeleton.positions[other].distance(across), other))
            .filter(|(distance, _)| *distance <= tolerance)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, other)| other)
    };
    (0..skeleton.names.len())
        .map(|bone| {
            let partner = mirror_partner(&skeleton.names, bone).or_else(|| twin(bone));
            (bone, partner.unwrap_or(bone))
        })
        .collect()
}

/// The bone on the other side of the body, by name, or `None` for a name that
/// carries no side or whose counterpart does not exist.
///
/// Rigs mark sides in every way there is: `hand_l`, `Hand_L`, `Leg.L`, `l.hip`,
/// `ear_l1`, `Bip001--L-Wing01`, `leftRearThigh`, `mixamorig:LeftArm`. So this
/// swaps each thing that could be a side marker and keeps the swap that names a
/// real bone.
pub fn mirror_partner(names: &[String], bone: usize) -> Option<usize> {
    const SIDES: [(&str, &str); 5] = [
        ("left", "right"),
        ("Left", "Right"),
        ("LEFT", "RIGHT"),
        ("l", "r"),
        ("L", "R"),
    ];
    let name = names.get(bone)?;
    let letter = |c: Option<char>| c.is_some_and(char::is_alphabetic);
    for (left, right) in SIDES {
        for (from, to) in [(left, right), (right, left)] {
            for (at, _) in name.match_indices(from) {
                let (before, after) = (&name[..at], &name[at + from.len()..]);
                // A lone letter marks a side only when it stands alone.
                if from.len() == 1
                    && (letter(before.chars().next_back()) || letter(after.chars().next()))
                {
                    continue;
                }
                let wanted = format!("{before}{to}{after}");
                if let Some(partner) = names.iter().position(|n| *n == wanted) {
                    return Some(partner);
                }
            }
        }
    }
    None
}

/// Mirrors a clip left↔right across the sagittal (X) plane, on its own skeleton.
///
/// Each bone takes its partner's **world-space** motion, reflected. Reflecting
/// the local rotations instead is only right when the two sides' rest frames
/// mirror each other, and on several shipped rigs they do not.
pub fn mirror_clip(skeleton: &Skeleton, rest: &RestRotations, clip: &Clip) -> Clip {
    let pairs = mirror_pairs(skeleton);
    transfer(skeleton, rest, skeleton, rest, &pairs, clip, true).0
}

/// Mirrors translation tracks to match [`mirror_clip`]: a dodge to the left
/// travels right.
pub fn mirror_translations(
    skeleton: &Skeleton,
    rest: &RestTranslations,
    tracks: &[TranslationTrack],
) -> Vec<TranslationTrack> {
    let flip = Mat3::from_diagonal(Vec3::new(-1.0, 1.0, 1.0));
    move_translations(skeleton, rest, rest, &mirror_pairs(skeleton), tracks, flip)
}

/// Widens or narrows the arms by `angle` radians (Mixamo's Character Arm-Space).
///
/// `arms` are the left (+X) and right upper arms. Each is turned about the
/// body's front-to-back axis; the forearm and hand are its children, so they
/// follow. A positive angle raises the arms away from the body, and the right
/// arm gets the opposite sign so the two stay symmetric.
///
/// The turn is carried into the parent's rest frame. A clavicle's own Z points
/// wherever its rig left it, on the human rig straight up, and turning about
/// that swings the arm backwards rather than out.
pub fn spread_arms(
    clip: &Clip,
    skeleton: &Skeleton,
    rest: &RestRotations,
    arms: [Option<usize>; 2],
    angle: f32,
) -> Clip {
    let world = rest.world(skeleton);
    let mut out = clip.clone();
    for (arm, angle) in arms.into_iter().zip([angle, -angle]) {
        let Some(arm) = arm else { continue };
        let parent = skeleton.parents.get(arm).copied().flatten();
        let frame = parent
            .and_then(|p| world.get(p).copied())
            .unwrap_or(Quat::IDENTITY);
        let spread = frame.inverse() * Quat::from_rotation_z(angle) * frame;
        for track in out.tracks.iter_mut().filter(|t| t.bone == arm) {
            for q in &mut track.rotations {
                *q = (spread * *q).normalize();
            }
        }
    }
    out
}

/// Bone indices with every parent before its children.
///
/// Bones caught in a parent cycle are placed last, so the walk terminates on a
/// skeleton a file could describe.
fn hierarchy_order(skeleton: &Skeleton) -> Vec<usize> {
    let mut depth = vec![usize::MAX; skeleton.names.len()];
    for index in 0..skeleton.names.len() {
        let mut chain = Vec::new();
        let mut cursor = Some(index);
        while let Some(current) = cursor {
            if depth[current] != usize::MAX || chain.contains(&current) {
                break;
            }
            chain.push(current);
            cursor = skeleton.parents.get(current).copied().flatten();
        }
        for &bone in chain.iter().rev() {
            let parent = skeleton.parents.get(bone).copied().flatten();
            depth[bone] = parent
                .map(|p| depth[p].saturating_add(1))
                .filter(|d| *d != usize::MAX)
                .unwrap_or(0);
        }
    }
    let mut order: Vec<usize> = (0..skeleton.names.len()).collect();
    order.sort_by_key(|&bone| depth[bone]);
    order
}

/// A skeleton's rest translations, one local offset per bone.
#[derive(Debug, Clone, PartialEq)]
pub struct RestTranslations {
    /// Local translation of each bone at rest.
    pub local: Vec<Vec3>,
    /// Orientation of the frame each translation is written in: the world
    /// rotation of the bone's parent at rest, identity for a root.
    pub parent_world: Vec<Quat>,
}

impl RestTranslations {
    /// Measures each bone's offset from its parent, in the parent's frame.
    pub fn new(skeleton: &Skeleton, rest: &RestRotations) -> Self {
        let world = rest.world(skeleton);
        let (local, parent_world) = (0..skeleton.positions.len())
            .map(|bone| {
                let at = skeleton.positions[bone];
                match skeleton.parents.get(bone).copied().flatten() {
                    Some(parent) => {
                        let frame = world[parent];
                        (frame.inverse() * (at - skeleton.positions[parent]), frame)
                    }
                    None => (at, Quat::IDENTITY),
                }
            })
            .unzip();
        Self {
            local,
            parent_world,
        }
    }
}

/// One bone's translation over time.
#[derive(Debug, Clone, PartialEq)]
pub struct TranslationTrack {
    /// Index of the bone this drives.
    pub bone: usize,
    /// Key times, in seconds.
    pub times: Vec<f32>,
    /// One local translation per key.
    pub translations: Vec<Vec3>,
}

/// How much longer the target is than the source, by overall height.
///
/// Root motion has to be scaled by this or a tall character takes a short
/// character's stride: the same clip on a 2.3x body would shuffle in place.
pub fn height_scale(source: &Skeleton, target: &Skeleton) -> f32 {
    let extent = |skeleton: &Skeleton| -> f32 {
        let ys: Vec<f32> = skeleton.positions.iter().map(|p| p.y).collect();
        let lo = ys.iter().copied().fold(f32::INFINITY, f32::min);
        let hi = ys.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        (hi - lo).max(f32::EPSILON)
    };
    extent(target) / extent(source)
}

/// Moves translation tracks from the source skeleton onto the target.
///
/// # Why almost every bone comes out at its rest translation
///
/// A bone's local translation is its offset from its parent — its *length* —
/// not something an animation is supposed to change. Copying the source's would
/// rebuild the target with the source's proportions. Measured across the 87
/// clips in `human-base-animations.glb`: of **5,809** translation channels,
/// only **94 actually move**, and they belong to exactly two bones, `pelvis`
/// (80 clips) and `root` (14). Everything else is a constant equal to the rest
/// offset, written out by an exporter that emits full TRS whether or not it
/// varies.
///
/// So the same rule as rotations applies, and needs no special case for the
/// root: take the offset the source moved away from *its* rest translation,
/// scale it by [`height_scale`], and add it to the target's own rest. A bone
/// that never moves has a zero offset and lands exactly on the target's rest
/// translation, which is what preserves the target's proportions.
///
/// The offset is carried across through world space. The two bones' parents need
/// not be oriented alike: the human library hangs `pelvis` off a root turned 90
/// degrees, and a Mixamo `Hips` has no parent at all, so copying the numbers
/// turned a fall into a slide.
pub fn retarget_translations(
    source: &Skeleton,
    source_rest: &RestTranslations,
    target_rest: &RestTranslations,
    mapping: &HashMap<usize, usize>,
    tracks: &[TranslationTrack],
    scale: f32,
) -> Vec<TranslationTrack> {
    let scale = Mat3::from_diagonal(Vec3::splat(scale));
    move_translations(source, source_rest, target_rest, mapping, tracks, scale)
}

/// Carries each track's offset from rest to its target bone, applying `change`
/// to it in world space on the way.
fn move_translations(
    source: &Skeleton,
    source_rest: &RestTranslations,
    target_rest: &RestTranslations,
    mapping: &HashMap<usize, usize>,
    tracks: &[TranslationTrack],
    change: Mat3,
) -> Vec<TranslationTrack> {
    let driver = drivers(source, target_rest.local.len(), mapping);
    let frame = |rest: &RestTranslations, bone: usize| {
        rest.parent_world
            .get(bone)
            .copied()
            .unwrap_or(Quat::IDENTITY)
    };
    // Two tracks on one bone is not a valid file; the last speaks.
    let track_of: HashMap<usize, &TranslationTrack> = tracks
        .iter()
        .filter(|t| t.times.len() == t.translations.len() && !t.times.is_empty())
        .map(|t| (t.bone, t))
        .collect();
    let drives: HashSet<usize> = driver.iter().copied().flatten().collect();

    let mut out = Vec::new();
    for (target_bone, from) in driver.iter().enumerate() {
        let (Some(from), Some(&target_rest_offset)) = (*from, target_rest.local.get(target_bone))
        else {
            continue;
        };
        // The bone itself, and every bone above it that the target has no
        // counterpart for: a rig rooted at its hips travels when a library
        // moves its `root`.
        // ponytail: offsets are summed, so a hidden root that turns while it
        // travels does not swing the bone round it. Pose the chain if one does.
        let parent = |bone: &usize| source.parents.get(*bone).copied().flatten();
        let moving: Vec<(&TranslationTrack, Vec3, Mat3)> = std::iter::once(from)
            .chain(
                std::iter::successors(parent(&from), parent)
                    .take(source.parents.len())
                    .take_while(|bone| !drives.contains(bone)),
            )
            .filter_map(|bone| {
                let rest = *source_rest.local.get(bone)?;
                Some((
                    *track_of.get(&bone)?,
                    rest,
                    Mat3::from_quat(frame(source_rest, bone)),
                ))
            })
            .collect();
        if moving.is_empty() {
            continue;
        }
        let times = merged(moving.iter().map(|m| &m.0.times));
        let into_target = Mat3::from_quat(frame(target_rest, target_bone).inverse()) * change;
        out.push(TranslationTrack {
            bone: target_bone,
            translations: times
                .iter()
                .map(|&time| {
                    let offset: Vec3 = moving
                        .iter()
                        .map(|(track, rest, frame)| {
                            let at = sample(&track.times, &track.translations, time, Vec3::lerp);
                            *frame * (at.unwrap_or(*rest) - *rest)
                        })
                        .sum();
                    target_rest_offset + into_target * offset
                })
                .collect(),
            times,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hidden_roots_travel_outlasts_the_pelvis_keys() {
        let source = rig(&[
            ("root", None, [0.0; 3]),
            ("pelvis", Some(0), [0.0, 1.0, 0.0]),
        ]);
        let target = rig(&[("Hips", None, [0.0, 1.0, 0.0])]);
        let still = |bones| RestRotations {
            local: vec![Quat::IDENTITY; bones],
        };
        let track = |bone, times: &[f32], x: &[f32], y| TranslationTrack {
            bone,
            times: times.to_vec(),
            translations: x.iter().map(|&x| Vec3::new(x, y, 0.0)).collect(),
        };
        let moved = retarget_translations(
            &source,
            &RestTranslations::new(&source, &still(2)),
            &RestTranslations::new(&target, &still(1)),
            &HashMap::from([(0, 0), (1, 0)]),
            &[
                track(0, &[0.0, 2.0], &[0.0, 4.0], 0.0),
                track(1, &[0.0, 0.5, 1.0], &[0.0; 3], 1.0),
            ],
            1.0,
        );
        assert_eq!(moved[0].times, [0.0, 0.5, 1.0, 2.0]);
        assert_eq!(moved[0].translations[3], Vec3::new(4.0, 1.0, 0.0));
    }

    fn rig(bones: &[(&str, Option<usize>, [f32; 3])]) -> Skeleton {
        Skeleton {
            names: bones.iter().map(|b| b.0.to_owned()).collect(),
            parents: bones.iter().map(|b| b.1).collect(),
            positions: bones.iter().map(|b| Vec3::from(b.2)).collect(),
        }
    }

    fn still(bones: usize) -> RestRotations {
        RestRotations {
            local: vec![Quat::IDENTITY; bones],
        }
    }

    fn key(bone: usize, rotation: Quat) -> RotationTrack {
        RotationTrack {
            bone,
            times: vec![0.0],
            rotations: vec![rotation],
        }
    }

    fn clip(tracks: Vec<RotationTrack>) -> Clip {
        Clip {
            name: "clip".into(),
            tracks,
        }
    }

    #[test]
    fn a_partner_is_found_however_the_side_is_written() {
        for (left, right) in [
            ("hand_l", "hand_r"),
            ("Back_Leg_Upper_L", "Back_Leg_Upper_R"),
            ("BackLeg.L", "BackLeg.R"),
            ("l_.ankle", "r_.ankle"),
            ("ear_l1", "ear_r1"),
            ("Bip001--L-Wing01", "Bip001--R-Wing01"),
            ("leftRearThigh", "rightRearThigh"),
            ("mixamorig:LeftArm", "mixamorig:RightArm"),
        ] {
            let names = [left.to_owned(), right.to_owned(), "Spine_leaf".to_owned()];
            assert_eq!(mirror_partner(&names, 0), Some(1), "{left}");
            assert_eq!(mirror_partner(&names, 1), Some(0), "{right}");
            assert_eq!(mirror_partner(&names, 2), None);
        }
    }

    /// The two arms rest in frames that are not reflections of each other, as on
    /// several shipped rigs. Mirroring must still move the right hand to where
    /// the left one was, reflected.
    #[test]
    fn mirroring_reflects_the_pose_whatever_the_rest_frames_are() {
        let skeleton = rig(&[
            ("arm_l", None, [1.0, 1.0, 0.0]),
            ("arm_r", None, [-1.0, 1.0, 0.0]),
        ]);
        let rest = RestRotations {
            local: vec![Quat::from_rotation_y(0.4), Quat::from_rotation_x(2.0)],
        };
        let motion = Quat::from_euler(glam::EulerRot::XYZ, 0.3, 0.5, -0.7);
        let moved = clip(vec![key(0, motion * rest.local[0]), key(1, rest.local[1])]);

        let mirrored = mirror_clip(&skeleton, &rest, &moved);
        let world_motion = |bone: usize| {
            let track = mirrored.tracks.iter().find(|t| t.bone == bone).unwrap();
            track.rotations[0] * rest.local[bone].inverse()
        };
        assert!(world_motion(1).angle_between(reflect(motion)) < 1e-3);
        assert!(world_motion(0).angle_between(Quat::IDENTITY) < 1e-3);
        // A bone pointing out of the left side ends up reflected, not copied.
        let (was, now) = (motion * Vec3::X, world_motion(1) * Vec3::NEG_X);
        assert!(now.distance(Vec3::new(-was.x, was.y, was.z)) < 1e-4);
    }

    #[test]
    fn mirroring_reflects_travel() {
        let skeleton = rig(&[("root", None, [0.0; 3])]);
        let rest = RestTranslations::new(&skeleton, &still(1));
        let tracks = [TranslationTrack {
            bone: 0,
            times: vec![0.0],
            translations: vec![Vec3::new(2.0, 0.5, 1.0)],
        }];
        let out = mirror_translations(&skeleton, &rest, &tracks);
        assert_eq!(out[0].translations[0], Vec3::new(-2.0, 0.5, 1.0));
    }

    /// The spread turns the arm about the body's front axis even when the
    /// clavicle it hangs from is oriented some other way.
    #[test]
    fn arm_space_lifts_the_arm_sideways_whatever_the_clavicle_frame() {
        let skeleton = rig(&[
            ("clavicle_l", None, [0.1, 1.0, 0.0]),
            ("upperarm_l", Some(0), [0.2, 1.0, 0.0]),
            ("spine", None, [0.0; 3]),
        ]);
        let clavicle = Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2);
        let rest = RestRotations {
            local: vec![clavicle, clavicle.inverse(), Quat::IDENTITY],
        };
        let still = clip(vec![key(1, rest.local[1]), key(2, Quat::IDENTITY)]);
        let out = spread_arms(&still, &skeleton, &rest, [Some(1), None], 0.5);
        let arm = clavicle * out.tracks[0].rotations[0] * Vec3::X;
        assert!(arm.distance(Vec3::new(0.5f32.cos(), 0.5f32.sin(), 0.0)) < 1e-5);
        assert_eq!(out.tracks[1], still.tracks[1], "the spine is untouched");
        let flat = spread_arms(&still, &skeleton, &rest, [Some(1), None], 0.0);
        assert!(flat.tracks[0].rotations[0].angle_between(rest.local[1]) < 1e-3);
    }

    /// The library is T-posed and the target A-posed. Whatever the source arm
    /// points at, the target arm must point there too, not 45 degrees past it.
    #[test]
    fn an_a_posed_arm_points_where_the_source_arm_points() {
        let arm = |drop: f32| {
            let d = Vec3::new(drop.cos(), -drop.sin(), 0.0);
            let at = |k: f32| (Vec3::Y + d * k).to_array();
            rig(&[
                ("spine", None, [0.0, 1.0, 0.0]),
                ("upperarm_l", Some(0), at(0.0)),
                ("lowerarm_l", Some(1), at(1.0)),
                ("hand_l", Some(2), at(2.0)),
            ])
        };
        let (source, target) = (arm(0.0), arm(std::f32::consts::FRAC_PI_4));
        let lower = Quat::from_rotation_z(-1.2);
        let moved = clip(vec![
            key(1, lower),
            key(2, Quat::from_rotation_y(-0.4)),
            key(3, Quat::IDENTITY),
        ]);
        let mapping = (0..4).map(|b| (b, b)).collect();
        let (out, _) = retarget(&source, &still(4), &target, &still(4), &mapping, &moved);

        let world = |tracks: &[RotationTrack], bone: usize| {
            (1..=bone).fold(Quat::IDENTITY, |w, b| {
                w * tracks.iter().find(|t| t.bone == b).unwrap().rotations[0]
            })
        };
        for bone in [1, 2] {
            let rest = |s: &Skeleton| (s.positions[bone + 1] - s.positions[bone]).normalize();
            let wanted = world(&moved.tracks, bone) * rest(&source);
            let got = world(&out.tracks, bone) * rest(&target);
            assert!(
                got.distance(wanted) < 1e-4,
                "bone {bone}: {got} vs {wanted}"
            );
        }
        // The hand follows the forearm rather than bending at the wrist.
        let wrist = &out.tracks.iter().find(|t| t.bone == 3).unwrap().rotations[0];
        assert!(wrist.angle_between(Quat::IDENTITY) < 1e-3);
    }

    /// Two source bones on one target: the deeper drives it, every time, and
    /// only one translation track comes out.
    #[test]
    fn a_doubly_mapped_bone_has_one_driver() {
        let source = rig(&[
            ("root", None, [0.0; 3]),
            ("pelvis", Some(0), [0.0, 1.0, 0.0]),
        ]);
        let target = rig(&[("Hips", None, [0.0, 1.0, 0.0])]);
        let mapping: HashMap<usize, usize> = [(0, 0), (1, 0)].into();
        let turn = Quat::from_rotation_y(0.6);
        let moved = clip(vec![key(0, Quat::IDENTITY), key(1, turn)]);
        for _ in 0..16 {
            let mapping = mapping.iter().map(|(a, b)| (*a, *b)).collect();
            let (out, _) = retarget(&source, &still(2), &target, &still(1), &mapping, &moved);
            assert!(out.tracks[0].rotations[0].angle_between(turn) < 1e-3);
        }
        let track = |bone, y| TranslationTrack {
            bone,
            times: vec![0.0],
            translations: vec![Vec3::Y * y],
        };
        let out = retarget_translations(
            &source,
            &RestTranslations::new(&source, &still(2)),
            &RestTranslations::new(&target, &still(1)),
            &mapping,
            &[track(0, 0.0), track(1, 0.25)],
            1.0,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].translations[0], Vec3::Y * 0.25);
    }

    /// A drop stays a drop when the source's parent frame is turned and the
    /// target's is not, which is the human library onto a Mixamo rig.
    #[test]
    fn a_fall_stays_vertical_between_differently_oriented_parents() {
        let source = rig(&[
            ("root", None, [0.0; 3]),
            ("pelvis", Some(0), [0.0, 1.0, 0.0]),
        ]);
        let target = rig(&[("Hips", None, [0.0, 1.0, 0.0])]);
        let turned = RestRotations {
            local: vec![
                Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2),
                Quat::IDENTITY,
            ],
        };
        let up = turned.local[0].inverse() * Vec3::Y;
        let out = retarget_translations(
            &source,
            &RestTranslations::new(&source, &turned),
            &RestTranslations::new(&target, &still(1)),
            &[(1, 0)].into(),
            &[TranslationTrack {
                bone: 1,
                times: vec![0.0],
                translations: vec![up * 0.2],
            }],
            1.0,
        );
        assert!(out[0].translations[0].distance(Vec3::Y * 0.2) < 1e-5);
    }
}
