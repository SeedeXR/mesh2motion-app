# TODO: whole-codebase review (2026-12-22)

Branch `fix/codebase-review`. Loop: fix -> test that failed before -> gates -> tick.
Before pushing: `/code-review`, then `/ponytail:ponytail-review` (instruction.md §4).
Baseline before any change: fmt, clippy, `cargo test --workspace`, tsc, vitest, e2e all green.

## A. Frontend (`app/src`)
- [x] A1 Rig overlay and marker clicks ignored the lift `show()` gives the mesh, so
      both were off by the mesh's lowest Y (shark 0.72, giraffe 4.3).
- [x] A2 Alt+left (orbit) and dragging the model gizmo also dropped a marker.
- [x] A3 Failed fit / bind / export / preview were silent. Now an inspector alert.
- [x] A4 A solve finishing after "Start over" or a new import wrote into the new model.
- [x] A5 Own-clips mode was sticky: retarget or re-rig still listed the model's clips.
- [x] A6 Playing a clip destroyed the joint handles for good; clips, overlays and armed
      marker clicks kept running on other steps.
- [x] A7 Undo to "no rig" left the rig drawn; undo kept the wrong creature's clip list.
- [x] A8 Clip search could only narrow: clearing it after a redraw did not bring clips back.
      It also never hid anything: `.clip-item { display: flex }` beat `hidden`.
- [x] A9 Backend probe on every redraw opened a WebGL context each time without WebGPU.
- [x] A10 Textures leaked on every clip played.
- [x] A11 Escaping left quotes, so a clip name could break out of an attribute.
- [x] A12 Focus and scroll lost on every redraw; Cmd+Z in search undid the rig; arrow
      keys in a slider/select nudged the selected joint.
- [x] A13 Failed import discarded the model already loaded.

## B. Pipeline and retarget
- [x] B1 Rigged import: joints not parents-first (Mixamo FBX fails), only `skins[0]` read.
- [x] B2 Structural/duplicate mapping resolved by HashMap order (nondeterministic).
- [x] B3 Pelvis translation applied in the wrong frame on imported rigs.
- [x] B4 A-pose arms over-rotate; `orient` has no effect on deformation.
- [x] B5 Mirror: only `_l/_r` names, and translation never mirrored.
- [x] B6 Arm-Space rotates about the wrong axis; only `upperarm_l/r`.
- [x] B7 GLB export: one set of inverse binds for nodes with different transforms.
- [x] B8 Re-rig keeps old clips and `JOINTS_1/WEIGHTS_1`.
- [x] B9 Unskinned parts of a rigged model get zero weights.

## C. Fit, automap, core
- [x] C1 Giraffe and crow can never auto-fit (one-bone spine).
- [x] C2 Mixamo namespace variants and finger-less rigs miss the name table.
- [x] C3 Swinging a limb leaves its descendants behind.
- [x] C4 Marker scale explodes with little height spread.
- [x] C5 Geodesic fields solved for bones that cannot hold weight (benchmark it).
- [x] C6 Non-finite / far-away joint hangs `seed_nodes`.
- [x] C7 Dead code: ground_bone, ankle_height, symmetry_error, match_chains.

## D. MCP, bridge, Blender tools
- [x] D1 `compare_to_reference`: `-vsync` gone from ffmpeg, wrong sampling.
- [x] D2 `render_views` orbit axis; animation camera behind the model.
- [x] D3 `render_animation` fps ignores the frame step.
- [x] D4 Temp folders left behind on failure.
- [x] D5 Add-on: idle client blocks, dead thread shown running, render settings, token.

## E. m2m-io
- [x] E1 `accessor_is`: unbounded sparse count, short stride panics.
- [x] E2 `world_transforms` recursion overflows the stack on a deep chain.
- [x] E3 FBX rotation subdivision has no total cap.
- [x] E4 Duplicate connections / shared geometry multiply output without a budget.
- [x] E5 A NurbsCurve geometry fails the whole FBX import.
- [x] E6 First texture used as base colour whatever its slot.
- [x] E7 `UpAxis` ignored: Z-up FBX lies down.
- [x] E8 Integer `UnitScaleFactor` ignored in ASCII FBX.
- [x] E9 Weld smears UV seams.
- [x] E10 FBX key flag 24840 is cubic, not linear (24836).
- [x] E11 Zero-scale node writes NaN rotation; FBX floats unsanitised.
- [x] E12 Geometric rotation order.
- [x] E13 FBX materials: per-polygon materials, base64 images, wrong mime.
- [x] E14 FBX saved off bind pose is bound to that pose.
- [x] E15 `bake_skinned_meshes` breaks children; `inspect` builds every track;
      CUBICSPLINE read as LINEAR.

## F. Dependencies
- [x] F1 `npm audit`: 7 advisories (vite / vitest / tinypool / source-map-js), dev only.

## G. Found while fixing the above
- [x] G1 Rotation of nodes above a library's root was dropped; turn clips lost their turn.
- [x] G2 Missing keys took the nearest key instead of blending.
- [x] G3 Hyena library mapped by structure although its names match.
- [x] G4 Wrists were fitted to fingertips.
- [x] G5 Root travel lost on rigs rooted at their hips (Roll_RM: 3.08 body heights -> 0.06).
- [x] G6 Skinned meshes were placed by their node, not their skin (crow, fish, giraffe,
      elephant characters lay on their side beside their skeletons).
- [x] G7 Two geometries on one FBX model shared a skin (fuzzing).
- [x] G8 `pose_retarget.rs` measured bones without node scale.
- [x] G9 `visual_regression.rs` expected the shark's two meshes as one; failing on main too.

## H. Found by `/code-review` before pushing
- [x] H1 A model still loading when the step changed never appeared.
- [x] H2 FBX moved as a whole after skinning had the move applied to its mesh twice.
- [x] H3 A cluster with no `TransformLink` tore its vertices off.
- [x] H4 FBX -> GLB export failed on a part scaled to zero, and lost shear.
- [x] H5 Root travel was cut off at the last pelvis key.
- [x] H6 Reference videos without a header duration (browser recordings) were refused.
- [x] H7 A material used in two slots shifted every later slot.
- [x] H8 A slow model drew its bones over the fitted rig; posed FBX lost its node's scale;
      reference and rendered frames were taken at different moments.
- [x] H9 "Animate its own clips" was offered for FBX, whose clips were never converted.
- [x] H10 CI: GitHub retired `macos-14`, so Rust test, lint and bundle had been cancelled
      on every run, nightly ones included. Now `macos-latest`.
- [x] H11 FBX clips: keys go through the rest pose's own transform chain (pivots, mirrored
      scale, inherit type); stepped and eased keys match Maya 2027; takes start at zero,
      with unique names; layers and facial shapes that are not carried are announced.
- [x] H12 FBX clips: an empty curve rests, a vanishing part doesn't spin, late timecodes keep
      their steps, hinges stay put, children of hidden parents move, added keys are capped.
- Not a bug: an attribute with neither view nor sparse data; `gltf` rejects the file.

## Decided against
- `inspect` building every track: 10-40 ms on real files, not worth a second path (E15).
- FBX `DiffuseColor` sRGB -> linear (E13): readers disagree, no reference file to settle it.

## Follow-ups, not done
- The app bundle is 154 MB, 145 MB of it assets. CI measures it with LFS pointers, so its
  64 MB gate passes without seeing them.
- Base64 textures in ASCII FBX (E13): no sample file to test against.
- FBX export writes only the first of several materials.
- "Retarget our clips" always offers the human library, also for a quadruped.
- Playwright in CI: the specs load LFS characters, so every run would spend LFS bandwidth.
- `live_mcp.rs` needs an open Blender with the add-on running; not run here.
