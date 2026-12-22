//! Reading glTF 2.0, in its self-contained binary form (`.glb`).
//!
//! # Why only self-contained files
//!
//! A `.gltf` file may point its buffers and images at arbitrary URIs — relative
//! file paths, absolute paths, `http://`, `data:`. Honouring those turns
//! "open this model" into "let this file choose what to read off the disk and
//! the network". This reader resolves **only** the BIN chunk embedded in the
//! `.glb` container, and reports any external reference as
//! [`GlbError::ExternalBuffer`] rather than fetching it.
//!
//! That is not a limitation for this app: the templates in `assets/rigs` and
//! everything the exporter writes are self-contained `.glb`.
//!
//! # Trust boundary
//!
//! Same rule as the FBX readers: malformed input returns an error, never a
//! panic, hang, or OOM. See [`crate::fbx`].

mod write;
pub use write::write;

pub mod graft;

use std::collections::HashMap;

/// What went wrong reading a `.glb`.
#[derive(Debug, thiserror::Error)]
pub enum GlbError {
    /// The container or its JSON did not parse, or failed glTF validation.
    #[error("not a valid glb: {0}")]
    Invalid(#[from] gltf::Error),
    /// The JSON chunk is not readable as JSON, so nothing in it can be checked.
    ///
    /// glTF requires the chunk to be valid UTF-8 JSON. We refuse rather than
    /// hand it to the `gltf` crate, which is more permissive in ways that leave
    /// our index checks skipped — see [`check_indices`].
    #[error("the glb's JSON chunk is not valid JSON")]
    UnreadableJson,
    /// The file has no BIN chunk, so its accessors resolve to nothing.
    #[error("glb has no binary chunk")]
    NoBinaryChunk,
    /// A buffer points somewhere outside the file. Deliberately not followed.
    #[error("buffer {index} refers to external data, which is not read")]
    ExternalBuffer {
        /// Which buffer.
        index: usize,
    },
    /// The assembled document could not be serialized to JSON.
    ///
    /// In practice a count that does not fit where glTF puts it; this writer
    /// builds the structure itself, so a malformed one is a bug here rather
    /// than something a caller can provoke with data.
    #[error("could not serialize glb json: {0}")]
    Serialize(String),
    /// The GLB container header is malformed.
    ///
    /// Checked here rather than left to the `gltf` crate because that crate
    /// computes `header.length - 12` on a length read straight from the file
    /// (`gltf-1.4.1/src/binary.rs:252`). A declared length below 12 underflows:
    /// harmless in release, a panic in any debug build — and `cargo test` is a
    /// debug build. Found by fuzzing.
    #[error("malformed glb header: {reason}")]
    MalformedHeader {
        /// What was wrong with it.
        reason: &'static str,
    },
    /// An index in the JSON points past the end of the array it indexes.
    ///
    /// Checked here because the `gltf` crate's own validation dereferences some
    /// of these before it validates them — `root.accessors[index]` in
    /// `gltf-json-1.4.1/src/mesh.rs:151`, for one — so an out-of-range index
    /// panics the validator instead of being reported by it. That is a panic on
    /// file content in release, not just debug. Found by fuzzing.
    #[error("{owner} index {index} is out of range: only {len} {target} exist")]
    IndexOutOfRange {
        /// What held the index.
        owner: &'static str,
        /// What it indexes.
        target: &'static str,
        /// The offending value.
        index: usize,
        /// How many exist.
        len: usize,
    },
    /// A mesh primitive without positions cannot be drawn or skinned.
    #[error("mesh primitive {primitive} of mesh {mesh} has no POSITION attribute")]
    NoPositions {
        /// Which mesh.
        mesh: usize,
        /// Which primitive within it.
        primitive: usize,
    },
}

/// One drawable primitive, triangulated.
#[derive(Debug, Clone, PartialEq)]
pub struct Primitive {
    /// Which glTF mesh this belongs to.
    ///
    /// A glTF mesh holds one primitive per material, and importers usually
    /// merge them into a single object — Blender does. So the number of
    /// primitives is not the number of meshes, and comparing the two is a
    /// mistake: `human-jay.glb` is one mesh of 22 primitives.
    pub mesh: usize,
    /// The node that carries this primitive's mesh, or `None` when the mesh is
    /// not instanced by any node.
    pub node: Option<usize>,
    /// `x, y, z` per vertex, in the mesh's own space.
    pub positions: Vec<f32>,
    /// `x, y, z` per vertex — `NORMAL` — empty when the primitive carries none.
    ///
    /// Read so an export that keeps the source's shading can write them; the rig
    /// itself does not use them.
    pub normals: Vec<f32>,
    /// `u, v` per vertex — `TEXCOORD_0` — empty when the primitive carries none.
    ///
    /// The texture coordinates a material's image is sampled through; kept for
    /// the same reason as `normals`.
    pub uvs: Vec<f32>,
    /// The material this primitive draws with, as an index into
    /// [`Document::materials`], or `None` for the default material.
    pub material: Option<usize>,
    /// Triangle corners into `positions`. Always a multiple of three.
    pub indices: Vec<u32>,
    /// Four joint indices per vertex, empty when unskinned.
    ///
    /// These index the *skin's joint list*, not the node list — resolve them
    /// through [`Skin::joints`].
    pub joints: Vec<u16>,
    /// Four weights per vertex, matching `joints`.
    pub weights: Vec<f32>,
    /// Four floats per vertex — `COLOR_0`, RGBA — empty when the primitive
    /// carries no vertex colours.
    ///
    /// The reader does not populate this (a mesh's colours are not part of what
    /// the rig pipeline needs), so it is written but not read back: it exists
    /// for overlays the app bakes in, such as the weight-paint view, where the
    /// viewer's loader reads the colours we write.
    pub colors: Vec<f32>,
}

/// A material's baseColor: a factor and, when present, an image sampled by the
/// primitive's UVs. Only the baseColor is kept — it is what a rigged export
/// needs to look like the model it came from, and the rest of a PBR material
/// (metallic, roughness, normal maps) is not something the rig pipeline touches.
#[derive(Debug, Clone, PartialEq)]
pub struct Material {
    /// Linear RGBA baseColor factor, `[1,1,1,1]` when the file gives none.
    pub base_color_factor: [f32; 4],
    /// The baseColor texture's image, when the material has one.
    pub base_color_image: Option<Image>,
}

/// An embedded image: its bytes and MIME type, exactly as the file stored them.
#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    /// The encoded image bytes (PNG or JPEG).
    pub data: Vec<u8>,
    /// The MIME type, e.g. `image/png`.
    pub mime: String,
}

/// A node's local transform, kept as TRS rather than a matrix so a bone's
/// rotation survives the round trip unmultiplied.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Trs {
    /// Local translation.
    pub translation: [f32; 3],
    /// Local rotation, xyzw.
    pub rotation: [f32; 4],
    /// Local scale.
    pub scale: [f32; 3],
}

impl From<glam::Mat4> for Trs {
    fn from(matrix: glam::Mat4) -> Self {
        let (scale, rotation, translation) = matrix.to_scale_rotation_translation();
        Self {
            translation: translation.to_array(),
            rotation: rotation.to_array(),
            scale: scale.to_array(),
        }
    }
}

/// One node of the scene graph.
#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    /// Its name, empty when the file gives none.
    pub name: String,
    /// Index of its parent, or `None` for a root.
    pub parent: Option<usize>,
    /// Local transform.
    pub transform: Trs,
    /// The skin that deforms this node's mesh, if it has one.
    ///
    /// glTF puts the skin on the node, not the mesh, so a round trip that
    /// dropped this would write an armature and a mesh with no connection
    /// between them — the mesh would import unweighted.
    pub skin: Option<usize>,
}

/// A skin: the joints that deform a mesh, and their bind pose.
#[derive(Debug, Clone, PartialEq)]
pub struct Skin {
    /// Node indices of the joints, in the order the primitives' joint indices
    /// refer to them.
    pub joints: Vec<usize>,
    /// One 4x4 column-major inverse bind matrix per joint. Empty when the file
    /// omits them, which glTF allows and which means "all identity".
    pub inverse_bind_matrices: Vec<[f32; 16]>,
}

/// Which property of a node a channel animates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    /// Three floats per key.
    Translation,
    /// Four floats per key, xyzw.
    Rotation,
    /// Three floats per key.
    Scale,
    /// Morph target weights; `stride` is the target count, so it varies.
    MorphWeights,
}

impl Path {
    /// Floats per key, or `None` for morph weights, whose stride depends on the
    /// mesh rather than the path.
    pub fn stride(self) -> Option<usize> {
        match self {
            Self::Translation | Self::Scale => Some(3),
            Self::Rotation => Some(4),
            Self::MorphWeights => None,
        }
    }
}

/// One animated property of one node.
#[derive(Debug, Clone, PartialEq)]
pub struct Channel {
    /// The node this drives.
    pub node: usize,
    /// Which property.
    pub path: Path,
    /// Key times in seconds, ascending.
    pub times: Vec<f32>,
    /// Key values, `times.len()` keys' worth.
    pub values: Vec<f32>,
}

/// One animation.
#[derive(Debug, Clone, PartialEq)]
pub struct Clip {
    /// Its name, empty when the file gives none.
    pub name: String,
    /// Largest key time across its channels, in seconds.
    pub duration: f32,
    /// Its channels.
    pub channels: Vec<Channel>,
}

/// What reading had to skip, rather than fail on.
///
/// Same principle as the FBX reader's reports: a file that is unusual is not a
/// file that is broken, and the caller decides which of these matter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GlbReport {
    /// Primitives that were not triangles (points, lines, strips, fans).
    pub non_triangle_primitives: usize,
    /// Channels whose sampler had no input or output accessor.
    pub channels_without_data: usize,
    /// Channels animating morph weights, which this does not expand.
    pub morph_channels: usize,
    /// Primitives with JOINTS_0 but no WEIGHTS_0, or the reverse.
    pub half_skinned_primitives: usize,
    /// Primitives declaring JOINTS_1 or beyond, whose influences past the
    /// fourth are not read.
    ///
    /// glTF stores bone influences in sets of four; a vertex needing more than
    /// four uses JOINTS_1/WEIGHTS_1 as well. This reader takes set 0 only, so
    /// those extra influences are dropped. Counted rather than silent, because
    /// dropping an influence changes how the mesh deforms and O9 requires an
    /// existing rig to survive import intact (`memory/todo.md` P3-0).
    pub primitives_over_influence_limit: usize,
    /// Triangles dropped for naming a vertex the primitive does not have.
    ///
    /// glTF validation checks that an accessor fits inside its buffer, not that
    /// the *values* in an index accessor are vertices that exist — so a file can
    /// pass validation and still say "draw vertex 49233" of a 995-vertex mesh.
    /// Found by fuzzing. Dropped rather than errored, so one bad triangle does
    /// not make a mesh unopenable, and counted so a caller can tell.
    pub out_of_range_triangles: usize,
    /// Trailing indices that did not complete a triangle.
    pub incomplete_triangles: usize,
    /// Non-finite floats replaced with zero.
    ///
    /// A file can hold NaN or infinity anywhere it holds a float. They are
    /// replaced at the boundary rather than carried, for two reasons. A NaN
    /// vertex makes a mesh vanish with nothing to say where it started — the
    /// FBX reader learned that in session 019 — and JSON has no way to write
    /// one, so `serde_json` emits `null` and the exported file cannot be read
    /// back, by us or anyone. Found by fuzzing the round trip.
    pub non_finite_values: usize,
    /// Accessors skipped for declaring a type glTF does not allow there.
    ///
    /// The `gltf` crate reads an accessor into a fixed Rust type and
    /// `debug_assert!`s that the sizes agree
    /// (`gltf-1.4.1/src/accessor/util.rs:371`), so a file declaring POSITION as
    /// anything but VEC3/f32 panics it in a debug build — and `cargo test` is a
    /// debug build. Checking the declared type first turns that into a skip.
    /// Found by fuzzing.
    pub invalid_accessors: usize,
}

/// A `.glb` read into the parts this app cares about.
#[derive(Debug, Clone, PartialEq)]
pub struct Document {
    /// Scene nodes, indexed as the file indexes them.
    pub nodes: Vec<Node>,
    /// Triangulated primitives.
    pub primitives: Vec<Primitive>,
    /// Materials, indexed as the file indexes them; a primitive names one by
    /// index. Empty when the reader was not asked to keep shading.
    pub materials: Vec<Material>,
    /// Skins.
    pub skins: Vec<Skin>,
    /// Animations.
    pub clips: Vec<Clip>,
    /// What was skipped.
    pub report: GlbReport,
}

impl Primitive {
    /// Moves the geometry itself, for a node that will no longer do it.
    pub fn bake(&mut self, matrix: glam::Mat4) {
        for point in self.positions.chunks_exact_mut(3) {
            let moved = matrix.transform_point3(glam::Vec3::from_slice(point));
            point.copy_from_slice(&moved.to_array());
        }
        let normal_matrix = matrix.inverse().transpose();
        for normal in self.normals.chunks_exact_mut(3) {
            let moved = normal_matrix.transform_vector3(glam::Vec3::from_slice(normal));
            normal.copy_from_slice(&moved.normalize_or_zero().to_array());
        }
        // A mirroring matrix turns triangles inside out unless they are rewound.
        if matrix.determinant() < 0.0 {
            for triangle in self.indices.chunks_exact_mut(3) {
                triangle.swap(1, 2);
            }
        }
    }
}

impl Document {
    /// Joints of a skin that no vertex is weighted to.
    ///
    /// A skin's joint list is not the same as the set of bones that deform the
    /// mesh, and the difference is not a defect. Three kinds of bone show up
    /// here in real files:
    ///
    /// - **Roots and leaf tips.** Our own `rig-human` has three: `root` and the
    ///   two `thumb_04_leaf` bones. They mark structure and orientation.
    /// - **Controls.** An `african buffalo.glb` supplied as reference carries
    ///   `PoleTarget.L/R` and `PoleTargetBack.L/R`, which drive an IK solve and
    ///   sit *outside* the body on purpose — a pole target belongs in front of
    ///   the knee, not inside it.
    /// - Bones left over from an authoring rig that the exporter kept.
    ///
    /// Callers need this because anything that asks "is this bone inside the
    /// mesh" or "should this bone be exported" gets the wrong answer for them.
    /// Returns indices into `skin.joints`.
    pub fn non_deforming_joints(&self, index: usize) -> Vec<usize> {
        let Some(skin) = self.skins.get(index) else {
            return Vec::new();
        };
        let mut deforms = vec![false; skin.joints.len()];
        for primitive in &self.primitives {
            // Only the primitives THIS skin deforms. A joint index means
            // nothing outside its own skin's joint list, so counting every
            // primitive marks a joint as deforming because some other mesh's
            // unrelated skin happened to use the same slot. On the converted
            // reference rig that is the difference between 57 and 39.
            let owner = primitive
                .node
                .and_then(|n| self.nodes.get(n))
                .and_then(|n| n.skin);
            if owner != Some(index) {
                continue;
            }
            for (joints, weights) in primitive
                .joints
                .chunks_exact(4)
                .zip(primitive.weights.chunks_exact(4))
            {
                for (&joint, &weight) in joints.iter().zip(weights) {
                    if weight > 0.0 {
                        if let Some(slot) = deforms.get_mut(joint as usize) {
                            *slot = true;
                        }
                    }
                }
            }
        }
        deforms
            .iter()
            .enumerate()
            .filter(|(_, &d)| !d)
            .map(|(i, _)| i)
            .collect()
    }

    /// Node indices with every parent before its children.
    ///
    /// glTF does not require that order, so anything composing down the
    /// hierarchy walks this instead. Nodes on a parent cycle have no such order
    /// and come last, in file order. Iterative, because a file chooses its own
    /// depth and a stack overflow aborts rather than unwinds.
    pub fn parents_first(&self) -> Vec<usize> {
        let mut children = vec![Vec::new(); self.nodes.len()];
        let mut order = Vec::with_capacity(self.nodes.len());
        for (index, node) in self.nodes.iter().enumerate() {
            match node.parent.and_then(|p| children.get_mut(p)) {
                Some(siblings) => siblings.push(index),
                None => order.push(index),
            }
        }
        let mut next = 0;
        while let Some(&index) = order.get(next) {
            order.append(&mut children[index]);
            next += 1;
        }
        let mut placed = vec![false; self.nodes.len()];
        for &index in &order {
            placed[index] = true;
        }
        order.extend((0..self.nodes.len()).filter(|&index| !placed[index]));
        order
    }

    /// World transform of every node, composed down the hierarchy.
    ///
    /// Anything asking where a bone or a mesh actually *is* needs this. A
    /// parent cycle is broken at its first node, which is taken as a root.
    pub fn world_transforms(&self) -> Vec<glam::Mat4> {
        let mut world: Vec<Option<glam::Mat4>> = vec![None; self.nodes.len()];
        for index in self.parents_first() {
            let node = &self.nodes[index];
            let local = glam::Mat4::from_scale_rotation_translation(
                glam::Vec3::from(node.transform.scale),
                glam::Quat::from_array(node.transform.rotation),
                glam::Vec3::from(node.transform.translation),
            );
            let parent = node.parent.and_then(|p| world.get(p).copied().flatten());
            world[index] = Some(parent.map_or(local, |p| p * local));
        }
        world.into_iter().map(Option::unwrap_or_default).collect()
    }

    /// Where each node's mesh stands in the world.
    ///
    /// Its node's own transform, except under a skin: glTF then ignores the node
    /// and lets the joints place the mesh. Exporters leave anything on such a
    /// node, so believing it lays a giraffe on its side next to its skeleton.
    // ponytail: one matrix per mesh, which holds while the file rests in its bind
    // pose. One saved mid-pose keeps its node's; skin each vertex if that matters.
    pub fn mesh_transforms(&self) -> Vec<glam::Mat4> {
        let world = self.world_transforms();
        let placed = |node: &Node| {
            let skin = self.skins.get(node.skin?)?;
            let mut binds = skin
                .joints
                .iter()
                .zip(&skin.inverse_bind_matrices)
                .filter_map(|(&joint, bind)| {
                    Some(*world.get(joint)? * glam::Mat4::from_cols_array(bind))
                });
            let first = binds.next()?;
            let slack = 1e-3
                * first
                    .to_cols_array()
                    .iter()
                    .fold(1.0, |m: f32, v| m.max(v.abs()));
            (first.is_finite() && binds.all(|bind| bind.abs_diff_eq(first, slack))).then_some(first)
        };
        let nodes = self.nodes.iter().zip(&world);
        nodes
            .map(|(node, world)| placed(node).unwrap_or(*world))
            .collect()
    }

    /// How many distinct glTF meshes the primitives came from.
    pub fn mesh_count(&self) -> usize {
        let mut seen: Vec<usize> = self.primitives.iter().map(|p| p.mesh).collect();
        seen.sort_unstable();
        seen.dedup();
        seen.len()
    }

    /// Bakes every skinned mesh node's world transform into its geometry and
    /// leaves the node at identity, so the skin alone places the mesh.
    ///
    /// glTF ignores a skinned mesh node's own transform, and Blender honours
    /// that — but three.js (which the viewport renders with) applies the node's
    /// scale. A model converted from an FBX carries that scale (MakeHuman puts
    /// its skeleton under a 0.01 armature), which three.js folds the mesh up
    /// with while Blender shows it fine. Flattening the node matches a skinned
    /// mesh three.js already renders cleanly.
    ///
    /// With the geometry now in world space, each inverse bind is just the
    /// inverse of its joint's world transform.
    pub fn bake_skinned_meshes(&mut self) {
        // A node that also carries children, motion or weights stays as it is,
        // and the mesh moves to a node of its own.
        let mut busy = vec![false; self.nodes.len()];
        let parents = self.nodes.iter().filter_map(|n| n.parent);
        let moved = self.clips.iter().flat_map(|c| &c.channels).map(|c| c.node);
        let joints = self.skins.iter().flat_map(|s| &s.joints).copied();
        for node in parents.chain(moved).chain(joints) {
            if let Some(busy) = busy.get_mut(node) {
                *busy = true;
            }
        }
        let mut home: Vec<usize> = (0..self.nodes.len()).collect();
        for n in 0..home.len() {
            if busy[n] && self.nodes[n].skin.is_some() {
                home[n] = self.nodes.len();
                let mut own = self.nodes[n].clone();
                own.parent = Some(n);
                own.transform = glam::Mat4::IDENTITY.into();
                self.nodes[n].skin = None;
                self.nodes.push(own);
            }
        }
        for node in self.primitives.iter_mut().filter_map(|p| p.node.as_mut()) {
            *node = home.get(*node).copied().unwrap_or(*node);
        }
        // Morph weights belong to the mesh, not to the node that carried it.
        for channel in self.clips.iter_mut().flat_map(|c| &mut c.channels) {
            if channel.path == Path::MorphWeights {
                channel.node = home.get(channel.node).copied().unwrap_or(channel.node);
            }
        }

        let world = self.world_transforms();
        let has_skin: Vec<bool> = self.nodes.iter().map(|node| node.skin.is_some()).collect();
        let skinned = |n: usize| has_skin.get(n).copied().unwrap_or(false);

        for primitive in &mut self.primitives {
            let Some(node) = primitive.node.filter(|&n| skinned(n)) else {
                continue;
            };
            let matrix = world.get(node).copied().unwrap_or(glam::Mat4::IDENTITY);
            primitive.bake(matrix);
        }

        for skin in &mut self.skins {
            for (slot, &joint) in skin.joints.iter().enumerate() {
                let joint_world = world.get(joint).copied().unwrap_or(glam::Mat4::IDENTITY);
                if let Some(ibm) = skin.inverse_bind_matrices.get_mut(slot) {
                    *ibm = joint_world.inverse().to_cols_array();
                }
            }
        }

        for node in &mut self.nodes {
            if node.skin.is_some() {
                node.parent = None;
                node.transform = glam::Mat4::IDENTITY.into();
            }
        }
    }
}

/// Reads a self-contained `.glb`.
///
/// # Errors
///
/// [`GlbError`] for anything malformed, and for any buffer that points outside
/// the file — see the module docs on why those are refused rather than fetched.
pub fn read(bytes: &[u8]) -> Result<Document, GlbError> {
    check_glb_header(bytes)?;
    check_indices(bytes)?;
    let gltf = match gltf::Gltf::from_slice(bytes) {
        Ok(gltf) => gltf,
        // A required appearance-only extension is the one rejection worth
        // retrying past: drop those from `extensionsRequired` and parse again.
        // If nothing droppable was required, the original error stands — a real
        // problem (a required geometry extension, malformed JSON) still fails.
        Err(error) => match without_ignorable_extensions(bytes) {
            Some(cleaned) => gltf::Gltf::from_slice(&cleaned)?,
            None => return Err(error.into()),
        },
    };

    // Every buffer must be the BIN chunk. glTF gives buffer 0 no URI in a GLB;
    // anything with a URI is external by definition, and is refused here rather
    // than resolved. `get_buffer_data` below can then never see an unchecked
    // buffer, because this loop has already rejected the file if one exists.
    //
    // Checked before the blob so a plain `.gltf` pointing at external buffers
    // says so, rather than reporting the missing BIN chunk it was never going
    // to have. Both refuse the file; only one explains why.
    for buffer in gltf.buffers() {
        if !matches!(buffer.source(), gltf::buffer::Source::Bin) {
            return Err(GlbError::ExternalBuffer {
                index: buffer.index(),
            });
        }
    }
    // A file that declares no buffers needs no BIN chunk, and demanding one
    // would reject a legitimate skeleton-only or empty document.
    let blob = match gltf.blob.as_deref() {
        Some(blob) => blob,
        None if gltf.buffers().len() == 0 => &[],
        None => return Err(GlbError::NoBinaryChunk),
    };
    let get_buffer_data = |_: gltf::Buffer| Some(blob);

    let mut report = GlbReport::default();
    let nodes = read_nodes(&gltf, &mut report);
    let mesh_owner = mesh_owners(&gltf);
    let primitives = read_primitives(&gltf, &mesh_owner, get_buffer_data, &mut report)?;
    let materials = read_materials(bytes, blob);
    let skins = read_skins(&gltf, get_buffer_data, &mut report);
    let clips = read_clips(&gltf, get_buffer_data, &mut report);

    Ok(Document {
        nodes,
        primitives,
        materials,
        skins,
        clips,
        report,
    })
}

/// Reads each material's baseColor factor and, when it is a texture embedded in
/// the BIN chunk, its image bytes. A texture stored by URI (external file or
/// data URI) is not resolved — the reader never fetches, matching how it refuses
/// external buffers — so such a material keeps its factor but no image.
fn read_materials(bytes: &[u8], blob: &[u8]) -> Vec<Material> {
    // Read from the raw JSON with bounds-checked access rather than through the
    // `gltf` crate's typed image API, which `unwrap`s a missing `mimeType` and
    // an out-of-range `bufferView` (`image.rs:124`, `:128`) — a malformed image
    // would otherwise panic the reader. The material order is the JSON array
    // order, which is the index `primitive.material()` returns.
    let Some(root) =
        json_chunk(bytes).and_then(|json| serde_json::from_slice::<serde_json::Value>(json).ok())
    else {
        return Vec::new();
    };
    let Some(materials) = root.get("materials").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    let array = |key: &str| root.get(key).and_then(serde_json::Value::as_array);
    let (textures, images, views) = (array("textures"), array("images"), array("bufferViews"));

    // The image a texture index resolves to, when it is an embedded bufferView
    // with a MIME type that fits inside the BIN chunk. Every step is checked.
    let image_of = |texture_index: usize| -> Option<Image> {
        let source = textures?.get(texture_index)?.get("source")?.as_u64()? as usize;
        let image = images?.get(source)?;
        let view = views?.get(image.get("bufferView")?.as_u64()? as usize)?;
        let mime = image.get("mimeType")?.as_str()?.to_owned();
        let offset = view
            .get("byteOffset")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as usize;
        let length = view.get("byteLength")?.as_u64()? as usize;
        let data = blob.get(offset..offset.checked_add(length)?)?.to_vec();
        Some(Image { data, mime })
    };

    materials
        .iter()
        .map(|material| {
            let pbr = material.get("pbrMetallicRoughness");
            let base_color_factor = pbr
                .and_then(|p| p.get("baseColorFactor"))
                .and_then(serde_json::Value::as_array)
                .map(|a| {
                    let mut out = [1.0f32; 4];
                    for (slot, value) in out.iter_mut().zip(a) {
                        if let Some(v) = value.as_f64() {
                            *slot = v as f32;
                        }
                    }
                    out
                })
                .unwrap_or([1.0; 4]);
            let base_color_image = pbr
                .and_then(|p| p.get("baseColorTexture"))
                .and_then(|t| t.get("index"))
                .and_then(serde_json::Value::as_u64)
                .and_then(|index| image_of(index as usize));
            Material {
                base_color_factor,
                base_color_image,
            }
        })
        .collect()
}

/// Extensions this reader can safely ignore when a file *requires* one.
///
/// They only affect appearance — texture UV transforms and material models —
/// which this reader never resolves (it reads geometry, skins and animation).
/// The `gltf` crate is built without any extension features, so it rejects
/// every entry in `extensionsRequired`; for these that rejection is wrong, and
/// dropping them lets a real Marvelous Designer / Blender export load.
///
/// Deliberately absent: `KHR_draco_mesh_compression`, `EXT_meshopt_compression`
/// and `KHR_mesh_quantization`. Those change how the geometry itself is stored,
/// so a file that requires one we genuinely cannot read — it must still fail.
const IGNORABLE_REQUIRED_EXTENSIONS: &[&str] = &[
    "KHR_texture_transform",
    "KHR_materials_unlit",
    "KHR_materials_pbrSpecularGlossiness",
    "KHR_materials_emissive_strength",
    "KHR_materials_ior",
    "KHR_materials_specular",
    "KHR_materials_transmission",
    "KHR_materials_volume",
    "KHR_materials_clearcoat",
    "KHR_materials_sheen",
    "KHR_materials_variants",
    "KHR_materials_anisotropy",
    "KHR_materials_iridescence",
    "KHR_texture_basisu",
];

/// Rebuilds `bytes` with the [`IGNORABLE_REQUIRED_EXTENSIONS`] removed from
/// `extensionsRequired`, or `None` if none of them was required (so the caller
/// keeps the original parse error). The binary chunk is copied verbatim, so the
/// geometry the reader cares about is untouched.
fn without_ignorable_extensions(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut root: serde_json::Value = serde_json::from_slice(json_chunk(bytes)?).ok()?;
    let required = root.get_mut("extensionsRequired")?.as_array_mut()?;
    let before = required.len();
    required.retain(|entry| {
        !entry
            .as_str()
            .is_some_and(|name| IGNORABLE_REQUIRED_EXTENSIONS.contains(&name))
    });
    if required.len() == before {
        return None;
    }
    if required.is_empty() {
        root.as_object_mut()?.remove("extensionsRequired");
    }
    Some(reassemble_glb(bytes, &serde_json::to_vec(&root).ok()?))
}

/// A GLB with `new_json` as its JSON chunk and `original`'s binary chunk kept
/// byte-for-byte. For a plain `.gltf` (no binary header) the JSON is the file.
fn reassemble_glb(original: &[u8], new_json: &[u8]) -> Vec<u8> {
    if !original.starts_with(b"glTF") {
        return new_json.to_vec();
    }
    // The binary chunk (its own 8-byte header included) begins right after the
    // original JSON chunk; header check already ran, so these ranges are sound.
    let json_len = u32::from_le_bytes(original[12..16].try_into().unwrap()) as usize;
    let bin = original.get(20 + json_len..).unwrap_or(&[]);

    let mut json = new_json.to_vec();
    while json.len() % 4 != 0 {
        json.push(b' '); // glTF requires the JSON chunk 4-byte aligned, padded with spaces
    }

    let total = 12 + 8 + json.len() + bin.len();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    out.extend_from_slice(&0x4E4F_534Au32.to_le_bytes()); // "JSON"
    out.extend_from_slice(&json);
    out.extend_from_slice(bin);
    out
}

/// Replaces non-finite floats with zero, counting what it replaced.
///
/// Individually, not wholesale: a vertex with one bad component keeps its other
/// two, which matches how the FBX reader repairs a model's transform.
fn sanitize(values: &mut [f32], count: &mut usize) {
    for value in values.iter_mut() {
        if !value.is_finite() {
            *value = 0.0;
            *count += 1;
        }
    }
}

/// Rejects a file whose JSON contains an index pointing past the array it
/// indexes, before the `gltf` crate dereferences one.
///
/// glTF is a graph of integer references, and the crate resolves several of
/// them by direct indexing inside `validate()` — so an out-of-range value
/// panics rather than being reported. This walks the same references first.
/// Only structural references are covered: everything the crate might
/// dereference, not only what this reader goes on to use.
/// How many of each indexable entity the document declares — the upper bound
/// every index reference below is checked against.
struct Counts {
    accessors: usize,
    views: usize,
    buffers: usize,
    nodes: usize,
    meshes: usize,
    skins: usize,
    materials: usize,
    images: usize,
    scenes: usize,
}

/// One index reference, checked against the count of what it points into. A
/// missing or non-integer value is not an index and passes.
fn check_index(
    value: Option<&serde_json::Value>,
    owner: &'static str,
    target: &'static str,
    count: usize,
) -> Result<(), GlbError> {
    let Some(index) = value.and_then(serde_json::Value::as_u64) else {
        return Ok(());
    };
    let index = index as usize;
    if index >= count {
        return Err(GlbError::IndexOutOfRange {
            owner,
            target,
            index,
            len: count,
        });
    }
    Ok(())
}

/// The array at a key, cloned, or empty if absent or not an array.
fn json_array(value: Option<&serde_json::Value>) -> Vec<serde_json::Value> {
    value
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
}

fn check_buffer_views(root: &serde_json::Value, c: &Counts) -> Result<(), GlbError> {
    for view in json_array(root.get("bufferViews")) {
        check_index(
            view.get("buffer"),
            "bufferView.buffer",
            "buffers",
            c.buffers,
        )?;
    }
    Ok(())
}

fn check_accessors(root: &serde_json::Value, c: &Counts) -> Result<(), GlbError> {
    for accessor in json_array(root.get("accessors")) {
        check_index(
            accessor.get("bufferView"),
            "accessor.bufferView",
            "bufferViews",
            c.views,
        )?;
        if let Some(sparse) = accessor.get("sparse") {
            for part in ["indices", "values"] {
                check_index(
                    sparse.get(part).and_then(|p| p.get("bufferView")),
                    "accessor.sparse.bufferView",
                    "bufferViews",
                    c.views,
                )?;
            }
        }
    }
    Ok(())
}

fn check_images_and_textures(root: &serde_json::Value, c: &Counts) -> Result<(), GlbError> {
    for image in json_array(root.get("images")) {
        check_index(
            image.get("bufferView"),
            "image.bufferView",
            "bufferViews",
            c.views,
        )?;
    }
    for texture in json_array(root.get("textures")) {
        check_index(texture.get("source"), "texture.source", "images", c.images)?;
    }
    Ok(())
}

fn check_meshes(root: &serde_json::Value, c: &Counts) -> Result<(), GlbError> {
    for mesh in json_array(root.get("meshes")) {
        for primitive in json_array(mesh.get("primitives")) {
            for (_, accessor) in primitive
                .get("attributes")
                .and_then(|a| a.as_object())
                .into_iter()
                .flatten()
            {
                check_index(
                    Some(accessor),
                    "primitive.attributes",
                    "accessors",
                    c.accessors,
                )?;
            }
            check_index(
                primitive.get("indices"),
                "primitive.indices",
                "accessors",
                c.accessors,
            )?;
            check_index(
                primitive.get("material"),
                "primitive.material",
                "materials",
                c.materials,
            )?;
            for target in json_array(primitive.get("targets")) {
                for (_, accessor) in target.as_object().into_iter().flatten() {
                    check_index(
                        Some(accessor),
                        "primitive.targets",
                        "accessors",
                        c.accessors,
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn check_nodes(root: &serde_json::Value, c: &Counts) -> Result<(), GlbError> {
    for node in json_array(root.get("nodes")) {
        check_index(node.get("mesh"), "node.mesh", "meshes", c.meshes)?;
        check_index(node.get("skin"), "node.skin", "skins", c.skins)?;
        for child in json_array(node.get("children")) {
            check_index(Some(&child), "node.children", "nodes", c.nodes)?;
        }
    }
    Ok(())
}

fn check_skins(root: &serde_json::Value, c: &Counts) -> Result<(), GlbError> {
    for skin in json_array(root.get("skins")) {
        check_index(
            skin.get("inverseBindMatrices"),
            "skin.inverseBindMatrices",
            "accessors",
            c.accessors,
        )?;
        check_index(skin.get("skeleton"), "skin.skeleton", "nodes", c.nodes)?;
        for joint in json_array(skin.get("joints")) {
            check_index(Some(&joint), "skin.joints", "nodes", c.nodes)?;
        }
    }
    Ok(())
}

fn check_scenes(root: &serde_json::Value, c: &Counts) -> Result<(), GlbError> {
    for scene in json_array(root.get("scenes")) {
        for node in json_array(scene.get("nodes")) {
            check_index(Some(&node), "scene.nodes", "nodes", c.nodes)?;
        }
    }
    check_index(root.get("scene"), "scene", "scenes", c.scenes)?;
    Ok(())
}

fn check_animations(root: &serde_json::Value, c: &Counts) -> Result<(), GlbError> {
    for animation in json_array(root.get("animations")) {
        let sampler_count = json_array(animation.get("samplers")).len();
        for channel in json_array(animation.get("channels")) {
            check_index(
                channel.get("sampler"),
                "animation.channel.sampler",
                "samplers",
                sampler_count,
            )?;
            check_index(
                channel.get("target").and_then(|t| t.get("node")),
                "animation.channel.target.node",
                "nodes",
                c.nodes,
            )?;
        }
        for sampler in json_array(animation.get("samplers")) {
            for part in ["input", "output"] {
                check_index(
                    sampler.get(part),
                    "animation.sampler",
                    "accessors",
                    c.accessors,
                )?;
            }
        }
    }
    Ok(())
}

fn check_indices(bytes: &[u8]) -> Result<(), GlbError> {
    let Some(json) = json_chunk(bytes) else {
        return Ok(());
    };
    let Ok(root) = serde_json::from_slice::<serde_json::Value>(json) else {
        // **Refused, not waved through.** This used to return `Ok(())` on the
        // reasoning that malformed JSON is the `gltf` crate's error to report.
        // That rests on the two parsers agreeing about what is malformed, and
        // they do not: a fuzzer found a chunk holding invalid UTF-8 that
        // `serde_json` rejects and `gltf` accepts. The early return skipped
        // *every* index check below, and `gltf-json`'s validation hook then
        // indexed `root.accessors` unchecked and panicked
        // (`gltf-json-1.4.1/src/mesh.rs:151`).
        //
        // A chunk we cannot parse is a chunk we cannot validate, and glTF
        // requires it to be valid UTF-8 JSON — so it is refused here rather
        // than trusted to fail later.
        return Err(GlbError::UnreadableJson);
    };
    let len = |key: &str| root.get(key).and_then(|v| v.as_array()).map_or(0, Vec::len);
    let counts = Counts {
        accessors: len("accessors"),
        views: len("bufferViews"),
        buffers: len("buffers"),
        nodes: len("nodes"),
        meshes: len("meshes"),
        skins: len("skins"),
        materials: len("materials"),
        images: len("images"),
        scenes: len("scenes"),
    };
    check_buffer_views(&root, &counts)?;
    check_accessors(&root, &counts)?;
    check_images_and_textures(&root, &counts)?;
    check_meshes(&root, &counts)?;
    check_nodes(&root, &counts)?;
    check_skins(&root, &counts)?;
    check_scenes(&root, &counts)?;
    check_animations(&root, &counts)?;
    // Material, texture-sampler and camera references are deliberately not
    // walked: this reader never resolves them, and 7.4M fuzz runs found no path
    // where the crate dereferences one before validating it. Add them here if
    // one ever turns up.
    Ok(())
}

/// The JSON chunk of a GLB, or the whole slice for a plain `.gltf`.
fn json_chunk(bytes: &[u8]) -> Option<&[u8]> {
    if !bytes.starts_with(b"glTF") {
        return Some(bytes);
    }
    // 12-byte header, then chunks of (u32 length, u32 type, payload). The JSON
    // chunk is required to be first.
    let length = u32::from_le_bytes(bytes.get(12..16)?.try_into().ok()?) as usize;
    let kind = u32::from_le_bytes(bytes.get(16..20)?.try_into().ok()?);
    if kind != 0x4E4F_534A {
        return None;
    }
    bytes.get(20..20usize.checked_add(length)?)
}

/// Whether an accessor declares one of the layouts glTF allows for its use, and
/// so can be handed to the `gltf` crate's typed readers without tripping their
/// debug assertions.
///
/// A zero count is rejected for the same reason: the crate computes
/// `stride * (count - 1)`, which underflows. So is a stride shorter than the
/// element, which the crate slices past, and a sparse accessor with nothing under
/// it: its count is backed by no bytes, so forty characters of JSON could ask for
/// gigabytes of zeros.
fn accessor_is<'a>(
    accessor: &gltf::Accessor<'a>,
    dimensions: gltf::accessor::Dimensions,
    types: &[gltf::accessor::DataType],
) -> bool {
    let stride = accessor.view().and_then(|view| view.stride());
    let sparse = accessor.sparse().map(|sparse| sparse.count());
    accessor.count() > 0
        && accessor.view().is_some()
        && stride.is_none_or(|stride| stride >= accessor.size())
        && sparse.is_none_or(|count| (1..=accessor.count()).contains(&count))
        && accessor.dimensions() == dimensions
        && types.contains(&accessor.data_type())
}

/// Validates the 12-byte GLB header before the `gltf` crate arithmetic on it.
///
/// Only applies to files that claim to be GLB; a plain JSON `.gltf` has no
/// header and is left to the crate's own parser.
fn check_glb_header(bytes: &[u8]) -> Result<(), GlbError> {
    if !bytes.starts_with(b"glTF") {
        return Ok(());
    }
    let header: &[u8; 12] =
        bytes
            .get(..12)
            .and_then(|h| h.try_into().ok())
            .ok_or(GlbError::MalformedHeader {
                reason: "shorter than the 12-byte header",
            })?;
    let version = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    if version != 2 {
        return Err(GlbError::MalformedHeader {
            reason: "only glTF 2.0 binary is supported",
        });
    }
    // The declared total length, which the spec says includes this header.
    // Anything less is what underflows upstream.
    let length = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
    if (length as usize) < header.len() {
        return Err(GlbError::MalformedHeader {
            reason: "declared length is shorter than the header itself",
        });
    }
    Ok(())
}

/// Flattens the node graph, recording each node's parent.
///
/// glTF stores children, not parents, and guarantees the graph is a forest, so
/// one pass over every node's children names every parent exactly once.
fn read_nodes(gltf: &gltf::Gltf, report: &mut GlbReport) -> Vec<Node> {
    let mut parents: HashMap<usize, usize> = HashMap::new();
    for node in gltf.nodes() {
        for child in node.children() {
            parents.insert(child.index(), node.index());
        }
    }
    let mut out = Vec::new();
    for node in gltf.nodes() {
        let (mut translation, mut rotation, mut scale) = node.transform().decomposed();
        sanitize(&mut translation, &mut report.non_finite_values);
        sanitize(&mut rotation, &mut report.non_finite_values);
        sanitize(&mut scale, &mut report.non_finite_values);
        out.push({
            Node {
                name: node.name().unwrap_or_default().to_owned(),
                parent: parents.get(&node.index()).copied(),
                transform: Trs {
                    translation,
                    rotation,
                    scale,
                },
                skin: node.skin().map(|s| s.index()),
            }
        });
    }
    out
}

/// Which node instances each mesh.
///
/// glTF lets several nodes share one mesh; this keeps the first, which is what
/// every file this app reads actually has. A shared mesh would otherwise lose
/// the transform that places it.
fn mesh_owners(gltf: &gltf::Gltf) -> HashMap<usize, usize> {
    let mut owners = HashMap::new();
    for node in gltf.nodes() {
        if let Some(mesh) = node.mesh() {
            owners.entry(mesh.index()).or_insert(node.index());
        }
    }
    owners
}

/// Checks that every attribute and index accessor this reader will touch has the
/// layout the spec fixes and the `gltf` crate assumes. Returns whether the
/// primitive is usable and whether it declares extra (ignored) influence sets.
fn validate_primitive_accessors(primitive: &gltf::Primitive<'_>) -> (bool, bool) {
    let mut usable = true;
    let mut extra_influence_sets = false;
    for (semantic, accessor) in primitive.attributes() {
        if let gltf::Semantic::Joints(set) = semantic {
            extra_influence_sets |= set > 0;
        }
        let ok = match semantic {
            gltf::Semantic::Positions | gltf::Semantic::Normals => accessor_is(
                &accessor,
                gltf::accessor::Dimensions::Vec3,
                &[gltf::accessor::DataType::F32],
            ),
            // TexCoords is now read (for shading passthrough), so it must be
            // validated too, or a malformed UV accessor panics the gltf crate's
            // reader the same way an unchecked POSITION would.
            gltf::Semantic::TexCoords(_) => accessor_is(
                &accessor,
                gltf::accessor::Dimensions::Vec2,
                &[
                    gltf::accessor::DataType::F32,
                    gltf::accessor::DataType::U8,
                    gltf::accessor::DataType::U16,
                ],
            ),
            gltf::Semantic::Joints(_) => accessor_is(
                &accessor,
                gltf::accessor::Dimensions::Vec4,
                &[gltf::accessor::DataType::U8, gltf::accessor::DataType::U16],
            ),
            gltf::Semantic::Weights(_) => accessor_is(
                &accessor,
                gltf::accessor::Dimensions::Vec4,
                &[
                    gltf::accessor::DataType::F32,
                    gltf::accessor::DataType::U8,
                    gltf::accessor::DataType::U16,
                ],
            ),
            // Attributes this reader does not touch cannot panic it.
            _ => true,
        };
        if !ok {
            usable = false;
        }
    }
    if let Some(accessor) = primitive.indices() {
        if !accessor_is(
            &accessor,
            gltf::accessor::Dimensions::Scalar,
            &[
                gltf::accessor::DataType::U8,
                gltf::accessor::DataType::U16,
                gltf::accessor::DataType::U32,
            ],
        ) {
            usable = false;
        }
    }
    (usable, extra_influence_sets)
}

/// Keeps only whole triangles whose every corner indexes a vertex the primitive
/// has, counting the ones dropped. Callers treat `indices` as valid offsets into
/// `positions`, so that has to be true here rather than hopefully true.
fn valid_triangles(raw: &[u32], vertex_count: usize, report: &mut GlbReport) -> Vec<u32> {
    if raw.len() % 3 != 0 {
        report.incomplete_triangles += 1;
    }
    let mut indices = Vec::with_capacity(raw.len());
    for triangle in raw.chunks_exact(3) {
        if triangle.iter().all(|&i| (i as usize) < vertex_count) {
            indices.extend_from_slice(triangle);
        } else {
            report.out_of_range_triangles += 1;
        }
    }
    indices
}

/// Reads one validated triangle primitive's geometry and skin data.
fn read_primitive_data<'a>(
    primitive: &gltf::Primitive<'_>,
    mesh_index: usize,
    mesh_owner: &HashMap<usize, usize>,
    get_buffer_data: impl Clone + Fn(gltf::Buffer) -> Option<&'a [u8]>,
    report: &mut GlbReport,
) -> Result<Primitive, GlbError> {
    let reader = primitive.reader(get_buffer_data);
    let mut positions: Vec<f32> = reader
        .read_positions()
        .ok_or(GlbError::NoPositions {
            mesh: mesh_index,
            primitive: primitive.index(),
        })?
        .flatten()
        .collect();
    sanitize(&mut positions, &mut report.non_finite_values);

    // A primitive with no index buffer draws its vertices in order.
    let vertex_count = positions.len() / 3;
    let raw: Vec<u32> = match reader.read_indices() {
        Some(indices) => indices.into_u32().collect(),
        None => (0..vertex_count as u32).collect(),
    };
    let indices = valid_triangles(&raw, vertex_count, report);

    let joints: Vec<u16> = reader
        .read_joints(0)
        .map(|j| j.into_u16().flatten().collect())
        .unwrap_or_default();
    let mut weights: Vec<f32> = reader
        .read_weights(0)
        .map(|w| w.into_f32().flatten().collect())
        .unwrap_or_default();
    sanitize(&mut weights, &mut report.non_finite_values);
    if joints.is_empty() != weights.is_empty() {
        report.half_skinned_primitives += 1;
    }

    // Shading the rig itself does not use, kept so an export can preserve it.
    let mut normals: Vec<f32> = reader
        .read_normals()
        .map(|n| n.flatten().collect())
        .unwrap_or_default();
    sanitize(&mut normals, &mut report.non_finite_values);
    let mut uvs: Vec<f32> = reader
        .read_tex_coords(0)
        .map(|t| t.into_f32().flatten().collect())
        .unwrap_or_default();
    sanitize(&mut uvs, &mut report.non_finite_values);

    Ok(Primitive {
        mesh: mesh_index,
        node: mesh_owner.get(&mesh_index).copied(),
        positions,
        normals,
        uvs,
        material: primitive.material().index(),
        indices,
        joints,
        weights,
        colors: Vec::new(),
    })
}

fn read_primitives<'a, F>(
    gltf: &gltf::Gltf,
    mesh_owner: &HashMap<usize, usize>,
    get_buffer_data: F,
    report: &mut GlbReport,
) -> Result<Vec<Primitive>, GlbError>
where
    F: Clone + Fn(gltf::Buffer) -> Option<&'a [u8]>,
{
    let mut out = Vec::new();
    for mesh in gltf.meshes() {
        for primitive in mesh.primitives() {
            if primitive.mode() != gltf::mesh::Mode::Triangles {
                report.non_triangle_primitives += 1;
                continue;
            }
            // Check every accessor's declared layout before reading it. The
            // spec fixes these, and the `gltf` crate assumes them.
            let (usable, extra_influence_sets) = validate_primitive_accessors(&primitive);
            if !usable {
                report.invalid_accessors += 1;
                continue;
            }
            if extra_influence_sets {
                report.primitives_over_influence_limit += 1;
            }
            out.push(read_primitive_data(
                &primitive,
                mesh.index(),
                mesh_owner,
                get_buffer_data.clone(),
                report,
            )?);
        }
    }
    Ok(out)
}

fn read_skins<'a, F>(gltf: &gltf::Gltf, get_buffer_data: F, report: &mut GlbReport) -> Vec<Skin>
where
    F: Clone + Fn(gltf::Buffer) -> Option<&'a [u8]>,
{
    let mut out = Vec::new();
    for skin in gltf.skins() {
        out.push({
            let valid = skin.inverse_bind_matrices().is_none_or(|a| {
                accessor_is(
                    &a,
                    gltf::accessor::Dimensions::Mat4,
                    &[gltf::accessor::DataType::F32],
                )
            });
            let reader = skin.reader(get_buffer_data.clone());
            Skin {
                joints: skin.joints().map(|j| j.index()).collect(),
                inverse_bind_matrices: if valid {
                    let mut matrices: Vec<[f32; 16]> = reader
                        .read_inverse_bind_matrices()
                        .map(|m| m.map(flatten_matrix).collect())
                        .unwrap_or_default();
                    for matrix in &mut matrices {
                        sanitize(matrix, &mut report.non_finite_values);
                    }
                    matrices
                } else {
                    report.invalid_accessors += 1;
                    Vec::new()
                },
            }
        });
    }
    out
}

/// glTF hands matrices back as four columns; the rest of this crate wants the
/// same 16 floats flat, still column-major.
fn flatten_matrix(columns: [[f32; 4]; 4]) -> [f32; 16] {
    let mut out = [0.0; 16];
    for (i, column) in columns.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(column);
    }
    out
}

fn read_clips<'a, F>(gltf: &gltf::Gltf, get_buffer_data: F, report: &mut GlbReport) -> Vec<Clip>
where
    F: Clone + Fn(gltf::Buffer) -> Option<&'a [u8]>,
{
    gltf.animations()
        .map(|animation| {
            let mut channels = Vec::new();
            let mut duration = 0.0f32;
            for channel in animation.channels() {
                let path = match channel.target().property() {
                    gltf::animation::Property::Translation => Path::Translation,
                    gltf::animation::Property::Rotation => Path::Rotation,
                    gltf::animation::Property::Scale => Path::Scale,
                    gltf::animation::Property::MorphTargetWeights => {
                        report.morph_channels += 1;
                        Path::MorphWeights
                    }
                };
                // Key times are always SCALAR/f32; the values' layout follows
                // the path. Anything else is skipped rather than read, because
                // the crate's typed readers assert on the size.
                let sampler = channel.sampler();
                let output_dimensions = match path {
                    Path::Translation | Path::Scale => gltf::accessor::Dimensions::Vec3,
                    Path::Rotation => gltf::accessor::Dimensions::Vec4,
                    Path::MorphWeights => gltf::accessor::Dimensions::Scalar,
                };
                let normalised = &[
                    gltf::accessor::DataType::F32,
                    gltf::accessor::DataType::U8,
                    gltf::accessor::DataType::U16,
                    gltf::accessor::DataType::I8,
                    gltf::accessor::DataType::I16,
                ];
                if !accessor_is(
                    &sampler.input(),
                    gltf::accessor::Dimensions::Scalar,
                    &[gltf::accessor::DataType::F32],
                ) || !accessor_is(&sampler.output(), output_dimensions, normalised)
                {
                    report.invalid_accessors += 1;
                    continue;
                }

                let reader = channel.reader(get_buffer_data.clone());
                let (Some(times), Some(outputs)) = (reader.read_inputs(), reader.read_outputs())
                else {
                    report.channels_without_data += 1;
                    continue;
                };
                let mut times: Vec<f32> = times.collect();
                sanitize(&mut times, &mut report.non_finite_values);
                let mut values: Vec<f32> = match outputs {
                    gltf::animation::util::ReadOutputs::Translations(v) => v.flatten().collect(),
                    gltf::animation::util::ReadOutputs::Scales(v) => v.flatten().collect(),
                    gltf::animation::util::ReadOutputs::Rotations(v) => {
                        v.into_f32().flatten().collect()
                    }
                    gltf::animation::util::ReadOutputs::MorphTargetWeights(v) => {
                        v.into_f32().collect()
                    }
                };
                sanitize(&mut values, &mut report.non_finite_values);
                // Each cubic key is an in-tangent, a value and an out-tangent.
                // Every consumer here interpolates linearly, so keep the values.
                if sampler.interpolation() == gltf::animation::Interpolation::CubicSpline {
                    let width = values.len() / (times.len() * 3).max(1);
                    values = values
                        .chunks_exact((width * 3).max(1))
                        .flat_map(|key| key[width..width * 2].to_vec())
                        .collect();
                }
                duration = times.iter().copied().fold(duration, f32::max);
                channels.push(Channel {
                    node: channel.target().node().index(),
                    path,
                    times,
                    values,
                });
            }
            Clip {
                name: animation.name().unwrap_or_default().to_owned(),
                duration,
                channels,
            }
        })
        .collect()
}
