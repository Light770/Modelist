pub mod avatar;
pub(crate) mod arrange;
pub mod bvh;
pub mod closures;
pub(crate) mod collide;
pub mod cosserat;
pub mod diagnostics;
pub mod drawstring;
pub mod mannequin_data;
pub mod material;
#[cfg(test)]
mod material_tests;
pub mod mesher;
pub mod seam_physics;
pub mod self_collide;
pub mod sizing_map;
pub mod vbd;
pub mod xpbd;

#[cfg(test)]
mod tests {
    use crate::avatar::{AvatarBodyForm, AvatarPose, ParametricAvatar, Vec3};
    use crate::mannequin_data::{
        get_template, BONE_FOREARM_L, BONE_UPPER_ARM_L, REG_ARM_L, REG_ARM_R, REG_LEG_L,
        REG_LEG_R, REG_TORSO,
    };
    use crate::mesher::mesh_pattern_piece;
    use crate::xpbd::ClothSimSession;
    use modelist_core::blocks::{build_default_variables, build_template_pieces};
    use modelist_core::model::{det_id, BodyMeasurements, EaseTable, FabricSpec, ParametricOp};

    #[test]
    fn test_cdt_meshing_area_and_quality() {
        let m = BodyMeasurements::default();
        let e = EaseTable::default();
        let vars = build_default_variables("bodice_sleeve");
        let (pieces, _, _, _) = build_template_pieces("bodice_sleeve", &m, &e, &vars, &[], &[]);
        for p in &pieces {
            let pm = mesh_pattern_piece(p, false, false, 22.0).expect("CDT mesh must succeed");
            assert!(pm.triangles.len() >= 10);
            let orig_area = p.seam_loop.signed_area().abs();
            let rel = (pm.total_area_mm2 - orig_area).abs() / orig_area.max(1.0);
            assert!(rel < 0.04, "{} mesh area error {rel}", p.name);
            assert!(pm.min_angle_deg > 2.0, "Degenerate sliver triangle detected");
        }
    }

    #[test]
    fn test_avatar_sdf_matches_render_mesh() {
        for form in [AvatarBodyForm::Female, AvatarBodyForm::Male] {
            for size in ["S", "M", "XL"] {
                let m = BodyMeasurements::from_size_preset(size);
                for pose in [AvatarPose::APose, AvatarPose::ArmsRaised, AvatarPose::TPose] {
                    let av = ParametricAvatar::from_measurements_with_form(&m, pose, form);
                    let mesh = av.build_render_mesh();
                    assert!(
                        mesh.positions.len() / 3 >= 10_000,
                        "Expected real high-res mannequin mesh"
                    );
                    let mut max_abs_sdf = 0.0_f32;
                    for (vi, c) in mesh.positions.chunks_exact(3).enumerate() {
                        // Sample all verts on base Size M, stride 5 across extra variants for fast CI
                        if !(size == "M" && form == AvatarBodyForm::Female) && vi % 5 != 0 {
                            continue;
                        }
                        let v = Vec3::new(c[0], c[1], c[2]);
                        let (sdf, _) = av.eval_sdf(v);
                        let abs_d = sdf.abs();
                        if abs_d > max_abs_sdf {
                            max_abs_sdf = abs_d;
                        }
                    }
                    assert!(
                        max_abs_sdf <= 0.001,
                        "{form:?} Size {size} pose {pose:?}: vertex diverged {max_abs_sdf:.5} m from BVH collision SDF!"
                    );
                }
            }
        }
    }

    #[test]
    fn test_avatar_anthropometric_accuracy() {
        for (size, form) in [
            ("S", AvatarBodyForm::Female),
            ("M", AvatarBodyForm::Female),
            ("XL", AvatarBodyForm::Female),
            ("M", AvatarBodyForm::Neutral),
            ("M", AvatarBodyForm::Male),
        ] {
            let m = BodyMeasurements::from_size_preset(size);
            let av = ParametricAvatar::from_measurements_with_form(&m, AvatarPose::APose, form);
            let meas = av.measured;
            println!(
                "[avatar {form:?} {size}] height={:.0}mm bust={:.1}/{:.0} waist={:.1}/{:.0} hip={:.1}/{:.0} sh={:.1}/{:.0} arm={:.1}/{:.0} thigh={:.1}/{:.0}",
                meas.height_mm,
                meas.bust_mm, m.bust_mm,
                meas.waist_mm, m.waist_mm,
                meas.hip_mm, m.hip_mm,
                meas.shoulder_mm, m.shoulder_width_mm,
                meas.bicep_mm, m.bicep_mm,
                meas.thigh_mm, m.thigh_mm,
            );
            assert!(
                (meas.bust_mm - m.bust_mm as f32).abs() <= 4.0,
                "{form:?} {size} bust mismatch: {:.1} vs {:.1}",
                meas.bust_mm,
                m.bust_mm
            );
            assert!(
                (meas.waist_mm - m.waist_mm as f32).abs() <= 4.0,
                "{form:?} {size} waist mismatch: {:.1} vs {:.1}",
                meas.waist_mm,
                m.waist_mm
            );
            assert!(
                (meas.hip_mm - m.hip_mm as f32).abs() <= 4.0,
                "{form:?} {size} hip mismatch: {:.1} vs {:.1}",
                meas.hip_mm,
                m.hip_mm
            );
        }
    }

    #[test]
    fn test_xpbd_drape_stability_all_three_blocks() {
        let m = BodyMeasurements::default();
        let e = EaseTable::default();
        let fabric = FabricSpec::from_preset("cotton_poplin");
        let mut failures = Vec::new();
        for tmpl in ["bodice_sleeve", "aline_skirt", "trouser_block"] {
            let vars = build_default_variables(tmpl);
            let (pieces, stitching, _, _) =
                build_template_pieces(tmpl, &m, &e, &vars, &[], &[]);
            let mut sim =
                ClothSimSession::new(&pieces, &stitching, &m, &fabric, AvatarPose::APose);
            sim.step(40);
            let stats = sim.stats();
            let (avg_gap_mm, max_gap_mm) = sim.seam_gap_stats_mm();
            let avg_strain: f32 =
                sim.flat_strain_pct.iter().sum::<f32>() / sim.flat_strain_pct.len().max(1) as f32;
            let min_y = sim
                .flat_positions
                .chunks_exact(3)
                .map(|c| c[1])
                .fold(f32::INFINITY, f32::min);
            let max_y = sim
                .flat_positions
                .chunks_exact(3)
                .map(|c| c[1])
                .fold(f32::NEG_INFINITY, f32::max);
            println!(
                "[{tmpl}] verts={} tris={} sew={} avg_gap={:.2}mm max_gap={:.2}mm avg_strain={:.2}% max_strain={:.1}% avg_clear={:.1}mm y=[{:.2}..{:.2}]m (waist={:.2}, shoulder={:.2})",
                stats.vertex_count,
                stats.triangle_count,
                stats.sew_pair_count,
                avg_gap_mm,
                max_gap_mm,
                avg_strain,
                stats.max_strain_pct,
                stats.avg_clearance_mm,
                min_y,
                max_y,
                sim.avatar.waist_y,
                sim.avatar.shoulder_y
            );
            assert!(stats.vertex_count > 100, "{tmpl} too few verts");
            assert!(stats.triangle_count > 150, "{tmpl} too few tris");
            assert!(stats.sew_pair_count > 10, "{tmpl} missing sew pairs");
            assert!(sim.flat_positions.iter().all(|v| v.is_finite()));
            assert!(sim.flat_normals.iter().all(|v| v.is_finite()));
            assert!(
                stats.min_clearance_mm >= 0.0,
                "{tmpl} cloth penetrated avatar: {}",
                stats.min_clearance_mm
            );
            if avg_gap_mm >= 2.5 || max_gap_mm >= 8.0 {
                failures.push(format!(
                    "{tmpl} seam gap too large: avg={avg_gap_mm:.2}mm, max={max_gap_mm:.2}mm"
                ));
            }
            if max_y <= sim.avatar.waist_y - 0.08 {
                failures.push(format!("{tmpl} fell off waist: max_y={max_y}"));
            }
            if tmpl == "bodice_sleeve" {
                if max_y < sim.avatar.shoulder_y - 0.04 || min_y < sim.avatar.crotch_y - 0.05 {
                    failures.push(format!(
                        "bodice_sleeve vertical bounds off: y=[{min_y:.2}..{max_y:.2}] waist={:.2} shoulder={:.2}",
                        sim.avatar.waist_y, sim.avatar.shoulder_y
                    ));
                }
            }
            // Woven blocks: low mean strain; the 99th percentile allows seam corners and dart tips.
            if avg_strain > 4.0 || stats.max_strain_pct > 40.0 {
                failures.push(format!(
                    "{tmpl} strain too high: avg={avg_strain:.2}%, p99={:.1}%",
                    stats.max_strain_pct
                ));
            }
            let q = sim.drape_quality();
            if q.poke_through_count > 5 || q.sharp_crease_pct > 5.0 {
                failures.push(format!("{tmpl} drape quality: {q:?}"));
            }
        }
        assert!(failures.is_empty(), "Drape failures: {failures:?}");
    }

    fn drape(tmpl: &str, preset: &str, frames: u32) -> ClothSimSession {
        let m = BodyMeasurements::default();
        let e = EaseTable::default();
        let vars = build_default_variables(tmpl);
        let (pieces, stitching, _, _) = build_template_pieces(tmpl, &m, &e, &vars, &[], &[]);
        let fabric = FabricSpec::from_preset(preset);
        let mut sim = ClothSimSession::new(&pieces, &stitching, &m, &fabric, AvatarPose::APose);
        sim.step(frames);
        sim
    }

    #[test]
    fn test_lower_body_garments_hold_at_the_waist_in_every_fabric() {
        for preset in ["cotton_poplin", "jersey_knit", "silk_charmeuse", "denim_12oz"] {
            let sim = drape("aline_skirt", preset, 120);
            let max_y = sim
                .flat_positions
                .chunks_exact(3)
                .map(|c| c[1])
                .fold(f32::NEG_INFINITY, f32::max);
            assert!(
                max_y > sim.avatar.waist_y - 0.04,
                "skirt in {preset} slid down: top at {max_y:.3} m, waist at {:.3} m",
                sim.avatar.waist_y
            );
            assert!(sim.flat_positions.iter().all(|v| v.is_finite()));
        }
    }

    #[test]
    fn test_starter_styles_drape_without_poke_through_or_crumpling() {
        for (tmpl, preset) in [
            ("boxy_tee", "cotton_jersey_heavy"),
            ("boxy_tee", "silk_charmeuse"),
            ("wide_pleat_trouser", "wool_suiting"),
            ("barrel_trouser", "cotton_twill"),
        ] {
            let sim = drape(tmpl, preset, 120);
            let q = sim.drape_quality();
            let (_, max_gap) = sim.seam_gap_stats_mm();
            println!("[{tmpl}/{preset}] {q:?} max_gap={max_gap:.1}mm");
            let poke_limit = if tmpl == "boxy_tee" { 0 } else { 5 };
            assert!(q.poke_through_count <= poke_limit, "{tmpl}/{preset} poke-through {q:?}");
            // Cloth-cloth crossings (the drop-shoulder underarm was ~180 pairs before
            // untangling, zone contacts and edge contacts).
            assert!(q.self_intersections <= 250, "{tmpl}/{preset} crossings {q:?}");
            assert!(q.sharp_crease_pct < 5.0, "{tmpl}/{preset} crumpled {q:?}");
            assert!(max_gap < 25.0, "{tmpl}/{preset} seam open {max_gap:.1} mm");
            assert!(sim.flat_positions.iter().all(|v| v.is_finite()));
        }
    }

    #[test]
    fn test_library_basics_drape_cleanly() {
        // The basics added from the FreeSewing-derived batch, each in its default fabric.
        for (tmpl, preset) in [
            ("tank_top", "jersey_knit"),
            ("crew_sweatshirt", "fleece_sweatshirt"),
            ("pullover_hoodie", "fleece_sweatshirt"),
            ("band_collar_shirt", "cotton_poplin"),
            ("tapered_chino", "cotton_twill"),
            ("circle_skirt", "cotton_poplin"),
            ("pencil_skirt", "wool_suiting"),
            ("princess_jacket", "wool_suiting"),
        ] {
            let sim = drape(tmpl, preset, 120);
            let q = sim.drape_quality();
            let (avg_gap, max_gap) = sim.seam_gap_stats_mm();
            println!("[{tmpl}/{preset}] {q:?} avg_gap={avg_gap:.2}mm max_gap={max_gap:.1}mm");
            let is_top = !matches!(tmpl, "tapered_chino" | "circle_skirt" | "pencil_skirt");
            let poke_limit = if is_top { 0 } else { 5 };
            assert!(q.poke_through_count <= poke_limit, "{tmpl}/{preset} poke-through {q:?}");
            // A hood resting on the back lies in folds whose layers still cross (~1000 pairs,
            // hidden inside the hood); everything else stays under 200.
            let crossing_limit = if tmpl == "pullover_hoodie" { 1600 } else { 200 };
            assert!(q.self_intersections <= crossing_limit, "{tmpl}/{preset} crossings {q:?}");
            assert!(q.sharp_crease_pct < 5.0, "{tmpl}/{preset} crumpled {q:?}");
            assert!(max_gap < 25.0, "{tmpl}/{preset} seam open {max_gap:.1} mm");
            assert!(sim.flat_positions.iter().all(|v| v.is_finite()));
        }
    }

    #[test]
    fn test_turned_collar_folds_down_over_its_stand() {
        // The shirt's collar is sewn to the top of its stand with a turned seam: it must lie
        // folded down over the stand, not stand up above it as a taller band.
        let (pieces, _) = draft_variant("band_collar_shirt", &[], None);
        let idx = |name: &str| pieces.iter().position(|p| p.name == name).expect(name) as u32;
        let (stand, collar) = (idx("Collar Stand"), idx("Collar"));
        let sim = drape("band_collar_shirt", "cotton_poplin", 120);
        let ys = |pi: u32| -> Vec<f32> {
            sim.vertex_pieces()
                .iter()
                .enumerate()
                .filter(|(_, &p)| p == pi)
                .map(|(v, _)| sim.flat_positions[3 * v + 1])
                .collect()
        };
        let (s, c) = (ys(stand), ys(collar));
        let radial = |pi: u32| -> f32 {
            let v: Vec<f32> = sim
                .vertex_pieces()
                .iter()
                .enumerate()
                .filter(|(_, &p)| p == pi)
                .map(|(v, _)| {
                    let (x, z) = (sim.flat_positions[3 * v], sim.flat_positions[3 * v + 2]);
                    (x * x + z * z).sqrt()
                })
                .collect();
            v.iter().sum::<f32>() / v.len().max(1) as f32
        };
        let min = |v: &[f32]| v.iter().copied().fold(f32::MAX, f32::min);
        eprintln!(
            "stand min {:.1} radial {:.1} | collar min {:.1} radial {:.1} (mm)",
            min(&s) * 1000.0,
            radial(stand) * 1000.0,
            min(&c) * 1000.0,
            radial(collar) * 1000.0
        );
        let max = |v: &[f32]| v.iter().copied().fold(f32::MIN, f32::max);
        let mean = |v: &[f32]| v.iter().sum::<f32>() / v.len() as f32;
        eprintln!(
            "stand top {:.1} mm mean {:.1} | collar top {:.1} mean {:.1}",
            max(&s) * 1000.0,
            mean(&s) * 1000.0,
            max(&c) * 1000.0,
            mean(&c) * 1000.0
        );
        if let Ok(dir) = std::env::var("MODELIST_SHIRT_OBJ") {
            dump_obj(&sim, &format!("{dir}/shirt"));
        }
        assert!(!s.is_empty() && !c.is_empty());
        // Folded down: the collar hangs from the stand's top edge, around and below the stand.
        assert!(max(&c) < max(&s) + 0.010, "collar stands up above its stand");
        assert!(mean(&c) < mean(&s) + 0.005, "collar is not folded down");
        // ...over the outside of the stand, covering the neck seam.
        assert!(min(&c) < min(&s), "collar does not cover the stand");
        assert!(radial(collar) > radial(stand), "collar folded inside the stand");
    }

    #[test]
    fn test_fabric_properties_change_the_drape() {
        // Same tee: a crisp denim stands away from the body, a fluid silk falls onto it.
        let silk = drape("boxy_tee", "silk_charmeuse", 120).stats();
        let denim = drape("boxy_tee", "denim_12oz", 120).stats();
        assert!(
            denim.avg_clearance_mm > silk.avg_clearance_mm + 1.0,
            "denim clearance {:.1} mm vs silk {:.1} mm",
            denim.avg_clearance_mm,
            silk.avg_clearance_mm
        );
    }

    #[test]
    fn test_live_fabric_change_keeps_simulation_stable() {
        let mut sim = drape("aline_skirt", "cotton_poplin", 60);
        sim.set_fabric(FabricSpec::from_preset("jersey_knit"));
        sim.step(30);
        let mut f = FabricSpec::from_preset("silk_charmeuse");
        f.set_property("bend_warp_un_m", 0.1);
        f.set_property("stretch_weft_n_m", 10.0);
        sim.set_fabric(f);
        sim.step(30);
        assert!(sim.flat_positions.iter().all(|v| v.is_finite()));
        assert_eq!(sim.stats().fabric_name, "Silk Charmeuse (85 gsm)");
    }

    #[test]
    fn test_custom_style_split_seam_sews_tightly_in_3d() {
        let m = BodyMeasurements::default();
        let e = EaseTable::default();
        let vars = build_default_variables("bodice_sleeve");
        let fabric = FabricSpec::from_preset("cotton_poplin");
        let ops = vec![ParametricOp::SplitStyleLine {
            id: det_id("op:3d_style_yoke"),
            piece_id: det_id("piece:bodice_back"),
            edge_a_idx: 2,
            t_a: 0.45,
            edge_b_idx: 5,
            t_b: 0.25,
            label_a: "Back Yoke".into(),
            label_b: "Lower Back".into(),
        }];
        let (pieces, stitching, _, _) =
            build_template_pieces("bodice_sleeve", &m, &e, &vars, &ops, &[]);
        assert_eq!(pieces.len(), 4);
        let mut sim = ClothSimSession::new(&pieces, &stitching, &m, &fabric, AvatarPose::APose);
        sim.step(40);
        let (avg_gap_mm, max_gap_mm) = sim.seam_gap_stats_mm();
        assert!(
            avg_gap_mm < 2.5 && max_gap_mm < 8.0,
            "Style-split garment seams must zip tightly: avg={avg_gap_mm:.2}mm, max={max_gap_mm:.2}mm"
        );
    }

    #[test]
    fn test_adaptive_mesher_reduces_vertices_and_drapes_cleanly() {
        use crate::material::MaterialSet;
        use crate::xpbd::Sim3dOptions;
        let m = BodyMeasurements::default();
        let e = EaseTable::default();
        for (tmpl, preset) in [("bodice_sleeve", "cotton_poplin"), ("aline_skirt", "silk_charmeuse")] {
            let vars = build_default_variables(tmpl);
            let (pieces, stitching, _, _) = build_template_pieces(tmpl, &m, &e, &vars, &[], &[]);
            let mat = MaterialSet::single(&FabricSpec::from_preset(preset));
            let sim_auto = ClothSimSession::new_with_options(
                &pieces,
                &stitching,
                &m,
                &mat,
                AvatarPose::APose,
                AvatarBodyForm::Female,
                Sim3dOptions {
                    mesh_spacing_mm: 0.0,
                    ..Sim3dOptions::default()
                },
            );
            let sim_fine = ClothSimSession::new_with_options(
                &pieces,
                &stitching,
                &m,
                &mat,
                AvatarPose::APose,
                AvatarBodyForm::Female,
                Sim3dOptions {
                    mesh_spacing_mm: 7.0,
                    ..Sim3dOptions::default()
                },
            );
            let st = sim_auto.stats();
            let st_fine = sim_fine.stats();
            assert!(st.adaptive_mesh);
            assert!(
                st.min_edge_mm < st.max_edge_mm * 0.85,
                "{tmpl}: expected non-uniform edges, got {:.1}..{:.1} mm",
                st.min_edge_mm,
                st.max_edge_mm
            );
            assert!(
                st.vertex_count < st_fine.vertex_count,
                "{tmpl}: adaptive ({}) should have fewer verts than uniform 7mm ({})",
                st.vertex_count,
                st_fine.vertex_count
            );
            assert!(sim_auto.flat_positions.iter().all(|v| v.is_finite()));
            let q = sim_auto.drape_quality();
            assert!(q.poke_through_count <= 2, "{tmpl} adaptive poke-through {q:?}");
        }
    }

    #[test]
    fn test_interactive_grab_and_pin_moves_cloth() {
        let mut sim = drape("boxy_tee", "cotton_poplin", 20);
        let target_v = 10usize.min(sim.flat_positions.len() / 3 - 1);
        let orig = [
            sim.flat_positions[target_v * 3],
            sim.flat_positions[target_v * 3 + 1],
            sim.flat_positions[target_v * 3 + 2],
        ];
        assert!(sim.toggle_pin(target_v));
        assert_eq!(sim.stats().pin_count, 1);
        sim.step(10);
        let pinned_after = [
            sim.flat_positions[target_v * 3],
            sim.flat_positions[target_v * 3 + 1],
            sim.flat_positions[target_v * 3 + 2],
        ];
        let pin_drift = ((pinned_after[0] - orig[0]).powi(2)
            + (pinned_after[1] - orig[1]).powi(2)
            + (pinned_after[2] - orig[2]).powi(2))
        .sqrt();
        assert!(pin_drift < 0.005, "Pinned vertex drifted {pin_drift:.4} m");

        sim.clear_pins();
        assert_eq!(sim.stats().pin_count, 0);
        let pull_target = [orig[0] + 0.08, orig[1] + 0.04, orig[2] + 0.08];
        sim.begin_grab(target_v, pull_target, 0.12);
        sim.step(12);
        let grabbed = [
            sim.flat_positions[target_v * 3],
            sim.flat_positions[target_v * 3 + 1],
            sim.flat_positions[target_v * 3 + 2],
        ];
        let moved = ((grabbed[0] - orig[0]).powi(2)
            + (grabbed[1] - orig[1]).powi(2)
            + (grabbed[2] - orig[2]).powi(2))
        .sqrt();
        assert!(moved > 0.015, "Grab did not pull vertex enough: {moved:.4} m");

        // Aggressive grab stress: drag 0.80 m sideways, across torso, and into torso center;
        // seams must not tear, cloth must stay bounded, and body poke-through must remain zero.
        sim.move_grab([orig[0] + 0.80, orig[1], orig[2]]);
        sim.step(15);
        sim.move_grab([orig[0] - 0.80, orig[1], orig[2]]);
        sim.step(15);
        sim.move_grab([0.0, sim.avatar.waist_y + 0.05, 0.0]);
        sim.step(15);
        let dragged = [
            sim.flat_positions[target_v * 3],
            sim.flat_positions[target_v * 3 + 1],
            sim.flat_positions[target_v * 3 + 2],
        ];
        sim.end_grab();

        let drag_dist = ((dragged[0] - orig[0]).powi(2)
            + (dragged[1] - orig[1]).powi(2)
            + (dragged[2] - orig[2]).powi(2))
        .sqrt();
        assert!(drag_dist < 0.28, "Grab pulled vertex too far from origin: {drag_dist:.3} m");
        let (_avg_gap, max_gap_mm) = sim.seam_gap_stats_mm();
        assert!(max_gap_mm < 0.1, "Aggressive grab tore a seam: max_gap={max_gap_mm:.3} mm");
        let max_abs = sim.flat_positions.iter().copied().fold(0.0_f32, |a, b| a.max(b.abs()));
        assert!(
            sim.flat_positions.iter().all(|&v| v.is_finite()) && max_abs <= 2.2,
            "Aggressive grab pushed cloth out of bounds: max_abs={max_abs:.3}"
        );
        let q = sim.drape_quality();
        assert_eq!(q.poke_through_count, 0, "Aggressive grab clipped cloth into body: {q:?}");
    }

    #[test]
    fn test_avatar_anatomical_arms_hands_and_smooth_seams() {
        let tmpl = get_template();
        let m = BodyMeasurements::default();
        for form in [AvatarBodyForm::Female, AvatarBodyForm::Male] {
            for pose in [AvatarPose::APose, AvatarPose::ArmsRaised, AvatarPose::TPose] {
                let av = ParametricAvatar::from_measurements_with_form(&m, pose, form);
                let mesh = av.build_render_mesh();
                let vert_count = mesh.positions.len() / 3;
                assert_eq!(mesh.torso_mask.len(), vert_count);
                for i in 0..vert_count {
                    if tmpl.region[i] == REG_TORSO {
                        assert_eq!(mesh.torso_mask[i], 1.0);
                    } else if tmpl.region[i] == REG_ARM_L {
                        assert_eq!(mesh.torso_mask[i], 0.0);
                    }
                }

                // 1. Unclipped sculpted hands & fingers past wrist
                let (shoulder, wrist) = av.arm_segment(1.0);
                let arm_axis = wrist.sub(shoulder).normalized();
                let mut max_hand_dist = 0.0_f32;
                let mut el_sum = Vec3::ZERO;
                let mut el_cnt = 0usize;
                for vi in 0..vert_count {
                    let p = Vec3::new(
                        mesh.positions[vi * 3],
                        mesh.positions[vi * 3 + 1],
                        mesh.positions[vi * 3 + 2],
                    );
                    if tmpl.region[vi] == REG_ARM_L {
                        let d_past = p.sub(wrist).dot(arm_axis);
                        if d_past > max_hand_dist {
                            max_hand_dist = d_past;
                        }
                    }
                    let (b0, b1) = (tmpl.bone0[vi], tmpl.bone1[vi]);
                    if (b0 == BONE_UPPER_ARM_L && b1 == BONE_FOREARM_L)
                        || (b0 == BONE_FOREARM_L && b1 == BONE_UPPER_ARM_L)
                    {
                        el_sum = el_sum.add(p);
                        el_cnt += 1;
                    }
                }
                assert!(
                    max_hand_dist >= 0.135,
                    "{form:?} {pose:?} fingers appear cut off past wrist: max_hand_dist={max_hand_dist:.4} m"
                );

                // 2. Natural anatomical elbow flexion (never inverted/backward)
                assert!(el_cnt > 10);
                let el_center = el_sum.scale(1.0 / (el_cnt as f32));
                let upper_dir = el_center.sub(shoulder).normalized();
                let fore_dir = wrist.sub(el_center).normalized();
                if pose == AvatarPose::APose {
                    assert!(
                        fore_dir.z >= upper_dir.z + 0.01,
                        "{form:?} {pose:?} elbow appears inverted: upper_z={:.4}, fore_z={:.4}",
                        upper_dir.z,
                        fore_dir.z
                    );
                } else {
                    assert!(
                        fore_dir.z >= upper_dir.z - 0.01,
                        "{form:?} {pose:?} elbow appears inverted: upper_z={:.4}, fore_z={:.4}",
                        upper_dir.z,
                        fore_dir.z
                    );
                }

                // 3. Smooth Torso<->Leg and Torso<->Arm region boundaries (no torn trenches or sharp steps)
                for q in &tmpl.quads {
                    for &(ia, ib) in &[(q[0], q[1]), (q[1], q[2]), (q[2], q[3]), (q[3], q[0])] {
                        let ua = ia as usize;
                        let ub = ib as usize;
                        let ra = tmpl.region[ua];
                        let rb = tmpl.region[ub];
                        let is_leg_seam = (ra == REG_TORSO && matches!(rb, REG_LEG_L | REG_LEG_R))
                            || (rb == REG_TORSO && matches!(ra, REG_LEG_L | REG_LEG_R));
                        let is_arm_seam = (ra == REG_TORSO && matches!(rb, REG_ARM_L | REG_ARM_R))
                            || (rb == REG_TORSO && matches!(ra, REG_ARM_L | REG_ARM_R));
                        if !is_leg_seam && !is_arm_seam {
                            continue;
                        }
                        let rest_len = tmpl.base_verts[ua].sub(tmpl.base_verts[ub]).len();
                        if rest_len < 1e-4 {
                            continue;
                        }
                        let pa = Vec3::new(
                            mesh.positions[ua * 3],
                            mesh.positions[ua * 3 + 1],
                            mesh.positions[ua * 3 + 2],
                        );
                        let pb = Vec3::new(
                            mesh.positions[ub * 3],
                            mesh.positions[ub * 3 + 1],
                            mesh.positions[ub * 3 + 2],
                        );
                        let deformed_len = pa.sub(pb).len();
                        let (bounds, min_len) = if is_leg_seam {
                            (0.44..=1.95, 0.002_f32)
                        } else if pose == AvatarPose::APose {
                            (0.50..=2.6, 0.002_f32)
                        } else {
                            (0.15..=7.2, 0.001_f32)
                        };
                        assert!(
                            deformed_len >= min_len,
                            "{form:?} {pose:?} collapsed seam edge ({ua},{ub}): len={deformed_len:.4}m"
                        );
                        let ratio = deformed_len / rest_len;
                        assert!(
                            bounds.contains(&ratio),
                            "{form:?} {pose:?} seam distortion at region ({ra}<->{rb}) edge ({ua},{ub}): ratio={ratio:.3}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn test_watertight_conformal_seams_adaptive_and_uniform() {
        use crate::material::MaterialSet;
        use crate::xpbd::Sim3dOptions;

        let m = BodyMeasurements::default();
        let e = EaseTable::default();
        let vars = build_default_variables("bodice_sleeve");
        let (pieces, stitching, _, _) =
            build_template_pieces("bodice_sleeve", &m, &e, &vars, &[], &[]);
        let materials = MaterialSet::single(&FabricSpec::from_preset("cotton_poplin"));

        for (label, spacing_mm) in [("adaptive", 0.0_f64), ("uniform_20mm", 20.0_f64)] {
            let opts = Sim3dOptions {
                mesh_spacing_mm: spacing_mm,
                ..Sim3dOptions::default()
            };
            let mut sim = ClothSimSession::new_with_options(
                &pieces,
                &stitching,
                &m,
                &materials,
                AvatarPose::APose,
                AvatarBodyForm::Female,
                opts,
            );
            sim.step(60);
            let (avg_gap_mm, max_gap_mm) = sim.seam_gap_stats_mm();
            let weld_count = sim.seam_weld_cluster_count();
            let j3 = sim.junction_cluster_count(3);
            let j4 = sim.junction_cluster_count(4);
            let max_cluster = sim.max_junction_cluster_size();
            let max_spread = sim.max_weld_spread_mm();
            let q = sim.drape_quality();
            println!(
                "[{label}] welds={weld_count} j3={j3} j4={j4} max_cluster={max_cluster} avg_gap={avg_gap_mm:.3}mm max_gap={max_gap_mm:.3}mm max_spread={max_spread:.3}mm {q:?}"
            );
            assert!(weld_count > 20, "{label}: expected > 20 weld clusters, got {weld_count}");
            assert!(j3 >= 4, "{label}: expected >= 4 3-way+ junctions, got {j3}");
            assert!(j4 >= 2, "{label}: expected >= 2 4-way underarm junctions, got {j4}");
            assert!(avg_gap_mm < 0.02, "{label}: avg seam gap {avg_gap_mm:.3} mm");
            assert!(max_gap_mm < 0.05, "{label}: max seam gap {max_gap_mm:.3} mm");
            assert!(max_spread < 0.05, "{label}: max weld spread {max_spread:.3} mm");
            assert!(q.poke_through_count <= 5, "{label}: poke-through {q:?}");
            assert!(q.sharp_crease_pct < 5.0, "{label}: sharp_crease_pct {q:?}");
            assert!(
                sim.stats().motion_mm_s < 15.0,
                "{label}: garment still vibrating ({:.1} mm/s)",
                sim.stats().motion_mm_s
            );
        }
    }

    #[test]
    fn test_3way_and_4way_junctions_crotch_and_style_split() {
        use crate::material::MaterialSet;
        use crate::xpbd::Sim3dOptions;

        let m = BodyMeasurements::default();
        let e = EaseTable::default();
        let materials = MaterialSet::single(&FabricSpec::from_preset("cotton_poplin"));
        let adaptive_opts = Sim3dOptions {
            mesh_spacing_mm: 0.0,
            ..Sim3dOptions::default()
        };

        // 1. Trouser block: 4-way crotch junction (Front L/R + Back L/R inseam/crotch/seat).
        {
            let vars = build_default_variables("trouser_block");
            let (pieces, stitching, _, _) =
                build_template_pieces("trouser_block", &m, &e, &vars, &[], &[]);
            let mut sim = ClothSimSession::new_with_options(
                &pieces,
                &stitching,
                &m,
                &materials,
                AvatarPose::APose,
                AvatarBodyForm::Female,
                adaptive_opts,
            );
            sim.step(60);
            let (avg_gap_mm, max_gap_mm) = sim.seam_gap_stats_mm();
            let j4 = sim.junction_cluster_count(4);
            let max_spread = sim.max_weld_spread_mm();
            let q = sim.drape_quality();
            println!(
                "[trouser_4way] j4={j4} avg_gap={avg_gap_mm:.3}mm max_gap={max_gap_mm:.3}mm max_spread={max_spread:.3}mm {q:?}"
            );
            assert!(j4 >= 1, "trouser_block: expected >= 1 4-way crotch junction, got {j4}");
            assert!(max_gap_mm < 0.05, "trouser_block: max seam gap {max_gap_mm:.3} mm");
            assert!(max_spread < 0.05, "trouser_block: max weld spread {max_spread:.3} mm");
            assert!(q.sharp_crease_pct < 5.0, "trouser_block: sharp_crease_pct {q:?}");
        }

        // 2. Style-split bodice: 3-way T-junctions where Back Yoke + Lower Back meet Armhole/CB.
        {
            let vars = build_default_variables("bodice_sleeve");
            let ops = vec![ParametricOp::SplitStyleLine {
                id: det_id("op:3d_style_yoke_junc"),
                piece_id: det_id("piece:bodice_back"),
                edge_a_idx: 2,
                t_a: 0.45,
                edge_b_idx: 5,
                t_b: 0.25,
                label_a: "Back Yoke".into(),
                label_b: "Lower Back".into(),
            }];
            let (pieces, stitching, _, _) =
                build_template_pieces("bodice_sleeve", &m, &e, &vars, &ops, &[]);
            let mut sim = ClothSimSession::new_with_options(
                &pieces,
                &stitching,
                &m,
                &materials,
                AvatarPose::APose,
                AvatarBodyForm::Female,
                adaptive_opts,
            );
            sim.step(60);
            let (avg_gap_mm, max_gap_mm) = sim.seam_gap_stats_mm();
            let j3 = sim.junction_cluster_count(3);
            let max_spread = sim.max_weld_spread_mm();
            let q = sim.drape_quality();
            println!(
                "[style_split_3way] j3={j3} avg_gap={avg_gap_mm:.3}mm max_gap={max_gap_mm:.3}mm max_spread={max_spread:.3}mm {q:?}"
            );
            assert!(j3 >= 4, "style_split: expected >= 4 3-way junctions, got {j3}");
            assert!(max_gap_mm < 0.05, "style_split: max seam gap {max_gap_mm:.3} mm");
            assert!(max_spread < 0.05, "style_split: max weld spread {max_spread:.3} mm");
            assert!(q.sharp_crease_pct < 5.0, "style_split: sharp_crease_pct {q:?}");
        }
    }

    #[test]
    fn test_jogger_pants_elastic_cuffs_waist_and_hem_drape() {
        use crate::material::MaterialSet;
        use crate::xpbd::Sim3dOptions;

        let m = BodyMeasurements::default();
        let e = EaseTable::default();
        let vars = build_default_variables("jogger_pants");
        let (pieces, stitching, _, errors) =
            build_template_pieces("jogger_pants", &m, &e, &vars, &[], &[]);
        assert!(errors.is_empty(), "jogger_pants DAG errors: {errors:?}");

        let mut materials = MaterialSet::single(&FabricSpec::from_preset("fleece_sweatshirt"));
        materials.roles.push(("rib".into(), FabricSpec::from_preset("rib_cuff_elastic")));

        let opts = Sim3dOptions {
            mesh_spacing_mm: 0.0,
            ..Sim3dOptions::default()
        };
        let mut sim = ClothSimSession::new_with_options(
            &pieces,
            &stitching,
            &m,
            &materials,
            AvatarPose::APose,
            AvatarBodyForm::Female,
            opts,
        );
        sim.step(150);
        let (avg_gap_mm, max_gap_mm) = sim.seam_gap_stats_mm();
        let (el_cur_mm, el_orig_mm) = sim.elastic_band_length_mm();
        let q = sim.drape_quality();
        let motion = sim.stats().motion_mm_s;
        let p99_motion = sim.p99_motion_mm_s();
        let max_motion = sim.max_motion_mm_s();
        let (w_cur, _w_rest) = sim.waist_length_mm();
        let avg_waist_circ = w_cur / 3.0;
        let rings = sim.elastic_ring_fit_stats();
        let y_spans = sim.elastic_ring_y_span_mm();
        println!(
            "[jogger_pants] avg_gap={avg_gap_mm:.3}mm max_gap={max_gap_mm:.3}mm elastic={el_cur_mm:.1}/{el_orig_mm:.1}mm avg_waist={avg_waist_circ:.1}/{:.1}mm rings={rings:?} y_spans={y_spans:?} motion={motion:.2}mm/s p99={p99_motion:.2}mm/s max={max_motion:.2}mm/s {q:?}",
            sim.avatar.measured.waist_mm
        );
        assert!(el_orig_mm > 500.0, "expected active elastic bands on jogger_pants");
        assert!(rings.len() >= 4, "expected >= 4 closed elastic rings, got {}", rings.len());
        let waist_rings: Vec<(usize, (f32, f32, f32, f32))> = rings
            .iter()
            .copied()
            .enumerate()
            .filter(|(_, r)| r.0 > 500.0)
            .collect();
        assert!(!waist_rings.is_empty(), "expected waistband elastic rings, got {rings:?}");
        let min_waist_circ = waist_rings.iter().map(|(_, r)| r.0).fold(f32::INFINITY, f32::min);
        assert!(
            min_waist_circ <= sim.avatar.measured.waist_mm + 40.0,
            "jogger_pants top waistband ring dangling ({min_waist_circ:.1} vs body {:.1} mm), rings={rings:?}",
            sim.avatar.measured.waist_mm
        );
        for &(ri, (_cur_circ_mm, _target_circ_mm, mean_clear_mm, max_clear_mm)) in &waist_rings {
            assert!(
                mean_clear_mm < 10.0,
                "jogger_pants waistband mean clearance too large ({mean_clear_mm:.2} mm), rings={rings:?}"
            );
            assert!(
                max_clear_mm < 14.0,
                "jogger_pants waistband max clearance too large ({max_clear_mm:.2} mm), rings={rings:?}"
            );
            assert!(
                y_spans[ri] < 18.0,
                "jogger_pants waistband ring not straight/level (y_span={:.2} mm), y_spans={y_spans:?}",
                y_spans[ri]
            );
        }
        assert_eq!(sim.drawstring_count(), 1, "expected 1 waist drawstring on jogger_pants");
        assert!(max_gap_mm < 0.05, "jogger_pants seam gap {max_gap_mm:.3} mm");
        assert!(sim.max_weld_spread_mm() < 0.05);
        assert!(q.sharp_crease_pct < 3.0, "jogger_pants sharp_crease_pct {q:?}");
        assert!(q.poke_through_count == 0, "jogger_pants poke_through {q:?}");
        assert!(motion < 5.0, "jogger_pants still vibrating ({motion:.2} mm/s)");
        assert!(p99_motion < 35.0, "jogger_pants p99 still vibrating ({p99_motion:.2} mm/s)");
        let r_verts = sim.render_positions().len() / 3;
        assert!(sim.render_positions().len() > sim.flat_positions.len() * 2);
        assert!(sim.render_indices().iter().all(|&idx| (idx as usize) < r_verts));
        assert!(sim.render_positions().iter().all(|v| v.is_finite()));
        assert!(sim.render_normals().iter().all(|v| v.is_finite()));
    }

    #[test]
    fn test_wide_pleat_trouser_zipper_button_and_belt_loops() {
        let mut sim = drape("wide_pleat_trouser", "wool_suiting", 120);
        assert_eq!(sim.hardware_counts(), (1, 1, 1));
        let r_verts = sim.render_positions().len() / 3;
        assert!(sim.render_indices().iter().all(|&idx| (idx as usize) < r_verts));
        assert!(sim.render_positions().iter().all(|v| v.is_finite()));
        assert!(sim.render_normals().iter().all(|v| v.is_finite()));

        sim.set_zipper_fraction(0.25);
        sim.step(20);
        assert!(sim.render_positions().iter().all(|v| v.is_finite()));
        assert!(sim.render_normals().iter().all(|v| v.is_finite()));
    }

    /// Drafts a template with some variables overridden; `ns` moves its IDs to a namespace so two
    /// garments drafted from the same template can share one scene.
    fn draft_variant(
        tmpl: &str,
        overrides: &[(&str, &str)],
        ns: Option<&str>,
    ) -> (Vec<modelist_core::model::PatternPiece>, modelist_core::model::StitchingGraph) {
        let m = BodyMeasurements::default();
        let e = EaseTable::default();
        let mut vars = build_default_variables(tmpl);
        for (k, v) in overrides {
            let var = vars.iter_mut().find(|x| x.name == *k).expect("variable");
            var.expr = (*v).to_string();
        }
        let (mut pieces, mut stitching, _, _) = build_template_pieces(tmpl, &m, &e, &vars, &[], &[]);
        if let Some(ns) = ns {
            modelist_core::model::remap_entity_ids(&mut pieces, &mut stitching.bindings, ns);
        }
        (pieces, stitching)
    }

    struct LayerRun {
        sim: ClothSimSession,
        quality: crate::diagnostics::DrapeQuality,
        crossings: usize,
    }

    fn run_layers(
        garments: &[(Vec<modelist_core::model::PatternPiece>, modelist_core::model::StitchingGraph, u8)],
        preset: &str,
        frames: u32,
    ) -> LayerRun {
        use crate::material::MaterialSet;
        let mut pieces = Vec::new();
        let mut layers = Vec::new();
        let mut stitching = modelist_core::model::StitchingGraph::default();
        for (p, s, l) in garments {
            layers.extend(std::iter::repeat(*l).take(p.len()));
            pieces.extend(p.iter().cloned());
            stitching.bindings.extend(s.bindings.iter().cloned());
        }
        let fabric = FabricSpec::from_preset(preset);
        let mut sim = ClothSimSession::new_layered(
            &pieces,
            &layers,
            &stitching,
            &BodyMeasurements::default(),
            &MaterialSet::single(&fabric),
            AvatarPose::APose,
            AvatarBodyForm::Female,
        );
        sim.step(frames);
        let quality = sim.drape_quality();
        let crossings = sim.layer_crossings();
        LayerRun { sim, quality, crossings }
    }

    /// Intersecting triangle pairs split into (inside layer 0, between layers, inside layer 1+).
    fn intersections_by_layer(sim: &ClothSimSession) -> (usize, usize, usize) {
        let tris = sim.triangle_indices();
        let lay = sim.vertex_layers();
        let mut out = (0, 0, 0);
        for (a, b) in crate::diagnostics::intersecting_pairs(&sim.flat_positions, tris) {
            let la = lay[tris[a as usize * 3] as usize];
            let lb = lay[tris[b as usize * 3] as usize];
            match (la.min(lb), la.max(lb)) {
                (0, 0) => out.0 += 1,
                (x, y) if x != y => out.1 += 1,
                _ => out.2 += 1,
            }
        }
        out
    }

    #[test]
    fn test_layered_tees_do_not_pass_through_each_other() {
        let inner = draft_variant("boxy_tee", &[("tee_chest_ease", "120")], None);
        let outer = draft_variant(
            "boxy_tee",
            &[("tee_chest_ease", "300"), ("tee_body_len", "back_waist_len + 180")],
            Some("outer"),
        );
        let preset = "cotton_jersey_heavy";
        let alone_in = run_layers(&[(inner.0.clone(), inner.1.clone(), 0)], preset, 60);
        let flat = run_layers(
            &[(inner.0.clone(), inner.1.clone(), 0), (outer.0.clone(), outer.1.clone(), 0)],
            preset,
            60,
        );
        let t0 = std::time::Instant::now();
        let layered = run_layers(
            &[(inner.0.clone(), inner.1.clone(), 0), (outer.0.clone(), outer.1.clone(), 1)],
            preset,
            0,
        );
        let dress_time = t0.elapsed();
        let mut layered = layered;
        layered.sim.step(60);
        layered.quality = layered.sim.drape_quality();
        layered.crossings = layered.sim.layer_crossings();
        let t1 = std::time::Instant::now();
        let _ = run_layers(&[(inner.0.clone(), inner.1.clone(), 0)], preset, 0);
        eprintln!("dressing time: two layers {:?}, inner tee alone {:?}", dress_time, t1.elapsed());
        let by_layer = intersections_by_layer(&layered.sim);
        let stats = layered.sim.stats();
        eprintln!(
            "tees: inner alone {} self-intersections | one layer {} | layered {} (inner {}, between {}, outer {}) | crossings {} of {} | poke {} creases {:.1}% strain p99 {:.1}%",
            alone_in.quality.self_intersections,
            flat.quality.self_intersections,
            layered.quality.self_intersections,
            by_layer.0,
            by_layer.1,
            by_layer.2,
            layered.crossings,
            stats.vertex_count,
            layered.quality.poke_through_count,
            layered.quality.sharp_crease_pct,
            stats.max_strain_pct,
        );
        if let Ok(dir) = std::env::var("MODELIST_LAYER_OBJ") {
            dump_obj(&layered.sim, &format!("{dir}/layered"));
            dump_obj(&flat.sim, &format!("{dir}/flat"));
        }
        assert!(layered.sim.flat_positions.iter().all(|v| v.is_finite()));
        assert!(stats.min_clearance_mm >= 0.0);
        // Stacked cloth stays in order: almost no vertex ends up under the layer below it.
        assert!(layered.crossings <= stats.vertex_count / 100, "crossings {}", layered.crossings);
        // The inner garment drapes as it does alone (lower layers have priority).
        assert!(by_layer.0 <= 2 * alone_in.quality.self_intersections.max(50));
        // Far fewer intersections than both garments simulated as one layer. What remains sits
        // at the armpits, where four layers of cloth share the gap between arm and torso.
        assert!(layered.quality.self_intersections * 3 < flat.quality.self_intersections);
        assert!(layered.quality.self_intersections <= 1500, "layered tees: {}", layered.quality.self_intersections);
        assert!(layered.quality.poke_through_count <= 5);
        assert!(layered.quality.sharp_crease_pct <= 5.0);
        assert!(stats.max_strain_pct <= 40.0);
    }

    #[test]
    fn test_each_garment_layer_is_placed_from_its_own_draft() {
        // Garments are drafted in their own 2D frames and sit anywhere on the canvas: an outer
        // hoodie drafted 700 mm higher must be put on where it is put on otherwise (the adaptive
        // mesh differs a little with the draft's position, so not to the millimetre).
        // (Anchoring every layer to the highest torso piece of the whole scene put it 85 mm
        // low, and its hood started folded down onto the back in a tangle.)
        use crate::material::MaterialSet;
        let tee = draft_variant("boxy_tee", &[("tee_chest_ease", "120")], None);
        let placed = |dy: f64| -> (f32, f32) {
            let mut hoodie = draft_variant("pullover_hoodie", &[], Some("hoodie"));
            for p in &mut hoodie.0 {
                modelist_core::model::translate_piece(p, 0.0, dy);
            }
            let mut pieces = tee.0.clone();
            pieces.extend(hoodie.0.iter().cloned());
            let mut st = tee.1.clone();
            st.bindings.extend(hoodie.1.bindings.iter().cloned());
            let mut layers = vec![0u8; tee.0.len()];
            layers.extend(vec![1u8; hoodie.0.len()]);
            let fabric = FabricSpec::from_preset("fleece_sweatshirt");
            let mut sim = ClothSimSession::start_dressing(
                &pieces,
                &layers,
                &st,
                &BodyMeasurements::default(),
                &MaterialSet::single(&fabric),
                AvatarPose::APose,
                AvatarBodyForm::Female,
            );
            let inner = sim.stats().vertex_count;
            while sim.stats().vertex_count == inner && sim.dressing_progress().is_some() {
                sim.step(1);
            }
            // First frame of the hoodie's pass: mean height of the hoodie body and of its hood.
            let vp = sim.vertex_pieces();
            let lay = sim.vertex_layers();
            let hood = (tee.0.len() + hoodie.0.iter().position(|p| p.name == "Hood").unwrap()) as u32;
            let mean = |f: &dyn Fn(usize) -> bool| {
                let v: Vec<f32> = (0..vp.len()).filter(|&i| f(i)).map(|i| sim.flat_positions[i * 3 + 1]).collect();
                v.iter().sum::<f32>() / v.len().max(1) as f32
            };
            (mean(&|i| lay[i] == 1 && vp[i] != hood), mean(&|i| vp[i] == hood))
        };
        let (body0, hood0) = placed(0.0);
        let (body1, hood1) = placed(700.0);
        eprintln!("hoodie body {:.0} / {:.0} mm, hood {:.0} / {:.0} mm", body0 * 1000.0, body1 * 1000.0, hood0 * 1000.0, hood1 * 1000.0);
        assert!((body0 - body1).abs() < 0.03, "the hoodie moved with its draft: {body0} vs {body1}");
        let neck = crate::avatar::ParametricAvatar::from_measurements_with_form(
            &BodyMeasurements::default(),
            AvatarPose::APose,
            AvatarBodyForm::Female,
        )
        .neck_y;
        for hood in [hood0, hood1] {
            assert!(hood > neck - 0.01, "the hood starts up around the head ({hood} m, neck {neck} m)");
        }
    }

    /// Drapes a template as the app does: adaptive mesh and the garment's own fabrics per role,
    /// with `preset` as the shell fabric.
    fn drape_app(tmpl: &str, preset: &str, frames: u32) -> ClothSimSession {
        use crate::material::MaterialSet;
        let (pieces, st) = draft_variant(tmpl, &[], None);
        let mut project = modelist_core::library::new_project(tmpl);
        project.components[0].fabric = FabricSpec::from_preset(preset);
        let opts = crate::xpbd::Sim3dOptions { mesh_spacing_mm: 0.0, ..Default::default() };
        let mut sim = ClothSimSession::start_dressing_with_options(
            &pieces,
            &vec![0; pieces.len()],
            &st,
            &BodyMeasurements::default(),
            &MaterialSet::from_project(&project),
            AvatarPose::APose,
            AvatarBodyForm::Female,
            opts,
        );
        while sim.dressing_progress().is_some() {
            sim.step(1);
        }
        sim.step(frames);
        sim
    }

    /// The app drapes on the adaptive mesh (fine near seams and curves) with per-role fabrics;
    /// collision tuned on the uniform mesh alone once made this case twice as bad (a silk tee
    /// reached 5572 crossing pairs). Caps sit ~40% above what the solver reaches today. One test
    /// per case so they run in parallel.
    fn check_app_mesh(tmpl: &str, preset: &str, cap: usize) {
        let mut sim = drape_app(tmpl, preset, 120);
        let q = sim.drape_quality();
        let (_, gap) = sim.seam_gap_stats_mm();
        let zc = sim.zone_crossings();
        let zn = sim.zone_contact_count();
        let stats = sim.stats();
        eprintln!(
            "[app {tmpl}/{preset}] crossings {} poke {} crease {:.1}% gap {gap:.1} strain {:.1}% zone contacts {zn} wrong side {zc} verts {}",
            q.self_intersections, q.poke_through_count, q.sharp_crease_pct, stats.max_strain_pct, stats.vertex_count
        );
        assert!(sim.flat_positions.iter().all(|v| v.is_finite()));
        assert!(q.self_intersections <= cap, "{tmpl}/{preset}: {} crossing pairs (cap {cap})", q.self_intersections);
        assert_eq!(q.poke_through_count, 0, "{tmpl}/{preset}: {q:?}");
        assert!(q.sharp_crease_pct < 5.0, "{tmpl}/{preset}: {q:?}");
        assert!(gap < 2.0, "{tmpl}/{preset}: seam gap {gap:.1} mm");
        assert!(stats.max_strain_pct < 35.0, "{tmpl}/{preset}: strain {:.1}%", stats.max_strain_pct);
        // Sleeves and body panels that face each other stay outside each other.
        assert!(zc <= 30, "{tmpl}/{preset}: {zc} vertices inside the panel they face");
    }

    #[test]
    fn test_app_mesh_jersey_tee_stays_apart() {
        check_app_mesh("boxy_tee", "cotton_jersey_heavy", 300);
    }

    #[test]
    fn test_app_mesh_silk_tee_stays_apart() {
        check_app_mesh("boxy_tee", "silk_charmeuse", 350);
    }

    #[test]
    fn test_app_mesh_shirt_stays_apart() {
        check_app_mesh("band_collar_shirt", "cotton_poplin", 450);
    }

    #[test]
    fn test_app_mesh_jacket_stays_apart() {
        check_app_mesh("princess_jacket", "wool_suiting", 20);
    }

    #[test]
    fn test_sleeves_stay_outside_the_body_panels() {
        // Zone rule: at the armpit a sleeve and the body panel it faces meet outside to outside.
        for (tmpl, preset) in [
            ("boxy_tee", "cotton_jersey_heavy"),
            ("boxy_tee", "silk_charmeuse"),
            ("band_collar_shirt", "cotton_poplin"),
            ("crew_sweatshirt", "fleece_sweatshirt"),
        ] {
            let mut sim = drape(tmpl, preset, 120);
            let zc = sim.zone_crossings();
            let zn = sim.zone_contact_count();
            eprintln!("[zone {tmpl}/{preset}] zone contacts {zn}, on the wrong side {zc}");
            assert!(zn > 0, "{tmpl}/{preset}: the zone rule never engaged");
            assert!(zc <= 5, "{tmpl}/{preset}: {zc} sleeve/body vertices inside the panel they face");
        }
    }

    #[test]
    fn test_layered_outfits_keep_their_layers() {
        let tee = draft_variant("boxy_tee", &[("tee_chest_ease", "120")], None);
        let shirt = draft_variant("band_collar_shirt", &[], Some("shirt"));
        let jacket = draft_variant("princess_jacket", &[], Some("jacket"));
        let hoodie = draft_variant("pullover_hoodie", &[], Some("hoodie"));
        for (label, inner, outer, preset, cap) in [
            ("shirt under jacket", &shirt, &jacket, "wool_suiting", 1700),
            // The hood resting on the back keeps ~1000 crossings inside its folds.
            ("tee under hoodie", &tee, &hoodie, "fleece_sweatshirt", 2400),
        ] {
            let t0 = std::time::Instant::now();
            let mut run = run_layers(&[(inner.0.clone(), inner.1.clone(), 0), (outer.0.clone(), outer.1.clone(), 1)], preset, 0);
            let dress_time = t0.elapsed();
            run.sim.step(60);
            let q = run.sim.drape_quality();
            let crossings = run.sim.layer_crossings();
            let by_layer = intersections_by_layer(&run.sim);
            let stats = run.sim.stats();
            eprintln!(
                "[{label}] dressed in {dress_time:?}; crossings {} (inner {}, between {}, outer {}) wrong-side layer verts {crossings} of {} poke {} crease {:.1}% strain {:.1}%",
                q.self_intersections, by_layer.0, by_layer.1, by_layer.2, stats.vertex_count, q.poke_through_count, q.sharp_crease_pct, stats.max_strain_pct
            );
            assert!(run.sim.flat_positions.iter().all(|v| v.is_finite()));
            // Stacked layers stay in order: under 1% of the cloth under the layer below.
            assert!(crossings <= stats.vertex_count / 100, "{label}: {crossings} vertices on the wrong side of a layer");
            assert!(q.self_intersections <= cap, "{label}: {} crossing pairs (cap {cap})", q.self_intersections);
            assert!(q.poke_through_count <= 5, "{label}: {q:?}");
            assert!(q.sharp_crease_pct < 5.0, "{label}: {q:?}");
            // Dressing two garments natively takes ~10-20 s; this only catches a blow-up.
            assert!(dress_time.as_secs() < 90, "{label}: dressing took {dress_time:?}");
        }
    }

    #[test]
    fn test_stepping_in_chunks_matches_frame_by_frame() {
        // The app steps one frame per call, tests step many: both must run the same simulation.
        let (pieces, st) = draft_variant("boxy_tee", &[], None);
        let fabric = FabricSpec::from_preset("cotton_jersey_heavy");
        let m = BodyMeasurements::default();
        let mut a = ClothSimSession::new(&pieces, &st, &m, &fabric, AvatarPose::APose);
        let mut b = ClothSimSession::new(&pieces, &st, &m, &fabric, AvatarPose::APose);
        a.step(40);
        for _ in 0..40 {
            b.step(1);
        }
        let diff = a.flat_positions.iter().zip(&b.flat_positions).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
        assert!(diff == 0.0, "chunked and frame-by-frame stepping differ by {:.4} mm", diff * 1000.0);
    }

    #[test]
    fn test_self_collision_can_be_turned_off() {
        let (pieces, st) = draft_variant("boxy_tee", &[], None);
        let opts = crate::xpbd::Sim3dOptions { enable_self_collision: false, ..Default::default() };
        let materials = crate::material::MaterialSet::single(&FabricSpec::from_preset("cotton_jersey_heavy"));
        let mut sim = ClothSimSession::new_with_options(&pieces, &st, &BodyMeasurements::default(), &materials, AvatarPose::APose, AvatarBodyForm::Female, opts);
        sim.step(120);
        let q = sim.drape_quality();
        eprintln!("[self-collision off] {q:?} self_collision_enabled {}", sim.stats().self_collision_enabled);
        assert!(!sim.stats().self_collision_enabled);
        assert!(sim.flat_positions.iter().all(|v| v.is_finite()));
        assert_eq!(q.poke_through_count, 0);
        // And it does something when on: the same tee crosses itself less.
        let mut on = ClothSimSession::new_with_options(&pieces, &st, &BodyMeasurements::default(), &materials, AvatarPose::APose, AvatarBodyForm::Female, Default::default());
        on.step(120);
        let on = on.drape_quality();
        eprintln!("[self-collision on] {on:?}");
        assert!(on.self_intersections < q.self_intersections, "on {} vs off {}", on.self_intersections, q.self_intersections);
    }

    #[test]
    fn test_tuck_in_is_the_layer_order() {
        let tee = draft_variant("boxy_tee", &[("tee_chest_ease", "120")], None);
        let trousers = draft_variant("wide_pleat_trouser", &[], Some("trousers"));
        let preset = "cotton_jersey_heavy";
        for (name, tee_layer, trouser_layer) in [("tucked", 0u8, 1u8), ("untucked", 1, 0)] {
            let run = run_layers(
                &[(tee.0.clone(), tee.1.clone(), tee_layer), (trousers.0.clone(), trousers.1.clone(), trouser_layer)],
                preset,
                60,
            );
            let stats = run.sim.stats();
            let by_layer = intersections_by_layer(&run.sim);
            // Where is the tee hem relative to the trouser waist? Mean distance from the body of
            // tee vs trouser vertices in the band just below the waist.
            let lay = run.sim.vertex_layers();
            let waist = run.sim.avatar.waist_y;
            let (mut tee_d, mut tee_n, mut tr_d, mut tr_n) = (0.0f32, 0usize, 0.0f32, 0usize);
            for (i, p) in run.sim.flat_positions.chunks_exact(3).enumerate() {
                if p[1] < waist - 0.10 || p[1] > waist - 0.03 {
                    continue;
                }
                let d = run.sim.flat_clearance_mm[i];
                if lay[i] == tee_layer {
                    tee_d += d;
                    tee_n += 1;
                } else {
                    tr_d += d;
                    tr_n += 1;
                }
            }
            let (tee_d, tr_d) = (tee_d / tee_n.max(1) as f32, tr_d / tr_n.max(1) as f32);
            eprintln!(
                "{name}: intersections {} (between layers {}) crossings {} poke {} strain p99 {:.1}% | below waist: tee {tee_d:.1} mm, trousers {tr_d:.1} mm from the body",
                run.quality.self_intersections, by_layer.1, run.crossings, run.quality.poke_through_count, stats.max_strain_pct
            );
            if let Ok(dir) = std::env::var("MODELIST_LAYER_OBJ") {
                dump_obj(&run.sim, &format!("{dir}/{name}"));
            }
            assert!(run.sim.flat_positions.iter().all(|v| v.is_finite()));
            assert!(run.crossings <= stats.vertex_count / 100, "{name} crossings {}", run.crossings);
            if tee_n > 20 && tr_n > 20 {
                if tee_layer == 0 {
                    assert!(tee_d < tr_d, "tucked: the tee should sit under the trousers");
                } else {
                    assert!(tee_d > tr_d, "untucked: the tee should hang over the trousers");
                }
            }
        }
    }

    #[test]
    fn test_redressing_an_outer_layer_keeps_the_inner_one() {
        use crate::material::MaterialSet;
        let tee = draft_variant("boxy_tee", &[("tee_chest_ease", "120")], None);
        let trousers = draft_variant("wide_pleat_trouser", &[], Some("trousers"));
        let fabric = FabricSpec::from_preset("cotton_jersey_heavy");
        let mats = MaterialSet::single(&fabric);
        let m = BodyMeasurements::default();
        let build = |trouser_pieces: &[modelist_core::model::PatternPiece]| {
            let mut pieces = tee.0.clone();
            let mut layers = vec![0u8; pieces.len()];
            pieces.extend(trouser_pieces.iter().cloned());
            layers.extend(std::iter::repeat(1u8).take(trouser_pieces.len()));
            let mut st = tee.1.clone();
            st.bindings.extend(trousers.1.bindings.iter().cloned());
            (pieces, layers, st)
        };
        let (pieces, layers, st) = build(&trousers.0);
        let first = ClothSimSession::new_layered(&pieces, &layers, &st, &m, &mats, AvatarPose::APose, AvatarBodyForm::Female);
        let inner = first.vertex_layers().iter().filter(|&&l| l == 0).count();

        // Edit the trousers only (a different leg opening), then re-dress from layer 1.
        let edited = draft_variant("wide_pleat_trouser", &[("wt_leg_opening", "720")], Some("trousers"));
        let (pieces2, layers2, st2) = build(&edited.0);
        let t0 = std::time::Instant::now();
        let mut again = ClothSimSession::redress_from(&first, 1, &pieces2, &layers2, &st2, &m, &mats, AvatarPose::APose, AvatarBodyForm::Female);
        let start_time = t0.elapsed();
        assert_eq!(again.dressing_progress(), Some((2, 2)), "dressing resumes at the trousers");
        assert_eq!(
            &again.flat_positions[..inner * 3],
            &first.flat_positions[..inner * 3],
            "the tee keeps exactly the drape it had"
        );
        while again.dressing_progress().is_some() {
            again.step(1);
        }
        again.step(10);
        let q = again.drape_quality();
        eprintln!("redress start {start_time:?}, poke {}, crossings {}", q.poke_through_count, again.layer_crossings());
        assert!(again.flat_positions.iter().all(|v| v.is_finite()));
        assert!(again.layer_crossings() <= again.stats().vertex_count / 100);
    }

    /// Writes `<base>_avatar.obj` and `<base>_cloth.obj` (5th vertex value = layer * 10).
    /// Breakdown of the cloth-cloth intersections left in a draped scene.
    fn report_intersections(
        label: &str,
        sim: &ClothSimSession,
        pieces: &[modelist_core::model::PatternPiece],
        stitching: &modelist_core::model::StitchingGraph,
    ) {
        use std::collections::{BTreeMap, HashSet};
        let tris = sim.triangle_indices();
        let vp = sim.vertex_pieces();
        let lay = sim.vertex_layers();
        let pos = &sim.flat_positions;
        let p3 = |i: u32| Vec3::new(pos[i as usize * 3], pos[i as usize * 3 + 1], pos[i as usize * 3 + 2]);
        let mut sewn: HashSet<(u32, u32)> = HashSet::new();
        let pidx = |id| pieces.iter().position(|p| p.id == id).map(|i| i as u32);
        for b in &stitching.bindings {
            for ea in &b.interface_a.edges {
                for eb in &b.interface_b.edges {
                    if let (Some(a), Some(c)) = (pidx(ea.piece_id), pidx(eb.piece_id)) {
                        sewn.insert((a.min(c), a.max(c)));
                    }
                }
            }
        }
        let av = &sim.avatar;
        let band = |y: f32| {
            if y > av.bust_y + 0.08 { "shoulder/armpit" } else if y > av.waist_y { "bust-waist" } else if y > av.hip_y { "waist-hip" } else { "below hip" }
        };
        let pairs = crate::diagnostics::intersecting_pairs(pos, tris);
        let mut cat: BTreeMap<&str, usize> = BTreeMap::new();
        let mut by_pair: BTreeMap<String, usize> = BTreeMap::new();
        let mut by_band: BTreeMap<&str, usize> = BTreeMap::new();
        for &(a, b) in &pairs {
            let ta = [tris[a as usize * 3], tris[a as usize * 3 + 1], tris[a as usize * 3 + 2]];
            let tb = [tris[b as usize * 3], tris[b as usize * 3 + 1], tris[b as usize * 3 + 2]];
            let (pa, pb) = (vp[ta[0] as usize], vp[tb[0] as usize]);
            let (la, lb) = (lay[ta[0] as usize], lay[tb[0] as usize]);
            let ca = p3(ta[0]).add(p3(ta[1])).add(p3(ta[2])).scale(1.0 / 3.0);
            let cb = p3(tb[0]).add(p3(tb[1])).add(p3(tb[2])).scale(1.0 / 3.0);
            let na = p3(ta[1]).sub(p3(ta[0])).cross(p3(ta[2]).sub(p3(ta[0]))).normalized();
            let nb = p3(tb[1]).sub(p3(tb[0])).cross(p3(tb[2]).sub(p3(tb[0]))).normalized();
            let facing = if na.dot(nb) >= 0.3 { "stacked" } else if na.dot(nb) <= -0.3 { "facing" } else { "crossing" };
            let k = if la != lb {
                if facing == "stacked" { "between layers, stacked" } else { "between layers, side by side" }
            } else if pa == pb {
                if (ca.x > 0.0) != (cb.x > 0.0) { "same piece, L vs R copy" } else { "same piece (fold)" }
            } else if sewn.contains(&(pa.min(pb), pa.max(pb))) {
                "sewn pieces"
            } else {
                "unsewn pieces"
            };
            let k: &str = if la == lb { Box::leak(format!("L{la} {k}").into_boxed_str()) } else { k };
            *cat.entry(k).or_default() += 1;
            let (na_, nb_) = (&pieces[pa as usize].name, &pieces[pb as usize].name);
            let key = if na_ <= nb_ { format!("{na_} x {nb_} [{facing}]") } else { format!("{nb_} x {na_} [{facing}]") };
            *by_pair.entry(key).or_default() += 1;
            *by_band.entry(band(0.5 * (ca.y + cb.y))).or_default() += 1;
        }
        {
            let mut inside: BTreeMap<String, (usize, f32, f32)> = BTreeMap::new();
            for i in 0..pos.len() / 3 {
                let p = Vec3::new(pos[i * 3], pos[i * 3 + 1], pos[i * 3 + 2]);
                let d = sim.avatar.eval_sdf(p).0;
                if d < -0.0005 {
                    let e = inside.entry(pieces[vp[i] as usize].name.clone()).or_insert((0, 0.0, 0.0));
                    e.0 += 1;
                    e.1 = e.1.min(d * 1000.0);
                    e.2 += p.y / 1.0;
                }
            }
            for (k, (n, d, y)) in &inside {
                eprintln!("  inside the body: {k}: {n} verts, deepest {d:.1} mm, mean y {:.0} mm", 1000.0 * y / *n as f32);
            }
        }
        {
            let am = &sim.avatar_mesh;
            let mut hits: BTreeMap<String, (usize, f32)> = BTreeMap::new();
            for vi in 0..am.positions.len() / 3 {
                let p = Vec3::new(am.positions[vi * 3], am.positions[vi * 3 + 1], am.positions[vi * 3 + 2]);
                let n = Vec3::new(am.normals[vi * 3], am.normals[vi * 3 + 1], am.normals[vi * 3 + 2]);
                let inner = p.sub(n.scale(0.02));
                for t in 0..tris.len() / 3 {
                    let (a, b, c) = (p3(tris[t * 3]), p3(tris[t * 3 + 1]), p3(tris[t * 3 + 2]));
                    if (a.y.min(b.y).min(c.y) > p.y + 0.03) || (a.y.max(b.y).max(c.y) < p.y - 0.03) { continue; }
                    if let Some(sx) = crate::diagnostics::segment_triangle(p, inner, a, b, c) {
                        if sx * 0.02 > 0.0005 {
                            let e = hits.entry(format!("{} @ y {:.0} x {:.0} z {:.0}", pieces[vp[tris[t * 3] as usize] as usize].name, (p.y * 50.0).round() * 20.0, (p.x * 20.0).round() * 50.0, (p.z * 20.0).round() * 50.0)).or_insert((0, 0.0));
                            e.0 += 1;
                            e.1 = e.1.max(sx * 20.0);
                            if e.0 == 1 {
                                let hit = p.add(inner.sub(p).scale(sx));
                                eprintln!("    skin sdf {:.1} mm, hit point sdf {:.1} mm, normal {:?}", sim.avatar.eval_sdf(p).0 * 1000.0, sim.avatar.eval_sdf(hit).0 * 1000.0, n);
                            }
                            break;
                        }
                    }
                }
            }
            for (k, (n, d)) in &hits {
                eprintln!("  poke: {k}: {n} skin verts, depth {d:.1} mm");
            }
        }
        let q = sim.drape_quality();
        eprintln!("=== {label}: {} intersecting pairs, poke {}, verts {}", pairs.len(), q.poke_through_count, sim.stats().vertex_count);
        eprintln!("  by kind: {cat:?}");
        eprintln!("  by height: {by_band:?}");
        let mut v: Vec<_> = by_pair.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1));
        for (k, n) in v.iter().take(8) {
            eprintln!("    {n:5}  {k}");
        }
    }

    /// Robustness benchmark: final and worst intersection counts over garments and fabrics.
    #[test]
    #[ignore]
    fn bench_cloth_contacts() {
        use crate::material::MaterialSet;
        let m = BodyMeasurements::default();
        let cases = [
            ("boxy_tee", "cotton_jersey_heavy"),
            ("boxy_tee", "cotton_poplin"),
            ("boxy_tee", "silk_charmeuse"),
            ("pullover_hoodie", "fleece_sweatshirt"),
            ("pullover_hoodie", "jersey_knit"),
            ("band_collar_shirt", "cotton_poplin"),
            ("band_collar_shirt", "silk_charmeuse"),
            ("crew_sweatshirt", "fleece_sweatshirt"),
            ("jogger_pants", "fleece_sweatshirt"),
            ("princess_jacket", "wool_suiting"),
        ];
        let (mut sum_final, mut sum_peak) = (0usize, 0usize);
        let t0 = std::time::Instant::now();
        // MODELIST_APP=1: as the app runs it (adaptive mesh, the garment's own fabrics per role).
        let app = std::env::var("MODELIST_APP").is_ok();
        let only = std::env::var("MODELIST_SCENE").unwrap_or_default();
        for (tmpl, preset) in cases {
            if !only.is_empty() && !format!("{tmpl} {preset}").contains(only.as_str()) {
                continue;
            }
            let (pieces, st) = draft_variant(tmpl, &[], None);
            let fabric = FabricSpec::from_preset(preset);
            let mut sim = if app {
                let mut project = modelist_core::library::new_project(tmpl);
                project.components[0].fabric = fabric.clone();
                let opts = crate::xpbd::Sim3dOptions { mesh_spacing_mm: 0.0, ..Default::default() };
                let mut sim = ClothSimSession::start_dressing_with_options(&pieces, &vec![0; pieces.len()], &st, &m, &MaterialSet::from_project(&project), AvatarPose::APose, AvatarBodyForm::Female, opts);
                while sim.dressing_progress().is_some() {
                    sim.step(1);
                }
                sim
            } else {
                ClothSimSession::new_layered(&pieces, &vec![0; pieces.len()], &st, &m, &MaterialSet::single(&fabric), AvatarPose::APose, AvatarBodyForm::Female)
            };
            let mut peak = 0;
            for _ in 0..8 {
                // One frame per call, as the app steps.
                for _ in 0..15 {
                    sim.step(1);
                }
                peak = peak.max(sim.drape_quality().self_intersections);
            }
            let q = sim.drape_quality();
            let (_, gap) = sim.seam_gap_stats_mm();
            eprintln!("bench {tmpl:18} {preset:20} final {:5} peak {:5} poke {:3} crease {:.1}% gap {gap:.1} strain {:.1}%", q.self_intersections, peak, q.poke_through_count, q.sharp_crease_pct, sim.stats().max_strain_pct);
            if std::env::var("MODELIST_REPORT").is_ok() {
                report_intersections(tmpl, &sim, &pieces, &st);
            }
            sum_final += q.self_intersections;
            sum_peak += peak;
        }
        eprintln!("bench TOTAL final {sum_final} peak {sum_peak} in {:?}", t0.elapsed());
    }

    #[test]
    #[ignore]
    fn investigate_cloth_contacts() {
        use crate::material::MaterialSet;
        let m = BodyMeasurements::default();
        let which = std::env::var("MODELIST_INV").unwrap_or_default();
        let only = std::env::var("MODELIST_SCENE").unwrap_or_default();
        let preset_override = std::env::var("MODELIST_PRESET").ok();
        let singles: &[(&str, &str)] = if which == "layers" { &[] } else { &[
            ("boxy_tee", "cotton_jersey_heavy"),
            ("band_collar_shirt", "cotton_poplin"),
            ("princess_jacket", "wool_suiting"),
            ("pullover_hoodie", "fleece_sweatshirt"),
            ("wide_pleat_trouser", "wool_suiting"),
        ] };
        for &(tmpl, preset) in singles {
            if !only.is_empty() && !tmpl.contains(only.as_str()) {
                continue;
            }
            let (pieces, st) = draft_variant(tmpl, &[], None);
            let preset = preset_override.as_deref().unwrap_or(preset);
            let t0 = std::time::Instant::now();
            let fabric = FabricSpec::from_preset(preset);
            let mut sim = ClothSimSession::new_layered(
                &pieces, &vec![0; pieces.len()], &st, &m, &MaterialSet::single(&fabric),
                AvatarPose::APose, AvatarBodyForm::Female,
            );
            let mut series = vec![sim.drape_quality().self_intersections];
            for _ in 0..8 {
                sim.step(15);
                series.push(sim.drape_quality().self_intersections);
            }
            let q = sim.drape_quality();
            let (_, gap) = sim.seam_gap_stats_mm();
            eprintln!("{tmpl}: {:?}; intersections every 15 frames {series:?}; poke {} crease {:.1}% gap {gap:.1} strain {:.1}%", t0.elapsed(), q.poke_through_count, q.sharp_crease_pct, sim.stats().max_strain_pct);
            report_intersections(tmpl, &sim, &pieces, &st);
            if let Ok(dir) = std::env::var("MODELIST_LAYER_OBJ") {
                dump_obj_pieces(&sim, &format!("{dir}/{tmpl}"));
            }
        }
        if which == "singles" {
            return;
        }
        let tee = draft_variant("boxy_tee", &[("tee_chest_ease", "120")], None);
        let outer_tee = draft_variant("boxy_tee", &[("tee_chest_ease", "300"), ("tee_body_len", "back_waist_len + 180")], Some("outer"));
        let shirt = draft_variant("band_collar_shirt", &[], Some("shirt"));
        let jacket = draft_variant("princess_jacket", &[], Some("jacket"));
        let hoodie = draft_variant("pullover_hoodie", &[], Some("hoodie"));
        for (label, inner, outer, preset) in [
            ("tee under tee", &tee, &outer_tee, "cotton_jersey_heavy"),
            ("shirt under jacket", &shirt, &jacket, "wool_suiting"),
            ("tee under hoodie", &tee, &hoodie, "fleece_sweatshirt"),
        ] {
            if let Ok(only) = std::env::var("MODELIST_SCENE") {
                if !label.contains(only.as_str()) {
                    continue;
                }
            }
            let t0 = std::time::Instant::now();
            let mut run = run_layers(&[(inner.0.clone(), inner.1.clone(), 0), (outer.0.clone(), outer.1.clone(), 1)], preset, 0);
            let mut series = vec![run.sim.drape_quality().self_intersections];
            for _ in 0..4 {
                run.sim.step(15);
                series.push(run.sim.drape_quality().self_intersections);
            }
            let q = run.sim.drape_quality();
            eprintln!("{label}: dressed in {:?}; intersections every 15 frames {series:?}; crossings {} poke {} crease {:.1}%", t0.elapsed(), run.sim.layer_crossings(), q.poke_through_count, q.sharp_crease_pct);
            let mut pieces = inner.0.clone();
            pieces.extend(outer.0.iter().cloned());
            let mut st = inner.1.clone();
            st.bindings.extend(outer.1.bindings.iter().cloned());
            report_intersections(label, &run.sim, &pieces, &st);
            if let Ok(dir) = std::env::var("MODELIST_LAYER_OBJ") {
                dump_obj_pieces(&run.sim, &format!("{dir}/{}", label.replace(' ', "_")));
                for (i, p) in pieces.iter().enumerate() { eprintln!("piece {i}: {}", p.name); }
            }
        }
    }

    /// Like `dump_obj`, with each cloth vertex's piece index as its 4th value.
    fn dump_obj_pieces(sim: &ClothSimSession, base: &str) {
        use std::fmt::Write as _;
        dump_obj(sim, base);
        let mut c = String::new();
        let vp = sim.vertex_pieces();
        for (i, p) in sim.flat_positions.chunks_exact(3).enumerate() {
            let _ = writeln!(c, "v {} {} {} {}", p[0], p[1], p[2], vp[i]);
        }
        for f in sim.triangle_indices().chunks_exact(3) {
            let _ = writeln!(c, "f {} {} {}", f[0] + 1, f[1] + 1, f[2] + 1);
        }
        std::fs::write(format!("{base}_cloth.obj"), c).unwrap();
    }

    fn dump_obj(sim: &ClothSimSession, base: &str) {
        use std::fmt::Write as _;
        let mut a = String::new();
        let am = &sim.avatar_mesh;
        for p in am.positions.chunks_exact(3) {
            let _ = writeln!(a, "v {} {} {}", p[0], p[1], p[2]);
        }
        for f in am.indices.chunks_exact(3) {
            let _ = writeln!(a, "f {} {} {}", f[0] + 1, f[1] + 1, f[2] + 1);
        }
        std::fs::write(format!("{base}_avatar.obj"), a).unwrap();
        let mut c = String::new();
        let lay = sim.vertex_layers();
        for (i, p) in sim.flat_positions.chunks_exact(3).enumerate() {
            let _ = writeln!(c, "v {} {} {} {}", p[0], p[1], p[2], lay.get(i).copied().unwrap_or(0) as f32 * 10.0);
        }
        for f in sim.triangle_indices().chunks_exact(3) {
            let _ = writeln!(c, "f {} {} {}", f[0] + 1, f[1] + 1, f[2] + 1);
        }
        std::fs::write(format!("{base}_cloth.obj"), c).unwrap();
    }
}
