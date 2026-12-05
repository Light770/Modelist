//! Cloth-to-cloth collision within a garment.
//!
//! A reusable uniform 3D grid of the cloth triangles serves three passes:
//! - vertex-triangle contacts within the cloth thickness ([`ClothSpatialHash::detect`]);
//! - edge-edge contacts ([`ClothSpatialHash::detect_edges`]): two sheets can cross edge
//!   through edge with every vertex out of reach of the other sheet;
//! - a global intersection analysis ([`ClothSpatialHash::untangle`]) that finds the parts of
//!   the cloth already on the wrong side of another sheet and pushes them back through it,
//!   since contacts alone keep crossed cloth on the side it is on.
//!
//! Pairs that touch by construction never collide: mesh neighbours, also through one seam link
//! ([`ClothSpatialHash::topo_near`]). A sleeve facing a torso panel is left to the zone
//! contacts in `xpbd` (they meet outside to outside, a rule that also pulls crossed cloth back).

use crate::avatar::Vec3;
use crate::xpbd::BarySew;

/// Cell size for the cloth spatial hash, m.
const CELL_SIZE: f32 = 0.018;
/// Maximum positional separation per substep, m (prevents explosive impulses).
const MAX_SELF_PUSH: f32 = 0.0016;
/// Maximum grid dimension per axis so an exploded outlier vertex cannot OOM.
const MAX_GRID_DIM: usize = 160;

#[derive(Debug, Clone, Copy)]
pub(crate) struct SelfContact {
    pub vert: usize,
    pub tri: [usize; 3],
    pub bary: [f32; 3],
    pub normal: Vec3,
    pub penetration: f32,
}

/// Reusable uniform 3D grid indexing cloth triangles.
pub(crate) struct ClothSpatialHash {
    origin: Vec3,
    h: f32,
    dims: [usize; 3],
    cell_start: Vec<u32>,
    items: Vec<u32>,
    tri_lo_hi: Vec<(Vec3, Vec3)>,
    /// Mesh neighbours of each vertex (CSR, sorted): `nbr[nbr_start[v]..nbr_start[v + 1]]`.
    nbr_start: Vec<u32>,
    nbr: Vec<u32>,
    /// Vertices each vertex is sewn or welded to (CSR).
    partner_start: Vec<u32>,
    partner: Vec<u32>,
    /// Vertices within SEAM_BAND_M (pattern distance) of a sewn or welded vertex.
    band: Vec<bool>,
    /// Rest (pattern) position of each vertex, m.
    rest: Vec<[f32; 2]>,
    /// Pattern distance to the nearest sewn vertex of the same panel, and that vertex.
    seam_dist: Vec<f32>,
    seam_src: Vec<u32>,
    /// Unique mesh edges `(a, b)`, `a < b`.
    edges: Vec<[u32; 2]>,
    /// Edge indices of each triangle, and the first triangle holding each edge.
    tri_edges: Vec<[u32; 3]>,
    edge_owner: Vec<u32>,
    /// Zone class of each vertex (see `xpbd::ZONE_*`); pairs of different non-zero classes
    /// that face each other are left to the zone contacts.
    zone: Vec<u8>,
    /// Zone pairs inside the seam band are left to ordinary contacts (set while sewing).
    pub zone_band: bool,
    vert_panel: Vec<u16>,
    vert_layer: Vec<u8>,
}

impl ClothSpatialHash {
    pub fn new(
        vert_panel: Vec<u16>,
        vert_layer: Vec<u8>,
        sew: &[BarySew],
        seam_welds: &[Vec<usize>],
        tris: &[[usize; 3]],
        rest: &[[f32; 2]],
    ) -> Self {
        let n = vert_panel.len();
        let csr = |pairs: &mut Vec<(u32, u32)>| -> (Vec<u32>, Vec<u32>) {
            pairs.sort_unstable();
            pairs.dedup();
            let mut start = vec![0u32; n + 1];
            for &(a, _) in pairs.iter() {
                start[a as usize + 1] += 1;
            }
            for i in 0..n {
                start[i + 1] += start[i];
            }
            (start, pairs.iter().map(|&(_, b)| b).collect())
        };
        let mut edges: Vec<(u32, u32)> = Vec::with_capacity(tris.len() * 6);
        for t in tris {
            for k in 0..3 {
                let (a, b) = (t[k], t[(k + 1) % 3]);
                if a < n && b < n && a != b {
                    edges.push((a as u32, b as u32));
                    edges.push((b as u32, a as u32));
                }
            }
        }
        let (nbr_start, nbr) = csr(&mut edges);
        let unique_edges: Vec<[u32; 2]> = edges.iter().filter(|e| e.0 < e.1).map(|e| [e.0, e.1]).collect();
        let mut tri_edges = Vec::with_capacity(tris.len());
        let mut edge_owner = vec![u32::MAX; unique_edges.len()];
        for (ti, t) in tris.iter().enumerate() {
            let mut te = [u32::MAX; 3];
            for k in 0..3 {
                let (a, b) = (t[k].min(t[(k + 1) % 3]) as u32, t[k].max(t[(k + 1) % 3]) as u32);
                if let Ok(i) = unique_edges.binary_search(&[a, b]) {
                    te[k] = i as u32;
                    if edge_owner[i] == u32::MAX {
                        edge_owner[i] = ti as u32;
                    }
                }
            }
            tri_edges.push(te);
        }
        let mut links: Vec<(u32, u32)> = Vec::new();
        let mut link = |a: usize, b: usize| {
            if a < n && b < n && a != b {
                links.push((a as u32, b as u32));
                links.push((b as u32, a as u32));
            }
        };
        for s in sew {
            link(s.a, s.b0);
            link(s.a, s.b1);
        }
        for cluster in seam_welds {
            for i in 0..cluster.len() {
                for j in (i + 1)..cluster.len() {
                    link(cluster[i], cluster[j]);
                }
            }
        }
        let (partner_start, partner) = csr(&mut links);
        // Pattern (rest) distance from each vertex to the nearest sewn or welded vertex of its
        // panel, up to SEAM_BAND_M, by Dijkstra over the mesh edges.
        let rest: Vec<[f32; 2]> = if rest.len() == n { rest.to_vec() } else { vec![[0.0; 2]; n] };
        let rd = |a: usize, b: usize| ((rest[a][0] - rest[b][0]).powi(2) + (rest[a][1] - rest[b][1]).powi(2)).sqrt();
        let mut seam_dist = vec![f32::INFINITY; n];
        let mut seam_src = vec![u32::MAX; n];
        let mut heap = std::collections::BinaryHeap::new();
        for v in 0..n {
            if partner_start[v + 1] > partner_start[v] {
                seam_dist[v] = 0.0;
                seam_src[v] = v as u32;
                heap.push(std::cmp::Reverse((0u32, v as u32)));
            }
        }
        while let Some(std::cmp::Reverse((dk, v))) = heap.pop() {
            let v = v as usize;
            let d = dk as f32 * 1e-6;
            if d > seam_dist[v] + 1e-9 {
                continue;
            }
            for &w in &nbr[nbr_start[v] as usize..nbr_start[v + 1] as usize] {
                let w = w as usize;
                let nd = d + rd(v, w);
                if nd < seam_dist[w] && nd <= SEAM_BAND_M {
                    seam_dist[w] = nd;
                    seam_src[w] = seam_src[v];
                    heap.push(std::cmp::Reverse(((nd * 1e6) as u32, w as u32)));
                }
            }
        }
        let band: Vec<bool> = seam_dist.iter().map(|&d| d <= SEAM_BAND_M).collect();
        Self {
            origin: Vec3::ZERO,
            h: CELL_SIZE,
            dims: [1, 1, 1],
            cell_start: vec![0, 0],
            items: Vec::new(),
            tri_lo_hi: Vec::new(),
            nbr_start,
            nbr,
            partner_start,
            partner,
            band,
            rest,
            seam_dist,
            seam_src,
            edges: unique_edges,
            tri_edges,
            edge_owner,
            zone: vec![0; n],
            zone_band: true,
            vert_panel,
            vert_layer,
        }
    }

    #[inline]
    fn clamp_cell(&self, v: f32, axis: usize) -> usize {
        if v <= 0.0 {
            0
        } else {
            (v as usize).min(self.dims[axis] - 1)
        }
    }

    /// Rebuilds the spatial grid for `tris` at `pos` with padding `pad` (m).
    pub fn rebuild(&mut self, pos: &[Vec3], tris: &[[usize; 3]], pad: f32) {
        self.tri_lo_hi.clear();
        if tris.is_empty() || pos.is_empty() {
            self.dims = [1, 1, 1];
            self.cell_start.clear();
            self.cell_start.resize(2, 0);
            self.items.clear();
            return;
        }
        let mut lo = Vec3::new(f32::INFINITY, f32::INFINITY, f32::INFINITY);
        let mut hi = Vec3::new(f32::NEG_INFINITY, f32::NEG_INFINITY, f32::NEG_INFINITY);
        self.tri_lo_hi.reserve(tris.len());
        for t in tris {
            let (a, b, c) = (pos[t[0]], pos[t[1]], pos[t[2]]);
            let tlo = Vec3::new(
                a.x.min(b.x).min(c.x) - pad,
                a.y.min(b.y).min(c.y) - pad,
                a.z.min(b.z).min(c.z) - pad,
            );
            let thi = Vec3::new(
                a.x.max(b.x).max(c.x) + pad,
                a.y.max(b.y).max(c.y) + pad,
                a.z.max(b.z).max(c.z) + pad,
            );
            lo = Vec3::new(lo.x.min(tlo.x), lo.y.min(tlo.y), lo.z.min(tlo.z));
            hi = Vec3::new(hi.x.max(thi.x), hi.y.max(thi.y), hi.z.max(thi.z));
            self.tri_lo_hi.push((tlo, thi));
        }

        let span = hi.sub(lo);
        let min_h = (span.x.max(span.y).max(span.z) / MAX_GRID_DIM as f32).max(CELL_SIZE);
        self.h = min_h;
        self.origin = lo.sub(Vec3::new(self.h, self.h, self.h));
        self.dims = [
            (((hi.x - self.origin.x) / self.h).ceil() as usize + 2).clamp(1, MAX_GRID_DIM),
            (((hi.y - self.origin.y) / self.h).ceil() as usize + 2).clamp(1, MAX_GRID_DIM),
            (((hi.z - self.origin.z) / self.h).ceil() as usize + 2).clamp(1, MAX_GRID_DIM),
        ];
        let ncell = self.dims[0] * self.dims[1] * self.dims[2];
        self.cell_start.clear();
        self.cell_start.resize(ncell + 1, 0);

        for &(tlo, thi) in &self.tri_lo_hi {
            let x0 = self.clamp_cell((tlo.x - self.origin.x) / self.h, 0);
            let x1 = self.clamp_cell((thi.x - self.origin.x) / self.h, 0);
            let y0 = self.clamp_cell((tlo.y - self.origin.y) / self.h, 1);
            let y1 = self.clamp_cell((thi.y - self.origin.y) / self.h, 1);
            let z0 = self.clamp_cell((tlo.z - self.origin.z) / self.h, 2);
            let z1 = self.clamp_cell((thi.z - self.origin.z) / self.h, 2);
            for z in z0..=z1 {
                for y in y0..=y1 {
                    let row = (z * self.dims[1] + y) * self.dims[0];
                    for x in x0..=x1 {
                        self.cell_start[row + x + 1] += 1;
                    }
                }
            }
        }
        for c in 1..=ncell {
            self.cell_start[c] += self.cell_start[c - 1];
        }
        let total = self.cell_start[ncell] as usize;
        self.items.clear();
        self.items.resize(total, 0);
        let mut fill = self.cell_start.clone();
        for (ti, &(tlo, thi)) in self.tri_lo_hi.iter().enumerate() {
            let x0 = self.clamp_cell((tlo.x - self.origin.x) / self.h, 0);
            let x1 = self.clamp_cell((thi.x - self.origin.x) / self.h, 0);
            let y0 = self.clamp_cell((tlo.y - self.origin.y) / self.h, 1);
            let y1 = self.clamp_cell((thi.y - self.origin.y) / self.h, 1);
            let z0 = self.clamp_cell((tlo.z - self.origin.z) / self.h, 2);
            let z1 = self.clamp_cell((thi.z - self.origin.z) / self.h, 2);
            for z in z0..=z1 {
                for y in y0..=y1 {
                    let row = (z * self.dims[1] + y) * self.dims[0];
                    for x in x0..=x1 {
                        let idx = row + x;
                        self.items[fill[idx] as usize] = ti as u32;
                        fill[idx] += 1;
                    }
                }
            }
        }
    }

    pub(crate) fn set_zones(&mut self, zone: Vec<u8>) {
        self.zone = zone;
    }

    /// The vertex is sewn or welded to another: its seam owns it.
    #[inline]
    pub(crate) fn on_seam(&self, v: usize) -> bool {
        self.partner_start[v + 1] > self.partner_start[v]
    }

    #[inline]
    pub(crate) fn in_band(&self, v: usize) -> bool {
        self.band[v]
    }

    #[inline]
    fn partners(&self, v: usize) -> &[u32] {
        &self.partner[self.partner_start[v] as usize..self.partner_start[v + 1] as usize]
    }

    #[inline]
    fn mesh_adjacent(&self, a: usize, b: usize) -> bool {
        a == b || self.nbr[self.nbr_start[a] as usize..self.nbr_start[a + 1] as usize].binary_search(&(b as u32)).is_ok()
    }

    #[inline]
    fn rest_dist(&self, a: usize, b: usize) -> f32 {
        let (p, q) = (self.rest[a], self.rest[b]);
        ((p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2)).sqrt()
    }

    /// True when `v` and `c` touch by construction and never collide: the same vertex, mesh
    /// neighbours, closer than REST_NEAR_M in the flat pattern (on one panel, or across a seam
    /// through the nearest sewn vertex). Pattern distance, unlike mesh rings, does not depend on
    /// how fine the mesh is, and cloth folded onto itself stays far apart in the pattern.
    pub(crate) fn topo_near(&self, v: usize, c: usize) -> bool {
        if self.mesh_adjacent(v, c) {
            return true;
        }
        if self.vert_panel[v] == self.vert_panel[c] {
            return self.rest_dist(v, c) < REST_NEAR_M;
        }
        for (a, b) in [(v, c), (c, v)] {
            let da = self.seam_dist[a];
            if da >= REST_NEAR_M {
                continue;
            }
            let s = self.seam_src[a] as usize;
            for &p in self.partners(s) {
                let p = p as usize;
                if self.vert_panel[p] == self.vert_panel[b] && da + self.rest_dist(p, b) < REST_NEAR_M {
                    return true;
                }
            }
        }
        for &p in self.partners(v) {
            if self.mesh_adjacent(p as usize, c) {
                return true;
            }
            for &q in self.partners(c) {
                if self.mesh_adjacent(p as usize, q as usize) {
                    return true;
                }
            }
        }
        self.partners(c).iter().any(|&q| self.mesh_adjacent(v, q as usize))
    }

    /// Detects vertex-vs-triangle self-contacts within `thickness` (m).
    pub fn detect(
        &self,
        pos: &[Vec3],
        tris: &[[usize; 3]],
        tri_layer: &[u8],
        thickness: f32,
        same_garment_only: bool,
        untangle: Option<&Untangle>,
        vert_normals: &[Vec3],
        unfolded: &[bool],
        out: &mut Vec<SelfContact>,
    ) {
        out.clear();
        if tris.is_empty() || self.items.is_empty() {
            return;
        }
        let thick_sq = thickness * thickness;
        let mut stamp = vec![0u32; tris.len()];

        for (v, &p) in pos.iter().enumerate() {
            let cx = self.clamp_cell((p.x - self.origin.x) / self.h, 0);
            let cy = self.clamp_cell((p.y - self.origin.y) / self.h, 1);
            let cz = self.clamp_cell((p.z - self.origin.z) / self.h, 2);
            let cell = (cz * self.dims[1] + cy) * self.dims[0] + cx;
            let a = self.cell_start[cell] as usize;
            let b = self.cell_start[cell + 1] as usize;
            if a >= b {
                continue;
            }
            let mark = v as u32 + 1;
            let v_panel = self.vert_panel.get(v).copied().unwrap_or(0);

            for &ti in &self.items[a..b] {
                if stamp[ti as usize] == mark {
                    continue;
                }
                stamp[ti as usize] = mark;

                let (tlo, thi) = self.tri_lo_hi[ti as usize];
                if p.x < tlo.x
                    || p.x > thi.x
                    || p.y < tlo.y
                    || p.y > thi.y
                    || p.z < tlo.z
                    || p.z > thi.z
                {
                    continue;
                }
                let tri = tris[ti as usize];
                let v_layer = self.vert_layer.get(v).copied().unwrap_or(1);
                let t_layer = tri_layer.get(ti as usize).copied().unwrap_or(1);
                let t_panel = self.vert_panel.get(tri[0]).copied().unwrap_or(0);
                if same_garment_only && (v_layer / 4) != (t_layer / 4) {
                    continue;
                }
                if self.topo_near(v, tri[0]) || self.topo_near(v, tri[1]) || self.topo_near(v, tri[2]) {
                    continue;
                }

                let (pa, pb, pc) = (pos[tri[0]], pos[tri[1]], pos[tri[2]]);
                let (closest, bary) = closest_point_on_triangle(p, pa, pb, pc);
                let diff = p.sub(closest);
                let d2 = diff.len_sq();
                if d2 >= thick_sq {
                    continue;
                }

                let dist = d2.sqrt();
                let tri_n = pb.sub(pa).cross(pc.sub(pa)).normalized();
                let (zv, zt) = (self.zone.get(v).copied().unwrap_or(0), self.zone.get(tri[0]).copied().unwrap_or(0));
                if zv != 0 && zt != 0 && zv != zt && v_layer / 4 == t_layer / 4 {
                    // A sleeve facing a torso panel: the zone contacts own this pair.
                    let flat = |i: usize| unfolded.get(i).copied().unwrap_or(false);
                    let facing = flat(v)
                        && tri.iter().all(|&c| flat(c))
                        && vert_normals.get(v).map_or(false, |n| n.dot(tri_n) <= -ZONE_FACING);
                    if facing && !(self.zone_band && self.band[v] && tri.iter().any(|&c| self.band[c])) {
                        continue;
                    }
                }
                if untangle.map_or(false, |u| u.flips(v, ti as usize, t_panel, &tri)) {
                    // On the wrong side of this sheet: push through it, never hold it there.
                    let signed = diff.dot(tri_n);
                    let s = if signed >= 0.0 { 1.0 } else { -1.0 };
                    out.push(SelfContact { vert: v, tri, bary, normal: tri_n.scale(-s), penetration: thickness + signed.abs() });
                    continue;
                }
                let mut normal = if t_panel != v_panel && v_layer != t_layer {
                    // Enforce one-sided layer separation: outer layers stay on +tri_n, inner on -tri_n.
                    if v_layer > t_layer {
                        tri_n
                    } else {
                        tri_n.scale(-1.0)
                    }
                } else if dist > 1e-6 {
                    diff.scale(1.0 / dist)
                } else {
                    tri_n
                };
                if normal.len_sq() < 0.5 {
                    continue;
                }
                if normal.dot(tri_n) < 0.0 && dist < 1e-4 && v_layer == t_layer {
                    normal = tri_n;
                }
                let pen = if t_panel != v_panel && v_layer != t_layer {
                    let signed = p.sub(closest).dot(normal);
                    if signed >= thickness {
                        continue;
                    }
                    thickness - signed
                } else {
                    thickness - dist
                };
                out.push(SelfContact {
                    vert: v,
                    tri,
                    bary,
                    normal,
                    penetration: pen,
                });
            }
        }
    }
}

/// Edge-edge overlap left alone, m.
const EDGE_DEAD_BAND: f32 = 0.0003;
/// Largest push an untangling contact applies per substep, m.
const MAX_FLIP_PUSH: f32 = 0.001;
/// Untangling contacts farther than this from the sheet they cross are dropped, m.
const MAX_FLIP_DIST: f32 = 0.03;
/// A part of a panel cut off by crossings is only treated as being on the wrong side when it
/// holds at most this fraction of the panel (otherwise the cut is ambiguous).
const MAX_REGION_FRACTION: f32 = 0.4;
/// Least `-cos` between a vertex normal and a triangle normal for the two to face each other.
pub(crate) const ZONE_FACING: f32 = 0.3;
/// Largest fraction of a panel's interior vertices on cut edges for its regions to be trusted.
const MAX_CUT_FRACTION: f32 = 0.25;
/// Width of the seam band, pattern distance, m (see [`Untangle`]).
const SEAM_BAND_M: f32 = 0.035;
/// Points closer than this in the flat pattern never collide, m.
const REST_NEAR_M: f32 = 0.010;

/// A vertex on the wrong side of another sheet, pushed back through triangle `tri`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FlipContact {
    pub vert: usize,
    pub tri: [usize; 3],
    /// Side of the triangle (sign along its normal) the vertex was on when found: wrong.
    pub wrong_side: f32,
}

/// Global intersection analysis (after Baraff, Witkin and Kass, "Untangling Cloth", 2003).
///
/// Mesh edges that pierce another triangle are cut. Within each panel, the vertices are split
/// into the parts the uncut edges still connect: the largest part is right, and every smaller
/// part closed off by crossings went through the sheet it crosses. Its vertices are pushed back
/// through that sheet (instead of being held on the wrong side by ordinary contacts), so each
/// intersection contour shrinks frame after frame until it vanishes.
#[derive(Default)]
pub(crate) struct Untangle {
    /// Per vertex: region index, or `u32::MAX` when the vertex is on the right side.
    pub region: Vec<u32>,
    /// Per region: the triangles its cut edges pierce (sorted).
    pub region_tris: Vec<Vec<u32>>,
    /// Per region: the regions of the other sheet across the same crossing.
    pub region_links: Vec<Vec<u32>>,
    /// Cut-edge endpoints inside a region, with the triangle their edge pierces.
    pub flips: Vec<FlipContact>,
    /// Mesh edges that pierce another triangle this frame.
    pub cut_edges: usize,
    /// Those edges `(a, b)`, `a < b`, sorted.
    pub cut_set: Vec<(u32, u32)>,
    /// Vertices near a seam, where crossings cannot be told from the seam itself. They act as
    /// walls: a crossing that runs into a seam closes off the flap between it and the seam.
    band: Vec<bool>,
    parent: Vec<u32>,
}

impl Untangle {
    /// True when vertex `v` must be pushed through (not kept off) triangle `ti`: the vertex is
    /// in a region and the triangle belongs to the same crossing (pierced by the region's cut
    /// edges, or in the region of the other sheet).
    #[inline]
    pub fn flips(&self, v: usize, ti: usize, _tri_panel: u16, tri: &[usize; 3]) -> bool {
        let Some(&r) = self.region.get(v) else { return false };
        if r == u32::MAX || tri.iter().any(|&c| self.region[c] == r) {
            return false;
        }
        let r = r as usize;
        self.region_tris[r].binary_search(&(ti as u32)).is_ok()
            || tri.iter().any(|&c| {
                let rc = self.region[c];
                rc != u32::MAX && self.region_links[r].contains(&rc)
            })
    }

    pub fn clear(&mut self) {
        self.region.iter_mut().for_each(|r| *r = u32::MAX);
        self.region_tris.clear();
        self.region_links.clear();
        self.flips.clear();
        self.cut_edges = 0;
        self.cut_set.clear();
    }

    /// The edge pierces another triangle (its contacts are the untangling's business).
    #[inline]
    pub fn is_cut(&self, a: usize, b: usize) -> bool {
        self.cut_set.binary_search(&(a.min(b) as u32, a.max(b) as u32)).is_ok()
    }

}

fn uf_find(parent: &mut [u32], mut x: u32) -> u32 {
    while parent[x as usize] != x {
        let p = parent[parent[x as usize] as usize];
        parent[x as usize] = p;
        x = p;
    }
    x
}

impl ClothSpatialHash {
    pub(crate) fn vert_panel(&self) -> &[u16] {
        &self.vert_panel
    }

    /// Runs the global intersection analysis at `pos`. Rebuilds the grid.
    pub fn untangle(&mut self, pos: &[Vec3], tris: &[[usize; 3]], out: &mut Untangle) {
        let n = pos.len();
        out.region.resize(n, u32::MAX);
        out.clear();
        if tris.is_empty() {
            return;
        }
        self.rebuild(pos, tris, 0.0005);
        // 1. Cut edges: an edge of one triangle piercing another, non-adjacent, triangle.
        let mut cuts: Vec<((u32, u32), u32)> = Vec::new();
        let mut cand: Vec<u32> = Vec::with_capacity(64);
        for (ta, &a) in tris.iter().enumerate() {
            let (lo, hi) = self.tri_lo_hi[ta];
            let x0 = self.clamp_cell((lo.x - self.origin.x) / self.h, 0);
            let x1 = self.clamp_cell((hi.x - self.origin.x) / self.h, 0);
            let y0 = self.clamp_cell((lo.y - self.origin.y) / self.h, 1);
            let y1 = self.clamp_cell((hi.y - self.origin.y) / self.h, 1);
            let z0 = self.clamp_cell((lo.z - self.origin.z) / self.h, 2);
            let z1 = self.clamp_cell((hi.z - self.origin.z) / self.h, 2);
            cand.clear();
            for z in z0..=z1 {
                for y in y0..=y1 {
                    let row = (z * self.dims[1] + y) * self.dims[0];
                    for x in x0..=x1 {
                        let c = row + x;
                        for &tb in &self.items[self.cell_start[c] as usize..self.cell_start[c + 1] as usize] {
                            if tb as usize > ta {
                                cand.push(tb);
                            }
                        }
                    }
                }
            }
            cand.sort_unstable();
            cand.dedup();
            let pa = [pos[a[0]], pos[a[1]], pos[a[2]]];
            for &tb in &cand {
                let (blo, bhi) = self.tri_lo_hi[tb as usize];
                if blo.x > hi.x || bhi.x < lo.x || blo.y > hi.y || bhi.y < lo.y || blo.z > hi.z || bhi.z < lo.z {
                    continue;
                }
                let b = tris[tb as usize];
                // Crossings between garments are the layer contacts' business.
                if self.vert_layer[a[0]] / 4 != self.vert_layer[b[0]] / 4 {
                    continue;
                }
                if a.iter().any(|u| b.contains(u)) {
                    continue;
                }
                // Intersection first (cheap, rarely true), the seam-neighbour test only then.
                let pb = [pos[b[0]], pos[b[1]], pos[b[2]]];
                let mut hits: [Option<((u32, u32), u32)>; 6] = [None; 6];
                let mut nh = 0;
                for k in 0..3 {
                    let (u, w) = (a[k], a[(k + 1) % 3]);
                    if crate::diagnostics::segment_triangle(pos[u], pos[w], pb[0], pb[1], pb[2]).is_some() {
                        hits[nh] = Some(((u.min(w) as u32, u.max(w) as u32), tb));
                        nh += 1;
                    }
                    let (u, w) = (b[k], b[(k + 1) % 3]);
                    if crate::diagnostics::segment_triangle(pos[u], pos[w], pa[0], pa[1], pa[2]).is_some() {
                        hits[nh] = Some(((u.min(w) as u32, u.max(w) as u32), ta as u32));
                        nh += 1;
                    }
                }
                if nh == 0 || a.iter().any(|&u| b.iter().any(|&w| self.topo_near(u, w))) {
                    continue;
                }
                cuts.extend(hits[..nh].iter().flatten().copied());
            }
        }
        out.cut_edges = cuts.len();
        if cuts.is_empty() {
            return;
        }
        let mut cut_set: Vec<(u32, u32)> = cuts.iter().map(|c| c.0).collect();
        cut_set.sort_unstable();
        cut_set.dedup();
        out.cut_set.clone_from(&cut_set);
        out.band.clone_from(&self.band);
        // 3. Parts of each panel's interior still connected by uncut edges.
        out.parent.clear();
        out.parent.extend(0..n as u32);
        for v in 0..n {
            if out.band[v] {
                continue;
            }
            for &w in &self.nbr[self.nbr_start[v] as usize..self.nbr_start[v + 1] as usize] {
                if (w as usize) <= v || out.band[w as usize] || cut_set.binary_search(&(v as u32, w)).is_ok() {
                    continue;
                }
                let (ra, rb) = (uf_find(&mut out.parent, v as u32), uf_find(&mut out.parent, w));
                if ra != rb {
                    out.parent[ra.max(rb) as usize] = ra.min(rb);
                }
            }
        }
        let npanel = self.vert_panel.iter().copied().max().map_or(0, |m| m as usize + 1);
        let mut size = vec![0u32; n];
        let mut has_cut = vec![false; n];
        let mut panel_size = vec![0u32; npanel];
        for v in 0..n {
            if out.band[v] {
                continue;
            }
            let r = uf_find(&mut out.parent, v as u32);
            size[r as usize] += 1;
            panel_size[self.vert_panel[v] as usize] += 1;
        }
        for &((u, w), _) in &cuts {
            for e in [u, w] {
                if !out.band[e as usize] {
                    has_cut[out.parent[e as usize] as usize] = true;
                }
            }
        }
        let mut main = vec![(0u32, u32::MAX); npanel];
        for v in 0..n {
            if !out.band[v] && out.parent[v] == v as u32 {
                let p = self.vert_panel[v] as usize;
                if size[v] > main[p].0 {
                    main[p] = (size[v], v as u32);
                }
            }
        }
        // A panel cut up by crossings all over is too tangled for the analysis to tell sides
        // apart: its regions would be fragments, and pushing them would only add to the tangle.
        let mut panel_cut_verts = vec![0u32; npanel];
        {
            let mut touched = vec![false; n];
            for &((u, w), _) in &cuts {
                for e in [u as usize, w as usize] {
                    if !out.band[e] && !touched[e] {
                        touched[e] = true;
                        panel_cut_verts[self.vert_panel[e] as usize] += 1;
                    }
                }
            }
        }
        // 4. Regions: the smaller parts that a crossing closed off.
        let mut region_of_root: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
        for v in 0..n {
            if out.band[v] {
                continue;
            }
            let r = out.parent[v];
            let p = self.vert_panel[v] as usize;
            if panel_cut_verts[p] as f32 > MAX_CUT_FRACTION * panel_size[p] as f32 {
                continue;
            }
            if r == main[p].1 || !has_cut[r as usize] || size[r as usize] as f32 > MAX_REGION_FRACTION * panel_size[p] as f32 {
                continue;
            }
            let next = region_of_root.len() as u32;
            out.region[v] = *region_of_root.entry(r).or_insert(next);
        }
        let nreg = region_of_root.len();
        out.region_tris.resize(nreg, Vec::new());
        out.region_links.resize(nreg, Vec::new());
        for &((u, w), t) in &cuts {
            let tri = tris[t as usize];
            for e in [u as usize, w as usize] {
                let r = out.region[e];
                if r == u32::MAX || tri.iter().any(|&c| out.region[c] == r) {
                    continue;
                }
                out.region_tris[r as usize].push(t);
                for &c in &tri {
                    let rc = out.region[c];
                    if rc != u32::MAX && !out.region_links[r as usize].contains(&rc) {
                        out.region_links[r as usize].push(rc);
                        out.region_links[rc as usize].push(r);
                    }
                }
                let (q, _) = closest_point_on_triangle(pos[e], pos[tri[0]], pos[tri[1]], pos[tri[2]]);
                let nrm = pos[tri[1]].sub(pos[tri[0]]).cross(pos[tri[2]].sub(pos[tri[0]])).normalized();
                let sd = pos[e].sub(q).dot(nrm);
                out.flips.push(FlipContact { vert: e, tri, wrong_side: if sd >= 0.0 { 1.0 } else { -1.0 } });
            }
        }
        // One push per vertex: through the nearest of the triangles its cut edges pierce.
        let dist = |f: &FlipContact| {
            let (q, _) = closest_point_on_triangle(pos[f.vert], pos[f.tri[0]], pos[f.tri[1]], pos[f.tri[2]]);
            pos[f.vert].sub(q).len_sq()
        };
        out.flips.sort_by(|a, b| a.vert.cmp(&b.vert).then(dist(a).total_cmp(&dist(b))));
        out.flips.dedup_by_key(|f| f.vert);
        for rt in &mut out.region_tris {
            rt.sort_unstable();
            rt.dedup();
        }
        for rl in &mut out.region_links {
            rl.sort_unstable();
            rl.dedup();
        }
    }
}

/// Pushes every untangling contact's vertex through its triangle to `thickness` on the right
/// side, mass weighted. Where the two belong to different garment layers only the outer one
/// moves, so an inner garment drapes as it would alone.
pub(crate) fn resolve_flips(
    pos: &mut [Vec3],
    prev: &mut [Vec3],
    inv_mass: &[f32],
    hash: &ClothSpatialHash,
    vert_layer: &[u8],
    flips: &[FlipContact],
    thickness: f32,
) {
    for f in flips {
        let [i0, i1, i2] = f.tri;
        let (a, b, c) = (pos[i0], pos[i1], pos[i2]);
        let nraw = b.sub(a).cross(c.sub(a));
        if nraw.len_sq() < 1e-14 {
            continue;
        }
        let n = nraw.normalized();
        let (q, bary) = closest_point_on_triangle(pos[f.vert], a, b, c);
        let d = pos[f.vert].sub(q);
        if d.len() > MAX_FLIP_DIST {
            continue;
        }
        let sd = d.dot(n) * f.wrong_side;
        if sd <= -thickness {
            continue;
        }
        let push = (sd + thickness).min(MAX_FLIP_PUSH);
        let dir = n.scale(-f.wrong_side);
        let (lv, lt) = (vert_layer[f.vert], vert_layer[i0]);
        // Seam vertices are left to their seams.
        let free = |i: usize| if hash.on_seam(i) { 0.0 } else { inv_mass[i] };
        let wv = if lv >= lt { free(f.vert) } else { 0.0 };
        let wt = if lt >= lv { [free(i0) * bary[0], free(i1) * bary[1], free(i2) * bary[2]] } else { [0.0; 3] };
        let wsum = wv + wt[0] * bary[0] + wt[1] * bary[1] + wt[2] * bary[2];
        if wsum <= 1e-12 {
            continue;
        }
        let wmax = wv.max(wt[0]).max(wt[1]).max(wt[2]);
        let corr = dir.scale((push / wsum).min(1.5 * push / wmax.max(1e-12)));
        let dv = corr.scale(wv);
        pos[f.vert] = pos[f.vert].add(dv);
        prev[f.vert] = prev[f.vert].add(dv);
        for (k, &i) in [i0, i1, i2].iter().enumerate() {
            let dk = corr.scale(wt[k]);
            pos[i] = pos[i].sub(dk);
            prev[i] = prev[i].sub(dk);
        }
    }
}

/// Two mesh edges closer than the cloth thickness: `p = (1 - s) a + s b`, `q = (1 - t) c + t d`.
#[derive(Debug, Clone, Copy)]
pub(crate) struct EdgeContact {
    pub e: [usize; 4],
    pub s: f32,
    pub t: f32,
    /// From the second edge towards the first.
    pub normal: Vec3,
}

/// Closest points between segments `p0 p1` and `q0 q1`: their parameters `(s, t)`.
pub(crate) fn segment_segment(p0: Vec3, p1: Vec3, q0: Vec3, q1: Vec3) -> (f32, f32) {
    let d1 = p1.sub(p0);
    let d2 = q1.sub(q0);
    let r = p0.sub(q0);
    let a = d1.dot(d1);
    let e = d2.dot(d2);
    let f = d2.dot(r);
    if a <= 1e-14 && e <= 1e-14 {
        return (0.0, 0.0);
    }
    if a <= 1e-14 {
        return (0.0, (f / e).clamp(0.0, 1.0));
    }
    let c = d1.dot(r);
    if e <= 1e-14 {
        return ((-c / a).clamp(0.0, 1.0), 0.0);
    }
    let b = d1.dot(d2);
    let denom = a * e - b * b;
    let mut s = if denom > 1e-14 { ((b * f - c * e) / denom).clamp(0.0, 1.0) } else { 0.0 };
    let mut t = (b * s + f) / e;
    if t < 0.0 {
        t = 0.0;
        s = (-c / a).clamp(0.0, 1.0);
    } else if t > 1.0 {
        t = 1.0;
        s = ((b - c) / a).clamp(0.0, 1.0);
    }
    (s, t)
}

impl ClothSpatialHash {
    /// Detects edge-edge proximities within `thickness`: two sheets crossing edge through edge
    /// can have every vertex far from the other sheet, out of reach of the vertex contacts.
    pub fn detect_edges(
        &self,
        pos: &[Vec3],
        tris: &[[usize; 3]],
        tri_layer: &[u8],
        thickness: f32,
        untangle: Option<&Untangle>,
        unfolded: &[bool],
        skip: &[bool],
        out: &mut Vec<EdgeContact>,
    ) {
        out.clear();
        if tris.is_empty() || self.items.is_empty() {
            return;
        }
        let in_region = |v: usize| untangle.map_or(false, |u| u.region.get(v).map_or(false, |&r| r != u32::MAX));
        let cut = |a: usize, b: usize| untangle.map_or(false, |u| u.is_cut(a, b));
        let skipped = |v: usize| skip.get(v).copied().unwrap_or(false);
        // Triangle stamps: `stamp[t] == ei + 1` once edge `ei` has looked at triangle `t`.
        let mut stamp = vec![0u32; tris.len()];
        let thick_sq = thickness * thickness;
        for (ei, e1) in self.edges.iter().enumerate() {
            let (a, b) = (e1[0] as usize, e1[1] as usize);
            if in_region(a) || in_region(b) || cut(a, b) || skipped(a) || skipped(b) {
                continue;
            }
            let (pa, pb) = (pos[a], pos[b]);
            let lo = Vec3::new(pa.x.min(pb.x), pa.y.min(pb.y), pa.z.min(pb.z));
            let hi = Vec3::new(pa.x.max(pb.x), pa.y.max(pb.y), pa.z.max(pb.z));
            let (elo, ehi) = (lo.sub(Vec3::new(thickness, thickness, thickness)), hi.add(Vec3::new(thickness, thickness, thickness)));
            let x0 = self.clamp_cell((lo.x - self.origin.x) / self.h, 0);
            let x1 = self.clamp_cell((hi.x - self.origin.x) / self.h, 0);
            let y0 = self.clamp_cell((lo.y - self.origin.y) / self.h, 1);
            let y1 = self.clamp_cell((hi.y - self.origin.y) / self.h, 1);
            let z0 = self.clamp_cell((lo.z - self.origin.z) / self.h, 2);
            let z1 = self.clamp_cell((hi.z - self.origin.z) / self.h, 2);
            let mark = ei as u32 + 1;
            let la = self.vert_layer[a] / 4;
            let za = self.zone.get(a).copied().unwrap_or(0);
            for z in z0..=z1 {
                for y in y0..=y1 {
                    let row = (z * self.dims[1] + y) * self.dims[0];
                    for x in x0..=x1 {
                        let cell = row + x;
                        for &ti in &self.items[self.cell_start[cell] as usize..self.cell_start[cell + 1] as usize] {
                            let (tlo, thi) = self.tri_lo_hi[ti as usize];
                            if tlo.x > hi.x || thi.x < lo.x || tlo.y > hi.y || thi.y < lo.y || tlo.z > hi.z || thi.z < lo.z {
                                continue;
                            }
                            if stamp[ti as usize] == mark {
                                continue;
                            }
                            stamp[ti as usize] = mark;
                            let t = tris[ti as usize];
                            if tri_layer.get(ti as usize).map_or(0, |l| l / 4) != la {
                                continue;
                            }
                            let zt = self.zone.get(t[0]).copied().unwrap_or(0);
                            let flat = |i: usize| unfolded.get(i).copied().unwrap_or(false);
                            if za != 0 && zt != 0 && za != zt && flat(a) && flat(b) && t.iter().all(|&c| flat(c)) {
                                continue;
                            }
                            for &e2 in &self.tri_edges[ti as usize] {
                                if e2 == u32::MAX || e2 as usize <= ei || self.edge_owner[e2 as usize] != ti {
                                    continue;
                                }
                                let [c, d] = self.edges[e2 as usize];
                                let (c, d) = (c as usize, d as usize);
                                let (pc, pd) = (pos[c], pos[d]);
                                if pc.x.max(pd.x) < elo.x || pc.x.min(pd.x) > ehi.x
                                    || pc.y.max(pd.y) < elo.y || pc.y.min(pd.y) > ehi.y
                                    || pc.z.max(pd.z) < elo.z || pc.z.min(pd.z) > ehi.z
                                {
                                    continue;
                                }
                                if in_region(c) || in_region(d) || cut(c, d) || skipped(c) || skipped(d) {
                                    continue;
                                }
                                let (s, tt) = segment_segment(pa, pb, pc, pd);
                                let p = pa.add(pb.sub(pa).scale(s));
                                let q = pc.add(pd.sub(pc).scale(tt));
                                let diff = p.sub(q);
                                let d2 = diff.len_sq();
                                if d2 >= thick_sq || d2 < 1e-12 {
                                    continue;
                                }
                                if [(a, c), (a, d), (b, c), (b, d)].iter().any(|&(u, w)| self.topo_near(u, w)) {
                                    continue;
                                }
                                let dist = d2.sqrt();
                                out.push(EdgeContact {
                                    e: [a, b, c, d],
                                    s,
                                    t: tt,
                                    normal: diff.scale(1.0 / dist),
                                });
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Pushes edge-edge contacts apart, mass weighted, inelastically.
pub(crate) fn resolve_edge_contacts(
    pos: &mut [Vec3],
    prev: &mut [Vec3],
    inv_mass: &[f32],
    contacts: &[EdgeContact],
    thickness: f32,
) {
    for c in contacts {
        let b = [1.0 - c.s, c.s, 1.0 - c.t, c.t];
        // Re-measure: contacts are found every other substep.
        let p = pos[c.e[0]].scale(b[0]).add(pos[c.e[1]].scale(b[1]));
        let q = pos[c.e[2]].scale(b[2]).add(pos[c.e[3]].scale(b[3]));
        let penetration = thickness - p.sub(q).dot(c.normal);
        // A small dead band keeps contacts that flicker on and off from making the cloth jitter.
        if penetration <= EDGE_DEAD_BAND || penetration > 2.0 * thickness {
            continue;
        }
        let w = [
            inv_mass[c.e[0]] * b[0],
            inv_mass[c.e[1]] * b[1],
            inv_mass[c.e[2]] * b[2],
            inv_mass[c.e[3]] * b[3],
        ];
        let wsum = w[0] * b[0] + w[1] * b[1] + w[2] * b[2] + w[3] * b[3];
        if wsum <= 1e-12 {
            continue;
        }
        let push = ((penetration - EDGE_DEAD_BAND) * 0.4).min(MAX_SELF_PUSH);
        let wmax = w[0].max(w[1]).max(w[2]).max(w[3]);
        let lambda = (push / wsum).min(1.5 * push / wmax.max(1e-12));
        for k in 0..4 {
            let sign = if k < 2 { 1.0 } else { -1.0 };
            let dk = c.normal.scale(sign * w[k] * lambda);
            pos[c.e[k]] = pos[c.e[k]].add(dk);
            prev[c.e[k]] = prev[c.e[k]].add(dk);
        }
    }
}

/// Resolves detected cloth-to-cloth self-contacts with mass-weighted positional pushes and
/// velocity-level Coulomb friction.
pub(crate) fn resolve_self_contacts(
    pos: &mut [Vec3],
    prev: &mut [Vec3],
    inv_mass: &[f32],
    contacts: &[SelfContact],
    friction: f32,
) {
    for c in contacts {
        let [i0, i1, i2] = c.tri;
        let wv = inv_mass[c.vert];
        let w0 = inv_mass[i0] * c.bary[0];
        let w1 = inv_mass[i1] * c.bary[1];
        let w2 = inv_mass[i2] * c.bary[2];
        let wsum = wv + c.bary[0] * w0 + c.bary[1] * w1 + c.bary[2] * w2;
        if wsum <= 1e-12 {
            continue;
        }
        let push = (c.penetration * 0.65).min(MAX_SELF_PUSH);
        let corr = c.normal.scale(push / wsum);
        let dv = corr.scale(wv);
        let d0 = corr.scale(w0);
        let d1 = corr.scale(w1);
        let d2 = corr.scale(w2);
        pos[c.vert] = pos[c.vert].add(dv);
        pos[i0] = pos[i0].sub(d0);
        pos[i1] = pos[i1].sub(d1);
        pos[i2] = pos[i2].sub(d2);
        // Inelastic resolution: shift `prev` with `pos` so resolving overlap never injects bounce velocity.
        prev[c.vert] = prev[c.vert].add(dv);
        prev[i0] = prev[i0].sub(d0);
        prev[i1] = prev[i1].sub(d1);
        prev[i2] = prev[i2].sub(d2);

        if friction > 0.0 {
            let v_vert = pos[c.vert].sub(prev[c.vert]);
            let v_tri = pos[i0]
                .sub(prev[i0])
                .scale(c.bary[0])
                .add(pos[i1].sub(prev[i1]).scale(c.bary[1]))
                .add(pos[i2].sub(prev[i2]).scale(c.bary[2]));
            let v_rel = v_vert.sub(v_tri);
            let vn = v_rel.dot(c.normal);
            let vt = v_rel.sub(c.normal.scale(vn));
            let lt = vt.len();
            if lt > 1e-7 {
                let damp = (friction * push / lt).min(0.6);
                prev[c.vert] = prev[c.vert].add(vt.scale(damp * (wv / wsum)));
            }
        }
    }
}

/// Exact Voronoi-region closest point on triangle `(a, b, c)` to `p`, returning `(point, bary)`.
pub(crate) fn closest_point_on_triangle(p: Vec3, a: Vec3, b: Vec3, c: Vec3) -> (Vec3, [f32; 3]) {
    let ab = b.sub(a);
    let ac = c.sub(a);
    let ap = p.sub(a);

    let d1 = ab.dot(ap);
    let d2 = ac.dot(ap);
    if d1 <= 0.0 && d2 <= 0.0 {
        return (a, [1.0, 0.0, 0.0]);
    }

    let bp = p.sub(b);
    let d3 = ab.dot(bp);
    let d4 = ac.dot(bp);
    if d3 >= 0.0 && d4 <= d3 {
        return (b, [0.0, 1.0, 0.0]);
    }

    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        let v = d1 / (d1 - d3).max(1e-12);
        return (a.add(ab.scale(v)), [1.0 - v, v, 0.0]);
    }

    let cp = p.sub(c);
    let d5 = ab.dot(cp);
    let d6 = ac.dot(cp);
    if d6 >= 0.0 && d5 <= d6 {
        return (c, [0.0, 0.0, 1.0]);
    }

    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        let w = d2 / (d2 - d6).max(1e-12);
        return (a.add(ac.scale(w)), [1.0 - w, 0.0, w]);
    }

    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && (d4 - d3) >= 0.0 && (d5 - d6) >= 0.0 {
        let w = (d4 - d3) / ((d4 - d3) + (d5 - d6)).max(1e-12);
        return (b.add(c.sub(b).scale(w)), [0.0, 1.0 - w, w]);
    }

    let denom = 1.0 / (va + vb + vc).max(1e-12);
    let v = vb * denom;
    let w = vc * denom;
    let u = 1.0 - v - w;
    (a.add(ab.scale(v)).add(ac.scale(w)), [u, v, w])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_self_collision_separates_overlapping_sheets() {
        // Sheet 0 (panel 0) at z = 0.0005, Sheet 1 (panel 1) at z = 0.0 (within thickness 0.004 m)
        let mut pos = vec![
            Vec3::new(0.0, 0.0, 0.0005),
            Vec3::new(0.05, 0.0, 0.0005),
            Vec3::new(0.025, 0.05, 0.0005),
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(0.05, 0.0, 0.0),
            Vec3::new(0.025, 0.05, 0.0),
        ];
        let mut prev = pos.clone();
        let inv_mass = vec![1.0; 6];
        let tris = vec![[0, 1, 2], [3, 4, 5]];
        let tri_layer = vec![1, 1];
        let mut hash = ClothSpatialHash::new(vec![0, 0, 0, 1, 1, 1], vec![1, 1, 1, 1, 1, 1], &[], &[], &tris, &[]);
        let mut contacts = Vec::new();
        let thickness = 0.004_f32;
        for _ in 0..8 {
            hash.rebuild(&pos, &tris, thickness + 0.002);
            hash.detect(&pos, &tris, &tri_layer, thickness, false, None, &[], &[], &mut contacts);
            resolve_self_contacts(&mut pos, &mut prev, &inv_mass, &contacts, 0.2);
        }
        let dz = (pos[0].z - pos[3].z).abs();
        assert!(
            dz >= thickness - 0.0005,
            "Expected overlapping sheets to separate to >= {thickness} m, got {dz:.5} m"
        );
    }

    /// A square grid sheet of `k x k` cells of size `h` at height `z`, as (positions, triangles).
    fn sheet(k: usize, h: f32, origin: Vec3, base: usize) -> (Vec<Vec3>, Vec<[usize; 3]>) {
        let mut p = Vec::new();
        let mut t = Vec::new();
        for j in 0..=k {
            for i in 0..=k {
                p.push(origin.add(Vec3::new(i as f32 * h, j as f32 * h, 0.0)));
            }
        }
        let id = |i: usize, j: usize| base + j * (k + 1) + i;
        for j in 0..k {
            for i in 0..k {
                t.push([id(i, j), id(i + 1, j), id(i + 1, j + 1)]);
                t.push([id(i, j), id(i + 1, j + 1), id(i, j + 1)]);
            }
        }
        (p, t)
    }

    #[test]
    fn test_segment_segment_closest_points() {
        let (s, t) = segment_segment(
            Vec3::new(-1.0, 0.0, 0.0),
            Vec3::new(1.0, 0.0, 0.0),
            Vec3::new(0.0, -1.0, 0.5),
            Vec3::new(0.0, 1.0, 0.5),
        );
        assert!((s - 0.5).abs() < 1e-6 && (t - 0.5).abs() < 1e-6);
        // Parallel segments: any pair of closest points, at the right distance.
        let (p0, p1, q0, q1) = (Vec3::new(0.0, 0.0, 0.0), Vec3::new(1.0, 0.0, 0.0), Vec3::new(0.5, 0.2, 0.0), Vec3::new(1.5, 0.2, 0.0));
        let (s, t) = segment_segment(p0, p1, q0, q1);
        let d = p0.add(p1.sub(p0).scale(s)).sub(q0.add(q1.sub(q0).scale(t))).len();
        assert!((d - 0.2).abs() < 1e-6, "parallel distance {d}");
        // Disjoint: end to end.
        let (s, t) = segment_segment(p0, p1, Vec3::new(2.0, 0.0, 0.0), Vec3::new(3.0, 0.0, 0.0));
        assert!((s - 1.0).abs() < 1e-6 && t.abs() < 1e-6);
    }

    #[test]
    fn test_sewn_neighbours_never_collide() {
        // Two strips sewn edge to edge (vertex 1 of A to vertex 0 of B).
        let tris = vec![[0, 1, 2], [3, 4, 5]];
        let sew = vec![BarySew { a: 1, b0: 3, b1: 3, w: 0.0 }];
        let hash = ClothSpatialHash::new(vec![0, 0, 0, 1, 1, 1], vec![1; 6], &sew, &[], &tris, &[]);
        assert!(hash.topo_near(0, 1), "mesh neighbours");
        assert!(hash.topo_near(1, 3), "sewn partners");
        assert!(hash.topo_near(0, 3), "neighbour of a partner");
        assert!(hash.topo_near(1, 4), "partner's neighbour");
        assert!(!hash.topo_near(0, 5) || hash.topo_near(1, 5), "only one seam link away");
    }

    #[test]
    fn test_edge_contacts_separate_sheets_crossing_edge_through_edge() {
        // Two single triangles whose edges cross 1 mm apart while every vertex is far (> 10 mm)
        // from the other triangle: invisible to vertex contacts.
        let mut pos = vec![
            Vec3::new(-0.02, 0.0, 0.0005),
            Vec3::new(0.02, 0.0, 0.0005),
            Vec3::new(0.03, -0.03, 0.0005),
            Vec3::new(0.0, -0.02, -0.0005),
            Vec3::new(0.0, 0.02, -0.0005),
            Vec3::new(0.03, 0.0, 0.03),
        ];
        let mut prev = pos.clone();
        let inv = vec![1.0; 6];
        let tris = vec![[0, 1, 2], [3, 4, 5]];
        let tri_layer = vec![1, 1];
        let mut hash = ClothSpatialHash::new(vec![0, 0, 0, 1, 1, 1], vec![1; 6], &[], &[], &tris, &[]);
        let thickness = 0.003;
        let mut vc = Vec::new();
        hash.rebuild(&pos, &tris, thickness + 0.002);
        hash.detect(&pos, &tris, &tri_layer, thickness, false, None, &[], &[], &mut vc);
        assert!(vc.is_empty(), "vertex contacts should miss this, got {}", vc.len());
        let mut ec = Vec::new();
        for _ in 0..40 {
            hash.rebuild(&pos, &tris, thickness + 0.002);
            hash.detect_edges(&pos, &tris, &tri_layer, thickness, None, &[], &[], &mut ec);
            resolve_edge_contacts(&mut pos, &mut prev, &inv, &ec, thickness);
        }
        let (s, t) = segment_segment(pos[0], pos[1], pos[3], pos[4]);
        let d = pos[0].add(pos[1].sub(pos[0]).scale(s)).sub(pos[3].add(pos[4].sub(pos[3]).scale(t))).len();
        assert!(d >= thickness - EDGE_DEAD_BAND - 1e-4, "edges still {:.2} mm apart", d * 1000.0);
        assert!(pos[0].z > pos[3].z, "each edge keeps its side");
    }

    #[test]
    fn test_untangle_pushes_a_patch_back_through_the_sheet_it_crossed() {
        // Sheet A (flat, z = 0) and sheet B 5 mm above it, with B's middle vertex pushed 8 mm
        // down through A: B's tip is a region on the wrong side of A.
        let (mut pos, mut tris) = sheet(6, 0.02, Vec3::new(0.0, 0.0, 0.0), 0);
        let (pb, tb) = sheet(6, 0.02, Vec3::new(0.005, 0.005, 0.005), pos.len());
        let b0 = pos.len();
        pos.extend(pb);
        tris.extend(tb);
        let tip = b0 + 3 * 7 + 3;
        pos[tip].z = -0.008;
        let n = pos.len();
        let panel: Vec<u16> = (0..n).map(|i| if i < b0 { 0 } else { 1 }).collect();
        let mut hash = ClothSpatialHash::new(panel, vec![1; n], &[], &[], &tris, &[]);
        let mut u = Untangle::default();
        hash.untangle(&pos, &tris, &mut u);
        assert!(u.cut_edges > 0);
        assert_ne!(u.region[tip], u32::MAX, "the tip is found on the wrong side");
        // The patch of A inside the crossing loop is on the wrong side of B too; the rest of
        // both sheets is right.
        let flagged = (0..n).filter(|&v| u.region[v] != u32::MAX).count();
        assert!(flagged <= 4, "only the crossing patches are flagged ({flagged})");
        let mut prev = pos.clone();
        let inv = vec![1.0; n];
        let layer = vec![1u8; n];
        for _ in 0..40 {
            hash.untangle(&pos, &tris, &mut u);
            resolve_flips(&mut pos, &mut prev, &inv, &hash, &layer, &u.flips, 0.003);
        }
        assert!(pos[tip].z > pos[3 * 7 + 3].z, "tip back above the sheet: {:.4} vs {:.4}", pos[tip].z, pos[3 * 7 + 3].z);
        hash.untangle(&pos, &tris, &mut u);
        assert_eq!(u.cut_edges, 0, "no crossing left");
    }

    use proptest::prelude::*;

    proptest! {
        /// The closest points found are never further apart than any sampled pair of points on
        /// the two segments.
        #[test]
        fn prop_segment_segment_is_closest(
            a in prop::array::uniform3(-1.0f32..1.0), b in prop::array::uniform3(-1.0f32..1.0),
            c in prop::array::uniform3(-1.0f32..1.0), d in prop::array::uniform3(-1.0f32..1.0),
        ) {
            let v = |x: [f32; 3]| Vec3::new(x[0], x[1], x[2]);
            let (p0, p1, q0, q1) = (v(a), v(b), v(c), v(d));
            let (s, t) = segment_segment(p0, p1, q0, q1);
            prop_assert!((0.0..=1.0).contains(&s) && (0.0..=1.0).contains(&t));
            let at = |s: f32, t: f32| p0.add(p1.sub(p0).scale(s)).sub(q0.add(q1.sub(q0).scale(t))).len();
            let best = at(s, t);
            for i in 0..=20 {
                for j in 0..=20 {
                    prop_assert!(best <= at(i as f32 / 20.0, j as f32 / 20.0) + 1e-4);
                }
            }
        }

        /// Two wavy sheets that never come within 3 mm of each other have no crossing: the
        /// analysis finds no cut edge and flags nothing.
        #[test]
        fn prop_untangle_has_no_false_crossings(
            amp in 0.0f32..0.004, phase in 0.0f32..6.28, gap in 0.003f32..0.02,
        ) {
            let (mut pos, mut tris) = sheet(6, 0.02, Vec3::new(0.0, 0.0, 0.0), 0);
            let (pb, tb) = sheet(6, 0.02, Vec3::new(0.003, 0.004, 0.0), pos.len());
            let b0 = pos.len();
            pos.extend(pb);
            tris.extend(tb);
            for (i, p) in pos.iter_mut().enumerate() {
                let wave = amp * (p.x * 90.0 + phase).sin() * (p.y * 70.0).cos();
                p.z = wave + if i >= b0 { gap + amp * 2.0 } else { 0.0 };
            }
            let n = pos.len();
            let panel: Vec<u16> = (0..n).map(|i| if i < b0 { 0 } else { 1 }).collect();
            let mut hash = ClothSpatialHash::new(panel, vec![1; n], &[], &[], &tris, &[]);
            let mut u = Untangle::default();
            hash.untangle(&pos, &tris, &mut u);
            prop_assert_eq!(u.cut_edges, 0);
            prop_assert!(u.region.iter().all(|&r| r == u32::MAX));
        }
    }

    #[test]
    fn test_layer_order_keeps_outer_outside_inner() {
        // Outer layer (layer 2) starts 1 mm *behind* inner layer (layer 0), with tri_n = +Z.
        let mut pos = vec![
            Vec3::new(0.025, 0.025, -0.001), // outer vertex behind inner tri
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(0.05, 0.0, 0.0),
            Vec3::new(0.025, 0.05, 0.0),
        ];
        let mut prev = pos.clone();
        let inv_mass = vec![1.0, 0.0, 0.0, 0.0];
        let tris = vec![[1, 2, 3]];
        let tri_layer = vec![0];
        let mut hash = ClothSpatialHash::new(vec![0, 1, 1, 1], vec![2, 0, 0, 0], &[], &[], &tris, &[]);
        let mut contacts = Vec::new();
        let thickness = 0.003_f32;
        for _ in 0..6 {
            hash.rebuild(&pos, &tris, thickness + 0.002);
            hash.detect(&pos, &tris, &tri_layer, thickness, false, None, &[], &[], &mut contacts);
            resolve_self_contacts(&mut pos, &mut prev, &inv_mass, &contacts, 0.1);
        }
        assert!(
            pos[0].z >= thickness - 0.0005,
            "Expected outer layer to separate onto +Z side, got z={:.5}",
            pos[0].z
        );
    }
}

