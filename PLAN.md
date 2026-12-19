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
    everything else (`P_*`, `R_*`, `M_*`) warns. Classes come from
    `[assets] class_by_dir` / `class_by_file` (`gk/src/config.rs`).
  - motion `tools/tripo_rig.py`: contract, class budget from `--print-budget`.
  - meshweights `rust/Cargo.toml`: glbkit at `86abd1e`.
- Tests: 120 (`cargo test --locked`): 114 unit + 6 `tests/budget_toml.rs`; `src/checks.rs` 49,
  `src/mesh.rs` 29, `src/budget.rs` 19, `src/bevy.rs` 10, `src/reference.rs` 7.
  CI (fmt, clippy `-D warnings`, test) is green.
- Benchmark: `bench/faults.py --check` is a gate and passes on main — 73/73 detections over
  25 fault classes on 3 clean procedural GLBs (humanoid, animal, decimated character), 0
  false alarms, median 7.8 ms. It exits 1 on any missed fault, zero-sample fault or clean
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
- **Missing:** the clean set is 3 procedural fixtures only (no real CC0 humans, creatures,
  Tripo decimations, props, levels). Pass clean GLBs on the command line to widen it.

## Where it falls short

- **gk never routes `levels/` to rfcheck.** `gk/src/config.rs`'s built-in `class_by_dir`
  maps `player`, `npcs`, `enemies`, `bosses` only, and no game's `gamekit.toml` adds
  `levels`. So level GLBs skip the `B_*`/`L_*` fail rules. Measured on HLH's 186 level GLBs
  with `--class level`: 35 files have findings — 10 `B_IMAGE_CODEC` (JPEG textures in
  level GLBs), 1 `B_EXT_REQUIRED` (meshopt+quantization), 112 `M_FLIPPED_NORMAL`.
  Mapping `levels = "level"` would surface those as failures.
- **The triangle budget is only a warning** (`P_TRIS`), so callers that want to fail on it
  read `--print-budget` themselves. The monster cap is 20k (`src/budget.rs`), while
  `tripo_rig.py` targets 93% of the class budget: one number, two places.
- **`M_*` codes are warn-level in rfcheck**, and gk only fails `D_*`/`B_*`/`L_*`. A game
  that wants hygiene to fail must run `rfcheck --strict-mesh` itself.

## Code health

The code is clean: every `unwrap`/`expect` is inside tests, and every input error exits 2.

1. Two big files: `src/checks.rs` (49 tests) and `src/budget.rs` (19) hold rules and tests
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

- **rfcheck-9. Route `levels/` through rfcheck in gk.** Add `levels = "level"` to gk's
  built-in `class_by_dir` (or HLH's `gamekit.toml`), gate-first in
  `gk/tests/validate_rfcheck_codes.rs`: a `levels/<name>/models/glb/<stem>.glb` fixture whose
  name asks for `B_`/`L_` must exit 1. Then measure HLH's level GLBs (35 files with findings
  today; 10 `B_IMAGE_CODEC`, 1 `B_EXT_REQUIRED`, 112 `M_FLIPPED_NORMAL`) and fix or record.
- **rfcheck-10. Widen the clean set.** Add real CC0 animals (skintokens' bench), a raw and a
  decimated Tripo mesh, levels and props to `bench/faults.py`'s clean set and record the
  false-alarm count.
- **rfcheck-11. Required clip set per class.** "A game needs idle/walk/run/attack_1-3";
  needs string lists in `budget.toml`, and a code for a missing required clip.

## Name

`rfcheck` means "rigforge check". Rigforge is parked, and the tool now checks every GLB a
game loads (levels, props, weapons). `glbcheck` for the folder, repo and command would say
what it does. Do it together with the gk path in `validate_assets.rs`, which is the main
caller.
