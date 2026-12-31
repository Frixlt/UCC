// SPDX-License-Identifier: GPL-3.0-or-later
//! Headless software renderer studio, PNG exporter, and frame benchmark.

#[cfg(feature = "render-png")]
use super::mock::sample;
#[cfg(feature = "render-png")]
use crate::ipc::Route;
use crate::{model::Vm, settings::Preferences, view::View, Result};
#[cfg(feature = "render-png")]
use serde_json::{json, Value};
use slint::{
    platform::{
        self,
        software_renderer::{
            MinimalSoftwareWindow, PremultipliedRgbaColor as Pixel, RepaintBufferType,
        },
    },
    ComponentHandle, PhysicalSize,
};
use std::rc::Rc;
#[cfg(feature = "render-png")]
use std::{fs::File, io::BufWriter, path::Path};
use ucc_ui::Shell;

struct Platform(Rc<MinimalSoftwareWindow>);
impl platform::Platform for Platform {
    fn create_window_adapter(
        &self,
    ) -> std::result::Result<Rc<dyn platform::WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

pub(super) struct Studio {
    pub(super) ui: Shell,
    pub(super) window: Rc<MinimalSoftwareWindow>,
    pub(super) pixels: Vec<Pixel>,
    pub(super) vm: Vm,
    pub(super) view: View,
}

impl Studio {
    pub(super) fn new() -> Result<Self> {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
        platform::set_platform(Box::new(Platform(window.clone())))?;
        let ui = Shell::new()?;
        let mut vm = Vm::new(Preferences::default());
        super::mock::sample(&mut vm, crate::ipc::Route(0, 0));
        let mut view = View::new("Hyprland")?;
        view.update(&ui, &vm)?;
        ui.show()?;
        window.set_size(PhysicalSize::new(1200, 780));
        Ok(Self {
            ui,
            window,
            pixels: vec![Pixel::default(); 1200 * 780],
            vm,
            view,
        })
    }

    pub(super) fn click(&mut self, x: f32, y: f32) {
        use slint::platform::{PointerEventButton, WindowEvent};
        let position = slint::LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        for event in [
            WindowEvent::PointerMoved { position },
            WindowEvent::PointerPressed { position, button },
            WindowEvent::PointerReleased { position, button },
        ] {
            self.ui.window().dispatch_event(event);
        }
        self.draw();
    }

    pub(super) fn draw(&mut self) -> (i32, i32, u32, u32) {
        platform::update_timers_and_animations();
        let mut damage = (0, 0, 0, 0);
        self.window.draw_if_needed(|renderer| {
            let area = renderer.render(&mut self.pixels, self.window.size().width as usize);
            let pos = area.bounding_box_origin();
            let size = area.bounding_box_size();
            damage = (pos.x, pos.y, size.width, size.height);
        });
        damage
    }
}

#[cfg(feature = "render-png")]
fn save(app: &Studio, path: &Path) -> Result<()> {
    let size = app.window.size();
    let mut encoder =
        png::Encoder::new(BufWriter::new(File::create(path)?), size.width, size.height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    let mut bytes = Vec::with_capacity(app.pixels.len() * 4);
    for p in &app.pixels {
        let straight = |v: u8| {
            if p.alpha == 0 {
                0
            } else {
                ((u32::from(v) * 255 + u32::from(p.alpha) / 2) / u32::from(p.alpha)).min(255) as u8
            }
        };
        bytes.extend([
            straight(p.red),
            straight(p.green),
            straight(p.blue),
            p.alpha,
        ]);
    }
    writer.write_image_data(&bytes)?;
    writer.finish()?;
    Ok(())
}

#[cfg(feature = "render-png")]
pub fn export(dir: &Path) -> Result<()> {
    let mut s = Studio::new()?;
    std::fs::create_dir_all(dir)?;
    for (name, hub, tab) in [
        ("overview", 0, 0),
        ("igpu", 0, 0),
        ("summary-compact", 0, 0),
        ("manual", 2, 2),
        ("center", 0, 0),
        ("dashboard", 0, 0),
        ("dashboard-wide", 0, 0),
        ("monitor", 0, 1),
        ("unified", 0, 1),
        ("narrow", 0, 1),
        ("threads", 0, 1),
        ("filtered", 0, 1),
        ("profiles", 1, 0),
        ("cores", 1, 1),
        ("auto", 1, 2),
        ("rapl", 1, 3),
        ("fan", 2, 0),
        ("fan-compact", 2, 0),
        ("curves", 2, 1),
        ("comparison", 2, 1),
        ("pump", 2, 2),
        ("power", 3, 0),
        ("devices", 3, 1),
        ("processes", 9, 0),
        ("gpu-compact", 9, 0),
        ("gpu-sleep", 9, 0),
        ("keyboard", 4, 0),
        ("lab17", 5, 0),
        ("lab18", 5, 1),
        ("lab19", 5, 2),
        ("lab-compact", 5, 1),
        ("osd", 0, 0),
        ("effects", 4, 0),
        ("fx-compact", 4, 0),
        ("templates", 1, 0),
        ("changes", 4, 0),
        ("lightbar", 4, 1),
        ("logo", 4, 2),
        ("plugins", 5, 0),
        ("pen", 5, 1),
        ("automation", 5, 2),
        ("language", 6, 0),
        ("appearance", 6, 1),
        ("experimental", 6, 2),
        ("experimental-compact", 6, 2),
        ("experimental-en", 6, 2),
        ("diagnostics", 7, 0),
        ("about", 7, 1),
        ("notifications", 8, 0),
        ("search", 0, 0),
        ("light", 0, 0),
        ("hcDark", 6, 1),
        ("hcLight", 6, 1),
        ("iso", 4, 0),
        ("battery", 0, 0),
        ("d3cold", 0, 1),
        ("offline", 0, 0),
        ("compact", 6, 1),
    ] {
        s.vm = Vm::new(Preferences::default());
        sample(&mut s.vm, Route(hub, tab));
        if name.starts_with("lab") {
            s.vm.command("lab");
            s.vm.command("lab-run");
        }
        if name == "pen" {
            s.vm.command("lab:4");
        }
        if name == "osd" {
            s.vm.command("lab:16");
            s.vm.command("lab-run");
        }
        if name == "comparison" {
            s.vm.command("fan-preview:Freezy");
            s.vm.command("fan-other:Quiet");
        }
        if name == "templates" {
            s.vm.command("template:3");
        }
        if name == "effects" || name == "fx-compact" {
            s.vm.command("fx:165");
        }
        if name == "keyboard" {
            s.vm.command("led-preset:3");
        }
        if name == "lightbar" || name == "logo" {
            s.vm.command("fx:3");
        }
        if name == "igpu" {
            s.vm.command("overview-gpu");
        }
        if name == "manual" {
            s.vm.data
                .insert("IsWaterCoolerAutoControlEnabled", json!(false));
        }
        if matches!(name, "overview" | "monitor" | "d3cold") {
            let mut rows = std::collections::VecDeque::new();
            for mut row in s.vm.history.drain(..) {
                let t = row["t"].as_i64().ok_or("missing fixture timestamp")?;
                if let Some(fields) = row.as_object_mut() {
                    let fan = json!({"t":t-500,"1":fields.remove("1"),"5":fields.remove("5")});
                    rows.push_back(fan);
                    if name == "overview" && !fields.contains_key("4") {
                        fields.insert("4".into(), json!(45.0));
                    }
                }
                rows.push_back(row);
            }
            s.vm.history = rows;
        }
        if matches!(name, "unified" | "narrow") {
            s.vm.command("monitor-mode:1");
        }
        if name == "threads" {
            s.vm.command("monitor-mode:2");
        }
        if name == "filtered" {
            s.vm.command("monitor-none");
            s.vm.command("monitor-series:4");
        }
        s.vm.pref.iso = name == "iso";
        if name == "iso" {
            s.vm.data.remove("GetSystemInfoJSON");
        }
        if name == "battery" {
            s.vm.power = crate::settings::PowerSource::Battery;
            s.vm.data.insert(
                "session",
                json!({"gpuState":"active","batteries":[{"capacity":62,"status":"Discharging"}]}),
            );
        }
        if name == "offline" {
            s.vm = Vm::new(Preferences::default());
        }
        if matches!(name, "d3cold" | "gpu-sleep") {
            s.vm.data.insert(
                "session",
                json!({"gpuState":"suspended","batteries":[{"capacity":76,"status":"Charging","name":"BAT0","powerWatts":24.2}]}),
            );
            for row in s.vm.history.iter_mut().rev().take(40) {
                for id in 4..10 {
                    row[id.to_string()] = Value::Null;
                }
            }
        }
        s.vm.pref.modular = name == "center";
        s.vm.home_editing = name == "dashboard";
        if name == "dashboard-wide" {
            s.vm.command("home-size:7:2");
            s.vm.command("home-toggle:8");
            s.vm.command("home-move:2:1");
        }
        s.vm.pref.rail = matches!(name, "light");
        s.vm.pro = true;
        s.vm.pref.english = matches!(name, "light" | "hcLight" | "experimental-en");
        s.vm.pref.theme = match name {
            "light" => 1,
            "hcDark" => 2,
            "hcLight" => 3,
            _ => 0,
        };
        if name == "language" {
            s.vm.command("language");
        }
        if name == "changes" {
            s.vm.draft.zones.extend([66, 44, 45, 46]);
            s.vm.command("brightness-slider:224");
            s.vm.command("swatch:#318272");
            s.vm.command("toggle-changes");
        }
        if matches!(name, "fan" | "fan-compact") {
            s.vm.fan_history[0].clear();
            for (t, speed) in [
                (42, 14),
                (44, 14),
                (45, 15),
                (48, 16),
                (50, 19),
                (52, 21),
                (55, 23),
                (59, 24),
                (62, 25),
                (65, 27),
                (67, 29),
                (66, 30),
                (64, 29),
                (63, 28),
            ] {
                s.vm.data
                    .insert("GetFanDataCPU", json!({"temp":t,"speed":speed}));
                s.vm.record_fans();
            }
        }
        if name == "keyboard" {
            s.vm.draft.zones.extend([66, 44, 45, 46]);
        }
        if name == "search" {
            s.vm.command("search");
        }
        if matches!(
            name,
            "compact"
                | "narrow"
                | "fan-compact"
                | "summary-compact"
                | "gpu-compact"
                | "fx-compact"
                | "lab-compact"
                | "experimental-compact"
        ) {
            s.pixels.resize(860 * 600, Pixel::default());
            s.window.set_size(PhysicalSize::new(860, 600));
        } else if s.pixels.len() != 1200 * 780 {
            s.pixels.resize(1200 * 780, Pixel::default());
            s.window.set_size(PhysicalSize::new(1200, 780));
        }
        s.view.update(&s.ui, &s.vm)?;
        s.ui.invoke_top();
        s.draw();
        s.draw();
        save(&s, &dir.join(format!("{name}.png")))?;
        if name == "curves" {
            s.click(1005., 169.);
            // Capture the expanded arrow once the short opening transition has settled.
            std::thread::sleep(std::time::Duration::from_millis(170));
            s.draw();
            save(&s, &dir.join("dropdown.png"))?;
            s.click(1005., 169.);
        }
        if name == "fan" {
            use slint::platform::{PointerEventButton, WindowEvent};
            let fired = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
            let fired_ref = fired.clone();
            s.ui.on_action(move |cmd| fired_ref.borrow_mut().push(cmd.into()));
            // Scan vertically at x=762 to hit the live curve segment reliably.
            let mut add_cmd = None;
            for y in (400..=550).step_by(2) {
                fired.borrow_mut().clear();
                s.click(762., y as f32);
                if let Some(cmd) = fired
                    .borrow()
                    .iter()
                    .rfind(|c| c.starts_with("curve-add-prompt:"))
                    .cloned()
                {
                    add_cmd = Some(cmd);
                    break;
                }
            }
            let add_cmd = add_cmd
                .ok_or("studio: failed to trigger curve-add-prompt for fan-add-prompt.png")?;
            let _ = s.vm.command(&add_cmd);
            s.view.update(&s.ui, &s.vm)?;
            s.draw();
            s.draw();
            save(&s, &dir.join("fan-add-prompt.png"))?;
            let _ = s.vm.command("curve-prompt-cancel");
            s.view.update(&s.ui, &s.vm)?;

            // Scan vertically around the 65 C knot (x=788.5) with right-click.
            let mut del_cmd = None;
            for y in (400..=550).step_by(2) {
                fired.borrow_mut().clear();
                let pos = slint::LogicalPosition::new(788.5, y as f32);
                for ev in [
                    WindowEvent::PointerMoved { position: pos },
                    WindowEvent::PointerPressed {
                        position: pos,
                        button: PointerEventButton::Right,
                    },
                    WindowEvent::PointerReleased {
                        position: pos,
                        button: PointerEventButton::Right,
                    },
                ] {
                    s.ui.window().dispatch_event(ev);
                }
                s.draw();
                if let Some(cmd) = fired
                    .borrow()
                    .iter()
                    .rfind(|c| c.starts_with("curve-del-prompt:"))
                    .cloned()
                {
                    del_cmd = Some(cmd);
                    break;
                }
            }
            let del_cmd = del_cmd
                .ok_or("studio: failed to trigger curve-del-prompt for fan-del-prompt.png")?;
            let _ = s.vm.command(&del_cmd);
            s.view.update(&s.ui, &s.vm)?;
            s.draw();
            s.draw();
            save(&s, &dir.join("fan-del-prompt.png"))?;
            let _ = s.vm.command("curve-prompt-cancel");
            s.view.update(&s.ui, &s.vm)?;
            s.draw();
            s.ui.on_action(|_| {});
        }
        if matches!(
            name,
            "monitor" | "threads" | "unified" | "pump" | "overview" | "d3cold" | "fan" | "narrow"
        ) {
            s.ui.window()
                .dispatch_event(platform::WindowEvent::PointerMoved {
                    position: match name {
                        "overview" => slint::LogicalPosition::new(100., 160.),
                        "monitor" => slint::LogicalPosition::new(675., 408.),
                        "threads" => slint::LogicalPosition::new(900., 450.),
                        "d3cold" => slint::LogicalPosition::new(1120., 410.),
                        "fan" => slint::LogicalPosition::new(725., 405.),
                        "narrow" => slint::LogicalPosition::new(800., 540.),
                        "unified" => slint::LogicalPosition::new(1145., 535.),
                        _ => slint::LogicalPosition::new(880., 470.),
                    },
                });
            s.draw();
            save(&s, &dir.join(format!("{name}-hover.png")))?;
            s.ui.window()
                .dispatch_event(platform::WindowEvent::PointerExited);
        }
    }
    Ok(())
}

#[cfg(feature = "render-png")]
pub fn bench() -> Result<()> {
    let mut s = Studio::new()?;
    s.draw();
    s.draw();
    let mut area = (0, 0, 0, 0);
    let start = std::time::Instant::now();
    let frames = 1200;
    for _ in 0..frames {
        s.view.advance_wave(&s.ui);
        area = s.draw();
        if area.2 > 722 || area.3 > 140 || area.2 == 0 {
            return Err(format!("invalid damage {area:?}").into());
        }
    }
    let micros = start.elapsed().as_secs_f64() * 1e6 / f64::from(frames);
    println!(
        "{frames} frames · damage {area:?} · {micros:.2} µs/frame · {:.3}% of one core at {:.1} fps (render time only)",
        micros / (crate::FRAME_MS as f64 * 10.),
        1000. / crate::FRAME_MS as f64
    );
    Ok(())
}
