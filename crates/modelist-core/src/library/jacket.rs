//! Princess-line jacket block with a two-part sleeve (woven).
//!
//! The foundation for tailored jackets and coats: hip length, shaped by shoulder princess seams
//! front and back instead of darts, with a two-part sleeve (top and under sleeve) pitched
//! forward like a bent arm.
//!
//! Construction notes
//! - Waist shaping is split between the princess seams and the side seams. Front and back side
//!   seams follow the same profile, so they always match.
//! - Bust shaping (`pj_bust_shaping`) bows the centre front panel's princess edge out over the
//!   bust and the side front's edge in by the same amount: sewn together they cup over the bust.
//!   The two edges are mirror images below the bust; the small length difference above it is
//!   eased into the seam.
//! - The two-part sleeve is a one-piece sleeve cut along a front and a back seam. The top sleeve
//!   is the middle; the under sleeve is the two outer strips joined at the underarm. The seams
//!   curve forward by `pj_sleeve_pitch` at the hem.

use super::knit_top::{base_piece, set_in_sleeve};
use super::{binding, cubic, eref, line, param, sclamp, var, MITER};
use crate::curve::{edge_total_length, eval_edge_point, split_edge_at_t};
use crate::model::{
    det_id, ArrangementZone, BodyMeasurements, CornerRule, CurveSegment, EaseSpec, EaseTable, InternalLine,
    ParametricVar, PatternPiece, PolyEdge, Point2, SeamType, StitchingGraph,
};
use std::collections::HashMap;
use uuid::Uuid;

pub const TEMPLATE_ID: &str = "princess_jacket";

pub fn default_variables() -> Vec<ParametricVar> {
    vec![
        var("pj_chest_ease", "110", "Chest ease over the body bust/chest (mm)"),
        var("pj_waist_ease", "140", "Waist ease (mm)"),
        var("pj_hip_ease", "90", "Hip ease (mm)"),
        var("pj_length", "back_waist_len + waist_to_hip + 40", "Length at centre back, nape to hem (mm)"),
        var("pj_shoulder_ext", "18", "Shoulder extension past the natural shoulder, for padding (mm)"),
        var("pj_shoulder_slope", "18", "Shoulder seam slope (degrees)"),
        var("pj_armhole_depth", "armscye_depth + 25", "Armhole depth below the shoulder point (mm)"),
        var("pj_neck_width", "bust * 0.07 + 18", "Half neck width, centre to side neck point (mm)"),
        var("pj_front_neck_drop", "pj_neck_width + 15", "Front neck depth below the side neck point (mm)"),
        var("pj_back_neck_drop", "22", "Back neck depth below the side neck point (mm)"),
        var("pj_apex_x", "bust * 0.095", "Bust point distance from centre front (mm)"),
        var(
            "pj_bust_shaping",
            "bust * 0.012",
            "Bust fullness added on each side of the front princess seam (mm); 0 for a flat front",
        ),
        var("pj_bicep_ease", "80", "Bicep ease (mm)"),
        var("pj_cap_ease", "25", "Sleeve cap ease into the armhole (mm)"),
        var("pj_sleeve_len", "sleeve_len + 15", "Sleeve length from the shoulder point (mm)"),
        var("pj_sleeve_opening", "wrist + 130", "Sleeve hem circumference (mm)"),
        var("pj_sleeve_pitch", "25", "Forward pitch of the sleeve seams at the hem (mm)"),
        var("pj_top_sleeve", "0.65", "Top sleeve share of the sleeve width at the bicep (0.5 to 0.8)"),
    ]
}

/// Catmull-Rom style cubic chain through `pts`, one edge per span.
fn smooth_chain(
    id: &dyn Fn(&str) -> Uuid,
    tag: &str,
    pts: &[Point2],
    labels: &[&str],
    sa: f64,
) -> Vec<PolyEdge> {
    let n = pts.len();
    let tangent = |i: usize| -> Point2 {
        let (a, b) = (pts[i.saturating_sub(1)], pts[(i + 1).min(n - 1)]);
        b.sub(a).scale(1.0 / 6.0)
    };
    (0..n - 1)
        .map(|i| {
            let (p0, p1) = (pts[i], pts[i + 1]);
            cubic(
                id(&format!("{tag}:{i}")),
                p0,
                p0.add(tangent(i)),
                p1.sub(tangent(i + 1)),
                p1,
                sa,
                MITER,
                labels[i],
            )
        })
        .collect()
}

/// Parameter on a cubic edge where its x reaches `x` (the edge runs monotonically in x).
fn t_at_x(edge: &PolyEdge, x: f64) -> f64 {
    let (mut lo, mut hi) = (0.0, 1.0);
    let rising = eval_edge_point(edge, 1.0).x > eval_edge_point(edge, 0.0).x;
    for _ in 0..60 {
        let mid = 0.5 * (lo + hi);
        if (eval_edge_point(edge, mid).x < x) == rising {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    0.5 * (lo + hi)
}

fn moved(e: &PolyEdge, f: impl Fn(Point2) -> Point2, id: Uuid, label: &str) -> PolyEdge {
    let mut out = e.clone();
    out.start = f(out.start);
    out.segment.transform(&f);
    out.id = id;
    out.label = label.into();
    out
}

fn reversed(e: &PolyEdge, id: Uuid, label: &str) -> PolyEdge {
    let mut out = e.clone();
    out.start = e.end();
    out.segment = match e.segment {
        CurveSegment::Line { .. } => CurveSegment::Line { end: e.start },
        CurveSegment::Cubic { c1, c2, .. } => CurveSegment::Cubic { c1: c2, c2: c1, end: e.start },
    };
    out.id = id;
    out.label = label.into();
    out
}

/// The cap of the two-part sleeve: the one-piece cap cut where the sleeve seams meet it.
struct Caps {
    y_hem: f64,
    /// Back and front underarm points of the one-piece sleeve.
    p2: Point2,
    p4: Point2,
    /// Back underarm point at the hem.
    u_hb: Point2,
    /// Turn that lays the front strip's underarm line onto the back strip's, about `p4`.
    turn_angle: f64,
    top_bc: PolyEdge,
    top_fc: PolyEdge,
    /// Under cap halves, the front one already turned, smoothed where they meet.
    under_bc: PolyEdge,
    under_fc: PolyEdge,
    /// How much the smoothing lengthened the under cap, mm.
    smoothing: f64,
}

#[allow(clippy::too_many_arguments)]
fn draft_caps(
    id: &dyn Fn(&str) -> Uuid,
    crest: Point2,
    target: f64,
    bh: f64,
    oh: f64,
    sl_len: f64,
    a_t: f64,
) -> Caps {
    let cx = crest.x;
    let one = set_in_sleeve(
        id,
        "Sleeve",
        "PJ-S00",
        crest,
        target,
        bh,
        oh,
        sl_len,
        (30.0, CornerRule::FoldedHem, "Sleeve Hem"),
    );
    let edges = &one.piece.seam_loop.edges;
    let (back_cap, front_cap) = (&edges[2], &edges[3]);
    let y_hem = edges[0].start.y;
    let (p2, p4) = (back_cap.start, front_cap.end());
    let (u_hb, u_hf) = (Point2::new(cx + oh, y_hem), Point2::new(cx - oh, y_hem));
    let (d_f, d_b) = (u_hf.sub(p4), u_hb.sub(p2));
    let turn_angle = d_b.y.atan2(d_b.x) - d_f.y.atan2(d_f.x);
    let turn = |q: Point2| q.sub(p4).rotate_around(Point2::new(0.0, 0.0), turn_angle).add(p2);
    let (under_bc, top_bc) = split_edge_at_t(back_cap, t_at_x(back_cap, cx + a_t));
    let (top_fc, under_fc) = split_edge_at_t(front_cap, t_at_x(front_cap, cx - a_t));
    let s = |n: &str| id(&format!("sleeve:edge:{n}"));
    let mut ub = moved(&under_bc, |q| q, s("under_back_cap"), "Under Sleeve Cap (Back)");
    let mut uf = moved(&under_fc, turn, s("under_front_cap"), "Under Sleeve Cap (Front)");
    let before = edge_total_length(&ub) + edge_total_length(&uf);
    // The halves meet at the underarm at an angle (the one-piece cap does not leave the underarm
    // square): turn both end tangents onto their mean so the under cap runs smoothly.
    if let (
        CurveSegment::Cubic { c1: bc1, c2: bc2, end: bend },
        CurveSegment::Cubic { c1: fc1, c2: fc2, end: fend },
    ) = (ub.segment, uf.segment)
    {
        let (tb, tf) = (bc1.sub(p2), fc2.sub(p2));
        let dir = tb.normalized().sub(tf.normalized()).normalized();
        ub.segment = CurveSegment::Cubic { c1: p2.add(dir.scale(tb.len())), c2: bc2, end: bend };
        uf.segment = CurveSegment::Cubic { c1: fc1, c2: p2.sub(dir.scale(tf.len())), end: fend };
    }
    let smoothing = edge_total_length(&ub) + edge_total_length(&uf) - before;
    Caps { y_hem, p2, p4, u_hb, turn_angle, top_bc, top_fc, under_bc: ub, under_fc: uf, smoothing }
}

pub fn build(
    m: &BodyMeasurements,
    _ease: &EaseTable,
    vals: &HashMap<String, f64>,
) -> (Vec<PatternPiece>, StitchingGraph) {
    let id = |s: &str| det_id(&format!("{TEMPLATE_ID}:{s}"));

    let ce = sclamp(param(vals, "pj_chest_ease", 110.0), 0.0, 500.0);
    let we = sclamp(param(vals, "pj_waist_ease", 140.0), 0.0, 600.0);
    let he = sclamp(param(vals, "pj_hip_ease", 90.0), 0.0, 600.0);
    let bwl = m.back_waist_len_mm.max(300.0);
    let wth = m.waist_to_hip_mm.max(120.0);
    let len = sclamp(param(vals, "pj_length", bwl + wth + 40.0), bwl + wth + 20.0, bwl + wth + 600.0);
    let y_w = len - bwl;
    let y_hp = y_w - wth;

    let qc = (m.bust_mm + ce) / 4.0;
    let qw = sclamp((m.waist_mm + we) / 4.0, 120.0, qc);
    let qh = (m.hip_mm.max(m.waist_mm) + he) / 4.0;
    let neck_w = sclamp(param(vals, "pj_neck_width", m.bust_mm * 0.07 + 18.0), 50.0, qc * 0.4);
    let sh_x = sclamp(
        m.shoulder_width_mm * 0.5 + param(vals, "pj_shoulder_ext", 18.0),
        neck_w + 70.0,
        qc + 20.0,
    );
    let slope = sclamp(param(vals, "pj_shoulder_slope", 18.0), 0.0, 30.0).to_radians();
    let sh_rise = (sh_x - neck_w) * slope.tan();
    let y_sh = len - sh_rise;
    let arm_depth = sclamp(
        param(vals, "pj_armhole_depth", m.armscye_depth_mm + 25.0),
        140.0,
        y_sh - y_w - 60.0,
    );
    let y_ua = y_sh - arm_depth;
    let f_neck = sclamp(param(vals, "pj_front_neck_drop", neck_w + 15.0), 30.0, len - y_ua - 40.0);
    let b_neck = sclamp(param(vals, "pj_back_neck_drop", 22.0), 8.0, f_neck);
    let bb = sclamp(param(vals, "pj_bust_shaping", m.bust_mm * 0.012), 0.0, 30.0);

    // Side seam profile shared by front and back: chest, waist and hip offsets.
    let (wc_f, wc_b) = (qc + 10.0 - bb, qc - 10.0);
    let (ww_f, ww_b) = (qw + 5.0, qw - 5.0);
    let (wh_f, wh_b) = (qh + 5.0, qh - 5.0);
    let (s_f, s_b) = ((wc_f - ww_f).max(0.0), (wc_b - ww_b).max(0.0));
    let ss = sclamp(0.35 * s_f.min(s_b), 0.0, 30.0);
    let hs = 0.5 * ((wh_f - wc_f) + (wh_b - wc_b)) + ss;
    let shoulder_y = |x: f64| len - (x - neck_w) * slope.tan();
    let sh_dir = Point2::new(neck_w - sh_x, sh_rise).normalized();
    let down = Point2::new(-sh_dir.y, sh_dir.x);

    struct Panels {
        centre: PatternPiece,
        side: PatternPiece,
        princess_c: Vec<Uuid>,
        princess_s: Vec<Uuid>,
        ease: f64,
        side_seam: Vec<Uuid>,
        armhole: Uuid,
        shoulder: [Uuid; 2],
    }

    // One half (front or back): a centre panel on the fold and a side panel cut 2. `x0` is the
    // centre line; the side panel is drafted where it belongs and shifted right by `gap`.
    let half = |tag: &str, x0: f64, gap: f64| -> Panels {
        let front = tag == "front";
        let nm = if front { "Front" } else { "Back" };
        let e = |s: &str| id(&format!("{tag}:edge:{s}"));
        let (wc, wh_t) = if front { (wc_f, wh_f) } else { (wc_b, wh_b) };
        let dp = if front { s_f - ss } else { s_b - ss };
        let xs_hip = wc - ss + hs;
        let hp = xs_hip - wh_t;
        let x_p = if front {
            sclamp(param(vals, "pj_apex_x", m.bust_mm * 0.095), neck_w * 0.8, wc - 70.0)
        } else {
            sclamp(0.5 * wc, neck_w * 0.8, wc - 70.0)
        };
        let bulge = if front { bb } else { 0.0 };
        let y_b = if front { y_ua - 30.0 } else { y_ua + 20.0 };
        let x_top = neck_w + if front { 0.4 } else { 0.5 } * (sh_x - neck_w);
        let top = Point2::new(x0 + x_top, shoulder_y(x_top));
        let at = |x: f64, y: f64| Point2::new(x0 + x, y);
        let c_pts = [
            at(x_p - 0.5 * hp, 0.0),
            at(x_p - 0.5 * hp, y_hp),
            at(x_p - 0.5 * dp, y_w),
            at(x_p + bulge, y_b),
            top,
        ];
        let s_pts = [
            top,
            at(x_p - bulge, y_b),
            at(x_p + 0.5 * dp, y_w),
            at(x_p + 0.5 * hp, y_hp),
            at(x_p + 0.5 * hp, 0.0),
        ];
        let labels_c = [
            &format!("{nm} Princess (Hem to Hip)")[..],
            &format!("{nm} Princess (Hip to Waist)"),
            &format!("{nm} Princess (Waist to {})", if front { "Bust" } else { "Blade" }),
            &format!("{nm} Princess (to Shoulder)"),
        ];
        let mut princess_c = smooth_chain(&id, &format!("{tag}:princess_c"), &c_pts, &labels_c, 12.0);
        let labels_s = [labels_c[3], labels_c[2], labels_c[1], labels_c[0]];
        let mut princess_s = smooth_chain(&id, &format!("{tag}:princess_s"), &s_pts, &labels_s, 12.0);
        // The straight run below the hip: square ends.
        princess_c[0].corner_rule = MITER;
        princess_s[3].corner_rule = MITER;
        let len_c: f64 = princess_c.iter().map(edge_total_length).sum();
        let len_s: f64 = princess_s.iter().map(edge_total_length).sum();

        // --- centre panel ---
        let p_cf_neck = at(0.0, len - if front { f_neck } else { b_neck });
        let p_nk = at(neck_w, len);
        let neck_drop = len - p_cf_neck.y;
        let mut c_edges = vec![line(
            e("hem_c"),
            at(0.0, 0.0),
            c_pts[0],
            40.0,
            CornerRule::FoldedHem,
            &format!("{nm} Hem"),
        )];
        let princess_c_ids: Vec<Uuid> = princess_c.iter().map(|e| e.id).collect();
        c_edges.extend(princess_c);
        let sh_c = line(e("shoulder_c"), top, p_nk, 12.0, MITER, &format!("{nm} Shoulder"));
        let sh_c_id = sh_c.id;
        c_edges.push(sh_c);
        c_edges.push(cubic(
            e("neckline"),
            p_nk,
            p_nk.add(down.scale(neck_drop * 0.55)),
            at(neck_w * 0.4, p_cf_neck.y),
            p_cf_neck,
            8.0,
            MITER,
            &format!("{nm} Neckline"),
        ));
        let fold_label = if front { "Center Front (Fold)" } else { "Center Back (Fold)" };
        c_edges.push(line(e("fold"), p_cf_neck, at(0.0, 0.0), 0.0, CornerRule::Square, fold_label));
        let fold_idx = c_edges.len() - 1;
        let gx = x0 + 0.45 * x_p;
        let mut centre = base_piece(
            id(&format!("piece:{tag}_centre")),
            &format!("Center {nm}"),
            if front { "PJ-F01" } else { "PJ-B03" },
            1,
            c_edges,
            Some(fold_idx),
            (Point2::new(gx, 60.0), Point2::new(gx, len - neck_drop - 60.0)),
            if front { ArrangementZone::FrontTorso } else { ArrangementZone::BackTorso },
        );
        for (lbl, y) in [("Waist Line", y_w), ("Hip Line", y_hp)] {
            centre.internal_lines.push(InternalLine {
                id: id(&format!("{tag}:line:{lbl}")),
                label: lbl.into(),
                pts: vec![at(0.0, y), at(x_p - 0.5 * if y == y_w { dp } else { hp } - 4.0, y)],
                dashed: true,
            });
        }

        // --- side panel ---
        let shift = |q: Point2| q.add(Point2::new(gap, 0.0));
        let p_side_hem = at(xs_hip, 0.0);
        let p_side_hip = at(xs_hip, y_hp);
        let p_side_w = at(wc - ss, y_w);
        let p_ua = at(wc, y_ua);
        let p_sh = at(sh_x, y_sh);
        let scoop = if front { 0.2 * arm_depth } else { 0.12 * arm_depth };
        let mut s_edges = vec![
            line(e("hem_s"), s_pts[4], p_side_hem, 40.0, CornerRule::FoldedHem, &format!("{nm} Side Hem")),
            line(e("side_lo"), p_side_hem, p_side_hip, 15.0, MITER, "Side Seam (Hem to Hip)"),
            line(e("side_mid"), p_side_hip, p_side_w, 15.0, MITER, "Side Seam (Hip to Waist)"),
            line(e("side_hi"), p_side_w, p_ua, 15.0, MITER, "Side Seam (Waist to Underarm)"),
            cubic(
                e("armhole"),
                p_ua,
                Point2::new(p_ua.x - scoop, p_ua.y),
                p_sh.add(down.scale(0.42 * arm_depth)),
                p_sh,
                10.0,
                MITER,
                &format!("{nm} Armhole"),
            ),
            line(e("shoulder_s"), p_sh, top, 12.0, MITER, &format!("{nm} Shoulder")),
        ];
        let side_seam: Vec<Uuid> = s_edges[1..4].iter().map(|e| e.id).collect();
        let (armhole, sh_s_id) = (s_edges[4].id, s_edges[5].id);
        let princess_s_ids: Vec<Uuid> = princess_s.iter().map(|e| e.id).collect();
        s_edges.extend(princess_s);
        let s_edges: Vec<PolyEdge> = s_edges
            .into_iter()
            .map(|e| {
                let (eid, lbl) = (e.id, e.label.clone());
                moved(&e, shift, eid, &lbl)
            })
            .collect();
        let gs = x0 + gap + 0.5 * (x_p + wc);
        let side = base_piece(
            id(&format!("piece:{tag}_side")),
            &format!("Side {nm}"),
            if front { "PJ-F02" } else { "PJ-B04" },
            2,
            s_edges,
            None,
            (Point2::new(gs, 60.0), Point2::new(gs, y_ua - 40.0)),
            if front { ArrangementZone::FrontTorso } else { ArrangementZone::BackTorso },
        );
        Panels {
            centre,
            side,
            princess_c: princess_c_ids,
            princess_s: princess_s_ids,
            ease: len_s - len_c,
            side_seam,
            armhole,
            shoulder: [sh_s_id, sh_c_id],
        }
    };

    let front = half("front", 0.0, 90.0);
    let x_back = wc_f.max(sh_x) + 90.0 + wh_f.max(wc_f) + 120.0;
    let back = half("back", x_back, 90.0);

    let armhole_len = edge_total_length(
        &front.side.seam_loop.edges[front.side.seam_loop.edge_index_by_id(front.armhole).unwrap_or(4)],
    ) + edge_total_length(
        &back.side.seam_loop.edges[back.side.seam_loop.edge_index_by_id(back.armhole).unwrap_or(4)],
    );

    // --- Two-part sleeve: a one-piece sleeve cut along a front and a back seam ---
    let cap_ease = sclamp(param(vals, "pj_cap_ease", 25.0), 0.0, 60.0);
    let bh = sclamp((m.bicep_mm + param(vals, "pj_bicep_ease", 80.0)) / 2.0, 100.0, (armhole_len + cap_ease) * 0.46);
    let oh = sclamp(param(vals, "pj_sleeve_opening", m.wrist_mm + 130.0) / 2.0, 90.0, bh - 10.0);
    let sl_len = sclamp(param(vals, "pj_sleeve_len", m.sleeve_len_mm + 15.0), 300.0, 950.0);
    let cx = x_back + wc_b.max(sh_x) + 90.0 + wh_b.max(wc_b) + 160.0 + bh;
    let share = sclamp(param(vals, "pj_top_sleeve", 0.65), 0.5, 0.8);
    let a_t = share * bh;
    let h_t = share * oh;
    let fw = sclamp(param(vals, "pj_sleeve_pitch", 25.0), 0.0, (oh - h_t - 15.0).max(0.0));
    // Smoothing the under cap lengthens it a little: draft once, then take that off the target.
    let target = armhole_len + cap_ease;
    let first = draft_caps(&id, Point2::new(cx, len), target, bh, oh, sl_len, a_t);
    let caps = draft_caps(&id, Point2::new(cx, len), target - first.smoothing, bh, oh, sl_len, a_t);
    let Caps { y_hem, p2, u_hb, turn_angle, p4, top_bc, top_fc, under_bc, under_fc, .. } = caps;
    let (bt, ft) = (top_bc.start, top_fc.end());
    let s = |n: &str| id(&format!("sleeve:edge:{n}"));
    // Seams from the cap down to the hem, curving forward (-x) below the elbow.
    let seam = |top: Point2, x_hem: f64, tag: &str, label: &str| {
        let h = top.y - y_hem;
        let end = Point2::new(x_hem - fw, y_hem);
        cubic(
            s(tag),
            top,
            Point2::new(top.x, top.y - 0.4 * h),
            Point2::new(end.x + 0.6 * fw, y_hem + 0.35 * h),
            end,
            12.0,
            MITER,
            label,
        )
    };
    let front_seam = seam(ft, cx - h_t, "top_front", "Front Sleeve Seam");
    let back_seam_down = seam(bt, cx + h_t, "back_down", "Back Sleeve Seam");
    let (fh, bh_pt) = (front_seam.end(), back_seam_down.end());
    let top_edges = vec![
        line(s("top_hem"), fh, bh_pt, 30.0, CornerRule::FoldedHem, "Top Sleeve Hem"),
        reversed(&back_seam_down, s("top_back"), "Back Sleeve Seam"),
        moved(&top_bc, |q| q, s("top_back_cap"), "Top Sleeve Cap (Back)"),
        moved(&top_fc, |q| q, s("top_front_cap"), "Top Sleeve Cap (Front)"),
        front_seam.clone(),
    ];
    let t_ids: Vec<Uuid> = top_edges.iter().map(|e| e.id).collect();
    let mut top_sleeve = base_piece(
        id("piece:top_sleeve"),
        "Top Sleeve",
        "PJ-S05",
        2,
        top_edges,
        None,
        (Point2::new(cx - 0.3 * fw, y_hem + 40.0), Point2::new(cx, len - (len - y_hem) * 0.25)),
        ArrangementZone::SleeveLeft,
    );
    top_sleeve.notches.push(super::notch(
        id("sleeve:notch:crest"),
        3,
        &top_sleeve.seam_loop.edges[3],
        0.005,
        crate::model::NotchStyle::Castle,
        1,
    ));

    // Under sleeve: the back strip, plus the front strip turned about the underarm so its
    // underarm line lands on the back strip's (they are mirror images, so they match).
    let turn = move |q: Point2| q.sub(p4).rotate_around(Point2::new(0.0, 0.0), turn_angle).add(p2);
    let gap = Point2::new(2.0 * bh + 80.0, 0.0);
    let under_edges: Vec<PolyEdge> = vec![
        moved(&back_seam_down, |q| q, s("under_back"), "Back Sleeve Seam"),
        line(s("under_hem_b"), bh_pt, u_hb, 30.0, CornerRule::FoldedHem, "Under Sleeve Hem (Back)"),
        line(s("under_hem_f"), u_hb, turn(fh), 30.0, CornerRule::FoldedHem, "Under Sleeve Hem (Front)"),
        moved(&reversed(&front_seam, s("tmp"), ""), turn, s("under_front"), "Front Sleeve Seam"),
        under_fc,
        under_bc,
    ]
    .into_iter()
    .map(|e| {
        let (eid, lbl) = (e.id, e.label.clone());
        moved(&e, |q| q.add(gap), eid, &lbl)
    })
    .collect();
    let u_ids: Vec<Uuid> = under_edges.iter().map(|e| e.id).collect();
    let ug = p2.add(gap).add(Point2::new(0.0, -0.45 * (p2.y - y_hem)));
    let mut under_sleeve = base_piece(
        id("piece:under_sleeve"),
        "Under Sleeve",
        "PJ-S06",
        2,
        under_edges,
        None,
        (Point2::new(ug.x, y_hem + 40.0), Point2::new(ug.x, p2.y - 30.0)),
        ArrangementZone::SleeveLeft,
    );
    under_sleeve.internal_lines.push(InternalLine {
        id: id("sleeve:line:underarm"),
        label: "Underarm Line".into(),
        pts: vec![p2.add(gap), u_hb.add(gap)],
        dashed: true,
    });

    let cap_len: f64 = [&under_sleeve.seam_loop.edges[4], &under_sleeve.seam_loop.edges[5]]
        .into_iter()
        .chain([&top_sleeve.seam_loop.edges[2], &top_sleeve.seam_loop.edges[3]])
        .map(edge_total_length)
        .sum();
    let (fc, fs, bc, bs) = (front.centre.id, front.side.id, back.centre.id, back.side.id);
    let (tsl, usl) = (top_sleeve.id, under_sleeve.id);
    let chain = |pid: Uuid, ids: &[Uuid], dir: i8| -> Vec<crate::model::EdgeRef> {
        ids.iter().map(|&e| eref(pid, e, dir)).collect()
    };
    let princess = |p: &Panels, tag: &str, label: &str, c: Uuid, sd: Uuid| {
        binding(
            id(&format!("binding:{tag}_princess")),
            label,
            (id(&format!("iface:{tag}_princess_c")), "Centre Panel", chain(c, &p.princess_c, 1)),
            (
                id(&format!("iface:{tag}_princess_s")),
                "Side Panel",
                chain(sd, &p.princess_s.iter().rev().copied().collect::<Vec<_>>(), -1),
            ),
            EaseSpec::EaseMm { mm: p.ease },
            SeamType::Plain,
            -10.0,
            10.0,
        )
    };
    let bindings = vec![
        princess(&front, "front", "Front Princess Seam", fc, fs),
        princess(&back, "back", "Back Princess Seam", bc, bs),
        binding(
            id("binding:side"),
            "Side Seam (Front <-> Back)",
            (id("iface:front_side"), "Front Side", chain(fs, &front.side_seam, 1)),
            (id("iface:back_side"), "Back Side", chain(bs, &back.side_seam, 1)),
            EaseSpec::Exact,
            SeamType::Plain,
            -2.0,
            2.0,
        ),
        binding(
            id("binding:shoulder"),
            "Shoulder Seam (Front <-> Back)",
            (
                id("iface:front_shoulder"),
                "Front Shoulder",
                vec![eref(fs, front.shoulder[0], 1), eref(fc, front.shoulder[1], 1)],
            ),
            (
                id("iface:back_shoulder"),
                "Back Shoulder",
                vec![eref(bs, back.shoulder[0], 1), eref(bc, back.shoulder[1], 1)],
            ),
            EaseSpec::Exact,
            SeamType::Plain,
            -2.0,
            8.0,
        ),
        binding(
            id("binding:armhole_sleeve"),
            "Body Armhole [F+B] <-> Sleeve Cap [Under+Top]",
            (
                id("iface:body_armhole"),
                "Body Armhole",
                vec![eref(fs, front.armhole, 1), eref(bs, back.armhole, -1)],
            ),
            (
                id("iface:sleeve_cap"),
                "Sleeve Cap",
                vec![eref(usl, u_ids[4], -1), eref(tsl, t_ids[3], -1), eref(tsl, t_ids[2], -1), eref(usl, u_ids[5], -1)],
            ),
            // The cap is solved to `pj_cap_ease`; smoothing the under cap moves it by a fraction.
            EaseSpec::EaseMm { mm: cap_len - armhole_len },
            SeamType::Plain,
            0.0,
            60.0,
        ),
        binding(
            id("binding:sleeve_front"),
            "Front Sleeve Seam (Top <-> Under)",
            (id("iface:top_front"), "Top Sleeve", vec![eref(tsl, t_ids[4], 1)]),
            (id("iface:under_front"), "Under Sleeve", vec![eref(usl, u_ids[3], -1)]),
            EaseSpec::Exact,
            SeamType::Plain,
            -2.0,
            2.0,
        ),
        binding(
            id("binding:sleeve_back"),
            "Back Sleeve Seam (Top <-> Under)",
            (id("iface:top_back"), "Top Sleeve", vec![eref(tsl, t_ids[1], 1)]),
            (id("iface:under_back"), "Under Sleeve", vec![eref(usl, u_ids[0], -1)]),
            EaseSpec::Exact,
            SeamType::Plain,
            -2.0,
            2.0,
        ),
    ];
    (
        vec![front.centre, front.side, back.centre, back.side, top_sleeve, under_sleeve],
        StitchingGraph { bindings },
    )
}
