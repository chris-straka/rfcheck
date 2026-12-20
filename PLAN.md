# rfcheck (repo rfcheck, command rfcheck)

Checks a GLB against the game's export contract without Blender:
- the rig: `DEF-` joints, at most 4 influences, weights summing to 1,
- sound accessors,
- what Bevy's glTF loader accepts,
- LOD pairs and sockets,
- mesh hygiene (`M_*`: open edges, holes, specks, slivers, folds, UV shred, spikes),
- per-class budgets, as warnings.

It runs in `gk validate assets` for every game's exports, and as step 5 of motion
`tools/tripo_rig.py` (contract and class budget). Its `glbkit` crate is meshweights'
GLB reader (pinned by rev, `86abd1e`).

## Works today?

- Callers:
  - gk `src/validate_assets.rs` (`rfcheck_exports`): `D_*`, `B_*` and `L_*` fail;
    everything else (`P_*`, `R_*`, `M_*`) warns. `--strict-mesh` or
    `[assets] strict_mesh = true` in `gamekit.toml` passes `--strict-mesh` to rfcheck,
    so `M_*` mesh-hygiene findings fail. Classes come from
    `[assets] class_by_dir` / `class_by_file` (`gk/src/config.rs`).
  - motion `tools/tripo_rig.py`: contract, class budget from `--print-budget`.
  - meshweights `rust/Cargo.toml`: glbkit at `86abd1e`.
- Tests: 125 (`cargo test --locked`): 118 unit + 7 `tests/budget_toml.rs`; `src/checks.rs` 50,
  `src/mesh.rs` 29, `src/budget.rs` 22, `src/bevy.rs` 10, `src/reference.rs` 7.
  CI (fmt, clippy `-D warnings`, test) is green.
- Benchmark: `bench/faults.py --check` is a gate and passes on main — 73/73 detections over
  25 fault classes on 3 clean procedural GLBs (humanoid, animal, decimated character), 0
  false alarms, median ~11 ms; with `--corpus` (20 real files: CC0 animals, raw and
  decimated Tripo, levels, props) 25/25 classes 100%, 0 false alarms, median 15 ms, 19/20
  corpus files baseline-masked. It exits 1 on any missed fault, zero-sample fault or clean
  false alarm (checked by disabling `M_SPECK`: 0/3, exit 1).
- The Bevy layer is on Bevy 0.20.0 (rfcheck-1) and proven against the real loader:
  `bash gates/rfcheck-1/gate.sh` prints GATE PASS, 19/19 fixtures agree with
  `glbkit/compat/bevy` (bevy 0.20.0 with the games' features). The compat lockfile had
  drifted to the 0.20.1 patch crates; it now resolves the same set the games lock
  (`bevy_*` 0.20.0, `wgpu`/`naga` 30.0.1).

## Its benchmark

- **Number:** detection rate per code on injected faults, and false alarms on clean files.
- **Rivals:** none needed. The real judge is Bevy's own loader (`glbkit/compat/bevy`).
- **Trust:** the `X_*` rules are objective by construction. Each `B_*` rule is checked
  against the real 0.20.0 loader via the 19 fixtures in `gates/rfcheck-1/gate.sh`.
- **Can it fail? Yes.** `faults.py --check` exits 1 on a missed fault or false alarm.
- **Clean set:** 3 procedural fixtures by default, plus real GLBs from `--corpus DIR`
  (or `$RFCHECK_CORPUS`): 20 files (CC0 animals, raw and decimated Tripo, levels, props)
  were measured with 19/20 carrying baseline-masked findings and 25/25 fault classes
  detected, 0 false alarms, median 15 ms. Corpus files stay outside the repo.

## Where it falls short

- **Level routing in gk is done, but the findings it surfaces are not.** gk (`_tools`
  `ee62a203`) now maps `levels = "level"` in its built-in `class_by_dir`, so level GLBs
  reach rfcheck with the `B_*`/`L_*` fail rules. On one game that surfaced 11 findings in
  level GLBs (10 `B_IMAGE_CODEC` JPEG textures, 1 `B_EXT_REQUIRED` meshopt). Triaged
  against that game's real build: none is a feature/MIME/extension false positive. Its
  Bevy 0.20 enables `png`/`hdr`/`ktx2` only (no `jpeg`; a direct `image` crate dependency
  with `jpeg` does not turn on `bevy_image/jpeg`), its glTF crate enables neither
  `EXT_meshopt_compression` nor `KHR_mesh_quantization`, all 10 images are real JPEGs
  (mime or extension and bytes agree), and the required extensions are actually used.
  Split: 6 JPEG findings are configuration mismatch — source exports whose external
  JPEG textures the game's packer rewrites to PNG before shipping; the shipped copies
  have no `B_*`. The other 4 JPEGs plus the meshopt requirement are on unshipped,
  unreferenced source exports with embedded images; the packer only rewrites GLBs with
  external image URIs, so it would copy those images verbatim if shipped. Real failures
  only if something loads them. Next fix in that game (not rfcheck): delete those
  unused exports or make the packer externalise embedded images. gk has no codec
  forwarding, but its default codec set matches this game's build.
- **The triangle budget is only a warning** (`P_TRIS`), so callers that want to fail on it
  read `--print-budget` themselves. rfcheck is the one place the numbers live:
  `--print-budget` prints `max_tris_per_mesh` (the class cap) and `clean_tris_per_mesh`
  (93% of it, the clean step's target, floored, one share constant in `src/budget.rs`).
  motion's `tripo_rig.py` and `creature_gates.py` both read the printed number, with a
  fallback only when rfcheck is missing.
- **`M_*` codes are warn-level in rfcheck by default**, and gk fails `D_*`/`B_*`/`L_*`.
  gk can now opt in: `gk validate assets --strict-mesh` or `[assets] strict_mesh = true`
  in `gamekit.toml` runs rfcheck with `--strict-mesh`, so `M_*` findings fail while
  `P_*`/`R_*` stay warnings. Measured on one game: 25 -> 4,678 failures (4,653 `M_*`),
  5,455 -> 802 warnings.

## Code health

The code is clean: every `unwrap`/`expect` is inside tests, and every input error exits 2.

1. Two big files: `src/checks.rs` (50 tests) and `src/budget.rs` (21) hold rules and tests
   together. Readable, low priority.
2. `src/mesh.rs` is ~2,600 lines with the hygiene builder, UV stats and all their tests.
3. `glbkit/compat/bevy` is a standalone crate with a committed `Cargo.lock`; keep it in
   step with the games' `Cargo.lock` when Bevy bumps (this drifted once already).

## Other uses

- **The stylised game (toon, thick outlines):** outlines want closed shells and smooth
  normals, which `M_*` hygiene checks catch. Its own budgets come in a per-game TOML.
- **Phones:** KTX2 textures and lower bone counts already have codes.
- **Faces with shape keys:** the morph-count checks (`B_*`, `X_*`) are already there.

## Work items

Done (verified on main):

- **rfcheck-1** Bevy layer on 0.20.0 — `86abd1e`; gate `gates/rfcheck-1/gate.sh` PASS 19/19.
- **rfcheck-2/3** `bench/faults.py --check` is a gate with mesh-hygiene + character faults —
  `5ccb1be`; 73/73, 0 false alarms, exits 1 on a disabled rule.
- **rfcheck-4** `M_*` codes (`M_OPEN_EDGE`, `M_NON_MANIFOLD`, `M_DEGENERATE_TRI`,
  `M_INCONSISTENT_WINDING`, `M_SPECK`, `M_SLIVER`, `M_FOLD`, `M_NECK_CRACK`, `M_UV_SHRED`,
  `M_SILHOUETTE_DRIFT`, plus `M_FLIPPED_NORMAL` and `M_SPIKE`) — `d3f8a94`, `02b9f4a`,
  `a34b140`.
- **rfcheck-5** gk fails on `B_*` and `L_*` — `_tools` `e0718d7f`
  (`gk/tests/validate_rfcheck_codes.rs` 3/3 passing).
- **rfcheck-6** per-game `budget.toml` v1 schema + ancestor discovery — `db68822`.
- **rfcheck-7** docs current — `764e166`.
- **rfcheck-8** meshweights re-pinned to `86abd1e` — meshweights `5f98413`.

Open:

- **rfcheck-9. Route `levels/` through rfcheck in gk.** DONE in `_tools` `ee62a203`:
  `levels = "level"` added to gk's built-in `class_by_dir`, gate test
  `a_level_export_is_checked_as_class_level`; a game's `validate assets` 14 -> 25 failures
  (11 new level findings). The 11 were triaged: no rfcheck defect; see "Where it falls
  short" for the source-vs-packed split and the next fix in that game.
- **rfcheck-10. Widen the clean set.** DONE: `bench/faults.py --corpus DIR` (or
  `$RFCHECK_CORPUS`) adds real GLBs (`<DIR>/<class>/<name>.glb` or flat) with baseline
  masking (a real file's own findings are recorded and a fault whose code it already
  reports is skipped), and three injection bugs the real files exposed are fixed
  (`f_cycle` now walks from scene roots, `f_inside_out_shell` skips open meshes,
  `f_nicked_chin` shifts inward instead of scaling, `f_uv_shred` shreds every vertex and
  skips collapsed UVs). Real corpus (20 files: 12 CC0 animals, 2 raw + 1 decimated Tripo,
  3 levels, 2 props; 19/20 carry baseline findings) + 3 synthetic: 25/25 fault classes
  100%, 0 false alarms, median 15 ms on f. Corpus files stay outside the repo
  (`/data/f/rfcheck-corpus`).
- **rfcheck-11. Required clip set per class.** DONE: `required_clips = ["idle", ...]`
  (TOML list or JSON array, top-level or `[class.X]`, same fallback as the numeric
  keys; trailing `#` comments handled, a `#` inside a quoted name kept) warns
  `P_CLIP_MISSING` naming the absent clips in list order (warn-level, exit 0; empty
  means no check; `--print-budget` JSON unchanged). Verified on real exports: a
  32-clip hero passes, a 0-clip npc warns. Tests: 124 (117 unit + 7 integration).

## Name

`rfcheck` means "rigforge check". Rigforge is parked, and the tool now checks every GLB a
game loads (levels, props, weapons). `glbcheck` for the folder, repo and command would say
what it does. Do it together with the gk path in `validate_assets.rs`, which is the main
caller.
