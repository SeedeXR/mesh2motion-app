//! FBX reaching the glTF document model — the payload the bulk IPC channel
//! carries (`memory/architecture.md` §4).

use m2m_io::convert::fbx_to_gltf;
use m2m_io::fbx::{binary, dom::Scene};
use m2m_io::glb;

const RIG: &[u8] =
    include_bytes!("../../../assets/test-files/retarget testing/mixamo-original-rig.fbx");

fn scene() -> Scene {
    Scene::from_document(binary::parse(RIG).expect("the reference rig parses"))
}

fn document() -> glb::Document {
    fbx_to_gltf(&scene()).expect("converts")
}

#[test]
fn the_skeleton_and_both_meshes_survive_the_conversion() {
    let document = document();

    // 65 bones plus the two mesh models the FBX also carries as Models.
    assert_eq!(document.nodes.len(), 67);
    assert_eq!(document.primitives.len(), 2);
    assert_eq!(document.skins.len(), 2);
    assert!(document.nodes.iter().any(|n| n.name == "mixamorig:Hips"));
    assert!(document
        .nodes
        .iter()
        .any(|n| n.name == "mixamorig:LeftHand"));
}

#[test]
fn a_node_never_precedes_its_own_parent() {
    // glTF resolves `parent` as an index into this same list, and the writer
    // walks it in order, so a child appearing first is unresolvable.
    for (i, node) in document().nodes.iter().enumerate() {
        if let Some(parent) = node.parent {
            assert!(parent < i, "node {i} ({}) precedes its parent", node.name);
        }
    }
}

#[test]
fn the_character_arrives_in_metres() {
    // FBX counts in the unit `UnitScaleFactor` declares — centimetres for
    // Mixamo — and glTF is defined in metres. Getting this wrong is invisible
    // in every structural assertion and produces a 180-metre character.
    assert_eq!(scene().unit_scale, Some(1.0));

    let document = document();
    let root_scale = document
        .nodes
        .iter()
        .find(|n| n.parent.is_none())
        .expect("a root")
        .transform
        .scale;
    assert!((root_scale[0] - 0.01).abs() < 1e-9, "got {root_scale:?}");

    let tallest = document
        .primitives
        .iter()
        .map(|p| {
            let ys: Vec<f32> = p.positions.chunks_exact(3).map(|v| v[1]).collect();
            let span = ys.iter().copied().fold(f32::MIN, f32::max)
                - ys.iter().copied().fold(f32::MAX, f32::min);
            span * root_scale[1]
        })
        .fold(0.0f32, f32::max);
    assert!(
        (1.2..2.5).contains(&tallest),
        "character is {tallest} m tall"
    );
}

#[test]
fn every_joint_points_at_a_node_that_exists() {
    let document = document();
    for skin in &document.skins {
        assert_eq!(
            skin.joints.len(),
            skin.inverse_bind_matrices.len(),
            "a joint without a bind matrix binds to the identity"
        );
        for &joint in &skin.joints {
            assert!(joint < document.nodes.len(), "joint {joint} has no node");
        }
    }
}

#[test]
fn every_skinned_vertex_keeps_a_full_share_of_weight() {
    // `bind` renormalises, so a vertex summing to anything but one means
    // influences were lost between binding and the glTF arrays.
    let document = document();
    let mut checked = 0usize;
    for primitive in &document.primitives {
        if primitive.weights.is_empty() {
            continue;
        }
        assert_eq!(primitive.joints.len(), primitive.weights.len());
        assert_eq!(primitive.weights.len(), primitive.positions.len() / 3 * 4);
        for vertex in primitive.weights.chunks_exact(4) {
            let total: f32 = vertex.iter().sum();
            assert!((total - 1.0).abs() < 1e-4, "vertex weight sums to {total}");
            checked += 1;
        }
    }
    assert!(checked > 20_000, "only {checked} vertices checked");
}

#[test]
fn the_joint_list_is_every_cluster_in_order() {
    // `Skin::bind` numbers bones by their position in `clusters`, so a joint
    // list shorter than the cluster list would silently deform the mesh to the
    // wrong bones. Counted against the reader's own view of the same file.
    let scene = scene();
    let (skins, _) = m2m_io::fbx::skin::parse_all(&scene);
    let document = fbx_to_gltf(&scene).expect("converts");

    let mut clusters: Vec<usize> = skins.iter().map(|s| s.clusters.len()).collect();
    let mut joints: Vec<usize> = document.skins.iter().map(|s| s.joints.len()).collect();
    clusters.sort_unstable();
    joints.sort_unstable();
    assert_eq!(joints, clusters);
    assert_eq!(clusters, vec![64, 65]);
}

#[test]
fn the_converted_document_can_be_written_and_read_back() {
    // The whole point: this document exists to become a `.glb` on the wire.
    let document = document();
    let bytes = glb::write(&document).expect("writes");
    let back = glb::read(&bytes).expect("reads back");

    assert_eq!(back.nodes.len(), document.nodes.len());
    assert_eq!(back.skins.len(), document.skins.len());
    assert_eq!(back.mesh_count(), document.primitives.len());
    assert_eq!(
        back.skins.iter().map(|s| s.joints.len()).sum::<usize>(),
        document.skins.iter().map(|s| s.joints.len()).sum::<usize>()
    );
}

#[test]
fn only_the_roots_carry_the_unit_scale() {
    // The unit factor goes on the roots so everything below inherits it once.
    // Putting it on every node compounds it down the chain, and no assertion
    // about the root's own scale would notice.
    for node in document().nodes.iter().filter(|n| n.parent.is_some()) {
        assert_eq!(
            node.transform.scale,
            [1.0, 1.0, 1.0],
            "{} carries a scale of its own",
            node.name
        );
    }
}

#[test]
fn the_node_hierarchy_reproduces_the_bind_pose_the_file_recorded() {
    // An inverse bind matrix cannot be checked by counting anything, and
    // Blender's import report would not notice a wrong one — it reports bones
    // and weights, not deformation. The file states the bind pose twice, in
    // the node transforms and in each cluster's `TransformLink`, so the two
    // can be held against each other.
    use glam::{Mat4, Quat, Vec3};

    let scene = scene();
    let models = m2m_io::fbx::model::parse_all(&scene);
    let (fbx_skins, _) = m2m_io::fbx::skin::parse_all(&scene);
    let document = fbx_to_gltf(&scene).expect("converts");

    let mut world = vec![Mat4::IDENTITY; document.nodes.len()];
    for (i, node) in document.nodes.iter().enumerate() {
        let local = Mat4::from_scale_rotation_translation(
            Vec3::from(node.transform.scale),
            Quat::from_array(node.transform.rotation),
            Vec3::from(node.transform.translation),
        );
        world[i] = node.parent.map_or(local, |p| world[p] * local);
    }

    let mut worst = 0.0f32;
    for (skin_index, skin) in document.skins.iter().enumerate() {
        // The mesh this skin deforms; its world transform is where the inverse
        // bind has to put the geometry back.
        let mesh_node = document
            .nodes
            .iter()
            .position(|n| n.skin == Some(skin_index))
            .expect("a node carries this skin");
        let mesh_world = world[mesh_node];

        let names: Vec<&str> = skin
            .joints
            .iter()
            .map(|&j| document.nodes[j].name.as_str())
            .collect();

        // Matched by joint names in order, not by index: the converter emits
        // skins in node order and `parse_all` returns them in its own, so
        // pairing them positionally silently compares the wrong two.
        let matches: Vec<_> = fbx_skins
            .iter()
            .filter(|f| {
                f.clusters.len() == names.len()
                    && f.clusters
                        .iter()
                        .zip(&names)
                        .all(|(c, name)| models.get(c.bone_id).is_some_and(|m| m.name == *name))
            })
            .collect();
        assert_eq!(
            matches.len(),
            1,
            "no single FBX skin matches this joint list"
        );

        for (joint, cluster) in skin.joints.iter().zip(&matches[0].clusters) {
            // `TransformLink` is the bone's world at bind, in file units. The
            // unit factor is applied as a matrix, not as a scalar: scaling all
            // sixteen elements would scale the homogeneous row too.
            let recorded = Mat4::from_scale(Vec3::splat(0.01)) * cluster.transform_link.as_mat4();
            for (a, b) in world[*joint]
                .to_cols_array()
                .iter()
                .zip(recorded.to_cols_array().iter())
            {
                worst = worst.max((a - b).abs());
            }

            // And the inverse bind itself. At the bind pose the bone sits at
            // `jointWorld`, so `jointWorld · IBM` must put the geometry back at
            // the mesh's own world transform. The arm bones are far from the
            // mesh node, so an identity (unfilled) or double-inverted IBM fails
            // this — which is exactly the MakeHuman collapse `rebind_from_hierarchy`
            // fixes. `cluster.transform` is deliberately not used here: an
            // exporter can write it as the bone's own inverse rather than the
            // mesh's, which is what made the textbook composition wrong.
            let ibm = Mat4::from_cols_array(
                &skin.inverse_bind_matrices
                    [skin.joints.iter().position(|j| j == joint).expect("joint")],
            );
            for (a, b) in (world[*joint] * ibm)
                .to_cols_array()
                .iter()
                .zip(mesh_world.to_cols_array().iter())
            {
                worst = worst.max((a - b).abs());
            }
        }
    }
    assert!(worst < 1e-5, "bind pose differs by {worst}");
}

#[test]
fn a_joint_is_only_deforming_for_the_skin_it_belongs_to() {
    // A joint index is an offset into ONE skin's joint list and means nothing
    // outside it, so asking which of a skin's joints are idle has to look only
    // at the meshes that skin deforms. The converted rig has two skins over two
    // meshes, which is the smallest case where the difference shows.
    let document = document();
    assert_eq!(document.skins.len(), 2, "the fixture needs two skins");

    let deforming: Vec<usize> = (0..document.skins.len())
        .map(|i| document.skins[i].joints.len() - document.non_deforming_joints(i).len())
        .collect();

    // Measured, not chosen: the body mesh recruits more bones than the joint
    // caps do. Counting every primitive instead reports 57 and 58.
    assert_eq!(deforming, vec![39, 50]);
}

#[test]
fn welding_collapses_the_per_corner_expansion_losslessly() {
    // `geometry::parse` expands every polygon corner into its own vertex so
    // per-corner normals and UVs have somewhere to live. Welding removes that
    // bloat WITHOUT changing the geometry or its shading.
    let document = document();

    // Measured: the reference rig's two meshes are 10,514 and 14,232 source
    // vertices and 62,520 and 84,816 corners. What stays above the source
    // counts is UV seams, where one vertex has two UVs (and 62 hard edges).
    let counts: Vec<usize> = document
        .primitives
        .iter()
        .map(|p| p.positions.len() / 3)
        .collect();
    assert_eq!(
        counts,
        vec![12473, 15901],
        "welding split more than the seams"
    );

    for primitive in &document.primitives {
        let vertices = primitive.positions.len() / 3;

        // Normals and UVs are carried, one per welded vertex, so an FBX source
        // keeps its shading coordinates on export.
        assert_eq!(
            primitive.normals.len(),
            vertices * 3,
            "a normal per welded vertex"
        );
        assert_eq!(primitive.uvs.len(), vertices * 2, "a UV per welded vertex");

        // Triangle count is unchanged — welding merges vertices, never faces.
        // The reference rig triangulates to 20,840 and 28,272 triangles.
        assert!(primitive.indices.len() % 3 == 0);

        // Every corner still indexes a vertex that exists, and no triangle
        // collapsed to a degenerate line by welding two of its corners together
        // — which would happen if a face ever repeated a source vertex.
        for triangle in primitive.indices.chunks_exact(3) {
            for &corner in triangle {
                assert!(
                    (corner as usize) < vertices,
                    "index {corner} past {vertices}"
                );
            }
            assert!(
                triangle[0] != triangle[1]
                    && triangle[1] != triangle[2]
                    && triangle[0] != triangle[2],
                "welding made triangle {triangle:?} degenerate"
            );
        }

        // The skin arrays are re-sized to the welded vertices, and every vertex
        // still carries a full, normalised set of influences.
        assert_eq!(primitive.joints.len(), vertices * 4);
        assert_eq!(primitive.weights.len(), vertices * 4);
        for vertex in primitive.weights.chunks_exact(4) {
            let total: f32 = vertex.iter().sum();
            assert!((total - 1.0).abs() < 1e-3, "welded vertex sums to {total}");
        }
    }
}

#[test]
fn welding_does_not_move_a_single_vertex() {
    // The strongest lossless check, and one that needs no knowledge of the new
    // vertex numbering: welding remaps the triangle indices, so corner `i` of
    // the original mesh (whose identity index is `i`) lands at
    // `welded.indices[i]`. The position and the first influence there must
    // equal the corner's own. A weld that dropped, moved or reordered data
    // passes the count check and fails here.
    let scene = scene();
    let welded = fbx_to_gltf(&scene).expect("converts");
    let (skins, _) = m2m_io::fbx::skin::parse_all(&scene);

    let mut checked = 0usize;
    for geometry_id in scene
        .objects_of_kind("Geometry")
        .iter()
        .map(|g| g.id)
        .collect::<Vec<_>>()
    {
        let object = scene.object(geometry_id).expect("geometry");
        let mesh = m2m_io::fbx::geometry::parse(
            object,
            m2m_io::fbx::geometry::GeometricTransform::for_geometry(&scene, geometry_id),
        )
        .expect("parses");
        let Some(skin) = skins.iter().find(|s| s.geometry_id == geometry_id) else {
            continue;
        };
        let (bound, _) = skin.bind(&mesh).expect("binds");

        let primitive = welded
            .primitives
            .iter()
            .find(|p| p.indices.len() == mesh.indices.len())
            .expect("a welded primitive for this mesh");

        // The original mesh's indices are the identity `0..n`, so corner `i`
        // is at original index `i`, which welds to `primitive.indices[i]`.
        assert_eq!(primitive.indices.len(), mesh.indices.len());
        for corner in (0..mesh.indices.len()).step_by(37) {
            let welded_vertex = primitive.indices[corner] as usize;
            for axis in 0..3 {
                assert!(
                    (primitive.positions[welded_vertex * 3 + axis]
                        - mesh.positions[corner * 3 + axis])
                        .abs()
                        < 1e-6,
                    "welded position differs from the corner it came from"
                );
            }
            assert_eq!(
                primitive.joints[welded_vertex * 4],
                bound.indices[corner * 4],
                "welded joint differs from the corner's"
            );
            checked += 1;
        }
    }
    assert!(checked > 500, "only {checked} corners checked");
}

/// A material with an embedded texture survives the FBX round trip.
///
/// Builds an FBX carrying one material and one embedded image, reads it back,
/// and checks the converter reconstructs the baseColor and the image bytes —
/// the read side of the export's texture passthrough.
#[test]
fn an_embedded_fbx_texture_is_read_back() {
    use m2m_io::fbx::{build, encode};

    // A distinctive "PNG" so the assertion is about these exact bytes, not just
    // that some image came through.
    const IMAGE: &[u8] = b"\x89PNG\r\n\x1a\nMESH2MOTION-TEST-TEXTURE";
    let positions = [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0];
    let scene = build::Scene {
        meshes: &[build::Mesh {
            name: "Tri",
            positions: &positions,
            normals: &[],
            uvs: &[0.0, 0.0, 1.0, 0.0, 0.0, 1.0],
            material: Some(0),
            faces: build::Faces::Triangles(&[0, 1, 2]),
        }],
        bones: &[],
        skins: &[],
        materials: &[build::Material {
            name: "Painted",
            diffuse: [0.25, 0.5, 0.75],
            texture: Some(build::Texture {
                file_name: "paint.png",
                image: IMAGE,
            }),
        }],
        clips: &[],
        time_mode: 6,
    };
    let bytes = encode::encode(&build::build(&scene)).expect("encodes");

    let document = fbx_to_gltf(&Scene::from_document(
        binary::parse(&bytes).expect("parses"),
    ))
    .expect("converts");

    assert_eq!(document.materials.len(), 1, "the material was not read");
    let material = &document.materials[0];
    // The diffuse colour, with an implicit opaque alpha.
    let factor = material.base_color_factor;
    assert!((factor[0] - 0.25).abs() < 1e-3 && (factor[1] - 0.5).abs() < 1e-3);
    let image = material
        .base_color_image
        .as_ref()
        .expect("the embedded image was not read");
    assert_eq!(image.data, IMAGE, "the image bytes did not round-trip");
    assert_eq!(image.mime, "image/png");
    assert_eq!(document.primitives[0].material, Some(0));
}

/// An ASCII FBX of the given objects, connections and global settings.
fn ascii(objects: &str, connections: &[(i64, i64, &str)], settings: &str) -> glb::Document {
    let connections: String = connections
        .iter()
        .map(|(from, to, property)| match *property {
            "" => format!("C: \"OO\",{from},{to}\n"),
            property => format!("C: \"OP\",{from},{to},\"{property}\"\n"),
        })
        .collect();
    let text = format!(
        "; FBX 7.4.0 project file\nFBXHeaderExtension:  {{\nFBXVersion: 7400\n}}\n\
         GlobalSettings:  {{\nProperties70:  {{\n{settings}\n}}\n}}\n\
         Objects:  {{\n{objects}\n}}\nConnections:  {{\n{connections}}}\n"
    );
    // The reader goes by indentation, as every exporter writes it.
    let mut depth = 0usize;
    let text: String = text
        .lines()
        .map(|line| {
            depth -= usize::from(line.starts_with('}'));
            let line = format!("{}{line}\n", "\t".repeat(depth));
            depth += usize::from(line.ends_with("{\n"));
            line
        })
        .collect();
    let parsed = m2m_io::fbx::text::parse(&text).expect("parses");
    fbx_to_gltf(&Scene::from_document(parsed)).expect("converts")
}

/// A one-triangle mesh model: Model 1 drawing Geometry 2, plus extra layers.
fn triangle(model_properties: &str, layers: &str) -> String {
    format!(
        "Model: 1, \"Model::m\", \"Mesh\" {{\nProperties70:  {{\n{model_properties}\n}}\n}}\n\
         Geometry: 2, \"Geometry::g\", \"Mesh\" {{\n\
         Vertices: *12 {{\na: 0,0,0,100,0,0,0,100,0,0,0,100\n}}\n\
         PolygonVertexIndex: *6 {{\na: 0,1,-3,0,2,-4\n}}\n{layers}\n}}\n"
    )
}

const DRAWN: [(i64, i64, &str); 2] = [(1, 0, ""), (2, 1, "")];

/// Every vertex where the file's nodes put it.
fn placed(document: &glb::Document) -> Vec<glam::Vec3> {
    let world = document.world_transforms();
    let primitives = document.primitives.iter();
    primitives
        .flat_map(|p| {
            let world = world[p.node.unwrap()];
            let points = p.positions.chunks_exact(3).map(glam::Vec3::from_slice);
            points.map(move |v| world.transform_point3(v))
        })
        .collect()
}

#[test]
fn a_z_up_file_in_whole_metres_stands_up_at_full_size() {
    // An ASCII exporter writes `100`, not `100.0`, which reads as an integer.
    let settings = "P: \"UpAxis\", \"int\", \"Integer\", \"\",2\n\
                    P: \"UnitScaleFactor\", \"double\", \"Number\", \"\",100";
    let points = placed(&ascii(&triangle("", ""), &DRAWN, settings));
    // The vertex 100 units up file Z is 100 metres up glTF Y.
    let top = points.iter().copied().max_by(|a, b| a.y.total_cmp(&b.y));
    assert!(
        top.unwrap().distance(glam::Vec3::Y * 100.0) < 1e-3,
        "{top:?}"
    );
}

#[test]
fn a_connection_listed_twice_draws_once_and_a_curve_is_not_a_mesh() {
    let curve = "Model: 3, \"Model::ctrl\", \"NurbsCurve\" {\n}\n\
                 Geometry: 4, \"Geometry::c\", \"NurbsCurve\" {\nOrder: 4\n}\n";
    let connections = [DRAWN[0], DRAWN[1], DRAWN[1], (3, 0, ""), (4, 3, "")];
    let document = ascii(&(triangle("", "") + curve), &connections, "");
    assert_eq!(document.primitives.len(), 1);
}

#[test]
fn a_bone_scaled_to_nothing_stays_finite() {
    let flat = "P: \"Lcl Scaling\", \"Lcl Scaling\", \"\", \"A\",0,0,0";
    let document = ascii(&triangle(flat, ""), &DRAWN, "");
    let transform = document.nodes[0].transform;
    assert!(
        transform.rotation.iter().all(|v| v.is_finite()),
        "{transform:?}"
    );
}

#[test]
fn geometric_rotation_turns_x_first() {
    let turned = "P: \"GeometricRotation\", \"Vector3D\", \"Vector\", \"\",90,0,90";
    let points = placed(&ascii(&triangle(turned, ""), &DRAWN, ""));
    // +Y, turned 90 about X to +Z, is then left alone by the turn about Z.
    assert!(
        points.iter().any(|p| p.distance(glam::Vec3::Z) < 1e-5),
        "{points:?}"
    );
}

#[test]
fn each_polygon_keeps_its_own_material_and_uv() {
    let layers = "LayerElementUV: 0 {\nMappingInformationType: \"ByPolygonVertex\"\n\
                  ReferenceInformationType: \"Direct\"\n\
                  UV: *12 {\na: 0,0,1,0,0,1,0.5,0,0.25,0,0,0.5\n}\n}\n\
                  LayerElementMaterial: 0 {\nMappingInformationType: \"ByPolygon\"\n\
                  ReferenceInformationType: \"IndexToDirect\"\nMaterials: *2 {\na: 2,1\n}\n}";
    let material = |id: i64, red: f32| {
        format!(
            "Material: {id}, \"Material::m{id}\", \"\" {{\nProperties70:  {{\n\
             P: \"DiffuseColor\", \"Color\", \"\", \"A\",{red:?},0.0,0.0\n}}\n}}\n"
        )
    };
    let objects = triangle("", layers) + &material(5, 0.25) + &material(6, 0.75);
    // The first material fills two slots, so slot 2 is the second one.
    let connections = [DRAWN[0], DRAWN[1], (5, 1, ""), (5, 1, ""), (6, 1, "")];
    let document = ascii(&objects, &connections, "");

    assert_eq!(document.mesh_count(), 1, "still one mesh");
    let reds: Vec<(f32, f32)> = document
        .primitives
        .iter()
        .map(|p| {
            let red = document.materials[p.material.unwrap()].base_color_factor[0];
            (red, p.uvs[0])
        })
        .collect();
    // The second polygon draws with the first material and starts at U 0.5: the
    // shared source vertex 0 kept both of its UVs.
    assert_eq!(reds, [(0.25, 0.5), (0.75, 0.0)]);
}

/// A file saved with its arm raised: the mesh follows the bone it is bound to.
#[test]
fn a_mesh_saved_off_its_bind_pose_follows_its_bones() {
    let bone = "Model: 3, \"Model::arm\", \"LimbNode\" {\nProperties70:  {\n\
                P: \"Lcl Rotation\", \"Lcl Rotation\", \"\", \"A\",0,0,90\n}\n}\n";
    let identity = "1,0,0,0,0,1,0,0,0,0,1,0,0,0,0,1";
    let skin = format!(
        "Deformer: 4, \"Deformer::skin\", \"Skin\" {{\n}}\n\
         Deformer: 5, \"SubDeformer::arm\", \"Cluster\" {{\n\
         Indexes: *4 {{\na: 0,1,2,3\n}}\nWeights: *4 {{\na: 1,1,1,1\n}}\n\
         Transform: *16 {{\na: {identity}\n}}\nTransformLink: *16 {{\na: {identity}\n}}\n}}\n"
    );
    let connections = [
        DRAWN[0],
        DRAWN[1],
        (3, 0, ""),
        (4, 2, ""),
        (5, 4, ""),
        (3, 5, ""),
    ];
    let document = ascii(&(triangle("", "") + bone + &skin), &connections, "");
    assert_eq!(document.skins.len(), 1);
    // +X swings to +Y with the arm; a mesh left at its bind would still have +X.
    let points = placed(&document);
    assert!(points.iter().all(|p| p.x < 1e-5), "{points:?}");
    assert!(points.iter().any(|p| p.distance(glam::Vec3::Y) < 1e-5));
}

/// A character moved as a whole after skinning, and one whose bind is missing:
/// neither has a pose to catch up with.
#[test]
fn a_moved_or_unrecorded_bind_leaves_the_mesh_alone() {
    let moved = "P: \"Lcl Translation\", \"Lcl Translation\", \"\", \"A\",500,0,0";
    let bone =
        format!("Model: 3, \"Model::arm\", \"LimbNode\" {{\nProperties70:  {{\n{moved}\n}}\n}}\n");
    let identity = "1,0,0,0,0,1,0,0,0,0,1,0,0,0,0,1";
    for recorded in [true, false] {
        let link = if recorded {
            format!("TransformLink: *16 {{\na: {identity}\n}}\n")
        } else {
            String::new()
        };
        let skin = format!(
            "Deformer: 4, \"Deformer::skin\", \"Skin\" {{\n}}\n\
             Deformer: 5, \"SubDeformer::arm\", \"Cluster\" {{\n\
             Indexes: *4 {{\na: 0,1,2,3\n}}\nWeights: *4 {{\na: 1,1,1,1\n}}\n\
             Transform: *16 {{\na: {identity}\n}}\n{link}}}\n"
        );
        let connections = [
            DRAWN[0],
            DRAWN[1],
            (3, 0, ""),
            (4, 2, ""),
            (5, 4, ""),
            (3, 5, ""),
        ];
        let document = ascii(&(triangle(moved, "") + &bone + &skin), &connections, "");
        // Five metres over, once.
        let points = placed(&document);
        assert!(
            points
                .iter()
                .any(|p| p.distance(glam::Vec3::X * 5.0) < 1e-4),
            "recorded {recorded}: {points:?}"
        );
    }
}

/// MakeHuman's habit: the bind says the mesh was unscaled, its node says otherwise.
/// Posing must not shrink it.
#[test]
fn a_posed_mesh_keeps_the_scale_of_its_node() {
    let scaled = "P: \"Lcl Scaling\", \"Lcl Scaling\", \"\", \"A\",100,100,100";
    let bone = "Model: 3, \"Model::arm\", \"LimbNode\" {\nProperties70:  {\n\
                P: \"Lcl Rotation\", \"Lcl Rotation\", \"\", \"A\",0,0,90\n}\n}\n";
    let identity = "1,0,0,0,0,1,0,0,0,0,1,0,0,0,0,1";
    let skin = format!(
        "Deformer: 4, \"Deformer::skin\", \"Skin\" {{\n}}\n\
         Deformer: 5, \"SubDeformer::arm\", \"Cluster\" {{\n\
         Indexes: *4 {{\na: 0,1,2,3\n}}\nWeights: *4 {{\na: 1,1,1,1\n}}\n\
         Transform: *16 {{\na: {identity}\n}}\nTransformLink: *16 {{\na: {identity}\n}}\n}}\n"
    );
    let connections = [
        DRAWN[0],
        DRAWN[1],
        (3, 0, ""),
        (4, 2, ""),
        (5, 4, ""),
        (3, 5, ""),
    ];
    let document = ascii(&(triangle(scaled, "") + bone + &skin), &connections, "");
    let points = placed(&document);
    assert!(
        points
            .iter()
            .any(|p| p.distance(glam::Vec3::Y * 100.0) < 1e-2),
        "{points:?}"
    );
}

/// Found by fuzzing: the plain geometry took the skinned one's skin.
#[test]
fn two_geometries_on_one_model_do_not_share_a_skin() {
    let plain = triangle("", "")
        .replace("Model: 1,", "Model: 9,")
        .replace("Geometry: 2,", "Geometry: 6,");
    let identity = "1,0,0,0,0,1,0,0,0,0,1,0,0,0,0,1";
    let skin = format!(
        "Model: 3, \"Model::arm\", \"LimbNode\" {{\n}}\n\
         Deformer: 4, \"Deformer::skin\", \"Skin\" {{\n}}\n\
         Deformer: 5, \"SubDeformer::arm\", \"Cluster\" {{\n\
         Indexes: *1 {{\na: 0\n}}\nWeights: *1 {{\na: 1\n}}\n\
         Transform: *16 {{\na: {identity}\n}}\nTransformLink: *16 {{\na: {identity}\n}}\n}}\n"
    );
    let connections = [
        DRAWN[0],
        DRAWN[1],
        (6, 1, ""),
        (3, 0, ""),
        (4, 2, ""),
        (5, 4, ""),
        (3, 5, ""),
    ];
    let document = ascii(&(triangle("", "") + &plain + &skin), &connections, "");
    assert_eq!(document.primitives.len(), 2);
    for primitive in &document.primitives {
        let skinned = document.nodes[primitive.node.unwrap()].skin.is_some();
        assert_eq!(skinned, !primitive.joints.is_empty());
    }
}

/// The Mixamo character plays its own clip: hips at hip height, in metres, and
/// every key a whole one.
#[test]
fn an_fbx_carries_its_own_clips() {
    let document = document();
    let offered = m2m_io::import::inspect(RIG).expect("inspects").clips;
    let carried: Vec<_> = document.clips.iter().map(|c| c.name.clone()).collect();
    assert_eq!(offered, carried, "what the app offers is what it can play");
    assert_eq!(carried, ["mixamo.com"]);

    let clip = &document.clips[0];
    let hips = document
        .nodes
        .iter()
        .position(|n| n.name.ends_with(":Hips"));
    let hips = clip
        .channels
        .iter()
        .find(|c| Some(c.node) == hips && c.path == glb::Path::Translation)
        .expect("the hips move");
    for key in hips.values.chunks_exact(3) {
        assert!((0.3..1.3).contains(&key[1]), "hips at {key:?}");
    }
    assert!(clip.duration > 0.1);
    let written = glb::write(&document).expect("writes");
    let back = glb::read(&written).expect("reads back");
    assert_eq!(back.clips[0].channels.len(), clip.channels.len());
}

/// A curve node on `model`, with one curve per axis: `(ticks/s, values)`, and the
/// key attributes, if any. Ids count up from `id`.
fn curves(id: i64, channel: &str, keys: [(&str, &str); 3], attributes: &str) -> String {
    let mut out = format!("AnimationCurveNode: {id}, \"AnimCurveNode::{channel}\", \"\" {{\n}}\n");
    for (axis, (times, values)) in keys.iter().enumerate() {
        let ticks: Vec<String> = times
            .split(',')
            .filter(|t| !t.is_empty())
            .map(|t| ((t.parse::<f64>().unwrap() * 46_186_158_000.0) as i64).to_string())
            .collect();
        let (n, ticks, curve) = (ticks.len(), ticks.join(","), id + 1 + axis as i64);
        out += &format!(
            "AnimationCurve: {curve}, \"AnimCurve::\", \"\" {{\nKeyTime: *{n} {{\na: {ticks}\n}}\n\
             KeyValueFloat: *{n} {{\na: {values}\n}}\n{attributes}}}\n"
        );
    }
    out
}

/// Connects what [`curves`] made to a layer and a model.
fn driven(id: i64, layer: i64, model: i64, property: &str) -> Vec<(i64, i64, &str)> {
    vec![
        (id, layer, ""),
        (id, model, property),
        (id + 1, id, "d|X"),
        (id + 2, id, "d|Y"),
        (id + 3, id, "d|Z"),
    ]
}

const TAKE: &str = "AnimationStack: 100, \"AnimStack::walk\", \"\" {\n}\n\
                    AnimationLayer: 101, \"AnimLayer::Base\", \"\" {\n}\n";

/// A clip that keys the rest pose must leave every node where it rests, whatever
/// the node's chain does: pivots, mirrored scale, a parent's scale refused.
#[test]
fn a_clip_of_the_rest_pose_moves_nothing() {
    let parent = "Model: 1, \"Model::parent\", \"Null\" {\nProperties70:  {\n\
                  P: \"Lcl Scaling\", \"Lcl Scaling\", \"\", \"A\",2,2,2\n}\n}\n";
    for extra in [
        "P: \"RotationPivot\", \"Vector3D\", \"Vector\", \"\",0,50,0",
        "P: \"InheritType\", \"enum\", \"\", \"\",2",
        "P: \"PreRotation\", \"Vector3D\", \"Vector\", \"\",0,90,0",
    ] {
        for scale in ["1,1,1", "-1,-1,1", "-1,1,1"] {
            let child = format!(
                "Model: 2, \"Model::child\", \"LimbNode\" {{\nProperties70:  {{\n{extra}\n\
                 P: \"Lcl Translation\", \"Lcl Translation\", \"\", \"A\",1,2,3\n\
                 P: \"Lcl Rotation\", \"Lcl Rotation\", \"\", \"A\",30,0,0\n\
                 P: \"Lcl Scaling\", \"Lcl Scaling\", \"\", \"A\",{scale}\n}}\n}}\n"
            );
            let s: Vec<String> = scale.split(',').map(|v| format!("{v},{v}")).collect();
            let still = |x, y, z| [("0,1", x), ("0,1", y), ("0,1", z)];
            let objects = [
                parent,
                &child,
                TAKE,
                &curves(200, "T", still("1,1", "2,2", "3,3"), ""),
                &curves(300, "R", still("30,30", "0,0", "0,0"), ""),
                &curves(400, "S", still(&s[0], &s[1], &s[2]), ""),
            ]
            .concat();
            let mut connections = vec![(1, 0, ""), (2, 1, ""), (101, 100, "")];
            connections.extend(driven(200, 101, 2, "Lcl Translation"));
            connections.extend(driven(300, 101, 2, "Lcl Rotation"));
            connections.extend(driven(400, 101, 2, "Lcl Scaling"));
            let document = ascii(&objects, &connections, "");
            let channels = &document.clips[0].channels;
            assert_eq!(channels.len(), 3);
            for channel in channels {
                let rest = &document.nodes[channel.node].transform;
                let rest = match channel.path {
                    glb::Path::Translation => rest.translation.to_vec(),
                    glb::Path::Rotation => rest.rotation.to_vec(),
                    _ => rest.scale.to_vec(),
                };
                for key in channel.values.chunks_exact(rest.len()) {
                    let off = key.iter().zip(&rest).map(|(a, b)| (a - b).abs());
                    assert!(
                        off.fold(0.0, f32::max) < 1e-4,
                        "{extra}, scale {scale}: {:?} {key:?} rests at {rest:?}",
                        channel.path
                    );
                }
            }
        }
    }
}

/// What Maya 2027 says its own exported keys mean, at frames 10 to 40 of 30: an
/// eased curve and a stepped one, from a take that starts a third of a second in.
#[test]
fn eased_and_stepped_keys_play_as_maya_plays_them() {
    let bone = "Model: 1, \"Model::root\", \"LimbNode\" {\n}\n";
    let attributes = |flags: &str| {
        format!(
            "KeyAttrFlags: *1 {{\na: {flags}\n}}\nKeyAttrDataFloat: *4 {{\na: 0,0,0,0\n}}\n\
             KeyAttrRefCount: *1 {{\na: 2\n}}\n"
        )
    };
    let (from, to) = (10.0 / 30.0, 40.0 / 30.0);
    let span = format!("{from},{to}");
    let play = |flags: &str, values: &str| {
        let keys = [(&*span, values), (&*span, "0,0"), (&*span, "0,0")];
        let objects = [bone, TAKE, &curves(200, "T", keys, &attributes(flags))].concat();
        let mut connections = vec![(1, 0, ""), (101, 100, "")];
        connections.extend(driven(200, 101, 1, "Lcl Translation"));
        let document = ascii(
            &objects,
            &connections,
            "P: \"UnitScaleFactor\", \"double\", \"Number\", \"\",100",
        );
        let clip = &document.clips[0];
        assert!((clip.duration - 1.0).abs() < 1e-5, "{}", clip.duration);
        let channel = clip.channels[0].clone();
        assert_eq!(channel.times[0], 0.0);
        move |frame: f32| {
            let time = (frame - 10.0) / 30.0;
            let i = channel
                .times
                .partition_point(|&t| t <= time)
                .clamp(1, channel.times.len() - 1);
            let (a, b) = (channel.times[i - 1], channel.times[i]);
            let t = ((time - a) / (b - a)).clamp(0.0, 1.0);
            channel.values[(i - 1) * 3] * (1.0 - t) + channel.values[i * 3] * t
        }
    };
    let eased = play("1032", "0,8");
    for (frame, maya) in [
        (15.0, 0.592_59),
        (20.0, 2.074_07),
        (25.0, 4.0),
        (35.0, 7.407_41),
    ] {
        let ours = eased(frame);
        assert!(
            (ours - maya).abs() < 0.03,
            "frame {frame}: {ours}, Maya {maya}"
        );
    }
    let stepped = play("2", "0,90");
    for (frame, maya) in [(20.0, 0.0), (39.0, 0.0), (40.0, 90.0)] {
        assert!(
            (stepped(frame) - maya).abs() < 1e-3,
            "frame {frame}: {}",
            stepped(frame)
        );
    }
}

/// Channel, property, and each axis's `(times, values)`.
type CurveNode<'a> = (&'a str, &'a str, [(&'a str, &'a str); 3]);

/// One model under `parent`, with a clip of the given curve nodes on it.
fn clip_on(parent: &str, model: &str, nodes: &[CurveNode]) -> glb::Document {
    let mut objects = format!(
        "Model: 1, \"Model::parent\", \"Null\" {{\nProperties70:  {{\n{parent}\n}}\n}}\n\
         Model: 2, \"Model::child\", \"Null\" {{\nProperties70:  {{\n{model}\n}}\n}}\n{TAKE}"
    );
    let mut connections = vec![(1, 0, ""), (2, 1, ""), (101, 100, "")];
    for (i, (channel, property, keys)) in nodes.iter().enumerate() {
        let id = 200 + 10 * i as i64;
        objects += &curves(id, channel, *keys, "");
        connections.extend(driven(id, 101, 2, property));
    }
    ascii(&objects, &connections, "")
}

/// Each key of the child's `path`, or none if the clip leaves it alone.
fn keys(document: &glb::Document, path: glb::Path) -> Vec<Vec<f32>> {
    let channels = &document.clips[0].channels;
    let channel = channels.iter().find(|c| c.path == path);
    let width = path.stride().unwrap();
    channel.map_or(Vec::new(), |c| {
        c.values.chunks(width).map(<[f32]>::to_vec).collect()
    })
}

#[test]
fn an_axis_with_no_keys_rests() {
    let nodes = [(
        "S",
        "Lcl Scaling",
        [("0,1", "1,2"), ("0,1", "1,2"), ("", "")],
    )];
    let scales = keys(&clip_on("", "", &nodes), glb::Path::Scale);
    assert_eq!(scales, [[1.0, 1.0, 1.0], [2.0, 2.0, 1.0]]);
}

#[test]
fn a_part_shrinking_to_nothing_does_not_spin() {
    for (x, y) in [
        ("1,0", "1,0"),
        ("1,0", "-1,0"),
        ("-1,0", "1,0"),
        ("1,1", "-1,0"),
    ] {
        let (at_x, at_y) = (x.split(',').next().unwrap(), y.split(',').next().unwrap());
        let rest = format!(
            "P: \"Lcl Rotation\", \"Lcl Rotation\", \"\", \"A\",0,0,90\n\
             P: \"Lcl Scaling\", \"Lcl Scaling\", \"\", \"A\",{at_x},{at_y},1"
        );
        let nodes = [("S", "Lcl Scaling", [("0,1", x), ("0,1", y), ("0,1", "1,0")])];
        let document = clip_on("", &rest, &nodes);
        assert_eq!(keys(&document, glb::Path::Scale)[1][1], 0.0);
        let turns = keys(&document, glb::Path::Rotation);
        assert!(turns.is_empty(), "scaled {x} by {y}: {turns:?}");
    }
}

/// glTF forbids negative times, which a held key before the start would get.
#[test]
fn a_first_key_that_is_not_a_number_still_starts_the_clip() {
    for (channel, property) in [("T", "Lcl Translation"), ("R", "Lcl Rotation")] {
        let nodes = [(channel, property, [("0,1,2", "1e400,5,6"); 3])];
        let document = clip_on("", "", &nodes);
        assert_eq!(document.clips[0].channels[0].times[0], 0.0, "{channel}");
    }
}

/// A clip opens on the first key that shows, not on one that drives nothing.
#[test]
fn a_curve_on_nothing_does_not_delay_the_clip() {
    let bone = "Model: 1, \"Model::root\", \"LimbNode\" {\n}\n";
    let objects = [
        bone,
        TAKE,
        &curves(200, "T", [("10,12", "0,8"); 3], ""),
        &curves(300, "T", [("0,1", "0,8"); 3], ""),
    ]
    .concat();
    let mut connections = vec![(1, 0, ""), (101, 100, "")];
    connections.extend(driven(200, 101, 1, "Lcl Translation"));
    connections.extend(driven(300, 101, 999, "Lcl Translation"));
    let document = ascii(&objects, &connections, "");
    assert_eq!(document.clips[0].duration, 2.0);
}

#[test]
fn a_step_survives_ten_hours_of_timecode() {
    let times = ("36000,36000.999,36001", "0,0,90");
    let nodes = [("T", "Lcl Translation", [times; 3])];
    let document = clip_on("", "", &nodes);
    let times = &document.clips[0].channels[0].times;
    assert_eq!(times[0], 0.0);
    assert!(
        (times[1] - 0.999).abs() < 1e-5 && (times[2] - 1.0).abs() < 1e-5,
        "{times:?}"
    );
}

/// A door turns about its hinge, so the hinge stays put all the way round.
#[test]
fn a_hinge_stays_put_between_keys() {
    let hinge = "P: \"RotationPivot\", \"Vector3D\", \"Vector\", \"\",50,0,0";
    let still = ("0,1", "0,0");
    let nodes = [("R", "Lcl Rotation", [still, still, ("0,1", "0,170")])];
    let document = clip_on("", hinge, &nodes);
    let moved = keys(&document, glb::Path::Translation);
    let turned = keys(&document, glb::Path::Rotation);
    assert!(moved.len() > 10, "{} keys", moved.len());
    for (at, turn) in moved.iter().zip(&turned) {
        let hinge =
            glam::Quat::from_slice(turn) * (glam::Vec3::X * 50.0) + glam::Vec3::from_slice(at);
        assert!(hinge.distance(glam::Vec3::X * 50.0) < 1e-3, "{hinge}");
    }
}

#[test]
fn a_child_of_a_hidden_parent_keeps_its_motion() {
    let hidden = "P: \"Lcl Scaling\", \"Lcl Scaling\", \"\", \"A\",0,0,0";
    let nodes = [("T", "Lcl Translation", [("0,1", "1,2"); 3])];
    let moved = keys(&clip_on(hidden, "", &nodes), glb::Path::Translation);
    assert_eq!(moved, [[1.0; 3], [2.0; 3]]);
}

/// The offered clips are the playable ones, each under a name of its own.
#[test]
fn a_take_with_no_keys_is_neither_offered_nor_converted() {
    let bone = "Model: 1, \"Model::root\", \"LimbNode\" {\n}\n";
    let second = TAKE.replace("100", "110").replace("101", "111");
    let third = TAKE.replace("100", "120").replace("101", "121");
    let keyed = [("-1,1", "0,8"); 3];
    let objects = [
        bone,
        TAKE,
        &second,
        &third,
        &curves(200, "T", keyed, ""),
        &curves(210, "T", keyed, ""),
        &curves(220, "T", [("", ""); 3], ""),
    ]
    .concat();
    let mut connections = vec![(1, 0, ""), (101, 100, ""), (111, 110, ""), (121, 120, "")];
    for (id, layer) in [(200, 101), (210, 111), (220, 121)] {
        connections.extend(driven(id, layer, 1, "Lcl Translation"));
    }
    let document = ascii(&objects, &connections, "");
    let names: Vec<&str> = document.clips.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["walk", "walk (2)"]);
    for clip in &document.clips {
        assert_eq!(clip.channels[0].times, [0.0, 2.0], "starts at zero");
    }
}

/// A skinned mesh's node can carry the character. Baking the mesh for display must
/// leave that node, its children and their motion alone.
#[test]
fn motion_on_a_skinned_node_still_moves_its_children() {
    let mut document = document();
    let mesh = document.nodes.iter().position(|n| n.skin.is_some());
    let mesh = mesh.expect("a skinned node");
    let hips = document.clips[0].channels[0].node;
    document.nodes[hips].parent = Some(mesh);
    document.clips[0].channels[0].node = mesh;
    let before = document.nodes[mesh].transform;
    document.bake_skinned_meshes();
    assert!(
        document.nodes[mesh].skin.is_none(),
        "the carrier stays a carrier"
    );
    assert_eq!(document.nodes[mesh].transform.scale, before.scale);
    assert_eq!(document.nodes[hips].parent, Some(mesh));
    let skinned: Vec<usize> = (0..document.nodes.len())
        .filter(|&n| document.nodes[n].skin.is_some())
        .collect();
    assert!(skinned.iter().all(|&n| document.nodes[n].parent.is_none()));
    let drawn = document.primitives.iter().filter_map(|p| p.node);
    assert!(
        drawn.clone().all(|n| skinned.contains(&n)),
        "the mesh went with its skin"
    );
}

/// Four shipped characters carry a leftover quarter turn on their mesh node.
#[test]
fn a_skin_places_its_mesh_whatever_the_node_says() {
    let mut document = document();
    let node = document.nodes.iter().position(|n| n.skin.is_some());
    let node = node.expect("a skinned mesh");
    let before = document.mesh_transforms()[node];
    document.nodes[node].transform.rotation = [0.707, 0.0, 0.0, 0.707];
    assert!(document.mesh_transforms()[node].abs_diff_eq(before, 1e-5));
    assert!(!document.world_transforms()[node].abs_diff_eq(before, 1e-3));

    // Without the skin, the node is all there is.
    document.nodes[node].skin = None;
    assert_eq!(
        document.mesh_transforms()[node],
        document.world_transforms()[node]
    );
}

/// Chains as deep as a file likes, without a stack to overflow.
#[test]
fn a_very_deep_node_chain_is_resolved() {
    let link = |index: usize| glb::Node {
        name: String::new(),
        parent: index.checked_sub(1),
        transform: glb::Trs {
            translation: [1.0, 0.0, 0.0],
            rotation: [0.0, 0.0, 0.0, 1.0],
            scale: [1.0; 3],
        },
        skin: None,
    };
    let mut document = document();
    document.nodes = (0..200_000).map(link).collect();
    let end = document.world_transforms()[199_999].w_axis.x;
    assert_eq!(end, 200_000.0);
}

/// Baking flattens every skinned mesh node to identity and puts the geometry in
/// world metres — the structure three.js renders without folding the mesh up
/// with the FBX armature's scale.
#[test]
fn baking_flattens_skinned_nodes_for_display() {
    use glam::Vec3;
    let mut document = fbx_to_gltf(&scene()).expect("converts");
    // Something parented to a skinned mesh, which has to stay where it is.
    let mesh_node = document.nodes.iter().position(|n| n.skin.is_some());
    let mut prop = document.nodes[mesh_node.expect("a skinned node")].clone();
    prop.parent = mesh_node;
    prop.skin = None;
    prop.transform.translation = [1.0, 2.0, 3.0];
    let prop_index = document.nodes.len();
    document.nodes.push(prop);
    let prop_local = document.nodes[prop_index].transform;
    let prop_world = document.world_transforms()[prop_index];
    document.bake_skinned_meshes();
    let after = document.world_transforms()[prop_index];
    assert_eq!(
        document.nodes[prop_index].transform.translation, prop_local.translation,
        "its keys are relative to the parent it had"
    );
    assert!(
        after.abs_diff_eq(prop_world, 1e-5),
        "{after} != {prop_world}"
    );

    for node in &document.nodes {
        if node.skin.is_some() {
            assert_eq!(
                node.transform.scale,
                [1.0, 1.0, 1.0],
                "skinned node {:?} was not flattened",
                node.name
            );
            assert_eq!(node.transform.translation, [0.0, 0.0, 0.0]);
            assert!(
                node.parent.is_none(),
                "a skinned node must be an identity root"
            );
        }
    }

    // World-space geometry now spans a human-ish height on its own, with no node
    // scale left to apply.
    let tallest = document
        .primitives
        .iter()
        .map(|p| {
            let ys: Vec<f32> = p.positions.chunks_exact(3).map(|v| v[1]).collect();
            ys.iter().copied().fold(f32::MIN, f32::max)
                - ys.iter().copied().fold(f32::MAX, f32::min)
        })
        .fold(0.0f32, f32::max);
    assert!(
        (1.2..2.5).contains(&tallest),
        "baked character is {tallest} m tall"
    );

    // And the bind is consistent: at the bind pose each joint, times its inverse
    // bind, lands at identity (the mesh node is now identity).
    let world = document.world_transforms();
    for skin in &document.skins {
        for (slot, &joint) in skin.joints.iter().enumerate() {
            let m = world[joint] * glam::Mat4::from_cols_array(&skin.inverse_bind_matrices[slot]);
            let offset = (m * Vec3::ZERO.extend(1.0)).truncate().length();
            assert!(
                offset < 1e-3,
                "joint {slot} inverse bind is off by {offset}"
            );
        }
    }
}
