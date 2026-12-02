//! Relaxed collared shirt (woven).
//!
//! Proportions follow the FreeSewing Simon shirt (MIT, see `NOTICE`), simplified to a starter:
//! a cut-on button stand, a one-piece back on the fold, a set-in sleeve with a bound placket
//! gathered into a buttoned cuff, a curved shirt-tail hem and a two-piece collar (stand and
//! turn-down collar).
//!
//! Construction notes
//! - The front edge sits `sh_button_stand` past centre front. Its allowance is the folded-back
//!   facing (twice the stand), so the cutline is complete; centre front is an internal line and
//!   the buttons sit on it.
//! - The collar stand is drafted to the neckline (front, stand included, plus back) and cut on
//!   the fold at centre back, so it always fits the neckline exactly.
//! - The sleeve keeps the 3D sleeve layout; its cap is solved to the armhole plus
//!   `sh_cap_ease`. The placket slit is cut a quarter of the way in from the back underarm
//!   seam and bound with a continuous strip; the hem on both sides of it gathers into the cuff.
//! - The cuff is an open band: the sleeve opening plus an underlap (`sh_cuff_overlap`) that
//!   carries the button. In 3D its ends are sewn edge to edge, so it sits as if buttoned with
//!   the underlap as extra ease.
//! - The turn-down collar is sewn to the top of the stand with a turned seam: the 3D fit lays it
//!   folded down over the stand.

use super::knit_top::{base_piece, folded_band, set_in_sleeve, Sleeve};
use super::{binding, cubic, eref, line, param, sclamp, var, MITER};
use crate::curve::edge_total_length;
use crate::model::{
    det_id, ArrangementZone, BodyMeasurements, ButtonSpec, CornerRule, DrillHole, EaseSpec,
    EaseTable, HemSpec, InternalLine, NotchStyle, ParametricVar, PatternPiece, Point2, SeamFold,
    SeamType, StitchingGraph,
};
use std::collections::HashMap;
use uuid::Uuid;

pub const TEMPLATE_ID: &str = "band_collar_shirt";

/// Cuts the placket slit into a set-in sleeve's hem: a narrow V `depth` deep at `x_slit`.
/// The hem is split in two; the back part stays edge 0 and the front part and both slit sides
/// are appended, so the 3D sleeve layout (edges 1 and 4 are the underarm seams) is unchanged.
/// Returns (back hem, front hem, slit side A, slit side B).
fn cut_placket_slit(
    id: &dyn Fn(&str) -> Uuid,
    sleeve: &mut PatternPiece,
    x_slit: f64,
    depth: f64,
) -> (Uuid, Uuid, Uuid, Uuid) {
    let edges = &sleeve.seam_loop.edges;
    let (p0, p1) = (edges[0].start, edges[0].end());
    let y = p0.y;
    let half = 2.0;
    let (sl, sr) = (Point2::new(x_slit - half, y), Point2::new(x_slit + half, y));
    let apex = Point2::new(x_slit, y + depth);
    let (sa, corner, label) = (edges[0].sa_width_mm, edges[0].corner_rule, edges[0].label.clone());
    let e = |s: &str| id(&format!("sleeve:edge:{s}"));
    let hem_back = line(e("hem"), sr, p1, sa, corner, &format!("{label} (Back)"));
    let hem_front = line(e("hem_front"), p0, sl, sa, corner, &format!("{label} (Front)"));
    let slit_a = line(e("slit_a"), sl, apex, 6.0, MITER, "Placket Slit A");
    let slit_b = line(e("slit_b"), apex, sr, 6.0, MITER, "Placket Slit B");
    let ids = (hem_back.id, hem_front.id, slit_a.id, slit_b.id);
    let mut new_edges = vec![hem_back];
    new_edges.extend(sleeve.seam_loop.edges[1..].iter().cloned());
    new_edges.extend([hem_front, slit_a, slit_b]);
    sleeve.seam_loop = crate::model::ClosedPolyCurve::from_edges(new_edges);
    ids
}

pub fn default_variables() -> Vec<ParametricVar> {
    vec![
        var("sh_chest_ease", "200", "Chest ease over the body bust/chest (mm)"),
        var("sh_half_width", "(bust + sh_chest_ease) / 4", "Front and back width at the underarm (mm)"),
        var("sh_body_len", "back_waist_len + 330", "Length at centre back, high point shoulder to hem (mm)"),
        var("sh_tail_rise", "55", "Shirt-tail hem curve: rise at the side seam (mm)"),
        var("sh_shoulder_drop", "40", "Shoulder extension past the natural shoulder, per side (mm)"),
        var("sh_shoulder_slope", "15", "Shoulder seam slope (degrees)"),
        var("sh_armhole_depth", "armscye_depth + 35", "Armhole depth below the shoulder point (mm)"),
        var("sh_neck_width", "bust * 0.07 + 20", "Half neck width, centre front to side neck point (mm)"),
        var("sh_front_neck_drop", "sh_neck_width * 0.95", "Front neck depth below the side neck point (mm)"),
        var("sh_back_neck_drop", "18", "Back neck depth below the side neck point (mm)"),
        var("sh_button_stand", "18", "Button stand width past centre front (mm)"),
        var("sh_buttons", "7", "Front buttons (3 to 10)"),
        var("sh_bicep_ease", "110", "Bicep ease (mm)"),
        var("sh_cap_ease", "10", "Sleeve cap ease into the armhole (mm)"),
        var("sh_cuff_len", "wrist + 95", "Cuff circumference; slips over the hand (mm)"),
        var("sh_cuff_h", "55", "Finished cuff height (mm)"),
        var("sh_cuff_gather", "50", "Sleeve fullness gathered into the cuff (mm)"),
        var(
            "sh_sleeve_len",
            "sleeve_len - sh_shoulder_drop - sh_cuff_h + 25",
            "Sleeve length from the shoulder point to the cuff seam (mm)",
        ),
        var("sh_collar_h", "32", "Finished collar stand height (mm)"),
        var("sh_collar_fall", "sh_collar_h + 14", "Turn-down collar height at centre back (mm); 0 for a band collar"),
        var("sh_collar_point", "22", "Collar point extension past the stand (mm)"),
        var("sh_placket_len", "120", "Sleeve placket slit length (mm)"),
        var("sh_cuff_overlap", "22", "Cuff underlap carrying the button (mm)"),
    ]
}

pub fn build(
    m: &BodyMeasurements,
    _ease: &EaseTable,
    vals: &HashMap<String, f64>,
) -> (Vec<PatternPiece>, StitchingGraph) {
    let id = |s: &str| det_id(&format!("{TEMPLATE_ID}:{s}"));

    let chest_ease = sclamp(param(vals, "sh_chest_ease", 200.0), 0.0, 700.0);
    let hw = sclamp(param(vals, "sh_half_width", (m.bust_mm + chest_ease) / 4.0), 180.0, 850.0);
    let len = sclamp(param(vals, "sh_body_len", m.back_waist_len_mm + 330.0), 450.0, 1300.0);
    let tail = sclamp(param(vals, "sh_tail_rise", 55.0), 0.0, 150.0);
    let drop = sclamp(param(vals, "sh_shoulder_drop", 40.0), 0.0, 200.0);
    let slope = sclamp(param(vals, "sh_shoulder_slope", 15.0), 0.0, 30.0).to_radians();
    let neck_w = sclamp(param(vals, "sh_neck_width", m.bust_mm * 0.07 + 20.0), 50.0, hw * 0.45);
    let ext = sclamp(param(vals, "sh_button_stand", 18.0), 8.0, 40.0);
    let sh_x = sclamp(m.shoulder_width_mm * 0.5 + drop, neck_w + 60.0, hw + 60.0);
    let sh_rise = ((sh_x - neck_w) * slope.tan()).min(len * 0.25);
    let y_sh = len - sh_rise;
    let arm_depth = sclamp(
        param(vals, "sh_armhole_depth", m.armscye_depth_mm + 35.0),
        120.0,
        y_sh - tail - 120.0,
    );
    let y_ua = y_sh - arm_depth;
    let f_neck = sclamp(
        param(vals, "sh_front_neck_drop", neck_w * 0.95),
        30.0,
        (len - y_ua - 60.0).min(160.0),
    );
    let b_neck = sclamp(param(vals, "sh_back_neck_drop", 18.0), 8.0, f_neck);
    let sh_dir = Point2::new(neck_w - sh_x, sh_rise).normalized();
    let down = Point2::new(-sh_dir.y, sh_dir.x);
    let scoop = sclamp(
        0.14 * arm_depth + 0.5 * (hw - sh_x).max(0.0) - 0.4 * (sh_x - hw).max(0.0),
        8.0,
        70.0,
    );

    struct Body {
        piece: PatternPiece,
        side: Uuid,
        armhole: Uuid,
        shoulder: Uuid,
        neckline: Uuid,
        front_edge: Option<Uuid>,
    }

    // `cf` is the centre line x; the front adds the stand on its left.
    let body = |tag: &str, cf: f64, neck_drop: f64| -> Body {
        let is_front = tag == "front";
        let side_name = if is_front { "Front" } else { "Back" };
        let e = |s: &str| id(&format!("{tag}:edge:{s}"));
        let x_edge = if is_front { cf - ext } else { cf };
        let p_hem_c = Point2::new(x_edge, 0.0);
        let p_hem_s = Point2::new(cf + hw, tail);
        let p_ua = Point2::new(cf + hw, y_ua);
        let p_sh = Point2::new(cf + sh_x, y_sh);
        let p_nk = Point2::new(cf + neck_w, len);
        let p_cf_neck = Point2::new(x_edge, len - neck_drop);
        let hem_w = p_hem_s.x - p_hem_c.x;
        let mut edges = vec![
            cubic(
                e("hem"),
                p_hem_c,
                Point2::new(x_edge + 0.45 * hem_w, 0.0),
                Point2::new(cf + hw - 0.12 * hw, tail * 0.25),
                p_hem_s,
                10.0,
                CornerRule::FoldedHem,
                &format!("{side_name} Hem (Shirt Tail)"),
            ),
            line(e("side"), p_hem_s, p_ua, 12.0, MITER, "Side Seam"),
            cubic(
                e("armhole"),
                p_ua,
                Point2::new(p_ua.x - scoop, p_ua.y),
                p_sh.add(down.scale(0.42 * arm_depth)),
                p_sh,
                10.0,
                MITER,
                &format!("{side_name} Armhole"),
            ),
            line(e("shoulder"), p_sh, p_nk, 10.0, MITER, &format!("{side_name} Shoulder")),
            cubic(
                e("neckline"),
                p_nk,
                p_nk.add(down.scale(neck_drop * 0.55)),
                Point2::new(cf + neck_w * 0.4, len - neck_drop),
                p_cf_neck,
                8.0,
                MITER,
                &format!("{side_name} Neckline"),
            ),
        ];
        if is_front {
            edges.push(line(
                e("front_edge"),
                p_cf_neck,
                p_hem_c,
                2.0 * ext,
                CornerRule::Square,
                "Center Front Edge (Button Stand)",
            ));
        } else {
            edges.push(line(e("fold"), p_cf_neck, p_hem_c, 0.0, CornerRule::Square, "Center Back (Fold)"));
        }
        let (side, armhole, shoulder, neckline, last) =
            (edges[1].id, edges[2].id, edges[3].id, edges[4].id, edges[5].id);
        let arm_notch = super::notch(
            id(&format!("{tag}:notch:armhole")),
            2,
            &edges[2],
            0.42,
            NotchStyle::Slit,
            if is_front { 1 } else { 2 },
        );
        let gx = cf + hw * 0.4;
        let mut piece = base_piece(
            id(&format!("piece:{tag}")),
            &format!("{side_name} Body"),
            if is_front { "SH-F01" } else { "SH-B02" },
            if is_front { 2 } else { 1 },
            edges,
            if is_front { None } else { Some(5) },
            (Point2::new(gx, tail + 60.0), Point2::new(gx, (len - neck_drop - 50.0).max(tail + 200.0))),
            if is_front { ArrangementZone::FrontTorso } else { ArrangementZone::BackTorso },
        );
        piece.notches.push(arm_notch);
        piece.internal_lines.push(InternalLine {
            id: id(&format!("{tag}:line:chest")),
            label: "Chest Line".into(),
            pts: vec![Point2::new(cf, y_ua), Point2::new(cf + hw, y_ua)],
            dashed: true,
        });
        if is_front {
            piece.internal_lines.push(InternalLine {
                id: id("front:line:cf"),
                label: "Center Front / Button Line".into(),
                pts: vec![Point2::new(cf, 0.0), Point2::new(cf, len - neck_drop)],
                dashed: true,
            });
            piece.internal_lines.push(InternalLine {
                id: id("front:line:facing"),
                label: "Fold Line (Facing)".into(),
                pts: vec![Point2::new(x_edge, 0.0), Point2::new(x_edge, len - neck_drop)],
                dashed: true,
            });
        } else {
            let y_yoke = y_sh - 0.3 * arm_depth;
            piece.internal_lines.push(InternalLine {
                id: id("back:line:yoke"),
                label: "Yoke Line (optional)".into(),
                pts: vec![Point2::new(cf, y_yoke), Point2::new(cf + hw - 0.5 * scoop, y_yoke)],
                dashed: true,
            });
        }
        Body {
            piece,
            side,
            armhole,
            shoulder,
            neckline,
            front_edge: is_front.then_some(last),
        }
    };

    let span = hw.max(sh_x);
    let mut front = body("front", ext, f_neck);
    let x_back = ext + span + 140.0;
    let back = body("back", x_back, b_neck);
    let (fid, bid) = (front.piece.id, back.piece.id);

    // Buttons on the centre-front line, from below the collar to above the hem curve.
    let front_edge = front.front_edge.expect("front edge");
    let edge_len = (len - f_neck).max(1.0);
    let count = sclamp(param(vals, "sh_buttons", 7.0).round(), 3.0, 10.0) as usize;
    let (top, bottom) = (45.0, (edge_len - 140.0).max(45.0 + 30.0 * count as f64));
    for i in 0..count {
        let d = top + (bottom - top) * i as f64 / (count - 1) as f64;
        front.piece.buttons.push(ButtonSpec {
            id: id(&format!("front:button:{i}")),
            label: format!("Button {}", i + 1),
            edge_id: front_edge,
            param_t: sclamp(d / edge_len, 0.01, 0.99),
            diameter_mm: 11.0,
            color_hex: "#f2efe8".into(),
        });
    }

    let armhole_len = edge_total_length(&front.piece.seam_loop.edges[2])
        + edge_total_length(&back.piece.seam_loop.edges[2]);
    let neck_half = edge_total_length(&front.piece.seam_loop.edges[4])
        + edge_total_length(&back.piece.seam_loop.edges[4]);

    // --- Sleeve and cuff ---
    let cap_ease = sclamp(param(vals, "sh_cap_ease", 10.0), -5.0, 40.0);
    let bicep_ease = sclamp(param(vals, "sh_bicep_ease", 110.0), 30.0, 400.0);
    let cap_target = armhole_len + cap_ease;
    let bh = sclamp((m.bicep_mm + bicep_ease) / 2.0, 90.0, cap_target * 0.46);
    let cuff_len = sclamp(param(vals, "sh_cuff_len", m.wrist_mm + 95.0), 180.0, 2.0 * bh);
    let cuff_h = sclamp(param(vals, "sh_cuff_h", 55.0), 25.0, 120.0);
    let gather = sclamp(param(vals, "sh_cuff_gather", 50.0), 0.0, 200.0);
    let oh = sclamp((cuff_len + gather) / 2.0, cuff_len / 2.0, bh);
    let sl_len = sclamp(
        param(vals, "sh_sleeve_len", m.sleeve_len_mm - drop - cuff_h + 25.0),
        150.0,
        900.0,
    );
    let Sleeve { piece: mut sleeve, hem: _, back_cap: s_bc, front_cap: s_fc } = set_in_sleeve(
        &id,
        "Sleeve",
        "SH-S03",
        Point2::new(x_back + span + 140.0 + bh, len),
        cap_target,
        bh,
        oh,
        sl_len,
        (10.0, MITER, "Sleeve Cuff Seam"),
    );
    // Placket slit a quarter of the way in from the back underarm seam (the hem runs from the
    // front underarm at x - oh to the back underarm at x + oh).
    let crest_x = x_back + span + 140.0 + bh;
    let placket_len = sclamp(param(vals, "sh_placket_len", 120.0), 60.0, (sl_len * 0.4).max(60.0));
    let (s_hem_b, s_hem_f, s_slit_a, s_slit_b) =
        cut_placket_slit(&id, &mut sleeve, crest_x + 0.5 * oh, placket_len);
    let sleeve_opening = edge_total_length(&sleeve.seam_loop.edges[0])
        + sleeve.seam_loop.edges[5..6].iter().map(edge_total_length).sum::<f64>();
    let slit_len: f64 = sleeve.seam_loop.edges[6..8].iter().map(edge_total_length).sum();
    let sid = sleeve.id;
    let y_trims = -140.0;

    // Open cuff: the sleeve opening (gathered) plus the underlap that carries the button. It is
    // drafted at finished height with the inner layer as the fold edge's allowance.
    let ovl = sclamp(param(vals, "sh_cuff_overlap", 22.0), 12.0, 50.0);
    let cf = |s: &str| id(&format!("cuff:edge:{s}"));
    let c0 = Point2::new(0.0, y_trims - 2.0 * cuff_h);
    let c1 = Point2::new(cuff_len, c0.y);
    let c2 = Point2::new(cuff_len + ovl, c0.y);
    let c3 = Point2::new(cuff_len + ovl, c0.y + cuff_h);
    let c4 = Point2::new(0.0, c0.y + cuff_h);
    let mut cuff_fold = line(cf("fold_edge"), c3, c4, cuff_h, CornerRule::FoldedHem, "Cuff Fold");
    cuff_fold.hem = Some(HemSpec { depth_mm: cuff_h, fold_count: 1, turn_out: false });
    let cuff_edges = vec![
        line(cf("seam"), c0, c1, 8.0, MITER, "Cuff Seam"),
        line(cf("underlap"), c1, c2, 8.0, MITER, "Cuff Underlap"),
        line(cf("end_b"), c2, c3, 8.0, MITER, "Cuff End (Button)"),
        cuff_fold,
        line(cf("end_a"), c4, c0, 8.0, MITER, "Cuff End (Buttonhole)"),
    ];
    let (cuff_seam, cuff_end_b, cuff_end_a) = (cuff_edges[0].id, cuff_edges[2].id, cuff_edges[4].id);
    let mut cuff = base_piece(
        id("piece:cuff"),
        "Cuff",
        "SH-C04",
        2,
        cuff_edges,
        None,
        (
            Point2::new(0.5 * cuff_len, c0.y + 4.0),
            Point2::new(0.5 * cuff_len, c0.y + cuff_h - 4.0),
        ),
        ArrangementZone::FlatCustom,
    );
    let (btn_x, hole_x) = (cuff_len + 0.5 * ovl, 0.5 * ovl);
    cuff.drill_holes.push(DrillHole {
        id: id("cuff:button"),
        pos: Point2::new(btn_x, c0.y + 0.5 * cuff_h),
        radius_mm: 5.0,
        label: "Button".into(),
    });
    cuff.internal_lines.push(InternalLine {
        id: id("cuff:line:buttonhole"),
        label: "Buttonhole".into(),
        pts: vec![
            Point2::new(hole_x - 7.0, c0.y + 0.5 * cuff_h),
            Point2::new(hole_x + 7.0, c0.y + 0.5 * cuff_h),
        ],
        dashed: false,
    });

    // Continuous bound placket: one strip sewn along both sides of the slit, folded to `pw`.
    let pw = 10.0;
    let placket = folded_band(
        &id,
        "placket",
        "Sleeve Placket",
        "SH-P06",
        Point2::new(0.0, c0.y - 60.0 - pw),
        slit_len,
        pw,
        false,
        2,
        "Placket Seam",
        "Shell",
    );

    // --- Collar stand (band collar), cut 2 on the fold at centre back ---
    let collar_h = sclamp(param(vals, "sh_collar_h", 32.0), 18.0, 70.0);
    let ce = |s: &str| id(&format!("collar:edge:{s}"));
    let (cx0, cy0) = (cuff_len + ovl + 160.0, y_trims - collar_h - 40.0);
    let rise = 0.35 * collar_h;
    let c_cb_lo = Point2::new(cx0, cy0);
    let c_cb_hi = Point2::new(cx0, cy0 + collar_h);
    // Neck seam: straight at centre back, curving up toward the front; length solved.
    let neck_seam = |w: f64| {
        cubic(
            ce("neck"),
            c_cb_lo,
            Point2::new(cx0 + 0.5 * w, cy0),
            Point2::new(cx0 + 0.85 * w, cy0 + 0.3 * rise),
            Point2::new(cx0 + w, cy0 + rise),
            8.0,
            MITER,
            "Collar Neck Seam",
        )
    };
    let w = super::solve_increasing(|w| edge_total_length(&neck_seam(w)), neck_half, 50.0, 800.0);
    let ns = neck_seam(w);
    let c_front_lo = ns.end();
    let c_front_hi = Point2::new(cx0 + w - 0.25 * collar_h, cy0 + rise + 0.85 * collar_h);
    let collar_edges = vec![
        ns,
        cubic(
            ce("front"),
            c_front_lo,
            Point2::new(cx0 + w + 0.12 * collar_h, cy0 + rise + 0.35 * collar_h),
            Point2::new(cx0 + w + 0.05 * collar_h, cy0 + rise + 0.8 * collar_h),
            c_front_hi,
            8.0,
            MITER,
            "Collar Front Edge",
        ),
        cubic(
            ce("top"),
            c_front_hi,
            Point2::new(cx0 + 0.75 * w, cy0 + collar_h + 0.3 * rise),
            Point2::new(cx0 + 0.4 * w, cy0 + collar_h),
            c_cb_hi,
            8.0,
            MITER,
            "Collar Top Edge",
        ),
        line(ce("cb"), c_cb_hi, c_cb_lo, 0.0, CornerRule::Square, "Center Back (Fold)"),
    ];
    let c_neck = collar_edges[0].id;
    let mut collar = base_piece(
        id("piece:collar"),
        "Collar Stand",
        "SH-K05",
        2,
        collar_edges,
        Some(3),
        (
            Point2::new(cx0 + 0.4 * w, cy0 + 4.0),
            Point2::new(cx0 + 0.4 * w, cy0 + collar_h - 4.0),
        ),
        ArrangementZone::FlatCustom,
    );
    collar.notches.push(super::notch(
        id("collar:notch:shoulder"),
        0,
        &collar.seam_loop.edges[0],
        edge_total_length(&back.piece.seam_loop.edges[4]) / neck_half,
        NotchStyle::Slit,
        1,
    ));

    // --- Turn-down collar, cut 2 on the fold at centre back ---
    // Its neck edge is the stand's top edge (same curve, run from centre back), so the two always
    // match; the collar point extends past the stand's front end.
    let fall_h = sclamp(param(vals, "sh_collar_fall", collar_h + 14.0), 0.0, 120.0);
    let fall = (fall_h >= 15.0).then(|| {
        let fall_h = fall_h.max(collar_h + 4.0);
        let point = sclamp(param(vals, "sh_collar_point", 22.0), 0.0, 80.0);
        let top = &collar.seam_loop.edges[2];
        let crate::model::CurveSegment::Cubic { c1, c2, end } = top.segment else {
            unreachable!("the stand's top edge is a cubic")
        };
        let off = Point2::new(0.0, -(c_front_hi.y - cy0) - fall_h - 70.0);
        let fe = |s: &str| id(&format!("collar_fall:edge:{s}"));
        let (n0, n1) = (end.add(off), top.start.add(off));
        let neck = cubic(fe("neck"), n0, c2.add(off), c1.add(off), n1, 8.0, MITER, "Collar Neck Seam (Stand)");
        let tip = Point2::new(n1.x + point, n1.y + fall_h + 8.0);
        let cb_top = Point2::new(n0.x, n0.y + fall_h);
        let edges = vec![
            neck,
            line(fe("front"), n1, tip, 8.0, MITER, "Collar Front Edge"),
            cubic(
                fe("outer"),
                tip,
                Point2::new(tip.x - 0.35 * (tip.x - cb_top.x), tip.y - 0.2 * (tip.y - cb_top.y)),
                Point2::new(cb_top.x + 0.3 * (tip.x - cb_top.x), cb_top.y),
                cb_top,
                8.0,
                MITER,
                "Collar Outer Edge",
            ),
            line(fe("cb"), cb_top, n0, 0.0, CornerRule::Square, "Center Back (Fold)"),
        ];
        let neck_id = edges[0].id;
        let gx = n0.x + 0.4 * (n1.x - n0.x);
        let piece = base_piece(
            id("piece:collar_fall"),
            "Collar",
            "SH-K07",
            2,
            edges,
            Some(3),
            (Point2::new(gx, n0.y + 6.0), Point2::new(gx, n0.y + fall_h - 6.0)),
            ArrangementZone::FlatCustom,
        );
        (piece, neck_id)
    });
    let c_top = collar.seam_loop.edges[2].id;

    let mut bindings = vec![
        binding(
            id("binding:shoulder"),
            "Shoulder Seam (Front <-> Back)",
            (id("iface:front_shoulder"), "Front Shoulder", vec![eref(fid, front.shoulder, 1)]),
            (id("iface:back_shoulder"), "Back Shoulder", vec![eref(bid, back.shoulder, 1)]),
            EaseSpec::Exact,
            SeamType::FlatFelled,
            -2.0,
            2.0,
        ),
        binding(
            id("binding:side"),
            "Side Seam (Front <-> Back)",
            (id("iface:front_side"), "Front Side", vec![eref(fid, front.side, 1)]),
            (id("iface:back_side"), "Back Side", vec![eref(bid, back.side, 1)]),
            EaseSpec::Exact,
            SeamType::FlatFelled,
            -2.0,
            2.0,
        ),
        binding(
            id("binding:armhole_sleeve"),
            "Body Armhole [F+B] <-> Sleeve Cap",
            (
                id("iface:body_armhole"),
                "Body Armhole",
                vec![eref(fid, front.armhole, 1), eref(bid, back.armhole, -1)],
            ),
            (id("iface:sleeve_cap"), "Sleeve Cap", vec![eref(sid, s_fc, -1), eref(sid, s_bc, -1)]),
            EaseSpec::EaseMm { mm: cap_ease },
            SeamType::FlatFelled,
            -5.0,
            40.0,
        ),
        binding(
            id("binding:cuff"),
            "Cuff <-> Sleeve Hem (gathered)",
            (id("iface:cuff"), "Cuff Seam", vec![eref(cuff.id, cuff_seam, -1)]),
            (
                id("iface:sleeve_hem"),
                "Sleeve Hem (either side of the placket)",
                vec![eref(sid, s_hem_b, 1), eref(sid, s_hem_f, 1)],
            ),
            EaseSpec::EaseMm { mm: sleeve_opening - cuff_len },
            SeamType::Gathered,
            -5.0,
            2.0 * bh,
        ),
        binding(
            id("binding:cuff_ring"),
            "Cuff Ends (buttoned)",
            (id("iface:cuff_end_a"), "Buttonhole End", vec![eref(cuff.id, cuff_end_a, 1)]),
            (id("iface:cuff_end_b"), "Button End", vec![eref(cuff.id, cuff_end_b, -1)]),
            EaseSpec::Exact,
            SeamType::Plain,
            -2.0,
            2.0,
        ),
        binding(
            id("binding:placket"),
            "Placket <-> Sleeve Slit",
            (id("iface:placket"), "Placket Seam", vec![eref(placket.piece.id, placket.seam, 1)]),
            (
                id("iface:sleeve_slit"),
                "Sleeve Slit",
                vec![eref(sid, s_slit_a, 1), eref(sid, s_slit_b, 1)],
            ),
            EaseSpec::Exact,
            SeamType::Plain,
            -2.0,
            2.0,
        ),
        binding(
            id("binding:collar"),
            "Neckline [F+B] <-> Collar Stand",
            (
                id("iface:neckline"),
                "Neckline (CB to front edge)",
                vec![eref(bid, back.neckline, -1), eref(fid, front.neckline, 1)],
            ),
            (id("iface:collar_neck"), "Collar Neck Seam", vec![eref(collar.id, c_neck, 1)]),
            EaseSpec::Exact,
            SeamType::Plain,
            -3.0,
            3.0,
        ),
    ];
    let mut pieces = vec![front.piece, back.piece, sleeve, cuff, placket.piece, collar];
    if let Some((fall_piece, fall_neck)) = fall {
        let mut b = binding(
            id("binding:collar_fall"),
            "Collar Stand <-> Collar (turned)",
            (id("iface:collar_stand_top"), "Stand Top Edge", vec![eref(pieces[5].id, c_top, -1)]),
            (id("iface:collar_fall_neck"), "Collar Neck Seam", vec![eref(fall_piece.id, fall_neck, 1)]),
            EaseSpec::Exact,
            SeamType::Plain,
            -2.0,
            2.0,
        );
        b.fold = SeamFold::Turned;
        bindings.push(b);
        pieces.push(fall_piece);
    }
    (pieces, StitchingGraph { bindings })
}
