//! Anisotropic XPBD cloth solver (CPU / WASM fallback path).
//!
//! Physics model, all in SI units from [`FabricSpec`] (via [`SolverMaterial`]):
//! - **Membrane**: per-triangle strain-based constraints in the grain frame: warp stretch, weft
//!   stretch and warp/weft shear, each with compliance `1 / (stiffness * area)`. Strain past the
//!   fabric's lock point stiffens 40x (yarn jamming); compression is softened by the buckling
//!   ratio so wrinkles form as soft folds instead of sharp creases.
//! - **Bending**: quadratic isometric bending (Bergou et al. 2006) on every interior hinge with
//!   compliance `(A0 + A1) / B`, where `B` blends warp/weft bending rigidity by hinge direction.
//!   That scale reproduces the continuum energy `B * kappa^2 / 2` per unit area on a cylinder.
//! - **Sewing**: barycentric seam and dart constraints, ramped in gently while panels close.
//! - **Contact**: vertex-vs-SDF with cached contact planes and Coulomb friction, plus body-point
//!   vs cloth-triangle pushes for small features (see [`crate::collide`]).
//!
//! Substep-based XPBD ("small steps"): one constraint pass per substep, 12 substeps per frame.

use crate::arrange::{
    close_darts_for_placement, is_center_label, place_panel, place_sleeve_framed, place_trim,
    ArrangeCtx, InnerShell, TrimAnchor,
};
use crate::avatar::{AvatarBodyForm, AvatarMesh, AvatarPose, ParametricAvatar, Vec3};
use crate::closures::{
    garment_layer_for_role, BeltLoopSim, ButtonClosure, ButtonSim, ZipperClosure, ZipperSim,
};
use crate::collide::{push_triangle_off_points, BodyPointGrid};
use crate::diagnostics::{drape_quality, segment_triangle, DrapeQuality};
use crate::drawstring::{DrawstringSim, EyeletAnchor};
use crate::material::{MaterialSet, SolverMaterial, LOCK_STIFFENING};
use crate::mesher::{edge_sewn_length_mm, mesh_pattern_piece_with_stations, PanelMesh};
use crate::seam_physics::compute_seam_band_data;
use crate::self_collide::{resolve_edge_contacts, resolve_flips, resolve_self_contacts, ClothSpatialHash, EdgeContact, SelfContact, Untangle};
use crate::sizing_map::{SizingBounds, SizingMap};
use crate::vbd::{GrabState, VbdGpuMeta, VbdSolverState, VBD_SUBSTEPS};
use modelist_core::curve::{edge_total_length, eval_edge_point, invert_edge_arc_length};
use modelist_core::model::{
    ArrangementZone, BodyMeasurements, EdgeRef, FabricSpec, PatternPiece, Point2, SeamFold,
    StitchingGraph,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

/// XPBD substeps per 60 Hz frame.
pub const SUBSTEPS: u32 = 12;
/// Target cloth mesh edge length, mm.
pub const MESH_SPACING_MM: f64 = 20.0;
/// Frames of gentle seam closing under low gravity.
pub(crate) const SEW_FRAMES: u32 = 30;
/// Frames over which gravity ramps up to full once seams are closed.
pub(crate) const SETTLE_FRAMES: u32 = 15;
/// Frames simulated before the first render so seams are already closed.
pub(crate) const INIT_FRAMES: u32 = SEW_FRAMES + 10;
/// Cloth triangles closer than this to the body get the body-point test, m.
const NEAR_BAND: f32 = 0.012;
/// Largest displacement a vertex may take in one substep, m (explosion guard).
pub(crate) const MAX_STEP: f32 = 0.02;
/// Largest outward speed a contact may give a vertex in one substep, m (no bouncing).
pub(crate) const MAX_SEPARATION: f32 = 0.0003;
/// How far a supported waistline may sink below where it was placed, m.
const WAIST_SLACK: f32 = 0.015;
/// Clearance an outer garment layer is placed at around the inner layer's cloth, m.
const LAYER_PLACE_GAP: f32 = 0.010;
/// Substeps between edge-edge contact searches (contacts are re-measured every substep).
const EDGE_DETECT_EVERY: u32 = 12;
/// Frames between global intersection analyses (their pushes stay active in between).
const UNTANGLE_EVERY: u32 = 2;
/// Gap a turned trim is laid at outside the piece it folds over, m.
const TURN_GAP: f32 = 0.004;
/// Air gap kept between two garment layers on top of their half thicknesses, m.
const LAYER_AIR_GAP: f32 = 0.0022;
/// Search radius for the cloth of another layer, m.
const LAYER_SEARCH: f32 = 0.03;
/// Deepest a vertex may sit on the wrong side of another layer and still be pushed back, m.
/// Deeper "hits" are cloth on the far side of a fold or limb, not a crossing.
const LAYER_MAX_DEPTH: f32 = 0.02;
/// Least cosine between a vertex normal and another layer's triangle normal for the two to be
/// stacked. Parts that sit side by side (an inner sleeve against an outer side panel at the
/// armpit) face each other and are not layered relative to one another.
const LAYER_MIN_ALIGN: f32 = 0.3;
/// Largest push a layer contact applies per substep, m: small overlaps left by the placement
/// resolve over a few frames instead of in one jolt.
const LAYER_MAX_PUSH: f32 = 0.001;
/// Longest gentle sewing phase of an outer layer, frames. An outer garment is wrapped around
/// the bigger inner one, so its seams start wide open; strong sewing only starts once they meet.
const LAYER_MAX_SEW_FRAMES: u32 = 150;
/// Seam gap below which an outer layer's gentle sewing phase may end, mm.
const LAYER_SEWN_GAP_MM: f32 = 12.0;
/// Frames all layers then settle together.
const LAYER_COUPLE_FRAMES: u32 = 10;

/// Pins vertex `a` to the point `(1 - w) * b0 + w * b1` of the mating seam.
#[derive(Debug, Clone)]
pub(crate) struct BarySew {
    pub a: usize,
    pub b0: usize,
    pub b1: usize,
    pub w: f32,
}

/// `(piece, side, dart, leg)` -> leg vertices with their fraction from edge (0) to apex (1).
type DartLegMap = HashMap<(Uuid, i8, Uuid, u8), Vec<(usize, f64)>>;

#[derive(Debug, Clone)]
pub(crate) struct BoundVert {
    pub global_idx: usize,
    pub sewn_frac: f64,
}

/// Membrane element: `f_u = sum cu_i x_i` and `f_v = sum cv_i x_i` are the deformed warp and weft
/// directions (columns of the deformation gradient).
#[derive(Debug, Clone)]
pub(crate) struct TriElem {
    pub v: [usize; 3],
    pub cu: [f32; 3],
    pub cv: [f32; 3],
    pub area: f32,
    pub slot: u16,
    /// Rest positions in the grain frame `(warp, weft)`, metres.
    pub ruv: [(f32, f32); 3],
}

#[derive(Debug, Clone)]
pub(crate) struct HingeElem {
    pub v: [usize; 4],
    pub k: [f32; 4],
    /// Rest area of the two triangles, m2.
    pub area2: f32,
    /// sin^2 of the angle between the hinge edge and the warp (1 = warp yarns are bent).
    pub warp_w: f32,
    pub slot: u16,
}

/// One-way long-range stretch limit between two vertices of the same panel, aligned with the
/// warp or the weft. An inextensible sheet can bend and fold but the straight-line distance
/// between two of its points never exceeds their flat distance, so the tether only engages once
/// the yarns pass their lock strain. It makes stretch converge across a whole panel in a single
/// pass instead of one triangle per iteration.
#[derive(Debug, Clone)]
pub(crate) struct Tether {
    pub i: usize,
    pub j: usize,
    pub rest: f32,
    /// 0 = warp-aligned, 1 = weft-aligned
    pub axis: u8,
    pub slot: u16,
    /// Fabric width this tether stands for, m. Sized from the mesh density so that all tethers
    /// crossing a section add up to the fabric's real tensile stiffness.
    pub width: f32,
}

/// Mesh edge with a hard stretch limit (Provot strain limiting). Its limit blends the fabric's
/// warp and weft lock strain by direction, plus the extra bias extension that shear allows.
#[derive(Debug, Clone)]
pub(crate) struct EdgeLimit {
    pub i: usize,
    pub j: usize,
    pub rest: f32,
    /// cos^2 of the angle to the warp.
    pub warp_c2: f32,
    pub slot: u16,
}

/// Extra extension a 45-degree bias edge may take through yarn shear before it locks.
const BIAS_EXTENSION: f32 = 0.12;

/// Length limit on a whole seam line (one panel edge, darts folded): a drawstring that pulls
/// waistlines, necklines and hems back to their sewn length in one projection, which per-edge
/// passes cannot do for a stretched hoop.
#[derive(Debug, Clone)]
pub(crate) struct ChainLimit {
    pub verts: Vec<usize>,
    pub max_len: f32,
}

#[derive(Debug, Clone)]
pub(crate) struct ElasticChain {
    pub verts: Vec<usize>,
    pub seg_rest_orig: Vec<f32>,
    pub target_ratio: f32,
    pub stiffness_n_m: f32,
    pub width_m: f32,
    pub total_orig: f32,
}

#[derive(Debug, Clone)]
pub(crate) struct ElasticRing {
    pub verts: Vec<usize>,
    pub weld_copies: Vec<(usize, usize)>,
    pub total_orig: f32,
    pub target_ratio: f32,
    pub stiffness_n_m: f32,
    pub width_m: f32,
}

fn build_elastic_rings(elastic_chains: &[ElasticChain], vert_root: &[usize]) -> Vec<ElasticRing> {
    let mut rings = Vec::new();
    let mut used = vec![false; elastic_chains.len()];
    for i in 0..elastic_chains.len() {
        if used[i] || elastic_chains[i].verts.len() < 2 {
            continue;
        }
        used[i] = true;
        let mut path = elastic_chains[i].verts.clone();
        let mut weld_copies: Vec<(usize, usize)> = Vec::new();
        let mut total_orig = elastic_chains[i].total_orig;
        let mut ratio_num = elastic_chains[i].target_ratio * total_orig;
        let mut stiffness = elastic_chains[i].stiffness_n_m;
        let mut width = elastic_chains[i].width_m;

        loop {
            let head_root = vert_root[path[0]];
            let tail_root = vert_root[*path.last().unwrap()];
            if head_root == tail_root {
                break;
            }
            let mut matched = None;
            for j in 0..elastic_chains.len() {
                if used[j] || elastic_chains[j].verts.len() < 2 {
                    continue;
                }
                if (elastic_chains[j].target_ratio - elastic_chains[i].target_ratio).abs() > 0.15 {
                    continue;
                }
                let c = &elastic_chains[j];
                if vert_root[c.verts[0]] == tail_root {
                    matched = Some((j, false));
                    break;
                }
                if vert_root[*c.verts.last().unwrap()] == tail_root {
                    matched = Some((j, true));
                    break;
                }
            }
            let Some((j, rev)) = matched else {
                break;
            };
            used[j] = true;
            let c = &elastic_chains[j];
            let join_idx = path.len() - 1;
            let tail_v = path[join_idx];
            if !rev {
                if c.verts[0] != tail_v {
                    weld_copies.push((c.verts[0], join_idx));
                }
                path.extend_from_slice(&c.verts[1..]);
            } else {
                let last_c = *c.verts.last().unwrap();
                if last_c != tail_v {
                    weld_copies.push((last_c, join_idx));
                }
                path.extend(c.verts[..c.verts.len() - 1].iter().rev().copied());
            }
            total_orig += c.total_orig;
            ratio_num += c.target_ratio * c.total_orig;
            stiffness = stiffness.max(c.stiffness_n_m);
            width = width.max(c.width_m);
        }

        if vert_root[path[0]] == vert_root[*path.last().unwrap()] && path.len() >= 4 {
            let last_v = path.pop().unwrap();
            if last_v != path[0] {
                weld_copies.push((last_v, 0));
            }
            rings.push(ElasticRing {
                verts: path,
                weld_copies,
                total_orig,
                target_ratio: ratio_num / total_orig.max(1e-6),
                stiffness_n_m: stiffness,
                width_m: width,
            });
        }
    }
    rings
}
/// Strain-limit passes per substep.
const LIMIT_PASSES: u32 = 2;
/// Bending passes per substep (with accumulated multipliers).
pub(crate) const BEND_PASSES: u32 = 2;
/// Bending gain compensating the unconverged XPBD iterations at the shipped substep/pass count.
/// Calibrated so the Peirce cantilever (ASTM D1388) test droops to 41.5 +- 5 degrees at both
/// 12 mm and 20 mm mesh spacing and any fabric weight (see `material_tests`).
const BEND_GAIN: f32 = 2.0;

/// Solver core without the avatar: particles, membrane, bending and sewing. Shared by the
/// fitting session and the material calibration tests.
pub(crate) struct ClothCore {
    pub pos: Vec<Vec3>,
    pub prev: Vec<Vec3>,
    pub inv_mass: Vec<f32>,
    pub pinned: Vec<bool>,
    pub tris: Vec<TriElem>,
    pub hinges: Vec<HingeElem>,
    hinge_lambda: Vec<Vec3>,
    pub tethers: Vec<Tether>,
    pub chains: Vec<ChainLimit>,
    pub elastic_chains: Vec<ElasticChain>,
    pub elastic_rings: Vec<ElasticRing>,
    pub edges: Vec<EdgeLimit>,
    edge_max: Vec<f32>,
    tether_max: Vec<f32>,
    /// `(compliance, lock strain)` per tether.
    tether_alpha: Vec<(f32, f32)>,
    pub(crate) sew: Vec<BarySew>,
    pub mats: Vec<SolverMaterial>,
    tri_alpha: Vec<[f32; 3]>,
    hinge_alpha: Vec<f32>,
    pub(crate) vert_damp: Vec<f32>,
    pub(crate) vert_mass_mult: Vec<f32>,
    pub(crate) hinge_bend_mult: Vec<f32>,
    pub(crate) cross_seam_hinge_start: usize,
    pub(crate) cross_seam_enabled: bool,
    pub tri_elastic_target: Vec<f32>,
}

impl ClothCore {
    pub fn new(
        pos: Vec<Vec3>,
        tris: Vec<TriElem>,
        hinges: Vec<HingeElem>,
        mats: Vec<SolverMaterial>,
    ) -> Self {
        let n = pos.len();
        let nh = hinges.len();
        let ntri = tris.len();
        let mut core = Self {
            prev: pos.clone(),
            pos,
            inv_mass: vec![0.0; n],
            pinned: vec![false; n],
            tris,
            hinges,
            hinge_lambda: Vec::new(),
            tethers: Vec::new(),
            chains: Vec::new(),
            elastic_chains: Vec::new(),
            elastic_rings: Vec::new(),
            edges: Vec::new(),
            edge_max: Vec::new(),
            tether_max: Vec::new(),
            tether_alpha: Vec::new(),
            sew: Vec::new(),
            mats,
            tri_alpha: Vec::new(),
            hinge_alpha: Vec::new(),
            vert_damp: vec![0.0; n],
            vert_mass_mult: vec![1.0; n],
            hinge_bend_mult: vec![1.0; nh],
            cross_seam_hinge_start: nh,
            cross_seam_enabled: false,
            tri_elastic_target: vec![1.0; ntri],
        };
        core.refresh_materials();
        core
    }

    /// Recomputes lumped masses, compliances and damping after a material change.
    pub fn refresh_materials(&mut self) {
        let n = self.pos.len();
        let mut mass = vec![0.0_f32; n];
        let mut damp = vec![0.0_f32; n];
        let mut cnt = vec![0u32; n];
        self.tri_alpha.clear();
        for t in &self.tris {
            let m = &self.mats[t.slot as usize];
            let a = t.area.max(1e-8);
            for &vi in &t.v {
                mass[vi] += m.density * a / 3.0;
                damp[vi] += m.damping_rate;
                cnt[vi] += 1;
            }
            self.tri_alpha.push([
                1.0 / (m.e_warp * a),
                1.0 / (m.e_weft * a),
                1.0 / (m.g_shear * a),
            ]);
        }
        self.hinge_alpha = self
            .hinges
            .iter()
            .enumerate()
            .map(|(hi, h)| {
                let m = &self.mats[h.slot as usize];
                let mult = self.hinge_bend_mult.get(hi).copied().unwrap_or(1.0).max(1.0);
                let b = (m.b_warp * h.warp_w + m.b_weft * (1.0 - h.warp_w)).max(1e-9)
                    * BEND_GAIN
                    * mult;
                h.area2.max(1e-8) / b
            })
            .collect();
        if self.edges.is_empty() && !self.tris.is_empty() {
            self.edges = build_edge_limits(&self.tris);
        }
        self.edge_max = self
            .edges
            .iter()
            .map(|e| {
                let m = &self.mats[e.slot as usize];
                let c2 = e.warp_c2;
                let s2 = 1.0 - c2;
                let rest_scale = m.rest_warp * c2 + m.rest_weft * s2;
                let lock = m.lock_warp * c2 + m.lock_weft * s2 + BIAS_EXTENSION * 4.0 * c2 * s2;
                e.rest * rest_scale * (1.0 + lock)
            })
            .collect();
        self.tether_max = self
            .tethers
            .iter()
            .map(|t| {
                let m = &self.mats[t.slot as usize];
                let rest = if t.axis == 0 { m.rest_warp } else { m.rest_weft };
                t.rest * rest
            })
            .collect();
        self.tether_alpha = self
            .tethers
            .iter()
            .map(|t| {
                let m = &self.mats[t.slot as usize];
                let (e, lock) = if t.axis == 0 {
                    (m.e_warp, m.lock_warp)
                } else {
                    (m.e_weft, m.lock_weft)
                };
                // A strip of the tether's share of width acting over its length: k = E * w / L.
                (t.rest / (e * t.width.max(1e-6)), lock)
            })
            .collect();
        for i in 0..n {
            let mmult = self.vert_mass_mult.get(i).copied().unwrap_or(1.0).max(1.0);
            self.inv_mass[i] = if self.pinned[i] {
                0.0
            } else {
                1.0 / (mass[i] * mmult).max(1e-7)
            };
            self.vert_damp[i] = if cnt[i] > 0 {
                damp[i] / cnt[i] as f32
            } else {
                2.0
            };
        }
    }

    /// Integration with an extra per-substep velocity factor (quasi-static phases use < 1).
    pub fn integrate_damped(&mut self, dt: f32, gravity: Vec3, extra: f32) {
        let g = gravity.scale(dt * dt);
        for i in 0..self.pos.len() {
            if self.inv_mass[i] <= 0.0 {
                self.prev[i] = self.pos[i];
                continue;
            }
            let decay = (-self.vert_damp[i] * dt).exp() * extra;
            let mut v = self.pos[i].sub(self.prev[i]).scale(decay);
            let vl = v.len();
            if vl > MAX_STEP {
                v = v.scale(MAX_STEP / vl);
            }
            self.prev[i] = self.pos[i];
            self.pos[i] = self.pos[i].add(v).add(g);
        }
    }

    pub fn solve_sew(&mut self, max_pull: f32) {
        let pos = &mut self.pos;
        let inv = &self.inv_mass;
        for s in &self.sew {
            let pb = pos[s.b0].scale(1.0 - s.w).add(pos[s.b1].scale(s.w));
            let d = pb.sub(pos[s.a]);
            let len = d.len();
            if len < 1e-7 {
                continue;
            }
            let wa = inv[s.a];
            let wb0 = inv[s.b0] * (1.0 - s.w);
            let wb1 = inv[s.b1] * s.w;
            let wsum = wa + (1.0 - s.w) * wb0 + s.w * wb1;
            if wsum <= 1e-12 {
                continue;
            }
            let scale = if len > max_pull { max_pull / len } else { 1.0 };
            let corr = d.scale(scale / wsum);
            pos[s.a] = pos[s.a].add(corr.scale(wa));
            pos[s.b0] = pos[s.b0].sub(corr.scale(wb0));
            pos[s.b1] = pos[s.b1].sub(corr.scale(wb1));
        }
    }

    pub fn solve_sew_inelastic(&mut self, max_pull: f32) {
        let pos = &mut self.pos;
        let prev = &mut self.prev;
        let inv = &self.inv_mass;
        for s in &self.sew {
            let pb = pos[s.b0].scale(1.0 - s.w).add(pos[s.b1].scale(s.w));
            let d = pb.sub(pos[s.a]);
            let len = d.len();
            if len < 1e-7 {
                continue;
            }
            let wa = inv[s.a];
            let wb0 = inv[s.b0] * (1.0 - s.w);
            let wb1 = inv[s.b1] * s.w;
            let wsum = wa + (1.0 - s.w) * wb0 + s.w * wb1;
            if wsum <= 1e-12 {
                continue;
            }
            let scale = if len > max_pull { max_pull / len } else { 1.0 };
            let corr = d.scale(scale / wsum);
            let da = corr.scale(wa);
            let db0 = corr.scale(wb0);
            let db1 = corr.scale(wb1);
            pos[s.a] = pos[s.a].add(da);
            prev[s.a] = prev[s.a].add(da);
            pos[s.b0] = pos[s.b0].sub(db0);
            prev[s.b0] = prev[s.b0].sub(db0);
            pos[s.b1] = pos[s.b1].sub(db1);
            prev[s.b1] = prev[s.b1].sub(db1);
        }
    }

    pub fn solve_membrane(&mut self, dt: f32, elastic_engage: f32) {
        let inv_dt2 = 1.0 / (dt * dt);
        let pos = &mut self.pos;
        let inv = &self.inv_mass;
        let engage = elastic_engage.clamp(0.0, 1.0);
        for (ti, (t, alpha)) in self.tris.iter().zip(&self.tri_alpha).enumerate() {
            let m = &self.mats[t.slot as usize];
            let [i0, i1, i2] = t.v;
            let w = [inv[i0], inv[i1], inv[i2]];
            if w[0] + w[1] + w[2] <= 0.0 {
                continue;
            }
            let el_target = self.tri_elastic_target.get(ti).copied().unwrap_or(1.0);
            let weft_scale = 1.0 - (1.0 - el_target) * engage;
            // Warp and weft stretch.
            for (axis, c, rest, lock, a0) in [
                (0, &t.cu, m.rest_warp, m.lock_warp, alpha[0]),
                (1, &t.cv, m.rest_weft * weft_scale, m.lock_weft, alpha[1]),
            ] {
                let _ = axis;
                let f = pos[i0]
                    .scale(c[0])
                    .add(pos[i1].scale(c[1]))
                    .add(pos[i2].scale(c[2]));
                let l = f.len();
                if l < 1e-9 {
                    continue;
                }
                let cval = l - rest;
                let strain = cval / rest;
                let a = if strain > lock {
                    a0 / LOCK_STIFFENING
                } else if cval < 0.0 {
                    a0 / m.buckling
                } else {
                    a0
                };
                let wsum = w[0] * c[0] * c[0] + w[1] * c[1] * c[1] + w[2] * c[2] * c[2];
                let dl = -cval / (wsum + a * inv_dt2);
                let n = f.scale(dl / l);
                pos[i0] = pos[i0].add(n.scale(w[0] * c[0]));
                pos[i1] = pos[i1].add(n.scale(w[1] * c[1]));
                pos[i2] = pos[i2].add(n.scale(w[2] * c[2]));
            }
            // Warp/weft shear: cosine of the angle between the deformed yarn directions.
            let fu = pos[i0]
                .scale(t.cu[0])
                .add(pos[i1].scale(t.cu[1]))
                .add(pos[i2].scale(t.cu[2]));
            let fv = pos[i0]
                .scale(t.cv[0])
                .add(pos[i1].scale(t.cv[1]))
                .add(pos[i2].scale(t.cv[2]));
            let (lu, lv) = (fu.len(), fv.len());
            if lu < 1e-9 || lv < 1e-9 {
                continue;
            }
            let nu = fu.scale(1.0 / lu);
            let nv = fv.scale(1.0 / lv);
            let cval = nu.dot(nv);
            let dcdu = nv.sub(nu.scale(cval)).scale(1.0 / lu);
            let dcdv = nu.sub(nv.scale(cval)).scale(1.0 / lv);
            let g = [
                dcdu.scale(t.cu[0]).add(dcdv.scale(t.cv[0])),
                dcdu.scale(t.cu[1]).add(dcdv.scale(t.cv[1])),
                dcdu.scale(t.cu[2]).add(dcdv.scale(t.cv[2])),
            ];
            let wsum = w[0] * g[0].len_sq() + w[1] * g[1].len_sq() + w[2] * g[2].len_sq();
            if wsum < 1e-12 {
                continue;
            }
            let dl = -cval / (wsum + alpha[2] * inv_dt2);
            pos[i0] = pos[i0].add(g[0].scale(w[0] * dl));
            pos[i1] = pos[i1].add(g[1].scale(w[1] * dl));
            pos[i2] = pos[i2].add(g[2].scale(w[2] * dl));
        }
    }

    /// Pulls every over-long seam line back to its maximum length (one projection per line).
    pub fn solve_chain_limits(&mut self) {
        let pos = &mut self.pos;
        let inv = &self.inv_mass;
        let mut grad: Vec<Vec3> = Vec::new();
        for c in &self.chains {
            let n = c.verts.len();
            if n < 2 {
                continue;
            }
            let mut len = 0.0;
            grad.clear();
            grad.resize(n, Vec3::ZERO);
            for k in 0..n - 1 {
                let d = pos[c.verts[k + 1]].sub(pos[c.verts[k]]);
                let l = d.len();
                len += l;
                if l > 1e-9 {
                    let u = d.scale(1.0 / l);
                    grad[k] = grad[k].sub(u);
                    grad[k + 1] = grad[k + 1].add(u);
                }
            }
            let cval = len - c.max_len;
            if cval <= 0.0 {
                continue;
            }
            let mut wsum = 0.0;
            for k in 0..n {
                wsum += inv[c.verts[k]] * grad[k].len_sq();
            }
            if wsum < 1e-12 {
                continue;
            }
            let dl = -cval / wsum;
            for (&v, g) in c.verts.iter().zip(&grad) {
                pos[v] = pos[v].add(g.scale(inv[v] * dl));
            }
        }
    }

    /// Compliant contracting elastic band along an edge (jogger waistbands & ankle cuffs).
    pub fn solve_elastic_chains(&mut self, dt: f32, engage: f32) {
        if (self.elastic_chains.is_empty() && self.elastic_rings.is_empty()) || engage <= 1e-4 {
            return;
        }
        let inv_dt2 = 1.0 / (dt * dt);
        let pos = &mut self.pos;
        let prev = &mut self.prev;
        let inv = &self.inv_mass;
        for ec in &self.elastic_chains {
            let n = ec.verts.len();
            if n < 2 {
                continue;
            }
            let ratio = 1.0 - (1.0 - ec.target_ratio) * engage.clamp(0.0, 1.0);
            let k_band = (ec.stiffness_n_m * ec.width_m.max(0.28)).max(90.0);

            // Per-segment elastic springs toward `orig * ratio` (critically damped via `prev`).
            for _pass in 0..6 {
                for k in 0..n - 1 {
                    let u = ec.verts[k];
                    let v = ec.verts[k + 1];
                    let wsum = inv[u] + inv[v];
                    if wsum <= 1e-12 {
                        continue;
                    }
                    let orig = ec.seg_rest_orig[k];
                    let target = orig * ratio;
                    let d = pos[v].sub(pos[u]);
                    let l = d.len();
                    if l <= target || l < 1e-9 {
                        continue;
                    }
                    let alpha = orig / k_band;
                    let dl = (l - target) / (wsum + alpha * inv_dt2);
                    let corr = d.scale(dl / l);
                    let du = corr.scale(inv[u]);
                    let dv = corr.scale(inv[v]);
                    pos[u] = pos[u].add(du);
                    pos[v] = pos[v].sub(dv);
                    prev[u] = prev[u].add(du.scale(0.90));
                    prev[v] = prev[v].sub(dv.scale(0.90));
                }
            }
        }

        // Closed-ring radial hoop contraction: pulls stretched elastic loops (waistbands, cuffs)
        // uniformly inward toward their target circumference without O(1/N^2) stalling or seam tearing.
        let mut grad: Vec<Vec3> = Vec::new();
        for ring in &self.elastic_rings {
            let n = ring.verts.len();
            if n < 4 {
                continue;
            }
            let ratio = 1.0 - (1.0 - ring.target_ratio) * engage.clamp(0.0, 1.0);
            let target_len = ring.total_orig * ratio;
            let mut len = 0.0_f32;
            grad.clear();
            grad.resize(n, Vec3::ZERO);
            for k in 0..n {
                let k1 = (k + 1) % n;
                let d = pos[ring.verts[k1]].sub(pos[ring.verts[k]]);
                let l = d.len();
                len += l;
                if l > 1e-9 {
                    let u = d.scale(1.0 / l);
                    grad[k] = grad[k].sub(u);
                    grad[k1] = grad[k1].add(u);
                }
            }
            let cval = len - target_len;
            if cval <= 0.0 {
                continue;
            }
            let mut wsum = 0.0_f32;
            for k in 0..n {
                wsum += inv[ring.verts[k]] * grad[k].len_sq();
            }
            if wsum < 1e-12 {
                continue;
            }
            let k_band = (ring.stiffness_n_m * ring.width_m.max(0.28)).max(90.0);
            let alpha = ring.total_orig / (k_band * 120.0);
            let dl = -cval / (wsum + alpha * inv_dt2);
            let mut max_disp = 0.0_f32;
            for k in 0..n {
                let v = ring.verts[k];
                let d_len = grad[k].len() * inv[v] * dl.abs();
                if d_len > max_disp {
                    max_disp = d_len;
                }
            }
            let max_step = 0.0012_f32;
            let step_scale = if max_disp > max_step {
                max_step / max_disp
            } else {
                1.0
            };
            let eff_dl = dl * step_scale;
            for k in 0..n {
                let v = ring.verts[k];
                let dp = grad[k].scale(inv[v] * eff_dl);
                pos[v] = pos[v].add(dp);
                prev[v] = prev[v].add(dp.scale(0.95));
            }
            for &(copy_v, ring_k) in &ring.weld_copies {
                let v = ring.verts[ring_k];
                let dp = grad[ring_k].scale(inv[v] * eff_dl);
                pos[copy_v] = pos[copy_v].add(dp);
                prev[copy_v] = prev[copy_v].add(dp.scale(0.95));
            }

            // Wide waistband tape resists vertical rippling/dipping: smooth & level Y along the ring.
            if ring.total_orig > 0.45 {
                let eng = engage.clamp(0.0, 1.0);
                for _ in 0..3 {
                    let mut mean_y = 0.0_f32;
                    for &v in &ring.verts {
                        mean_y += pos[v].y;
                    }
                    mean_y /= n as f32;
                    let ys: Vec<f32> = ring.verts.iter().map(|&v| pos[v].y).collect();
                    for k in 0..n {
                        let v = ring.verts[k];
                        if inv[v] <= 1e-12 {
                            continue;
                        }
                        let y_prev = ys[(k + n - 1) % n];
                        let y_next = ys[(k + 1) % n];
                        let dy = (0.25 * (0.5 * (y_prev + y_next) - ys[k])
                            + 0.06 * (mean_y - ys[k]))
                            * eng;
                        pos[v].y += dy;
                        prev[v].y += dy * 0.95;
                    }
                    for &(copy_v, ring_k) in &ring.weld_copies {
                        let v = ring.verts[ring_k];
                        if inv[v] <= 1e-12 {
                            continue;
                        }
                        let y_prev = ys[(ring_k + n - 1) % n];
                        let y_next = ys[(ring_k + 1) % n];
                        let dy = (0.25 * (0.5 * (y_prev + y_next) - ys[ring_k])
                            + 0.06 * (mean_y - ys[ring_k]))
                            * eng;
                        pos[copy_v].y += dy;
                        prev[copy_v].y += dy * 0.95;
                    }
                }
            }
        }
    }

    /// Clamps every over-stretched mesh edge back to its lock length.
    pub fn solve_strain_limits(&mut self) {
        let pos = &mut self.pos;
        let inv = &self.inv_mass;
        for _ in 0..LIMIT_PASSES {
            for (e, &max_len) in self.edges.iter().zip(&self.edge_max) {
                let d = pos[e.j].sub(pos[e.i]);
                let l2 = d.len_sq();
                if l2 <= max_len * max_len {
                    continue;
                }
                let wsum = inv[e.i] + inv[e.j];
                if wsum <= 0.0 {
                    continue;
                }
                let l = l2.sqrt();
                let corr = d.scale((l - max_len) / (l * wsum));
                pos[e.i] = pos[e.i].add(corr.scale(inv[e.i]));
                pos[e.j] = pos[e.j].sub(corr.scale(inv[e.j]));
            }
        }
    }

    pub fn solve_tethers(&mut self, dt: f32) {
        let inv_dt2 = 1.0 / (dt * dt);
        let pos = &mut self.pos;
        let inv = &self.inv_mass;
        for ((t, &rest), &(alpha, lock)) in self
            .tethers
            .iter()
            .zip(&self.tether_max)
            .zip(&self.tether_alpha)
        {
            let d = pos[t.j].sub(pos[t.i]);
            let l = d.len();
            if l <= rest || l < 1e-9 {
                continue; // one-way: folding and bending never engage a tether
            }
            let wsum = inv[t.i] + inv[t.j];
            if wsum <= 0.0 {
                continue;
            }
            let c = l - rest;
            let a = if c / rest > lock { alpha / LOCK_STIFFENING } else { alpha };
            let dl = c / (wsum + a * inv_dt2);
            let corr = d.scale(dl / l);
            pos[t.i] = pos[t.i].add(corr.scale(inv[t.i]));
            pos[t.j] = pos[t.j].sub(corr.scale(inv[t.j]));
        }
    }

    /// Internal cloth forces for one substep: membrane, long-range tethers, stretch limits and
    /// bending. Sewing and contacts are handled by the caller.
    #[cfg(test)]
    pub fn solve_internal(&mut self, dt: f32) {
        self.begin_substep();
        self.solve_membrane(dt, 0.0);
        self.solve_tethers(dt);
        self.solve_strain_limits();
        for _ in 0..BEND_PASSES {
            self.solve_bending(dt);
        }
    }

    /// Resets the bending multipliers; call once at the start of every substep.
    pub fn begin_substep(&mut self) {
        self.hinge_lambda.clear();
        self.hinge_lambda.resize(self.hinges.len(), Vec3::ZERO);
    }

    /// One XPBD pass over the bending hinges with accumulated multipliers, so repeated passes
    /// converge to the true compliance instead of over-stiffening.
    pub fn solve_bending(&mut self, dt: f32) {
        if self.hinge_lambda.len() != self.hinges.len() {
            self.begin_substep();
        }
        let inv_dt2 = 1.0 / (dt * dt);
        let pos = &mut self.pos;
        let inv = &self.inv_mass;
        let limit = if self.cross_seam_enabled {
            self.hinges.len()
        } else {
            self.cross_seam_hinge_start.min(self.hinges.len())
        };
        for ((h, &alpha), lam) in self.hinges[..limit]
            .iter()
            .zip(&self.hinge_alpha[..limit])
            .zip(self.hinge_lambda[..limit].iter_mut())
        {
            let [a, b, c, d] = h.v;
            let k = h.k;
            let cvec = pos[a]
                .scale(k[0])
                .add(pos[b].scale(k[1]))
                .add(pos[c].scale(k[2]))
                .add(pos[d].scale(k[3]));
            let clen = cvec.len();
            let max_c = 0.65 * h.area2.sqrt();
            let cvec = if clen > max_c && clen > 1e-9 {
                cvec.scale((max_c + 0.25 * (clen - max_c)) / clen)
            } else {
                cvec
            };
            let wsum = inv[a] * k[0] * k[0]
                + inv[b] * k[1] * k[1]
                + inv[c] * k[2] * k[2]
                + inv[d] * k[3] * k[3];
            if wsum < 1e-12 {
                continue;
            }
            let at = alpha * inv_dt2;
            let dl = cvec.add(lam.scale(at)).scale(-1.0 / (wsum + at));
            *lam = lam.add(dl);
            pos[a] = pos[a].add(dl.scale(inv[a] * k[0]));
            pos[b] = pos[b].add(dl.scale(inv[b] * k[1]));
            pos[c] = pos[c].add(dl.scale(inv[c] * k[2]));
            pos[d] = pos[d].add(dl.scale(inv[d] * k[3]));
        }
    }

    /// Per-triangle `(warp strain, weft strain)`.
    pub fn tri_strains(&self) -> Vec<(f32, f32)> {
        self.tris
            .iter()
            .map(|t| {
                let m = &self.mats[t.slot as usize];
                let [i0, i1, i2] = t.v;
                let fu = self.pos[i0]
                    .scale(t.cu[0])
                    .add(self.pos[i1].scale(t.cu[1]))
                    .add(self.pos[i2].scale(t.cu[2]));
                let fv = self.pos[i0]
                    .scale(t.cv[0])
                    .add(self.pos[i1].scale(t.cv[1]))
                    .add(self.pos[i2].scale(t.cv[2]));
                (fu.len() / m.rest_warp - 1.0, fv.len() / m.rest_weft - 1.0)
            })
            .collect()
    }
}

/// Builds the grain-frame membrane element for a triangle with 2D rest positions (m).
pub(crate) fn make_tri(v: [usize; 3], p: [Point2; 3], grain: Point2, slot: u16) -> Option<TriElem> {
    let g = grain.normalized();
    let gp = Point2::new(-g.y, g.x);
    let uv = |q: Point2| (q.dot(g), q.dot(gp));
    let (u0, v0) = uv(p[0]);
    let (u1, v1) = uv(p[1]);
    let (u2, v2) = uv(p[2]);
    let (a, b, c, d) = (u1 - u0, u2 - u0, v1 - v0, v2 - v0);
    let det = a * d - b * c;
    if det.abs() < 1e-12 {
        return None;
    }
    let cu1 = (d / det) as f32;
    let cu2 = (-c / det) as f32;
    let cv1 = (-b / det) as f32;
    let cv2 = (a / det) as f32;
    Some(TriElem {
        v,
        cu: [-(cu1 + cu2), cu1, cu2],
        cv: [-(cv1 + cv2), cv1, cv2],
        area: (0.5 * det.abs()) as f32,
        slot,
        ruv: [
            (u0 as f32, v0 as f32),
            (u1 as f32, v1 as f32),
            (u2 as f32, v2 as f32),
        ],
    })
}

fn tri_grain_for_slot(grain: &[Point2], slots: &[u16], slot: u16) -> Point2 {
    slots
        .iter()
        .position(|s| *s == slot)
        .map(|k| grain[k])
        .unwrap_or(Point2::new(0.0, 1.0))
}

/// Unique mesh edges with their rest length and grain direction.
pub(crate) fn build_edge_limits(tris: &[TriElem]) -> Vec<EdgeLimit> {
    let mut seen: HashSet<(usize, usize)> = HashSet::new();
    let mut out = Vec::with_capacity(tris.len() * 3 / 2 + 8);
    for t in tris {
        for (a, b) in [(0usize, 1usize), (1, 2), (2, 0)] {
            let (i, j) = (t.v[a], t.v[b]);
            let key = if i < j { (i, j) } else { (j, i) };
            if !seen.insert(key) {
                continue;
            }
            let du = t.ruv[b].0 - t.ruv[a].0;
            let dv = t.ruv[b].1 - t.ruv[a].1;
            let rest = (du * du + dv * dv).sqrt();
            if rest < 1e-6 {
                continue;
            }
            out.push(EdgeLimit {
                i: key.0,
                j: key.1,
                rest,
                warp_c2: (du * du) / (rest * rest),
                slot: t.slot,
            });
        }
    }
    out
}

/// Builds the isometric bending hinge for edge `(x0, x1)` with opposite vertices `x2`, `x3`.
pub(crate) fn make_hinge(v: [usize; 4], p: [Point2; 4], grain: Point2, slot: u16) -> Option<HingeElem> {
    let cot = |o: Point2, a: Point2, b: Point2| -> f64 {
        let u = a.sub(o);
        let w = b.sub(o);
        let cr = u.perp_dot(w).abs();
        if cr < 1e-12 {
            0.0
        } else {
            u.dot(w) / cr
        }
    };
    let [x0, x1, x2, x3] = p;
    let c01 = cot(x0, x1, x2);
    let c02 = cot(x0, x1, x3);
    let c03 = cot(x1, x0, x2);
    let c04 = cot(x1, x0, x3);
    let a0 = 0.5 * x1.sub(x0).perp_dot(x2.sub(x0)).abs();
    let a1 = 0.5 * x1.sub(x0).perp_dot(x3.sub(x0)).abs();
    if a0 < 1e-12 || a1 < 1e-12 {
        return None;
    }
    let k = [c03 + c04, c01 + c02, -c01 - c03, -c02 - c04];
    if k.iter().any(|x| !x.is_finite() || x.abs() > 1e3) {
        return None;
    }
    let e = x1.sub(x0).normalized();
    let cos_g = e.dot(grain.normalized());
    Some(HingeElem {
        v,
        k: [k[0] as f32, k[1] as f32, k[2] as f32, k[3] as f32],
        area2: (a0 + a1) as f32,
        warp_w: (1.0 - cos_g * cos_g).clamp(0.0, 1.0) as f32,
        slot,
    })
}

/// Builds warp/weft-aligned tethers for one panel. `rest` holds 2D rest positions in metres,
/// `grain` the panel's unit warp direction.
pub(crate) fn build_tethers(
    rest: &[Point2],
    range: std::ops::Range<usize>,
    grain: Point2,
    slot: u16,
    vertex_area: f32,
    out: &mut Vec<Tether>,
) {
    const SPANS: [f64; 2] = [0.07, 0.18];
    // Each vertex starts about one tether per span and axis, so a section crossed by tethers of
    // span L sees (L / vertex_area) of them per metre: width = vertex_area / L / spans gives a
    // total of exactly E per metre of fabric.
    let width_for = |span: f64| vertex_area / (span as f32 * SPANS.len() as f32);
    const COS_TOL: f64 = 0.985; // ~10 degrees
    let g = grain.normalized();
    let gp = Point2::new(-g.y, g.x);
    let cell = 0.03;
    let mut grid: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for i in range.clone() {
        let p = rest[i];
        grid.entry(((p.x / cell).floor() as i64, (p.y / cell).floor() as i64))
            .or_default()
            .push(i);
    }
    let mut seen: HashSet<(usize, usize)> = HashSet::new();
    for i in range {
        let p = rest[i];
        for (axis, dir) in [(0u8, g), (1u8, gp)] {
            for sign in [1.0, -1.0] {
                for span in SPANS {
                    let target = p.add(dir.scale(sign * span));
                    let (cx, cy) = ((target.x / cell).floor() as i64, (target.y / cell).floor() as i64);
                    let mut best: Option<(f64, usize)> = None;
                    for gx in cx - 1..=cx + 1 {
                        for gy in cy - 1..=cy + 1 {
                            let Some(list) = grid.get(&(gx, gy)) else { continue };
                            for &j in list {
                                if j == i {
                                    continue;
                                }
                                let d = rest[j].sub(p);
                                let l = d.len();
                                if l < span * 0.7 || l > span * 1.3 {
                                    continue;
                                }
                                if (d.dot(dir) * sign) / l < COS_TOL {
                                    continue;
                                }
                                let err = rest[j].dist(target);
                                if best.is_none_or(|b| err < b.0) {
                                    best = Some((err, j));
                                }
                            }
                        }
                    }
                    if let Some((_, j)) = best {
                        let key = if i < j { (i, j) } else { (j, i) };
                        if seen.insert(key) {
                            out.push(Tether {
                                i,
                                j,
                                rest: rest[i].dist(rest[j]) as f32,
                                axis,
                                slot,
                                width: width_for(span),
                            });
                        }
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Sim3dOptions {
    pub mesh_spacing_mm: f64,
    pub enable_self_collision: bool,
    pub wind_mps: [f32; 3],
    pub use_vbd: bool,
}

impl Default for Sim3dOptions {
    fn default() -> Self {
        Self {
            mesh_spacing_mm: MESH_SPACING_MM,
            enable_self_collision: true,
            wind_mps: [0.0, 0.0, 0.0],
            use_vbd: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sim3dStats {
    pub vertex_count: usize,
    pub triangle_count: usize,
    pub sew_pair_count: usize,
    pub step_count: u32,
    pub max_strain_pct: f32,
    pub avg_clearance_mm: f32,
    pub min_clearance_mm: f32,
    pub fabric_name: String,
    pub pose: AvatarPose,
    pub body_form: AvatarBodyForm,
    pub bust_y: f32,
    pub waist_y: f32,
    pub hip_y: f32,
    pub crotch_y: f32,
    pub neck_y: f32,
    pub measured_bust_mm: f32,
    pub measured_waist_mm: f32,
    pub measured_hip_mm: f32,
    pub measured_height_mm: f32,
    /// Darts cut into the 3D panels and sewn shut.
    pub darts_closed: usize,
    /// Mean vertex speed over the last frame, mm/s (near 0 once the drape has settled).
    pub motion_mm_s: f32,
    pub solver_mode: String,
    pub mesh_spacing_mm: f32,
    pub adaptive_mesh: bool,
    pub min_edge_mm: f32,
    pub max_edge_mm: f32,
    pub pin_count: usize,
    pub self_collision_enabled: bool,
    pub wind_speed_mps: f32,
    /// While garments are still being put on: the layer being dressed (1-based) and how many
    /// layers there are. Both 0 once dressed.
    #[serde(default)]
    pub dressing_layer: usize,
    #[serde(default)]
    pub dressing_layers: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Contact {
    pub q: Vec3,
    pub n: Vec3,
    pub at: Vec3,
    pub dist: f32,
}

/// What is left to put on when garments are dressed one layer at a time.
struct DressPlan {
    pieces: Vec<PatternPiece>,
    layers: Vec<u8>,
    stitching: StitchingGraph,
    measurements: BodyMeasurements,
    materials: MaterialSet,
    pose: AvatarPose,
    body_form: AvatarBodyForm,
    options: Sim3dOptions,
    /// Distinct layers, inner first.
    levels: Vec<u8>,
    /// Index in `levels` of the layer being put on now.
    stage: usize,
    /// Inverse masses to restore when the stage ends (the lower layers are frozen meanwhile).
    saved_inv_mass: Vec<f32>,
    /// Largest seam gap at the last check of the gentle sewing phase, mm.
    last_gap_mm: f32,
}

/// One-sided contact between a cloth vertex and a triangle of another garment layer.
/// `side = +1`: the vertex belongs to an outer layer and must stay outside the triangle;
/// `side = -1`: it belongs to an inner layer and must stay under it.
#[derive(Debug, Clone, Copy)]
struct LayerContact {
    tri: u32,
    bary: [f32; 3],
    side: f32,
    /// Stacked layers (normals aligned): the lower layer has priority and the side is fixed by
    /// the layer order. Otherwise the parts sit side by side and simply keep apart on the side
    /// they are on now, both giving way.
    stacked: bool,
    /// Same garment layer, different body zones (a sleeve against a torso panel): the two
    /// meet outside to outside, so the vertex must be on the triangle's outer side, and both
    /// give way.
    peer: bool,
    /// Sleeve against torso panel, outside to outside (same layer or not).
    zone: bool,
}

/// Least cosine between a cloth normal and the body's outward direction under it for the cloth
/// to count as lying the right way out (zone contacts).
const ZONE_UNFOLDED: f32 = 0.3;

/// Arrangement zone class of a vertex, for zone contacts.
const ZONE_OTHER: u8 = 0;
const ZONE_TORSO: u8 = 1;
const ZONE_SLEEVE: u8 = 2;

/// The zone rule: a vertex of one zone class and a triangle of another (a sleeve and a torso
/// panel) meet outside to outside when they face each other (`normal_dot`: cosine between the
/// vertex normal and the triangle normal) and the cloth lies the right way out over the body.
pub(crate) fn zone_pair(zv: u8, zt: u8, normal_dot: f32, unfolded: bool) -> bool {
    zv != ZONE_OTHER
        && zt != ZONE_OTHER
        && zv != zt
        && unfolded
        && normal_dot <= -crate::self_collide::ZONE_FACING
}

pub(crate) struct PanelRange {
    pub start: usize,
    pub end: usize,
    pub tri_start: usize,
    pub tri_end: usize,
}

/// Strictly decoupled, on-demand anisotropic VBD/XPBD cloth simulation of a garment on the avatar.
/// Allocated only while the 3D Fit Room is open; dropped on close.
pub struct ClothSimSession {
    pub avatar: ParametricAvatar,
    pub avatar_mesh: AvatarMesh,
    /// Shell fabric (kept for stats and API compatibility).
    pub fabric: FabricSpec,
    materials: MaterialSet,
    slot_roles: Vec<String>,
    options: Sim3dOptions,
    core: ClothCore,
    vbd: VbdSolverState,
    self_hash: ClothSpatialHash,
    self_contacts: Vec<SelfContact>,
    edge_contacts: Vec<EdgeContact>,
    /// Global intersection analysis of the cloth, refreshed every frame.
    untangle: Untangle,
    seam_welds: Vec<Vec<usize>>,
    tri_layer: Vec<u8>,
    avg_thickness: f32,
    /// Waist edge chains `(ordered vertices, sewn rest length m)`.
    waist_chains: Vec<(Vec<usize>, f32)>,
    /// Waistline support for lower-body garments: `(waist edge vertices, lowest allowed mean y)`.
    waist_support: Vec<(Vec<usize>, f32)>,
    triangles: Vec<u32>,
    body_points: BodyPointGrid,
    contacts: Vec<Contact>,
    vert_offset: Vec<f32>,
    vert_friction: Vec<f32>,
    vert_elastic_band: Vec<bool>,
    tri_near: Vec<bool>,
    scratch: Vec<u32>,
    step_count: u32,
    darts_closed: usize,
    motion_mm_s: f32,
    p99_motion_mm_s: f32,
    max_motion_mm_s: f32,
    min_edge_mm: f32,
    max_edge_mm: f32,
    /// Garment layer of each vertex (0 = closest to the body).
    vert_layer: Vec<u8>,
    /// Index (in the `pieces` the session was built from) of each vertex's piece.
    vert_piece: Vec<u32>,
    /// Distinct layers present, ascending. More than one turns on layer contacts.
    layers: Vec<u8>,
    vert_thickness: Vec<f32>,
    /// Per vertex: the nearest triangle of a lower layer and of a higher layer, refreshed every
    /// frame.
    layer_contacts: Vec<[Option<LayerContact>; 3]>,
    /// Zone class of each vertex (`ZONE_*`).
    vert_zone: Vec<u8>,
    /// Area-weighted vertex normals, refreshed with the layer and zone contacts.
    vert_normals: Vec<Vec3>,
    /// Cloth lying the right way out over the body (zone contacts apply), same refresh.
    vert_unfolded: Vec<bool>,
    /// The scene has both sleeves and torso panels: zone contacts are on.
    zone_peers: bool,
    /// How far each vertex can still move towards the body this substep, m (set by the body
    /// contact; layer contacts never push cloth further in than this).
    vert_room: Vec<f32>,
    /// Frames of gentle sewing before gravity and full seam strength come in.
    sew_frames: u32,
    /// Set while garments are still being put on (see [`Self::start_dressing`]).
    dress: Option<Box<DressPlan>>,
    pub flat_positions: Vec<f32>,
    pub flat_normals: Vec<f32>,
    pub flat_strain_pct: Vec<f32>,
    pub flat_tension_kpa: Vec<f32>,
    pub flat_clearance_mm: Vec<f32>,
    pub flat_seam_mask: Vec<f32>,
    vert_render_thick: Vec<f32>,
    open_boundary_edges: Vec<(usize, usize)>,
    drawstrings: Vec<DrawstringSim>,
    zippers: Vec<ZipperSim>,
    buttons: Vec<ButtonSim>,
    belt_loops: Vec<BeltLoopSim>,
    cloth_render_vert_count: usize,
    render_indices: Vec<u32>,
    render_positions: Vec<f32>,
    render_normals: Vec<f32>,
    render_colors: Vec<f32>,
    render_strain: Vec<f32>,
    render_tension: Vec<f32>,
    render_clearance: Vec<f32>,
    render_seam_mask: Vec<f32>,
}

impl ClothSimSession {
    pub fn new(
        pieces: &[PatternPiece],
        stitching: &StitchingGraph,
        measurements: &BodyMeasurements,
        fabric: &FabricSpec,
        pose: AvatarPose,
    ) -> Self {
        Self::new_with_form(pieces, stitching, measurements, fabric, pose, AvatarBodyForm::Female)
    }

    pub fn new_with_form(
        pieces: &[PatternPiece],
        stitching: &StitchingGraph,
        measurements: &BodyMeasurements,
        fabric: &FabricSpec,
        pose: AvatarPose,
        body_form: AvatarBodyForm,
    ) -> Self {
        Self::new_with_materials(
            pieces,
            stitching,
            measurements,
            &MaterialSet::single(fabric),
            pose,
            body_form,
        )
    }

    pub fn new_with_materials(
        pieces: &[PatternPiece],
        stitching: &StitchingGraph,
        measurements: &BodyMeasurements,
        materials: &MaterialSet,
        pose: AvatarPose,
        body_form: AvatarBodyForm,
    ) -> Self {
        Self::new_layered(pieces, &[], stitching, measurements, materials, pose, body_form)
    }

    pub fn new_with_options(
        pieces: &[PatternPiece],
        stitching: &StitchingGraph,
        measurements: &BodyMeasurements,
        materials: &MaterialSet,
        pose: AvatarPose,
        body_form: AvatarBodyForm,
        options: Sim3dOptions,
    ) -> Self {
        let mut sim = Self::new_unsettled_with_options(
            pieces,
            &[],
            &[],
            stitching,
            measurements,
            materials,
            pose,
            body_form,
            options,
        );
        sim.step(INIT_FRAMES);
        sim
    }

    /// Builds and settles a session where `layers[i]` is the garment layer of `pieces[i]`
    /// (0 = closest to the body; missing entries are 0).
    pub fn new_layered(
        pieces: &[PatternPiece],
        layers: &[u8],
        stitching: &StitchingGraph,
        measurements: &BodyMeasurements,
        materials: &MaterialSet,
        pose: AvatarPose,
        body_form: AvatarBodyForm,
    ) -> Self {
        let mut sim =
            Self::start_dressing(pieces, layers, stitching, measurements, materials, pose, body_form);
        if sim.dress.is_some() {
            while sim.dress.is_some() {
                sim.step(1);
            }
            sim.step(LAYER_COUPLE_FRAMES);
        }
        sim
    }

    /// Like [`Self::new_layered`], but returns as soon as the innermost layer has draped.
    pub fn start_dressing(
        pieces: &[PatternPiece],
        layers: &[u8],
        stitching: &StitchingGraph,
        measurements: &BodyMeasurements,
        materials: &MaterialSet,
        pose: AvatarPose,
        body_form: AvatarBodyForm,
    ) -> Self {
        Self::start_dressing_with_options(
            pieces,
            layers,
            stitching,
            measurements,
            materials,
            pose,
            body_form,
            Sim3dOptions::default(),
        )
    }

    pub fn start_dressing_with_options(
        pieces: &[PatternPiece],
        layers: &[u8],
        stitching: &StitchingGraph,
        measurements: &BodyMeasurements,
        materials: &MaterialSet,
        pose: AvatarPose,
        body_form: AvatarBodyForm,
        options: Sim3dOptions,
    ) -> Self {
        let layer_of = |pi: usize| layers.get(pi).copied().unwrap_or(0);
        let mut levels: Vec<u8> = (0..pieces.len()).filter(|&i| pieces[i].visible).map(layer_of).collect();
        levels.sort_unstable();
        levels.dedup();
        if levels.len() <= 1 {
            let mut sim = Self::new_unsettled_with_options(
                pieces,
                layers,
                &[],
                stitching,
                measurements,
                materials,
                pose,
                body_form,
                options,
            );
            sim.step(INIT_FRAMES);
            return sim;
        }
        let plan = DressPlan {
            pieces: pieces.to_vec(),
            layers: (0..pieces.len()).map(layer_of).collect(),
            stitching: stitching.clone(),
            measurements: measurements.clone(),
            materials: materials.clone(),
            pose,
            body_form,
            options,
            levels,
            stage: 0,
            saved_inv_mass: Vec::new(),
            last_gap_mm: f32::INFINITY,
        };
        let mut sim = Self::dress_stage(plan, 0, &[]);
        while sim.dress.as_ref().map(|d| d.stage == 0).unwrap_or(false) {
            sim.step(1);
        }
        sim
    }

    /// Dresses the outfit again after an edit, keeping every layer below `from_level` exactly
    /// where it settled in `prev`. Lower layers never feel the ones above them (they have
    /// priority), so this gives the same drape as dressing from scratch, minus the waiting.
    ///
    /// The caller guarantees that the pieces, fabrics, body and pose of those lower layers are
    /// unchanged (same pieces in the same order). Falls back to [`Self::start_dressing`] when
    /// `prev` is still dressing or nothing below `from_level` can be kept.
    #[allow(clippy::too_many_arguments)]
    pub fn redress_from(
        prev: &ClothSimSession,
        from_level: u8,
        pieces: &[PatternPiece],
        layers: &[u8],
        stitching: &StitchingGraph,
        measurements: &BodyMeasurements,
        materials: &MaterialSet,
        pose: AvatarPose,
        body_form: AvatarBodyForm,
    ) -> Self {
        let layer_of = |pi: usize| layers.get(pi).copied().unwrap_or(0);
        let mut levels: Vec<u8> = (0..pieces.len()).filter(|&i| pieces[i].visible).map(layer_of).collect();
        levels.sort_unstable();
        levels.dedup();
        let stage = levels.iter().position(|&l| l >= from_level).unwrap_or(levels.len());
        if prev.dress.is_some() || stage == 0 || stage >= levels.len() {
            return Self::start_dressing(pieces, layers, stitching, measurements, materials, pose, body_form);
        }
        let keep_below = levels[stage];
        let prefix = prev.vert_layer.iter().take_while(|&&l| l < keep_below).count();
        let settled = prev.core.pos[..prefix].to_vec();
        let plan = DressPlan {
            pieces: pieces.to_vec(),
            layers: (0..pieces.len()).map(layer_of).collect(),
            stitching: stitching.clone(),
            measurements: measurements.clone(),
            materials: materials.clone(),
            pose,
            body_form,
            options: prev.options,
            levels,
            stage,
            saved_inv_mass: Vec::new(),
            last_gap_mm: f32::INFINITY,
        };
        let sim = Self::dress_stage(plan, stage, &settled);
        if sim.core.pos.len() < prefix {
            // The kept layers do not match this outfit after all: dress from scratch.
            return Self::start_dressing(pieces, layers, stitching, measurements, materials, pose, body_form);
        }
        sim
    }

    /// Builds the scene for one dressing stage: every layer up to `levels[stage]`, the lower ones
    /// kept frozen exactly where they `settled` (their vertices come first, in the same order),
    /// the new one placed around that settled cloth.
    fn dress_stage(mut plan: DressPlan, stage: usize, settled: &[Vec3]) -> Self {
        let level = plan.levels[stage];
        let keep: Vec<usize> = (0..plan.pieces.len()).filter(|&i| plan.layers[i] <= level).collect();
        let sub_pieces: Vec<PatternPiece> = keep.iter().map(|&i| plan.pieces[i].clone()).collect();
        let sub_layers: Vec<u8> = keep.iter().map(|&i| plan.layers[i]).collect();
        let mut sim = Self::new_unsettled_with_options(
            &sub_pieces,
            &sub_layers,
            settled,
            &plan.stitching,
            &plan.measurements,
            &plan.materials,
            plan.pose,
            plan.body_form,
            plan.options,
        );
        // Piece indices refer to this stage's subset: map them to the full outfit.
        for vp in &mut sim.vert_piece {
            *vp = keep[*vp as usize] as u32;
        }
        let saved = sim.core.inv_mass.clone();
        for w in sim.core.inv_mass.iter_mut().take(settled.len()) {
            *w = 0.0;
        }
        sim.sew_frames = SEW_FRAMES;
        plan.stage = stage;
        plan.saved_inv_mass = saved;
        plan.last_gap_mm = f32::INFINITY;
        sim.dress = Some(Box::new(plan));
        sim
    }

    /// Called after every frame while dressing: gentle sewing lasts until the new layer's seams
    /// meet (bounded), then it settles; at the end of a stage the next layer is put on.
    fn advance_dressing(&mut self) {
        if self.dress.is_none() {
            return;
        }
        if self.step_count + 1 == self.sew_frames && self.sew_frames < LAYER_MAX_SEW_FRAMES {
            // Keep sewing gently while the seams are open and still closing; a seam that has
            // stopped closing (an eased waistband) will not close faster by waiting.
            let gap = self.seam_gap_stats_mm().1;
            let closing = gap < 0.95 * self.dress.as_ref().map(|d| d.last_gap_mm).unwrap_or(f32::INFINITY);
            if gap > LAYER_SEWN_GAP_MM && closing {
                self.sew_frames += 5;
            }
            if let Some(d) = self.dress.as_mut() {
                d.last_gap_mm = gap;
            }
        }
        if self.step_count < self.sew_frames + SETTLE_FRAMES {
            return;
        }
        let mut plan = self.dress.take().expect("dressing plan");
        let last = plan.stage + 1 == plan.levels.len();
        self.core.inv_mass = std::mem::take(&mut plan.saved_inv_mass);
        if last {
            return;
        }
        let settled = self.core.pos.clone();
        let next = plan.stage + 1;
        *self = Self::dress_stage(*plan, next, &settled);
    }

    /// `(layer being put on, number of layers)` while the outfit is still being dressed.
    pub fn dressing_progress(&self) -> Option<(usize, usize)> {
        self.dress.as_ref().map(|d| (d.stage + 1, d.levels.len()))
    }


    /// Builds the session with panels at their initial arrangement, before any simulation.
    #[doc(hidden)]
    pub fn new_unsettled(
        pieces: &[PatternPiece],
        layers: &[u8],
        settled: &[Vec3],
        stitching: &StitchingGraph,
        measurements: &BodyMeasurements,
        materials: &MaterialSet,
        pose: AvatarPose,
        body_form: AvatarBodyForm,
    ) -> Self {
        Self::new_unsettled_with_options(
            pieces,
            layers,
            settled,
            stitching,
            measurements,
            materials,
            pose,
            body_form,
            Sim3dOptions::default(),
        )
    }

    #[doc(hidden)]
    pub fn new_unsettled_with_options(
        pieces: &[PatternPiece],
        layers: &[u8],
        settled: &[Vec3],
        stitching: &StitchingGraph,
        measurements: &BodyMeasurements,
        materials: &MaterialSet,
        pose: AvatarPose,
        body_form: AvatarBodyForm,
        options: Sim3dOptions,
    ) -> Self {
        let adaptive = options.mesh_spacing_mm <= 0.0;
        let spacing_mm = if adaptive { 0.0 } else { options.mesh_spacing_mm.clamp(6.0, 35.0) };
        let avatar = ParametricAvatar::from_measurements_with_form(measurements, pose, body_form);
        let avatar_mesh = avatar.build_render_mesh();
        let body_points = BodyPointGrid::build(&avatar_mesh, 0.02);

        // Vertical anchors for isometric placement (style-split panels keep their relative
        // height). Each garment layer is drafted in its own 2D frame (and may sit anywhere on
        // the canvas), so each layer has its own anchors.
        let mut tops: HashMap<u8, (f64, f64)> = HashMap::new();
        for (pi, p) in pieces.iter().enumerate().filter(|(_, p)| p.visible) {
            let top = p
                .seam_loop
                .edges
                .iter()
                .map(|e| e.start.y)
                .fold(f64::NEG_INFINITY, f64::max);
            let e = tops
                .entry(layers.get(pi).copied().unwrap_or(0))
                .or_insert((f64::NEG_INFINITY, f64::NEG_INFINITY));
            match p.arrangement_zone {
                ArrangementZone::FrontTorso | ArrangementZone::BackTorso => e.0 = e.0.max(top),
                ArrangementZone::FrontSkirt | ArrangementZone::BackSkirt => e.1 = e.1.max(top),
                _ => {}
            }
        }
        let ctx_for = |layer: u8| {
            let (t, k) = tops.get(&layer).copied().unwrap_or((0.0, 0.0));
            ArrangeCtx {
                torso_top_mm: if t.is_finite() { t } else { 0.0 },
                skirt_top_mm: if k.is_finite() { k } else { 0.0 },
            }
        };

        let mut slot_roles: Vec<String> = Vec::new();
        let mut positions: Vec<Vec3> = Vec::new();
        let mut rest2d: Vec<Point2> = Vec::new();
        let mut tri_idx: Vec<[usize; 3]> = Vec::new();
        let mut tri_grain: Vec<Point2> = Vec::new();
        let mut tri_slot: Vec<u16> = Vec::new();
        let mut hinge_idx: Vec<[usize; 4]> = Vec::new();
        let mut hinge_slot: Vec<u16> = Vec::new();
        let mut hinge_grain: Vec<Point2> = Vec::new();
        let mut panels: Vec<PanelRange> = Vec::new();
        let mut sew: Vec<BarySew> = Vec::new();
        let mut darts_closed = 0usize;
        let mut min_edge_mm = f64::INFINITY;
        let mut max_edge_mm = 0.0_f64;

        let mut edge_vert_map: HashMap<(Uuid, i8, Uuid), Vec<BoundVert>> = HashMap::new();
        let mut dart_map: DartLegMap = HashMap::new();
        let mut sewn_len: HashMap<(Uuid, Uuid), f64> = HashMap::new();
        let mut pre_sewn_len: HashMap<(Uuid, Uuid), f64> = HashMap::new();
        let mut piece_sizing_map: HashMap<Uuid, SizingMap> = HashMap::new();
        for p in pieces {
            for (ei, e) in p.seam_loop.edges.iter().enumerate() {
                let total = edge_total_length(e).max(1.0);
                sewn_len.insert((p.id, e.id), total);
                if p.visible {
                    pre_sewn_len.insert((p.id, e.id), edge_sewn_length_mm(p, ei).max(1.0));
                }
            }
            if adaptive && p.visible {
                let sm = materials.solver_material(&p.fabric_role);
                piece_sizing_map.insert(
                    p.id,
                    SizingMap::from_piece(p, stitching, pieces, &sm, SizingBounds::default()),
                );
            }
        }
        let edge_stations = build_conformal_edge_stations(
            pieces,
            stitching,
            &piece_sizing_map,
            &pre_sewn_len,
            if adaptive { 14.0 } else { spacing_mm },
        );
        // Trims are laid onto their partner seams once every other panel is placed.
        let mut trims: Vec<(usize, usize, PanelMesh)> = Vec::new(); // (piece idx, panel idx, mesh)

        // Pieces are placed inner layer first, so each outer layer wraps around the cloth
        // already placed under it.
        let layer_of = |pi: usize| layers.get(pi).copied().unwrap_or(0);
        let mut order: Vec<usize> = (0..pieces.len()).collect();
        order.sort_by_key(|&pi| layer_of(pi));
        let mut vert_layer: Vec<u8> = Vec::new();
        let mut vert_piece: Vec<u32> = Vec::new();
        let mut vert_zone: Vec<u8> = Vec::new();
        let mut placed_zones: Vec<(ArrangementZone, usize, usize, u8)> = Vec::new();
        let mut shell = InnerShell { gap: LAYER_PLACE_GAP, ..Default::default() };
        let mut shell_layer: Option<u8> = None;

        // Multi-part sleeves (top and under sleeve sewn to each other) are placed as one tube.
        let sleeve_links = sleeve_part_links(pieces, stitching);
        for pi in order {
            let p = &pieces[pi];
            if !p.visible {
                continue;
            }
            let layer = layer_of(pi);
            if shell_layer != Some(layer) {
                shell = InnerShell { gap: LAYER_PLACE_GAP, ..Default::default() };
                for &(z, a, b, l) in &placed_zones {
                    if l < layer {
                        shell.add(z, &positions[a..b]);
                    }
                }
                shell_layer = Some(layer);
            }
            let unfold = p.mirror_fold_edge.is_some();
            let spawn_pair = !unfold && p.cut_quantity == 2;
            let sides: &[(bool, i8)] = if spawn_pair {
                &[(false, 1), (true, -1)]
            } else {
                &[(false, 1)]
            };
            let slot = match slot_roles.iter().position(|r| *r == p.fabric_role) {
                Some(s) => s as u16,
                None => {
                    slot_roles.push(p.fabric_role.clone());
                    (slot_roles.len() - 1) as u16
                }
            };

            let piece_sizing = piece_sizing_map.get(&p.id);

            for &(mirror_x, side) in sides {
                let pm_opt = mesh_pattern_piece_with_stations(
                    p,
                    mirror_x,
                    unfold,
                    spacing_mm,
                    piece_sizing,
                    Some(&edge_stations),
                );
                let Some(pm) = pm_opt else {
                    continue;
                };
                min_edge_mm = min_edge_mm.min(pm.min_edge_mm);
                max_edge_mm = max_edge_mm.max(pm.max_edge_mm);
                let zone = if mirror_x && pm.arrangement_zone == ArrangementZone::SleeveLeft {
                    ArrangementZone::SleeveRight
                } else {
                    pm.arrangement_zone
                };
                let start = positions.len();
                let framed = sleeve_group_frame(p, &pm, pieces, &sleeve_links, |q| {
                    mesh_pattern_piece_with_stations(
                        q,
                        mirror_x,
                        q.mirror_fold_edge.is_some(),
                        spacing_mm,
                        piece_sizing_map.get(&q.id),
                        Some(&edge_stations),
                    )
                });
                let center_x = side_panel_center_x(p, &pm, pieces, stitching);
                let placed = if let Some((own, frame)) = framed {
                    place_sleeve_framed(&avatar, &own, &frame, zone, &shell, true)
                } else if pm.darts_closed > 0 {
                    let closed = close_darts_for_placement(&pm);
                    place_panel(&avatar, &closed, p, zone, side as f32, spawn_pair, &ctx_for(layer_of(pi)), &shell, center_x)
                } else {
                    place_panel(&avatar, &pm, p, zone, side as f32, spawn_pair, &ctx_for(layer_of(pi)), &shell, center_x)
                };
                positions.extend(placed);
                vert_layer.resize(positions.len(), layer);
                vert_piece.resize(positions.len(), pi as u32);
                vert_zone.resize(
                    positions.len(),
                    match zone {
                        ArrangementZone::FrontTorso | ArrangementZone::BackTorso => ZONE_TORSO,
                        ArrangementZone::SleeveLeft | ArrangementZone::SleeveRight => ZONE_SLEEVE,
                        _ => ZONE_OTHER,
                    },
                );
                if positions.len() <= settled.len() {
                    // A lower layer that already draped: keep it where it settled.
                    let end = positions.len();
                    positions[start..].copy_from_slice(&settled[start..end]);
                }
                placed_zones.push((zone, start, positions.len(), layer));
                rest2d.extend(pm.raw_2d_mm.iter().map(|q| Point2::new(q.x * 0.001, q.y * 0.001)));
                let tri_start = tri_idx.len();
                for (k, t) in pm.triangles.iter().enumerate() {
                    tri_idx.push([start + t[0], start + t[1], start + t[2]]);
                    tri_grain.push(pm.tri_grain[k]);
                    tri_slot.push(slot);
                }
                let grain0 = pm.tri_grain.first().copied().unwrap_or(Point2::new(0.0, 1.0));
                for h in &pm.hinges {
                    hinge_idx.push([start + h[0], start + h[1], start + h[2], start + h[3]]);
                    hinge_slot.push(slot);
                    hinge_grain.push(grain0);
                }
                for br in &pm.boundary_refs {
                    edge_vert_map
                        .entry((p.id, br.side_sign, br.edge_id))
                        .or_default()
                        .push(BoundVert {
                            global_idx: start + br.vertex_idx,
                            sewn_frac: br.sewn_frac,
                        });
                }
                for dr in &pm.dart_refs {
                    dart_map
                        .entry((p.id, dr.side_sign, dr.dart_id, dr.leg))
                        .or_default()
                        .push((start + dr.vertex_idx, dr.frac));
                }
                for &(eid, len) in &pm.edge_sewn_len_mm {
                    sewn_len.insert((p.id, eid), len.max(1.0));
                }
                darts_closed += pm.darts_closed;

                // Close the sleeve tube (back underarm <-> front underarm).
                if matches!(zone, ArrangementZone::SleeveLeft | ArrangementZone::SleeveRight)
                    && p.seam_loop.edges.len() >= 5
                    && !sleeve_links.iter().any(|l| l.0 == p.id || l.2 == p.id)
                {
                    let e_bu = p.seam_loop.edges[1].id;
                    let e_fu = p.seam_loop.edges[4].id;
                    if let (Some(va), Some(vb)) = (
                        edge_vert_map.get(&(p.id, side, e_bu)),
                        edge_vert_map.get(&(p.id, side, e_fu)),
                    ) {
                        let ca: Vec<(usize, f64)> =
                            va.iter().map(|v| (v.global_idx, v.sewn_frac)).collect();
                        let cb: Vec<(usize, f64)> =
                            vb.iter().map(|v| (v.global_idx, 1.0 - v.sewn_frac)).collect();
                        pair_chains_barycentric(&ca, &cb, &mut sew);
                    }
                }
                let panel_idx = panels.len();
                panels.push(PanelRange {
                    start,
                    end: positions.len(),
                    tri_start,
                    tri_end: tri_idx.len(),
                });
                if zone == ArrangementZone::FlatCustom {
                    trims.push((pi, panel_idx, pm));
                }
            }

            // Close centre seams between mirrored L/R copies (centre back/front, crotch, seat).
            if spawn_pair {
                for edge in &p.seam_loop.edges {
                    let lbl = edge.label.to_lowercase();
                    let centre = lbl.contains("center back")
                        || lbl.contains("centre back")
                        || lbl.contains("center front")
                        || lbl.contains("centre front");
                    let legs = matches!(
                        p.arrangement_zone,
                        ArrangementZone::FrontLeg | ArrangementZone::BackLeg
                    ) && (lbl.contains("crotch") || lbl.contains("seat"));
                    if !(centre || legs) {
                        continue;
                    }
                    if p.zippers.iter().any(|z| z.edge_id == edge.id) {
                        continue;
                    }
                    if let (Some(vl), Some(vr)) = (
                        edge_vert_map.get(&(p.id, 1, edge.id)),
                        edge_vert_map.get(&(p.id, -1, edge.id)),
                    ) {
                        let ca: Vec<(usize, f64)> =
                            vl.iter().map(|v| (v.global_idx, v.sewn_frac)).collect();
                        let cb: Vec<(usize, f64)> =
                            vr.iter().map(|v| (v.global_idx, v.sewn_frac)).collect();
                        pair_chains_barycentric(&ca, &cb, &mut sew);
                    }
                }
            }
        }

        // Ordered vertex chains of every waist edge (for fit diagnostics).
        let mut waist_chains: Vec<(Vec<usize>, f32)> = Vec::new();
        for p in pieces.iter().filter(|p| p.visible) {
            for e in p.seam_loop.edges.iter().filter(|e| e.label.to_lowercase().contains("waist")) {
                for side in [1i8, -1i8] {
                    if let Some(vs) = edge_vert_map.get(&(p.id, side, e.id)) {
                        let mut ordered: Vec<(f64, usize)> = vs.iter().map(|v| (v.sewn_frac, v.global_idx)).collect();
                        ordered.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                        let rest_m = (*sewn_len.get(&(p.id, e.id)).unwrap_or(&0.0) * 0.001) as f32;
                        waist_chains.push((ordered.into_iter().map(|o| o.1).collect(), rest_m));
                    }
                }
            }
        }

        // Seam-line length limits and elastic bands: every meshed panel edge, ordered along the edge.
        let mut chain_specs: Vec<(Vec<usize>, f32, u16)> = Vec::new();
        let mut elastic_specs: Vec<(Vec<usize>, f32, f32, f32)> = Vec::new();
        for p in pieces.iter().filter(|p| p.visible) {
            let slot = slot_roles.iter().position(|r| *r == p.fabric_role).unwrap_or(0) as u16;
            for e in &p.seam_loop.edges {
                for side in [1i8, -1i8] {
                    let Some(vs) = edge_vert_map.get(&(p.id, side, e.id)) else { continue };
                    if vs.len() < 3 {
                        continue;
                    }
                    let mut ordered: Vec<(f64, usize)> = vs.iter().map(|v| (v.sewn_frac, v.global_idx)).collect();
                    ordered.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                    ordered.dedup_by(|a, b| a.1 == b.1);
                    let verts: Vec<usize> = ordered.into_iter().map(|o| o.1).collect();
                    let rest = (*sewn_len.get(&(p.id, e.id)).unwrap_or(&0.0) * 0.001) as f32;
                    if let Some(el) = e.elastic {
                        if el.target_ratio < 0.995 {
                            elastic_specs.push((
                                verts.clone(),
                                (el.target_ratio as f32).clamp(0.45, 0.99),
                                (el.stiffness_n_m as f32).clamp(40.0, 1200.0),
                                (el.width_mm as f32 * 0.001).clamp(0.008, 0.12),
                            ));
                        }
                    }
                    if rest > 0.01 {
                        chain_specs.push((verts, rest, slot));
                    }
                }
            }
        }

        // Seam bindings (arc-length matched on the sewn length, so closed darts never bunch).
        let mut seen: HashSet<(usize, usize, usize, i32)> = HashSet::new();
        // Vertices on turned seams: no bending across them, so the pieces fold back freely.
        let mut turned_verts: HashSet<usize> = HashSet::new();
        for binding in &stitching.bindings {
            let turned = binding.fold == SeamFold::Turned;
            let (spans_a, spans_b) = aligned_interface_spans(
                &binding.interface_a.edges,
                &binding.interface_b.edges,
                &sewn_len,
            );
            for side in [1i8, -1i8] {
                let ca = build_interface_chain_with_spans(
                    &binding.interface_a.edges,
                    &spans_a,
                    side,
                    &edge_vert_map,
                );
                let cb = build_interface_chain_with_spans(
                    &binding.interface_b.edges,
                    &spans_b,
                    side,
                    &edge_vert_map,
                );
                if ca.is_empty() || cb.is_empty() {
                    continue;
                }
                let mut local = Vec::new();
                pair_chains_barycentric(&ca, &cb, &mut local);
                for sc in local {
                    if turned {
                        turned_verts.extend([sc.a, sc.b0, sc.b1]);
                    }
                    if seen.insert((sc.a, sc.b0, sc.b1, (sc.w * 1000.0).round() as i32)) {
                        sew.push(sc);
                    }
                }
            }
        }

        // Dart legs are sewn back together (edge end to edge end, apex to apex).
        let mut dart_keys: Vec<(Uuid, i8, Uuid)> = dart_map
            .keys()
            .filter(|k| k.3 == 0)
            .map(|k| (k.0, k.1, k.2))
            .collect();
        dart_keys.sort();
        for (pid, side, did) in dart_keys {
            if let (Some(a), Some(b)) = (
                dart_map.get(&(pid, side, did, 0)),
                dart_map.get(&(pid, side, did, 1)),
            ) {
                pair_chains_barycentric(a, b, &mut sew);
            }
        }

        // Trims: lay each one onto the seam it is sewn to. A trim sewn only to other trims (a
        // collar on its stand) waits until those are placed, so trims are laid in passes.
        if !trims.is_empty() {
            let mut unplaced: HashSet<Uuid> = trims.iter().map(|(pi, _, _)| pieces[*pi].id).collect();
            let mut pending: Vec<usize> = (0..trims.len()).collect();
            while !pending.is_empty() {
                let (nb_sum, nb_cnt) = neighbour_sums(&positions, &tri_idx);
                let mut deferred: Vec<usize> = Vec::new();
                let mut placed_now: Vec<Uuid> = Vec::new();
                for &ti in &pending {
                    let (pi, panel_idx, pm) = &trims[ti];
                    let piece = &pieces[*pi];
                    let range = &panels[*panel_idx];
                    let mut anchors: Vec<TrimAnchor> = Vec::new();
                    let mut waits = false;
                    for binding in &stitching.bindings {
                        let a_has = binding.interface_a.edges.iter().any(|e| e.piece_id == piece.id);
                        let b_has = binding.interface_b.edges.iter().any(|e| e.piece_id == piece.id);
                        let (own, other) = match (a_has, b_has) {
                            (true, false) => (&binding.interface_a, &binding.interface_b),
                            (false, true) => (&binding.interface_b, &binding.interface_a),
                            _ => continue,
                        };
                        if other.edges.iter().any(|e| unplaced.contains(&e.piece_id)) {
                            waits = true;
                            continue;
                        }
                        let turned = binding.fold == SeamFold::Turned;
                        let (own_spans, other_spans) =
                            aligned_interface_spans(&own.edges, &other.edges, &sewn_len);
                        for side in [1i8, -1i8] {
                            let own_chain = build_interface_chain_with_spans(
                                &own.edges,
                                &own_spans,
                                side,
                                &edge_vert_map,
                            );
                            let other_chain = build_interface_chain_with_spans(
                                &other.edges,
                                &other_spans,
                                side,
                                &edge_vert_map,
                            );
                            if other_chain.len() < 2 {
                                continue;
                            }
                            for &(g, u) in &own_chain {
                                if g < range.start || g >= range.end {
                                    continue;
                                }
                                let (mut target, mut away) =
                                    chain_point(&other_chain, u, &positions, &nb_sum, &nb_cnt);
                                if turned {
                                    // Fold back over the outside of the piece it is sewn to.
                                    let (_, out) = avatar.eval_sdf(target);
                                    target = target.add(out.scale(TURN_GAP));
                                    away = away.scale(-1.0).add(out.scale(0.35)).normalized();
                                }
                                anchors.push(TrimAnchor {
                                    local_idx: g - range.start,
                                    target,
                                    away,
                                });
                            }
                        }
                    }
                    if anchors.is_empty() && waits {
                        deferred.push(ti);
                        continue;
                    }
                    placed_now.push(piece.id);
                    if let Some(mut newpos) = place_trim(pm, &anchors) {
                        // The two copies of a cut-2 trim overlap at the centre front when they
                        // extend past it (a waistband underlap): start them on either side of each
                        // other. Copies sewn together at a centre-front seam meet edge to edge and
                        // stay where they are, or the shift opens a step at the seam.
                        let joined_at_cf = piece.seam_loop.edges.iter().any(|e| {
                            let l = e.label.to_lowercase();
                            (l.contains("center front") || l.contains("centre front"))
                                && !piece.zippers.iter().any(|z| z.edge_id == e.id)
                        });
                        if piece.cut_quantity == 2
                            && piece.mirror_fold_edge.is_none()
                            && !joined_at_cf
                        {
                            let is_second = trims
                                .iter()
                                .take_while(|(_, pidx, _)| *pidx < *panel_idx)
                                .any(|(other_pi, _, _)| *other_pi == *pi);
                            let radial_shift = if is_second { -0.003_f32 } else { 0.003_f32 };
                            for p in &mut newpos {
                                if p.z > 0.0 && p.x.abs() < 0.05 {
                                    let (_, out) = avatar.eval_sdf(*p);
                                    *p = p.add(out.scale(radial_shift));
                                }
                            }
                        }
                        positions[range.start..range.end].copy_from_slice(&newpos);
                    }
                }
                for id in placed_now {
                    unplaced.remove(&id);
                }
                if deferred.len() == pending.len() {
                    break;
                }
                pending = deferred;
            }
        }

        // Settled lower layers keep their draped shape (trims included).
        if !settled.is_empty() && settled.len() <= positions.len() {
            positions[..settled.len()].copy_from_slice(settled);
        }

        // Make every panel's front face point away from the body (correct two-sided shading).
        for pr in &panels {
            let mut score = 0.0_f32;
            let step = ((pr.tri_end - pr.tri_start) / 40).max(1);
            for t in (pr.tri_start..pr.tri_end).step_by(step) {
                let [a, b, c] = tri_idx[t];
                let n = positions[b].sub(positions[a]).cross(positions[c].sub(positions[a]));
                let ctr = positions[a].add(positions[b]).add(positions[c]).scale(1.0 / 3.0);
                let (_, out) = avatar.eval_sdf(ctr);
                score += n.normalized().dot(out);
            }
            if score < 0.0 {
                for t in &mut tri_idx[pr.tri_start..pr.tri_end] {
                    t.swap(1, 2);
                }
            }
        }

        // Waistline support: skirts, trousers and the waistbands sewn to them keep their
        // waist near where it was placed (stands in for waistband and closure tension).
        let lower_body: HashSet<Uuid> = pieces
            .iter()
            .filter(|p| {
                matches!(
                    p.arrangement_zone,
                    ArrangementZone::FrontSkirt
                        | ArrangementZone::BackSkirt
                        | ArrangementZone::FrontLeg
                        | ArrangementZone::BackLeg
                )
            })
            .map(|p| p.id)
            .collect();
        let mut supported: HashSet<Uuid> = lower_body.clone();
        for b in &stitching.bindings {
            let touches_lower = b
                .interface_a
                .edges
                .iter()
                .chain(&b.interface_b.edges)
                .any(|e| lower_body.contains(&e.piece_id));
            if touches_lower {
                for e in b.interface_a.edges.iter().chain(&b.interface_b.edges) {
                    if let Some(p) = pieces.iter().find(|p| p.id == e.piece_id) {
                        if p.arrangement_zone == ArrangementZone::FlatCustom {
                            supported.insert(p.id);
                        }
                    }
                }
            }
        }
        let mut waist_support: Vec<(Vec<usize>, f32)> = Vec::new();
        for p in pieces.iter().filter(|p| p.visible && supported.contains(&p.id)) {
            for e in p.seam_loop.edges.iter().filter(|e| e.label.to_lowercase().contains("waist")) {
                for side in [1i8, -1i8] {
                    if let Some(vs) = edge_vert_map.get(&(p.id, side, e.id)) {
                        let mut verts: Vec<usize> = vs.iter().map(|v| v.global_idx).collect();
                        verts.sort_unstable();
                        verts.dedup();
                        if verts.is_empty() {
                            continue;
                        }
                        let mean = verts.iter().map(|&v| positions[v].y).sum::<f32>() / verts.len() as f32;
                        waist_support.push((verts, mean - WAIST_SLACK));
                    }
                }
            }
        }

        // Elements.
        let mats: Vec<SolverMaterial> = slot_roles.iter().map(|r| materials.solver_material(r)).collect();
        let mut tris = Vec::with_capacity(tri_idx.len());
        let mut triangles = Vec::with_capacity(tri_idx.len() * 3);
        for (k, t) in tri_idx.iter().enumerate() {
            if let Some(te) = make_tri(*t, [rest2d[t[0]], rest2d[t[1]], rest2d[t[2]]], tri_grain[k], tri_slot[k]) {
                tris.push(te);
                triangles.extend([t[0] as u32, t[1] as u32, t[2] as u32]);
            }
        }
        let hinges: Vec<HingeElem> = hinge_idx
            .iter()
            .enumerate()
            .filter_map(|(k, h)| {
                make_hinge(
                    *h,
                    [rest2d[h[0]], rest2d[h[1]], rest2d[h[2]], rest2d[h[3]]],
                    hinge_grain[k],
                    hinge_slot[k],
                )
            })
            .collect();

        let mut tethers = Vec::new();
        for pr in &panels {
            if pr.tri_start >= pr.tri_end {
                continue;
            }
            let area: f64 = tri_idx[pr.tri_start..pr.tri_end]
                .iter()
                .map(|t| 0.5 * rest2d[t[1]].sub(rest2d[t[0]]).perp_dot(rest2d[t[2]].sub(rest2d[t[0]])).abs())
                .sum();
            let vertex_area = (area / (pr.end - pr.start).max(1) as f64) as f32;
            build_tethers(
                &rest2d,
                pr.start..pr.end,
                tri_grain[pr.tri_start],
                tri_slot[pr.tri_start],
                vertex_area,
                &mut tethers,
            );
        }
        let chains: Vec<ChainLimit> = chain_specs
            .into_iter()
            .map(|(verts, rest, slot)| {
                // Average lock strain along the line, from its 2D direction against the grain.
                let m = &mats[slot as usize];
                let mut lock_sum = 0.0;
                let mut w_sum = 0.0;
                let g = tri_grain_for_slot(&tri_grain, &tri_slot, slot);
                for w in verts.windows(2) {
                    let d = rest2d[w[1]].sub(rest2d[w[0]]);
                    let l = d.len();
                    if l < 1e-6 {
                        continue;
                    }
                    let c = (d.dot(g) / l) as f32;
                    let c2 = c * c;
                    let s2 = 1.0 - c2;
                    lock_sum += (m.lock_warp * c2 + m.lock_weft * s2 + BIAS_EXTENSION * 4.0 * c2 * s2) * l as f32;
                    w_sum += l as f32;
                }
                let lock = if w_sum > 0.0 { lock_sum / w_sum } else { m.lock_weft };
                ChainLimit { verts, max_len: rest * (1.0 + lock) }
            })
            .collect();
        let (seam_welds, vert_root) = build_seam_welds(positions.len(), &sew);
        let interior_hinge_count = hinges.len();
        let turned_roots: HashSet<usize> = turned_verts.iter().map(|&v| vert_root[v]).collect();
        let cross_hinges = build_cross_seam_hinges(
            &tri_idx,
            &tri_grain,
            &tri_slot,
            &rest2d,
            &vert_root,
            &turned_roots,
        );
        let mut hinges = hinges;
        hinges.extend(cross_hinges);

        let elastic_chains: Vec<ElasticChain> = elastic_specs
            .into_iter()
            .filter_map(|(verts, target_ratio, stiffness_n_m, width_m)| {
                let mut seg_rest_orig = Vec::with_capacity(verts.len().saturating_sub(1));
                let mut total_orig = 0.0_f32;
                for w in verts.windows(2) {
                    let l = rest2d[w[1]].sub(rest2d[w[0]]).len() as f32;
                    seg_rest_orig.push(l.max(1e-4));
                    total_orig += l;
                }
                if total_orig < 0.01 {
                    return None;
                }
                Some(ElasticChain {
                    verts,
                    seg_rest_orig,
                    target_ratio,
                    stiffness_n_m,
                    width_m,
                    total_orig,
                })
            })
            .collect();
        let elastic_rings = build_elastic_rings(&elastic_chains, &vert_root);
        let mut core = ClothCore::new(positions, tris, hinges, mats);
        core.cross_seam_hinge_start = interior_hinge_count;
        core.tethers = tethers;
        core.chains = chains;
        core.elastic_chains = elastic_chains;
        core.elastic_rings = elastic_rings;
        core.refresh_materials();
        core.sew = sew;
        let n = core.pos.len();
        let ntri = core.tris.len();
        let mut vert_panel = vec![0u16; n];
        for (pi, pr) in panels.iter().enumerate() {
            for v in pr.start..pr.end {
                if v < n {
                    vert_panel[v] = pi as u16;
                }
            }
        }
        let mut self_vert_layer = vec![1u8; n];
        let mut tri_layer = vec![1u8; ntri];
        for (ti, t) in core.tris.iter().enumerate() {
            let role = slot_roles.get(t.slot as usize).map(|s| s.as_str()).unwrap_or("shell");
            let g_lyr = vert_layer.get(t.v[0]).copied().unwrap_or(0).min(60);
            let lyr = g_lyr * 4 + garment_layer_for_role(role);
            tri_layer[ti] = lyr;
            for &vi in &t.v {
                if vi < n {
                    self_vert_layer[vi] = lyr;
                }
            }
        }
        let seam_band = compute_seam_band_data(
            pieces,
            stitching,
            &rest2d,
            &panels,
            &vert_panel,
            &edge_vert_map,
            &hinge_idx,
        );
        core.vert_mass_mult = seam_band.vert_mass_mult;
        let mut hinge_bend_mult = seam_band.hinge_bend_mult;
        if core.hinges.len() > hinge_bend_mult.len() {
            for h in &core.hinges[hinge_bend_mult.len()..] {
                let m0 = seam_band.vert_seam_mask.get(h.v[0]).copied().unwrap_or(0.0);
                let m1 = seam_band.vert_seam_mask.get(h.v[1]).copied().unwrap_or(0.0);
                let mult = if m0.max(m1) > 0.5 { 1.25 } else { 1.15 };
                hinge_bend_mult.push(mult);
            }
        }
        core.hinge_bend_mult = hinge_bend_mult;
        let mut tri_elastic_target = vec![1.0_f32; ntri];
        for p in pieces.iter().filter(|p| p.visible) {
            for e in &p.seam_loop.edges {
                let Some(el) = e.elastic else { continue };
                if el.target_ratio >= 0.995 {
                    continue;
                }
                let band_m = (el.width_mm * 0.001).clamp(0.015, 0.08);
                let band_sq = band_m * band_m;
                for side in [1_i8, -1_i8] {
                    let Some(bvs) = edge_vert_map.get(&(p.id, side, e.id)) else {
                        continue;
                    };
                    if bvs.is_empty() {
                        continue;
                    }
                    let p_idx = vert_panel
                        .get(bvs[0].global_idx)
                        .copied()
                        .unwrap_or(0) as usize;
                    let Some(pr) = panels.get(p_idx) else {
                        continue;
                    };
                    let mut min_x = f64::INFINITY;
                    let mut min_y = f64::INFINITY;
                    let mut max_x = f64::NEG_INFINITY;
                    let mut max_y = f64::NEG_INFINITY;
                    for bv in bvs {
                        let pt = rest2d[bv.global_idx];
                        min_x = min_x.min(pt.x);
                        min_y = min_y.min(pt.y);
                        max_x = max_x.max(pt.x);
                        max_y = max_y.max(pt.y);
                    }
                    min_x -= band_m;
                    min_y -= band_m;
                    max_x += band_m;
                    max_y += band_m;
                    for ti in pr.tri_start..pr.tri_end.min(ntri) {
                        let tv = core.tris[ti].v;
                        let c = rest2d[tv[0]]
                            .add(rest2d[tv[1]])
                            .add(rest2d[tv[2]])
                            .scale(1.0 / 3.0);
                        if c.x < min_x || c.x > max_x || c.y < min_y || c.y > max_y {
                            continue;
                        }
                        let mut best_d2 = f64::INFINITY;
                        if bvs.len() == 1 {
                            best_d2 = c.sub(rest2d[bvs[0].global_idx]).len_sq();
                        } else {
                            for w in bvs.windows(2) {
                                let a = rest2d[w[0].global_idx];
                                let b = rest2d[w[1].global_idx];
                                let ab = b.sub(a);
                                let l2 = ab.len_sq();
                                let d2 = if l2 < 1e-12 {
                                    c.sub(a).len_sq()
                                } else {
                                    let u = (c.sub(a).dot(ab) / l2).clamp(0.0, 1.0);
                                    c.sub(a.add(ab.scale(u))).len_sq()
                                };
                                if d2 < best_d2 {
                                    best_d2 = d2;
                                }
                            }
                        }
                        if best_d2 <= band_sq {
                            tri_elastic_target[ti] =
                                tri_elastic_target[ti].min(el.target_ratio as f32);
                        }
                    }
                }
            }
        }
        core.tri_elastic_target = tri_elastic_target;
        let mut vert_elastic_band = vec![false; n];
        for (ti, t) in core.tris.iter().enumerate() {
            if core.tri_elastic_target.get(ti).copied().unwrap_or(1.0) < 0.995 {
                for &v in &t.v {
                    if v < n {
                        vert_elastic_band[v] = true;
                    }
                }
            }
        }
        for ec in &core.elastic_chains {
            for &v in &ec.verts {
                if v < n {
                    vert_elastic_band[v] = true;
                }
            }
        }
        for hi in 0..core.cross_seam_hinge_start.min(core.hinges.len()) {
            let hv = core.hinges[hi].v;
            if vert_elastic_band[hv[0]] && vert_elastic_band[hv[1]] {
                core.hinge_bend_mult[hi] *= 8.0;
            }
        }
        core.refresh_materials();
        let vbd = VbdSolverState::new(&core);
        let self_tris_init: Vec<[usize; 3]> = core.tris.iter().map(|t| t.v).collect();
        let rest_m: Vec<[f32; 2]> = rest2d.iter().map(|q| [q.x as f32, q.y as f32]).collect();
        let mut self_hash =
            ClothSpatialHash::new(vert_panel, self_vert_layer, &core.sew, &seam_welds, &self_tris_init, &rest_m);
        self_hash.set_zones(vert_zone.clone());
        let mut edge_root_counts: HashMap<(usize, usize), usize> = HashMap::new();
        for tri in triangles.chunks_exact(3) {
            let (i0, i1, i2) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
            for &(a, b) in &[(i0, i1), (i1, i2), (i2, i0)] {
                let ra = vert_root.get(a).copied().unwrap_or(a);
                let rb = vert_root.get(b).copied().unwrap_or(b);
                let key = if ra < rb { (ra, rb) } else { (rb, ra) };
                *edge_root_counts.entry(key).or_insert(0) += 1;
            }
        }
        let mut sewn_vert = vec![false; n];
        for sc in &core.sew {
            if sc.a < n {
                sewn_vert[sc.a] = true;
            }
            if sc.b0 < n {
                sewn_vert[sc.b0] = true;
            }
            if sc.b1 < n {
                sewn_vert[sc.b1] = true;
            }
        }
        let mut open_boundary_edges = Vec::new();
        for tri in triangles.chunks_exact(3) {
            let (i0, i1, i2) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
            for &(a, b) in &[(i0, i1), (i1, i2), (i2, i0)] {
                let ra = vert_root.get(a).copied().unwrap_or(a);
                let rb = vert_root.get(b).copied().unwrap_or(b);
                let key = if ra < rb { (ra, rb) } else { (rb, ra) };
                if edge_root_counts.get(&key).copied().unwrap_or(0) == 1
                    && !(sewn_vert[a] && sewn_vert[b])
                {
                    open_boundary_edges.push((a, b));
                }
            }
        }
        let cloth_render_vert_count = 2 * n + 4 * open_boundary_edges.len();
        let mut init_norm = vec![Vec3::ZERO; n];
        for tri in triangles.chunks_exact(3) {
            let (i0, i1, i2) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
            let fnv = core.pos[i1]
                .sub(core.pos[i0])
                .cross(core.pos[i2].sub(core.pos[i0]));
            init_norm[i0] = init_norm[i0].add(fnv);
            init_norm[i1] = init_norm[i1].add(fnv);
            init_norm[i2] = init_norm[i2].add(fnv);
        }
        let mut init_normals = vec![0.0_f32; n * 3];
        for i in 0..n {
            let nm = init_norm[i].normalized();
            init_normals[i * 3..i * 3 + 3].copy_from_slice(&[nm.x, nm.y, nm.z]);
        }

        let mut drawstrings: Vec<DrawstringSim> = Vec::new();
        for (pi, p) in pieces.iter().enumerate() {
            if !p.visible || p.drawstrings.is_empty() {
                continue;
            }
            for ds in &p.drawstrings {
                let mut side_chains: Vec<(i8, Vec<usize>, f32)> = Vec::new();
                for side in [1_i8, -1_i8] {
                    if let Some(vs) = edge_vert_map.get(&(p.id, side, ds.casing_edge_id)) {
                        if vs.len() >= 3 {
                            let mut ordered: Vec<(f64, usize)> =
                                vs.iter().map(|v| (v.sewn_frac, v.global_idx)).collect();
                            ordered.sort_by(|a, b| {
                                a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal)
                            });
                            ordered.dedup_by(|a, b| a.1 == b.1);
                            let verts: Vec<usize> = ordered.into_iter().map(|o| o.1).collect();
                            let len_m: f32 = verts
                                .windows(2)
                                .map(|w| rest2d[w[1]].sub(rest2d[w[0]]).len() as f32)
                                .sum();
                            side_chains.push((side, verts, len_m));
                        }
                    }
                }
                if side_chains.is_empty() {
                    continue;
                }

                // Stitch casing edge into a closed ring when both halves meet via vert_root.
                let ds_ec: Vec<ElasticChain> = side_chains
                    .iter()
                    .map(|(_, verts, len_m)| ElasticChain {
                        seg_rest_orig: verts
                            .windows(2)
                            .map(|w| (rest2d[w[1]].sub(rest2d[w[0]]).len() as f32).max(1e-4))
                            .collect(),
                        verts: verts.clone(),
                        target_ratio: ds.tighten_ratio as f32,
                        stiffness_n_m: 220.0,
                        width_m: 0.02,
                        total_orig: *len_m,
                    })
                    .collect();
                let rings = build_elastic_rings(&ds_ec, &vert_root);
                let (ring_verts, ring_weld_copies, total_orig) = if let Some(r) = rings.into_iter().next() {
                    (r.verts, r.weld_copies, r.total_orig)
                } else {
                    (Vec::new(), Vec::new(), side_chains.iter().map(|c| c.2).sum())
                };

                let pick_eyelet = |verts: &[usize], side: i8| -> EyeletAnchor {
                    let front_at_start = core.pos[verts[0]].z >= core.pos[*verts.last().unwrap()].z;
                    let off_m = (ds.eyelet_offset_mm as f32 * 0.001).max(0.005);
                    let mut acc = 0.0_f32;
                    let mut top_vert = if front_at_start { verts[0] } else { *verts.last().unwrap() };
                    if front_at_start {
                        for w in verts.windows(2) {
                            acc += rest2d[w[1]].sub(rest2d[w[0]]).len() as f32;
                            top_vert = w[1];
                            if acc >= off_m {
                                break;
                            }
                        }
                    } else {
                        for w in verts.windows(2).rev() {
                            acc += rest2d[w[1]].sub(rest2d[w[0]]).len() as f32;
                            top_vert = w[0];
                            if acc >= off_m {
                                break;
                            }
                        }
                    }
                    let mut bottom_vert = top_vert;
                    if let Some(opp_id) = ds.opposite_edge_id {
                        if let Some(opp_vs) = edge_vert_map.get(&(p.id, side, opp_id)) {
                            let target2d = rest2d[top_vert];
                            let mut best_d2 = f64::INFINITY;
                            for bv in opp_vs {
                                let d2 = rest2d[bv.global_idx].sub(target2d).len_sq();
                                if d2 < best_d2 {
                                    best_d2 = d2;
                                    bottom_vert = bv.global_idx;
                                }
                            }
                        }
                    }
                    EyeletAnchor {
                        top_vert,
                        bottom_vert,
                        side_sign: side as f32,
                    }
                };

                let eyelets = if side_chains.len() >= 2 {
                    [
                        pick_eyelet(&side_chains[0].1, side_chains[0].0),
                        pick_eyelet(&side_chains[1].1, side_chains[1].0),
                    ]
                } else {
                    let v = &side_chains[0].1;
                    let mid = v.len() / 2;
                    [
                        pick_eyelet(&v[..=mid.max(1).min(v.len() - 1)], side_chains[0].0),
                        pick_eyelet(&v[mid..], -side_chains[0].0),
                    ]
                };

                drawstrings.push(DrawstringSim::new(
                    pi as u32,
                    ring_verts,
                    ring_weld_copies,
                    total_orig,
                    eyelets,
                    &core.pos,
                    &init_normals,
                    &avatar,
                    (ds.tail_length_mm as f32 * 0.001).max(0.05),
                    (ds.cord_radius_mm as f32 * 0.001).max(0.0015),
                    ds.tighten_ratio as f32,
                    hex_to_rgb(&ds.color_hex),
                ));
            }
        }

        let mut zippers: Vec<ZipperSim> = Vec::new();
        let mut buttons: Vec<ButtonSim> = Vec::new();
        let mut belt_loops: Vec<BeltLoopSim> = Vec::new();
        for (pi, p) in pieces.iter().enumerate() {
            if !p.visible {
                continue;
            }
            for z in &p.zippers {
                if let (Some(vl), Some(vr)) = (
                    edge_vert_map.get(&(p.id, 1, z.edge_id)),
                    edge_vert_map.get(&(p.id, -1, z.edge_id)),
                ) {
                    let mut left: Vec<(f64, usize)> =
                        vl.iter().map(|v| (v.sewn_frac, v.global_idx)).collect();
                    let mut right: Vec<(f64, usize)> =
                        vr.iter().map(|v| (v.sewn_frac, v.global_idx)).collect();
                    left.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                    right.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
                    if left.len() >= 2 && right.len() >= 2 {
                        let left_verts: Vec<usize> = left.iter().map(|x| x.1).collect();
                        let right_verts: Vec<usize> = left
                            .iter()
                            .map(|&(f, _)| {
                                right
                                    .iter()
                                    .min_by(|a, b| {
                                        (a.0 - f)
                                            .abs()
                                            .partial_cmp(&(b.0 - f).abs())
                                            .unwrap_or(std::cmp::Ordering::Equal)
                                    })
                                    .map(|x| x.1)
                                    .unwrap_or(right[0].1)
                            })
                            .collect();
                        let mut closure =
                            ZipperClosure::new(&core.pos, left_verts, right_verts, 1200.0, 0.08);
                        closure.zip_fraction = (z.zip_fraction as f32).clamp(0.0, 1.0);
                        zippers.push(ZipperSim {
                            piece_idx: pi as u32,
                            closure,
                            teeth_width_m: (z.teeth_width_mm as f32 * 0.001).clamp(0.002, 0.015),
                            color_rgb: hex_to_rgb(&z.color_hex),
                        });
                    }
                }
            }
            for b in &p.buttons {
                if let Some(vl) = edge_vert_map.get(&(p.id, 1, b.edge_id)) {
                    if let Some(anchor) = vl.iter().min_by(|x, y| {
                        (x.sewn_frac - b.param_t)
                            .abs()
                            .partial_cmp(&(y.sewn_frac - b.param_t).abs())
                            .unwrap_or(std::cmp::Ordering::Equal)
                    }) {
                        let anchor_vert = anchor.global_idx;
                        let post_vert = edge_vert_map
                            .get(&(p.id, -1, b.edge_id))
                            .and_then(|vr| {
                                vr.iter().min_by(|x, y| {
                                    (x.sewn_frac - b.param_t)
                                        .abs()
                                        .partial_cmp(&(y.sewn_frac - b.param_t).abs())
                                        .unwrap_or(std::cmp::Ordering::Equal)
                                })
                            })
                            .map(|v| v.global_idx)
                            .unwrap_or(anchor_vert);
                        buttons.push(ButtonSim {
                            piece_idx: pi as u32,
                            closure: ButtonClosure {
                                post_vert,
                                ring_verts: vec![anchor_vert],
                                shank_m: 0.004,
                            },
                            anchor_vert,
                            diameter_m: (b.diameter_mm as f32 * 0.001).clamp(0.008, 0.036),
                            color_rgb: hex_to_rgb(&b.color_hex),
                        });
                    }
                }
            }
            for bl in &p.belt_loops {
                let mut loops = Vec::new();
                for side in [1_i8, -1_i8] {
                    let Some(vb_list) = edge_vert_map.get(&(p.id, side, bl.base_edge_id)) else {
                        continue;
                    };
                    if vb_list.is_empty() {
                        continue;
                    }
                    let vt_list = bl
                        .top_edge_id
                        .and_then(|tid| edge_vert_map.get(&(p.id, side, tid)));
                    for &pt in &bl.positions_t {
                        let Some(bv) = vb_list.iter().min_by(|x, y| {
                            (x.sewn_frac - pt)
                                .abs()
                                .partial_cmp(&(y.sewn_frac - pt).abs())
                                .unwrap_or(std::cmp::Ordering::Equal)
                        }) else {
                            continue;
                        };
                        let vb = bv.global_idx;
                        let vt = vt_list
                            .and_then(|list| {
                                let p2 = rest2d[vb];
                                list.iter().min_by(|x, y| {
                                    rest2d[x.global_idx]
                                        .sub(p2)
                                        .len_sq()
                                        .partial_cmp(&rest2d[y.global_idx].sub(p2).len_sq())
                                        .unwrap_or(std::cmp::Ordering::Equal)
                                })
                            })
                            .map(|v| v.global_idx)
                            .unwrap_or(vb);
                        if vb != vt {
                            loops.push((vb, vt));
                        }
                    }
                }
                if !loops.is_empty() {
                    belt_loops.push(BeltLoopSim {
                        piece_idx: pi as u32,
                        loops,
                        width_m: (bl.width_mm as f32 * 0.001).clamp(0.005, 0.025),
                        arch_m: (bl.arch_mm as f32 * 0.001).clamp(0.002, 0.015),
                        color_rgb: hex_to_rgb(&materials.fabric_for_role(&p.fabric_role).color_hex),
                    });
                }
            }
        }

        let ds_render_verts: usize = drawstrings.iter().map(|d| d.render_vert_count()).sum();
        let hw_render_verts: usize = zippers.iter().map(|z| z.render_vert_count()).sum::<usize>()
            + buttons.iter().map(|b| b.render_vert_count()).sum::<usize>()
            + belt_loops.iter().map(|l| l.render_vert_count()).sum::<usize>();
        let n_render_verts = cloth_render_vert_count + ds_render_verts + hw_render_verts;
        let mut render_indices = Vec::with_capacity(
            triangles.len() * 2 + open_boundary_edges.len() * 6 + (ds_render_verts + hw_render_verts) * 6,
        );
        render_indices.extend_from_slice(&triangles);
        for tri in triangles.chunks_exact(3) {
            render_indices.push(n as u32 + tri[0]);
            render_indices.push(n as u32 + tri[2]);
            render_indices.push(n as u32 + tri[1]);
        }
        for ei in 0..open_boundary_edges.len() {
            let b = (2 * n + 4 * ei) as u32;
            render_indices.extend_from_slice(&[b, b + 1, b + 2, b, b + 2, b + 3]);
        }
        let mut ds_cursor = cloth_render_vert_count as u32;
        for ds in &drawstrings {
            ds.append_indices(ds_cursor, &mut render_indices);
            ds_cursor += ds.render_vert_count() as u32;
        }
        for z in &zippers {
            z.append_indices(ds_cursor, &mut render_indices);
            ds_cursor += z.render_vert_count() as u32;
        }
        for b in &buttons {
            b.append_indices(ds_cursor, &mut render_indices);
            ds_cursor += b.render_vert_count() as u32;
        }
        for bl in &belt_loops {
            bl.append_indices(ds_cursor, &mut render_indices);
            ds_cursor += bl.render_vert_count() as u32;
        }
        let avg_thickness = if core.mats.is_empty() {
            0.0005
        } else {
            core.mats.iter().map(|m| m.thickness).sum::<f32>() / core.mats.len() as f32
        };
        let mut sim = Self {
            avatar,
            avatar_mesh,
            fabric: materials.shell.clone(),
            materials: materials.clone(),
            slot_roles,
            options: Sim3dOptions {
                mesh_spacing_mm: spacing_mm,
                ..options
            },
            core,
            vbd,
            self_hash,
            self_contacts: Vec::new(),
            edge_contacts: Vec::new(),
            untangle: Untangle::default(),
            seam_welds,
            tri_layer,
            avg_thickness,
            waist_chains,
            waist_support,
            triangles,
            body_points,
            contacts: vec![
                Contact {
                    q: Vec3::ZERO,
                    n: Vec3::new(0.0, 1.0, 0.0),
                    at: Vec3::new(1e3, 1e3, 1e3),
                    dist: -1.0,
                };
                n
            ],
            vert_offset: vec![0.003; n],
            vert_friction: vec![0.4; n],
            vert_elastic_band,
            tri_near: vec![true; ntri],
            scratch: Vec::with_capacity(64),
            step_count: 0,
            darts_closed,
            motion_mm_s: 0.0,
            p99_motion_mm_s: 0.0,
            max_motion_mm_s: 0.0,
            min_edge_mm: if min_edge_mm.is_finite() { min_edge_mm as f32 } else { 0.0 },
            max_edge_mm: max_edge_mm as f32,
            layers: {
                let mut l = vert_layer.clone();
                l.sort_unstable();
                l.dedup();
                l
            },
            vert_layer,
            vert_piece,
            vert_thickness: vec![0.001; n],
            layer_contacts: vec![[None, None, None]; n],
            zone_peers: vert_zone.contains(&ZONE_TORSO) && vert_zone.contains(&ZONE_SLEEVE),
            vert_zone,
            vert_normals: vec![Vec3::ZERO; n],
            vert_unfolded: vec![false; n],
            vert_room: vec![f32::INFINITY; n],
            sew_frames: SEW_FRAMES,
            dress: None,
            flat_positions: vec![0.0; n * 3],
            flat_normals: vec![0.0; n * 3],
            flat_strain_pct: vec![0.0; n],
            flat_tension_kpa: vec![0.0; n],
            flat_clearance_mm: vec![0.0; n],
            flat_seam_mask: seam_band.vert_seam_mask,
            vert_render_thick: vec![0.001; n],
            open_boundary_edges,
            drawstrings,
            zippers,
            buttons,
            belt_loops,
            cloth_render_vert_count,
            render_indices,
            render_positions: vec![0.0; n_render_verts * 3],
            render_normals: vec![0.0; n_render_verts * 3],
            render_colors: vec![0.5; n_render_verts * 3],
            render_strain: vec![0.0; n_render_verts],
            render_tension: vec![0.0; n_render_verts],
            render_clearance: vec![0.0; n_render_verts],
            render_seam_mask: vec![0.0; n_render_verts],
        };
        sim.refresh_contact_params();
        sim.refresh_render_thickness_and_colors();
        sim.sync_diagnostic_buffers();
        sim
    }

    /// Updates the shell fabric live (no re-arrangement; the drape re-settles).
    pub fn set_fabric(&mut self, fabric: FabricSpec) {
        let mut set = self.materials.clone();
        set.shell = fabric.normalized();
        self.set_materials(set);
    }

    /// Updates every fabric live (shell and role overrides).
    pub fn set_materials(&mut self, materials: MaterialSet) {
        self.fabric = materials.shell.clone();
        self.core.mats = self
            .slot_roles
            .iter()
            .map(|r| materials.solver_material(r))
            .collect();
        self.materials = materials;
        self.core.refresh_materials();
        self.avg_thickness = if self.core.mats.is_empty() {
            0.0005
        } else {
            self.core.mats.iter().map(|m| m.thickness).sum::<f32>() / self.core.mats.len() as f32
        };
        self.refresh_contact_params();
        self.refresh_render_thickness_and_colors();
    }

    pub fn set_wind(&mut self, wind: [f32; 3]) {
        self.options.wind_mps = wind;
    }

    pub fn set_self_collision(&mut self, enabled: bool) {
        self.options.enable_self_collision = enabled;
    }

    pub fn pick_vertex(&self, ray_origin: [f32; 3], ray_dir: [f32; 3]) -> Option<(usize, [f32; 3])> {
        let orig = Vec3::new(ray_origin[0], ray_origin[1], ray_origin[2]);
        let dir = Vec3::new(ray_dir[0], ray_dir[1], ray_dir[2]).normalized();
        let mut best_t = f32::INFINITY;
        let mut best: Option<(usize, [f32; 3])> = None;
        for tri in self.triangles.chunks_exact(3) {
            let (i0, i1, i2) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
            let a = self.core.pos[i0];
            let b = self.core.pos[i1];
            let c = self.core.pos[i2];
            if let Some(s) = segment_triangle(orig, orig.add(dir.scale(20.0)), a, b, c) {
                let t = s * 20.0;
                if t < best_t {
                    best_t = t;
                    let hit = orig.add(dir.scale(t));
                    let d0 = hit.sub(a).len_sq();
                    let d1 = hit.sub(b).len_sq();
                    let d2 = hit.sub(c).len_sq();
                    let v = if d0 <= d1 && d0 <= d2 {
                        i0
                    } else if d1 <= d2 {
                        i1
                    } else {
                        i2
                    };
                    best = Some((v, [hit.x, hit.y, hit.z]));
                }
            }
        }
        best
    }

    pub fn begin_grab(&mut self, vert_idx: usize, target: [f32; 3], radius_m: f32) {
        if vert_idx < self.core.pos.len() {
            self.vbd.grab = Some(GrabState {
                vert: vert_idx,
                origin: self.core.pos[vert_idx],
                target: Vec3::new(target[0], target[1], target[2]),
                radius_m: radius_m.clamp(0.03, 0.45),
            });
        }
    }

    pub fn move_grab(&mut self, target: [f32; 3]) {
        if let Some(ref mut g) = self.vbd.grab {
            let mut t = Vec3::new(target[0], target[1], target[2]);
            let delta = t.sub(g.origin);
            let dist = delta.len();
            if dist > 0.22 {
                t = g.origin.add(delta.scale(0.22 / dist));
            }
            t.y = t.y.max(0.02);
            if let Some((d, n)) = self.avatar.eval_sdf_within(t, 0.03) {
                if d < 0.020 {
                    t = t.add(n.scale(0.020 - d));
                }
            }
            g.target = t;
        }
    }

    pub fn end_grab(&mut self) {
        self.vbd.grab = None;
    }

    pub fn toggle_pin(&mut self, vert_idx: usize) -> bool {
        if vert_idx >= self.core.pos.len() {
            return false;
        }
        if self.vbd.user_pins.remove(&vert_idx).is_some() {
            false
        } else {
            self.vbd.user_pins.insert(vert_idx, self.core.pos[vert_idx]);
            true
        }
    }

    pub fn clear_pins(&mut self) {
        self.vbd.user_pins.clear();
    }

    pub fn pin_positions(&self) -> Vec<f32> {
        let mut out = Vec::with_capacity(self.vbd.user_pins.len() * 3);
        for (&vi, &p) in &self.vbd.user_pins {
            let pos = self.core.pos.get(vi).copied().unwrap_or(p);
            out.push(pos.x);
            out.push(pos.y);
            out.push(pos.z);
        }
        out
    }

    pub fn vbd_gpu_meta(&self) -> VbdGpuMeta {
        self.vbd.gpu_meta(&self.core)
    }

    pub fn vbd_gpu_u32(&self, kind: &str) -> Vec<u32> {
        self.vbd.gpu_u32_buffer(&self.core, kind)
    }

    pub fn vbd_gpu_f32(&self, kind: &str) -> Vec<f32> {
        self.vbd.gpu_f32_buffer(&self.core, kind)
    }

    fn refresh_contact_params(&mut self) {
        let n = self.core.pos.len();
        let mut off = vec![0.0_f32; n];
        let mut fr = vec![0.0_f32; n];
        let mut cnt = vec![0u32; n];
        let mut thick = vec![0.0_f32; n];
        for t in &self.core.tris {
            let m = &self.core.mats[t.slot as usize];
            for &v in &t.v {
                thick[v] = thick[v].max(m.thickness);
                off[v] = off[v].max(m.contact_offset());
                fr[v] += m.friction;
                cnt[v] += 1;
            }
        }
        for i in 0..n {
            self.vert_offset[i] = if off[i] > 0.0 { off[i] } else { 0.003 };
            let fric = if cnt[i] > 0 { fr[i] / cnt[i] as f32 } else { 0.4 };
            self.vert_friction[i] = if self.vert_elastic_band.get(i).copied().unwrap_or(false) {
                fric.max(0.90)
            } else {
                fric
            };
            self.vert_thickness[i] = if thick[i] > 0.0 { thick[i] } else { 0.001 };
        }
    }

    pub fn triangle_indices(&self) -> &[u32] {
        &self.triangles
    }

    pub fn render_positions(&self) -> &[f32] {
        &self.render_positions
    }

    pub fn render_normals(&self) -> &[f32] {
        &self.render_normals
    }

    pub fn render_indices(&self) -> &[u32] {
        &self.render_indices
    }

    pub fn render_colors(&self) -> &[f32] {
        &self.render_colors
    }

    pub fn render_strain(&self) -> &[f32] {
        &self.render_strain
    }

    pub fn render_tension(&self) -> &[f32] {
        &self.render_tension
    }

    pub fn render_clearance(&self) -> &[f32] {
        &self.render_clearance
    }

    pub fn render_seam_mask(&self) -> &[f32] {
        &self.render_seam_mask
    }

    fn refresh_render_thickness_and_colors(&mut self) {
        let n = self.core.pos.len();
        let mut thick = vec![0.0_f32; n];
        for t in &self.core.tris {
            let m = &self.core.mats[t.slot as usize];
            let role = self
                .slot_roles
                .get(t.slot as usize)
                .map(|r| r.to_lowercase())
                .unwrap_or_default();
            let role_mult = if role.contains("rib") || role.contains("waistband") || role.contains("cuff") {
                1.8
            } else {
                1.0
            };
            let t_m = m.thickness.max(0.0008) * role_mult;
            for &v in &t.v {
                thick[v] = thick[v].max(t_m);
            }
        }
        for i in 0..n {
            if thick[i] <= 0.0 {
                thick[i] = 0.0008;
            }
            if self.flat_seam_mask.get(i).copied().unwrap_or(0.0) >= 2.5 {
                thick[i] *= 1.5;
            }
        }
        for cluster in &self.seam_welds {
            if cluster.len() < 2 {
                continue;
            }
            let avg = cluster.iter().map(|&v| thick[v]).sum::<f32>() / cluster.len() as f32;
            for &v in cluster {
                thick[v] = avg;
            }
        }
        for sc in &self.core.sew {
            let tb = thick[sc.b0] * (1.0 - sc.w) + thick[sc.b1] * sc.w;
            let avg = 0.5 * (thick[sc.a] + tb);
            thick[sc.a] = avg;
            thick[sc.b0] = avg;
            thick[sc.b1] = avg;
        }
        self.vert_render_thick = thick;

        let base_cols = self.cloth_colors();
        for i in 0..n {
            let r = base_cols[i * 3];
            let g = base_cols[i * 3 + 1];
            let b = base_cols[i * 3 + 2];
            self.render_colors[i * 3..i * 3 + 3].copy_from_slice(&[r, g, b]);
            let ii = n + i;
            self.render_colors[ii * 3..ii * 3 + 3].copy_from_slice(&[r * 0.78, g * 0.78, b * 0.78]);
        }
        for (ei, &(a, b)) in self.open_boundary_edges.iter().enumerate() {
            let base = 2 * n + 4 * ei;
            for (k, src) in [a, b, b, a].into_iter().enumerate() {
                let dst = (base + k) * 3;
                self.render_colors[dst] = base_cols[src * 3] * 0.90;
                self.render_colors[dst + 1] = base_cols[src * 3 + 1] * 0.90;
                self.render_colors[dst + 2] = base_cols[src * 3 + 2] * 0.90;
            }
        }
        let mut ds_col_cursor = self.cloth_render_vert_count * 3;
        let mut ds_cols = Vec::new();
        for ds in &self.drawstrings {
            ds_cols.clear();
            ds.append_colors(&mut ds_cols);
            let end = ds_col_cursor + ds_cols.len();
            if end <= self.render_colors.len() {
                self.render_colors[ds_col_cursor..end].copy_from_slice(&ds_cols);
            }
            ds_col_cursor = end;
        }
        for z in &self.zippers {
            ds_cols.clear();
            z.append_colors(&mut ds_cols);
            let end = ds_col_cursor + ds_cols.len();
            if end <= self.render_colors.len() {
                self.render_colors[ds_col_cursor..end].copy_from_slice(&ds_cols);
            }
            ds_col_cursor = end;
        }
        for b in &self.buttons {
            ds_cols.clear();
            b.append_colors(&mut ds_cols);
            let end = ds_col_cursor + ds_cols.len();
            if end <= self.render_colors.len() {
                self.render_colors[ds_col_cursor..end].copy_from_slice(&ds_cols);
            }
            ds_col_cursor = end;
        }
        for bl in &self.belt_loops {
            ds_cols.clear();
            bl.append_colors(&mut ds_cols);
            let end = ds_col_cursor + ds_cols.len();
            if end <= self.render_colors.len() {
                self.render_colors[ds_col_cursor..end].copy_from_slice(&ds_cols);
            }
            ds_col_cursor = end;
        }
    }

    /// Per-vertex RGB (0..1) taken from the colour of each piece role's fabric.
    pub fn cloth_colors(&self) -> Vec<f32> {
        let slot_rgb: Vec<[f32; 3]> = self
            .slot_roles
            .iter()
            .map(|r| hex_to_rgb(&self.materials.fabric_for_role(r).color_hex))
            .collect();
        let n = self.core.pos.len();
        let mut out = vec![0.5_f32; n * 3];
        let mut done = vec![false; n];
        for t in &self.core.tris {
            let rgb = slot_rgb.get(t.slot as usize).copied().unwrap_or([0.5, 0.5, 0.5]);
            for &v in &t.v {
                if !done[v] {
                    done[v] = true;
                    out[v * 3..v * 3 + 3].copy_from_slice(&rgb);
                }
            }
        }
        out
    }

    pub fn seam_weld_cluster_count(&self) -> usize {
        self.seam_welds.len()
    }

    pub fn max_junction_cluster_size(&self) -> usize {
        self.seam_welds.iter().map(|c| c.len()).max().unwrap_or(0)
    }

    pub fn junction_cluster_count(&self, min_size: usize) -> usize {
        self.seam_welds.iter().filter(|c| c.len() >= min_size).count()
    }

    /// Returns `(current_mm, uncontracted_orig_mm)` summed over all active elastic bands.
    pub fn elastic_band_length_mm(&self) -> (f32, f32) {
        let mut cur = 0.0_f32;
        let mut orig = 0.0_f32;
        for ec in &self.core.elastic_chains {
            for w in ec.verts.windows(2) {
                cur += self.core.pos[w[1]].sub(self.core.pos[w[0]]).len();
            }
            orig += ec.total_orig;
        }
        (cur * 1000.0, orig * 1000.0)
    }

    /// Returns `(cur_circ_mm, target_circ_mm, mean_clear_mm, max_clear_mm)` for each closed
    /// elastic ring (waistbands, ankle cuffs).
    pub fn elastic_ring_fit_stats(&self) -> Vec<(f32, f32, f32, f32)> {
        self.core
            .elastic_rings
            .iter()
            .filter(|r| r.verts.len() >= 2)
            .map(|ring| {
                let n = ring.verts.len();
                let mut cur = 0.0_f32;
                for k in 0..n {
                    let k1 = (k + 1) % n;
                    cur += self.core.pos[ring.verts[k1]]
                        .sub(self.core.pos[ring.verts[k]])
                        .len();
                }
                let mut sum_clear = 0.0_f32;
                let mut max_clear = f32::NEG_INFINITY;
                for &v in &ring.verts {
                    let d_mm = self.avatar.eval_sdf(self.core.pos[v]).0 * 1000.0;
                    sum_clear += d_mm;
                    max_clear = max_clear.max(d_mm);
                }
                let mean_clear = sum_clear / n as f32;
                (
                    cur * 1000.0,
                    ring.total_orig * ring.target_ratio * 1000.0,
                    mean_clear,
                    max_clear,
                )
            })
            .collect()
    }

    /// Returns the vertical `max_y - min_y` span (mm) for each closed elastic ring.
    pub fn elastic_ring_y_span_mm(&self) -> Vec<f32> {
        self.core
            .elastic_rings
            .iter()
            .filter(|r| r.verts.len() >= 2)
            .map(|ring| {
                let mut min_y = f32::INFINITY;
                let mut max_y = f32::NEG_INFINITY;
                for &v in &ring.verts {
                    let y = self.core.pos[v].y;
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
                (max_y - min_y) * 1000.0
            })
            .collect()
    }

    pub fn drawstring_count(&self) -> usize {
        self.drawstrings.len()
    }

    pub fn set_drawstring_tension(&mut self, tighten_ratio: f32) {
        let clamped = tighten_ratio.clamp(0.65, 1.0);
        for ds in &mut self.drawstrings {
            ds.tighten_ratio = clamped;
        }
    }

    pub fn set_zipper_fraction(&mut self, fraction: f32) {
        let clamped = fraction.clamp(0.0, 1.0);
        for z in &mut self.zippers {
            z.closure.zip_fraction = clamped;
        }
    }

    pub fn hardware_counts(&self) -> (usize, usize, usize) {
        (self.zippers.len(), self.buttons.len(), self.belt_loops.len())
    }

    pub fn p99_motion_mm_s(&self) -> f32 {
        self.p99_motion_mm_s
    }

    pub fn max_motion_mm_s(&self) -> f32 {
        self.max_motion_mm_s
    }

    pub fn max_weld_spread_mm(&self) -> f32 {
        let mut max_mm = 0.0_f32;
        for cluster in &self.seam_welds {
            if cluster.len() < 2 {
                continue;
            }
            let p0 = self.core.pos[cluster[0]];
            for &v in &cluster[1..] {
                max_mm = max_mm.max(self.core.pos[v].sub(p0).len() * 1000.0);
            }
        }
        max_mm
    }

    /// Returns `(avg_seam_gap_mm, max_seam_gap_mm)` over every sewing constraint.
    /// DEBUG (investigation): (cut edges, regions, flip contacts) of the last analysis.
    pub fn seam_gap_stats_mm(&self) -> (f32, f32) {
        if self.core.sew.is_empty() {
            return (0.0, 0.0);
        }
        let mut sum = 0.0_f32;
        let mut max = 0.0_f32;
        for s in &self.core.sew {
            let pb = self.core.pos[s.b0]
                .scale(1.0 - s.w)
                .add(self.core.pos[s.b1].scale(s.w));
            let gap = pb.sub(self.core.pos[s.a]).len() * 1000.0;
            sum += gap;
            max = max.max(gap);
        }
        (sum / self.core.sew.len() as f32, max)
    }

    /// Advances the simulation by `num_steps` 60 Hz frames.
    pub fn step(&mut self, num_steps: u32) {
        let use_vbd_now = self.options.use_vbd;
        let wind = Vec3::new(
            self.options.wind_mps[0],
            self.options.wind_mps[1],
            self.options.wind_mps[2],
        );
        let self_thick = (2.2 * self.avg_thickness).max(0.0032);
        for _ in 0..num_steps {
            self.step_count += 1;
            let f = self.step_count as f32;
            let (sew_frames, settle_frames) = (self.sew_frames as f32, SETTLE_FRAMES as f32);
            self.core.cross_seam_enabled = f >= sew_frames;
            let run_vbd = use_vbd_now && f >= sew_frames;
            let substeps = if run_vbd { VBD_SUBSTEPS } else { SUBSTEPS };
            let dt = 1.0 / (60.0 * substeps as f32);
            let grav = if f < sew_frames {
                0.10
            } else {
                (0.10 + (f - sew_frames) / settle_frames).min(1.0)
            };
            let max_pull = if f < sew_frames {
                // An outer layer whose seams are still open past the usual sewing time pulls a
                // little harder (single garments never get here).
                let extended = ((f - SEW_FRAMES as f32) / 30.0).clamp(0.0, 1.0);
                0.0005 + 0.0015 * (f / SEW_FRAMES as f32).min(1.0) + 0.002 * extended
            } else if f < sew_frames + settle_frames {
                0.004
            } else {
                0.05
            };
            let sew_scale = if f < sew_frames {
                0.35 + 0.65 * (f / sew_frames)
            } else {
                1.0
            };
            let gravity = Vec3::new(0.0, -9.81 * grav, 0.0);
            self.update_near_flags();
            let layered = self.layers.len() > 1;
            let peer_contacts = layered || self.zone_peers;
            let edge_contacts_on = self.options.enable_self_collision;
            // Until the seams have met, zone contacts keep clear of the seams (they would hold
            // a sleeve off the armhole it is being sewn to).
            self.self_hash.zone_band = f < sew_frames;
            let untangling = self.options.enable_self_collision;
            if untangling && self.step_count % UNTANGLE_EVERY == 0 {
                let tris: Vec<[usize; 3]> = self.core.tris.iter().map(|t| t.v).collect();
                self.self_hash.untangle(&self.core.pos, &tris, &mut self.untangle);
            } else if !untangling {
                self.untangle.clear();
            }
            // Contacts barely change between frames: refresh them every other frame.
            if peer_contacts {
                self.find_layer_contacts();
            }
            let frame_start: Vec<Vec3> = self.core.pos.clone();

            let extra = if f < sew_frames {
                0.55
            } else if f < sew_frames + settle_frames {
                0.55 + 0.45 * (f - sew_frames) / settle_frames
            } else {
                1.0
            };
            let elastic_engage = if f < sew_frames {
                0.0
            } else {
                ((f - sew_frames) / settle_frames).clamp(0.0, 1.0)
            };
            let jitter_ramp = ((f - (sew_frames + settle_frames + 30.0)) / 25.0).clamp(0.0, 1.0);
            let self_tris: Vec<[usize; 3]> =
                // A garment collides with itself while it is sewn too (tubes closing through
                // their neighbours is where most crossings start), except an outer layer, whose
                // long gentle sewing around the inner one is better left free.
                if self.options.enable_self_collision
                    && (f >= sew_frames || !layered)
                {
                self.core.tris.iter().map(|t| t.v).collect()
            } else {
                Vec::new()
            };
            for s in 0..substeps {
                if run_vbd {
                    self.vbd.step_substep(
                        &mut self.core,
                        &self.contacts,
                        &self.vert_offset,
                        dt,
                        gravity,
                        extra,
                        sew_scale,
                        wind,
                        false,
                    );
                    self.support_waistline();
                    self.core.solve_tethers(dt);
                    self.core.solve_bending(dt);
                    self.core.solve_strain_limits();
                    self.core.solve_chain_limits();
                    self.core.solve_elastic_chains(dt, elastic_engage);
                    self.core.solve_sew(max_pull);
                    if self.vbd.grab.is_some() {
                        for i in 0..self.core.pos.len() {
                            if self.core.inv_mass[i] <= 0.0 {
                                continue;
                            }
                            let d = self.core.pos[i].sub(self.core.prev[i]);
                            let dl = d.len();
                            if dl > 0.006 {
                                self.core.pos[i] = self.core.prev[i].add(d.scale(0.006 / dl));
                            }
                        }
                    }
                    self.collide_vertices(true);
                    if peer_contacts {
                        self.solve_layer_contacts(true);
                    }
                    self.collide_body_points();
                    if !self_tris.is_empty() {
                        if s % 4 == 0 {
                            self.self_hash
                                .rebuild(&self.core.pos, &self_tris, self_thick + 0.002);
                        }
                        self.self_hash.detect(
                            &self.core.pos,
                            &self_tris,
                            &self.tri_layer,
                            self_thick,
                            layered,
                            Some(&self.untangle),
                            &self.vert_normals,
                            &self.vert_unfolded,
                            &mut self.self_contacts,
                        );
                        resolve_self_contacts(
                            &mut self.core.pos,
                            &mut self.core.prev,
                            &self.core.inv_mass,
                            &self.self_contacts,
                            0.06,
                        );
                        if edge_contacts_on && s % EDGE_DETECT_EVERY == 0 {
                            self.self_hash.detect_edges(
                                &self.core.pos,
                                &self_tris,
                                &self.tri_layer,
                                self_thick,
                                Some(&self.untangle),
                                &self.vert_unfolded,
                                // Elastic gathers are dense folds by design: edge contacts there
                                // only make them jitter.
                                &self.vert_elastic_band,
                                &mut self.edge_contacts,
                            );
                        }
                        if edge_contacts_on {
                            resolve_edge_contacts(
                                &mut self.core.pos,
                                &mut self.core.prev,
                                &self.core.inv_mass,
                                &self.edge_contacts,
                                self_thick,
                            );
                        }
                    }
                    if !self.untangle.flips.is_empty() {
                        resolve_flips(
                            &mut self.core.pos,
                            &mut self.core.prev,
                            &self.core.inv_mass,
                            &self.self_hash,
                            &self.vert_layer,
                            &self.untangle.flips,
                            self_thick,
                        );
                    }
                    self.core.solve_sew_inelastic(max_pull * 0.5);
                    self.solve_seam_welds(f >= sew_frames, f >= sew_frames + 10.0);
                    if peer_contacts {
                        self.solve_layer_contacts(false);
                    }
                    if !self.drawstrings.is_empty() && f >= sew_frames {
                        for ds in &mut self.drawstrings {
                            ds.step(
                                &mut self.core.pos,
                                &mut self.core.prev,
                                &self.core.inv_mass,
                                &self.flat_normals,
                                &self.core.tris,
                                &self.avatar,
                                dt,
                                gravity,
                                elastic_engage,
                            );
                        }
                    }
                    if f >= sew_frames {
                        for z in &mut self.zippers {
                            z.closure
                                .step(&mut self.core.pos, &self.core.inv_mass, dt, gravity);
                        }
                        for b in &self.buttons {
                            b.closure.solve(&mut self.core.pos, &self.core.inv_mass);
                        }
                    }
                    for (&vi, &pin_pos) in &self.vbd.user_pins {
                        self.core.pos[vi] = pin_pos;
                        self.core.prev[vi] = pin_pos;
                    }
                    if jitter_ramp > 0.0
                        && self.vbd.grab.is_none()
                        && wind.len_sq() <= 1e-6
                    {
                        self.damp_micro_jitter(jitter_ramp);
                    }
                } else {
                    self.core.integrate_damped(dt, gravity, extra);
                    if wind.len_sq() > 1e-6 {
                        self.vbd.compute_aero(&self.core, dt, wind);
                        for i in 0..self.core.pos.len() {
                            if self.core.inv_mass[i] > 0.0 {
                                self.core.pos[i] = self.core.pos[i]
                                    .add(self.vbd.aero_acc[i].scale(dt * dt));
                            }
                        }
                    }
                    if let Some(grab) = self.vbd.grab {
                        let center = self.core.pos[grab.vert];
                        let r = grab.radius_m.max(1e-4);
                        let mut pull = grab.target.sub(center);
                        let pull_len = pull.len();
                        if pull_len > 0.06 {
                            pull = pull.scale(0.06 / pull_len);
                        }
                        for i in 0..self.core.pos.len() {
                            if self.core.inv_mass[i] <= 0.0 {
                                continue;
                            }
                            let d = self.core.pos[i].sub(center).len();
                            if d <= r {
                                let w = (-2.0 * (d / r) * (d / r)).exp();
                                let target_i = self.core.pos[i].add(pull);
                                self.core.pos[i] = self.core.pos[i]
                                    .add(target_i.sub(self.core.pos[i]).scale(0.15 * w));
                            }
                        }
                    }
                    self.core.solve_sew(max_pull);
                    self.core.begin_substep();
                    self.core.solve_membrane(dt, elastic_engage);
                    self.core.solve_tethers(dt);
                    for _ in 0..BEND_PASSES {
                        self.core.solve_bending(dt);
                    }
                    self.support_waistline();
                    self.core.solve_strain_limits();
                    self.core.solve_chain_limits();
                    self.core.solve_elastic_chains(dt, elastic_engage);
                    if !self_tris.is_empty() {
                        if s % 4 == 0 {
                            self.self_hash
                                .rebuild(&self.core.pos, &self_tris, self_thick + 0.002);
                        }
                        self.self_hash.detect(
                            &self.core.pos,
                            &self_tris,
                            &self.tri_layer,
                            self_thick,
                            layered,
                            Some(&self.untangle),
                            &self.vert_normals,
                            &self.vert_unfolded,
                            &mut self.self_contacts,
                        );
                        resolve_self_contacts(
                            &mut self.core.pos,
                            &mut self.core.prev,
                            &self.core.inv_mass,
                            &self.self_contacts,
                            0.06,
                        );
                        if edge_contacts_on && s % EDGE_DETECT_EVERY == 0 {
                            self.self_hash.detect_edges(
                                &self.core.pos,
                                &self_tris,
                                &self.tri_layer,
                                self_thick,
                                Some(&self.untangle),
                                &self.vert_unfolded,
                                // Elastic gathers are dense folds by design: edge contacts there
                                // only make them jitter.
                                &self.vert_elastic_band,
                                &mut self.edge_contacts,
                            );
                        }
                        if edge_contacts_on {
                            resolve_edge_contacts(
                                &mut self.core.pos,
                                &mut self.core.prev,
                                &self.core.inv_mass,
                                &self.edge_contacts,
                                self_thick,
                            );
                        }
                    }
                    if !self.untangle.flips.is_empty() {
                        resolve_flips(
                            &mut self.core.pos,
                            &mut self.core.prev,
                            &self.core.inv_mass,
                            &self.self_hash,
                            &self.vert_layer,
                            &self.untangle.flips,
                            self_thick,
                        );
                    }
                    self.core.solve_sew(max_pull);
                    if self.vbd.grab.is_some() {
                        for i in 0..self.core.pos.len() {
                            if self.core.inv_mass[i] <= 0.0 {
                                continue;
                            }
                            let d = self.core.pos[i].sub(self.core.prev[i]);
                            let dl = d.len();
                            if dl > 0.006 {
                                self.core.pos[i] = self.core.prev[i].add(d.scale(0.006 / dl));
                            }
                        }
                    }
                    self.collide_vertices(true);
                    if peer_contacts {
                        self.solve_layer_contacts(true);
                    }
                    self.collide_body_points();
                    self.core.solve_sew_inelastic(max_pull * 0.5);
                    self.solve_seam_welds(f >= sew_frames, f >= sew_frames + 10.0);
                    if peer_contacts {
                        self.solve_layer_contacts(false);
                    }
                    if !self.drawstrings.is_empty() && f >= sew_frames {
                        for ds in &mut self.drawstrings {
                            ds.step(
                                &mut self.core.pos,
                                &mut self.core.prev,
                                &self.core.inv_mass,
                                &self.flat_normals,
                                &self.core.tris,
                                &self.avatar,
                                dt,
                                gravity,
                                elastic_engage,
                            );
                        }
                    }
                    if f >= sew_frames {
                        for z in &mut self.zippers {
                            z.closure
                                .step(&mut self.core.pos, &self.core.inv_mass, dt, gravity);
                        }
                        for b in &self.buttons {
                            b.closure.solve(&mut self.core.pos, &self.core.inv_mass);
                        }
                    }
                    for (&vi, &pin_pos) in &self.vbd.user_pins {
                        self.core.pos[vi] = pin_pos;
                        self.core.prev[vi] = pin_pos;
                    }
                    if jitter_ramp > 0.0
                        && self.vbd.grab.is_none()
                        && wind.len_sq() <= 1e-6
                    {
                        self.damp_micro_jitter(jitter_ramp);
                    }
                }
            }

            let mut sum = 0.0_f32;
            let mut max_sp = 0.0_f32;
            let mut speeds = Vec::with_capacity(frame_start.len());
            for (a, b) in frame_start.iter().zip(&self.core.pos) {
                let d = b.sub(*a).len();
                sum += d;
                let sp = d * 60.0 * 1000.0;
                max_sp = max_sp.max(sp);
                speeds.push(sp);
            }
            speeds.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            self.motion_mm_s = sum / frame_start.len().max(1) as f32 * 60.0 * 1000.0;
            self.max_motion_mm_s = max_sp;
            self.p99_motion_mm_s = if speeds.is_empty() {
                0.0
            } else {
                speeds[((speeds.len() - 1) as f32 * 0.99) as usize]
            };
            self.advance_dressing();
            // Every frame, as the app (one frame per call) does: the sync also refreshes the
            // body contacts and the normals the solver reads, so `step(n)` must equal n calls of
            // `step(1)` or tests would not simulate what the app runs. Display buffers only at
            // the end.
            self.sync_buffers(false);
        }
        self.sync_buffers(true);
    }

    /// Smoothly damps sub-threshold constraint-fight micro-jitter once the garment has settled.
    fn damp_micro_jitter(&mut self, strength: f32) {
        const SLEEP_THRESH: f32 = 0.00006;
        const DAMP_THRESH: f32 = 0.00035;
        let strength = strength.clamp(0.0, 1.0);
        for i in 0..self.core.pos.len() {
            if self.core.inv_mass[i] <= 0.0 {
                continue;
            }
            let v = self.core.pos[i].sub(self.core.prev[i]);
            let speed = v.len();
            if speed <= SLEEP_THRESH {
                let keep = 1.0 - strength;
                self.core.prev[i] = self.core.pos[i].sub(v.scale(keep));
            } else if speed < DAMP_THRESH {
                let t = ((speed - SLEEP_THRESH) / (DAMP_THRESH - SLEEP_THRESH)).clamp(0.0, 1.0);
                let keep = 1.0 - strength * (1.0 - t * t);
                self.core.prev[i] = self.core.pos[i].sub(v.scale(keep));
            }
        }
    }

    /// Projects each closed 1:1 / multi-way seam weld cluster to its mass-weighted centroid
    /// after collision so seams stay watertight (`0.0 mm` slit) without velocity spikes.
    fn solve_seam_welds(&mut self, snap_lock: bool, force_locked: bool) {
        if !snap_lock || self.seam_welds.is_empty() {
            return;
        }
        for cluster in &self.seam_welds {
            if cluster.len() < 2 {
                continue;
            }
            let p0 = self.core.pos[cluster[0]];
            let mut max_d2 = 0.0_f32;
            for &v in &cluster[1..] {
                max_d2 = max_d2.max(self.core.pos[v].sub(p0).len_sq());
            }
            // Only snap-weld once panels have converged within 25 mm (once locked, never tear).
            if !force_locked && max_d2 > 0.025 * 0.025 {
                continue;
            }
            let mut pinned_pos: Option<Vec3> = None;
            let mut w_sum = 0.0_f32;
            let mut c_sum = Vec3::ZERO;
            let mut v_sum = Vec3::ZERO;
            let mut max_off = 0.003_f32;
            for &v in cluster {
                max_off = max_off.max(self.vert_offset[v]);
                if let Some(&pin_p) = self.vbd.user_pins.get(&v) {
                    pinned_pos = Some(pin_p);
                }
                let im = self.core.inv_mass[v];
                let w = if im > 1e-12 { 1.0 / im } else { 1.0 };
                w_sum += w;
                c_sum = c_sum.add(self.core.pos[v].scale(w));
                v_sum = v_sum.add(self.core.pos[v].sub(self.core.prev[v]).scale(w));
            }
            if w_sum <= 1e-12 {
                continue;
            }
            let mut c = pinned_pos.unwrap_or_else(|| c_sum.scale(1.0 / w_sum));
            let v_mean = if pinned_pos.is_some() {
                Vec3::ZERO
            } else {
                v_sum.scale(1.0 / w_sum)
            };
            if let Some((d, n)) = self.avatar.eval_sdf_within(c, max_off + 0.004) {
                if d < max_off {
                    c = c.add(n.scale(max_off - d));
                }
            }
            for &v in cluster {
                if !self.vbd.user_pins.contains_key(&v) {
                    self.core.pos[v] = c;
                    self.core.prev[v] = c.sub(v_mean);
                }
            }
        }
        // Post-weld barycentric lock for any remaining non-1:1 T-junction constraints.
        for sc in &self.core.sew {
            if sc.w <= 0.015 || sc.w >= 0.985 || self.vbd.user_pins.contains_key(&sc.a) {
                continue;
            }
            let pb = self.core.pos[sc.b0]
                .scale(1.0 - sc.w)
                .add(self.core.pos[sc.b1].scale(sc.w));
            if !force_locked && pb.sub(self.core.pos[sc.a]).len_sq() > 0.015 * 0.015 {
                continue;
            }
            let mut c = pb;
            let off = self.vert_offset[sc.a];
            if let Some((d, n)) = self.avatar.eval_sdf_within(c, off + 0.004) {
                if d < off {
                    c = c.add(n.scale(off - d));
                }
            }
            let v0 = self.core.pos[sc.b0].sub(self.core.prev[sc.b0]);
            let v1 = self.core.pos[sc.b1].sub(self.core.prev[sc.b1]);
            let v_seg = v0.scale(1.0 - sc.w).add(v1.scale(sc.w));
            self.core.pos[sc.a] = c;
            self.core.prev[sc.a] = c.sub(v_seg);
        }
    }

    /// Garment layer of every vertex (0 = closest to the body).
    pub fn vertex_layers(&self) -> &[u8] {
        &self.vert_layer
    }

    /// Index of each vertex's piece in the `pieces` the session was built from.
    pub fn vertex_pieces(&self) -> &[u32] {
        &self.vert_piece
    }

    /// Triangle indices without the triangles of hidden pieces (`shown[piece] == false`). The
    /// hidden cloth is still simulated, so the garments over it keep their drape.
    pub fn triangle_indices_shown(&self, shown: &[bool]) -> Vec<u32> {
        self.triangles
            .chunks_exact(3)
            .filter(|t| shown.get(self.vert_piece[t[0] as usize] as usize).copied().unwrap_or(true))
            .flatten()
            .copied()
            .collect()
    }

    /// Solidified render indices without hidden pieces (`shown[piece] == false`).
    pub fn render_indices_shown(&self, shown: &[bool]) -> Vec<u32> {
        let n = self.core.pos.len() as u32;
        let mut out = Vec::with_capacity(self.render_indices.len());
        for t in self.triangles.chunks_exact(3) {
            if shown
                .get(self.vert_piece[t[0] as usize] as usize)
                .copied()
                .unwrap_or(true)
            {
                out.extend_from_slice(t);
            }
        }
        for t in self.triangles.chunks_exact(3) {
            if shown
                .get(self.vert_piece[t[0] as usize] as usize)
                .copied()
                .unwrap_or(true)
            {
                out.push(n + t[0]);
                out.push(n + t[2]);
                out.push(n + t[1]);
            }
        }
        for (ei, &(a, _b)) in self.open_boundary_edges.iter().enumerate() {
            if shown
                .get(self.vert_piece[a] as usize)
                .copied()
                .unwrap_or(true)
            {
                let b = 2 * n + (4 * ei) as u32;
                out.extend_from_slice(&[b, b + 1, b + 2, b, b + 2, b + 3]);
            }
        }
        let mut ds_cursor = self.cloth_render_vert_count as u32;
        for ds in &self.drawstrings {
            if shown.get(ds.piece_idx as usize).copied().unwrap_or(true) {
                ds.append_indices(ds_cursor, &mut out);
            }
            ds_cursor += ds.render_vert_count() as u32;
        }
        for z in &self.zippers {
            if shown.get(z.piece_idx as usize).copied().unwrap_or(true) {
                z.append_indices(ds_cursor, &mut out);
            }
            ds_cursor += z.render_vert_count() as u32;
        }
        for b in &self.buttons {
            if shown.get(b.piece_idx as usize).copied().unwrap_or(true) {
                b.append_indices(ds_cursor, &mut out);
            }
            ds_cursor += b.render_vert_count() as u32;
        }
        for bl in &self.belt_loops {
            if shown.get(bl.piece_idx as usize).copied().unwrap_or(true) {
                bl.append_indices(ds_cursor, &mut out);
            }
            ds_cursor += bl.render_vert_count() as u32;
        }
        out
    }

    /// Finds, for every vertex, the nearest triangle of a lower layer (it must stay outside it)
    /// and of a higher layer (it must stay under it). Only triangles that the vertex projects
    /// into count, so cloth hanging past another layer's hem is free to fall inwards.
    fn find_layer_contacts(&mut self) {
        let pos = &self.core.pos;
        // Area-weighted vertex normals (every panel's faces point away from the body).
        let mut vn = vec![Vec3::ZERO; pos.len()];
        let mut tn = Vec::with_capacity(self.core.tris.len());
        for t in &self.core.tris {
            let n = pos[t.v[1]].sub(pos[t.v[0]]).cross(pos[t.v[2]].sub(pos[t.v[0]]));
            for &i in &t.v {
                vn[i] = vn[i].add(n);
            }
            tn.push(n.normalized());
        }
        for n in &mut vn {
            *n = n.normalized();
        }
        self.vert_normals.clone_from(&vn);
        // Flat grid: every triangle once, by its centre; cells of 50 mm searched +-1 cover any
        // triangle (up to ~20 mm across) within LAYER_SEARCH of a vertex.
        let hc = 0.05_f32;
        let key = |p: Vec3| -> (i32, i32, i32) {
            ((p.x / hc).floor() as i32, (p.y / hc).floor() as i32, (p.z / hc).floor() as i32)
        };
        let mut keyed: Vec<((i32, i32, i32), u32)> = self
            .core
            .tris
            .iter()
            .enumerate()
            .map(|(k, t)| {
                let ctr = pos[t.v[0]].add(pos[t.v[1]]).add(pos[t.v[2]]).scale(1.0 / 3.0);
                (key(ctr), k as u32)
            })
            .collect();
        keyed.sort_unstable_by_key(|e| e.0);
        let mut cells: HashMap<(i32, i32, i32), (u32, u32), FxBuild> =
            HashMap::with_capacity_and_hasher(keyed.len() / 4, FxBuild::default());
        let mut i = 0;
        while i < keyed.len() {
            let mut j = i + 1;
            while j < keyed.len() && keyed[j].0 == keyed[i].0 {
                j += 1;
            }
            cells.insert(keyed[i].0, (i as u32, j as u32));
            i = j;
        }
        let zone_peers = self.zone_peers;
        // Zone contacts only hold for cloth lying the right way out over the body: on a fold the
        // cloth normal points back in, and "outside" by the normal is no longer outside.
        let unfolded: Vec<bool> = (0..pos.len())
            .map(|i| vn[i].dot(self.contacts[i].n) > ZONE_UNFOLDED)
            .collect();
        self.vert_unfolded.clone_from(&unfolded);
        let zone_band = self.self_hash.zone_band;
        for v in 0..pos.len() {
            let lv = self.vert_layer[v];
            let zv = self.vert_zone[v];
            let p = pos[v];
            let c = key(p);
            let mut best: [(f32, Option<LayerContact>); 3] = [(f32::INFINITY, None); 3];
            for x in c.0 - 1..=c.0 + 1 {
                for y in c.1 - 1..=c.1 + 1 {
                    for z in c.2 - 1..=c.2 + 1 {
                        let Some(&(s0, s1)) = cells.get(&(x, y, z)) else { continue };
                        for &(_, k) in &keyed[s0 as usize..s1 as usize] {
                            let t = &self.core.tris[k as usize];
                            let lt = self.vert_layer[t.v[0]];
                            let stacked = vn[v].dot(tn[k as usize]) >= LAYER_MIN_ALIGN;
                            let peer = lt == lv;
                            if peer {
                                // Same layer: only a sleeve against a torso panel, facing it,
                                // away from the seams that join them.
                                let zt = self.vert_zone[t.v[0]];
                                let flat = unfolded[v] && t.v.iter().all(|&w| unfolded[w]);
                                if !zone_peers
                                    || !zone_pair(zv, zt, vn[v].dot(tn[k as usize]), flat)
                                    || (zone_band && self.self_hash.in_band(v) && t.v.iter().any(|&w| self.self_hash.in_band(w)))
                                    || t.v.iter().any(|&w| self.self_hash.topo_near(v, w))
                                {
                                    continue;
                                }
                            }
                            // A sleeve facing a torso panel of another garment also meets it
                            // outside to outside (the inner sleeve against the outer side panel).
                            let zt = self.vert_zone[t.v[0]];
                            let cross_zone = !peer
                                && zone_peers
                                && !stacked
                                && zone_pair(
                                    zv,
                                    zt,
                                    vn[v].dot(tn[k as usize]),
                                    unfolded[v] && t.v.iter().all(|&w| unfolded[w]),
                                );
                            let slot = if peer { 2 } else if lt < lv { 0 } else { 1 };
                            let Some((d, bary)) = project_on_triangle(p, pos[t.v[0]], pos[t.v[1]], pos[t.v[2]]) else {
                                continue;
                            };
                            if d.abs() > LAYER_SEARCH || d.abs() >= best[slot].0 {
                                continue;
                            }
                            let side = if peer || cross_zone {
                                1.0
                            } else if stacked {
                                if lt < lv { 1.0 } else { -1.0 }
                            } else if d.abs() > 0.0005 {
                                // Side by side: keep the side it is on, unless the intersection
                                // analysis found it on the wrong one.
                                if self.untangle.flips(v, k as usize, self.self_hash.vert_panel()[t.v[0]], &t.v) {
                                    -d.signum()
                                } else {
                                    d.signum()
                                }
                            } else {
                                continue;
                            };
                            best[slot] = (d.abs(), Some(LayerContact { tri: k, bary, side, stacked, peer, zone: peer || cross_zone }));
                        }
                    }
                }
            }
            self.layer_contacts[v] = [best[0].1, best[1].1, best[2].1];
        }
    }

    /// Signed clearance of vertex `v` from the other layer in contact `c` (negative = wrong side).
    fn layer_clearance(&self, v: usize, c: &LayerContact) -> Option<(f32, Vec3)> {
        let t = self.core.tris[c.tri as usize].v;
        let x = [self.core.pos[t[0]], self.core.pos[t[1]], self.core.pos[t[2]]];
        let nraw = x[1].sub(x[0]).cross(x[2].sub(x[0]));
        if nraw.len_sq() < 1e-14 {
            return None;
        }
        let n = nraw.normalized();
        let b = c.bary;
        let q = x[0].scale(b[0]).add(x[1].scale(b[1])).add(x[2].scale(b[2]));
        Some((self.core.pos[v].sub(q).dot(n) * c.side, n.scale(c.side)))
    }

    /// One-sided, mass-weighted, inelastic push between a vertex and the other layer's triangle,
    /// with Coulomb friction on their relative sliding. Frozen cloth (inverse mass 0) stays put.
    /// `with_zone`: also the zone contacts. They are left out of the pass that runs after the
    /// seam welds, so the welds have the last word at seam junctions.
    fn solve_layer_contacts(&mut self, with_zone: bool) {
        for v in 0..self.core.pos.len() {
            for c in self.layer_contacts[v] {
                let Some(c) = c else { continue };
                if c.zone && !with_zone {
                    continue;
                }
                let Some((d, dir)) = self.layer_clearance(v, &c) else { continue };
                let t = self.core.tris[c.tri as usize].v;
                let gap = 0.5 * (self.vert_thickness[v] + self.vert_thickness[t[0]]) + LAYER_AIR_GAP;
                if d >= gap || d < -LAYER_MAX_DEPTH {
                    continue;
                }
                let b = c.bary;
                let inv = &self.core.inv_mass;
                // Lower layers have priority: the outer side of a contact always gives way, so an
                // inner garment drapes exactly as it would alone (no self-collision is needed to
                // keep it from being shoved into hollows such as under the bust).
                let tri_w = [inv[t[0]] * b[0], inv[t[1]] * b[1], inv[t[2]] * b[2]];
                let (wv, wt) = if c.peer {
                    (inv[v], tri_w)
                } else if self.vert_layer[v] > self.vert_layer[t[0]] {
                    (inv[v], [0.0; 3])
                } else {
                    (0.0, tri_w)
                };
                let wsum = wv + wt[0] * b[0] + wt[1] * b[1] + wt[2] * b[2];
                if wsum <= 1e-12 {
                    continue;
                }
                // Cloth arriving from the correct side is stopped at once; cloth already on the
                // wrong side (placement overlaps) is eased back out.
                let push = if d >= 0.0 { gap - d } else { (gap - d).min(gap + LAYER_MAX_PUSH) };
                // No vertex moves much more than the push itself (a lone free corner with a
                // small barycentric weight would otherwise be thrown).
                let wmax = wv.max(wt[0]).max(wt[1]).max(wt[2]);
                let lambda = (push / wsum).min(1.5 * push / wmax.max(1e-12));
                let dv = dir.scale(wv * lambda);
                let p_new = self.core.pos[v].add(dv);
                // Inelastic: no velocity into the other layer, at most a crawl away from it.
                let vel = p_new.sub(self.core.prev[v]);
                let vn = vel.dot(dir);
                let vn_new = vn.clamp(0.0, MAX_SEPARATION);
                self.core.pos[v] = p_new;
                self.core.prev[v] = p_new.sub(vel.sub(dir.scale(vn))).sub(dir.scale(vn_new));
                for k in 0..3 {
                    let dk = dir.scale(wt[k] * lambda);
                    self.core.pos[t[k]] = self.core.pos[t[k]].sub(dk);
                    self.core.prev[t[k]] = self.core.prev[t[k]].sub(dk);
                }
                if wv > 0.0 {
                    let mu = 0.5 * (self.vert_friction[v] + self.vert_friction[t[0]]);
                    let vel_v = self.core.pos[v].sub(self.core.prev[v]);
                    let mut vel_t = Vec3::ZERO;
                    for k in 0..3 {
                        vel_t = vel_t.add(self.core.pos[t[k]].sub(self.core.prev[t[k]]).scale(b[k]));
                    }
                    let rel = vel_v.sub(vel_t);
                    let rt = rel.sub(dir.scale(rel.dot(dir)));
                    let lt = rt.len();
                    let damp = if lt <= mu * push { 1.0 } else { mu * push / lt };
                    self.core.prev[v] = self.core.prev[v].add(rt.scale(damp));
                }
            }
        }
    }

    /// Vertices found more than 1 mm on the wrong side of another garment layer (places where
    /// one garment shows through another).
    pub fn layer_crossings(&mut self) -> usize {
        if self.layers.len() <= 1 {
            return 0;
        }
        self.find_layer_contacts();
        (0..self.core.pos.len())
            .filter(|&v| {
                self.layer_contacts[v].iter().flatten().filter(|c| c.stacked).any(|c| {
                    self.layer_clearance(v, c)
                        .map(|(d, _)| (-LAYER_MAX_DEPTH..-0.001).contains(&d))
                        .unwrap_or(false)
                })
            })
            .count()
    }

    /// Vertices more than 1 mm on the inner side of a sleeve or torso panel they face (a
    /// sleeve passing into the body panel at the armpit, or the reverse).
    pub fn zone_crossings(&mut self) -> usize {
        if !self.zone_peers {
            return 0;
        }
        self.find_layer_contacts();
        (0..self.core.pos.len())
            .filter(|&v| {
                self.layer_contacts[v].iter().flatten().filter(|c| c.zone).any(|c| {
                    self.layer_clearance(v, c)
                        .map(|(d, _)| (-LAYER_MAX_DEPTH..-0.001).contains(&d))
                        .unwrap_or(false)
                })
            })
            .count()
    }

    /// Vertices taking part in a zone contact (a sleeve facing a torso panel within reach).
    pub fn zone_contact_count(&mut self) -> usize {
        if !self.zone_peers {
            return 0;
        }
        self.find_layer_contacts();
        (0..self.core.pos.len())
            .filter(|&v| self.layer_contacts[v].iter().flatten().any(|c| c.zone))
            .count()
    }

    fn update_near_flags(&mut self) {
        for (k, t) in self.core.tris.iter().enumerate() {
            self.tri_near[k] = t.v.iter().any(|&v| {
                let c = &self.contacts[v];
                let moved = self.core.pos[v].sub(c.at).len();
                c.dist - moved < self.vert_offset[v] + NEAR_BAND
            });
        }
    }

    /// Keeps each waistline's mean height above its floor (a uniform, velocity-free lift), so a
    /// skirt or trouser cannot slide down while the line keeps whatever shape the body gives it.
    fn support_waistline(&mut self) {
        for (verts, min_mean) in &self.waist_support {
            let mean = verts.iter().map(|&v| self.core.pos[v].y).sum::<f32>() / verts.len() as f32;
            let dy = min_mean - mean;
            if dy > 0.0 {
                let lift = 0.5 * dy;
                for &v in verts {
                    if self.core.inv_mass[v] <= 0.0 {
                        continue; // a frozen layer keeps its place while another one drapes
                    }
                    self.core.pos[v].y += lift;
                    self.core.prev[v].y += lift;
                }
            }
        }
    }

    fn collide_vertices(&mut self, with_friction: bool) {
        for i in 0..self.core.pos.len() {
            if self.core.inv_mass[i] <= 0.0 {
                continue;
            }
            let mut p = self.core.pos[i];
            if p.y < 0.005 {
                p.y = 0.005;
            }
            let off = self.vert_offset[i];
            let step_disp = p.sub(self.core.prev[i]);
            if self.vbd.grab.is_some() && step_disp.len_sq() > 0.003 * 0.003 {
                let mid = self.core.prev[i].add(step_disp.scale(0.5));
                if let Some((d_mid, n_mid)) = self.avatar.eval_sdf_within(mid, off + 0.008) {
                    if d_mid < off {
                        let p_entry = self.core.prev[i];
                        if let Some((d_prev, n_prev)) = self.avatar.eval_sdf_within(p_entry, off + 0.02) {
                            let push_n = if n_prev.len_sq() > 0.25 { n_prev } else { n_mid };
                            p = p_entry.add(push_n.scale((off - d_prev).max(0.0)));
                        } else {
                            p = mid.add(n_mid.scale(off - d_mid));
                        }
                        self.core.prev[i] = p;
                    }
                }
            }
            let c = &mut self.contacts[i];
            let moved = p.sub(c.at).len();
            if c.dist >= 0.0 && c.dist - moved > off + 0.004 {
                self.vert_room[i] = c.dist - moved - off;
                self.core.pos[i] = p;
                continue;
            }
            let near = c.dist < off + 0.02;
            if c.dist < 0.0 || moved > 0.004 || (near && moved > 0.0015) {
                let r = off + moved + 0.03;
                match self.avatar.eval_sdf_within(p, r) {
                    Some((d, n)) => {
                        let n_smooth = if c.dist >= 0.0 && c.dist < off + 0.015 && c.n.dot(n) > 0.5 {
                            c.n.scale(0.60).add(n.scale(0.40)).normalized()
                        } else {
                            n
                        };
                        c.q = p.sub(n_smooth.scale(d));
                        c.n = n_smooth;
                        c.dist = d.max(0.0);
                        c.at = p;
                    }
                    None => {
                        c.dist = r;
                        c.at = p;
                        self.vert_room[i] = r - off;
                        self.core.pos[i] = p;
                        continue;
                    }
                }
            }
            let d = p.sub(c.q).dot(c.n);
            self.vert_room[i] = (d - off).max(0.0);
            if d < off {
                // Inelastic contact: the push-out moves the vertex but never launches it, inward
                // velocity is removed, and Coulomb friction acts on the sliding part.
                let push = off - d;
                let n = c.n;
                let p_new = p.add(n.scale(push));
                let v = p_new.sub(self.core.prev[i]);
                let vn = v.dot(n);
                let vt = v.sub(n.scale(vn));
                let vn_new = vn.clamp(0.0, MAX_SEPARATION);
                let lt = vt.len();
                let mu = if with_friction { self.vert_friction[i] } else { 0.0 };
                // Friction acts on the velocity only: it damps sliding over time but never
                // undoes the corrections seams and stretch limits just made this substep.
                let vt_new = if lt <= mu * push {
                    Vec3::ZERO
                } else {
                    vt.scale(1.0 - mu * push / lt)
                };
                p = p_new;
                self.core.prev[i] = p.sub(n.scale(vn_new)).sub(vt_new);
            }
            self.core.pos[i] = p;
        }
    }

    fn collide_body_points(&mut self) {
        for (k, t) in self.core.tris.iter().enumerate() {
            if !self.tri_near[k] {
                continue;
            }
            let off = self.vert_offset[t.v[0]]
                .max(self.vert_offset[t.v[1]])
                .max(self.vert_offset[t.v[2]]);
            push_triangle_off_points(
                &self.body_points,
                &mut self.core.pos,
                &mut self.core.prev,
                &self.core.inv_mass,
                t.v,
                off,
                &mut self.scratch,
            );
        }
    }

    pub fn stats(&self) -> Sim3dStats {
        // Peak strain as the 99th percentile, so a single sliver at a seam corner or dart tip
        // does not dominate the readout (the heat map still shows every vertex).
        let mut sorted = self.flat_strain_pct.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let max_strain = if sorted.is_empty() {
            0.0
        } else {
            sorted[((sorted.len() - 1) as f32 * 0.99) as usize]
        };
        let mut sum_clear = 0.0_f32;
        let mut min_clear = f32::INFINITY;
        for &c in &self.flat_clearance_mm {
            sum_clear += c;
            min_clear = min_clear.min(c);
        }
        let n = self.flat_clearance_mm.len().max(1) as f32;
        Sim3dStats {
            vertex_count: self.core.pos.len(),
            triangle_count: self.triangles.len() / 3,
            sew_pair_count: self.core.sew.len(),
            step_count: self.step_count,
            max_strain_pct: max_strain,
            avg_clearance_mm: sum_clear / n,
            min_clearance_mm: if min_clear.is_finite() { min_clear } else { 0.0 },
            fabric_name: self.fabric.name.clone(),
            pose: self.avatar.pose,
            body_form: self.avatar.body_form,
            bust_y: self.avatar.bust_y,
            waist_y: self.avatar.waist_y,
            hip_y: self.avatar.hip_y,
            crotch_y: self.avatar.crotch_y,
            neck_y: self.avatar.neck_y,
            measured_bust_mm: self.avatar.measured.bust_mm,
            measured_waist_mm: self.avatar.measured.waist_mm,
            measured_hip_mm: self.avatar.measured.hip_mm,
            measured_height_mm: self.avatar.measured.height_mm,
            darts_closed: self.darts_closed,
            motion_mm_s: self.motion_mm_s,
            solver_mode: if self.options.use_vbd {
                "vbd".into()
            } else {
                "xpbd".into()
            },
            mesh_spacing_mm: self.options.mesh_spacing_mm as f32,
            adaptive_mesh: self.options.mesh_spacing_mm <= 0.0,
            min_edge_mm: self.min_edge_mm,
            max_edge_mm: self.max_edge_mm,
            pin_count: self.vbd.user_pins.len(),
            self_collision_enabled: self.options.enable_self_collision,
            wind_speed_mps: Vec3::new(
                self.options.wind_mps[0],
                self.options.wind_mps[1],
                self.options.wind_mps[2],
            )
            .len(),
            dressing_layer: self.dressing_progress().map(|d| d.0).unwrap_or(0),
            dressing_layers: self.dressing_progress().map(|d| d.1).unwrap_or(0),
        }
    }

    /// Total 3D length of all waist edges vs their sewn rest length, mm: `(current, rest)`.
    pub fn waist_length_mm(&self) -> (f32, f32) {
        let mut cur = 0.0;
        let mut rest = 0.0;
        for (chain, r) in &self.waist_chains {
            for w in chain.windows(2) {
                cur += self.core.pos[w[1]].sub(self.core.pos[w[0]]).len();
            }
            rest += r;
        }
        (cur * 1000.0, rest * 1000.0)
    }

    /// Visual drape-quality metrics (poke-through, creases, self-intersections). Costs a few
    /// milliseconds, so call it on demand rather than every frame.
    pub fn drape_quality(&self) -> DrapeQuality {
        // Thin features (the ears) are shorter than the probe: only cloth really inside the
        // body counts.
        let inside = |p: Vec3| self.avatar.eval_sdf(p).0 < 0.0;
        drape_quality(
            &self.flat_positions,
            &self.triangles,
            &self.avatar_mesh.positions,
            &self.avatar_mesh.normals,
            &inside,
        )
    }

    fn sync_diagnostic_buffers(&mut self) {
        self.sync_buffers(true);
    }

    /// Refreshes the flat positions and normals and the body contacts (solver inputs too) and,
    /// with `full`, the strain, tension and render buffers (display only).
    fn sync_buffers(&mut self, full: bool) {
        let n = self.core.pos.len();
        let mut norm_acc = vec![Vec3::ZERO; n];
        for tri in self.triangles.chunks_exact(3) {
            let (i0, i1, i2) = (tri[0] as usize, tri[1] as usize, tri[2] as usize);
            let fnv = self.core.pos[i1]
                .sub(self.core.pos[i0])
                .cross(self.core.pos[i2].sub(self.core.pos[i0]));
            norm_acc[i0] = norm_acc[i0].add(fnv);
            norm_acc[i1] = norm_acc[i1].add(fnv);
            norm_acc[i2] = norm_acc[i2].add(fnv);
        }
        // Blend vertex normals across closed seam welds so lighting flows seamlessly without cracks.
        for cluster in &self.seam_welds {
            if cluster.len() < 2 {
                continue;
            }
            let p0 = self.core.pos[cluster[0]];
            if cluster[1..].iter().any(|&v| self.core.pos[v].sub(p0).len_sq() > 0.006 * 0.006) {
                continue;
            }
            let mut sum_n = Vec3::ZERO;
            for &v in cluster {
                sum_n = sum_n.add(norm_acc[v]);
            }
            if sum_n.len_sq() <= 1e-12 {
                continue;
            }
            let avg_dir = sum_n.normalized();
            for &v in cluster {
                let nv = norm_acc[v];
                if nv.len_sq() > 1e-12 && nv.dot(avg_dir) > 0.0 {
                    norm_acc[v] = nv.normalized().scale(0.15).add(avg_dir.scale(0.85));
                }
            }
        }
        for sc in &self.core.sew {
            let pb = self.core.pos[sc.b0]
                .scale(1.0 - sc.w)
                .add(self.core.pos[sc.b1].scale(sc.w));
            if self.core.pos[sc.a].sub(pb).len_sq() > 0.006 * 0.006 {
                continue;
            }
            let nb = norm_acc[sc.b0]
                .scale(1.0 - sc.w)
                .add(norm_acc[sc.b1].scale(sc.w));
            let sum_n = norm_acc[sc.a].add(nb);
            if sum_n.len_sq() <= 1e-12 {
                continue;
            }
            let avg_dir = sum_n.normalized();
            if norm_acc[sc.a].len_sq() > 1e-12 && norm_acc[sc.a].dot(avg_dir) > 0.0 {
                norm_acc[sc.a] = norm_acc[sc.a].normalized().scale(0.35).add(avg_dir.scale(0.65));
            }
            for &b in &[sc.b0, sc.b1] {
                if norm_acc[b].len_sq() > 1e-12 && norm_acc[b].dot(avg_dir) > 0.0 {
                    norm_acc[b] = norm_acc[b].normalized().scale(0.35).add(avg_dir.scale(0.65));
                }
            }
        }
        let strains = if full { self.core.tri_strains() } else { Vec::new() };
        let mut strain_sum = vec![0.0_f32; n];
        let mut tension_sum = vec![0.0_f32; n];
        let mut cnt = vec![0u32; n];
        for (t, &(su, sv)) in self.core.tris.iter().zip(&strains) {
            let m = &self.core.mats[t.slot as usize];
            let pct = su.max(sv).max(0.0) * 100.0;
            // Membrane stress in kPa: line tension (N/m) over thickness.
            let kpa = (m.e_warp * su.max(0.0)).max(m.e_weft * sv.max(0.0)) / m.thickness.max(1e-5) * 1e-3;
            for &v in &t.v {
                strain_sum[v] += pct;
                tension_sum[v] += kpa;
                cnt[v] += 1;
            }
        }
        for i in 0..n {
            let p = self.core.pos[i];
            let nrm = norm_acc[i].normalized();
            self.flat_positions[i * 3] = p.x;
            self.flat_positions[i * 3 + 1] = p.y;
            self.flat_positions[i * 3 + 2] = p.z;
            self.flat_normals[i * 3] = nrm.x;
            self.flat_normals[i * 3 + 1] = nrm.y;
            self.flat_normals[i * 3 + 2] = nrm.z;
            let c = cnt[i].max(1) as f32;
            if full {
                self.flat_strain_pct[i] = strain_sum[i] / c;
                self.flat_tension_kpa[i] = tension_sum[i] / c;
            }
            let clr = match self.avatar.eval_sdf_within(p, 0.085) {
                Some((sdf, nn)) => {
                    let ct = &mut self.contacts[i];
                    ct.q = p.sub(nn.scale(sdf));
                    ct.n = nn;
                    ct.dist = sdf.max(0.0);
                    ct.at = p;
                    sdf
                }
                None => 0.085,
            };
            self.flat_clearance_mm[i] = (clr * 1000.0).max(0.0);
            if !full {
                continue;
            }
            let half_t = 0.5 * self.vert_render_thick[i];
            let p_out = p.add(nrm.scale(half_t));
            let p_in = p.sub(nrm.scale(half_t));
            self.render_positions[i * 3..i * 3 + 3].copy_from_slice(&[p_out.x, p_out.y, p_out.z]);
            self.render_normals[i * 3..i * 3 + 3].copy_from_slice(&[nrm.x, nrm.y, nrm.z]);
            self.render_strain[i] = self.flat_strain_pct[i];
            self.render_tension[i] = self.flat_tension_kpa[i];
            self.render_clearance[i] = self.flat_clearance_mm[i];
            self.render_seam_mask[i] = self.flat_seam_mask[i];

            let ii = n + i;
            self.render_positions[ii * 3..ii * 3 + 3].copy_from_slice(&[p_in.x, p_in.y, p_in.z]);
            self.render_normals[ii * 3..ii * 3 + 3].copy_from_slice(&[-nrm.x, -nrm.y, -nrm.z]);
            self.render_strain[ii] = self.flat_strain_pct[i];
            self.render_tension[ii] = self.flat_tension_kpa[i];
            self.render_clearance[ii] = self.flat_clearance_mm[i];
            self.render_seam_mask[ii] = self.flat_seam_mask[i];
        }
        if !full {
            return;
        }
        for (ei, &(a, b)) in self.open_boundary_edges.iter().enumerate() {
            let rv = |idx: usize| {
                Vec3::new(
                    self.render_positions[idx * 3],
                    self.render_positions[idx * 3 + 1],
                    self.render_positions[idx * 3 + 2],
                )
            };
            let a_out = rv(a);
            let b_out = rv(b);
            let b_in = rv(n + b);
            let a_in = rv(n + a);
            let mut rn = b_out.sub(a_out).cross(a_in.sub(a_out)).normalized();
            if rn.len_sq() < 0.25 {
                rn = Vec3::new(
                    self.flat_normals[a * 3],
                    self.flat_normals[a * 3 + 1],
                    self.flat_normals[a * 3 + 2],
                );
            }
            let base = 2 * n + 4 * ei;
            let pts = [a_out, b_out, b_in, a_in];
            let srcs = [a, b, b, a];
            for k in 0..4 {
                let dst = base + k;
                let pt = pts[k];
                let src = srcs[k];
                self.render_positions[dst * 3..dst * 3 + 3].copy_from_slice(&[pt.x, pt.y, pt.z]);
                self.render_normals[dst * 3..dst * 3 + 3].copy_from_slice(&[rn.x, rn.y, rn.z]);
                self.render_strain[dst] = self.flat_strain_pct[src];
                self.render_tension[dst] = self.flat_tension_kpa[src];
                self.render_clearance[dst] = self.flat_clearance_mm[src];
                self.render_seam_mask[dst] = self.flat_seam_mask[src];
            }
        }
        let mut ds_cursor = self.cloth_render_vert_count;
        for ds in &self.drawstrings {
            ds.write_render_geometry(
                &self.core.pos,
                &self.flat_normals,
                &self.vert_render_thick,
                &self.avatar,
                ds_cursor,
                &mut self.render_positions,
                &mut self.render_normals,
            );
            ds_cursor += ds.render_vert_count();
        }
        for z in &self.zippers {
            z.write_render_geometry(
                &self.core.pos,
                &self.flat_normals,
                &self.vert_render_thick,
                &self.avatar,
                ds_cursor,
                &mut self.render_positions,
                &mut self.render_normals,
            );
            ds_cursor += z.render_vert_count();
        }
        for b in &self.buttons {
            b.write_render_geometry(
                &self.core.pos,
                &self.flat_normals,
                &self.vert_render_thick,
                &self.avatar,
                ds_cursor,
                &mut self.render_positions,
                &mut self.render_normals,
            );
            ds_cursor += b.render_vert_count();
        }
        for bl in &self.belt_loops {
            bl.write_render_geometry(
                &self.core.pos,
                &self.flat_normals,
                &self.vert_render_thick,
                &self.avatar,
                ds_cursor,
                &mut self.render_positions,
                &mut self.render_normals,
            );
            ds_cursor += bl.render_vert_count();
        }
    }
}

/// Small multiplicative hasher for the per-frame grid (the default SipHash is several times
/// slower, more so in WASM). Not DoS-resistant, which does not matter for cell keys.
#[derive(Default, Clone, Copy)]
struct FxHasher(u64);

impl std::hash::Hasher for FxHasher {
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_u64(b as u64);
        }
    }
    fn write_i32(&mut self, i: i32) {
        self.write_u64(i as u32 as u64);
    }
    fn write_u64(&mut self, x: u64) {
        self.0 = (self.0.rotate_left(5) ^ x).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

type FxBuild = std::hash::BuildHasherDefault<FxHasher>;

/// Projects `p` on the plane of triangle `abc` (normal `(b - a) x (c - a)`). Returns the signed
/// distance along that normal and the barycentric coordinates of the foot, or `None` when the
/// foot falls outside the triangle (a 20 % margin closes gaps at folded edges).
/// Seams between two parts of a multi-part sleeve: `(piece A, A's edges, piece B, B's edges)`.
/// Such sleeves are closed by their own seams instead of the one-piece underarm rule.
type SleeveLink = (Uuid, Vec<EdgeRef>, Uuid, Vec<EdgeRef>);

fn sleeve_part_links(pieces: &[PatternPiece], stitching: &StitchingGraph) -> Vec<SleeveLink> {
    let is_sleeve = |id: Uuid| {
        pieces.iter().any(|p| {
            p.id == id
                && p.visible
                && matches!(p.arrangement_zone, ArrangementZone::SleeveLeft | ArrangementZone::SleeveRight)
        })
    };
    let single = |edges: &[EdgeRef]| -> Option<Uuid> {
        let first = edges.first()?.piece_id;
        edges.iter().all(|e| e.piece_id == first).then_some(first)
    };
    stitching
        .bindings
        .iter()
        .filter_map(|b| {
            let (a, c) = (single(&b.interface_a.edges)?, single(&b.interface_b.edges)?);
            (a != c && is_sleeve(a) && is_sleeve(c)).then(|| {
                (a, b.interface_a.edges.clone(), c, b.interface_b.edges.clone())
            })
        })
        .collect()
}

/// First and last point of a seam chain in a mesh's 2D frame, in sewing order.
fn chain_ends(pm: &PanelMesh, edges: &[EdgeRef]) -> Option<(Point2, Point2)> {
    let at = |e: &EdgeRef, frac: f64| -> Option<Point2> {
        pm.boundary_refs
            .iter()
            .filter(|b| b.edge_id == e.edge_id)
            .min_by(|x, y| {
                (x.edge_frac - frac).abs().partial_cmp(&(y.edge_frac - frac).abs()).unwrap_or(std::cmp::Ordering::Equal)
            })
            .map(|b| pm.raw_2d_mm[b.vertex_idx])
    };
    let (first, last) = (edges.first()?, edges.last()?);
    let start = at(first, if first.dir >= 0 { 0.0 } else { 1.0 })?;
    let end = at(last, if last.dir >= 0 { 1.0 } else { 0.0 })?;
    Some((start, end))
}

/// For a part of a multi-part sleeve: its points and the whole sleeve's points (uv, m), with
/// every part laid next to the part with the cap crest along the seams that join them, as if
/// the sleeve were one piece cut apart. `mesh` meshes another part on the same side.
fn sleeve_group_frame(
    p: &PatternPiece,
    pm: &PanelMesh,
    pieces: &[PatternPiece],
    links: &[SleeveLink],
    mesh: impl Fn(&PatternPiece) -> Option<PanelMesh>,
) -> Option<(Vec<(f32, f32)>, Vec<(f32, f32)>)> {
    if !links.iter().any(|l| l.0 == p.id || l.2 == p.id) {
        return None;
    }
    let mut members = vec![p.id];
    let mut k = 0;
    while k < members.len() {
        for l in links {
            for (x, y) in [(l.0, l.2), (l.2, l.0)] {
                if x == members[k] && !members.contains(&y) {
                    members.push(y);
                }
            }
        }
        k += 1;
    }
    let mut meshes: HashMap<Uuid, PanelMesh> = HashMap::new();
    meshes.insert(p.id, pm.clone());
    for &id in &members[1..] {
        let q = pieces.iter().find(|q| q.id == id)?;
        meshes.insert(id, mesh(q)?);
    }
    let top_y = |id: &Uuid| meshes[id].raw_2d_mm.iter().map(|q| q.y).fold(f64::MIN, f64::max);
    let primary = *members.iter().max_by(|a, b| top_y(a).partial_cmp(&top_y(b)).unwrap_or(std::cmp::Ordering::Equal))?;
    // Rigid placement of each part: q -> rotate(q - from, angle) + to.
    let mut xf: HashMap<Uuid, (Point2, f64, Point2)> = HashMap::new();
    xf.insert(primary, (Point2::new(0.0, 0.0), 0.0, Point2::new(0.0, 0.0)));
    let apply = |t: &(Point2, f64, Point2), q: Point2| q.sub(t.0).rotate_around(Point2::new(0.0, 0.0), t.1).add(t.2);
    loop {
        let mut progressed = false;
        for l in links {
            for (x, ex, y, ey) in [(l.0, &l.1, l.2, &l.3), (l.2, &l.3, l.0, &l.1)] {
                if !xf.contains_key(&x) || xf.contains_key(&y) {
                    continue;
                }
                let (Some(mx), Some(my)) = (meshes.get(&x), meshes.get(&y)) else { continue };
                let (Some((xs, xe)), Some((ys, ye))) = (chain_ends(mx, ex), chain_ends(my, ey)) else {
                    continue;
                };
                let (xs, xe) = (apply(&xf[&x], xs), apply(&xf[&x], xe));
                let (dx, dy) = (xe.sub(xs), ye.sub(ys));
                let angle = dx.y.atan2(dx.x) - dy.y.atan2(dy.x);
                xf.insert(y, (ys, angle, xs));
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    if xf.len() != members.len() {
        return None;
    }
    let laid = |id: &Uuid| -> Vec<Point2> { meshes[id].raw_2d_mm.iter().map(|&q| apply(&xf[id], q)).collect() };
    let frame_mm: Vec<Point2> = members.iter().flat_map(laid).collect();
    let (mut lo, mut hi) = (Point2::new(f64::MAX, f64::MAX), Point2::new(f64::MIN, f64::MIN));
    for q in &frame_mm {
        lo = Point2::new(lo.x.min(q.x), lo.y.min(q.y));
        hi = Point2::new(hi.x.max(q.x), hi.y.max(q.y));
    }
    let c = lo.lerp(hi, 0.5);
    let uv = |q: &Point2| (((q.x - c.x) * 0.001) as f32, ((q.y - c.y) * 0.001) as f32);
    Some((laid(&p.id).iter().map(uv).collect(), frame_mm.iter().map(uv).collect()))
}

/// 2D x (in the mesh's own frame) of the centre line for a torso or skirt panel with no centre
/// edge of its own, such as the side panel of a princess seam: its seam with a centre panel is
/// laid as far from the centre line as that seam sits on the centre panel.
fn side_panel_center_x(
    p: &PatternPiece,
    pm: &PanelMesh,
    pieces: &[PatternPiece],
    stitching: &StitchingGraph,
) -> Option<f64> {
    let torso = |z: ArrangementZone| {
        matches!(
            z,
            ArrangementZone::FrontTorso | ArrangementZone::BackTorso | ArrangementZone::FrontSkirt | ArrangementZone::BackSkirt
        )
    };
    let has_centre = |q: &PatternPiece| {
        q.mirror_fold_edge.is_some() || q.seam_loop.edges.iter().any(|e| is_center_label(&e.label))
    };
    if !torso(p.arrangement_zone) || has_centre(p) {
        return None;
    }
    for b in &stitching.bindings {
        for (own, other) in [(&b.interface_a, &b.interface_b), (&b.interface_b, &b.interface_a)] {
            if own.edges.is_empty() || !own.edges.iter().all(|e| e.piece_id == p.id) {
                continue;
            }
            let Some(q) = other.edges.first().and_then(|e| pieces.iter().find(|q| q.id == e.piece_id)) else {
                continue;
            };
            if q.arrangement_zone != p.arrangement_zone
                || !has_centre(q)
                || !other.edges.iter().all(|e| e.piece_id == q.id)
            {
                continue;
            }
            let mean_x = |edges: &mut dyn Iterator<Item = &modelist_core::model::PolyEdge>| -> Option<f64> {
                let xs: Vec<f64> = edges
                    .flat_map(|e| (0..=8).map(move |k| eval_edge_point(e, k as f64 / 8.0).x))
                    .collect();
                (!xs.is_empty()).then(|| xs.iter().sum::<f64>() / xs.len() as f64)
            };
            let qc = if let Some(fi) = q.mirror_fold_edge {
                q.seam_loop.edges.get(fi).map(|e| 0.5 * (e.start.x + e.end().x))
            } else {
                mean_x(&mut q.seam_loop.edges.iter().filter(|e| is_center_label(&e.label)))
            };
            let other_ids: Vec<Uuid> = other.edges.iter().map(|e| e.edge_id).collect();
            let q_seam = mean_x(&mut q.seam_loop.edges.iter().filter(|e| other_ids.contains(&e.id)));
            let (Some(qc), Some(q_seam)) = (qc, q_seam) else { continue };
            let dist = (q_seam - qc).abs();
            let own_ids: Vec<Uuid> = own.edges.iter().map(|e| e.edge_id).collect();
            let seam: Vec<f64> = pm
                .boundary_refs
                .iter()
                .filter(|r| own_ids.contains(&r.edge_id))
                .map(|r| pm.raw_2d_mm[r.vertex_idx].x)
                .collect();
            if seam.is_empty() || pm.raw_2d_mm.is_empty() {
                continue;
            }
            let seam_x = seam.iter().sum::<f64>() / seam.len() as f64;
            let bulk_x = pm.raw_2d_mm.iter().map(|q| q.x).sum::<f64>() / pm.raw_2d_mm.len() as f64;
            return Some(if bulk_x >= seam_x { seam_x - dist } else { seam_x + dist });
        }
    }
    None
}

fn project_on_triangle(p: Vec3, a: Vec3, b: Vec3, c: Vec3) -> Option<(f32, [f32; 3])> {
    const MARGIN: f32 = -0.2;
    let ab = b.sub(a);
    let ac = c.sub(a);
    let n = ab.cross(ac);
    let n2 = n.len_sq();
    if n2 < 1e-14 {
        return None;
    }
    let ap = p.sub(a);
    let d = ap.dot(n) / n2.sqrt();
    let w_b = ap.cross(ac).dot(n) / n2;
    let w_c = ab.cross(ap).dot(n) / n2;
    let w_a = 1.0 - w_b - w_c;
    if w_a < MARGIN || w_b < MARGIN || w_c < MARGIN {
        return None;
    }
    let (ca, cb, cc) = (w_a.max(0.0), w_b.max(0.0), w_c.max(0.0));
    let s = (ca + cb + cc).max(1e-6);
    Some((d, [ca / s, cb / s, cc / s]))
}

fn hex_to_rgb(hex: &str) -> [f32; 3] {
    let h = hex.trim_start_matches('#');
    if h.len() != 6 {
        return [0.5, 0.5, 0.5];
    }
    let c = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).map(|v| v as f32 / 255.0).unwrap_or(0.5);
    [c(0), c(2), c(4)]
}

/// Neighbour position sums per vertex (for "away from the panel" directions at edges).
fn neighbour_sums(pos: &[Vec3], tris: &[[usize; 3]]) -> (Vec<Vec3>, Vec<u32>) {
    let mut sum = vec![Vec3::ZERO; pos.len()];
    let mut cnt = vec![0u32; pos.len()];
    for t in tris {
        for k in 0..3 {
            let a = t[k];
            for j in 1..3 {
                let b = t[(k + j) % 3];
                sum[a] = sum[a].add(pos[b]);
                cnt[a] += 1;
            }
        }
    }
    (sum, cnt)
}

/// Point and outward ("away from its panel") direction at chain parameter `u`.
fn chain_point(
    chain: &[(usize, f64)],
    u: f64,
    pos: &[Vec3],
    nb_sum: &[Vec3],
    nb_cnt: &[u32],
) -> (Vec3, Vec3) {
    let k = chain
        .iter()
        .position(|c| c.1 >= u)
        .unwrap_or(chain.len() - 1)
        .max(1);
    let (g0, u0) = chain[k - 1];
    let (g1, u1) = chain[k];
    let t = if u1 - u0 > 1e-9 {
        ((u - u0) / (u1 - u0)).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let p = pos[g0].add(pos[g1].sub(pos[g0]).scale(t));
    let away_at = |g: usize| -> Vec3 {
        if nb_cnt[g] == 0 {
            return Vec3::new(0.0, 1.0, 0.0);
        }
        pos[g].sub(nb_sum[g].scale(1.0 / nb_cnt[g] as f32))
    };
    let tangent = pos[g1].sub(pos[g0]).normalized();
    let mut away = away_at(g0).add(away_at(g1));
    away = away.sub(tangent.scale(away.dot(tangent)));
    let away = if away.len() < 1e-6 {
        Vec3::new(0.0, 1.0, 0.0)
    } else {
        away.normalized()
    };
    (p, away)
}

fn aligned_interface_spans(
    edges_a: &[EdgeRef],
    edges_b: &[EdgeRef],
    sewn_len: &HashMap<(Uuid, Uuid), f64>,
) -> (Vec<(f64, f64, usize, f64)>, Vec<(f64, f64, usize, f64)>) {
    let build_splits = |edges: &[EdgeRef]| -> (Vec<f64>, Vec<f64>) {
        let lens: Vec<f64> = edges
            .iter()
            .map(|er| *sewn_len.get(&(er.piece_id, er.edge_id)).unwrap_or(&1.0))
            .collect();
        let tot: f64 = lens.iter().sum::<f64>().max(1.0);
        let mut splits = Vec::with_capacity(edges.len() + 1);
        splits.push(0.0);
        let mut cum = 0.0;
        for &l in &lens {
            cum += l;
            splits.push((cum / tot).clamp(0.0, 1.0));
        }
        if let Some(last) = splits.last_mut() {
            *last = 1.0;
        }
        (splits, lens)
    };
    let (mut sa, lens_a) = build_splits(edges_a);
    let (mut sb, lens_b) = build_splits(edges_b);
    if edges_a.len() >= 2 && edges_b.len() >= 2 {
        let mut min_j = 1usize;
        for i in 1..edges_a.len() {
            let mut best: Option<(f64, usize)> = None;
            for j in min_j..edges_b.len() {
                let d = (sa[i] - sb[j]).abs();
                if d <= 0.08 && best.is_none_or(|b| d < b.0) {
                    best = Some((d, j));
                }
            }
            let Some((d, j)) = best else { continue };
            if i + 1 < edges_a.len() && (sa[i + 1] - sb[j]).abs() < d {
                continue;
            }
            let c = 0.5 * (sa[i] + sb[j]);
            if c > sa[i - 1] + 1e-4
                && c < sa[i + 1] - 1e-4
                && c > sb[j - 1] + 1e-4
                && c < sb[j + 1] - 1e-4
            {
                sa[i] = c;
                sb[j] = c;
                min_j = j + 1;
            }
        }
    }
    let spans_a = (0..edges_a.len())
        .map(|i| (sa[i], sa[i + 1], i, lens_a[i]))
        .collect();
    let spans_b = (0..edges_b.len())
        .map(|j| (sb[j], sb[j + 1], j, lens_b[j]))
        .collect();
    (spans_a, spans_b)
}

fn build_interface_chain_with_spans(
    edges: &[EdgeRef],
    spans: &[(f64, f64, usize, f64)],
    side: i8,
    edge_vert_map: &HashMap<(Uuid, i8, Uuid), Vec<BoundVert>>,
) -> Vec<(usize, f64)> {
    let mut chain = Vec::new();
    for &(u0, u1, ei, _) in spans {
        let er = &edges[ei];
        let vs = edge_vert_map
            .get(&(er.piece_id, side, er.edge_id))
            .or_else(|| edge_vert_map.get(&(er.piece_id, 1, er.edge_id)));
        if let Some(vs) = vs {
            let span = (u1 - u0).max(1e-6);
            for bv in vs {
                let local = if er.dir >= 0 {
                    bv.sewn_frac
                } else {
                    1.0 - bv.sewn_frac
                };
                chain.push((bv.global_idx, (u0 + local * span).clamp(0.0, 1.0)));
            }
        }
    }
    chain.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
    chain
}

fn pair_chains_barycentric(chain_a: &[(usize, f64)], chain_b: &[(usize, f64)], out: &mut Vec<BarySew>) {
    let mut a = chain_a.to_vec();
    let mut b = chain_b.to_vec();
    a.sort_by(|x, y| x.1.partial_cmp(&y.1).unwrap_or(std::cmp::Ordering::Equal));
    b.sort_by(|x, y| x.1.partial_cmp(&y.1).unwrap_or(std::cmp::Ordering::Equal));
    a.dedup_by(|x, y| x.0 == y.0 && (x.1 - y.1).abs() < 1e-5);
    b.dedup_by(|x, y| x.0 == y.0 && (x.1 - y.1).abs() < 1e-5);
    if a.is_empty() || b.is_empty() {
        return;
    }
    emit_one_way(&a, &b, out);
    emit_one_way(&b, &a, out);
}

fn emit_one_way(src: &[(usize, f64)], dst: &[(usize, f64)], out: &mut Vec<BarySew>) {
    if dst.len() == 1 {
        let b0 = dst[0].0;
        for &(a, _) in src {
            if a != b0 {
                out.push(BarySew { a, b0, b1: b0, w: 0.0 });
            }
        }
        return;
    }
    let mut seg = 0usize;
    for &(a, u) in src {
        while seg + 1 < dst.len() && dst[seg].1 < u - 1e-3 {
            seg += 1;
        }
        let mut matched_exact = false;
        let mut k = seg;
        while k < dst.len() && dst[k].1 <= u + 1e-3 {
            if (dst[k].1 - u).abs() <= 1e-3 {
                matched_exact = true;
                if dst[k].0 != a {
                    out.push(BarySew {
                        a,
                        b0: dst[k].0,
                        b1: dst[k].0,
                        w: 0.0,
                    });
                }
            }
            k += 1;
        }
        if matched_exact {
            continue;
        }
        let mut b_idx = seg.min(dst.len() - 2);
        while b_idx + 1 < dst.len() && dst[b_idx + 1].1 <= u {
            b_idx += 1;
        }
        if b_idx >= dst.len() - 1 {
            b_idx = dst.len() - 2;
        }
        while b_idx > 0 && (dst[b_idx + 1].1 - dst[b_idx].1).abs() <= 1e-6 {
            b_idx -= 1;
        }
        let (b0, u0) = dst[b_idx];
        let (b1, u1) = dst[b_idx + 1];
        if a == b0 || a == b1 {
            continue;
        }
        let du = u1 - u0;
        let w = if du <= 1e-6 {
            0.0
        } else {
            ((u - u0) / du).clamp(0.0, 1.0) as f32
        };
        out.push(BarySew { a, b0, b1, w });
    }
}

fn build_conformal_edge_stations(
    pieces: &[PatternPiece],
    stitching: &StitchingGraph,
    sizing_map: &HashMap<Uuid, SizingMap>,
    pre_sewn_len: &HashMap<(Uuid, Uuid), f64>,
    default_spacing_mm: f64,
) -> HashMap<Uuid, Vec<f64>> {
    let piece_by_id: HashMap<Uuid, &PatternPiece> = pieces
        .iter()
        .filter(|p| p.visible)
        .map(|p| (p.id, p))
        .collect();
    let mut edge_stations: HashMap<Uuid, Vec<f64>> = HashMap::new();
    let mut mandatory_stations: HashMap<Uuid, Vec<f64>> = HashMap::new();

    let desired_sub_steps = |er: &EdgeRef, u0_local: f64, u1_local: f64| -> (usize, f64) {
        let len_eff = *pre_sewn_len.get(&(er.piece_id, er.edge_id)).unwrap_or(&20.0);
        let frac_span = (u1_local - u0_local).abs().clamp(1e-6, 1.0);
        let sub_len = (len_eff * frac_span).max(1.0);
        let Some(piece) = piece_by_id.get(&er.piece_id) else {
            return (1, sub_len);
        };
        let Some(edge) = piece.seam_loop.edges.iter().find(|e| e.id == er.edge_id) else {
            return (1, sub_len);
        };
        let ds = if let Some(smap) = sizing_map.get(&er.piece_id) {
            let full_len = edge_total_length(edge).max(1.0);
            let mut min_ds = 30.0_f64;
            for k in 0..=6 {
                let lf = u0_local + (u1_local - u0_local) * (k as f64 / 6.0);
                let s = (lf * full_len).clamp(0.0, full_len);
                let t = invert_edge_arc_length(edge, s);
                let pt = eval_edge_point(edge, t);
                min_ds = min_ds.min(smap.eval_mm(pt));
            }
            min_ds.clamp(4.0, 30.0)
        } else {
            default_spacing_mm.clamp(6.0, 35.0)
        };
        let steps = ((sub_len / ds).ceil() as usize).clamp(1, 64);
        (steps, sub_len)
    };

    let merge_edge_stations = |map: &mut HashMap<Uuid, Vec<f64>>,
                               mand_map: &mut HashMap<Uuid, Vec<f64>>,
                               edge_id: Uuid,
                               len_eff: f64,
                               new_pts: &[f64],
                               new_mandatory: &[f64]| {
        let min_du = (3.5 / len_eff.max(4.0)).clamp(1e-4, 0.25);
        let mand = mand_map.entry(edge_id).or_default();
        mand.push(0.0);
        mand.push(1.0);
        for &m in new_mandatory {
            mand.push(m.clamp(0.0, 1.0));
        }
        mand.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        mand.dedup_by(|a, b| (*a - *b).abs() < 1e-4);

        let entry = map.entry(edge_id).or_default();
        let mut combined: Vec<(f64, bool)> = Vec::with_capacity(entry.len() + new_pts.len() + mand.len());
        for &m in mand.iter() {
            combined.push((m, true));
        }
        for &u in entry.iter().chain(new_pts.iter()) {
            let uc = u.clamp(0.0, 1.0);
            if mand.iter().all(|&m| (uc - m).abs() >= min_du) {
                combined.push((uc, false));
            }
        }
        combined.sort_by(|a, b| {
            a.0.partial_cmp(&b.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.1.cmp(&a.1))
        });
        let mut clean: Vec<f64> = Vec::with_capacity(combined.len());
        for (uc, is_mand) in combined {
            if is_mand {
                if clean.last().is_none_or(|&prev| (uc - prev).abs() >= 1e-4) {
                    clean.push(uc);
                }
            } else if clean.last().is_none_or(|&prev| uc - prev >= min_du) {
                clean.push(uc);
            }
        }
        *entry = clean;
    };

    let mut add_interface_pair = |edges_a: &[EdgeRef], edges_b: &[EdgeRef]| {
        if edges_a.is_empty() || edges_b.is_empty() {
            return;
        }
        if !edges_a
            .iter()
            .chain(edges_b.iter())
            .all(|er| piece_by_id.contains_key(&er.piece_id))
        {
            return;
        }
        let (spans_a, spans_b) = aligned_interface_spans(edges_a, edges_b, pre_sewn_len);
        let mut splits: Vec<f64> = vec![0.0, 1.0];
        for &(u0, u1, _, _) in spans_a.iter().chain(spans_b.iter()) {
            splits.push(u0);
            splits.push(u1);
        }
        splits.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        splits.dedup_by(|a, b| (*a - *b).abs() < 1e-4);

        let find_span = |spans: &[(f64, f64, usize, f64)], umid: f64| -> (f64, f64, usize, f64) {
            spans
                .iter()
                .copied()
                .find(|&(u0, u1, _, _)| umid >= u0 - 1e-6 && umid <= u1 + 1e-6)
                .unwrap_or(spans[0])
        };

        let mut iface_stations: Vec<f64> = vec![0.0];
        for w in splits.windows(2) {
            let (u0, u1) = (w[0], w[1]);
            if u1 - u0 < 1e-4 {
                continue;
            }
            let umid = 0.5 * (u0 + u1);
            let (a0, a1, eia, _) = find_span(&spans_a, umid);
            let (b0, b1, eib, _) = find_span(&spans_b, umid);
            let era = &edges_a[eia];
            let erb = &edges_b[eib];
            let la0 = ((u0 - a0) / (a1 - a0).max(1e-6)).clamp(0.0, 1.0);
            let la1 = ((u1 - a0) / (a1 - a0).max(1e-6)).clamp(0.0, 1.0);
            let lb0 = ((u0 - b0) / (b1 - b0).max(1e-6)).clamp(0.0, 1.0);
            let lb1 = ((u1 - b0) / (b1 - b0).max(1e-6)).clamp(0.0, 1.0);
            let (loc_a0, loc_a1) = if era.dir >= 0 { (la0, la1) } else { (1.0 - la1, 1.0 - la0) };
            let (loc_b0, loc_b1) = if erb.dir >= 0 { (lb0, lb1) } else { (1.0 - lb1, 1.0 - lb0) };
            let (na, sub_la) = desired_sub_steps(era, loc_a0, loc_a1);
            let (nb, sub_lb) = desired_sub_steps(erb, loc_b0, loc_b1);
            let max_safe = ((sub_la.min(sub_lb) / 3.8).floor() as usize).clamp(1, 64);
            let n_sub = na.max(nb).min(max_safe).clamp(1, 64);
            for k in 1..=n_sub {
                iface_stations.push(u0 + (u1 - u0) * (k as f64 / n_sub as f64));
            }
        }
        for (u0, u1, er, len_eff) in spans_a
            .into_iter()
            .map(|(u0, u1, ei, l)| (u0, u1, &edges_a[ei], l))
            .chain(
                spans_b
                    .into_iter()
                    .map(|(u0, u1, ei, l)| (u0, u1, &edges_b[ei], l)),
            )
        {
            let span = (u1 - u0).max(1e-6);
            let project_list = |src: &[f64]| -> Vec<f64> {
                let mut out = Vec::new();
                for &u in src {
                    if u >= u0 - 1e-6 && u <= u1 + 1e-6 {
                        let mut loc = ((u - u0) / span).clamp(0.0, 1.0);
                        if er.dir < 0 {
                            loc = 1.0 - loc;
                        }
                        out.push(loc);
                    }
                }
                out
            };
            let local = project_list(&iface_stations);
            let mand = project_list(&splits);
            merge_edge_stations(
                &mut edge_stations,
                &mut mandatory_stations,
                er.edge_id,
                len_eff,
                &local,
                &mand,
            );
        }
    };

    for binding in &stitching.bindings {
        add_interface_pair(&binding.interface_a.edges, &binding.interface_b.edges);
    }
    let sleeve_links = sleeve_part_links(pieces, stitching);
    for p in pieces.iter().filter(|p| p.visible) {
        if matches!(p.arrangement_zone, ArrangementZone::SleeveLeft | ArrangementZone::SleeveRight)
            && p.seam_loop.edges.len() >= 5
            && !sleeve_links.iter().any(|l| l.0 == p.id || l.2 == p.id)
        {
            let e_bu = [EdgeRef {
                piece_id: p.id,
                edge_id: p.seam_loop.edges[1].id,
                dir: 1,
            }];
            let e_fu = [EdgeRef {
                piece_id: p.id,
                edge_id: p.seam_loop.edges[4].id,
                dir: -1,
            }];
            add_interface_pair(&e_bu, &e_fu);
        }
    }
    edge_stations
}

fn build_seam_welds(n_verts: usize, sew: &[BarySew]) -> (Vec<Vec<usize>>, Vec<usize>) {
    let mut parent: Vec<usize> = (0..n_verts).collect();
    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    let union = |parent: &mut [usize], a: usize, b: usize| {
        let ra = find(parent, a);
        let rb = find(parent, b);
        if ra != rb {
            let (lo, hi) = if ra < rb { (ra, rb) } else { (rb, ra) };
            parent[hi] = lo;
        }
    };
    for sc in sew {
        if sc.w <= 0.015 {
            union(&mut parent, sc.a, sc.b0);
        } else if sc.w >= 0.985 {
            union(&mut parent, sc.a, sc.b1);
        }
    }
    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for v in 0..n_verts {
        let r = find(&mut parent, v);
        groups.entry(r).or_default().push(v);
    }
    let mut vert_root: Vec<usize> = (0..n_verts).collect();
    let mut clusters: Vec<Vec<usize>> = Vec::new();
    for (root, mut vs) in groups {
        if (2..=8).contains(&vs.len()) {
            vs.sort_unstable();
            for &v in &vs {
                vert_root[v] = root;
            }
            clusters.push(vs);
        }
    }
    clusters.sort_by_key(|c| c[0]);
    (clusters, vert_root)
}

fn build_cross_seam_hinges(
    tri_idx: &[[usize; 3]],
    tri_grain: &[Point2],
    tri_slot: &[u16],
    rest2d: &[Point2],
    vert_root: &[usize],
    turned_roots: &HashSet<usize>,
) -> Vec<HingeElem> {
    let mut edge_count: HashMap<(usize, usize), usize> = HashMap::new();
    for &[a, b, c] in tri_idx {
        for (u, v) in [(a, b), (b, c), (c, a)] {
            let key = if u < v { (u, v) } else { (v, u) };
            *edge_count.entry(key).or_insert(0) += 1;
        }
    }
    #[derive(Clone, Copy)]
    struct BoundEdgeTri {
        u: usize,
        v: usize,
        opp: usize,
        slot: u16,
        grain: Point2,
    }
    let mut welded_groups: HashMap<(usize, usize), Vec<BoundEdgeTri>> = HashMap::new();
    for (ti, &[a, b, c]) in tri_idx.iter().enumerate() {
        let slot = tri_slot[ti];
        let grain = tri_grain[ti];
        for (u, v, opp) in [(a, b, c), (b, c, a), (c, a, b)] {
            let key = if u < v { (u, v) } else { (v, u) };
            if edge_count.get(&key).copied().unwrap_or(0) != 1 {
                continue;
            }
            let ru = vert_root[u];
            let rv = vert_root[v];
            if ru == rv || (turned_roots.contains(&ru) && turned_roots.contains(&rv)) {
                continue;
            }
            let wkey = if ru < rv { (ru, rv) } else { (rv, ru) };
            welded_groups.entry(wkey).or_default().push(BoundEdgeTri {
                u,
                v,
                opp,
                slot,
                grain,
            });
        }
    }
    let mut out = Vec::new();
    let mut keys: Vec<(usize, usize)> = welded_groups.keys().copied().collect();
    keys.sort_unstable();
    for wkey in keys {
        let group = &welded_groups[&wkey];
        if group.len() != 2 {
            continue;
        }
        let ea = group[0];
        let mut eb = group[1];
        if vert_root[ea.u] != vert_root[eb.u] {
            std::mem::swap(&mut eb.u, &mut eb.v);
        }
        if vert_root[ea.u] != vert_root[eb.u] || vert_root[ea.v] != vert_root[eb.v] {
            continue;
        }
        if ea.opp == eb.opp || vert_root[ea.opp] == vert_root[eb.opp] {
            continue;
        }
        let da = rest2d[ea.v].sub(rest2d[ea.u]);
        let db = rest2d[eb.v].sub(rest2d[eb.u]);
        let la = da.len();
        let lb = db.len();
        if la < 1e-4 || lb < 1e-4 || (la - lb).abs() / la.max(lb) > 0.35 {
            continue;
        }
        let dir_a = da.scale(1.0 / la);
        let dir_b = db.scale(1.0 / lb);
        let va = rest2d[ea.opp].sub(rest2d[ea.u]);
        let vb = rest2d[eb.opp].sub(rest2d[eb.u]);
        let ua = va.dot(dir_a);
        let ha = va.perp_dot(dir_a).abs();
        let ub = vb.dot(dir_b);
        let hb = vb.perp_dot(dir_b).abs();
        if ha < 1e-4 || hb < 1e-4 {
            continue;
        }
        let l = 0.5 * (la + lb);
        let p0 = Point2::new(0.0, 0.0);
        let p1 = Point2::new(l, 0.0);
        let p2 = Point2::new(ua * (l / la), ha);
        let p3 = Point2::new(ub * (l / lb), -hb);
        let ca = dir_a.dot(ea.grain.normalized());
        let cb = dir_b.dot(eb.grain.normalized());
        let warp_w = (1.0 - 0.5 * (ca * ca + cb * cb)).clamp(0.0, 1.0) as f32;
        if let Some(mut h1) = make_hinge(
            [ea.u, ea.v, ea.opp, eb.opp],
            [p0, p1, p2, p3],
            Point2::new(1.0, 0.0),
            ea.slot,
        ) {
            h1.warp_w = warp_w;
            h1.area2 *= 2.0;
            out.push(h1);
        }
        if let Some(mut h2) = make_hinge(
            [eb.u, eb.v, eb.opp, ea.opp],
            [p0, p1, p3, p2],
            Point2::new(1.0, 0.0),
            eb.slot,
        ) {
            h2.warp_w = warp_w;
            h2.area2 *= 2.0;
            out.push(h2);
        }
    }
    out
}

#[cfg(test)]
mod zone_rule_tests {
    use super::*;

    #[test]
    fn test_zone_rule_only_holds_for_a_sleeve_facing_a_torso_panel_right_way_out() {
        // Sleeve against torso, facing, unfolded: outside to outside.
        assert!(zone_pair(ZONE_SLEEVE, ZONE_TORSO, -0.9, true));
        assert!(zone_pair(ZONE_TORSO, ZONE_SLEEVE, -0.5, true));
        // Not facing (stacked or crossing at an angle): no rule.
        assert!(!zone_pair(ZONE_SLEEVE, ZONE_TORSO, 0.9, true));
        assert!(!zone_pair(ZONE_SLEEVE, ZONE_TORSO, -0.1, true));
        // Folded cloth: the normal no longer says where outside is.
        assert!(!zone_pair(ZONE_SLEEVE, ZONE_TORSO, -0.9, false));
        // Same zone, or a trim/hood (other): no rule.
        assert!(!zone_pair(ZONE_SLEEVE, ZONE_SLEEVE, -0.9, true));
        assert!(!zone_pair(ZONE_TORSO, ZONE_TORSO, -0.9, true));
        assert!(!zone_pair(ZONE_OTHER, ZONE_TORSO, -0.9, true));
        assert!(!zone_pair(ZONE_SLEEVE, ZONE_OTHER, -0.9, true));
    }
}
