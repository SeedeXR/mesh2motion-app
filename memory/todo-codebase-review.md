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
- [ ] B1 Rigged import: joints not parents-first (Mixamo FBX fails), only `skins[0]` read.
- [ ] B2 Structural/duplicate mapping resolved by HashMap order (nondeterministic).
- [ ] B3 Pelvis translation applied in the wrong frame on imported rigs.
- [ ] B4 A-pose arms over-rotate; `orient` has no effect on deformation.
- [ ] B5 Mirror: only `_l/_r` names, and translation never mirrored.
- [ ] B6 Arm-Space rotates about the wrong axis; only `upperarm_l/r`.
- [ ] B7 GLB export: one set of inverse binds for nodes with different transforms.
- [ ] B8 Re-rig keeps old clips and `JOINTS_1/WEIGHTS_1`.
- [ ] B9 Unskinned parts of a rigged model get zero weights.

## C. Fit, automap, core
- [ ] C1 Giraffe and crow can never auto-fit (one-bone spine).
- [ ] C2 Mixamo namespace variants and finger-less rigs miss the name table.
- [ ] C3 Swinging a limb leaves its descendants behind.
- [ ] C4 Marker scale explodes with little height spread.
- [ ] C5 Geodesic fields solved for bones that cannot hold weight (benchmark it).
- [ ] C6 Non-finite / far-away joint hangs `seed_nodes`.
- [ ] C7 Dead code: ground_bone, ankle_height, symmetry_error, match_chains.

## D. MCP, bridge, Blender tools
- [ ] D1 `compare_to_reference`: `-vsync` gone from ffmpeg, wrong sampling.
- [ ] D2 `render_views` orbit axis; animation camera behind the model.
- [ ] D3 `render_animation` fps ignores the frame step.
- [ ] D4 Temp folders left behind on failure.
- [ ] D5 Add-on: idle client blocks, dead thread shown running, render settings, token.

## E. m2m-io
- [ ] E1 `accessor_is`: unbounded sparse count, short stride panics.
- [ ] E2 `world_transforms` recursion overflows the stack on a deep chain.
- [ ] E3 FBX rotation subdivision has no total cap.
- [ ] E4 Duplicate connections / shared geometry multiply output without a budget.
- [ ] E5 A NurbsCurve geometry fails the whole FBX import.
- [ ] E6 First texture used as base colour whatever its slot.
- [ ] E7 `UpAxis` ignored: Z-up FBX lies down.
- [ ] E8 Integer `UnitScaleFactor` ignored in ASCII FBX.
- [ ] E9 Weld smears UV seams.
- [ ] E10 FBX key flag 24840 is cubic, not linear (24836).
- [ ] E11 Zero-scale node writes NaN rotation; FBX floats unsanitised.
- [ ] E12 Geometric rotation order.
- [ ] E13 FBX materials: per-polygon materials, base64 images, wrong mime.
- [ ] E14 FBX saved off bind pose is bound to that pose.
- [ ] E15 `bake_skinned_meshes` breaks children; `inspect` builds every track;
      CUBICSPLINE read as LINEAR.

## F. Dependencies
- [ ] F1 `npm audit`: 7 advisories (vite / vitest / tinypool / source-map-js), dev only.
