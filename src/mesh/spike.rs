// SPDX-License-Identifier: MIT
//! Curvature and signed protrusion on a welded, world-space one-ring.
use super::*;
use crate::reference::{mat4_det3, transform_point};
use std::collections::BTreeSet;

#[derive(Default)]
struct Tip {
    p: [f64; 3],
    sum: f64,
    normal: [f64; 3],
    locked: bool,
    ring: Vec<usize>,
    crease: bool,
}

#[derive(Default)]
struct Edge {
    count: usize,
    balance: i32,
    first: [f64; 3],
    sharp: bool,
}

pub(super) struct Bounds {
    lo: [f64; 3],
    hi: [f64; 3],
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            lo: [f64::INFINITY; 3],
            hi: [f64::NEG_INFINITY; 3],
        }
    }
}

impl Bounds {
    pub fn include(&mut self, mesh: &Detector) {
        for tip in &mesh.tips {
            for i in 0..3 {
                self.lo[i] = self.lo[i].min(tip.p[i]);
                self.hi[i] = self.hi[i].max(tip.p[i]);
            }
        }
    }
}

pub(super) struct Detector {
    world: [f64; 16],
    mirrored: bool,
    protected_joints: BTreeSet<usize>,
    protected_slot: bool,
    weld: BTreeMap<[i64; 3], usize>,
    edges: BTreeMap<(usize, usize), Edge>,
    tips: Vec<Tip>,
}

impl Detector {
    pub fn new(json: &Value, mesh: &Value, node: Option<usize>, world: [f64; 16]) -> Self {
        let nodes = arr(json, "nodes");
        let node = node.and_then(|i| nodes.get(i)).unwrap_or(&Value::Null);
        let skin = node
            .get("skin")
            .and_then(as_idx)
            .and_then(|i| arr(json, "skins").get(i));
        let mut protected_joints = BTreeSet::new();
        if let Some(skin) = skin {
            for (i, j) in arr(skin, "joints").iter().enumerate() {
                if let Some(name) = as_idx(j)
                    .and_then(|j| nodes.get(j))
                    .and_then(|n| n["name"].as_str())
                {
                    let name = name.to_ascii_lowercase();
                    if [
                        "hand", "finger", "thumb", "toe", "foot", "head", "neck", "eye", "index",
                        "middle", "ring", "pinky", "little",
                    ]
                    .iter()
                    .any(|k| name.contains(k))
                    {
                        protected_joints.insert(i);
                    }
                }
            }
        }
        let protected_slot = [node, mesh].iter().any(|n| {
            matches!(
                n["extras"]["slot"].as_str(),
                Some(
                    "head"
                        | "hands"
                        | "feet"
                        | "hair"
                        | "eyes"
                        | "teeth"
                        | "lashes"
                        | "brows"
                        | "hat"
                )
            )
        });
        Self {
            world,
            mirrored: mat4_det3(&world) < 0.,
            protected_joints,
            protected_slot,
            weld: BTreeMap::new(),
            edges: BTreeMap::new(),
            tips: Vec::new(),
        }
    }

    pub fn bone_locks(&self, json: &Value, bin: &[u8], attrs: &Value, n: usize) -> Vec<bool> {
        if self.protected_joints.is_empty() {
            return Vec::new();
        }
        let mut locked = vec![false; n];
        for (key, value) in attrs.as_object().into_iter().flatten() {
            let Some(suffix) = key.strip_prefix("JOINTS_") else {
                continue;
            };
            let wkey = format!("WEIGHTS_{suffix}");
            let layout = |v: &Value, k: &str| {
                let i = as_idx(v)?;
                if is_sparse(json, i) {
                    return None;
                }
                weights::layout_of(json, bin.len(), i, k).ok()
            };
            if let (Some(j), Some(w)) = (layout(value, key), layout(&attrs[&wkey], &wkey)) {
                for (i, lock) in locked.iter_mut().enumerate() {
                    *lock |= (0..4).any(|k| {
                        w.read_weight(bin, i, k).is_some_and(|v| v >= 0.15)
                            && j.read_uint(bin, i, k)
                                .is_some_and(|v| self.protected_joints.contains(&(v as usize)))
                    });
                }
            }
        }
        locked
    }

    pub fn push(&mut self, points: [[f64; 3]; 3], locks: [bool; 3]) {
        let mut ids = [0; 3];
        for i in 0..3 {
            let p = transform_point(&self.world, points[i]);
            let key = p.map(|v| (v * WELD_SCALE).round() as i64);
            let id = *self.weld.entry(key).or_insert_with(|| {
                self.tips.push(Tip {
                    p,
                    ..Tip::default()
                });
                self.tips.len() - 1
            });
            self.tips[id].locked |= locks[i];
            ids[i] = id;
        }
        if self.mirrored {
            ids.swap(1, 2);
        }
        let p = ids.map(|i| self.tips[i].p);
        let n = cross(sub(p[1], p[0]), sub(p[2], p[0]));
        let l = len(n);
        if l <= MIN_AREA2 {
            for id in ids {
                self.tips[id].locked = true;
            }
            return;
        }
        let n = n.map(|v| v / l);
        for i in 0..3 {
            let j = (i + 1) % 3;
            let a = sub(p[j], p[i]);
            let b = sub(p[(i + 2) % 3], p[i]);
            let tip = &mut self.tips[ids[i]];
            tip.sum += len(cross(a, b)).atan2(dot(a, b)).to_degrees();
            for (v, d) in tip.normal.iter_mut().zip(n) {
                *v += d;
            }
            let u = ids[i];
            let v = ids[j];
            let e = self.edges.entry((u.min(v), u.max(v))).or_default();
            e.balance += if u < v { 1 } else { -1 };
            e.count += 1;
            if e.count == 1 {
                e.first = n
            } else {
                e.sharp = dot(e.first, n) < 115f64.to_radians().cos();
            }
        }
    }

    pub fn candidates(mut self) -> Candidates {
        let mut result = Candidates {
            tips: Vec::new(),
            lateral_fallback: self.protected_joints.is_empty(),
        };
        if self.protected_slot {
            return result;
        }
        for ((u, v), e) in self.edges {
            for (i, j) in [(u, v), (v, u)] {
                let t = &mut self.tips[i];
                t.ring.push(j);
                t.locked |= e.count != 2 || e.balance != 0;
                t.crease |= e.sharp;
            }
        }
        for t in &self.tips {
            if t.locked || t.ring.len() < 3 || !(t.sum < 240. || t.sum < 265. && t.crease) {
                continue;
            }
            let mut radii = Vec::with_capacity(t.ring.len());
            let mut offset = [0.; 3];
            for j in &t.ring {
                let diff = sub(t.p, self.tips[*j].p);
                radii.push(len(diff));
                for (v, d) in offset.iter_mut().zip(diff) {
                    *v += d;
                }
            }
            radii.sort_by(f64::total_cmp);
            let n = radii.len();
            let median = (radii[(n - 1) / 2] + radii[n / 2]) * 0.5;
            let scale = len(t.normal) * median * n as f64;
            if scale <= 0. {
                continue;
            }
            let protrusion = dot(offset, t.normal) / scale;
            if protrusion > 0.35 {
                result.tips.push(Candidate {
                    p: t.p,
                    cone: t.sum,
                    extreme: t.sum < 160. && protrusion > 0.5,
                });
            }
        }
        result
    }
}

struct Candidate {
    p: [f64; 3],
    cone: f64,
    extreme: bool,
}

pub(super) struct Candidates {
    tips: Vec<Candidate>,
    lateral_fallback: bool,
}

impl Candidates {
    pub fn find(&self, bounds: &Bounds, class: Option<AssetClass>) -> Option<String> {
        let [w, h, d] = std::array::from_fn(|i| bounds.hi[i] - bounds.lo[i]);
        if h <= 0. {
            return None;
        }
        let lateral = if w >= d { 0 } else { 2 };
        let humanoid = matches!(class, Some(AssetClass::Hero | AssetClass::Npc))
            || (h > 1.2 * w.min(d) && h > 0.8 * w.max(d));
        let mut count = 0;
        let mut worst = (360., 0.);
        let mut extreme = false;
        for t in &self.tips {
            let band = (t.p[1] - bounds.lo[1]) / h;
            let outer = (2. * t.p[lateral] - bounds.hi[lateral] - bounds.lo[lateral]).abs()
                > 0.80 * w.max(d);
            let character = humanoid || class == Some(AssetClass::Monster);
            if character
                && (band < 0.08
                    || humanoid && band > 0.85
                    || self.lateral_fallback && outer && (0.25..=0.74).contains(&band))
            {
                continue;
            }
            count += 1;
            extreme |= t.extreme;
            if t.cone < worst.0 {
                worst = (t.cone, band);
            }
        }
        (count >= 3 || extreme).then(|| {
            format!(
                "{count} outward spike tips, worst cone {:.1} deg at height {:.3}",
                worst.0, worst.1
            )
        })
    }
}
