// SPDX-License-Identifier: GPL-3.0-or-later
//! Explicitly offline. Only compiled for tests and the render-png exporter.
#[cfg(test)]
use super::style;
use super::{
    ipc::{self, Call, Client, Reply, Route, Work},
    model::Vm,
    settings::Preferences,
    view::View,
    Result,
};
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

#[derive(Default)]
pub struct Mock {
    pub calls: Vec<Call>,
    pub battery: bool,
    pub active_profile: Option<String>,
}

impl Client for Mock {
    fn call(&mut self, c: &Call) -> Reply {
        self.calls.push(c.clone());
        let mut p = ucc_core::UccProfile::new("office", "Офисный");
        p.cpu.governor = "powersave".into();
        p.cpu.energy_performance_preference = "balance_performance".into();
        p.odm_power_limits = vec![35, 65, 90];
        p.fan.fan_profile = "Quiet".into();
        p.display.brightness = 65;
        p.keyboard.keyboard_profile_data = json!({"brightness":120}).to_string();
        for (i, speed) in [
            0, 0, 0, 0, 0, 0, 25, 29, 34, 41, 52, 68, 80, 89, 100, 100, 100,
        ]
        .iter()
        .enumerate()
        {
            let temp = 20 + i as i32 * 5;
            let point = ucc_core::FanPoint::new(temp, *speed);
            p.fan.table_cpu.push(point);
            p.fan.table_gpu.push(point);
            p.fan
                .table_water_cooler_fan
                .push(ucc_core::FanPoint::new(temp, *speed / 2));
            p.fan
                .table_pump
                .push(ucc_core::PumpPoint::new(temp, ((i / 4) as u8).min(3)));
        }
        use ucc_contracts::*;
        let v = match c {
            Call::Read(k) => match *k {
                "GetActiveLeasesJSON" => json!(GetActiveLeasesResponseDto {
                    contract_version: CONTRACT_VERSION,
                    generation: 1,
                    leases: vec![LeaseHandle {
                        lease_id: 1,
                        acquired_seq: 1,
                        resource: LeaseResource::TempProfile,
                        scope: LeaseScope::SessionBound,
                        priority: LeasePriority::User,
                        principal: "ucc-cli · DEMO".into(),
                        session: None,
                        acquired_at_awake_ns: 1,
                        expires_at_awake_ns: None,
                        revoke_on_power_state_change: true,
                        is_active_console: true,
                        payload: Value::Null,
                    }]
                }),
                "GetDeviceName" => json!("MECHREVO YAOSHI / Series-X6AR55xY"),
                "GetPowerPolicyJSON" => {
                    json!({"real_power_source":if self.battery{"bat"}else{"ac"},"manual_mode":"auto"})
                }
                "GetActiveProfileJSON" | "GetProfilesJSON" => {
                    let profiles = [
                        json!({"id":"quiet","name":"Тихий","cpu":{"governor":"powersave","energyPerformancePreference":"power"},"fan":{"fanProfile":"Silent"},"display":{"brightness":50}}),
                        json!(p),
                        json!({"id":"turbo","name":"Турбо","cpu":{"governor":"performance","energyPerformancePreference":"performance"},"fan":{"fanProfile":"Cool"},"display":{"brightness":80},"odmPowerLimits":{"tdpValues":[85,95,115]},"nvidiaDynamicBoostW":20}),
                    ];
                    if *k == "GetProfilesJSON" {
                        Value::Array(profiles.into())
                    } else {
                        let id = self.active_profile.as_deref().unwrap_or("office");
                        profiles.into_iter().find(|p| p["id"] == id).unwrap_or_default()
                    }
                }
                "GetSettingsJSON" => json!({
                    "stateMap": {"ac": "office", "type_c": "quiet", "bat": "quiet", "wc": "turbo"}
                }),
                "GetCpuTopologyJSON" => json!((0..24)
                    .map(|id| json!({"id":id,"type":if id<8{"P"}else{"E"},"l2Id":if id<8{id}else{8+(id-8)/4},"hotpluggable":id!=0}))
                    .collect::<Vec<_>>()),
                "GetCpuPowerValuesJSON" => json!({"powerDraw":32.5,"pl1W":45,"pl2W":65,"pl4W":115,"tccLimitC":90,"pmscMode":"custom"}),
                "GetFanDataCPU" => json!({"temp": {"data": 63},"speed":{"data":28},"realRpm":{"data":2180}}),
                "GetFanDataGPU1" => json!({"temp": 48,"speed":25,"realRpm":1760}),
                "GetFanDataGPU2" => json!({"temp": -1}),
                "GetCpuFrequencyMHz" => json!(3800),
                "GetDGpuInfoValuesJSON" => json!({"powerDraw":18.4,"temp":46,"coreFrequency":1600,"computeUtilPct":12,"currentPstate":8,"vramUsedMiB":1536,"vramTotalMiB":16384,"coreVoltageMv":735,"vramFrequency":7001,"enforcedPowerLimit":150,"ctgpW":150,"dynamicBoostW":5}),
                "GetIGpuInfoValuesJSON" => json!({"powerDraw":4.3,"temp":43,"coreFrequency":880,"maxCoreFrequency":2100}),
                "GetCapabilitiesJSON" => {
                    json!(ucc_contracts::GetCapabilitiesResponseDto::from_snapshot(Default::default()))
                }
                "GetWaterCoolerSupported"
                | "IsWaterCoolerEnabled"
                | "GetWaterCoolerConnected"
                | "IsWaterCoolerAutoControlEnabled" => json!(true),
                "GetWaterCoolerPumpLevel" => json!(2),
                "GetWaterCoolerFanSpeed" => json!(45),
                "GetCustomKeyboardProfilesJSON" | "GetCustomProfilesJSON" | "GetCustomFanProfilesJSON" => json!([]),
                "GetFanProfileNames" => json!(["Silent", "Quiet", "Balanced", "Cool", "Freezy"]
                    .map(|n| json!({"id":n,"name":n}))),
                "ODMPowerLimitsJSON" => json!([{"max":210},{"max":210},{"max":420}]),
                "GetCTGPAdjustmentSupported" | "GetNVIDIAPowerCTRLAvailable" => json!(true),
                "GetNVIDIAPowerCTRLDefaultPowerLimit" => json!(125),
                "GetNVIDIAPowerCTRLMaxPowerLimit" => json!(175),
                "GetPowerDeviceSettingsJSON" => json!({
                    "enabled": true,
                    "cpu": {
                        "ac": {"governor":"performance","epp":"performance","aspm":"performance"},
                        "type_c": {"governor":"powersave","epp":"balance_power","aspm":"default"},
                        "bat": {"governor":"powersave","epp":"power","aspm":"powersave"}
                    },
                    "lid": {"wakeOnlyLidAndKeyboard": true},
                    "devices": [
                        {"name":"NVIDIA RTX 5080","type":"pci","path":"/sys/bus/pci/devices/0000:01:00.0/power/control","ac_val":"on","type_c_val":"auto","bat_val":"auto"},
                        {"name":"Intel Wi-Fi 7","type":"pci","path":"/sys/bus/pci/devices/0000:02:00.0/power/control","ac_val":"on","type_c_val":"auto","bat_val":"auto"},
                        {"name":"HD Audio","type":"pci","path":"/sys/bus/pci/devices/0000:00:1f.3/power/control","ac_val":"on","type_c_val":"auto","bat_val":"auto"},
                        {"name":"USB Receiver","type":"usb","path":"/sys/bus/usb/devices/1-3/power/control","ac_val":"on","type_c_val":"on","bat_val":"auto"}
                    ]
                }),
                "GetChargingProfilesAvailable" => json!(["standard", "balanced", "stationary"]),
                "GetCurrentChargingProfile" => json!("balanced"),
                "GetChargingPrioritiesAvailable" => json!(["performance", "charging"]),
                "GetCurrentChargingPriority" => json!("performance"),
                "GetChargeStartThreshold" => json!(40),
                "GetChargeEndThreshold" => json!(80),
                "GetChargeStartAvailableThresholds" => json!([30, 40, 50, 60]),
                "GetChargeEndAvailableThresholds" => json!([70, 80, 90, 100]),
                "GetKeyboardBacklightCapabilitiesJSON" => {
                    json!({"zones":126,"maxBrightness":255})
                }
                "GetKeyboardBacklightStatesJSON" => json!((0..126)
                    .map(|i| json!({"brightness":150,"red":26+i/2,"green":108-i/2,"blue":106+i/3}))
                    .collect::<Vec<_>>()),
                "GetLightbarSettingsJSON" => json!({
                    "managed":true,
                    "power_settings":{"ac":{"brightness_val":150,"color_mode":[68,182,239]}},
                    "lid_logo":{"enabled":true,"color":[98,228,190],"brightness":170}
                }),
                "GetDriverHealthJSON" => json!({
                    "healthy":true,
                    "platformBackend":"uwcc",
                    "kernel":"6.18.0-arch1-1",
                    "deadman_status":"supported"
                }),
                "GetSystemInfoJSON" => json!({
                    "boardName":"YAOSHI Series-X6AR55xY",
                    "cpuModel":"Intel Core Ultra 9 275HX",
                    "iGpuModel":"Intel Graphics (Arrow Lake)",
                    "dGpuModel":"NVIDIA GeForce RTX 5080 Laptop GPU",
                    "platformBackend":"uwcc",
                    "powerAdapter":{"dcConnected":true,"dcWatts":330,"usbPdConnected":false},
                    "batteryEc":{"cellVoltagesMv":[4156,4160,4158,4157],"packVoltageMv":16631,"cycleCount":42,"tempC":29.4},
                    "dynamicBoostRangeW":[0,25],
                    "fansMinSpeed":20,
                    "fansOffAvailable":true
                }),
                "GetDiagnosticsJSON" => json!({
                    "lifecycle":"Running",
                    "contract_version":{"major":1,"minor":0,"patch":0},
                    "thermal_safety":"Normal",
                    "transition_status":"Converged"
                }),
                "GetMuxStateJSON" => {
                    json!({"writable":true,"supportedModes":["mshybrid","dgpu_only","igpu_only"],"bootMode":"mshybrid"})
                }
                "GetHotkeyActionsJSON" => json!({"fn_f2":"default","fan_boost":"firmware"}),
                "TurnOffWaterCoolerLED" => json!(true),
                "UccdVersion" => json!("1.2.0 · DEMO"),
                _ => Value::Null,
            },
            Call::Text("SetActiveProfile", _, id) => {
                self.active_profile = Some(id.clone());
                json!(true)
            }
            Call::Text("DeleteCustomProfile" | "DeleteCustomFanProfile", ..) => json!(true),
            Call::Session(processes) => {
                let mut cores = serde_json::Map::new();
                for id in 0..24usize {
                    let load = if id < 8 {
                        28 + ((id * 9 + 7) % 44)
                    } else {
                        10 + ((id * 7 + 3) % 32)
                    };
                    cores.insert(id.to_string(), json!(load));
                }
                json!({
                    "gpuState":"active",
                    "batteries":[{"capacity":76,"status":"Charging","name":"BAT0","powerWatts":24.2,"voltageMv":16631,"voltageDesignMv":15480}],
                    "cpuLoad":{"t":1300000,"avg":34,"cores":cores},
                    "processes": if *processes {
                        json!([{"pid":2480,"name":"Blender · DEMO","startTime":168}])
                    } else {
                        json!([])
                    }
                })
            }
            Call::History(_) => json!((0..=150)
                .map(|i| {
                    let x = i as f64;
                    let avg_load = (32. + (x / 6.).sin() * 14. + (x * 1.9).cos() * 6.).clamp(4., 96.);
                    let mut v = json!({
                        "t":1000000+2000*i,
                        "0":55.+(x/8.).sin()*6.+(x*4.8).cos()*3.,
                        "1":44.,
                        "2":32.+((x/5.).sin()*8.).abs(),
                        "3":3800.+((x/7.).cos()*400.),
                        "5":32.,
                        "6":18.,
                        "7":1600.,
                        "8":800.,
                        "10":avg_load
                    });
                    if !(56..80).contains(&i) {
                        v["4"] = json!(46. + (x / 7.).cos() * 3. + (x * 2.7).sin() * 2.);
                        v["9"] = json!(735. + (x / 9.).cos() * 40.);
                    }
                    for core in 0..24usize {
                        let base = if core < 8 { 38.0 } else { 22.0 };
                        let wave = (x / (5.0 + (core % 5) as f64) + core as f64 * 0.7).sin() * 18.0;
                        v[format!("t{core}")] = json!((base + wave).clamp(2.0, 99.0));
                    }
                    v
                })
                .collect::<Vec<_>>()),
            _ => json!(true),
        };
        Ok(v)
    }
}

pub fn sample(v: &mut Vm, route: Route) {
    v.change(route);
    let w = Work {
        light_mode: 0,
        route,
        full: true,
        write: None,
        since: 0,
        version: 0,
    };
    v.apply(ipc::collect(&mut Mock::default(), w));
}

struct Studio {
    ui: Shell,
    window: Rc<MinimalSoftwareWindow>,
    pixels: Vec<Pixel>,
    vm: Vm,
    view: View,
}

impl Studio {
    fn new() -> Result<Self> {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer);
        platform::set_platform(Box::new(Platform(window.clone())))?;
        let ui = Shell::new()?;
        let mut vm = Vm::new(Preferences::default());
        sample(&mut vm, Route(0, 0));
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

    fn click(&mut self, x: f32, y: f32) {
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

    fn draw(&mut self) -> (i32, i32, u32, u32) {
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
        s.vm.pref.english = matches!(name, "light" | "hcLight");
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
            s.click(1005., 187.);
            // Capture the expanded arrow once the short opening transition has settled.
            std::thread::sleep(std::time::Duration::from_millis(170));
            s.draw();
            save(&s, &dir.join("dropdown.png"))?;
            s.click(1005., 187.);
        }
        if name == "fan" {
            use slint::platform::{PointerEventButton, WindowEvent};
            let fired = std::rc::Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
            let fired_ref = fired.clone();
            s.ui.on_action(move |cmd| fired_ref.borrow_mut().push(cmd.into()));
            // Left-click on the curve segment near 62.5 °C / 38% (between 60° and 65° knots).
            s.click(762., 499.);
            if let Some(cmd) = fired
                .borrow()
                .iter()
                .rfind(|c| c.starts_with("curve-add-prompt:"))
                .cloned()
            {
                let _ = s.vm.command(&cmd);
                s.view.update(&s.ui, &s.vm)?;
                s.draw();
                s.draw();
                save(&s, &dir.join("fan-add-prompt.png"))?;
                let _ = s.vm.command("curve-prompt-cancel");
                s.view.update(&s.ui, &s.vm)?;
            }
            fired.borrow_mut().clear();
            // Right-click on the 65 °C knot (788.5, 487.0).
            let pos = slint::LogicalPosition::new(788.5, 487.);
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
                let _ = s.vm.command(&cmd);
                s.view.update(&s.ui, &s.vm)?;
                s.draw();
                s.draw();
                save(&s, &dir.join("fan-del-prompt.png"))?;
                let _ = s.vm.command("curve-prompt-cancel");
                s.view.update(&s.ui, &s.vm)?;
                s.draw();
            }
            s.ui.on_action(|_| {});
        }
        if matches!(
            name,
            "monitor" | "threads" | "unified" | "pump" | "overview" | "d3cold" | "fan" | "narrow"
        ) {
            s.ui.window()
                .dispatch_event(platform::WindowEvent::PointerMoved {
                    position: match name {
                        "overview" => slint::LogicalPosition::new(495., 580.),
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
    sample(&mut s.vm, Route(1, 0));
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

#[cfg(test)]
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

#[cfg(test)]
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
    hover.borrow_mut().clear();
    s.view.update(&s.ui, &s.vm)?;
    s.draw();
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

#[cfg(test)]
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
