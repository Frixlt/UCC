// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

#[test]
fn curve_clamp_undo_redo_and_explicit_dropdown_actions() {
    let mut v = vm(2, 0);
    if let Some(fans) = v.draft.fans.as_mut() {
        fans.table_cpu[0].temp = 10;
    }
    let first = v.points()[0].1;
    // Nothing is pre-focused on curve open; point:inc requires selecting a point first.
    assert_eq!(v.curve_selected, None);
    assert!(v.command("point:inc").is_none());
    assert_eq!(v.points()[0].1, first);
    v.command("point:next");
    assert_eq!(v.curve_selected, Some(0));
    v.command("point:inc");
    assert!(v.message.is_none());
    let second = v.points()[0].1;
    assert_eq!(second, if first == 0 { 20 } else { first + 1 });
    v.command("curve-undo");
    assert!(v.message.is_none());
    assert_eq!(v.points()[0].1, first);
    v.command("curve-redo");
    assert!(v.message.is_none());
    assert_eq!(v.points()[0].1, second);

    let mut v1 = vm(1, 0);
    v1.command("set-profile-gov:powersave");
    assert!(v1.message.is_none());
    v1.command("set-profile-epp:balance_performance");
    assert!(v1.message.is_none());
    // Selecting the two already-saved values is a no-op.
    assert!(!v1.draft.dirty.contains(&1));
    v1.command("set-profile-gov:performance");
    assert!(v1.message.is_none());
    v1.command("set-policy:ac:governor:powersave");
    assert!(v1.message.is_none());
    v1.command("set-device:0:ac:auto");
    assert!(v1.message.is_none());
    assert!(v1.draft.dirty.contains(&1) && v1.draft.dirty.contains(&3));
    v1.command("discard-policy");
    assert!(v1.message.is_none());
    assert!(!v1.draft.dirty.contains(&3));
    v1.change(Route(3, 0));
    v1.command("jump-policy");
    assert_eq!(v1.route, Route(1, 0));
    assert_eq!(v1.editor_subtab, 1);

    // Compact monitor tooltip ranks > 8 series to avg + top 5 + overflow row
    use slint::Model;
    let avg = ucc_ui::TimeSeriesItem {
        samples: std::rc::Rc::new(slint::VecModel::from(vec![ucc_ui::ChartSample {
            offset_ms: 0,
            value: 20.0,
        }]))
        .into(),
        scale_max: 100.0,
        id: 10,
        label: "CPU avg".into(),
        value: "20%".into(),
        unit: "%".into(),
        color_kind: 0,
        path: Default::default(),
        dashed: false,
    };
    let mut list = vec![avg];
    for i in 0..12 {
        list.push(ucc_ui::TimeSeriesItem {
            samples: std::rc::Rc::new(slint::VecModel::from(vec![ucc_ui::ChartSample {
                offset_ms: 0,
                value: (i * 5) as f32,
            }]))
            .into(),
            scale_max: 100.0,
            id: 100 + i,
            label: format!("C{i:02}").into(),
            value: "".into(),
            unit: "%".into(),
            color_kind: 1,
            path: Default::default(),
            dashed: false,
        });
    }
    let rows = view::tip_rows(
        std::rc::Rc::new(slint::VecModel::from(list)).into(),
        0,
        "below".into(),
    );
    assert_eq!(rows.row_count(), 7);
    assert_eq!(rows.row_data(0).map(|r| r.label), Some("CPU avg".into()));
    assert_eq!(rows.row_data(0).map(|r| r.value), Some("20%".into()));
    assert_eq!(rows.row_data(1).map(|r| r.label), Some("C11".into()));
    assert_eq!(rows.row_data(6).map(|r| r.label), Some("+7 · below".into()));
}

#[test]
fn forecast_single_drag_undo_fan_id_labels_and_safe_floor_drag() {
    use std::collections::VecDeque;

    // 1. Forecast moves horizontally along rising/falling temp trend onto curve target, vertical when flat.
    let v = vm(2, 0);
    let pts = v.points();
    let mut rising = VecDeque::new();
    for t in [50, 52, 54, 56, 58, 60] {
        rising.push_back((t, 30.));
    }
    let proj_rise = crate::forecast::project(&pts, false, 20, true, &rising, (60., 30.));
    let end_rise = *proj_rise.last().unwrap();
    assert!(end_rise.0 > 60.);
    assert!(
        (end_rise.1 - crate::forecast::target(&pts, end_rise.0, false, 20, true)).abs() < 1.0,
        "forecast must converge onto target curve: {end_rise:?}"
    );
    let flat: VecDeque<(i32, f32)> = [(55, 30.), (55, 32.), (55, 34.)].into();
    let proj_flat = crate::forecast::project(&pts, false, 20, true, &flat, (55., 34.));
    assert!((proj_flat.last().unwrap().0 - 55.).abs() < 0.01);

    // 2. Single pointer drag produces ONE undo entry; Ctrl+Z undoes whole drag, Ctrl+Y redoes it.
    let mut vd = vm(2, 0);
    let initial = vd.points();
    vd.command("curve-begin");
    vd.edit_curve(6, false, 0.0, 0.45);
    vd.edit_curve(6, false, 0.0, 0.60);
    vd.edit_curve(6, false, 0.0, 0.72);
    vd.command("curve-end");
    assert_eq!(vd.curve_undo.len(), 1);
    assert_ne!(vd.points(), initial);
    vd.command("curve-undo");
    assert_eq!(vd.points(), initial);
    vd.command("curve-redo");
    assert_eq!(vd.points()[6].1, 72);

    // 5. Raw custom fan profile IDs resolve to human-readable catalog names.
    let mut vf = vm(2, 0);
    vf.data.insert(
        "GetCustomFanProfilesJSON",
        json!([{"id":"frixit-tcc-l287pgdbmxpmks8k","name":"type c (TCC Balanced)","json":{}}]),
    );
    assert_eq!(
        vf.fan_label("frixit-tcc-l287pgdbmxpmks8k"),
        "type c (TCC Balanced)"
    );
    let custom_entry = vf.fan_entry("frixit-tcc-l287pgdbmxpmks8k").unwrap();
    assert!(vf.fan_same(custom_entry, "frixit-tcc-l287pgdbmxpmks8k"));
    assert!(vf.fan_same(custom_entry, "type c (TCC Balanced)"));

    // 6. Dragging 80 °C knot to the bottom clamps it at 80% without pulling lower points down.
    let mut vs = vm(2, 0);
    let before = vs.points();
    let idx80 = before.iter().position(|(t, _)| *t == 80).unwrap();
    vs.edit_curve(idx80 as i32, false, 0.0, 0.0);
    let after = vs.points();
    assert_eq!(after[idx80].1, 80);
    assert_eq!(after[idx80 - 1].1, before[idx80 - 1].1);
    assert_eq!(after[idx80 - 2].1, before[idx80 - 2].1);
}

#[test]
fn curve_point_add_confirm_cancel_and_undo() -> Result<()> {
    let mut v = vm(2, 0);
    let initial = v.points();
    // 62°C sits cleanly between 60°C and 65°C in the Balanced curve.
    let frac62 = (62.0 - 20.0) / 80.0;
    assert!(v
        .command(&format!("curve-add-prompt:{frac62}:100:200:800:300"))
        .is_none());
    assert!(matches!(
        v.curve_prompt.map(|p| p.op),
        Some(CurvePointOp::Add { temp: 62, .. })
    ));
    assert_eq!(v.points().len(), initial.len());

    // Cancelling leaves points unchanged.
    assert!(v.command("curve-prompt-cancel").is_none());
    assert!(v.curve_prompt.is_none());
    assert_eq!(v.points(), initial);

    // Re-open and confirm insertion.
    assert!(v.prompt_add_curve_point(frac62, 100.0, 200.0, 800.0, 300.0));
    let expected_speed = match v.curve_prompt.map(|p| p.op) {
        Some(CurvePointOp::Add { speed, .. }) => speed,
        other => return Err(format!("unexpected prompt state: {other:?}").into()),
    };
    assert!(v.command("curve-prompt-confirm").is_none());
    assert!(v.curve_prompt.is_none());
    let added = v.points();
    assert_eq!(added.len(), initial.len() + 1);
    let pos = added
        .iter()
        .position(|&(t, _)| t == 62)
        .ok_or("missing inserted 62°C point")?;
    assert_eq!(added[pos].1, expected_speed);
    assert_eq!(added[pos].1, fan_floor(62, added[pos].1, false));
    assert_eq!(v.curve_selected, Some(pos));
    assert!(v.draft.dirty.contains(&2));
    let fan = v.draft.fans.as_ref().ok_or("missing fan draft")?;
    ucc_core::FanCurve::validate_slice(&fan.table_cpu)?;

    // Duplicate temperature (62°C already present) is rejected.
    assert!(!v.prompt_add_curve_point(frac62, 100.0, 200.0, 800.0, 300.0));
    assert!(v.curve_prompt.is_none());

    // Undo / redo restores exact point count and curve.
    assert!(v.command("curve-undo").is_none());
    assert_eq!(v.points(), initial);
    assert!(v.command("curve-redo").is_none());
    assert_eq!(v.points(), added);

    // Clicking curve-line-hit hits the line between knots, not on knots themselves.
    let knots = [
        ucc_ui::CurveKnot {
            x: 0.0,
            y: 138.0 / 140.0,
            selected: false,
        },
        ucc_ui::CurveKnot {
            x: 0.5,
            y: (138.0 - 134.0 * 0.5) / 140.0,
            selected: false,
        },
        ucc_ui::CurveKnot {
            x: 1.0,
            y: 4.0 / 140.0,
            selected: false,
        },
    ];
    let knots_rc: slint::ModelRc<ucc_ui::CurveKnot> =
        std::rc::Rc::new(slint::VecModel::from(knots.to_vec())).into();
    // Midpoint between 60°C (0.5) and 100°C (1.0) -> x=0.75 (80°C), halfway in y
    let mid_y = ((138.0 - 134.0 * 0.5) / 140.0 + 4.0 / 140.0) * 0.5;
    assert!(view::curve_line_hit(
        knots_rc.clone(),
        false,
        true,
        0.75,
        mid_y,
        800.0,
        300.0
    ));
    // Directly on knot 1 (x=0.5) -> false (handled by knot drag/right-click)
    assert!(!view::curve_line_hit(
        knots_rc,
        false,
        true,
        0.5,
        (138.0 - 134.0 * 0.5) / 140.0,
        800.0,
        300.0,
    ));
    Ok(())
}

#[test]
fn curve_point_delete_confirm_cancel_min_guard_and_undo() -> Result<()> {
    let mut v = vm(2, 0);
    let initial = v.points();
    let idx = 5;
    let (target_t, target_s) = initial[idx];

    // Right-click knot -> shows Delete prompt without modifying curve.
    assert!(v
        .command(&format!("curve-del-prompt:{idx}:350:420"))
        .is_none());
    assert_eq!(v.curve_selected, Some(idx));
    assert!(matches!(
        v.curve_prompt.map(|p| p.op),
        Some(CurvePointOp::Delete {
            index,
            temp,
            speed,
        }) if index == idx && temp == target_t && speed == target_s
    ));
    assert_eq!(v.points(), initial);

    // Generic cancel (backdrop/Escape) closes prompt without deleting.
    assert!(v.command("cancel").is_none());
    assert!(v.curve_prompt.is_none());
    assert_eq!(v.points(), initial);

    // Re-open and confirm deletion.
    assert!(v.prompt_delete_curve_point(idx, 350.0, 420.0));
    assert!(v.command("curve-prompt-confirm").is_none());
    assert!(v.curve_prompt.is_none());
    let deleted = v.points();
    assert_eq!(deleted.len(), initial.len() - 1);
    assert!(!deleted.iter().any(|&(t, _)| t == target_t));
    assert!(v.draft.dirty.contains(&2));

    // Undo restores the deleted point cleanly.
    assert!(v.command("curve-undo").is_none());
    assert_eq!(v.points(), initial);

    // Delete down to 2 points; further deletion is refused.
    while v.points().len() > 2 {
        let len = v.points().len();
        assert!(v.prompt_delete_curve_point(len - 2, 300.0, 300.0));
        assert!(v.confirm_curve_point());
    }
    assert_eq!(v.points().len(), 2);
    assert!(!v.prompt_delete_curve_point(0, 100.0, 300.0));
    assert!(v.curve_prompt.is_none());
    Ok(())
}

#[test]
fn curve_point_add_and_delete_on_pump_curve() -> Result<()> {
    let mut v = vm(2, 2);
    assert_eq!(v.channel, 3);
    let initial = v.points();
    // Choose a temperature missing from the pump curve.
    let missing_t = (25..=95)
        .find(|t| !initial.iter().any(|&(pt, _)| pt == *t))
        .ok_or("no free pump temperature")?;
    let frac = (missing_t as f32 - 20.0) / 80.0;
    assert!(v.prompt_add_curve_point(frac, 100.0, 200.0, 800.0, 250.0));
    assert!(matches!(
        v.curve_prompt.map(|p| p.op),
        Some(CurvePointOp::Add { temp, .. }) if temp == missing_t
    ));
    assert!(v.confirm_curve_point());
    let after_add = v.points();
    assert_eq!(after_add.len(), initial.len() + 1);
    let fan = v.draft.fans.as_ref().ok_or("missing fan draft")?;
    ucc_core::PumpPoint::validate_slice(&fan.table_pump)?;

    // Delete that newly added point, then undo.
    let del_idx = after_add
        .iter()
        .position(|&(t, _)| t == missing_t)
        .ok_or("missing added pump point")?;
    assert!(v.prompt_delete_curve_point(del_idx, 300.0, 350.0));
    assert!(v.confirm_curve_point());
    assert_eq!(v.points(), initial);
    assert!(v.undo_curve());
    assert_eq!(v.points(), after_add);

    // Minimum 1 point guard on pump curve.
    while v.points().len() > 1 {
        assert!(v.prompt_delete_curve_point(0, 100.0, 200.0));
        assert!(v.confirm_curve_point());
    }
    assert_eq!(v.points().len(), 1);
    assert!(!v.prompt_delete_curve_point(0, 100.0, 200.0));
    assert!(v.curve_prompt.is_none());
    Ok(())
}
