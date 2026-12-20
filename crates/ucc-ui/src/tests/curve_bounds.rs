// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;

#[test]
fn curve_add_on_legacy_sub_min_segment_stays_on_line_and_applies() -> Result<()> {
    let mut v = vm(2, 0);
    let fans = v.draft.fans.as_mut().ok_or("missing fan draft")?;
    fans.table_cpu = [
        (0, 10),
        (40, 10),
        (50, 20),
        (60, 30),
        (70, 50),
        (80, 80),
        (85, 100),
        (100, 100),
    ]
    .into_iter()
    .map(|(t, s)| ucc_core::FanPoint::new(t, s))
    .collect();
    assert_eq!(v.fans_min_speed(), 20);

    // Clicking at 45 °C on the (40°->10%, 50°->20%) segment proposes 15% right on the line.
    let frac45 = (45.0 - 20.0) / 80.0;
    assert!(v.prompt_add_curve_point(frac45, 100.0, 200.0, 800.0, 300.0));
    assert_eq!(
        v.curve_prompt.map(|p| p.op),
        Some(CurvePointOp::Add {
            temp: 45,
            speed: 15,
        })
    );
    assert!(v.confirm_curve_point());
    let fan = v.draft.fans.as_ref().ok_or("missing fan draft")?;
    ucc_core::FanCurve::validate_slice(&fan.table_cpu)?;
    assert_eq!(v.points()[2], (45, 15));

    // Profiles containing legacy <min_speed points can still be temporarily applied.
    assert!(v.cooling_call(false).is_some());
    Ok(())
}

#[test]
fn curve_zero_min_speed_unlocks_full_range_and_linear_ramp() -> Result<()> {
    let mut v = vm(2, 0);
    let mut sys = v.get("GetSystemInfoJSON").clone();
    sys["fansMinSpeed"] = json!(0);
    v.data.insert("GetSystemInfoJSON", sys);
    assert_eq!(v.fans_min_speed(), 0);

    let fans = v.draft.fans.as_mut().ok_or("missing fan draft")?;
    fans.table_cpu = [(20, 0), (40, 0), (60, 20), (75, 50), (80, 80), (90, 100)]
        .into_iter()
        .map(|(t, s)| ucc_core::FanPoint::new(t, s))
        .collect();

    // Stepping up from 0% increments cleanly by 1% instead of jumping to 20%.
    v.curve_selected = Some(0);
    v.command("point:inc");
    assert_eq!(v.points()[0].1, 1);
    v.wheel_curve(0, 1, false);
    assert_eq!(v.points()[0].1, 2);
    v.wheel_curve(0, -1, false);
    assert_eq!(v.points()[0].1, 1);
    v.wheel_curve(0, -1, false);
    assert_eq!(v.points()[0].1, 0);
    v.set_point(1, 0);
    assert_eq!(v.points()[1].1, 0);

    // Adding a point between (40°, 0%) and (60°, 20%) at 50° follows the continuous ramp -> 10%.
    let frac50 = (50.0 - 20.0) / 80.0;
    assert!(v.prompt_add_curve_point(frac50, 100.0, 200.0, 800.0, 300.0));
    assert_eq!(
        v.curve_prompt.map(|p| p.op),
        Some(CurvePointOp::Add {
            temp: 50,
            speed: 10,
        })
    );
    assert!(v.confirm_curve_point());
    assert_eq!(v.points()[2], (50, 10));

    // SAFE-HW-003 remains strictly enforced at >=80°C and >=90°C.
    let idx80 = v.points().iter().position(|&(t, _)| t == 80).unwrap();
    v.set_point(idx80, 5);
    assert_eq!(v.points()[idx80].1, 80);
    let idx90 = v.points().iter().position(|&(t, _)| t == 90).unwrap();
    v.set_point(idx90, 10);
    assert_eq!(v.points()[idx90].1, 100);
    Ok(())
}

#[test]
fn curve_selection_clears_on_route_profile_and_channel_switch() {
    let mut v = vm(2, 0);
    assert_eq!(v.curve_selected, None);

    // Wheel without an explicit point hover or selection does nothing.
    let before = v.points();
    v.wheel_curve(-1, 1, false);
    assert_eq!(v.points(), before);
    assert_eq!(v.curve_selected, None);

    // Explicitly stepping selects index 0 (next) or last (prev).
    v.command("point:next");
    assert_eq!(v.curve_selected, Some(0));

    // Switching channels clears curve focus.
    v.command("channel:1");
    assert_eq!(v.curve_selected, None);

    // Hovering a specific knot selects it cleanly, then switching tabs/routes clears focus.
    v.set_point(2, v.points()[2].1);
    assert_eq!(v.curve_selected, Some(2));
    v.change(Route(1, 0));
    assert_eq!(v.curve_selected, None);
    v.change(Route(2, 0));
    assert_eq!(v.curve_selected, None);

    // Selecting a knot and rolling back / reloading profile clears curve focus too.
    v.command("point:next");
    assert_eq!(v.curve_selected, Some(0));
    v.restore(2);
    assert_eq!(v.curve_selected, None);
}

#[test]
fn curve_endpoints_cannot_be_deleted_on_fan_curves() -> Result<()> {
    let mut v = vm(2, 0);
    let len = v.points().len();
    assert!(len >= 3);
    let last = len - 1;

    // Neither the leftmost nor the rightmost endpoint can be prompted or deleted.
    assert!(!v.prompt_delete_curve_point(0, 100.0, 480.0));
    assert!(v.curve_prompt.is_none());
    assert!(v.command("curve-del-prompt:0:100:480").is_none());
    assert_eq!(v.message, Some(ucc_i18n::Message::CurveEndpointProtected));
    assert!(!v.prompt_delete_curve_point(last, 850.0, 220.0));
    assert!(v.curve_prompt.is_none());
    assert!(v
        .command(&format!("curve-del-prompt:{last}:850:220"))
        .is_none());
    assert_eq!(v.message, Some(ucc_i18n::Message::CurveEndpointProtected));
    assert!(v.curve_prompt.is_none());

    // Defense in depth: even a forged Delete prompt for index 0 or last is rejected on confirm.
    let (t0, s0) = v.points()[0];
    v.curve_prompt = Some(CurvePointPrompt {
        op: CurvePointOp::Delete {
            index: 0,
            temp: t0,
            speed: s0,
        },
        anchor_x: 100.0,
        anchor_y: 480.0,
    });
    assert!(!v.confirm_curve_point());
    let (tl, sl) = v.points()[last];
    v.curve_prompt = Some(CurvePointPrompt {
        op: CurvePointOp::Delete {
            index: last,
            temp: tl,
            speed: sl,
        },
        anchor_x: 850.0,
        anchor_y: 220.0,
    });
    assert!(!v.confirm_curve_point());
    assert_eq!(v.points().len(), len);
    Ok(())
}
