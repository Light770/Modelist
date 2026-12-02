//! Skirts: circle skirt (quarter to full circle) and pencil skirt.
//!
//! Drafting follows the FreeSewing Sandy (circle) and Penelope (pencil) skirts (MIT, see
//! `NOTICE`), redrafted on Modelist's measurements.
//!
//! Circle skirt: the waist radius is solved from the waist and the fullness (`cs_fullness`,
//! 0.25 to 1 of a full circle), so the waist seam is exact for any fullness. Front on the fold,
//! back cut 2 with a centre back zip, folded waistband.
//!
//! Pencil skirt: front on the fold with one dart per side, back cut 2 with a dart, a centre back
//! zip and a walking vent. The waist suppression (hip minus waist) is shared between the side
//! seam and the darts; the waistband is bound with the dart intake as ease.

use super::knit_top::{base_piece, folded_band};
use super::{binding, cubic, eref, line, notch, param, sclamp, var, MITER};
use crate::curve::{edge_total_length, eval_edge_point};
use crate::model::{
    det_id, ArrangementZone, BodyMeasurements, CornerRule, DartCapStyle, DartEntity, DartFoldDir,
    DrillHole, EaseSpec, EaseTable, InternalLine, NotchStyle, ParametricVar, PatternPiece, Point2,
    SeamType, StitchingGraph,
};
use std::collections::HashMap;

pub const CIRCLE_ID: &str = "circle_skirt";
pub const PENCIL_ID: &str = "pencil_skirt";

pub fn circle_variables() -> Vec<ParametricVar> {
    vec![
        var("cs_fullness", "0.5", "Share of a full circle (0.25 quarter, 0.5 half, 1 full)"),
        var("cs_waist_ease", "10", "Waist ease (mm)"),
        var("cs_length", "skirt_len + 60", "Skirt length below the waistband (mm)"),
        var("cs_waistband_h", "35", "Finished waistband height (mm)"),
        var("cs_hem_sa", "12", "Narrow hem allowance for the curved hem (mm)"),
    ]
}

pub fn pencil_variables() -> Vec<ParametricVar> {
    vec![
        var("ps_waist_ease", "10", "Waist ease (mm)"),
        var("ps_hip_ease", "40", "Hip ease (mm)"),
        var("ps_length", "skirt_len", "Skirt length below the waistband (mm)"),
        var("ps_hem_taper", "20", "Side seam taper at the hem, per side (mm)"),
        var("ps_side_share", "0.5", "Share of the waist suppression taken at the side seam"),
        var("ps_front_dart_len", "90", "Front dart length (mm)"),
        var("ps_back_dart_len", "135", "Back dart length (mm)"),
        var("ps_vent_h", "180", "Back vent height above the hem (mm)"),
        var("ps_vent_w", "40", "Back vent extension width (mm)"),
        var("ps_waistband_h", "35", "Finished waistband height (mm)"),
    ]
}

/// One cubic approximating a circular arc of `sweep` radians (sweep <= pi/2) around `o`,
/// from angle `a0` to `a0 + sweep` (negative sweep runs clockwise).
fn arc(o: Point2, rad: f64, a0: f64, sweep: f64) -> (Point2, Point2, Point2, Point2) {
    let k = 4.0 / 3.0 * (sweep / 4.0).tan() * rad;
    let a1 = a0 + sweep;
    let p0 = Point2::new(o.x + rad * a0.cos(), o.y + rad * a0.sin());
    let p3 = Point2::new(o.x + rad * a1.cos(), o.y + rad * a1.sin());
    let c1 = Point2::new(p0.x - k * a0.sin(), p0.y + k * a0.cos());
    let c2 = Point2::new(p3.x + k * a1.sin(), p3.y - k * a1.cos());
    (p0, c1, c2, p3)
}

pub fn build_circle(
    m: &BodyMeasurements,
    _ease: &EaseTable,
    vals: &HashMap<String, f64>,
) -> (Vec<PatternPiece>, StitchingGraph) {
    let id = |s: &str| det_id(&format!("{CIRCLE_ID}:{s}"));
    let fullness = sclamp(param(vals, "cs_fullness", 0.5), 0.25, 1.0);
    let waist_ease = sclamp(param(vals, "cs_waist_ease", 10.0), -20.0, 120.0);
    let len = sclamp(param(vals, "cs_length", m.skirt_len_mm + 60.0), 200.0, 1300.0);
    let wb_h = sclamp(param(vals, "cs_waistband_h", 35.0), 15.0, 100.0);
    let hem_sa = sclamp(param(vals, "cs_hem_sa", 12.0), 5.0, 40.0);

    let waist = (m.waist_mm + waist_ease).max(400.0);
    let theta = 2.0 * std::f64::consts::PI * fullness;
    let r = waist / theta;
    let big_r = r + len;
    let phi = theta / 4.0;
    let down = -std::f64::consts::FRAC_PI_2;

    let panel = |tag: &str, x0: f64| {
        let is_front = tag == "front";
        let e = |s: &str| id(&format!("{tag}:edge:{s}"));
        let o = Point2::new(x0, big_r);
        let (h0, hc1, hc2, h1) = arc(o, big_r, down, phi);
        let (w1, wc1, wc2, w0) = arc(o, r, down + phi, -phi);
        let side_name = if is_front { "Front" } else { "Back" };
        let edges = vec![
            cubic(e("hem"), h0, hc1, hc2, h1, hem_sa, CornerRule::FoldedHem, &format!("{side_name} Hem")),
            line(e("side"), h1, w1, 15.0, MITER, &format!("{side_name} Side Seam")),
            cubic(e("waist"), w1, wc1, wc2, w0, 10.0, MITER, &format!("{side_name} Waist")),
            if is_front {
                line(e("cf"), w0, h0, 0.0, CornerRule::Square, "Center Front (Fold)")
            } else {
                line(e("cb"), w0, h0, 15.0, CornerRule::Square, "Center Back (Zip)")
            },
        ];
        let ids = (edges[1].id, edges[2].id);
        let mut p = base_piece(
            id(&format!("piece:{tag}")),
            &format!("{side_name} Circle Skirt"),
            if is_front { "CS-F01" } else { "CS-B02" },
            if is_front { 1 } else { 2 },
            edges,
            if is_front { Some(3) } else { None },
            (Point2::new(x0 + 30.0, 60.0), Point2::new(x0 + 30.0, len - 60.0)),
            if is_front { ArrangementZone::FrontSkirt } else { ArrangementZone::BackSkirt },
        );
        p.grainline.rotation_mode = crate::model::GrainRotationMode::TwoWay;
        p.internal_lines.push(InternalLine {
            id: id(&format!("{tag}:line:bias")),
            label: "Bias (drops most here)".into(),
            pts: {
                let a = down + phi * 0.5;
                vec![
                    Point2::new(o.x + (r + 20.0) * a.cos(), o.y + (r + 20.0) * a.sin()),
                    Point2::new(o.x + (big_r - 20.0) * a.cos(), o.y + (big_r - 20.0) * a.sin()),
                ]
            },
            dashed: true,
        });
        (p, ids, big_r * phi.sin())
    };

    let (front, (f_side, f_waist), fw) = panel("front", 0.0);
    let (back, (b_side, b_waist), _) = panel("back", fw.max(r) + 160.0);
    let half_waist = edge_total_length(&front.seam_loop.edges[2]) + edge_total_length(&back.seam_loop.edges[2]);
    let band = folded_band(
        &id,
        "waistband",
        "Waistband",
        "CS-W03",
        Point2::new(0.0, -2.0 * wb_h - 140.0),
        half_waist,
        wb_h,
        true,
        1,
        "Waistband Seam",
        "Shell",
    );
    let (fid, bid) = (front.id, back.id);
    let bindings = vec![
        binding(
            id("binding:side"),
            "Side Seam (Front <-> Back)",
            (id("iface:front_side"), "Front Side", vec![eref(fid, f_side, 1)]),
            (id("iface:back_side"), "Back Side", vec![eref(bid, b_side, 1)]),
            EaseSpec::Exact,
            SeamType::Overlock,
            -2.0,
            2.0,
        ),
        binding(
            id("binding:waistband"),
            "Skirt Waist [F+B] <-> Waistband",
            (
                id("iface:waist"),
                "Skirt Waist (CF to CB)",
                vec![eref(fid, f_waist, -1), eref(bid, b_waist, 1)],
            ),
            (id("iface:waistband"), "Waistband Seam", vec![eref(band.piece.id, band.seam, 1)]),
            EaseSpec::Exact,
            SeamType::Overlock,
            -3.0,
            3.0,
        ),
    ];
    (vec![front, back, band.piece], StitchingGraph { bindings })
}

pub fn build_pencil(
    m: &BodyMeasurements,
    _ease: &EaseTable,
    vals: &HashMap<String, f64>,
) -> (Vec<PatternPiece>, StitchingGraph) {
    let id = |s: &str| det_id(&format!("{PENCIL_ID}:{s}"));
    let waist_ease = sclamp(param(vals, "ps_waist_ease", 10.0), -20.0, 120.0);
    let hip_ease = sclamp(param(vals, "ps_hip_ease", 40.0), 0.0, 200.0);
    let len = sclamp(param(vals, "ps_length", m.skirt_len_mm), 300.0, 1200.0);
    let taper = sclamp(param(vals, "ps_hem_taper", 20.0), -40.0, 60.0);
    let side_share = sclamp(param(vals, "ps_side_share", 0.5), 0.2, 0.9);
    let wb_h = sclamp(param(vals, "ps_waistband_h", 35.0), 15.0, 100.0);
    let hip_drop = sclamp(m.waist_to_hip_mm, 120.0, len - 120.0);
    let y_hip = len - hip_drop;
    let vent_h = sclamp(param(vals, "ps_vent_h", 180.0), 0.0, (y_hip - 60.0).max(0.0));
    let vent_w = sclamp(param(vals, "ps_vent_w", 40.0), 20.0, 80.0);
    let q_hip = (m.hip_mm.max(m.waist_mm) + hip_ease) / 4.0;
    let q_waist = (m.waist_mm + waist_ease) / 4.0;
    let supp = (q_hip - q_waist).max(0.0);
    // The side seam takes the same share on front and back, so the two side seams have the
    // same curve and sew exactly; the darts take the rest (front a little wider than the back,
    // as in the A-line block, through the +-10 mm balance).
    let dart = sclamp(supp * (1.0 - side_share), 0.0, 45.0);
    let side_take = (supp - dart).max(0.0);

    struct Built {
        piece: PatternPiece,
        side_lo: uuid::Uuid,
        side_hi: uuid::Uuid,
        waist: uuid::Uuid,
        waist_len: f64,
        width: f64,
    }

    let panel = |tag: &str, x0: f64, bal: f64, dart: f64, dart_len: f64| -> Built {
        let is_front = tag == "front";
        let side_name = if is_front { "Front" } else { "Back" };
        let e = |s: &str| id(&format!("{tag}:edge:{s}"));
        let hip_w = q_hip + bal;
        let waist_w = hip_w - side_take;
        let hem_w = hip_w - taper;
        let raise = 10.0;
        let p_hem_side = Point2::new(x0 + hem_w, 0.0);
        let p_hip = Point2::new(x0 + hip_w, y_hip);
        let p_waist_side = Point2::new(x0 + waist_w, len + raise);
        let p_waist_c = Point2::new(x0, len);
        let lo_dir = p_hip.sub(p_hem_side).normalized();
        let span = (len + raise - y_hip).max(20.0);
        let mut edges = Vec::new();
        let hem_start = if is_front || vent_h <= 0.0 {
            Point2::new(x0, 0.0)
        } else {
            Point2::new(x0 - vent_w, 0.0)
        };
        edges.push(line(e("hem"), hem_start, p_hem_side, 35.0, CornerRule::FoldedHem, &format!("{side_name} Hem")));
        edges.push(line(e("side_lo"), p_hem_side, p_hip, 15.0, MITER, &format!("{side_name} Side Seam")));
        edges.push(cubic(
            e("side_hi"),
            p_hip,
            p_hip.add(lo_dir.scale(0.45 * span)),
            p_waist_side.add(Point2::new(0.0, -0.3 * span)),
            p_waist_side,
            15.0,
            MITER,
            &format!("{side_name} Side Seam (Hip Curve)"),
        ));
        edges.push(cubic(
            e("waist"),
            p_waist_side,
            Point2::new(x0 + waist_w * 0.65, len + raise * 0.3),
            Point2::new(x0 + waist_w * 0.32, len),
            p_waist_c,
            10.0,
            MITER,
            &format!("{side_name} Waist"),
        ));
        if is_front {
            edges.push(line(e("cf"), p_waist_c, Point2::new(x0, 0.0), 0.0, CornerRule::Square, "Center Front (Fold)"));
        } else if vent_h > 0.0 {
            let v_top = Point2::new(x0, vent_h + vent_w);
            let v_corner = Point2::new(x0 - vent_w, vent_h);
            edges.push(line(e("cb"), p_waist_c, v_top, 15.0, MITER, "Center Back (Zip)"));
            edges.push(line(e("vent_top"), v_top, v_corner, 15.0, MITER, "Vent Top"));
            edges.push(line(e("vent"), v_corner, hem_start, 15.0, CornerRule::Square, "Vent Extension"));
        } else {
            edges.push(line(e("cb"), p_waist_c, Point2::new(x0, 0.0), 15.0, CornerRule::Square, "Center Back (Zip)"));
        }
        let (side_lo, side_hi, waist) = (edges[1].id, edges[2].id, edges[3].id);
        let waist_len = edge_total_length(&edges[3]);
        let side_notch = notch(id(&format!("{tag}:notch:side")), 1, &edges[1], 0.5, NotchStyle::Slit, 1);
        let dart_mid = eval_edge_point(&edges[3], 0.5);
        let apex = Point2::new(dart_mid.x, len - dart_len);
        let half = (dart / waist_len.max(1.0)) * 0.5;
        let waist_edge_id = edges[3].id;
        let mut p = base_piece(
            id(&format!("piece:{tag}")),
            &format!("{side_name} Pencil Skirt"),
            if is_front { "PS-F01" } else { "PS-B02" },
            if is_front { 1 } else { 2 },
            edges,
            if is_front { Some(4) } else { None },
            (
                Point2::new(x0 + hip_w * 0.45, 80.0),
                Point2::new(x0 + hip_w * 0.45, (len - dart_len - 30.0).max(160.0)),
            ),
            if is_front { ArrangementZone::FrontSkirt } else { ArrangementZone::BackSkirt },
        );
        p.notches.push(side_notch);
        if dart > 1.0 {
            p.darts.push(DartEntity {
                id: id(&format!("{tag}:dart:waist")),
                name: format!("{side_name} Waist Dart"),
                apex,
                edge_idx: 3,
                edge_id: Some(waist_edge_id),
                leg_a_t: 0.5 - half,
                leg_b_t: 0.5 + half,
                intake_mm: dart,
                fold_dir: if is_front { DartFoldDir::TowardCf } else { DartFoldDir::TowardCb },
                cap_style: DartCapStyle::FoldedReflection,
            });
            p.drill_holes.push(DrillHole {
                id: id(&format!("{tag}:drill:dart")),
                pos: apex,
                radius_mm: 2.0,
                label: format!("{side_name} Dart Tip"),
            });
        }
        p.internal_lines.push(InternalLine {
            id: id(&format!("{tag}:line:hip")),
            label: "Hip Line".into(),
            pts: vec![Point2::new(x0, y_hip), Point2::new(x0 + hip_w, y_hip)],
            dashed: true,
        });
        Built { piece: p, side_lo, side_hi, waist, waist_len, width: hip_w.max(hem_w) }
    };

    let f_len = sclamp(param(vals, "ps_front_dart_len", 90.0), 40.0, hip_drop - 10.0);
    let b_len = sclamp(param(vals, "ps_back_dart_len", 135.0), 40.0, hip_drop + 20.0);
    let front = panel("front", 0.0, 10.0, dart, f_len);
    let back = panel("back", front.width + 140.0 + vent_w, -10.0, dart, b_len);
    let band_len = (m.waist_mm + waist_ease) / 2.0;
    let band = folded_band(
        &id,
        "waistband",
        "Waistband",
        "PS-W03",
        Point2::new(0.0, -2.0 * wb_h - 140.0),
        band_len,
        wb_h,
        true,
        1,
        "Waistband Seam",
        "Shell",
    );
    let (fid, bid) = (front.piece.id, back.piece.id);
    let intake = front.waist_len + back.waist_len - band_len;
    let bindings = vec![
        binding(
            id("binding:side_lo"),
            "Side Seam, Hem to Hip (Front <-> Back)",
            (id("iface:front_side_lo"), "Front Side", vec![eref(fid, front.side_lo, 1)]),
            (id("iface:back_side_lo"), "Back Side", vec![eref(bid, back.side_lo, 1)]),
            EaseSpec::Exact,
            SeamType::Overlock,
            -2.0,
            2.0,
        ),
        binding(
            id("binding:side_hi"),
            "Side Seam, Hip to Waist (Front <-> Back)",
            (id("iface:front_side_hi"), "Front Hip Curve", vec![eref(fid, front.side_hi, 1)]),
            (id("iface:back_side_hi"), "Back Hip Curve", vec![eref(bid, back.side_hi, 1)]),
            EaseSpec::Exact,
            SeamType::Overlock,
            -2.0,
            2.0,
        ),
        binding(
            id("binding:waistband"),
            "Waistband <-> Skirt Waist [F+B]",
            (id("iface:waistband"), "Waistband Seam", vec![eref(band.piece.id, band.seam, 1)]),
            (
                id("iface:waist"),
                "Skirt Waist (CF to CB)",
                vec![eref(fid, front.waist, -1), eref(bid, back.waist, 1)],
            ),
            EaseSpec::EaseMm { mm: intake },
            SeamType::Overlock,
            -10.0,
            300.0,
        ),
    ];
    (vec![front.piece, back.piece, band.piece], StitchingGraph { bindings })
}
