// SPDX-License-Identifier: MIT
//! rfcheck: rig-contract checker for game-bound GLBs.
//!
//! Blender makes the GLBs; rfcheck verifies them:
//! container parses, DEF-only skeleton, animations target DEF joints,
//! and Bevy 0.20's glTF loader takes the file whole. See README.md.

mod bevy;
mod budget;
mod checks;
mod defects;
mod glb;
mod mesh;
mod reference;
mod util;
mod weights;

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn print_help() {
    println!(
        "usage: rfcheck [--json] [--mobile] [--budget path] [--class name]\n\
         \x20             [--image-codecs list] [--reference ref.glb] [--strict-mesh]\n\
         \x20             [--] file.glb ...\n\
         \x20      rfcheck --print-budget [--class name] [--budget path]\n\
         \n\
         Check each GLB against the game rig export contract and print\n\
         one `CODE path: detail` line per finding, then `OK path: summary`\n\
         when clean or `OVER BUDGET path: summary` when a P_VERTS/P_TRIS/\n\
         P_TEX_SIZE/P_INFLUENCES/P_BONES number is over (still exit 0).\n\
         Exit 0 = clean, 1 = contract failures, 2 = usage/environment error.\n\
         --mobile checks mobile perf budgets too (P_* warnings, never fail).\n\
         --budget path overrides budget keys via a budget.toml/JSON file or\n\
         game directory containing budget.toml.\n\
         --class name checks as one asset class (hero, npc, monster, prop,\n\
         weapon, level): per-class mobile budgets (auto-discovering an ancestor\n\
         budget.toml up to gamekit.toml/.git when --budget is omitted), and\n\
         prop/weapon/level files may be unrigged. Implies budget checks.\n\
         --image-codecs list sets the texture codecs the game's Bevy build\n\
         decodes (default png,hdr,ktx2; also jpeg, webp, dds).\n\
         --reference ref.glb compares surface folds (>35 deg) and talk-cam\n\
         silhouette drift (>1.5 px) against a high-poly source GLB.\n\
         --strict-mesh treats M_* mesh-hygiene/conversion findings as failures.\n\
         --print-budget prints one class's budget as JSON and exits: the\n\
         one place tools read a class's triangle budget from (the cap\n\
         `max_tris_per_mesh` and the pre-rig clean target\n\
         `clean_tris_per_mesh`, 93% of the cap for seam splits)."
    );
}

fn main() -> ExitCode {
    let raw: Vec<String> = env::args().skip(1).collect();
    let mut json_out = false;
    let mut want_budget = false;
    let mut strict_mesh = false;
    let mut budget_path: Option<&str> = None;
    let mut ref_path: Option<&str> = None;
    let mut class: Option<budget::AssetClass> = None;
    let mut codecs: Vec<&'static str> = bevy::DEFAULT_CODECS.to_vec();
    let mut files: Vec<&str> = Vec::new();
    let mut only_files = false;
    let mut print_budget = false;
    let mut i = 0;
    while let Some(a) = raw.get(i) {
        if only_files {
            files.push(a);
        } else if a == "--" {
            only_files = true;
        } else if a == "--json" {
            json_out = true;
        } else if a == "--mobile" {
            want_budget = true;
        } else if a == "--strict-mesh" {
            strict_mesh = true;
        } else if a == "--print-budget" {
            print_budget = true;
        } else if a == "--reference" {
            i += 1;
            match raw.get(i) {
                Some(p) => ref_path = Some(p),
                None => {
                    eprintln!("rfcheck: --reference needs a file argument (see --help)");
                    return ExitCode::from(2);
                }
            }
        } else if a == "--budget" {
            i += 1;
            match raw.get(i) {
                Some(p) => budget_path = Some(p),
                None => {
                    eprintln!("rfcheck: --budget needs a file argument (see --help)");
                    return ExitCode::from(2);
                }
            }
        } else if a == "--class" {
            i += 1;
            match raw.get(i) {
                Some(p) => match budget::parse_class(p) {
                    Some(c) => class = Some(c),
                    None => {
                        eprintln!(
                            "rfcheck: unknown asset class '{p}' \
                             (expected {})",
                            budget::CLASS_NAMES
                        );
                        return ExitCode::from(2);
                    }
                },
                None => {
                    eprintln!("rfcheck: --class needs a name argument (see --help)");
                    return ExitCode::from(2);
                }
            }
        } else if a == "--image-codecs" {
            i += 1;
            match raw.get(i).map(|l| bevy::parse_codecs(l)) {
                Some(Ok(c)) => codecs = c,
                Some(Err(e)) => {
                    eprintln!("rfcheck: {e}");
                    return ExitCode::from(2);
                }
                None => {
                    eprintln!("rfcheck: --image-codecs needs a list argument (see --help)");
                    return ExitCode::from(2);
                }
            }
        } else if a == "-h" || a == "--help" {
            print_help();
            return ExitCode::SUCCESS;
        } else if a.starts_with('-') {
            eprintln!("rfcheck: unknown flag '{a}' (see --help)");
            return ExitCode::from(2);
        } else {
            files.push(a);
        }
        i += 1;
    }
    if print_budget {
        let set_res = match budget_path {
            Some(p) => budget::load_budget_set(Path::new(p)),
            None => match env::current_dir() {
                Ok(cwd) => budget::load_budget_for_path(None, &cwd),
                Err(_) => Ok(budget::BudgetSet::mobile()),
            },
        };
        let set = match set_res {
            Ok(b) => b,
            Err(e) => {
                eprintln!("rfcheck: {e}");
                return ExitCode::from(2);
            }
        };
        let b = set.for_class(class);
        println!(
            "{{\"class\": \"{}\", \"max_tris_per_mesh\": {}, \"clean_tris_per_mesh\": {}, \"max_verts_per_mesh\": {}, \"max_texture_dim\": {}, \"max_influences\": {}, \"max_bones\": {}}}",
            class.map(|c| c.name()).unwrap_or("generic"),
            b.max_tris_per_mesh,
            budget::clean_tris_for(b.max_tris_per_mesh),
            b.max_verts_per_mesh,
            b.max_texture_dim,
            b.max_influences,
            b.max_bones
        );
        return ExitCode::SUCCESS;
    }
    if files.is_empty() {
        eprintln!("rfcheck: no input files (see --help)");
        return ExitCode::from(2);
    }

    // --class implies budget checks (mobile profile), like --budget.
    if class.is_some() {
        want_budget = true;
    }
    let explicit_budgets: Option<budget::BudgetSet> = match budget_path {
        Some(p) => match budget::load_budget_set(Path::new(p)) {
            Ok(b) => Some(b),
            Err(e) => {
                eprintln!("rfcheck: {e}");
                return ExitCode::from(2);
            }
        },
        None => None,
    };

    let ref_bytes: Option<Vec<u8>> = match ref_path {
        Some(p) => match fs::read(Path::new(p)) {
            Ok(b) => Some(b),
            Err(e) => {
                eprintln!("rfcheck: cannot read --reference '{p}': {e}");
                return ExitCode::from(2);
            }
        },
        None => None,
    };

    let opts = checks::CheckOpts {
        bevy: bevy::BevyOpts { codecs: &codecs },
        strict_mesh,
        reference: ref_bytes.as_deref(),
    };
    let default_budgets = budget::BudgetSet::mobile();
    let mut discovered_cache: BTreeMap<PathBuf, budget::BudgetSet> = BTreeMap::new();
    let mut failed = false;
    for f in &files {
        let path = Path::new(f);
        let file_budget: Option<&budget::Budget> = if let Some(ref set) = explicit_budgets {
            Some(set.for_class(class))
        } else if want_budget {
            match budget::discover_budget_file(path) {
                Some(found) => match discovered_cache.entry(found) {
                    std::collections::btree_map::Entry::Occupied(e) => {
                        Some(e.into_mut().for_class(class))
                    }
                    std::collections::btree_map::Entry::Vacant(e) => {
                        match budget::load_budget_set(e.key()) {
                            Ok(set) => Some(e.insert(set).for_class(class)),
                            Err(err) => {
                                eprintln!("rfcheck: {err}");
                                return ExitCode::from(2);
                            }
                        }
                    }
                },
                None => Some(default_budgets.for_class(class)),
            }
        } else {
            None
        };
        let report = match fs::read(path) {
            Err(e) => checks::Report::unreadable(format!("cannot read file: {e}"), class),
            Ok(bytes) => checks::check_glb_with_opts(&bytes, file_budget, class, &opts),
        };
        if json_out {
            println!("{}", report.to_json(path));
        } else if report.diags.is_empty() {
            for w in report.warnings() {
                println!("{} {}: {}", w.code, path.display(), w.detail);
            }
            println!("{}", report.closing_line(path));
        } else {
            for d in &report.diags {
                println!("{} {}: {}", d.code, path.display(), d.detail);
            }
            for w in report.warnings() {
                println!("{} {}: {}", w.code, path.display(), w.detail);
            }
        }
        failed |= report.failed();
    }

    if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
