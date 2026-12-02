//! Knit tops from one parametric draft: tank, crew-neck sweatshirt and pullover hoodie.
//!
//! Proportions follow the FreeSewing body block and its knit tops (Aaron, Sven, Hugo; MIT,
//! see `NOTICE`), redrafted for Modelist's relaxed defaults: a slightly dropped shoulder,
//! generous chest ease, and every style choice exposed as an editable variable.
//!
//! Pieces
//! - Tank: front and back on the fold, folded hem, neck binding and armhole bindings.
//! - Sweatshirt: front and back on the fold, set-in low-cap sleeve, neck rib, hem band, cuffs.
//! - Hoodie: as the sweatshirt, with a two-piece hood in place of the neck rib.
//!
//! Construction notes
//! - Body edges keep the boxy tee order (hem, side, armhole, shoulder, neckline, fold), and the
//!   sleeve keeps the 3D sleeve layout (hem, back underarm, back cap, front cap, front
//!   underarm), so the Fit Room closes the sleeve tube.
//! - The cap height is solved so the cap equals the armhole plus `kt_cap_ease`.
//! - Ribs are drafted at their stretched-in length (`kt_rib_ratio`) and bound with that ratio as
//!   ease, so they follow edits to the edge they finish. Bands and cuffs are drafted at their
//!   finished height; the fold edge's allowance is the inner layer, so the cutline is the full
//!   double-height band while the 3D fit shows the band at its real height.

use super::{binding, cubic, eref, line, notch, param, sclamp, solve_increasing, var, MITER};
use crate::curve::edge_total_length;
use crate::model::{
    det_id, ArrangementZone, BodyMeasurements, ClosedPolyCurve, CornerRule, EaseSpec, EaseTable,
    GrainRotationMode, GrainlineSpec, HemSpec, InternalLine, NotchStyle, ParametricVar, PatternPiece,
    Point2, PolyEdge, SeamBinding, SeamType, StitchingGraph,
};
use std::collections::HashMap;
use uuid::Uuid;

pub const TANK_ID: &str = "tank_top";
pub const SWEAT_ID: &str = "crew_sweatshirt";
pub const HOODIE_ID: &str = "pullover_hoodie";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KnitStyle {
    Tank,
    Sweatshirt,
    Hoodie,
}

impl KnitStyle {
    pub fn template_id(self) -> &'static str {
        match self {
            KnitStyle::Tank => TANK_ID,
            KnitStyle::Sweatshirt => SWEAT_ID,
            KnitStyle::Hoodie => HOODIE_ID,
        }
    }

    fn code(self) -> &'static str {
        match self {
            KnitStyle::Tank => "TK",
            KnitStyle::Sweatshirt => "SW",
            KnitStyle::Hoodie => "HD",
        }
    }
}

/// Style defaults (single source for the variables and the build fallbacks).
struct Defaults {
    chest_ease: f64,
    len_add: f64,
    drop: f64,
    slope: f64,
    arm_add: f64,
    neck_add: f64,
    front_neck: f64,
    back_neck: f64,
}

fn defaults(style: KnitStyle) -> Defaults {
    match style {
        KnitStyle::Tank => Defaults {
            chest_ease: 100.0,
            len_add: 250.0,
            drop: 0.0,
            slope: 18.0,
            arm_add: 75.0,
            neck_add: 30.0,
            front_neck: 125.0,
            back_neck: 55.0,
        },
        KnitStyle::Sweatshirt => Defaults {
            chest_ease: 220.0,
            len_add: 250.0,
            drop: 70.0,
            slope: 13.0,
            arm_add: 45.0,
            neck_add: 0.0,
            front_neck: 75.0,
            back_neck: 22.0,
        },
        KnitStyle::Hoodie => Defaults {
            chest_ease: 240.0,
            len_add: 270.0,
            drop: 80.0,
            slope: 13.0,
            arm_add: 50.0,
            neck_add: 10.0,
            front_neck: 85.0,
            back_neck: 22.0,
        },
    }
}

fn n(v: f64) -> String {
    format!("{v}")
}

pub fn default_variables(style: KnitStyle) -> Vec<ParametricVar> {
    let d = defaults(style);
    let mut v = vec![
        var("kt_chest_ease", &n(d.chest_ease), "Chest ease over the body bust/chest (mm)"),
        var(
            "kt_half_width",
            "(bust + kt_chest_ease) / 4",
            "Front and back width at the underarm (mm)",
        ),
        var(
            "kt_body_len",
            &format!("back_waist_len + {}", d.len_add),
            "Finished length, high point shoulder to hem (mm)",
        ),
        var("kt_shoulder_slope", &n(d.slope), "Shoulder seam slope (degrees)"),
        var(
            "kt_armhole_depth",
            &format!("armscye_depth + {}", d.arm_add),
            "Armhole depth below the shoulder point (mm)",
        ),
        var(
            "kt_neck_width",
            &format!("bust * 0.075 + {}", 28.0 + d.neck_add),
            "Half neck width, centre front to side neck point (mm)",
        ),
        var("kt_front_neck_drop", &n(d.front_neck), "Front neck depth below the side neck point (mm)"),
        var("kt_back_neck_drop", &n(d.back_neck), "Back neck depth below the side neck point (mm)"),
    ];
    match style {
        KnitStyle::Tank => {
            v.push(var("kt_strap_width", "55", "Shoulder strap width (mm)"));
            v.push(var("kt_binding_ratio", "0.9", "Binding length as a share of the edge it finishes"));
            v.push(var("kt_binding_h", "12", "Finished binding width (mm)"));
        }
        KnitStyle::Sweatshirt | KnitStyle::Hoodie => {
            v.push(var(
                "kt_shoulder_drop",
                &n(d.drop),
                "Shoulder extension past the natural shoulder, per side (mm)",
            ));
            v.push(var(
                "kt_sleeve_len",
                "sleeve_len - kt_shoulder_drop - kt_cuff_h + 25",
                "Sleeve length from the shoulder point to the cuff seam (mm)",
            ));
            v.push(var("kt_bicep_ease", "150", "Bicep ease (mm)"));
            v.push(var(
                "kt_sleeve_opening",
                "(bicep + kt_bicep_ease) * 0.6",
                "Sleeve circumference at the cuff seam (mm)",
            ));
            v.push(var("kt_cap_ease", "4", "Sleeve cap ease into the armhole (mm)"));
            v.push(var("kt_rib_ratio", "0.85", "Hem band length as a share of the hem"));
            v.push(var("kt_band_h", "65", "Finished hem band height (mm)"));
            v.push(var("kt_cuff_len", "wrist * 1.3", "Cuff circumference (mm)"));
            v.push(var("kt_cuff_h", "65", "Finished cuff height (mm)"));
        }
    }
    match style {
        KnitStyle::Sweatshirt => {
            v.push(var("kt_neck_rib_ratio", "0.85", "Neck rib length as a share of the neckline"));
            v.push(var("kt_neck_rib_h", "22", "Finished neck rib height (mm)"));
        }
        KnitStyle::Hoodie => {
            v.push(var("kt_hood_height", "345", "Hood height, neck seam to crown along the opening (mm)"));
            v.push(var("kt_hood_depth", "250", "Hood depth, opening to back of head (mm)"));
        }
        KnitStyle::Tank => {}
    }
    v
}

/// A pattern piece with the defaults every builder repeats (cut 1, shell fabric, no trims).
#[allow(clippy::too_many_arguments)]
pub(crate) fn base_piece(
    id: Uuid,
    name: &str,
    code: &str,
    cut_quantity: u16,
    edges: Vec<PolyEdge>,
    mirror_fold_edge: Option<usize>,
    grain: (Point2, Point2),
    zone: ArrangementZone,
) -> PatternPiece {
    let mut seam_loop = ClosedPolyCurve::from_edges(edges);
    seam_loop.ensure_ccw();
    PatternPiece {
        id,
        name: name.into(),
        code: code.into(),
        cut_quantity,
        mirror_fold_edge,
        grainline: GrainlineSpec {
            start: grain.0,
            end: grain.1,
            rotation_mode: GrainRotationMode::OneWay,
        },
        seam_loop,
        cutouts: vec![],
        darts: vec![],
        internal_lines: vec![],
        drill_holes: vec![],
        notches: vec![],
        grade_deltas: vec![],
        visible: true,
        fabric_role: "Shell".into(),
        arrangement_zone: zone,
        drawstrings: vec![],
        zippers: vec![],
        buttons: vec![],
        belt_loops: vec![],
    }
}

/// Edge ids of a folded band (cut double height, folded along its length).
pub(crate) struct Band {
    pub piece: PatternPiece,
    /// The edge sewn to the garment.
    pub seam: Uuid,
    /// Ring ends (cut-2 ring bands only).
    pub end_a: Uuid,
    pub end_b: Uuid,
}

/// A folded band: `len` long, `h` finished height (cut `2 h`: the fold edge carries the
/// inner layer as a turned-back allowance). With `centre_fold` the band is
/// cut on the fold at centre front and has a centre back seam (neck ribs, hem bands); without
/// it the two ends are joined into a ring (cuffs, armhole bindings).
#[allow(clippy::too_many_arguments)]
pub(crate) fn folded_band(
    id: &dyn Fn(&str) -> Uuid,
    tag: &str,
    name: &str,
    code: &str,
    origin: Point2,
    len: f64,
    h: f64,
    centre_fold: bool,
    cut_quantity: u16,
    seam_label: &str,
    role: &str,
) -> Band {
    let e = |s: &str| id(&format!("{tag}:edge:{s}"));
    let p0 = origin;
    let p1 = Point2::new(origin.x + len, origin.y);
    let p2 = Point2::new(origin.x + len, origin.y + h);
    let p3 = Point2::new(origin.x, origin.y + h);
    // The free edge is the fold: its allowance is the inner layer (as deep as the band), turned
    // back like a hem. The cutline is the full double-height band, and the seamline (what the
    // 3D fit meshes) is the finished band.
    let mut fold = line(e("fold_edge"), p2, p3, h, CornerRule::FoldedHem, &format!("{name} Fold"));
    fold.hem = Some(HemSpec { depth_mm: h, fold_count: 1, turn_out: false });
    let edges = if centre_fold {
        vec![
            line(e("seam"), p0, p1, 8.0, MITER, seam_label),
            line(e("cb"), p1, p2, 8.0, MITER, "Center Back Seam"),
            fold,
            line(e("fold"), p3, p0, 0.0, CornerRule::Square, "Center Front (Fold)"),
        ]
    } else {
        vec![
            line(e("seam"), p0, p1, 8.0, MITER, seam_label),
            line(e("end_b"), p1, p2, 8.0, MITER, &format!("{name} Seam B")),
            fold,
            line(e("end_a"), p3, p0, 8.0, MITER, &format!("{name} Seam A")),
        ]
    };
    let (seam, end_b, end_a) = (edges[0].id, edges[1].id, edges[3].id);
    let mid = origin.x + len * 0.5;
    let mut piece = base_piece(
        id(&format!("piece:{tag}")),
        name,
        code,
        cut_quantity,
        edges,
        if centre_fold { Some(3) } else { None },
        (
            Point2::new(mid, origin.y + 4.0),
            Point2::new(mid, origin.y + h - 4.0),
        ),
        ArrangementZone::FlatCustom,
    );
    piece.fabric_role = role.into();
    Band { piece, seam, end_a, end_b }
}

/// Joins the two ends of a ring band.
pub(crate) fn ring_binding(id: &dyn Fn(&str) -> Uuid, tag: &str, band: &Band, label: &str) -> SeamBinding {
    let pid = band.piece.id;
    binding(
        id(&format!("binding:{tag}_ring")),
        label,
        (id(&format!("iface:{tag}_end_a")), "Seam A", vec![eref(pid, band.end_a, 1)]),
        (id(&format!("iface:{tag}_end_b")), "Seam B", vec![eref(pid, band.end_b, -1)]),
        EaseSpec::Exact,
        SeamType::Overlock,
        -2.0,
        2.0,
    )
}

/// A set-in sleeve in the 3D sleeve layout (hem, back underarm, back cap, front cap, front
/// underarm). The cap height is solved so the two cap halves together measure `cap_target`.
pub(crate) struct Sleeve {
    pub piece: PatternPiece,
    pub hem: Uuid,
    pub back_cap: Uuid,
    pub front_cap: Uuid,
}

/// `crest` is the top of the cap; `bh` / `oh` are the half widths at the bicep and the hem.
#[allow(clippy::too_many_arguments)]
pub(crate) fn set_in_sleeve(
    id: &dyn Fn(&str) -> Uuid,
    name: &str,
    code: &str,
    crest: Point2,
    cap_target: f64,
    bh: f64,
    oh: f64,
    sl_len: f64,
    hem: (f64, CornerRule, &str),
) -> Sleeve {
    let sl = |s: &str| id(&format!("sleeve:edge:{s}"));
    let (cx, y_cap) = (crest.x, crest.y);
    let cap_edges = |h: f64| -> (PolyEdge, PolyEdge) {
        let y_b = y_cap - h;
        let p2 = Point2::new(cx + bh, y_b);
        let p3 = Point2::new(cx, y_cap);
        let p4 = Point2::new(cx - bh, y_b);
        (
            cubic(
                sl("back_cap"),
                p2,
                Point2::new(cx + bh * 0.58, y_b + h * 0.22),
                Point2::new(cx + bh * 0.34, y_cap),
                p3,
                10.0,
                MITER,
                "Back Sleeve Cap",
            ),
            cubic(
                sl("front_cap"),
                p3,
                Point2::new(cx - bh * 0.34, y_cap),
                Point2::new(cx - bh * 0.58, y_b + h * 0.18),
                p4,
                10.0,
                MITER,
                "Front Sleeve Cap",
            ),
        )
    };
    let cap_len = |h: f64| {
        let (b, f) = cap_edges(h);
        edge_total_length(&b) + edge_total_length(&f)
    };
    let cap_h = solve_increasing(cap_len, cap_target, 8.0, sclamp(sl_len - 40.0, 20.0, 320.0));
    let y_bicep = y_cap - cap_h;
    let y_hem = y_cap - sl_len.max(cap_h + 40.0);
    let (back_cap, front_cap) = cap_edges(cap_h);
    let s_p0 = Point2::new(cx - oh, y_hem);
    let s_p1 = Point2::new(cx + oh, y_hem);
    let (bc_start, fc_end) = (back_cap.start, front_cap.end());
    let edges = vec![
        line(sl("hem"), s_p0, s_p1, hem.0, hem.1, hem.2),
        line(sl("back_underarm"), s_p1, bc_start, 10.0, MITER, "Back Underarm"),
        back_cap,
        front_cap,
        line(sl("front_underarm"), fc_end, s_p0, 10.0, MITER, "Front Underarm"),
    ];
    let (h_id, bc, fc) = (edges[0].id, edges[2].id, edges[3].id);
    let crest_notch = notch(id("sleeve:notch:crest"), 2, &edges[2], 0.995, NotchStyle::Castle, 1);
    let mut piece = base_piece(
        id("piece:sleeve"),
        name,
        code,
        2,
        edges,
        None,
        (
            Point2::new(cx, y_hem + 30.0),
            Point2::new(cx, (y_bicep - 10.0).max(y_hem + 60.0)),
        ),
        ArrangementZone::SleeveLeft,
    );
    piece.notches.push(crest_notch);
    piece.internal_lines.push(InternalLine {
        id: id("sleeve:line:bicep"),
        label: "Bicep Line".into(),
        pts: vec![Point2::new(cx - bh, y_bicep), Point2::new(cx + bh, y_bicep)],
        dashed: true,
    });
    Sleeve { piece, hem: h_id, back_cap: bc, front_cap: fc }
}

struct BodyEdges {
    hem: Uuid,
    side: Uuid,
    armhole: Uuid,
    shoulder: Uuid,
    neckline: Uuid,
}

pub fn build(
    style: KnitStyle,
    m: &BodyMeasurements,
    _ease: &EaseTable,
    vals: &HashMap<String, f64>,
) -> (Vec<PatternPiece>, StitchingGraph) {
    let tid = style.template_id();
    let code = style.code();
    let id = |s: &str| det_id(&format!("{tid}:{s}"));
    let d = defaults(style);
    let banded = style != KnitStyle::Tank;

    // --- Style parameters (DAG-evaluated; clamped so any input still drafts a valid pattern) ---
    let chest_ease = sclamp(param(vals, "kt_chest_ease", d.chest_ease), -40.0, 800.0);
    let hw = sclamp(param(vals, "kt_half_width", (m.bust_mm + chest_ease) / 4.0), 150.0, 900.0);
    let body_len = sclamp(
        param(vals, "kt_body_len", m.back_waist_len_mm + d.len_add),
        380.0,
        1300.0,
    );
    let band_h = if banded { sclamp(param(vals, "kt_band_h", 65.0), 20.0, 150.0) } else { 0.0 };
    let len = body_len - band_h;
    let slope = sclamp(param(vals, "kt_shoulder_slope", d.slope), 0.0, 30.0).to_radians();
    let neck_w = sclamp(
        param(vals, "kt_neck_width", m.bust_mm * 0.075 + 28.0 + d.neck_add),
        50.0,
        hw * 0.55,
    );
    let sh_x = if banded {
        let drop = sclamp(param(vals, "kt_shoulder_drop", d.drop), 0.0, 250.0);
        sclamp(m.shoulder_width_mm * 0.5 + drop, neck_w + 60.0, hw + 90.0)
    } else {
        let strap = sclamp(param(vals, "kt_strap_width", 55.0), 15.0, 160.0);
        sclamp(neck_w + strap, neck_w + 15.0, hw - 20.0)
    };
    let sh_rise = ((sh_x - neck_w) * slope.tan()).min(len * 0.25);
    let y_sh = len - sh_rise;
    let arm_depth = sclamp(
        param(vals, "kt_armhole_depth", m.armscye_depth_mm + d.arm_add),
        120.0,
        y_sh - 100.0,
    );
    let y_ua = y_sh - arm_depth;
    let f_neck = sclamp(
        param(vals, "kt_front_neck_drop", d.front_neck),
        25.0,
        (len - y_ua.max(0.0) - 40.0).min(260.0),
    );
    let b_neck = sclamp(param(vals, "kt_back_neck_drop", d.back_neck), 8.0, f_neck);

    let sh_dir = Point2::new(neck_w - sh_x, sh_rise).normalized();
    let down = Point2::new(-sh_dir.y, sh_dir.x);
    // How far the armhole scoops in at the underarm: little for a dropped shoulder, a lot for
    // a tank strap that sits well inside the chest line.
    let scoop = if banded {
        sclamp(
            0.12 * arm_depth + 0.5 * (hw - sh_x).max(0.0) - 0.4 * (sh_x - hw).max(0.0),
            6.0,
            70.0,
        )
    } else {
        sclamp(0.6 * (hw - sh_x) + 0.1 * arm_depth, 10.0, 0.9 * (hw - sh_x) + 20.0)
    };
    let hem_sa = if banded { 10.0 } else { 25.0 };
    let hem_rule = if banded { MITER } else { CornerRule::FoldedHem };

    let body = |tag: &str, x0: f64, neck_drop: f64| -> (PatternPiece, BodyEdges) {
        let is_front = tag == "front";
        let side_name = if is_front { "Front" } else { "Back" };
        let e = |s: &str| id(&format!("{tag}:edge:{s}"));
        let p0 = Point2::new(x0, 0.0);
        let p1 = Point2::new(x0 + hw, 0.0);
        let p2 = Point2::new(x0 + hw, y_ua);
        let p3 = Point2::new(x0 + sh_x, y_sh);
        let p4 = Point2::new(x0 + neck_w, len);
        let p5 = Point2::new(x0, len - neck_drop);
        let edges = vec![
            line(e("hem"), p0, p1, hem_sa, hem_rule, &format!("{side_name} Hem")),
            line(e("side"), p1, p2, 10.0, MITER, "Side Seam"),
            cubic(
                e("armhole"),
                p2,
                Point2::new(p2.x - scoop, p2.y),
                p3.add(down.scale(0.45 * arm_depth.min(if banded { arm_depth } else { 0.9 * (p3.y - p2.y) }))),
                p3,
                if banded { 10.0 } else { 6.0 },
                MITER,
                &format!("{side_name} Armhole"),
            ),
            line(e("shoulder"), p3, p4, 10.0, MITER, &format!("{side_name} Shoulder")),
            cubic(
                e("neckline"),
                p4,
                p4.add(down.scale(neck_drop * 0.5)),
                Point2::new(x0 + neck_w * 0.42, len - neck_drop),
                p5,
                if style == KnitStyle::Hoodie { 10.0 } else { 6.0 },
                MITER,
                &format!("{side_name} Neckline"),
            ),
            line(
                e("fold"),
                p5,
                p0,
                0.0,
                CornerRule::Square,
                if is_front { "Center Front (Fold)" } else { "Center Back (Fold)" },
            ),
        ];
        let ids = BodyEdges {
            hem: edges[0].id,
            side: edges[1].id,
            armhole: edges[2].id,
            shoulder: edges[3].id,
            neckline: edges[4].id,
        };
        let armhole_notch = notch(
            id(&format!("{tag}:notch:armhole")),
            2,
            &edges[2],
            0.42,
            NotchStyle::Slit,
            if is_front { 1 } else { 2 },
        );
        let grain_x = x0 + hw * 0.38;
        let mut piece = base_piece(
            id(&format!("piece:{tag}")),
            &format!("{side_name} Body"),
            &format!("{code}-{}0{}", if is_front { "F" } else { "B" }, if is_front { 1 } else { 2 }),
            1,
            edges,
            Some(5),
            (
                Point2::new(grain_x, 60.0),
                Point2::new(grain_x, (len - neck_drop - 40.0).max(160.0)),
            ),
            if is_front { ArrangementZone::FrontTorso } else { ArrangementZone::BackTorso },
        );
        if banded {
            piece.notches.push(armhole_notch);
        }
        piece.internal_lines.push(InternalLine {
            id: id(&format!("{tag}:line:chest")),
            label: "Chest Line".into(),
            pts: vec![Point2::new(x0, y_ua), Point2::new(x0 + hw, y_ua)],
            dashed: true,
        });
        (piece, ids)
    };

    let span = hw.max(sh_x);
    let x_back = span + 120.0;
    let (front, fe) = body("front", 0.0, f_neck);
    let (back, be) = body("back", x_back, b_neck);
    let (fid, bid) = (front.id, back.id);
    let armhole_len =
        edge_total_length(&front.seam_loop.edges[2]) + edge_total_length(&back.seam_loop.edges[2]);
    let neck_half =
        edge_total_length(&front.seam_loop.edges[4]) + edge_total_length(&back.seam_loop.edges[4]);
    let hem_half = 2.0 * hw;

    let mut bindings = vec![
        binding(
            id("binding:shoulder"),
            "Shoulder Seam (Front <-> Back)",
            (id("iface:front_shoulder"), "Front Shoulder", vec![eref(fid, fe.shoulder, 1)]),
            (id("iface:back_shoulder"), "Back Shoulder", vec![eref(bid, be.shoulder, 1)]),
            EaseSpec::Exact,
            SeamType::Overlock,
            -2.0,
            2.0,
        ),
        binding(
            id("binding:side"),
            "Side Seam (Front <-> Back)",
            (id("iface:front_side"), "Front Side", vec![eref(fid, fe.side, 1)]),
            (id("iface:back_side"), "Back Side", vec![eref(bid, be.side, 1)]),
            EaseSpec::Exact,
            SeamType::Overlock,
            -2.0,
            2.0,
        ),
    ];
    let mut pieces = vec![front, back];
    let x_extra = x_back + span + 140.0;
    let y_trims = -140.0;

    if style == KnitStyle::Tank {
        let ratio = sclamp(param(vals, "kt_binding_ratio", 0.9), 0.6, 1.0);
        let bh = sclamp(param(vals, "kt_binding_h", 12.0), 6.0, 40.0);
        let neck = folded_band(
            &id,
            "neck_binding",
            "Neck Binding",
            &format!("{code}-N03"),
            Point2::new(0.0, y_trims - 2.0 * bh),
            neck_half * ratio,
            bh,
            true,
            1,
            "Neck Seam",
            "Rib",
        );
        let arm = folded_band(
            &id,
            "arm_binding",
            "Armhole Binding",
            &format!("{code}-A04"),
            Point2::new(0.0, y_trims - 6.0 * bh - 60.0),
            armhole_len * ratio,
            bh,
            false,
            2,
            "Armhole Seam",
            "Rib",
        );
        bindings.push(binding(
            id("binding:neck"),
            "Neckline [F+B] <-> Neck Binding",
            (
                id("iface:neckline"),
                "Neckline (CF to CB)",
                vec![eref(fid, fe.neckline, -1), eref(bid, be.neckline, 1)],
            ),
            (id("iface:neck_binding"), "Neck Binding", vec![eref(neck.piece.id, neck.seam, 1)]),
            EaseSpec::EasePct { pct: (ratio - 1.0) * 100.0 },
            SeamType::Overlock,
            -(neck_half * 0.4),
            0.0,
        ));
        bindings.push(binding(
            id("binding:armhole"),
            "Armhole [F+B] <-> Armhole Binding",
            (
                id("iface:armhole"),
                "Armhole",
                vec![eref(fid, fe.armhole, 1), eref(bid, be.armhole, -1)],
            ),
            (id("iface:arm_binding"), "Armhole Binding", vec![eref(arm.piece.id, arm.seam, 1)]),
            EaseSpec::EasePct { pct: (ratio - 1.0) * 100.0 },
            SeamType::Overlock,
            -(armhole_len * 0.4),
            0.0,
        ));
        bindings.push(ring_binding(&id, "arm_binding", &arm, "Armhole Binding Ring Seam"));
        pieces.push(neck.piece);
        pieces.push(arm.piece);
        return (pieces, StitchingGraph { bindings });
    }

    // --- Sleeve: low cap solved against the armhole ---
    let cap_ease = sclamp(param(vals, "kt_cap_ease", 4.0), -10.0, 40.0);
    let cap_target = armhole_len + cap_ease;
    let bicep_ease = sclamp(param(vals, "kt_bicep_ease", 150.0), 20.0, 500.0);
    let bh = sclamp((m.bicep_mm + bicep_ease) / 2.0, 90.0, cap_target * 0.46);
    let opening = param(vals, "kt_sleeve_opening", (m.bicep_mm + bicep_ease) * 0.6);
    let oh = sclamp(opening / 2.0, 50.0, bh);
    let drop = sh_x - m.shoulder_width_mm * 0.5;
    let sl_len = sclamp(
        param(vals, "kt_sleeve_len", m.sleeve_len_mm - drop - 65.0 + 25.0),
        70.0,
        950.0,
    );
    let Sleeve { piece: sleeve, hem: s_hem, back_cap: s_bc, front_cap: s_fc } = set_in_sleeve(
        &id,
        "Sleeve",
        &format!("{code}-S03"),
        Point2::new(x_extra + bh, len),
        cap_target,
        bh,
        oh,
        sl_len,
        (10.0, MITER, "Sleeve Cuff Seam"),
    );
    let sid = sleeve.id;
    bindings.push(binding(
        id("binding:armhole_sleeve"),
        "Body Armhole [F+B] <-> Sleeve Cap",
        (
            id("iface:body_armhole"),
            "Body Armhole",
            vec![eref(fid, fe.armhole, 1), eref(bid, be.armhole, -1)],
        ),
        (id("iface:sleeve_cap"), "Sleeve Cap", vec![eref(sid, s_fc, -1), eref(sid, s_bc, -1)]),
        EaseSpec::EaseMm { mm: cap_ease },
        SeamType::Overlock,
        -5.0,
        15.0,
    ));
    pieces.push(sleeve);

    // --- Hem band and cuffs ---
    let rib_ratio = sclamp(param(vals, "kt_rib_ratio", 0.85), 0.6, 1.0);
    let band = folded_band(
        &id,
        "hem_band",
        "Hem Band",
        &format!("{code}-H04"),
        Point2::new(0.0, y_trims - 2.0 * band_h),
        hem_half * rib_ratio,
        band_h,
        true,
        1,
        "Hem Band Seam",
        "Rib",
    );
    bindings.push(binding(
        id("binding:hem_band"),
        "Hem Band <-> Body Hem [F+B]",
        (id("iface:hem_band"), "Hem Band Seam", vec![eref(band.piece.id, band.seam, 1)]),
        (
            id("iface:body_hem"),
            "Body Hem (CF to CB)",
            vec![eref(fid, fe.hem, 1), eref(bid, be.hem, -1)],
        ),
        EaseSpec::EasePct { pct: (1.0 / rib_ratio - 1.0) * 100.0 },
        SeamType::Overlock,
        0.0,
        hem_half,
    ));
    pieces.push(band.piece);

    let cuff_h = sclamp(param(vals, "kt_cuff_h", 65.0), 20.0, 160.0);
    let cuff_len = sclamp(param(vals, "kt_cuff_len", m.wrist_mm * 1.3), 140.0, 2.0 * oh);
    let cuff = folded_band(
        &id,
        "cuff",
        "Cuff",
        &format!("{code}-C05"),
        Point2::new(hem_half * rib_ratio + 120.0, y_trims - 2.0 * cuff_h),
        cuff_len,
        cuff_h,
        false,
        2,
        "Cuff Seam",
        "Rib",
    );
    bindings.push(binding(
        id("binding:cuff"),
        "Cuff <-> Sleeve Hem",
        (id("iface:cuff"), "Cuff Seam", vec![eref(cuff.piece.id, cuff.seam, 1)]),
        (id("iface:sleeve_hem"), "Sleeve Hem", vec![eref(sid, s_hem, -1)]),
        EaseSpec::EaseMm { mm: 2.0 * oh - cuff_len },
        SeamType::Overlock,
        -5.0,
        2.0 * oh,
    ));
    bindings.push(ring_binding(&id, "cuff", &cuff, "Cuff Ring Seam"));
    pieces.push(cuff.piece);

    if style == KnitStyle::Sweatshirt {
        let ratio = sclamp(param(vals, "kt_neck_rib_ratio", 0.85), 0.6, 1.0);
        let rh = sclamp(param(vals, "kt_neck_rib_h", 22.0), 8.0, 60.0);
        let rib = folded_band(
            &id,
            "neck_rib",
            "Neck Rib",
            &format!("{code}-R06"),
            Point2::new(0.0, y_trims - 4.0 * band_h - 2.0 * rh - 80.0),
            neck_half * ratio,
            rh,
            true,
            1,
            "Neck Seam",
            "Rib",
        );
        bindings.push(binding(
            id("binding:neck_rib"),
            "Neckline [F+B] <-> Neck Rib",
            (
                id("iface:neckline"),
                "Neckline (CF to CB)",
                vec![eref(fid, fe.neckline, -1), eref(bid, be.neckline, 1)],
            ),
            (id("iface:neck_rib"), "Neck Rib", vec![eref(rib.piece.id, rib.seam, 1)]),
            EaseSpec::EasePct { pct: (ratio - 1.0) * 100.0 },
            SeamType::Overlock,
            -(neck_half * 0.4),
            0.0,
        ));
        pieces.push(rib.piece);
    } else {
        // --- Hood (cut 2, joined at centre back): neck edge solved to the half neckline ---
        let hood_h = sclamp(param(vals, "kt_hood_height", 345.0), 200.0, 600.0);
        let hood_d = sclamp(param(vals, "kt_hood_depth", 250.0), 150.0, 450.0);
        let he = |s: &str| id(&format!("hood:edge:{s}"));
        let x0 = x_extra + 2.0 * bh + 160.0;
        let rise = (f_neck - b_neck).max(0.0) * 0.6;
        let neck_edge = |w: f64| {
            let a = Point2::new(x0, 0.0);
            let b = Point2::new(x0 + w, rise);
            cubic(
                he("neck"),
                a,
                Point2::new(x0 + 0.45 * w, -0.25 * rise - 6.0),
                Point2::new(x0 + 0.8 * w, rise * 0.7),
                b,
                10.0,
                MITER,
                "Hood Neck Seam",
            )
        };
        let w = solve_increasing(|w| edge_total_length(&neck_edge(w)), neck_half, 60.0, 600.0);
        let neck = neck_edge(w);
        let a = neck.start;
        let b = neck.end();
        let back_x = x0 + w.max(hood_d);
        let top = Point2::new(x0 + 0.3 * hood_d, hood_h);
        let cb = cubic(
            he("cb"),
            b,
            Point2::new(back_x + 25.0, rise + 0.35 * hood_h),
            Point2::new(back_x + 10.0, hood_h + 15.0),
            top,
            10.0,
            MITER,
            "Center Back Hood Seam",
        );
        let opening = cubic(
            he("opening"),
            top,
            Point2::new(x0 + 0.05 * hood_d, hood_h - 10.0),
            Point2::new(x0 - 15.0, 0.35 * hood_h),
            a,
            25.0,
            CornerRule::FoldedHem,
            "Hood Opening",
        );
        let hood_neck = neck.id;
        let mut hood = base_piece(
            id("piece:hood"),
            "Hood",
            &format!("{code}-D06"),
            2,
            vec![neck, cb, opening],
            None,
            (
                Point2::new(x0 + 0.45 * w, 60.0),
                Point2::new(x0 + 0.45 * w, hood_h - 60.0),
            ),
            ArrangementZone::FlatCustom,
        );
        hood.notches.push(notch(
            id("hood:notch:shoulder"),
            0,
            &hood.seam_loop.edges[0],
            sclamp(
                edge_total_length(&pieces[0].seam_loop.edges[4]) / neck_half,
                0.05,
                0.95,
            ),
            NotchStyle::Slit,
            1,
        ));
        bindings.push(binding(
            id("binding:hood"),
            "Neckline [F+B] <-> Hood",
            (
                id("iface:neckline"),
                "Neckline (CF to CB)",
                vec![eref(fid, fe.neckline, -1), eref(bid, be.neckline, 1)],
            ),
            (id("iface:hood_neck"), "Hood Neck Seam", vec![eref(hood.id, hood_neck, 1)]),
            EaseSpec::Exact,
            SeamType::Overlock,
            -5.0,
            5.0,
        ));
        pieces.push(hood);
    }

    (pieces, StitchingGraph { bindings })
}
