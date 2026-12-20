// SPDX-License-Identifier: MIT
//! v4: mobile perf-budget checks (P_* layer). v5 adds per-class
//! budgets (--class), a bone budget, and asset-convention warnings
//! (normal maps, piece skinning, weapon shape).
//!
//! Advisory only: over-budget assets WARN, never fail. Correctness
//! (R_*/W_*/X_*) stays FAIL-level; budgets answer "will this hurt on
//! a phone", not "is this broken". Like X_*, this layer only reports
//! what it can prove: a mesh warns only when its known counts already
//! exceed the budget (unknown prims can only add), and anything
//! unreadable (dangling refs, foreign image codecs, external URIs) is
//! skipped silently.

use crate::util::{acc_count, arr, as_idx, as_usize, join_names, mesh_tag};
use crate::weights::SkinStats;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Canonical per-game budget filename discovered from game roots and
/// directories passed to `--budget`.
pub const GAME_BUDGET_FILE: &str = "budget.toml";
/// Supported per-game `budget.toml` schema version (`schema = 1`).
pub const BUDGET_SCHEMA_VERSION: u64 = 1;

/// Single character draw call on a 2024 flagship: engines ship
/// mobile heroes at 50-100k tris (Unity URP / UE5 mobile guidance).
pub const D_MAX_TRIS_PER_MESH: usize = 100_000;
/// Order of the 16-bit index ceiling: past 65,535 verts a mesh cannot
/// draw in one UINT16-indexed call, so engines split prims or widen
/// to 32-bit indices — both cost on tile-based mobile GPUs.
pub const D_MAX_VERTS_PER_MESH: usize = 65_535;
/// Largest single texture on a mobile hero: a 4k RGBA costs 16 MB
/// even ASTC-compressed (8bpp); 2k is standard phone practice.
pub const D_MAX_TEXTURE_DIM: u32 = 2048;
/// Same as the rig contract: 4-bone skinning is the mobile GPU
/// standard (Adreno/Xclipse/Mali handle it natively). Tighten via
/// --budget for low-end targets.
pub const D_MAX_INFLUENCES: usize = 4;
/// Loose generic ceiling: Bevy's `MAX_JOINTS` (256 matrices x 64 B =
/// 16 KB, the guaranteed UBO size) — past this a skin's palette cannot
/// upload on the uniform-buffer path. Per-class mobile budgets sit well below (see
/// `Budget::mobile_for`).
pub const D_MAX_BONES: usize = 256;

pub const BUDGET_KEYS: &str = "max_tris_per_mesh, max_verts_per_mesh, \
     max_texture_dim, max_influences, max_bones, required_clips";

/// The clean step's triangle target as a share of `max_tris_per_mesh`:
/// seams split vertices on export and the cap is per mesh, so the
/// pre-rig clean cut aims a little under the cap. This is the one place
/// the share is set; `--print-budget` prints `clean_tris_per_mesh`.
pub const CLEAN_TRIS_SHARE: usize = 93;
pub const CLEAN_TRIS_PCT: usize = 100;

/// `clean_tris_per_mesh` for a class cap: `share * cap / 100`, floor.
pub fn clean_tris_for(cap: usize) -> usize {
    ((cap as u128) * (CLEAN_TRIS_SHARE as u128) / (CLEAN_TRIS_PCT as u128)) as usize
}

/// Asset class for per-class budgets (`--class`). Heroes are the
/// player cast, NPCs background humanoids, monsters creatures and
/// bosses, props static kit pieces, weapons hand-held props.
#[derive(Copy, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AssetClass {
    Hero,
    Npc,
    Monster,
    Prop,
    Weapon,
    Level,
}

pub const CLASS_NAMES: &str = "hero, npc, monster, prop, weapon, level";

pub fn parse_class(name: &str) -> Option<AssetClass> {
    match name {
        "hero" => Some(AssetClass::Hero),
        "npc" => Some(AssetClass::Npc),
        "monster" => Some(AssetClass::Monster),
        "prop" => Some(AssetClass::Prop),
        "weapon" => Some(AssetClass::Weapon),
        "level" => Some(AssetClass::Level),
        _ => None,
    }
}

impl AssetClass {
    pub fn name(self) -> &'static str {
        match self {
            AssetClass::Hero => "hero",
            AssetClass::Npc => "npc",
            AssetClass::Monster => "monster",
            AssetClass::Prop => "prop",
            AssetClass::Weapon => "weapon",
            AssetClass::Level => "level",
        }
    }

    /// Characters ship baked normal maps; props and weapons need not.
    pub fn is_character(self) -> bool {
        matches!(
            self,
            AssetClass::Hero | AssetClass::Npc | AssetClass::Monster
        )
    }

    /// Props, weapons, and levels are legitimately unrigged; characters
    /// must carry a skeleton (the rig contract's R_NO_SKIN).
    pub fn needs_skeleton(self) -> bool {
        !matches!(
            self,
            AssetClass::Prop | AssetClass::Weapon | AssetClass::Level
        )
    }
}

/// Perf budget: every field is a "warn above this" ceiling, plus the optional
/// `required_clips` list (animations a classed export must carry by name; empty
/// means no clip check, so files with no budget keep their exact output).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Budget {
    pub max_tris_per_mesh: usize,
    pub max_verts_per_mesh: usize,
    pub max_texture_dim: u32,
    pub max_influences: usize,
    pub max_bones: usize,
    pub required_clips: Vec<String>,
}

impl Default for Budget {
    /// 2024-flagship mobile budget (Samsung Galaxy S24 class floor).
    fn default() -> Self {
        Budget {
            max_tris_per_mesh: D_MAX_TRIS_PER_MESH,
            max_verts_per_mesh: D_MAX_VERTS_PER_MESH,
            max_texture_dim: D_MAX_TEXTURE_DIM,
            max_influences: D_MAX_INFLUENCES,
            max_bones: D_MAX_BONES,
            required_clips: Vec::new(),
        }
    }
}

impl Budget {
    /// Mobile-profile budget for one asset class, sized for
    /// phone-class GPUs: a mid-poly stylized hero is 5k-15k tris with
    /// 512-1024 px textures. Heroes allow the full 160-bone rigforge rig;
    /// NPCs get rigforge's MOBILE profile (65 deform bones: no face,
    /// no twists); monsters
    /// may exceed heroes (one large boss draw, not a crowd); props
    /// and weapons are small static draws.
    pub fn mobile_for(class: AssetClass) -> Self {
        match class {
            // 25,000 triangles (15,000 before), set 2026-11-19 by the
            // orchestrating session (FABLE) for HLH's hero: one body, always
            // on screen, on a Mac-first game; his face at talk distance is
            // what the owner judged, and the 11-11 cut that met 15,000 is what
            // ruined it. The head and hair are never thinned to meet it. The
            // vertex limit follows the triangles (two thirds, as before).
            // The route reads this (`rfcheck --print-budget --class hero`),
            // never a copy.
            AssetClass::Hero => Budget {
                max_tris_per_mesh: 25_000,
                max_verts_per_mesh: 16_667,
                max_texture_dim: 1024,
                max_influences: 4,
                max_bones: 160,
                required_clips: Vec::new(),
            },
            AssetClass::Npc => Budget {
                max_tris_per_mesh: 8_000,
                max_verts_per_mesh: 6_000,
                max_texture_dim: 512,
                max_influences: 4,
                max_bones: 65,
                required_clips: Vec::new(),
            },
            AssetClass::Monster => Budget {
                max_tris_per_mesh: 20_000,
                max_verts_per_mesh: 12_000,
                max_texture_dim: 1024,
                max_influences: 4,
                max_bones: 128,
                required_clips: Vec::new(),
            },
            AssetClass::Prop => Budget {
                max_tris_per_mesh: 2_000,
                max_verts_per_mesh: 1_500,
                max_texture_dim: 512,
                max_influences: 4,
                max_bones: 64,
                required_clips: Vec::new(),
            },
            AssetClass::Weapon => Budget {
                max_tris_per_mesh: 2_000,
                max_verts_per_mesh: 1_500,
                max_texture_dim: 512,
                max_influences: 4,
                max_bones: 16,
                required_clips: Vec::new(),
            },
            // Levels are many meshes: the per-mesh flagship ceilings
            // (one draw each), not a prop's.
            AssetClass::Level => Budget::default(),
        }
    }

    fn set(&mut self, key: &str, n: u64) -> Result<(), String> {
        match key {
            "max_tris_per_mesh" => {
                self.max_tris_per_mesh =
                    usize::try_from(n).map_err(|_| format!("budget key '{key}': {n} overflows"))?;
            }
            "max_verts_per_mesh" => {
                self.max_verts_per_mesh =
                    usize::try_from(n).map_err(|_| format!("budget key '{key}': {n} overflows"))?;
            }
            "max_texture_dim" => {
                self.max_texture_dim = u32::try_from(n)
                    .map_err(|_| format!("budget key '{key}': {n} overflows u32"))?;
            }
            "max_influences" => {
                self.max_influences =
                    usize::try_from(n).map_err(|_| format!("budget key '{key}': {n} overflows"))?;
            }
            "max_bones" => {
                self.max_bones =
                    usize::try_from(n).map_err(|_| format!("budget key '{key}': {n} overflows"))?;
            }
            _ => {
                return Err(format!(
                    "unknown budget key '{key}' (expected {BUDGET_KEYS})"
                ))
            }
        }
        Ok(())
    }
}

/// One budget file: top-level (generic) overrides plus per-class
/// `[class.X]` overrides. A class resolves each key from its section
/// first, then the file top level, then its mobile-profile default —
/// so an old flat file keeps meaning "every asset", and a section
/// only narrows its own class.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetSet {
    pub generic: Budget,
    hero: Budget,
    npc: Budget,
    monster: Budget,
    prop: Budget,
    weapon: Budget,
    level: Budget,
}

impl BudgetSet {
    pub fn mobile() -> Self {
        BudgetSet {
            generic: Budget::default(),
            hero: Budget::mobile_for(AssetClass::Hero),
            npc: Budget::mobile_for(AssetClass::Npc),
            monster: Budget::mobile_for(AssetClass::Monster),
            prop: Budget::mobile_for(AssetClass::Prop),
            weapon: Budget::mobile_for(AssetClass::Weapon),
            level: Budget::mobile_for(AssetClass::Level),
        }
    }

    pub fn for_class(&self, class: Option<AssetClass>) -> &Budget {
        match class {
            None => &self.generic,
            Some(AssetClass::Hero) => &self.hero,
            Some(AssetClass::Npc) => &self.npc,
            Some(AssetClass::Monster) => &self.monster,
            Some(AssetClass::Prop) => &self.prop,
            Some(AssetClass::Weapon) => &self.weapon,
            Some(AssetClass::Level) => &self.level,
        }
    }

    fn class_mut(&mut self, class: AssetClass) -> &mut Budget {
        match class {
            AssetClass::Hero => &mut self.hero,
            AssetClass::Npc => &mut self.npc,
            AssetClass::Monster => &mut self.monster,
            AssetClass::Prop => &mut self.prop,
            AssetClass::Weapon => &mut self.weapon,
            AssetClass::Level => &mut self.level,
        }
    }
}

/// Raw overrides from one budget file: top-level (generic) keys
/// plus per-class section keys, applied by `build` in increasing
/// specificity (mobile default < top level < class section).
struct FileBudget {
    top: Vec<(String, u64)>,
    sections: Vec<(AssetClass, String, u64)>,
    top_clips: Vec<Vec<String>>,
    section_clips: Vec<(AssetClass, Vec<String>)>,
}

impl FileBudget {
    fn build(self) -> Result<BudgetSet, String> {
        let mut set = BudgetSet::mobile();
        for (k, n) in &self.top {
            set.generic.set(k, *n)?;
        }
        // Top-level keys are the fallback for every class...
        for c in [
            AssetClass::Hero,
            AssetClass::Npc,
            AssetClass::Monster,
            AssetClass::Prop,
            AssetClass::Weapon,
            AssetClass::Level,
        ] {
            for (k, n) in &self.top {
                set.class_mut(c).set(k, *n)?;
            }
        }
        // ...and a class section narrows only its own class.
        for (c, k, n) in &self.sections {
            set.class_mut(*c).set(k, *n)?;
        }
        // Required clips follow the same fallback: every listed top-level
        // list applies to all classes, then a class section replaces it.
        for clips in &self.top_clips {
            set.generic.required_clips = clips.clone();
            for c in [
                AssetClass::Hero,
                AssetClass::Npc,
                AssetClass::Monster,
                AssetClass::Prop,
                AssetClass::Weapon,
                AssetClass::Level,
            ] {
                set.class_mut(c).required_clips = clips.clone();
            }
        }
        for (c, clips) in &self.section_clips {
            set.class_mut(*c).required_clips = clips.clone();
        }
        Ok(set)
    }
}

/// A `required_clips` value: a JSON array (or TOML list) of non-empty clip names.
fn parse_clip_list(v: &Value) -> Result<Vec<String>, String> {
    let arr = v
        .as_array()
        .ok_or_else(|| "expected a list of clip names".to_string())?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| "clip names must be strings".to_string())?;
        let s = s.trim();
        if s.is_empty() {
            return Err("clip name is empty".to_string());
        }
        out.push(s.to_string());
    }
    Ok(out)
}

/// Strip a `#` comment that is not inside a double-quoted string, so a
/// `required_clips` list can carry a trailing comment like any other key.
fn strip_comment(line: &str) -> &str {
    let mut in_str = false;
    let mut esc = false;
    for (i, ch) in line.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        match ch {
            '\\' if in_str => esc = true,
            '"' => in_str = !in_str,
            '#' if !in_str => return &line[..i],
            _ => {}
        }
    }
    line
}

/// Parse a TOML-subset `required_clips = ["idle", "walk"]` list value.
fn parse_toml_clip_list(val: &str) -> Result<Vec<String>, String> {
    let v: Value = serde_json::from_str(val)
        .map_err(|_| "required_clips must be a list of quoted clip names".to_string())?;
    parse_clip_list(&v)
}

fn parse_json_budget(text: &str) -> Result<FileBudget, String> {
    let v: Value =
        serde_json::from_str(text).map_err(|e| format!("budget JSON does not parse: {e}"))?;
    let obj = v
        .as_object()
        .ok_or_else(|| "budget JSON must be an object".to_string())?;
    let mut fb = FileBudget {
        top: Vec::new(),
        sections: Vec::new(),
        top_clips: Vec::new(),
        section_clips: Vec::new(),
    };
    for (k, v) in obj {
        if k == "schema" {
            let n = v.as_u64().ok_or_else(|| {
                format!("budget key 'schema': expected integer {BUDGET_SCHEMA_VERSION}")
            })?;
            if n != BUDGET_SCHEMA_VERSION {
                return Err(format!(
                    "unsupported budget schema version {n} (expected {BUDGET_SCHEMA_VERSION})"
                ));
            }
            continue;
        }
        if k == "required_clips" {
            let clips = parse_clip_list(v).map_err(|e| format!("budget key '{k}': {e}"))?;
            fb.top_clips.push(clips);
            continue;
        }
        if k == "class" {
            let classes = v
                .as_object()
                .ok_or_else(|| "budget key 'class' must be an object".to_string())?;
            for (cn, cv) in classes {
                let class = parse_class(cn).ok_or_else(|| {
                    format!("unknown asset class '{cn}' (expected {CLASS_NAMES})")
                })?;
                let keys = cv
                    .as_object()
                    .ok_or_else(|| format!("budget class '{cn}' must be an object"))?;
                for (kk, vv) in keys {
                    if kk == "required_clips" {
                        let clips = parse_clip_list(vv)
                            .map_err(|e| format!("budget class '{cn}' key '{kk}': {e}"))?;
                        fb.section_clips.push((class, clips));
                        continue;
                    }
                    let n = vv.as_u64().ok_or_else(|| {
                        format!("budget class '{cn}' key '{kk}': expected a non-negative integer")
                    })?;
                    Budget::default()
                        .set(kk, n)
                        .map_err(|e| format!("budget class '{cn}': {e}"))?;
                    fb.sections.push((class, kk.clone(), n));
                }
            }
            continue;
        }
        let n = v
            .as_u64()
            .ok_or_else(|| format!("budget key '{k}': expected a non-negative integer"))?;
        Budget::default().set(k, n)?;
        fb.top.push((k.clone(), n));
    }
    Ok(fb)
}

/// Per-game `budget.toml` subset: optional top-level `schema = 1`,
/// flat `key = value` overrides, and `[class.X]` sections; blank lines,
/// `#` comments (full-line or trailing), unsigned integers. No other
/// sections, no tables, no strings, no duplicate keys or sections — a
/// budget file holds numbers, and anything else is a typo.
fn parse_toml_budget(text: &str) -> Result<FileBudget, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut fb = FileBudget {
        top: Vec::new(),
        sections: Vec::new(),
        top_clips: Vec::new(),
        section_clips: Vec::new(),
    };
    let mut section: Option<AssetClass> = None;
    let mut seen_sections: BTreeSet<AssetClass> = BTreeSet::new();
    let mut seen_top_keys: BTreeSet<String> = BTreeSet::new();
    let mut seen_section_keys: BTreeSet<String> = BTreeSet::new();
    for (ln, raw) in text.lines().enumerate() {
        let tag = format!("budget line {}", ln + 1);
        // `#` starts a comment unless it is inside a quoted clip name.
        let line = strip_comment(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            let inner = line
                .strip_suffix(']')
                .ok_or_else(|| format!("{tag}: malformed [section] (missing ']')"))?;
            let inner = inner.strip_prefix('[').unwrap_or(inner).trim();
            let cn = inner.strip_prefix("class.").ok_or_else(|| {
                format!("{tag}: [{inner}] unsupported (only [class.X], X in {CLASS_NAMES})")
            })?;
            let cn = cn.trim();
            let c = parse_class(cn).ok_or_else(|| {
                format!("{tag}: unknown asset class '{cn}' (expected {CLASS_NAMES})")
            })?;
            if !seen_sections.insert(c) {
                return Err(format!("{tag}: duplicate section [class.{}]", c.name()));
            }
            seen_section_keys.clear();
            section = Some(c);
            continue;
        }
        let (k, v) = line
            .split_once('=')
            .ok_or_else(|| format!("{tag}: expected key = value"))?;
        let key = k.trim();
        let val = v.trim();
        if key.is_empty() || val.is_empty() {
            return Err(format!("{tag}: expected key = value"));
        }
        // `required_clips = ["idle", "walk"]` is the one list-valued key.
        if key == "required_clips" {
            let clips =
                parse_toml_clip_list(val).map_err(|e| format!("{tag}: value for '{key}': {e}"))?;
            let seen = match section {
                None => &mut seen_top_keys,
                Some(_) => &mut seen_section_keys,
            };
            if !seen.insert(key.to_string()) {
                return Err(format!("{tag}: duplicate budget key '{key}'"));
            }
            match section {
                None => fb.top_clips.push(clips),
                Some(c) => fb.section_clips.push((c, clips)),
            }
            continue;
        }
        // TOML digit separators: `50_000`, each `_` between two digits.
        let digits_ok = val.bytes().all(|c| c.is_ascii_digit() || c == b'_')
            && !val.starts_with('_')
            && !val.ends_with('_')
            && !val.contains("__");
        if !digits_ok {
            return Err(format!(
                "{tag}: value for '{key}' must be a non-negative integer"
            ));
        }
        let n: u64 = val
            .replace('_', "")
            .parse()
            .map_err(|_| format!("{tag}: value for '{key}' overflows"))?;
        if section.is_none() && key == "schema" {
            if !seen_top_keys.insert(key.to_string()) {
                return Err(format!("{tag}: duplicate budget key '{key}'"));
            }
            if n != BUDGET_SCHEMA_VERSION {
                return Err(format!(
                    "{tag}: unsupported budget schema version {n} (expected {BUDGET_SCHEMA_VERSION})"
                ));
            }
            continue;
        }
        Budget::default()
            .set(key, n)
            .map_err(|e| format!("{tag}: {e}"))?;
        let seen = match section {
            None => &mut seen_top_keys,
            Some(_) => &mut seen_section_keys,
        };
        if !seen.insert(key.to_string()) {
            return Err(format!("{tag}: duplicate budget key '{key}'"));
        }
        match section {
            None => fb.top.push((key.to_string(), n)),
            Some(c) => fb.sections.push((c, key.to_string(), n)),
        }
    }
    Ok(fb)
}

/// Parse budget overrides; format is sniffed from content (a leading
/// `{` means JSON, anything else the TOML subset). Missing keys keep
/// their mobile defaults (generic or per-class).
pub fn parse_budget_set(text: &str) -> Result<BudgetSet, String> {
    let trimmed = text.strip_prefix('\u{feff}').unwrap_or(text).trim_start();
    let fb = if trimmed.starts_with('{') {
        parse_json_budget(trimmed)
    } else {
        parse_toml_budget(text)
    }?;
    fb.build()
}

/// Resolve an explicit `--budget` argument to its file path. If `path` is a
/// directory, resolves `<path>/budget.toml` and errors if missing.
pub fn resolve_budget_path(path: &Path) -> Result<PathBuf, String> {
    if path.is_dir() {
        let candidate = path.join(GAME_BUDGET_FILE);
        if candidate.is_file() {
            Ok(candidate)
        } else {
            Err(format!(
                "no {GAME_BUDGET_FILE} found in budget directory '{}'",
                path.display()
            ))
        }
    } else {
        Ok(path.to_path_buf())
    }
}

pub fn load_budget_set(path: &Path) -> Result<BudgetSet, String> {
    let resolved = resolve_budget_path(path)?;
    let text = fs::read_to_string(&resolved)
        .map_err(|e| format!("cannot read budget file '{}': {e}", resolved.display()))?;
    parse_budget_set(&text).map_err(|e| format!("{}: {e}", resolved.display()))
}

/// Walk up from `start` (a GLB file or directory) to find a game's
/// `budget.toml`. Stops at the first game/repo root (`gamekit.toml` or
/// `.git`) after checking that directory itself, so a game without
/// `budget.toml` keeps built-in defaults instead of inheriting a parent
/// folder's file.
pub fn discover_budget_file(start: &Path) -> Option<PathBuf> {
    let abs = if start.is_absolute() {
        start.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(start)
    };
    let base = if abs.is_dir() {
        abs
    } else {
        abs.parent()?.to_path_buf()
    };
    let start_dir = fs::canonicalize(&base).unwrap_or(base);
    let mut dir = start_dir.as_path();
    loop {
        let candidate = dir.join(GAME_BUDGET_FILE);
        if candidate.is_file() {
            return Some(candidate);
        }
        if dir.join("gamekit.toml").exists() || dir.join(".git").exists() {
            return None;
        }
        match dir.parent() {
            Some(parent) if parent != dir => dir = parent,
            _ => return None,
        }
    }
}

/// Load budgets for a checked path or working directory: an explicit
/// `--budget` path is read strictly, otherwise any ancestor `budget.toml`
/// (up to `gamekit.toml`/`.git`) is loaded strictly, falling back to
/// `BudgetSet::mobile()` only when no `budget.toml` exists.
pub fn load_budget_for_path(
    explicit: Option<&Path>,
    context_path: &Path,
) -> Result<BudgetSet, String> {
    if let Some(p) = explicit {
        return load_budget_set(p);
    }
    match discover_budget_file(context_path) {
        Some(found) => load_budget_set(&found),
        None => Ok(BudgetSet::mobile()),
    }
}

fn img_tag(images: &[Value], ii: usize) -> String {
    match images
        .get(ii)
        .and_then(|m| m.get("name"))
        .and_then(Value::as_str)
    {
        Some(n) if !n.is_empty() => format!("image {ii} '{n}'"),
        _ => format!("image {ii}"),
    }
}

/// "hero " for classed runs, "" unclassed: classed warns name the
/// class whose budget fired ("exceed 25000 hero budget").
fn class_tag(class: Option<AssetClass>) -> String {
    match class {
        Some(c) => format!("{} ", c.name()),
        None => String::new(),
    }
}

/// Image dims live in the codec header, not the glTF JSON, so the
/// budget layer sniffs the three codecs game GLBs ship: PNG, JPEG,
/// KTX2. Bounds-checked; None means truncated, corrupt, or foreign
/// (skip silently — an unmeasured texture is not an over-budget one).
/// Implausible dims (> 64k a side; real GPUs cap at 16k) count as
/// corrupt, so garbage headers can never warn spuriously.
fn sane_dims(w: u32, h: u32) -> Option<(u32, u32)> {
    if w == 0 || h == 0 || w > 65536 || h > 65536 {
        None
    } else {
        Some((w, h))
    }
}

fn png_dims(b: &[u8]) -> Option<(u32, u32)> {
    if b.get(0..8) != Some(b"\x89PNG\r\n\x1a\n".as_slice())
        || b.get(12..16) != Some(b"IHDR".as_slice())
    {
        return None;
    }
    let w = u32::from_be_bytes(b.get(16..20)?.try_into().ok()?);
    let h = u32::from_be_bytes(b.get(20..24)?.try_into().ok()?);
    sane_dims(w, h)
}

fn jpeg_dims(b: &[u8]) -> Option<(u32, u32)> {
    if b.get(0..2) != Some(&[0xFF, 0xD8]) {
        return None;
    }
    let mut at = 2usize;
    while at.checked_add(1).is_some_and(|n| n < b.len()) {
        if b.get(at) != Some(&0xFF) {
            return None;
        }
        while b.get(at) == Some(&0xFF) {
            at += 1;
        }
        let m = *b.get(at)?;
        at += 1;
        if m == 0xD8 || m == 0x01 || (0xD0..=0xD7).contains(&m) {
            continue; // standalone markers (no length field)
        }
        if m == 0xD9 || m == 0xDA {
            return None; // EOI / start-of-scan: no SOF follows
        }
        let len_bytes: [u8; 2] = b.get(at..at.checked_add(2)?)?.try_into().ok()?;
        let len = u16::from_be_bytes(len_bytes) as usize;
        let seg_end = at.checked_add(len)?;
        if len < 2 || seg_end > b.len() {
            return None;
        }
        let is_sof = matches!(m, 0xC0..=0xCF) && !matches!(m, 0xC4 | 0xC8 | 0xCC);
        if is_sof {
            if len < 7 {
                return None;
            }
            let h_bytes: [u8; 2] = b.get(at + 3..at + 5)?.try_into().ok()?;
            let w_bytes: [u8; 2] = b.get(at + 5..at + 7)?.try_into().ok()?;
            let h = u16::from_be_bytes(h_bytes) as u32;
            let w = u16::from_be_bytes(w_bytes) as u32;
            return sane_dims(w, h);
        }
        at = seg_end;
    }
    None
}

const KTX2_MAGIC: &[u8; 12] = b"\xabKTX 20\xbb\r\n\x1a\n";

fn ktx2_dims(b: &[u8]) -> Option<(u32, u32)> {
    if b.get(0..12) != Some(KTX2_MAGIC.as_slice()) {
        return None;
    }
    let w = u32::from_le_bytes(b.get(20..24)?.try_into().ok()?);
    let h = u32::from_le_bytes(b.get(24..28)?.try_into().ok()?);
    sane_dims(w, h)
}

fn image_bytes<'a>(json: &Value, bin: &'a [u8], bvi: usize) -> Option<&'a [u8]> {
    let bv = arr(json, "bufferViews").get(bvi)?;
    if bv.get("buffer").and_then(Value::as_u64).unwrap_or(0) != 0 {
        return None;
    }
    let off = bv.get("byteOffset").and_then(as_idx).unwrap_or(0);
    let len = as_usize(bv, "byteLength")?;
    bin.get(off..off.checked_add(len)?)
}

struct MeshCounts {
    verts: usize,
    v_unknown: usize,
    tris: usize,
    t_unknown: usize,
}

fn mesh_counts(json: &Value, mesh: &Value) -> MeshCounts {
    let mut c = MeshCounts {
        verts: 0,
        v_unknown: 0,
        tris: 0,
        t_unknown: 0,
    };
    for prim in arr(mesh, "primitives") {
        let mode = prim.get("mode").and_then(Value::as_u64).unwrap_or(4);
        let vcount = prim
            .get("attributes")
            .and_then(|a| a.get("POSITION"))
            .and_then(as_idx)
            .and_then(|ai| acc_count(json, ai));
        match vcount {
            Some(v) => c.verts = c.verts.saturating_add(v),
            None => c.v_unknown += 1,
        }
        if mode != 4 {
            continue;
        }
        match prim
            .get("indices")
            .and_then(as_idx)
            .and_then(|ai| acc_count(json, ai))
        {
            Some(ic) => c.tris = c.tris.saturating_add(ic / 3),
            None => match vcount {
                Some(v) => c.tris = c.tris.saturating_add(v / 3),
                None => c.t_unknown += 1,
            },
        }
    }
    c
}

/// Per-mesh verts (POSITION counts) and tris (indexed count/3, else
/// verts/3 for triangle lists). Non-triangle modes carry no
/// triangle-list cost and are excluded from tris; prims whose counts
/// are unreadable are excluded from both — but a mesh still warns
/// when its known counts alone exceed the budget, since unknown
/// prims can only add (the `+N uncounted` note says so).
fn check_meshes(
    json: &Value,
    b: &Budget,
    class: Option<AssetClass>,
    out: &mut Vec<(&'static str, String)>,
) {
    for (mi, mesh) in arr(json, "meshes").iter().enumerate() {
        let mtag = mesh_tag(arr(json, "meshes"), mi);
        let MeshCounts {
            verts,
            v_unknown,
            tris,
            t_unknown,
        } = mesh_counts(json, mesh);
        let note = |u: usize| {
            if u == 0 {
                String::new()
            } else {
                format!(" (+{u} uncounted prim{})", if u == 1 { "" } else { "s" })
            }
        };
        if verts > b.max_verts_per_mesh {
            out.push((
                "P_VERTS",
                format!(
                    "{mtag}: {verts} verts exceed {} {}budget{}",
                    b.max_verts_per_mesh,
                    class_tag(class),
                    note(v_unknown),
                ),
            ));
        }
        if tris > b.max_tris_per_mesh {
            out.push((
                "P_TRIS",
                format!(
                    "{mtag}: {tris} tris exceed {} {}budget{}",
                    b.max_tris_per_mesh,
                    class_tag(class),
                    note(t_unknown),
                ),
            ));
        }
    }
}

/// Embedded (bufferView) texture dims; external/data URIs and foreign
/// codecs are skipped silently (unmeasured, not over-budget).
fn check_textures(
    json: &Value,
    bin: &[u8],
    b: &Budget,
    class: Option<AssetClass>,
    out: &mut Vec<(&'static str, String)>,
) {
    let images = arr(json, "images");
    for (ii, im) in images.iter().enumerate() {
        let bytes = match im.get("bufferView").and_then(as_idx) {
            Some(bvi) => image_bytes(json, bin, bvi),
            None => None,
        };
        let bytes = match bytes {
            Some(x) => x,
            None => continue,
        };
        let dims = png_dims(bytes)
            .or_else(|| jpeg_dims(bytes))
            .or_else(|| ktx2_dims(bytes));
        let (w, h) = match dims {
            Some(d) => d,
            None => continue,
        };
        if w.max(h) > b.max_texture_dim {
            out.push((
                "P_TEX_SIZE",
                format!(
                    "{}: {w}x{h} exceeds {}px {}budget",
                    img_tag(images, ii),
                    b.max_texture_dim,
                    class_tag(class),
                ),
            ));
        }
    }
}

/// Unique DEF-* joint nodes across all skins: the deform-bone
/// count the skinning palette must upload. Non-DEF joints and
/// dangling refs are the contract layer's business (R_*), not the
/// budget's.
fn deform_bone_count(json: &Value) -> usize {
    let nodes = arr(json, "nodes");
    let mut seen: BTreeSet<usize> = BTreeSet::new();
    for skin in arr(json, "skins") {
        for j in arr(skin, "joints") {
            let Some(i) = j.as_u64().and_then(|n| usize::try_from(n).ok()) else {
                continue;
            };
            let is_def = nodes
                .get(i)
                .and_then(|n| n.get("name"))
                .and_then(Value::as_str)
                .is_some_and(glbkit::rig::is_deform_bone);
            if is_def {
                seen.insert(i);
            }
        }
    }
    seen.len()
}

fn check_bones(
    json: &Value,
    b: &Budget,
    class: Option<AssetClass>,
    out: &mut Vec<(&'static str, String)>,
) {
    let n = deform_bone_count(json);
    if n > b.max_bones {
        out.push((
            "P_BONES",
            format!(
                "{n} deform bone{} exceed{} {} {}budget",
                if n == 1 { "" } else { "s" },
                if n == 1 { "s" } else { "" },
                b.max_bones,
                class_tag(class),
            ),
        ));
    }
}

/// Characters ship baked normal maps (AI color/detail is baked onto
/// the low-poly); a character class with no material carrying
/// `normalTexture` warns. Props and weapons need none, and unclassed
/// runs cannot know the file is a character, so both skip.
fn check_normal_map(
    json: &Value,
    class: Option<AssetClass>,
    out: &mut Vec<(&'static str, String)>,
) {
    let Some(c) = class else { return };
    if !c.is_character() {
        return;
    }
    let has_normal = arr(json, "materials")
        .iter()
        .any(|m| m.get("normalTexture").is_some());
    if !has_normal {
        out.push((
            "P_TEX_NORMAL",
            format!(
                "no material with normalTexture ({} needs a baked normal map)",
                c.name(),
            ),
        ));
    }
}

/// Detachable pieces (capes, hair) are remeshed separately and get
/// body weights via Data Transfer, so every bone a piece mesh uses
/// must also carry body weight. Detection is by mesh name
/// (case-insensitive); body is the union of nonzero-weight joints
/// over all other skinned meshes. Piece-only files, unskinned
/// pieces, and unreadable weights skip silently (nothing provable;
/// the weight layer owns malformed reads).
fn is_piece_mesh(mesh: &Value) -> bool {
    glbkit::rig::is_piece_name(mesh.get("name").and_then(Value::as_str).unwrap_or(""))
}

fn check_pieces(json: &Value, bin: &[u8], out: &mut Vec<(&'static str, String)>) {
    let meshes = arr(json, "meshes");
    let mut body: BTreeSet<usize> = BTreeSet::new();
    let mut pieces: Vec<(usize, BTreeSet<usize>)> = Vec::new();
    for (mi, mesh) in meshes.iter().enumerate() {
        let used = match crate::weights::used_nodes(json, bin, mi) {
            Some(u) => u,
            None => continue,
        };
        if is_piece_mesh(mesh) {
            pieces.push((mi, used));
        } else {
            body.extend(used);
        }
    }
    if pieces.is_empty() || body.is_empty() {
        return;
    }
    let nodes = arr(json, "nodes");
    for (mi, used) in pieces {
        let mut bad: Vec<String> = used
            .difference(&body)
            .filter_map(|n| {
                nodes
                    .get(*n)
                    .and_then(|x| x.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        bad.sort();
        bad.dedup();
        if !bad.is_empty() {
            out.push((
                "P_PIECE_BONES",
                format!(
                    "{}: skinned to {} non-body bone{}: {}",
                    mesh_tag(meshes, mi),
                    bad.len(),
                    if bad.len() == 1 { "" } else { "s" },
                    join_names(&bad),
                ),
            ));
        }
    }
}

/// Weapons hang off a hand socket on the character (the game snaps them
/// to `Socket_Hand_R` every frame): the weapon file carries no skin, and
/// its origin is the grip. Class-gated: only a `--class weapon` run
/// knows the file is a weapon. (The Godot-era `ATTACH-*` grip node,
/// `P_WEAPON_ATTACH`, is gone with Godot.)
fn check_weapon(json: &Value, class: Option<AssetClass>, out: &mut Vec<(&'static str, String)>) {
    if class != Some(AssetClass::Weapon) {
        return;
    }
    let n = arr(json, "skins").len();
    if n > 0 {
        out.push((
            "P_WEAPON_SKIN",
            format!(
                "{n} skin{} (weapons attach to a socket, never skin)",
                if n == 1 { "" } else { "s" },
            ),
        ));
    }
}

/// Socket nodes (`Socket_*`) are plain nodes parented under a bone, so
/// they follow the animated rig and Bevy can find them by `Name`. A
/// socket that is itself a skin joint costs a palette slot and must be
/// weight-free; one with no joint ancestor stays put while the body
/// moves. A rigged hero needs `Socket_Hand_R` (the weapon hand).
/// Name-based, so placement runs on every budget run; the missing-hand
/// rule is hero-only and skips unrigged blockout prefabs.
fn check_sockets(json: &Value, class: Option<AssetClass>, out: &mut Vec<(&'static str, String)>) {
    let skins = arr(json, "skins");
    if skins.is_empty() {
        return;
    }
    let nodes = arr(json, "nodes");
    let joints: BTreeSet<usize> = skins
        .iter()
        .flat_map(|s| arr(s, "joints").iter().filter_map(as_idx))
        .collect();
    let mut parent: Vec<Option<usize>> = vec![None; nodes.len()];
    for (i, nd) in nodes.iter().enumerate() {
        for c in arr(nd, "children").iter().filter_map(as_idx) {
            if let Some(slot) = parent.get_mut(c) {
                *slot = Some(i);
            }
        }
    }
    let name = |i: usize| {
        nodes
            .get(i)
            .and_then(|n| n.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
    };
    let mut has_hand = false;
    for i in 0..nodes.len() {
        let n = name(i);
        if !n.starts_with(glbkit::rig::SOCKET_PREFIX) {
            continue;
        }
        has_hand |= n == glbkit::rig::HAND_SOCKET;
        if joints.contains(&i) {
            out.push((
                "P_SOCKET",
                format!("'{n}' is a skin joint (sockets are plain nodes under a bone)"),
            ));
            continue;
        }
        // Walk up (bounded: cycles are B_NODE_CYCLE's business).
        let mut at = parent.get(i).copied().flatten();
        let mut steps = 0;
        let mut under_bone = false;
        while let Some(p) = at {
            if joints.contains(&p) {
                under_bone = true;
                break;
            }
            steps += 1;
            if steps > nodes.len() {
                break;
            }
            at = parent.get(p).copied().flatten();
        }
        if !under_bone {
            out.push((
                "P_SOCKET",
                format!("'{n}' has no bone ancestor (it will not follow the rig)"),
            ));
        }
    }
    if class == Some(AssetClass::Hero) && !has_hand {
        out.push((
            "P_SOCKET",
            format!(
                "no {} node (rigged heroes carry the weapon-hand socket)",
                glbkit::rig::HAND_SOCKET
            ),
        ));
    }
}

/// A far `_LOD1` mesh exists to be cheaper: warn when it has at least
/// as many triangles as its near mesh. Pairing itself is L_LOD_PAIR.
fn check_lod_tris(json: &Value, out: &mut Vec<(&'static str, String)>) {
    let nodes = arr(json, "nodes");
    let meshes = arr(json, "meshes");
    let mut sink = Vec::new();
    let marks = crate::bevy::lod_markers(json, &mut sink);
    let tris_of = |ni: usize| -> Option<usize> {
        let m = meshes.get(nodes.get(ni)?.get("mesh").and_then(as_idx)?)?;
        let c = mesh_counts(json, m);
        (c.t_unknown == 0).then_some(c.tris)
    };
    for (name, (ni, near)) in &marks {
        if !*near {
            continue;
        }
        let Some((fi, false)) = marks.get(&format!("{name}{}", crate::bevy::LOD_SUFFIX)) else {
            continue;
        };
        if let (Some(nt), Some(ft)) = (tris_of(*ni), tris_of(*fi)) {
            if ft >= nt && nt > 0 {
                out.push((
                    "P_LOD_TRIS",
                    format!(
                        "'{name}{}': {ft} tris, not fewer than the near mesh's {nt}",
                        crate::bevy::LOD_SUFFIX
                    ),
                ));
            }
        }
    }
}

/// A game declares the clips a classed export must carry by name
/// (`required_clips = ["idle", "walk"]` in `budget.toml`), because the
/// game looks clips up by name and panics when a missing one is asked
/// for. Warn on each required name the file's `animations` do not
/// provide. Empty list (the default) checks nothing.
fn check_required_clips(
    json: &Value,
    budget: &Budget,
    class: Option<AssetClass>,
    out: &mut Vec<(&'static str, String)>,
) {
    if budget.required_clips.is_empty() {
        return;
    }
    let present: BTreeSet<&str> = arr(json, "animations")
        .iter()
        .filter_map(|a| a.get("name").and_then(Value::as_str))
        .collect();
    let missing: Vec<String> = budget
        .required_clips
        .iter()
        .filter(|c| !present.contains(c.as_str()))
        .cloned()
        .collect();
    if !missing.is_empty() {
        out.push((
            "P_CLIP_MISSING",
            format!(
                "missing required {}clip{}: {} (the game looks clips up by name)",
                class_tag(class),
                if missing.len() == 1 { "" } else { "s" },
                join_names(&missing),
            ),
        ));
    }
}

pub fn check_budgets(
    json: &Value,
    bin: &[u8],
    budget: &Budget,
    class: Option<AssetClass>,
    skin: &SkinStats,
) -> Vec<(&'static str, String)> {
    let mut out: Vec<(&'static str, String)> = Vec::new();
    check_meshes(json, budget, class, &mut out);
    check_textures(json, bin, budget, class, &mut out);
    check_bones(json, budget, class, &mut out);
    check_normal_map(json, class, &mut out);
    check_pieces(json, bin, &mut out);
    check_weapon(json, class, &mut out);
    check_sockets(json, class, &mut out);
    check_lod_tris(json, &mut out);
    check_required_clips(json, budget, class, &mut out);
    // Reuses the weight layer's stats: prims it could not read (sparse,
    // malformed) contribute nothing here either.
    if skin.checked_prims > 0 && skin.max_influences > budget.max_influences {
        out.push((
            "P_INFLUENCES",
            format!(
                "max {} infl/vert exceeds {} {}budget (across {} checked prim{})",
                skin.max_influences,
                budget.max_influences,
                class_tag(class),
                skin.checked_prims,
                if skin.checked_prims == 1 { "" } else { "s" },
            ),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Generic budget from a budget file: class sections parse but
    /// are dropped here (class tests use `parse_budget_set`).
    fn parse_budget(text: &str) -> Result<Budget, String> {
        Ok(parse_budget_set(text)?.generic)
    }

    #[test]
    fn defaults_match_readme() {
        let b = Budget::default();
        assert_eq!(b.max_tris_per_mesh, 100_000);
        assert_eq!(b.max_verts_per_mesh, 65_535);
        assert_eq!(b.max_texture_dim, 2048);
        assert_eq!(b.max_influences, 4);
        assert_eq!(b.max_bones, 256);
    }

    #[test]
    fn json_overrides_subset() {
        let b = parse_budget(r#"{"max_tris_per_mesh": 10}"#).unwrap();
        assert_eq!(b.max_tris_per_mesh, 10);
        assert_eq!(b.max_verts_per_mesh, D_MAX_VERTS_PER_MESH);
        assert_eq!(b.max_texture_dim, D_MAX_TEXTURE_DIM);
        assert_eq!(b.max_influences, D_MAX_INFLUENCES);
        let b = parse_budget("{}").unwrap();
        assert_eq!(b.max_tris_per_mesh, D_MAX_TRIS_PER_MESH);
    }

    #[test]
    fn json_rejects_bad_keys_and_values() {
        assert!(parse_budget(r#"{"max_tris": 10}"#).is_err());
        assert!(parse_budget(r#"{"max_tris_per_mesh": 1.5}"#).is_err());
        assert!(parse_budget(r#"{"max_tris_per_mesh": -1}"#).is_err());
        assert!(parse_budget(r#"{"max_tris_per_mesh": "lots"}"#).is_err());
        assert!(parse_budget(r#"{"max_tris_per_mesh": true}"#).is_err());
        assert!(parse_budget(r#"{"max_tris_per_mesh": 10"#).is_err());
        assert!(parse_budget(r#"{"max_texture_dim": 4294967296}"#).is_err());
    }

    #[test]
    fn toml_overrides_subset() {
        let b = parse_budget(
            "# flagship-tightened\nmax_tris_per_mesh = 50000\nmax_texture_dim=512 # inline\n",
        )
        .unwrap();
        assert_eq!(b.max_tris_per_mesh, 50_000);
        assert_eq!(b.max_texture_dim, 512);
        assert_eq!(b.max_verts_per_mesh, D_MAX_VERTS_PER_MESH);
        assert_eq!(b.max_influences, D_MAX_INFLUENCES);
        let b = parse_budget("").unwrap();
        assert_eq!(b.max_tris_per_mesh, D_MAX_TRIS_PER_MESH);
        let b = parse_budget("  \n# only comments\n").unwrap();
        assert_eq!(b.max_texture_dim, D_MAX_TEXTURE_DIM);
    }

    #[test]
    fn toml_rejects_garbage() {
        assert!(parse_budget("max_tris = 10").is_err());
        assert!(parse_budget("max_tris_per_mesh = lots").is_err());
        assert!(parse_budget("max_tris_per_mesh = 1.5").is_err());
        assert!(parse_budget("max_tris_per_mesh = -5").is_err());
        assert!(parse_budget("max_tris_per_mesh = ").is_err());
        assert!(parse_budget("just words here").is_err());
        assert!(parse_budget("[budget]\nmax_tris_per_mesh = 5").is_err());
        assert!(parse_budget("max_tris_per_mesh = 99999999999999999999999").is_err());
        assert!(parse_budget("max_tris_per_mesh = _5").is_err());
        assert!(parse_budget("max_tris_per_mesh = 5_").is_err());
        assert!(parse_budget("max_tris_per_mesh = 5__000").is_err());
        assert!(parse_budget("max_tris_per_mesh = 5 000").is_err());
    }

    #[test]
    fn toml_digit_separators_and_header_comments() {
        let b = parse_budget("max_tris_per_mesh = 50_000\nmax_bones = 1_2_8 # odd but legal\n")
            .unwrap();
        assert_eq!(b.max_tris_per_mesh, 50_000);
        assert_eq!(b.max_bones, 128);
        let set = parse_budget_set("[class.hero] # player cast\nmax_bones = 100\n").unwrap();
        assert_eq!(set.for_class(Some(AssetClass::Hero)).max_bones, 100);
        assert_eq!(set.generic.max_bones, D_MAX_BONES);
        assert!(parse_budget_set("[class.hero # comment eats the ]\nmax_bones = 1").is_err());
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut b = b"\x89PNG\r\n\x1a\n".to_vec();
        b.extend_from_slice(&13u32.to_be_bytes());
        b.extend_from_slice(b"IHDR");
        b.extend_from_slice(&w.to_be_bytes());
        b.extend_from_slice(&h.to_be_bytes());
        b.extend_from_slice(&[8, 2, 0, 0, 0]); // bit depth etc. (unread)
        b
    }

    #[test]
    fn sniff_png() {
        assert_eq!(png_dims(&png(4096, 2048)), Some((4096, 2048)));
        assert_eq!(png_dims(&png(16, 16)), Some((16, 16)));
        assert_eq!(png_dims(&png(4096, 2048)[..20]), None); // truncated
        assert_eq!(png_dims(b"not a png at all................"), None);
        let mut bad = png(64, 64);
        bad[12..16].copy_from_slice(b"PLTE"); // first chunk not IHDR
        assert_eq!(png_dims(&bad), None);
    }

    #[test]
    fn sniff_jpeg() {
        // SOI + empty APP0 + SOF0 (32x16) + EOI.
        let mut b = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x02];
        b.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x10, 0x00, 0x20]);
        b.extend_from_slice(&[0x01, 0x01, 0x11, 0x00, 0xFF, 0xD9]);
        assert_eq!(jpeg_dims(&b), Some((32, 16)));
        assert_eq!(jpeg_dims(&b[..10]), None); // truncated mid-SOF
        assert_eq!(jpeg_dims(&[0xFF, 0xD8, 0xFF, 0xDA]), None); // SOS first
        assert_eq!(jpeg_dims(b"plain text, not jpeg...."), None);
    }

    #[test]
    fn sniff_ktx2() {
        let mut b = KTX2_MAGIC.to_vec();
        b.extend_from_slice(&0u32.to_le_bytes()); // vkFormat
        b.extend_from_slice(&1u32.to_le_bytes()); // typeSize
        b.extend_from_slice(&1024u32.to_le_bytes()); // pixelWidth
        b.extend_from_slice(&512u32.to_le_bytes()); // pixelHeight
        assert_eq!(ktx2_dims(&b), Some((1024, 512)));
        assert_eq!(ktx2_dims(&b[..20]), None);
        assert_eq!(ktx2_dims(b"KTX 11, not KTX2........"), None);
    }

    #[test]
    fn insane_dims_are_corrupt_not_over() {
        assert_eq!(png_dims(&png(100_000, 100)), None);
        assert_eq!(png_dims(&png(0, 64)), None);
        assert_eq!(sane_dims(65536, 65536), Some((65536, 65536)));
        assert_eq!(sane_dims(65537, 8), None);
    }

    #[test]
    fn classes_parse_and_group() {
        use AssetClass::*;
        assert_eq!(parse_class("hero"), Some(Hero));
        assert_eq!(parse_class("npc"), Some(Npc));
        assert_eq!(parse_class("monster"), Some(Monster));
        assert_eq!(parse_class("prop"), Some(Prop));
        assert_eq!(parse_class("weapon"), Some(Weapon));
        assert_eq!(parse_class("level"), Some(Level));
        assert_eq!(parse_class("boss"), None);
        assert_eq!(parse_class("Hero"), None);
        assert_eq!(parse_class(""), None);
        assert!(Hero.is_character() && Npc.is_character() && Monster.is_character());
        assert!(!Prop.is_character() && !Weapon.is_character() && !Level.is_character());
        assert!(Hero.needs_skeleton() && Npc.needs_skeleton() && Monster.needs_skeleton());
        assert!(!Prop.needs_skeleton() && !Weapon.needs_skeleton() && !Level.needs_skeleton());
    }

    fn ceilings(b: &Budget) -> (usize, usize, u32, usize, usize) {
        (
            b.max_tris_per_mesh,
            b.max_verts_per_mesh,
            b.max_texture_dim,
            b.max_influences,
            b.max_bones,
        )
    }

    #[test]
    fn mobile_class_defaults_match_readme() {
        use AssetClass::*;
        assert_eq!(
            ceilings(&Budget::mobile_for(Hero)),
            (25_000, 16_667, 1024, 4, 160)
        );
        assert_eq!(
            ceilings(&Budget::mobile_for(Npc)),
            (8_000, 6_000, 512, 4, 65)
        );
        assert_eq!(
            ceilings(&Budget::mobile_for(Monster)),
            (20_000, 12_000, 1024, 4, 128)
        );
        assert_eq!(
            ceilings(&Budget::mobile_for(Prop)),
            (2_000, 1_500, 512, 4, 64)
        );
        assert_eq!(
            ceilings(&Budget::mobile_for(Weapon)),
            (2_000, 1_500, 512, 4, 16)
        );
        assert_eq!(
            ceilings(&Budget::mobile_for(Level)),
            (100_000, 65_535, 2048, 4, 256)
        );
    }

    #[test]
    fn toml_class_sections_fall_back() {
        use AssetClass::*;
        let set = parse_budget_set(
            "max_tris_per_mesh = 50000\n\
             [class.hero]\n\
             max_tris_per_mesh = 15000\n\
             max_bones = 100\n",
        )
        .unwrap();
        // Generic sees only the top level.
        assert_eq!(set.generic.max_tris_per_mesh, 50_000);
        assert_eq!(set.generic.max_bones, D_MAX_BONES);
        // Section narrows its own class...
        let hero = set.for_class(Some(Hero));
        assert_eq!(hero.max_tris_per_mesh, 15_000);
        assert_eq!(hero.max_bones, 100);
        assert_eq!(hero.max_texture_dim, 1024);
        // Other classes fall back to the top level, then their
        // mobile defaults; hero keeps its own mobile default above.
        let npc = set.for_class(Some(Npc));
        assert_eq!(npc.max_tris_per_mesh, 50_000);
        assert_eq!(npc.max_bones, 65);
        assert_eq!(npc.max_texture_dim, 512);
        assert!(set.for_class(None).max_tris_per_mesh == 50_000);
    }

    #[test]
    fn required_clips_toml_and_json() {
        use AssetClass::*;
        // TOML class section list, with a trailing comment and a quoted '#'.
        let set = parse_budget_set(
            "schema = 1\n\
             required_clips = [\"idle\"]\n\
             [class.hero]\n\
             required_clips = [\"idle\", \"walk\", \"run\", \"attack_1\", \"attack_2\", \"attack_3\", \"dodge\", \"hit\", \"death\"] # hero moves\n",
        )
        .unwrap();
        assert_eq!(set.generic.required_clips, vec!["idle"]);
        assert_eq!(set.for_class(Some(Npc)).required_clips, vec!["idle"]);
        assert_eq!(
            set.for_class(Some(Hero)).required_clips,
            vec![
                "idle", "walk", "run", "attack_1", "attack_2", "attack_3", "dodge", "hit", "death"
            ]
        );
        // A '#' inside a clip name is part of the name, not a comment.
        let set = parse_budget_set("required_clips = [\"idle#1\"]\n").unwrap();
        assert_eq!(set.generic.required_clips, vec!["idle#1"]);
        // JSON: top-level and class section.
        let jset = parse_budget_set(
            r#"{"required_clips": ["idle"],
                "class": {"hero": {"required_clips": ["idle", "walk"]}}}"#,
        )
        .unwrap();
        assert_eq!(jset.generic.required_clips, vec!["idle"]);
        assert_eq!(
            jset.for_class(Some(Hero)).required_clips,
            vec!["idle", "walk"]
        );
        assert_eq!(jset.for_class(Some(Npc)).required_clips, vec!["idle"]);
        // Absent means no check.
        assert!(parse_budget_set("schema = 1\n")
            .unwrap()
            .for_class(None)
            .required_clips
            .is_empty());
        // Garbage is rejected loudly.
        assert!(parse_budget_set("required_clips = \"idle\"\n").is_err());
        assert!(parse_budget_set("required_clips = [1]\n").is_err());
        assert!(parse_budget_set("required_clips = [\"\"]\n").is_err());
        assert!(
            parse_budget_set("required_clips = [\"idle\"]\nrequired_clips = [\"walk\"]\n").is_err()
        );
        assert!(parse_budget_set(
            "[class.hero]\nrequired_clips = [\"idle\"]\nrequired_clips = [\"walk\"]\n"
        )
        .is_err());
        assert!(parse_budget_set(r#"{"required_clips": "idle"}"#).is_err());
        assert!(parse_budget_set(r#"{"class": {"hero": {"required_clips": [1]}}}"#).is_err());
    }

    #[test]
    fn clean_tris_target_is_93_percent_of_each_class_cap() {
        use AssetClass::*;
        assert_eq!(clean_tris_for(25_000), 23_250);
        assert_eq!(clean_tris_for(8_000), 7_440);
        assert_eq!(clean_tris_for(20_000), 18_600);
        assert_eq!(clean_tris_for(2_000), 1_860);
        assert_eq!(clean_tris_for(100_000), 93_000);
        assert_eq!(clean_tris_for(0), 0);
        assert_eq!(
            clean_tris_for(usize::MAX),
            ((usize::MAX as u128) * 93 / 100) as usize
        );
        // Every class's default cap yields a target under itself.
        for c in [Hero, Npc, Monster, Prop, Weapon, Level] {
            let b = Budget::mobile_for(c);
            let t = clean_tris_for(b.max_tris_per_mesh);
            assert!(t < b.max_tris_per_mesh && t > 0, "{c:?}: {t}");
        }
    }

    #[test]
    fn class_mobile_defaults_have_no_required_clips() {
        for c in [
            AssetClass::Hero,
            AssetClass::Npc,
            AssetClass::Monster,
            AssetClass::Prop,
            AssetClass::Weapon,
            AssetClass::Level,
        ] {
            assert!(Budget::mobile_for(c).required_clips.is_empty());
        }
    }

    #[test]
    fn toml_class_rejects_garbage() {
        assert!(parse_budget_set("[class.boss]\nmax_tris_per_mesh = 5").is_err());
        assert!(parse_budget_set("[budget]\nmax_tris_per_mesh = 5").is_err());
        assert!(parse_budget_set("[class.hero\nmax_tris_per_mesh = 5").is_err());
        assert!(parse_budget_set("[class.hero]\nmax_tris = 5").is_err());
        assert!(parse_budget_set("[class.hero]\nmax_bones = lots").is_err());
        assert!(parse_budget_set("[class.]\nmax_bones = 5").is_err());
        // Sections do not leak into the generic budget.
        let set = parse_budget_set("[class.hero]\nmax_bones = 100\n").unwrap();
        assert_eq!(set.generic.max_bones, D_MAX_BONES);
        assert_eq!(set.for_class(Some(AssetClass::Hero)).max_bones, 100);
    }

    #[test]
    fn json_class_nesting_falls_back() {
        use AssetClass::*;
        let set = parse_budget_set(
            r#"{"max_texture_dim": 1024,
                "class": {"prop": {"max_tris_per_mesh": 1000},
                          "hero": {"max_bones": 100}}}"#,
        )
        .unwrap();
        assert_eq!(set.generic.max_texture_dim, 1024);
        assert_eq!(set.generic.max_tris_per_mesh, D_MAX_TRIS_PER_MESH);
        let prop = set.for_class(Some(Prop));
        assert_eq!(prop.max_tris_per_mesh, 1_000);
        assert_eq!(prop.max_texture_dim, 1024); // top-level fallback
        let hero = set.for_class(Some(Hero));
        assert_eq!(hero.max_bones, 100);
        assert_eq!(hero.max_texture_dim, 1024); // top-level beats class default
        assert_eq!(hero.max_tris_per_mesh, 25_000); // hero default kept
    }

    #[test]
    fn json_class_rejects_garbage() {
        assert!(parse_budget_set(r#"{"class": {"boss": {}}}"#).is_err());
        assert!(parse_budget_set(r#"{"class": {"hero": {"max_tris": 1}}}"#).is_err());
        assert!(parse_budget_set(r#"{"class": 5}"#).is_err());
        assert!(parse_budget_set(r#"{"class": {"hero": 5}}"#).is_err());
        assert!(parse_budget_set(r#"{"class": {"hero": {"max_bones": -1}}}"#).is_err());
        assert!(parse_budget_set(r#"{"schema": 2}"#).is_err());
        assert!(parse_budget_set(r#"{"schema": "1"}"#).is_err());
    }

    #[test]
    fn schema_v1_and_duplicate_rejection() {
        use AssetClass::*;
        let set = parse_budget_set(
            "\u{feff}schema = 1\n\
             [class.monster]\n\
             max_tris_per_mesh = 18_000\n",
        )
        .unwrap();
        assert_eq!(set.for_class(Some(Monster)).max_tris_per_mesh, 18_000);
        assert_eq!(set.for_class(Some(Monster)).max_verts_per_mesh, 12_000);
        assert_eq!(set.for_class(Some(Hero)).max_tris_per_mesh, 25_000);

        let jset = parse_budget_set(
            r#"{"schema": 1, "class": {"monster": {"max_tris_per_mesh": 18000}}}"#,
        )
        .unwrap();
        assert_eq!(jset.for_class(Some(Monster)).max_tris_per_mesh, 18_000);

        // Bad schema versions, misplaced schema, duplicate keys and sections.
        assert!(parse_budget_set("schema = 0\n").is_err());
        assert!(parse_budget_set("schema = 2\n").is_err());
        assert!(parse_budget_set("schema = 1\nschema = 1\n").is_err());
        assert!(parse_budget_set("[class.monster]\nschema = 1\n").is_err());
        assert!(parse_budget_set("max_tris_per_mesh = 10\nmax_tris_per_mesh = 20\n").is_err());
        assert!(parse_budget_set(
            "[class.monster]\nmax_tris_per_mesh = 18_000\nmax_tris_per_mesh = 20_000\n"
        )
        .is_err());
        assert!(parse_budget_set(
            "[class.monster]\nmax_tris_per_mesh = 18_000\n[class.monster]\nmax_bones = 64\n"
        )
        .is_err());
        assert!(parse_budget_set("[[class.hero]]\nmax_bones = 100\n").is_err());
        assert!(parse_budget_set("[class.hero]]\nmax_bones = 100\n").is_err());
        assert!(parse_budget_set("[class.hero] extra\nmax_bones = 100\n").is_err());
    }

    #[test]
    fn toml_crlf_empty_sections_and_zero_values() {
        use AssetClass::*;
        let set = parse_budget_set(
            "\u{feff}schema = 1\r\n\
             [class.weapon]\r\n\
             max_bones = 0\r\n\
             [class.level]\r\n\
             max_tris_per_mesh = 75_000\r\n\
             [class.prop]\r\n",
        )
        .unwrap();
        assert_eq!(set.for_class(Some(Weapon)).max_bones, 0);
        assert_eq!(set.for_class(Some(Level)).max_tris_per_mesh, 75_000);
        assert_eq!(set.for_class(Some(Prop)), &Budget::mobile_for(Prop));
    }

    #[test]
    fn sniff_jpeg_handles_dht_and_truncated_markers() {
        // SOI + DHT + SOF2 (progressive, 64x32) + EOI.
        let b = [
            0xFF, 0xD8, 0xFF, 0xC4, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xC2, 0x00, 0x0B, 0x08, 0x00,
            0x20, 0x00, 0x40, 0x01, 0x01, 0x11, 0x00, 0xFF, 0xD9,
        ];
        assert_eq!(jpeg_dims(&b), Some((64, 32)));
        // Corrupt length < 2 and truncated fill bytes must return None without panicking.
        assert_eq!(jpeg_dims(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x01]), None);
        assert_eq!(jpeg_dims(&[0xFF, 0xD8, 0xFF, 0xFF, 0xFF]), None);
        assert_eq!(
            jpeg_dims(&[0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x04, 0x00, 0x00]),
            None
        );
    }
}
