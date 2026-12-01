# rfcheck (repo rfcheck, command rfcheck)

Checks a GLB against the game’s export contract without Blender:
- the rig: `DEF-` joints, at most 4 influences, weights summing to 1,
- sound accessors,
- what Bevy's glTF loader accepts,
- LOD pairs and sockets,
- per-class budgets, as warnings.

It runs in `gk validate assets` for every game's exports, and as step 5 of motion `tools/tripo_rig.py` (contract and class budget). Its `glbkit` crate is meshweights' GLB reader (pinned by rev).

## Works today?

- Callers:
  - gk `src/validate_assets.rs:160-230`: only `D_*` codes fail; everything else becomes a warning (`:220`).
  - motion `tripo_rig.py:155`.
  - meshweights `rust/Cargo.toml:16` (glbkit at `d3262aa`).
- Tests: 76 `#[test]`: `checks.rs` 43, `budget.rs` 16, `bevy.rs` 9, glbkit 15. The repo is public, and its CI (fmt, clippy with `-D warnings`, test) was green on 2026-11-18 in 45 s.
- Benchmark: `bench/faults.py` (fault injection on CC0 rigged bodies) was added and last run on 2026-10-07. Results are gitignored, and the README records no numbers.
- The Bevy layer was verified on 2026-10-06 against Bevy 0.19.1. The games are on Bevy 0.20.0 (`<game>/bevy/Cargo.toml:10`), so the `B_*` rules are unverified for what the games load today.

## Its benchmark

- **Number:** detection rate per code on injected faults, and false alarms on clean files.
- **Rivals:** none needed. The real judge is Bevy's own loader (`glbkit/compat/bevy`).
- **Trust:** the `X_*` rules are objective by construction. The `B_*` rules were each checked against the real loader, but for 0.19.1.
- **Can it fail? No.** `faults.py` only writes a scorecard. It has no exit code for a missed fault or a false alarm (`bench/faults.py:239` records the exit but never fails), so it is a report, not a gate.
- **Missing:** the clean set is MPFB humans only. No creatures, no raw or decimated Tripo meshes, no levels, no props.

## Where it falls short

- **Bevy version:** `B_*` rules read Bevy 0.19.1's loader (`src/bevy.rs:4,20`; `glbkit/compat/bevy/Cargo.toml:11` pins `=0.19.1`).
- **gk lets Bevy-rejected files through:** a file Bevy refuses (`B_*`) or a vanishing LOD mesh (`L_*`) only warns in gk (`validate_assets.rs:220`). This item has been open in `TODO.md` since 2026-10-06.
- **No mesh-hygiene checks**, though generated meshes break there:
  - retopo cuts with 497 and 687 open edges (retopo `docs/log.md:41-45`),
  - clean copies of fur with 29 holes (meshkit `docs/log.md`, Turn 4),
  - 3-vertex specks counted as islands (retopo Round 1).
- **The triangle budget is only a warning** (`P_TRIS`), so the creature route counts triangles itself (MONSTERS.md gate). The monster cap is 20k (`src/budget.rs:148`), but the route budgets 18k (motion `tripo_rig.py:61`): two sources for one number.

## Code health

The code is clean: every `unwrap`/`expect` is inside tests, and every input error exits 2. The worst five:

1. Bevy pin stale: `src/bevy.rs:4,20`, `src/main.rs:6`, `glbkit/compat/bevy/Cargo.toml:11`, `README.md:6,50,124`, `glbkit/README.md:30`.
2. The benchmark can't fail: `bench/faults.py` (finding above). Its history folder `bench/history/` (`faults.py:256`) is not in `.gitignore` (only `bench/results/` is).
3. Stale references:
   - `README.md:23,107` point at `animforge/dcc/export_check.py`, which no longer exists.
   - `TODO.md`'s open item asks for an "Owner decision (Decisions, 2026-10-06)", but Studio Decisions are no longer used.
4. Budgets are hard-coded per class in `src/budget.rs:125-162`, not per game. The stylised game will need its own, and the game’s route already disagrees (finding above).
5. Two big files: `src/checks.rs` (1,563 lines) and `src/budget.rs` (1,213) hold rules and tests together. They are readable, so low priority.

## Other uses

- **The stylised game (toon, thick outlines):** outlines want closed shells and smooth normals, which mesh-hygiene checks would catch. Its own budgets come in a per-game TOML.
- **Phones:** KTX2 textures and lower bone counts already have codes. Other game-kit projects run it through `gk validate assets`.
- **Faces with shape keys:** the morph-count checks (`B_*`, `X_*`) are already there.

## Work items

- **rfcheck-1. Move the Bevy layer to 0.20.**
  - Why: the games load with 0.20.0, and every `B_*` rule was proven against 0.19.1.
  - What: re-read `bevy_gltf` 0.20 for extensions, codecs, primitive modes and limits. Pin `glbkit/compat/bevy` to `=0.20.0` with the game’s features.
  - Gate: `cargo run --release --example bevy_fixtures`, then the compat crate's `examples/check.rs` over the fixtures. Every fixture's rfcheck verdict must equal the 0.20 loader's. `rfcheck --json` over the game’s GLBs either changes no `B_*` finding or explains each change in `glbkit/compat/README.md`.
  - Who: Opus. Needs: none.
- **rfcheck-2. Gate-writing: make the benchmark fail.**
  - What: `bench/faults.py --check` exits 1 on any missed fault or false alarm. Add CC0 animals (skintokens' bench) and a decimated Tripo-style mesh to the clean set. Ignore `bench/history/`.
  - Gate: `python3 bench/faults.py --check` exits 0 on main, and exits 1 with one rule disabled in a scratch build.
  - Who: Opus. Needs: none.
- **rfcheck-3. Gate-writing: mesh-hygiene faults.**
  - What: injections for open edges on a closed body, non-manifold edges, degenerate triangles, inconsistent winding, and specks (islands under 0.5% of the size).
  - Gate: the new cases are listed in `faults.py` and fail under `--check` until rfcheck-4 lands.
  - Who: Opus. Needs: rfcheck-2.
- **rfcheck-4. Mesh-hygiene codes (`M_*`, warn level).**
  - Why: holes and specks reach the game today.
  - Gate: `python3 bench/faults.py --check` exits 0, and `cargo fmt --check && cargo clippy --all-targets --locked -- -D warnings && cargo test --locked` passes.
  - Who: Carbon. Needs: rfcheck-3.
- **rfcheck-5. gk fails on `B_*` and `L_*`.**
  - What: in the gk repo, not here.
  - Gate: a gk test where a `B_*` fixture makes `gk validate assets` exit non-zero.
  - Who: Carbon, after Fable OKs that `B_*`/`L_*` count as failures. Needs: rfcheck-1.
- **rfcheck-6. One budget source per game.**
  - What: each game keeps `budget.toml`, and `tripo_rig.py` reads the same file instead of its own `TRIS` table.
  - Gate: a unit test that `--budget <game>/budget.toml --class monster` warns at 18,001 triangles.
  - Who: Fable decides, Carbon builds. Needs: none.
- **rfcheck-7. Docs current.**
  - What: Bevy version (after rfcheck-1), the `animforge` references, and the Decisions item.
  - Gate: `grep -nE "0\.19|animforge|Decisions" README.md TODO.md src/*.rs glbkit/README.md glbkit/compat/README.md` prints nothing, and CI passes.
  - Who: Carbon. Needs: rfcheck-1.
- **rfcheck-8. Re-pin glbkit in meshweights after rfcheck-1.**
  - Gate: `cd meshweights/rust && cargo test --release` green on the new rev.
  - Who: Carbon. Needs: rfcheck-1.

## Name

`rfcheck` means "rigforge check". Rigforge is parked, and the tool now checks every GLB a game loads (levels, props, weapons). `glbcheck` for the folder, repo and command would say what it does. Do it together with the gk path in `validate_assets.rs`, which is the main caller.
