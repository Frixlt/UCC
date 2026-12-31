// SPDX-License-Identifier: GPL-3.0-or-later
//! Offscreen rendering and interaction checks.

use super::{
    mock::{sample, Mock},
    studio::Studio,
};
use crate::{
    ipc::{Call, Route},
    style, Result,
};
use serde_json::json;
use slint::{ComponentHandle, PhysicalSize};
use std::rc::Rc;

#[test]
fn dirty_strip() -> Result<()> {
    use slint::Model;
    let mut s = Studio::new()?;
    let orig_leases = s.vm.get("GetActiveLeasesJSON").clone();
    s.vm.data
        .insert("GetActiveLeasesJSON", json!({"leases": []}));
    s.view.update(&s.ui, &s.vm)?;
    s.draw();
    s.draw();
    assert!(
        s.ui.get_scroll_max() <= 0.5,
        "default overview at 1200x780 should not scroll, overflow={}",
        s.ui.get_scroll_max()
    );
    s.vm.data.insert("GetActiveLeasesJSON", orig_leases);
    s.view.update(&s.ui, &s.vm)?;
    s.draw();
    s.draw();
    s.ui.set_phase(719);
    s.draw();
    let prev = s.pixels.clone();
    s.view.advance_wave(&s.ui);
    let (x, y, w, h) = s.draw();
    assert!(w > 0 && w <= 722 && h <= 140, "{x} {y} {w} {h}");
    let mut moved = 0;
    for row in y..y + h as i32 {
        for col in x + w as i32 / 4..x + 3 * w as i32 / 4 {
            let i = (row * 1200 + col) as usize;
            let p = s.pixels[i];
            let q = prev[i + 1];
            assert_eq!((p.red, p.blue, p.green), (q.red, q.blue, q.green));
            moved += usize::from(p.red != prev[i].red);
        }
    }
    assert!(moved > 200);
    assert_eq!(s.draw(), (0, 0, 0, 0));

    let style = s.ui.global::<ucc_ui::Style>();
    assert!(style.invoke_coolant_path(0, 0).is_empty());
    for (level, period) in [(1, 26), (2, 21), (3, 14)] {
        let start = style.invoke_coolant_path(level, 0);
        assert_ne!(start, style.invoke_coolant_path(level, 1));
        assert_eq!(start, style.invoke_coolant_path(level, period));
    }
    let original = s.ui.get_threads();
    let mut client = Mock::default();
    s.vm.command("activate:turbo")
        .ok_or("activate")?
        .checked(&mut client)?;
    let active = Call::Read("GetActiveProfileJSON").checked(&mut client)?;
    assert_eq!(active["id"], "turbo");
    s.vm.data.insert("GetActiveProfileJSON", active);
    s.view.update(&s.ui, &s.vm)?;
    assert_eq!(s.ui.get_threads(), original);
    s.draw();
    for _ in 0..6 {
        s.view.advance_wave(&s.ui);
        let (_, _, w, h) = s.draw();
        assert!(w > 0 && w <= 722 && h <= 140, "{w} {h}");
    }
    assert_eq!(s.ui.get_phase(), 6);
    let midway = s.ui.get_threads();
    assert_ne!(midway, original);
    s.vm.power = crate::settings::PowerSource::Battery;
    s.view.update(&s.ui, &s.vm)?;
    assert!(!s.ui.get_anim_active());
    let settled = s.ui.get_threads();
    assert_ne!(settled, midway);
    s.view.update(&s.ui, &s.vm)?;
    assert_eq!(s.ui.get_threads(), settled);

    let clicked = Rc::new(std::cell::RefCell::new(String::new()));
    let record = clicked.clone();
    s.ui.on_action(move |cmd| *record.borrow_mut() = cmd.to_string());
    use slint::platform::{PointerEventButton, WindowEvent};
    for (x, y, expected) in [
        (592., 314., "overview-gpu"),
        (625., 314., "overview-gpu"),
        (860., 464., "hub:9"),
        (97., 301., "hub:9"),
        (1148., 34., "language"),
        (100., 205., "hub:1"),
        (100., 680., "jump:7:0"),
        (100., 100., "search"),
    ] {
        let position = slint::LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        s.ui.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        s.ui.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        assert_eq!(clicked.borrow().as_str(), expected);
    }
    s.vm.command("home-edit");
    s.view.update(&s.ui, &s.vm)?;
    s.draw();
    let button = PointerEventButton::Left;
    let position = slint::LogicalPosition::new(280., 243.);
    s.ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    s.ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    let position = slint::LogicalPosition::new(280., 331.);
    s.ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    s.ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    assert_eq!(clicked.borrow().as_str(), "home-move:1:3");
    s.vm.command("home-edit");
    s.vm.command("language");
    s.view.update(&s.ui, &s.vm)?;
    s.draw();
    assert_eq!(s.ui.get_hub(), 6);
    assert_eq!(style::THEMES[0], "dark");
    chart_interaction(&mut s, &clicked)?;
    manual_slider_interaction(&mut s)?;
    let record = clicked.clone();
    s.ui.on_action(move |cmd| *record.borrow_mut() = cmd.to_string());
    sample(&mut s.vm, Route(2, 1));
    s.view.update(&s.ui, &s.vm)?;
    s.ui.invoke_top();
    s.draw();
    for _ in 0..3 {
        clicked.borrow_mut().clear();
        s.click(1005., 169.);
        s.click(1005., 205.);
        assert_eq!(clicked.borrow().as_str(), "set-fan-base:Silent");
    }
    s.click(1005., 169.);
    s.click(1005., 169.);
    // Escape closes the layer without choosing an item. Arrows and Return
    // must operate the next open list after repeated pointer dismissals.
    clicked.borrow_mut().clear();
    let key = |s: &mut Studio, key: slint::platform::Key| {
        s.ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        s.ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        s.draw();
    };
    s.click(1005., 169.);
    key(&mut s, slint::platform::Key::Escape);
    assert!(clicked.borrow().is_empty());
    s.click(1005., 169.);
    key(&mut s, slint::platform::Key::DownArrow);
    key(&mut s, slint::platform::Key::Return);
    assert_eq!(clicked.borrow().as_str(), "set-fan-base:Silent");
    s.click(529., 259.);
    assert_eq!(clicked.borrow().as_str(), "delete-fan:Silent");
    s.vm.command(&clicked.borrow());
    s.view.update(&s.ui, &s.vm)?;
    assert_eq!(s.ui.get_fan_base_choices().row_count(), 5);
    assert!(s.ui.get_remove_prompt().contains("Silent"));
    s.draw();
    s.vm.command("confirm");
    s.view.update(&s.ui, &s.vm)?;
    assert!(s.ui.get_can_undo_removal());
    assert_eq!(s.ui.get_fan_base_choices().row_count(), 5);
    assert_eq!(s.ui.get_cool_presets().row_count(), 4);

    // A missing speed must never be shown as the forecast value.
    sample(&mut s.vm, Route(2, 0));
    s.vm.data.insert("GetFanDataCPU", json!({"temp":66}));
    s.vm.record_fans();
    s.view.update(&s.ui, &s.vm)?;
    assert_eq!(s.ui.get_curve_actual_pct(), -1);
    assert!(s.ui.get_curve_target_pct() > 0.);
    assert_eq!(s.ui.get_curve_trail().row_count(), 0);

    // Low anchor in a short window: the list must open above it.
    // Mark the edited profile as custom so edit_builtin stays false (P1-35)
    // and the fan dropdown remains enabled and unshifted by the builtin banner.
    sample(&mut s.vm, Route(1, 0));
    if let Some(id) = s.vm.draft.profile.as_ref().map(|p| p.id.clone()) {
        s.vm.data
            .insert("GetCustomProfilesJSON", json!([{"id": id}]));
    }
    s.vm.pro = true;
    s.window.set_size(PhysicalSize::new(1200, 573));
    s.view.update(&s.ui, &s.vm)?;
    s.ui.invoke_top();
    s.draw();
    s.draw();
    s.click(1100., 443.);
    s.click(1100., 405.);
    assert_eq!(clicked.borrow().as_str(), "set-fan:Freezy");
    curve_prompt_scroll_and_anchor(&mut s)?;
    Ok(())
}

fn curve_prompt_scroll_and_anchor(s: &mut Studio) -> Result<()> {
    use slint::{
        platform::{PointerEventButton, WindowEvent},
        LogicalPosition,
    };

    sample(&mut s.vm, Route(2, 0));
    s.window.set_size(PhysicalSize::new(1200, 600));
    s.view.update(&s.ui, &s.vm)?;
    s.ui.invoke_top();
    s.draw();
    s.draw();
    assert!(
        !s.ui.get_curve_has_selected(),
        "curve tab must open with no knot pre-selected"
    );
    assert_eq!(s.ui.get_selected_point_label().as_str(), "—");
    assert!(
        s.ui.get_scroll_y().abs() < 0.5,
        "expected top scroll before click, got {}",
        s.ui.get_scroll_y()
    );

    let fired = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let record = fired.clone();
    s.ui.on_action(move |cmd| record.borrow_mut().push(cmd.into()));

    let mut prompt_cmd = None;
    for y in (422..=522).step_by(2) {
        fired.borrow_mut().clear();
        s.click(762., y as f32);
        if let Some(cmd) = fired
            .borrow()
            .iter()
            .rfind(|c| c.starts_with("curve-add-prompt:"))
            .cloned()
        {
            prompt_cmd = Some(cmd);
            break;
        }
    }
    let prompt_cmd = prompt_cmd.ok_or("curve-add-prompt not triggered on curve segment")?;
    assert!(
        s.ui.get_scroll_y().abs() < 0.5,
        "curve click unexpectedly scrolled viewport to {}",
        s.ui.get_scroll_y()
    );

    s.vm.command(&prompt_cmd);
    s.view.update(&s.ui, &s.vm)?;
    s.draw();
    s.draw();

    let anchor = s.ui.global::<ucc_ui::CurvePromptAnchor>();
    assert!(anchor.get_live(), "CurvePromptAnchor must be live");
    let ax0 = anchor.get_x();
    let ay0 = anchor.get_y();
    assert!(
        (ax0 - s.ui.get_curve_prompt_x()).abs() < 2.0,
        "anchor x mismatch: live={ax0} snap={}",
        s.ui.get_curve_prompt_x()
    );
    assert!(
        (ay0 - s.ui.get_curve_prompt_y()).abs() < 2.0,
        "anchor y mismatch: live={ay0} snap={}",
        s.ui.get_curve_prompt_y()
    );

    // Scrolling the page must move the live prompt anchor alongside plot-box.
    s.ui.invoke_set_scroll_y(-40.0);
    s.draw();
    s.draw();
    let scrolled_y = s.ui.get_scroll_y();
    assert!(
        (scrolled_y + 40.0).abs() < 1.0,
        "expected scroll_y near -40, got {scrolled_y}"
    );
    let ay1 = s.ui.global::<ucc_ui::CurvePromptAnchor>().get_y();
    assert!(
        (ay1 - (ay0 - 40.0)).abs() < 2.0,
        "live prompt anchor did not track scroll: before={ay0} after={ay1}",
    );

    s.vm.command("curve-prompt-cancel");
    s.view.update(&s.ui, &s.vm)?;
    s.ui.invoke_top();
    s.draw();
    s.draw();
    assert!(
        !s.ui.global::<ucc_ui::CurvePromptAnchor>().get_live(),
        "CurvePromptAnchor must clear after cancelling prompt"
    );

    // Grabbing an existing knot focuses key-scope without scrolling the viewport.
    let mut knot_grabbed = false;
    for y in (442..=497).step_by(2) {
        fired.borrow_mut().clear();
        let pos = LogicalPosition::new(788.5, y as f32);
        for ev in [
            WindowEvent::PointerMoved { position: pos },
            WindowEvent::PointerPressed {
                position: pos,
                button: PointerEventButton::Left,
            },
            WindowEvent::PointerReleased {
                position: pos,
                button: PointerEventButton::Left,
            },
        ] {
            s.ui.window().dispatch_event(ev);
        }
        s.draw();
        if fired.borrow().iter().any(|c| c == "curve-begin") {
            knot_grabbed = true;
            break;
        }
    }
    assert!(knot_grabbed, "expected knot grab on 65°C point");
    assert!(
        s.ui.get_scroll_y().abs() < 0.5,
        "knot focus unexpectedly scrolled viewport to {}",
        s.ui.get_scroll_y()
    );
    s.ui.on_action(|_| {});
    Ok(())
}

fn chart_interaction(s: &mut Studio, clicked: &std::cell::RefCell<String>) -> Result<()> {
    use slint::{
        platform::{PointerEventButton, WindowEvent},
        LogicalPosition, Model,
    };
    let hover = Rc::new(std::cell::RefCell::new(Vec::new()));
    let record = hover.clone();
    s.ui.global::<ucc_ui::Style>()
        .on_sample_at(move |samples, time| {
            let point = crate::view::sample_at(samples, time);
            record.borrow_mut().push((time, point.value));
            point
        });
    sample(&mut s.vm, Route(0, 1));
    s.view.update(&s.ui, &s.vm)?;
    s.draw();
    s.draw();
    // Check where the tooltip is actually painted, including the right-edge flip.
    let baseline = s.pixels.clone();
    for (x, start) in [(525, 537), (1145, 967)] {
        s.ui.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x as f32, 390.),
        });
        s.draw();
        let changed = (322..443)
            .flat_map(|y| (start..start + 166).map(move |x| y * 1200 + x))
            .filter(|&i| s.pixels[i].red != baseline[i].red)
            .count();
        assert!(
            changed > 350,
            "tooltip not painted beside x={x}, changed={changed}"
        );
    }
    let mut readouts = Vec::new();
    for x in [675., 990.] {
        hover.borrow_mut().clear();
        s.ui.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x, 390.),
        });
        s.draw();
        let readings = hover.borrow().clone();
        assert!(!readings.is_empty(), "no tooltip at x={x}");
        readouts.push(readings[0]);
    }
    assert!(readouts[0].0 < readouts[1].0);
    assert_ne!(readouts[0].1, readouts[1].1);
    // Refresh the model while the pointer remains over the plot.
    // With CHART_CACHE active, unchanged history may skip re-evaluating sample_at;
    // re-firing pointer motion at the same coordinate must still report readouts[1].
    hover.borrow_mut().clear();
    s.view.update(&s.ui, &s.vm)?;
    s.draw();
    if hover.borrow().is_empty() {
        s.ui.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(991., 390.),
        });
        s.ui.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(990., 390.),
        });
        s.draw();
    }
    assert!(hover.borrow().contains(&readouts[1]));
    for (x, y, expected, count) in [
        (310., 316., "monitor-series:0", 6),
        (380., 158., "monitor-mode:1", 1),
        (381., 697., "monitor-none", 0),
        (290., 697., "monitor-all", 1),
        (456., 158., "monitor-mode:2", 1),
        (309., 158., "monitor-mode:0", 6),
    ] {
        clicked.borrow_mut().clear();
        let position = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        s.ui.window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        s.ui.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        s.ui.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        assert_eq!(clicked.borrow().as_str(), expected);
        s.vm.command(expected);
        s.view.update(&s.ui, &s.vm)?;
        s.draw();
        let charts = s.ui.get_monitor_charts();
        assert_eq!(charts.row_count(), count);
        if expected == "monitor-series:0" {
            let first = charts.row_data(0).ok_or("missing chart")?;
            assert_eq!(first.series.row_count(), 1);
            assert_eq!(first.series.row_data(0).ok_or("missing GPU")?.id, 4);
        }
        if expected == "monitor-mode:0" {
            let voltage = charts.row_data(4).ok_or("missing voltage chart")?;
            let series = voltage.series.row_data(0).ok_or("missing dGPU mV series")?;
            assert_eq!(series.id, 9);
            assert_eq!(series.unit.as_str(), " mV");
            assert!(!series.path.is_empty());
        }
    }
    sample(&mut s.vm, Route(2, 2));
    s.view.update(&s.ui, &s.vm)?;
    s.draw();
    let drag = Rc::new(std::cell::RefCell::new(Vec::new()));
    let record = drag.clone();
    s.ui.on_plot(move |idx, horizontal, x, y| record.borrow_mut().push((idx, horizontal, x, y)));
    for (y, horizontal) in [(480., false), (520., true)] {
        let position = LogicalPosition::new(738., y);
        let button = PointerEventButton::Left;
        drag.borrow_mut().clear();
        s.ui.window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        s.ui.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        let position = LogicalPosition::new(806., y + 35.);
        s.ui.window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        s.ui.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        let edits = drag.borrow();
        assert!(edits.len() >= 2, "{y} -> {edits:?}");
        assert!(
            edits
                .iter()
                .all(|(idx, h, ..)| *idx == 8 && *h == horizontal),
            "{edits:?}"
        );
    }
    Ok(())
}

fn manual_slider_interaction(s: &mut Studio) -> Result<()> {
    use slint::{
        platform::{PointerEventButton, WindowEvent},
        LogicalPosition,
    };
    s.vm.data
        .insert("IsWaterCoolerAutoControlEnabled", json!(false));
    s.view.update(&s.ui, &s.vm)?;
    s.draw();
    let commands = Rc::new(std::cell::RefCell::new(Vec::new()));
    let record = commands.clone();
    s.ui.on_action(move |cmd| record.borrow_mut().push(cmd.to_string()));
    let button = PointerEventButton::Left;
    let position = LogicalPosition::new(1030., 426.);
    s.ui.window()
        .dispatch_event(WindowEvent::PointerMoved { position });
    s.ui.window()
        .dispatch_event(WindowEvent::PointerPressed { position, button });
    for x in 1031..1060 {
        let position = LogicalPosition::new(x as f32, 426.);
        s.ui.window()
            .dispatch_event(WindowEvent::PointerMoved { position });
    }
    assert!(commands.borrow().is_empty());
    let position = LogicalPosition::new(1110., 426.);
    s.ui.window()
        .dispatch_event(WindowEvent::PointerReleased { position, button });
    assert_eq!(&*commands.borrow(), &["water-pct:100"]);
    Ok(())
}
