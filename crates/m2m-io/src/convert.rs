//! FBX into the glTF document model.
//!
//! # Why this direction, and why glTF is the wire format
//!
//! `memory/architecture.md` §4 says bulk data crosses the IPC boundary as raw
//! bytes with a small JSON header, never as JSON numbers. That description is
//! glTF: a JSON header and a binary chunk. So rather than invent a private wire
//! format and a hand-written decoder on the other side, the app sends a `.glb`
//! and the frontend hands it to a loader that already exists.
//!
//! Which leaves one gap, filled here: an FBX has to reach [`glb::Document`]
//! before it can be written as one.
//!
//! # What this carries, and what it does not
//!
//! Carried: the node hierarchy with local transforms, triangulated meshes,
//! skins with their joint lists and inverse bind matrices, the unit scale, one
//! normal and UV per vertex, and each mesh's baseColor materials with their
//! embedded textures — so an FBX source keeps its shading on export (see
//! [`weld_by_source`] and [`read_material`]).
//!
//! And the clips, so an animated FBX plays its own motion (see [`read_clips`]).

use crate::fbx::dom::Scene;
use crate::fbx::geometry::{self, GeometricTransform};
use crate::fbx::{animation, model, skin, transform, FbxError};
use crate::glb;
use glam::{DMat4, DQuat, DVec3};
use std::collections::HashMap;

/// Most polygon corners one scene may expand to, over all its meshes.
///
/// [`geometry::parse`] bounds each mesh, but any number of models may draw the
/// same one.
const MAX_SCENE_CORNERS: usize = 16_777_216;

/// Centimetres per metre. FBX measures in the unit `UnitScaleFactor` declares,
/// counted in centimetres; glTF is defined in metres.
const CM_PER_M: f64 = 100.0;

/// Converts a parsed FBX scene into a glTF document.
///
/// # Errors
///
/// Propagates the geometry and skin readers' errors, and reports a cluster
/// whose bone is not a model in this scene as [`FbxError::Malformed`] — see the
/// note at that call site on why such a cluster cannot simply be dropped.
pub fn fbx_to_gltf(scene: &Scene) -> Result<glb::Document, FbxError> {
    let models = model::parse_all(scene);
    let (skins, _) = skin::parse_all(scene);

    // Parents before children, which is the order glTF node indices must be
    // resolvable in and the order `Node::parent` is written against.
    let mut order: Vec<i64> = Vec::new();
    let mut queue: Vec<i64> = models.roots.clone();
    while let Some(id) = queue.pop() {
        let Some(node) = models.get(id) else { continue };
        order.push(id);
        queue.extend(node.children.iter().rev().copied());
    }
    let index: HashMap<i64, usize> = order.iter().enumerate().map(|(i, &id)| (id, i)).collect();

    // The whole scene is scaled by putting the factor on the ROOT nodes, so
    // everything below inherits it and nothing else in this function has to
    // think about units. Inverse bind matrices are deliberately left unscaled:
    // a joint's world becomes `S · L` and its matrix stays `L⁻¹ · M`, so the
    // product is `S · M` — the bind pose, scaled, which is the intent. Scaling
    // both would cancel out and leave the mesh at its original size.
    let scale = scene.unit_scale.unwrap_or(1.0) / CM_PER_M;
    // glTF is Y-up. A Z-up file (3ds Max, CAD tools) is laid on its back
    // otherwise. The turn goes on the roots for the same reason the scale does.
    let upright = match scene.up_axis {
        Some(2) => DQuat::from_rotation_x(-std::f64::consts::FRAC_PI_2),
        Some(0) => DQuat::from_rotation_z(std::f64::consts::FRAC_PI_2),
        _ => DQuat::IDENTITY,
    };
    let to_gltf = DMat4::from_scale_rotation_translation(DVec3::splat(scale), upright, DVec3::ZERO);

    let mut nodes: Vec<glb::Node> = Vec::with_capacity(order.len());
    for &id in &order {
        let source = models.get(id).expect("built from the same order");
        nodes.push(glb::Node {
            name: source.name.clone(),
            parent: source.parent.and_then(|p| index.get(&p).copied()),
            transform: node_transform(
                source.local,
                transform::local_rotation(&source.transform),
                source.parent.is_none(),
                to_gltf,
            ),
            skin: None,
        });
    }

    let mut primitives: Vec<glb::Primitive> = Vec::new();
    let mut out_skins: Vec<glb::Skin> = Vec::new();
    let mut materials: Vec<glb::Material> = Vec::new();
    let mut binds: Vec<Option<BindPose>> = Vec::new();
    let (mut meshes, mut corners) = (0, 0);
    // Source Material id -> index into `materials`, so a material shared by two
    // meshes is written once.
    let mut material_of_id: HashMap<i64, usize> = HashMap::new();

    for (node_index, &id) in order.iter().enumerate() {
        // The materials this model draws with, each read once.
        let slots: Vec<usize> = scene
            .children_of(id, Some("Material"))
            .into_iter()
            .map(|material_id| {
                *material_of_id.entry(material_id).or_insert_with(|| {
                    materials.push(read_material(scene, material_id));
                    materials.len() - 1
                })
            })
            .collect();

        let mut drawn_by_model = false;
        for geometry_id in scene.children_of(id, Some("Geometry")) {
            let Some(object) = scene.object(geometry_id) else {
                continue;
            };
            // A control curve or a blend shape is a Geometry too, with no faces.
            if object.subclass != "Mesh" {
                continue;
            }
            let mesh =
                geometry::parse(object, GeometricTransform::for_geometry(scene, geometry_id))?;
            corners += mesh.vertex_source.len();
            if corners > MAX_SCENE_CORNERS {
                return Err(FbxError::Malformed {
                    what: "Geometry",
                    detail: format!("the scene draws more than {MAX_SCENE_CORNERS} corners"),
                });
            }

            // glTF gives a node one mesh and one skin. A second geometry on the
            // same model gets a node of its own, in the same place.
            let node = if drawn_by_model {
                nodes.push(glb::Node {
                    name: nodes[node_index].name.clone(),
                    parent: Some(node_index),
                    transform: glam::Mat4::IDENTITY.into(),
                    skin: None,
                });
                nodes.len() - 1
            } else {
                node_index
            };

            let mut joints = Vec::new();
            let mut weights = Vec::new();
            if let Some(source) = skins.iter().find(|s| s.geometry_id == geometry_id) {
                let (bound, _) = source.bind(&mesh)?;

                // `bind` numbers bones by their position in `clusters`, so the
                // joint list has to be every cluster in that order. A missing
                // bone cannot be dropped the way a writer drops it: dropping
                // one shifts every joint index after it, and the mesh would
                // deform to the wrong bones rather than to none.
                let mut joint_nodes = Vec::with_capacity(source.clusters.len());
                let mut inverse_bind_matrices = Vec::with_capacity(source.clusters.len());
                for cluster in &source.clusters {
                    let Some(&joint) = index.get(&cluster.bone_id) else {
                        return Err(FbxError::Malformed {
                            what: "skin cluster",
                            detail: format!(
                                "bone {} is not a model in this scene",
                                cluster.bone_id
                            ),
                        });
                    };
                    joint_nodes.push(joint);
                    // Placeholder: `rebind_from_hierarchy` fills the real inverse
                    // bind once the whole node graph exists. The cluster's own
                    // matrices cannot be composed directly — see that function.
                    inverse_bind_matrices.push(glam::Mat4::IDENTITY.to_cols_array());
                }

                joints = bound.indices;
                weights = bound.weights;
                nodes[node].skin = Some(out_skins.len());
                binds.push(BindPose::of(source));
                out_skins.push(glb::Skin {
                    joints: joint_nodes,
                    inverse_bind_matrices,
                });
            }

            // One glTF primitive per material, all of one mesh. Usually just one.
            let material_of = |triangle: usize| {
                let slot = mesh.triangle_materials.get(triangle).copied().unwrap_or(0);
                slots.get(slot as usize).or(slots.first()).copied()
            };
            let triangles = 0..mesh.triangle_count();
            let mut drawn: Vec<Option<usize>> = triangles.clone().map(material_of).collect();
            drawn.sort_unstable();
            drawn.dedup();
            for material in drawn {
                let part = triangles.clone().filter(|&t| material_of(t) == material);
                let welded = weld_by_source(&mesh, part, &joints, &weights);
                primitives.push(glb::Primitive {
                    mesh: meshes,
                    node: Some(node),
                    positions: welded.positions,
                    normals: welded.normals,
                    uvs: welded.uvs,
                    material,
                    indices: welded.indices,
                    joints: welded.joints,
                    weights: welded.weights,
                    colors: Vec::new(),
                });
            }
            meshes += 1;
            drawn_by_model = true;
        }
    }

    let mut document = glb::Document {
        nodes,
        primitives,
        materials,
        skins: out_skins,
        clips: Vec::new(),
        report: glb::GlbReport::default(),
    };
    document.clips = read_clips(scene, &models, &index, &document.nodes, to_gltf);
    pose_meshes(&mut document, &binds, to_gltf);
    rebind_from_hierarchy(&mut document);
    Ok(document)
}

/// A model's local matrix as its glTF node carries it. A root also takes on the
/// scene's unit and up axis. `turn` is the model's own, for when `local` is scaled
/// to nothing and has no direction left to decompose.
fn node_transform(local: DMat4, turn: DMat4, root: bool, to_gltf: DMat4) -> glb::Trs {
    let (mut scale, mut rotation, mut translation) = local.to_scale_rotation_translation();
    if !rotation.is_finite() {
        rotation = DQuat::from_mat4(&turn);
    }
    if root {
        let (unit, upright, _) = to_gltf.to_scale_rotation_translation();
        scale *= unit;
        translation = to_gltf.transform_point3(translation);
        rotation = upright * rotation;
    }
    // The file's own angles may not be numbers.
    if !rotation.is_finite() {
        rotation = DQuat::IDENTITY;
    }
    glb::Trs {
        translation: translation.as_vec3().to_array(),
        rotation: rotation.as_quat().to_array(),
        scale: scale.as_vec3().to_array(),
    }
}

/// The scene's clips, on the converted nodes.
///
/// Each key goes through the same chain as the rest pose, because the chain is
/// not separable: a pivot turns rotation into movement, and a mirrored scale
/// decomposes into a turn.
fn read_clips(
    scene: &Scene,
    models: &model::ModelTree,
    index: &HashMap<i64, usize>,
    nodes: &[glb::Node],
    to_gltf: DMat4,
) -> Vec<glb::Clip> {
    let (clips, _) = animation::playable(scene, models);
    let mut budget = animation::MAX_ADDED_KEYS;
    let convert = |clip: animation::Clip| {
        // Translation, rotation, scale: the tracks of one model, in file order.
        let mut order = Vec::new();
        let mut tracks: HashMap<i64, [Option<animation::Track>; 3]> = HashMap::new();
        for track in clip.tracks {
            let slots = tracks.entry(track.model).or_insert_with(|| {
                order.push(track.model);
                [None, None, None]
            });
            slots[track.kind as usize].get_or_insert(track);
        }
        let channels = order.iter().filter_map(|id| {
            let node = *index.get(id)?;
            let model = models.get(*id)?;
            Some(read_channels(
                models,
                model,
                &tracks[id],
                node,
                &nodes[node],
                to_gltf,
                &mut budget,
            ))
        });
        glb::Clip {
            name: clip.name,
            duration: clip.duration as f32,
            channels: channels.flatten().collect(),
        }
    };
    clips.into_iter().map(convert).collect()
}

/// One model's channels in one clip.
// ponytail: the parent is taken at rest. Only a parent whose SCALE is animated,
// over a child that opts out of inheriting it, would need the parent's own key.
fn read_channels(
    models: &model::ModelTree,
    model: &model::Model,
    tracks: &[Option<animation::Track>; 3],
    node: usize,
    rest: &glb::Node,
    to_gltf: DMat4,
    budget: &mut usize,
) -> Vec<glb::Channel> {
    let mut times: Vec<f32> = tracks
        .iter()
        .flatten()
        .flat_map(|t| t.times.clone())
        .collect();
    times.sort_by(f32::total_cmp);
    times.dedup();
    // Turning about a pivot moves the node along an arc, which needs keys of its own.
    let chain = &model.transform;
    let pivots = [
        chain.rotation_pivot,
        chain.scaling_pivot,
        chain.scaling_offset,
    ];
    if tracks[1].is_some() && pivots.iter().any(|&p| p != DVec3::ZERO) {
        let mut arc = Vec::with_capacity(times.len());
        for pair in times.windows(2) {
            let gap = pair[1] - pair[0];
            let pieces = animation::pieces(f64::from(gap), budget);
            arc.extend((0..pieces).map(|i| pair[0] + gap * i as f32 / pieces as f32));
        }
        arc.extend(times.last());
        times = arc;
    }

    let parent = model.parent.and_then(|id| models.get(id));
    let parent = parent.map(|p| transform::ParentTransform {
        local: p.local,
        world: p.world,
    });
    let resting = transform::local_rotation(&model.transform);
    let chain = |data: &transform::TransformData, turn: DMat4| {
        // A parent resting at no scale has nothing to pass on, but may grow.
        transform::generate_rotated(data, turn, parent)
            .or_else(|| transform::generate_rotated(data, turn, None))
            .unwrap_or(DMat4::IDENTITY)
    };
    // Which side of zero each axis is scaled on, for keys that sit at zero.
    let mut sides: [f64; 3] = std::array::from_fn(|axis| {
        let keyed = tracks[2]
            .iter()
            .flat_map(|t| t.values.iter().skip(axis).step_by(3));
        let first = keyed.copied().find(|&v| v != 0.0);
        first
            .map_or(model.transform.scale[axis], f64::from)
            .signum()
    });
    let mut cursors = [0usize; 3];
    let mut keys: Vec<glb::Trs> = Vec::with_capacity(times.len());
    for &time in &times {
        let mut at = |slot: usize| {
            let track = tracks[slot].as_ref()?;
            Some(sample(track, time, &mut cursors[slot]))
        };
        let mut data = model.transform;
        if let Some([x, y, z, _]) = at(0) {
            data.translation = DVec3::new(x, y, z);
        }
        let turn = at(1).map_or(resting, |q| DMat4::from_quat(DQuat::from_array(q)));
        if let Some([x, y, z, _]) = at(2) {
            data.scale = DVec3::new(x, y, z);
        }
        let mut key = node_transform(chain(&data, turn), turn, parent.is_none(), to_gltf);
        // Scaled to nothing, a mirrored part forgets it was mirrored, and would flip
        // on the way there. A hair of scale on the same side keeps its direction.
        let mut solid = data;
        for (axis, side) in sides.iter_mut().enumerate() {
            if data.scale[axis] == 0.0 {
                solid.scale[axis] = *side * 1e-6;
            } else {
                *side = data.scale[axis].signum();
            }
        }
        if solid.scale != data.scale {
            let solid = chain(&solid, turn);
            key.rotation = node_transform(solid, turn, parent.is_none(), to_gltf).rotation;
        }
        // Neighbouring turns on one side, or a player takes the long way round.
        let turn = glam::Quat::from_array(key.rotation);
        let before = keys
            .last()
            .map_or(turn, |k| glam::Quat::from_array(k.rotation));
        if before.dot(turn) < 0.0 {
            key.rotation = (-turn).to_array();
        }
        keys.push(key);
    }

    let rest = &rest.transform;
    let channel = |slot: usize, path, resting: &[f32], values: Vec<f32>| {
        // A part the file does not key is written only if the chain moved it.
        let still = |key: &[f32]| key.iter().zip(resting).all(|(a, b)| (a - b).abs() < 1e-5);
        let moves = tracks[slot].is_some() || !values.chunks_exact(resting.len()).all(still);
        moves.then(|| glb::Channel {
            node,
            path,
            times: times.clone(),
            values,
        })
    };
    let translations = keys.iter().flat_map(|k| k.translation).collect();
    let rotations = keys.iter().flat_map(|k| k.rotation).collect();
    let scales = keys.iter().flat_map(|k| k.scale).collect();
    [
        channel(0, glb::Path::Translation, &rest.translation, translations),
        channel(1, glb::Path::Rotation, &rest.rotation, rotations),
        channel(2, glb::Path::Scale, &rest.scale, scales),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// A track's value at `time`, held outside its keys. A vector leaves the fourth
/// component at zero. `from` only moves forward, so times must ascend.
fn sample(track: &animation::Track, time: f32, from: &mut usize) -> [f64; 4] {
    let stride = track.kind.stride();
    let key = |i: usize| {
        let mut out = [0.0; 4];
        for (out, value) in out
            .iter_mut()
            .zip(&track.values[i * stride..(i + 1) * stride])
        {
            *out = f64::from(*value);
        }
        glam::DVec4::from_array(out)
    };
    while track.times.get(*from + 1).is_some_and(|&next| next <= time) {
        *from += 1;
    }
    let (start, a) = (track.times[*from], key(*from));
    let Some(&end) = track.times.get(*from + 1).filter(|_| time > start) else {
        return a.to_array();
    };
    let (b, t) = (key(*from + 1), f64::from((time - start) / (end - start)));
    if stride == 4 {
        return DQuat::from_vec4(a).slerp(DQuat::from_vec4(b), t).to_array();
    }
    a.lerp(b, t).to_array()
}

/// Where a skin's bones and mesh stood when it was bound, in file space.
struct BindPose {
    bones: Vec<DMat4>,
    mesh: DMat4,
}

impl BindPose {
    /// `None` when the file does not say, or contradicts itself.
    ///
    /// `Transform` takes the mesh into the bone, so `TransformLink * Transform` is
    /// the mesh, and the same one for every cluster. Measured on the Mixamo and
    /// MakeHuman rigs, whose 324 clusters all agree. Failing that, a file may have
    /// stored the mesh itself, as the SDK's API hands it out.
    fn of(source: &skin::Skin) -> Option<Self> {
        let agreed = |mesh_of: fn(&skin::Cluster) -> DMat4| {
            let mesh = mesh_of(source.clusters.first()?);
            let slack = 1e-3 * mesh.w_axis.length().max(1.0);
            let agree = |c| mesh_of(c).abs_diff_eq(mesh, slack);
            (mesh.is_finite() && source.clusters.iter().all(agree)).then_some(mesh)
        };
        let mesh =
            agreed(|c| c.transform_link * c.transform).or_else(|| agreed(|c| c.transform))?;
        (source.report.matrices_defaulted == 0).then(|| Self {
            bones: source.clusters.iter().map(|c| c.transform_link).collect(),
            mesh,
        })
    }
}

/// Whether a matrix only moves and turns.
fn is_rigid(m: &DMat4) -> bool {
    m.is_finite()
        && [m.x_axis, m.y_axis, m.z_axis]
            .iter()
            .all(|axis| (axis.length() - 1.0).abs() < 0.01)
}

/// Moves each skinned mesh to the pose its bones are in.
///
/// A file saved mid-pose keeps its mesh where it was bound and its bones where
/// they were left. [`rebind_from_hierarchy`] takes the two as they stand, so
/// without this the mesh stays behind and every clip bends it off its joints.
///
/// A bind is only believed when the bones differ from it by a rigid move:
/// exporters disagree about the unit it is in (see [`rebind_from_hierarchy`]), and
/// that shows as a scale.
fn pose_meshes(document: &mut glb::Document, binds: &[Option<BindPose>], to_gltf: DMat4) {
    let world = document.world_transforms();
    // Per joint, the whole way from a mesh-local point to its posed place.
    let moved: Vec<Option<Vec<DMat4>>> = document
        .skins
        .iter()
        .zip(binds)
        .enumerate()
        .map(|(index, (skin, bind))| {
            let bind = bind.as_ref()?;
            let moves: Vec<DMat4> = skin
                .joints
                .iter()
                .zip(&bind.bones)
                .map(|(&joint, link)| world[joint].as_dmat4() * (to_gltf * *link).inverse())
                .collect();
            // A hundredth of a degree or a tenth of a millimetre is rounding.
            let posed = moves.iter().any(|m| !m.abs_diff_eq(DMat4::IDENTITY, 1e-4));
            // Its node's place stands in for a bind in some other unit.
            let node = document.nodes.iter().position(|n| n.skin == Some(index))?;
            let place = world[node].as_dmat4();
            let bound = to_gltf * bind.mesh;
            let mesh = if is_rigid(&(place * bound.inverse())) {
                bound
            } else {
                place
            };
            (posed && moves.iter().all(is_rigid)).then(|| moves.iter().map(|m| *m * mesh).collect())
        })
        .collect();

    for primitive in &mut document.primitives {
        let Some(node) = primitive.node else { continue };
        let Some(moves) = document.nodes[node]
            .skin
            .and_then(|s| moved.get(s)?.as_ref())
        else {
            continue;
        };
        let back = world[node].as_dmat4().inverse();
        if !back.is_finite() {
            continue;
        }
        let blend = |vertex: usize| {
            let influences = vertex * 4..vertex * 4 + 4;
            let mut sum = DMat4::ZERO;
            for (&joint, &weight) in primitive.joints[influences.clone()]
                .iter()
                .zip(&primitive.weights[influences])
            {
                sum += moves[joint as usize] * f64::from(weight);
            }
            back * sum
        };
        for vertex in 0..primitive.positions.len() / 3 {
            let blend = blend(vertex);
            let at = &mut primitive.positions[vertex * 3..vertex * 3 + 3];
            let point = blend.transform_point3(glam::Vec3::from_slice(at).as_dvec3());
            at.copy_from_slice(&point.as_vec3().to_array());
            if let Some(normal) = primitive.normals.get_mut(vertex * 3..vertex * 3 + 3) {
                let turned = blend.transform_vector3(glam::Vec3::from_slice(normal).as_dvec3());
                normal.copy_from_slice(&turned.normalize_or_zero().as_vec3().to_array());
            }
        }
    }
}

/// Computes every skin's inverse-bind matrices from the converted node
/// hierarchy, replacing the placeholders left during conversion.
///
/// # Why not the cluster matrices
///
/// An FBX cluster records two matrices, `TransformLink` (the bone's bind) and
/// `Transform` (named "the mesh's bind"), and the textbook inverse bind is
/// `inverse(TransformLink) * Transform`. That is only safe when an exporter
/// writes those two fields in agreement. They do not always: MakeHuman writes
/// `Transform` as the bone's *own* `inverse(TransformLink)` (per-bone, not the
/// mesh's), so `inverse(TransformLink) * Transform` becomes
/// `inverse(TransformLink)²` — a double inverse that folds the mesh up. It also
/// mixes units, since the skeleton sits under a 0.01 armature while the mesh
/// does not. Validated against Maya's FBX SDK: for MakeHuman's hips our
/// composed matrix was `(-73,-148,39)` where the SDK's bind is `(-39,-78,0)`.
///
/// # What this does instead
///
/// The node hierarchy is the one space the joints and the mesh already share.
/// An import is at its bind pose, so a joint's inverse bind is just
/// `inverse(jointWorld) * meshWorld`, every term read from `world_transforms` —
/// no dependence on how a particular file spaced or named its cluster matrices.
/// (It is what the exporter already does when it rebinds a fitted skeleton.)
fn rebind_from_hierarchy(document: &mut glb::Document) {
    use glam::Mat4;
    let world = document.world_transforms();
    // A skin is carried by its mesh node; that node's world transform places the
    // geometry the inverse bind has to undo.
    let mesh_world: std::collections::HashMap<usize, Mat4> = document
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(node, n)| {
            n.skin
                .map(|skin| (skin, world.get(node).copied().unwrap_or(Mat4::IDENTITY)))
        })
        .collect();
    for (index, skin) in document.skins.iter_mut().enumerate() {
        let mesh = mesh_world.get(&index).copied().unwrap_or(Mat4::IDENTITY);
        for (slot, &joint) in skin.joints.iter().enumerate() {
            let joint_world = world.get(joint).copied().unwrap_or(Mat4::IDENTITY);
            if let Some(ibm) = skin.inverse_bind_matrices.get_mut(slot) {
                *ibm = (joint_world.inverse() * mesh).to_cols_array();
            }
        }
    }
}

/// Reads a `Material` object's baseColor: its diffuse colour and, when it has an
/// embedded texture, the image bytes.
///
/// Follows the FBX connection chain `Material <- Texture <- Video` (the writer's
/// direction, reversed) and reads the `Video`'s embedded `Content`. An external
/// texture — a `Video` with a filename but no `Content` — keeps the colour but
/// no image, exactly as the glTF reader treats a texture stored by URI.
fn read_material(scene: &Scene, material_id: i64) -> glb::Material {
    let diffuse = scene
        .object(material_id)
        .and_then(|m| m.property("DiffuseColor"))
        .and_then(|p| p.as_vec3())
        .unwrap_or([1.0, 1.0, 1.0]);
    let base_color_factor = [diffuse[0] as f32, diffuse[1] as f32, diffuse[2] as f32, 1.0];

    // A material's textures each feed one property, and only one of those is the
    // colour. Applications name it differently: `DiffuseColor`,
    // `Maya|TEX_color_map`, `Maya|baseColor`, `3dsMax|...|base_color_map`.
    let feeds_colour = |link: &&crate::fbx::dom::Link| {
        let Some(property) = &link.property else {
            return true;
        };
        let name = property.to_lowercase();
        let other = [
            "emi", "spec", "ambient", "transp", "reflect", "coat", "sheen",
        ];
        (name.contains("diffuse") || name.contains("color"))
            && !other.iter().any(|word| name.contains(word))
    };
    let base_color_image = scene
        .links
        .get(&material_id)
        .into_iter()
        .flat_map(|links| &links.children)
        .filter(feeds_colour)
        .map(|link| link.id)
        .find(|&id| scene.object(id).is_some_and(|o| o.kind == "Texture"))
        .and_then(|texture| scene.children_of(texture, Some("Video")).first().copied())
        .and_then(|video| scene.object(video))
        .and_then(embedded_image);

    glb::Material {
        base_color_factor,
        base_color_image,
    }
}

/// The image bytes embedded in a `Video` object's `Content` child, when present.
fn embedded_image(video: &crate::fbx::dom::Object) -> Option<glb::Image> {
    let content = video.node.children.iter().find(|n| n.name == "Content")?;
    let bytes = content.properties.iter().find_map(|p| match p {
        crate::fbx::binary::FbxProperty::Raw(bytes) if !bytes.is_empty() => Some(bytes.clone()),
        _ => None,
    })?;
    // Distinguish PNG from JPEG by signature; the FBX does not record the type.
    let mime = if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        "image/png"
    } else if bytes.starts_with(&[0xFF, 0xD8]) {
        "image/jpeg"
    } else {
        return None; // TGA, PSD, TIFF: glTF has no way to carry them
    };
    Some(glb::Image {
        data: bytes,
        mime: mime.to_owned(),
    })
}

/// A mesh collapsed from per-corner vertices to as few as its shading allows.
struct Welded {
    positions: Vec<f32>,
    indices: Vec<u32>,
    joints: Vec<u16>,
    weights: Vec<f32>,
    /// One normal per vertex, or empty.
    normals: Vec<f32>,
    /// One UV per vertex, V flipped to glTF's axis, or empty.
    uvs: Vec<f32>,
}

/// Collapses the per-corner expansion of `triangles`.
///
/// Corners merge when they share a source vertex, a UV and a normal. Position and
/// skin weights belong to the source vertex, so nothing is lost. Merging on the
/// source vertex alone would be smaller, and smears the texture across every
/// triangle along a UV seam, because a vertex there has two UVs and keeps one.
///
/// `joints` and `weights` are `MAX_INFLUENCES` per corner and may be empty for
/// an unskinned mesh, in which case they stay empty.
fn weld_by_source(
    mesh: &geometry::MeshGeometry,
    triangles: impl Iterator<Item = usize>,
    joints: &[u16],
    weights: &[f32],
) -> Welded {
    use m2m_core::skinning::MAX_INFLUENCES;

    // First-seen order, so the result is deterministic.
    let mut new_index: HashMap<(u32, [i32; 5]), u32> = HashMap::new();
    let mut indices = Vec::new();
    let mut positions: Vec<f32> = Vec::new();
    let mut out_joints = Vec::new();
    let mut out_weights = Vec::new();
    let mut out_normals = Vec::new();
    let mut out_uvs = Vec::new();
    // A stray NaN in a file must not reach the GPU or the solver.
    let finite = |v: &f32| if v.is_finite() { *v } else { 0.0 };

    let corners = triangles
        .flat_map(|t| &mesh.indices[t * 3..t * 3 + 3])
        .map(|&corner| corner as usize);
    for corner in corners {
        let normal = mesh
            .normals
            .as_ref()
            .and_then(|n| n.get(corner * 3..corner * 3 + 3));
        let uv = mesh
            .uvs
            .as_ref()
            .and_then(|u| u.get(corner * 2..corner * 2 + 2));
        // Rounded, because exporters recompute "the same" normal per corner: to
        // about a tenth of a degree, and a tenth of a texel at 8K.
        let mut shading = [0i32; 5];
        for (slot, v) in normal.into_iter().flatten().enumerate() {
            shading[slot] = (v * 512.0).round() as i32;
        }
        for (slot, v) in uv.into_iter().flatten().enumerate() {
            shading[3 + slot] = (v * 65536.0).round() as i32;
        }
        let next = positions.len() as u32 / 3;
        let index = *new_index
            .entry((mesh.vertex_source[corner], shading))
            .or_insert(next);
        indices.push(index);
        if index != next {
            continue;
        }
        positions.extend(
            mesh.positions[corner * 3..corner * 3 + 3]
                .iter()
                .map(finite),
        );
        if !joints.is_empty() {
            let base = corner * MAX_INFLUENCES;
            out_joints.extend_from_slice(&joints[base..base + MAX_INFLUENCES]);
            out_weights.extend_from_slice(&weights[base..base + MAX_INFLUENCES]);
        }
        out_normals.extend(normal.into_iter().flatten().map(finite));
        if let Some(uv) = uv {
            // FBX's V axis runs opposite to glTF's; flip it back.
            out_uvs.extend([finite(&uv[0]), 1.0 - finite(&uv[1])]);
        }
    }

    // Only keep attributes that came out complete — one per welded vertex — so a
    // partially-read layer is dropped rather than misaligned.
    let vertices = positions.len() / 3;
    if out_normals.len() != vertices * 3 {
        out_normals.clear();
    }
    if out_uvs.len() != vertices * 2 {
        out_uvs.clear();
    }

    Welded {
        positions,
        indices,
        joints: out_joints,
        weights: out_weights,
        normals: out_normals,
        uvs: out_uvs,
    }
}
