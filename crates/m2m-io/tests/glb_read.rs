//! Reading glTF 2.0 binary files.
//!
//! **Every count here was confirmed against Blender before it was written
//! down.** Blender is an independent implementation and is not in CI, so its
//! agreement is pinned here, where CI can see it. The differential sweep that
//! produced these numbers is `tools/glb-blender-diff.sh`.

use m2m_io::glb::{self, GlbError, Path};

/// Fixtures live in the legacy tree and some are several megabytes, so they are
/// read at run time rather than embedded in the test binary.
fn fixture(relative: &str) -> Vec<u8> {
    // Rig `.glb` files moved to `assets/rigs/` (P3-3d); other fixtures stay in legacy.
    let path = match relative.strip_prefix("rigs/") {
        Some(rig) => concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/rigs/").to_owned() + rig,
        None => concat!(env!("CARGO_MANIFEST_DIR"), "/../../assets/").to_owned() + relative,
    };
    std::fs::read(&path).unwrap_or_else(|e| panic!("reading {path}: {e}"))
}

/// A rig template: an armature and nothing else.
///
/// These nine files are what the app offers as skeletons, so reading them is
/// not optional. Blender agrees: 66 bones, no meshes.
#[test]
fn a_rig_template_is_a_skeleton_with_no_mesh() {
    let document = glb::read(&fixture("rigs/rig-human.glb")).expect("reads");
    assert_eq!(document.nodes.len(), 67);
    assert_eq!(document.skins.len(), 1);
    assert_eq!(
        document.skins[0].joints.len(),
        66,
        "Blender reports 66 bones"
    );
    assert!(
        document.primitives.is_empty(),
        "the file declares no meshes"
    );
    assert_eq!(document.clips.len(), 0);
    assert_eq!(document.report, glb::GlbReport::default());
}

/// Every joint resolves to a named node, and the hierarchy is a tree with one
/// root. A skin whose joints pointed at the wrong nodes would still have the
/// right *count*, so the names and the parent chain are what is checked.
#[test]
fn the_skeleton_resolves_to_named_bones_under_one_root() {
    let document = glb::read(&fixture("rigs/rig-human.glb")).expect("reads");
    let skin = &document.skins[0];

    let unnamed = skin
        .joints
        .iter()
        .filter(|&&j| document.nodes[j].name.is_empty())
        .count();
    assert_eq!(unnamed, 0, "every joint should be a named bone");

    // The root bone is not a root *node*: it hangs off an "Armature" container
    // that is part of the scene graph but not a joint. So the root bone is the
    // joint whose parent is not itself a joint, and a reader that looked for a
    // parentless joint would find none.
    let joints: std::collections::HashSet<usize> = skin.joints.iter().copied().collect();
    let roots: Vec<&str> = skin
        .joints
        .iter()
        .filter(|&&j| {
            !document.nodes[j]
                .parent
                .is_some_and(|p| joints.contains(&p))
        })
        .map(|&j| document.nodes[j].name.as_str())
        .collect();
    assert_eq!(roots, vec!["root"], "one root bone");
    let root = skin
        .joints
        .iter()
        .find(|&&j| document.nodes[j].name == "root");
    let container = document.nodes[*root.expect("root bone")]
        .parent
        .expect("armature");
    assert_eq!(document.nodes[container].name, "Armature");
    assert_eq!(
        document.nodes[container].parent, None,
        "the armature is a scene root"
    );

    assert!(document.nodes.iter().any(|n| n.name == "head"));
    assert_eq!(
        skin.inverse_bind_matrices.len(),
        skin.joints.len(),
        "one inverse bind matrix per joint"
    );
}

/// Interleaved vertex attributes: position, joints and weights sharing one
/// buffer view with a stride. Reading these wrong yields plausible-looking
/// garbage rather than an error, so the counts are pinned against Blender's.
#[test]
fn interleaved_attributes_read_the_same_as_blender_reads_them() {
    let document =
        glb::read(&fixture("test-files/human-interleaved-buffer-mesh.glb")).expect("reads");

    let vertices: usize = document
        .primitives
        .iter()
        .map(|p| p.positions.len() / 3)
        .sum();
    let triangles: usize = document
        .primitives
        .iter()
        .map(|p| p.indices.len() / 3)
        .sum();
    let weighted: usize = document
        .primitives
        .iter()
        .map(|p| {
            p.weights
                .chunks_exact(4)
                .filter(|w| w.iter().any(|&x| x > 0.0))
                .count()
        })
        .sum();

    assert_eq!(document.mesh_count(), 9);
    assert_eq!(vertices, 11_702);
    assert_eq!(triangles, 19_914);
    assert_eq!(document.skins[0].joints.len(), 67);
    assert_eq!(weighted, 11_702, "every vertex is weighted");

    // Four influences per vertex, matching the joint array.
    for primitive in &document.primitives {
        assert_eq!(primitive.joints.len(), primitive.weights.len());
        assert_eq!(primitive.weights.len() % 4, 0);
        assert_eq!(primitive.joints.len() / 4, primitive.positions.len() / 3);
    }
}

/// A glTF mesh holds one primitive per material, and importers merge them into
/// one object. `human-jay.glb` is a single mesh of 22 primitives, and Blender
/// imports it as one mesh — so counting primitives as meshes is wrong by 21.
///
/// This cost real time to find: four files "disagreed" with Blender until the
/// comparison stopped equating the two.
#[test]
fn many_primitives_can_belong_to_one_mesh() {
    let document = glb::read(&fixture("models-variation/human-jay.glb")).expect("reads");
    assert_eq!(document.primitives.len(), 22);
    assert_eq!(document.mesh_count(), 1, "Blender imports this as one mesh");
    assert!(document.primitives.iter().all(|p| p.mesh == 0));
}

/// Animation, checked the way the FBX writer taught: not just how many keys,
/// but *when* they are.
///
/// Blender reports `Chest_Open` as 660 curves, 5,128 keys, frames 0-33. Those
/// relate to glTF's own numbers exactly: 66 bones x (3 translation + 4
/// quaternion + 3 scale) = 660 curves per 198 channels, the same keys counted
/// per component rather than per channel, and 1.375 s x 24 fps = 33 frames.
#[test]
fn animation_matches_blender_on_channels_keys_and_time() {
    let document = glb::read(&fixture("animations/human-base-animations.glb")).expect("reads");
    assert_eq!(document.clips.len(), 94);

    let clip = document
        .clips
        .iter()
        .find(|c| c.name == "Chest_Open")
        .expect("Chest_Open");
    assert_eq!(clip.channels.len(), 198, "66 bones x 3 paths");

    let keys: usize = clip.channels.iter().map(|c| c.times.len()).sum();
    assert_eq!(keys, 1_356);

    // Blender splits a channel into one F-curve per component, so its key total
    // is the stride-weighted one.
    let component_keys: usize = clip
        .channels
        .iter()
        .map(|c| c.times.len() * c.path.stride().unwrap_or(1))
        .sum();
    assert_eq!(component_keys, 5_128, "Blender's key count for this clip");

    // The time axis. A clip with every count right and the duration wrong plays
    // at the wrong speed, which is exactly how the FBX writer's missing
    // TimeMode hid: 1.375 s is 33 frames at Blender's 24 fps.
    assert!(
        (clip.duration - 1.375).abs() < 1e-6,
        "duration was {}",
        clip.duration
    );

    // Values are stride x keys, so a truncated accessor cannot pass.
    for channel in &clip.channels {
        if let Some(stride) = channel.path.stride() {
            assert_eq!(
                channel.values.len(),
                channel.times.len() * stride,
                "channel on node {} has {} values for {} keys",
                channel.node,
                channel.values.len(),
                channel.times.len()
            );
        }
        assert!(matches!(
            channel.path,
            Path::Translation | Path::Rotation | Path::Scale
        ));
    }
}

/// A `.gltf` whose buffer points at another file is refused, not fetched.
///
/// This is the trust boundary: honouring the URI would let an opened model
/// choose what to read off the disk or the network.
#[test]
fn a_buffer_pointing_outside_the_file_is_refused() {
    let json = br#"{
        "asset": {"version": "2.0"},
        "buffers": [{"uri": "../../../etc/passwd", "byteLength": 4}]
    }"#;
    match glb::read(json) {
        Err(GlbError::ExternalBuffer { index: 0 }) => {}
        other => panic!("expected the external buffer to be refused, got {other:?}"),
    }
}

/// A data: URI is still external data chosen by the file, and is refused for
/// the same reason — the reader resolves the BIN chunk and nothing else.
#[test]
fn an_embedded_data_uri_buffer_is_also_refused() {
    let json = br#"{
        "asset": {"version": "2.0"},
        "buffers": [{"uri": "data:application/octet-stream;base64,AAAAAA==", "byteLength": 4}]
    }"#;
    assert!(matches!(
        glb::read(json),
        Err(GlbError::ExternalBuffer { index: 0 })
    ));
}

/// Malformed input errors rather than panicking. The fuzz target covers this
/// far more broadly; these are the shapes worth naming.
#[test]
fn malformed_input_errors_rather_than_panicking() {
    for (name, bytes) in [
        ("empty", &b""[..]),
        ("not glb", &b"hello"[..]),
        ("magic only", &b"glTF"[..]),
        ("truncated header", &b"glTF\x02\x00\x00\x00"[..]),
        (
            "header, no chunks",
            &b"glTF\x02\x00\x00\x00\x0c\x00\x00\x00"[..],
        ),
        ("empty json object", &b"{}"[..]),
    ] {
        assert!(glb::read(bytes).is_err(), "{name} should not read");
    }
}

/// Truncating a real file at many offsets must never panic. The file is valid
/// up to the cut, so the parser is being asked to handle a plausible-looking
/// prefix rather than obvious noise.
#[test]
fn truncated_files_never_panic() {
    let bytes = fixture("rigs/rig-human.glb");
    for cut in (0..bytes.len()).step_by(97) {
        let _ = glb::read(&bytes[..cut]);
    }
}

// ---------------------------------------------------------------------------
// Regressions from fuzzing. Each of these crashed the reader or a crate beneath
// it on input a file can choose, so each is pinned here.
// ---------------------------------------------------------------------------

/// Assembles a GLB from a JSON chunk and a BIN chunk, so a test can say exactly
/// what the file claims. Both chunks are padded to four bytes, as the spec
/// requires.
fn build_glb(json: &str, bin: &[u8]) -> Vec<u8> {
    fn chunk(kind: u32, payload: &[u8], pad: u8) -> Vec<u8> {
        let padding = (4 - payload.len() % 4) % 4;
        let length = payload.len() + padding;
        let mut out = Vec::with_capacity(8 + length);
        out.extend_from_slice(&(length as u32).to_le_bytes());
        out.extend_from_slice(&kind.to_le_bytes());
        out.extend_from_slice(payload);
        out.extend(std::iter::repeat_n(pad, padding));
        out
    }
    let mut body = chunk(0x4E4F_534A, json.as_bytes(), b' ');
    if !bin.is_empty() {
        body.extend(chunk(0x004E_4942, bin, 0));
    }
    let mut out = Vec::with_capacity(12 + body.len());
    out.extend_from_slice(b"glTF");
    out.extend_from_slice(&2u32.to_le_bytes());
    out.extend_from_slice(&((12 + body.len()) as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

/// A triangle naming a vertex the mesh does not have is dropped, not returned.
///
/// glTF validation checks that an accessor fits in its buffer, not that the
/// values inside an index accessor are vertices that exist — so this file is
/// "valid". Callers treat `indices` as offsets into `positions`, and a renderer
/// that believed this one would read out of bounds.
#[test]
fn a_triangle_naming_a_missing_vertex_is_dropped() {
    // Three vertices, then six indices: one good triangle and one naming vertex
    // 99. 36 bytes of positions, then 12 bytes of u16 indices.
    let mut bin = Vec::new();
    for value in [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0] {
        bin.extend_from_slice(&value.to_le_bytes());
    }
    for index in [0u16, 1, 2, 0, 1, 99] {
        bin.extend_from_slice(&index.to_le_bytes());
    }
    let json = r#"{
      "asset": {"version": "2.0"},
      "buffers": [{"byteLength": 48}],
      "bufferViews": [
        {"buffer": 0, "byteOffset": 0,  "byteLength": 36},
        {"buffer": 0, "byteOffset": 36, "byteLength": 12}
      ],
      "accessors": [
        {"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
         "min": [0,0,0], "max": [1,1,0]},
        {"bufferView": 1, "componentType": 5123, "count": 6, "type": "SCALAR"}
      ],
      "meshes": [{"primitives": [{"attributes": {"POSITION": 0}, "indices": 1}]}],
      "nodes": [{"mesh": 0}],
      "scenes": [{"nodes": [0]}],
      "scene": 0
    }"#;
    let document = glb::read(&build_glb(json, &bin)).expect("reads");

    assert_eq!(document.primitives.len(), 1);
    let primitive = &document.primitives[0];
    assert_eq!(primitive.positions.len() / 3, 3);
    assert_eq!(
        primitive.indices,
        vec![0, 1, 2],
        "the triangle naming vertex 99 should be gone"
    );
    assert_eq!(document.report.out_of_range_triangles, 1);

    // The invariant every caller relies on.
    let vertices = primitive.positions.len() / 3;
    assert!(primitive.indices.iter().all(|&i| (i as usize) < vertices));
}

/// A declared length below the 12-byte header does not panic.
///
/// `gltf-1.4.1/src/binary.rs:252` computes `header.length - 12` on this value,
/// which underflows. Release wraps it; debug panics, and `cargo test` is debug.
#[test]
fn a_glb_length_shorter_than_its_header_is_rejected() {
    let mut bytes = b"glTF".to_vec();
    bytes.extend_from_slice(&2u32.to_le_bytes());
    bytes.extend_from_slice(&3u32.to_le_bytes()); // total length of 3
    bytes.extend_from_slice(&[0; 16]);
    assert!(matches!(
        glb::read(&bytes),
        Err(GlbError::MalformedHeader { .. })
    ));
}

/// An index pointing past the array it indexes is rejected before the `gltf`
/// crate dereferences it.
///
/// Its own validator does `root.accessors[index]`
/// (`gltf-json-1.4.1/src/mesh.rs:151`) *before* checking the index, so an
/// out-of-range POSITION panics the validator instead of being reported by it —
/// in release as well as debug.
#[test]
fn an_index_past_the_end_of_its_array_is_rejected() {
    let json = r#"{
      "asset": {"version": "2.0"},
      "accessors": [],
      "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}]
    }"#;
    match glb::read(&build_glb(json, &[])) {
        Err(GlbError::IndexOutOfRange {
            owner: "primitive.attributes",
            index: 0,
            len: 0,
            ..
        }) => {}
        other => panic!("expected the dangling accessor to be rejected, got {other:?}"),
    }
}

/// A joint index past the end of the node list is rejected too — the same
/// class, reached through the skin rather than the mesh.
#[test]
fn a_joint_index_past_the_end_of_the_nodes_is_rejected() {
    let json = r#"{
      "asset": {"version": "2.0"},
      "nodes": [{"name": "only"}],
      "skins": [{"joints": [0, 7]}]
    }"#;
    assert!(matches!(
        glb::read(&build_glb(json, &[])),
        Err(GlbError::IndexOutOfRange {
            owner: "skin.joints",
            index: 7,
            len: 1,
            ..
        })
    ));
}

/// An accessor declaring a type glTF does not allow for its use is skipped.
///
/// The crate reads an accessor into a fixed Rust type and `debug_assert!`s the
/// sizes agree (`gltf-1.4.1/src/accessor/util.rs:371`), so POSITION declared as
/// anything but VEC3/f32 panics it in a debug build.
#[test]
fn an_accessor_of_the_wrong_type_is_skipped_not_read() {
    // POSITION with the right dimensions but unsigned-byte components rather
    // than f32. The shape is what the crate's validator checks, so this passes
    // validation and reaches the reader — which is the point.
    let json = r#"{
      "asset": {"version": "2.0"},
      "buffers": [{"byteLength": 12}],
      "bufferViews": [{"buffer": 0, "byteOffset": 0, "byteLength": 9}],
      "accessors": [
        {"bufferView": 0, "componentType": 5121, "count": 3, "type": "VEC3",
         "min": [0, 0, 0], "max": [1, 1, 1]}
      ],
      "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
      "nodes": [{"mesh": 0}],
      "scenes": [{"nodes": [0]}],
      "scene": 0
    }"#;
    let document = glb::read(&build_glb(json, &[0; 12])).expect("reads");
    assert!(document.primitives.is_empty());
    assert_eq!(document.report.invalid_accessors, 1);
}

/// A skin's joint list is not the set of bones that deform the mesh.
///
/// Found while reading reference animals a user supplied: an `african
/// buffalo.glb` carries four `PoleTarget` bones that drive an IK solve and are
/// weighted to nothing, sitting outside the body by design. Our own rigs have
/// the same shape for a different reason — a root and two fingertip markers.
///
/// It matters because anything asking "is this bone inside the mesh" or "should
/// this bone be exported" gets the wrong answer for these.
#[test]
fn joints_that_deform_nothing_are_reported() {
    let document = glb::read(&fixture("models-variation/human-sophia.glb")).expect("reads");
    let skin = &document.skins[0];
    let idle = document.non_deforming_joints(0);
    let names: Vec<&str> = idle
        .iter()
        .map(|&i| document.nodes[skin.joints[i]].name.as_str())
        .collect();

    assert_eq!(
        names,
        vec!["root", "thumb_04_leaf_l", "thumb_04_leaf_r"],
        "a root and two fingertip markers carry no weight"
    );
    assert_eq!(skin.joints.len() - idle.len(), 63, "63 of 66 bones deform");
}

/// A skin index that does not exist yields nothing rather than panicking.
#[test]
fn non_deforming_joints_of_a_missing_skin_is_empty() {
    let document = glb::read(&fixture("models/model-human.glb")).expect("reads");
    assert!(document.skins.is_empty(), "this model has no skin");
    assert!(document.non_deforming_joints(0).is_empty());
    assert!(document.non_deforming_joints(99).is_empty());
}

#[test]
fn world_transforms_compose_down_the_hierarchy() {
    // The rig is a deep chain — a fingertip is eight bones from the root — so a
    // version that returned local transforms, or that only walked one level,
    // still looks plausible on a flat scene and fails here.
    let document = glb::read(&fixture("rigs/rig-human.glb")).expect("reads");
    let world = document.world_transforms();
    assert_eq!(world.len(), document.nodes.len());

    for (index, node) in document.nodes.iter().enumerate() {
        let local = glam::Mat4::from_scale_rotation_translation(
            glam::Vec3::from(node.transform.scale),
            glam::Quat::from_array(node.transform.rotation),
            glam::Vec3::from(node.transform.translation),
        );
        let expected = match node.parent {
            Some(parent) => world[parent] * local,
            None => local,
        };
        assert!(
            world[index].abs_diff_eq(expected, 1e-5),
            "{} is not its parent's world times its own local",
            node.name
        );
    }
}

#[test]
fn a_node_that_is_its_own_parent_does_not_overflow_the_stack() {
    // Not reachable from our writer, but `parent` comes from a file. A cycle
    // must resolve to something rather than abort the process — a stack
    // overflow cannot be caught.
    let mut document = glb::read(&fixture("rigs/rig-human.glb")).expect("reads");
    document.nodes[1].parent = Some(1);

    assert_eq!(document.world_transforms().len(), document.nodes.len());
}

#[test]
fn a_json_chunk_that_is_not_valid_utf8_is_refused_rather_than_trusted() {
    // Found by the fuzzer, and the bug was in a GUARD'S ESCAPE HATCH.
    // `check_indices` used to return `Ok(())` when `serde_json` could not read
    // the chunk, on the reasoning that malformed JSON is the `gltf` crate's
    // error to report. That assumes the two parsers agree about what is
    // malformed. They do not: this chunk holds invalid UTF-8, `serde_json`
    // rejects it and `gltf` accepts it, so every index check below was skipped
    // and `gltf-json`'s validation hook indexed `root.accessors` unchecked —
    // "index out of bounds: the len is 0 but the index is 0" at
    // `gltf-json-1.4.1/src/mesh.rs:151`, a panic on the trust boundary.
    let mut json =
        br#"{"asset":{"version":"2.0"},"meshes":[{"primitives":[{"attributes":{"POSITION":0}}]}]}"#
            .to_vec();
    // An invalid continuation byte inside the chunk, as the fuzzer produced.
    json.push(0xd6);
    while json.len() % 4 != 0 {
        json.push(b' ');
    }

    let mut glb = Vec::new();
    glb.extend_from_slice(b"glTF");
    glb.extend_from_slice(&2u32.to_le_bytes());
    glb.extend_from_slice(&((12 + 8 + json.len()) as u32).to_le_bytes());
    glb.extend_from_slice(&(json.len() as u32).to_le_bytes());
    glb.extend_from_slice(b"JSON");
    glb.extend_from_slice(&json);

    // The point is that this RETURNS. A panic here aborts the process, and no
    // amount of error handling upstream can catch it.
    assert!(
        matches!(glb::read(&glb), Err(GlbError::UnreadableJson)),
        "an unreadable JSON chunk must be refused, not handed on"
    );
}

/// A file that only *requires* an appearance extension this reader ignores —
/// `KHR_texture_transform`, which real Marvelous Designer and Blender exports
/// declare — must load, where the strict `gltf` parse rejects it. A required
/// *geometry* extension (draco), whose data the reader genuinely cannot read,
/// must still fail rather than import a broken mesh.
#[test]
fn a_required_appearance_extension_loads_but_a_geometry_one_does_not() {
    fn glb(json: &[u8]) -> Vec<u8> {
        let mut chunk = json.to_vec();
        while chunk.len() % 4 != 0 {
            chunk.push(b' ');
        }
        let total = (12 + 8 + chunk.len()) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(b"glTF");
        out.extend_from_slice(&2u32.to_le_bytes());
        out.extend_from_slice(&total.to_le_bytes());
        out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
        out.extend_from_slice(&0x4E4F_534Au32.to_le_bytes()); // "JSON"
        out.extend_from_slice(&chunk);
        out
    }

    let appearance =
        glb(br#"{"asset":{"version":"2.0"},"extensionsRequired":["KHR_texture_transform"]}"#);
    assert!(
        glb::read(&appearance).is_ok(),
        "a required appearance extension must be dropped, not rejected"
    );

    let geometry =
        glb(br#"{"asset":{"version":"2.0"},"extensionsRequired":["KHR_draco_mesh_compression"]}"#);
    assert!(
        glb::read(&geometry).is_err(),
        "a required geometry extension the reader cannot read must still fail"
    );
}

/// Malformed shading a fuzzer found must not panic the reader.
///
/// Keeping shading for export made the reader touch two things it never read
/// before, each with an unchecked panic in the `gltf` crate:
/// - a malformed `TEXCOORD_0` accessor panicked its accessor iterator
///   (`accessor/util.rs:371`) — fixed by validating the accessor's type/dims;
/// - a malformed image (a `bufferView` with no `mimeType`) panicked its image
///   API (`image.rs:128`) — fixed by reading materials from the raw JSON with
///   bounds-checked access instead.
///
/// The reader's contract is that a malformed file returns an error, never a
/// panic, so this reads each exact input and only requires that it not panic.
#[test]
fn malformed_shading_does_not_panic() {
    // Ok or Err both satisfy the contract; a panic does not.
    let _ = glb::read(include_bytes!("fixtures/glb-texcoord-accessor-panic.bin"));
    let _ = glb::read(include_bytes!("fixtures/glb-image-source-panic.bin"));
}

/// Accessors the crate would slice past, or fill gigabytes of zeros for.
#[test]
fn an_accessor_its_bytes_cannot_back_is_refused() {
    let read_with = |accessor: &str, stride: &str| {
        let json = format!(
            r#"{{"asset":{{"version":"2.0"}},"buffers":[{{"byteLength":40}}],
            "bufferViews":[{{"buffer":0,"byteLength":36{stride}}},{{"buffer":0,"byteOffset":36,"byteLength":4}}],
            "accessors":[{{"componentType":5126,"type":"VEC3","min":[0,0,0],"max":[1,1,0],{accessor}}}],
            "meshes":[{{"primitives":[{{"attributes":{{"POSITION":0}}}}]}}],"nodes":[{{"mesh":0}}]}}"#
        );
        glb::read(&build_glb(&json, &[0; 40])).expect("the file itself is well-formed")
    };
    let sparse = r#""sparse":{"count":1,"indices":{"bufferView":1,"componentType":5121},"values":{"bufferView":0}}"#;

    let fine = read_with(r#""bufferView":0,"count":3"#, "");
    assert_eq!(fine.primitives[0].positions.len(), 9);
    for (accessor, stride) in [
        (
            r#""bufferView":0,"count":3"#.to_owned(),
            r#","byteStride":4"#,
        ),
        (format!(r#""count":60000000,{sparse}"#), ""),
    ] {
        let document = read_with(&accessor, stride);
        let read: usize = document.primitives.iter().map(|p| p.positions.len()).sum();
        assert_eq!(read, 0, "{accessor} was read");
        assert_eq!(document.report.invalid_accessors, 1, "{accessor}");
    }
}

/// A cubic key is an in-tangent, a value and an out-tangent; only the value is a pose.
#[test]
fn a_cubic_channel_reads_as_one_value_per_key() {
    let json = r#"{"asset":{"version":"2.0"},"buffers":[{"byteLength":80}],
        "bufferViews":[{"buffer":0,"byteLength":8},{"buffer":0,"byteOffset":8,"byteLength":72}],
        "accessors":[{"bufferView":0,"componentType":5126,"count":2,"type":"SCALAR","min":[0],"max":[1]},
            {"bufferView":1,"componentType":5126,"count":6,"type":"VEC3"}],
        "nodes":[{}],
        "animations":[{"channels":[{"sampler":0,"target":{"node":0,"path":"translation"}}],
            "samplers":[{"input":0,"output":1,"interpolation":"CUBICSPLINE"}]}]}"#;
    let numbers = [0.0f32, 1.0].into_iter().chain((0..18).map(|v| v as f32));
    let bin: Vec<u8> = numbers.flat_map(f32::to_le_bytes).collect();
    let document = glb::read(&build_glb(json, &bin)).expect("reads");
    let channel = &document.clips[0].channels[0];
    assert_eq!(channel.values, [3.0, 4.0, 5.0, 12.0, 13.0, 14.0]);
}
