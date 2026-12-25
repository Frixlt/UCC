// SPDX-License-Identifier: GPL-3.0-or-later
//! Offline mock IPC client and sample data loader.

use crate::{
    ipc::{self, Call, Client, Reply, Route, Work},
    model::Vm,
};
use serde_json::{json, Value};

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
        for (i, (temp, speed)) in [
            (20, 0),
            (25, 0),
            (30, 0),
            (35, 0),
            (40, 0),
            (45, 0),
            (50, 25),
            (55, 29),
            (60, 34),
            (65, 41),
            (70, 52),
            (75, 68),
            (80, 80),
            (90, 100),
            (100, 100),
        ]
        .into_iter()
        .enumerate()
        {
            let point = ucc_core::FanPoint::new(temp, speed);
            p.fan.table_cpu.push(point);
            p.fan.table_gpu.push(point);
            p.fan
                .table_water_cooler_fan
                .push(ucc_core::FanPoint::new(temp, speed / 2));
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
                    "stateMap": {"power_ac": "office", "power_type_c": "quiet", "power_bat": "quiet", "power_wc": "turbo"}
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
                "GetDGpuTuningJSON" => json!({
                    "supported": true,
                    "vfCurveSupported": true,
                    "coreOffsetMhz": 0,
                    "coreOffsetMinMhz": -500,
                    "coreOffsetMaxMhz": 500,
                    "memOffsetMhz": 0,
                    "memOffsetMinMhz": -1000,
                    "memOffsetMaxMhz": 3000,
                    "lockedClocksEnabled": false,
                    "lockedMinMhz": 210,
                    "lockedMaxMhz": 2850,
                    "clockRangeMinMhz": 210,
                    "clockRangeMaxMhz": 3100,
                    "coreVoltageMv": 735,
                    "coreClockMhz": 1600,
                    "vfCurve": [
                        {"index": 0, "freqMhz": 420, "voltageMv": 650, "offsetMhz": 0},
                        {"index": 1, "freqMhz": 750, "voltageMv": 675, "offsetMhz": 0},
                        {"index": 2, "freqMhz": 1185, "voltageMv": 700, "offsetMhz": 0},
                        {"index": 3, "freqMhz": 1600, "voltageMv": 735, "offsetMhz": 0},
                        {"index": 4, "freqMhz": 1920, "voltageMv": 775, "offsetMhz": 0},
                        {"index": 5, "freqMhz": 2175, "voltageMv": 825, "offsetMhz": 0},
                        {"index": 6, "freqMhz": 2385, "voltageMv": 875, "offsetMhz": 0},
                        {"index": 7, "freqMhz": 2550, "voltageMv": 925, "offsetMhz": 0},
                        {"index": 8, "freqMhz": 2670, "voltageMv": 975, "offsetMhz": 0},
                        {"index": 9, "freqMhz": 2760, "voltageMv": 1025, "offsetMhz": 0},
                        {"index": 10, "freqMhz": 2820, "voltageMv": 1075, "offsetMhz": 0},
                        {"index": 11, "freqMhz": 2850, "voltageMv": 1125, "offsetMhz": 0}
                    ]
                }),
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
                "GetCpuLoadL2JSON" => json!({"avg_percent":34,"cores":{"0":42,"8":21},"l2_cache_map":{"0":0,"8":8}}),
                "GetEcDiagnosticsJSON" => json!({"ec_version":"1.07","mode":"balanced","temp_ok":true}),
                "GetWinKeyLock" => json!(false),
                "GetTouchpadLocked" => json!(false),
                "GetTypeCPowerPriority" => json!("charging"),
                "GetAcAutoBoot" => json!(false),
                "GetLightbarPowerLimitPercent" => json!(100),
                "GetLightbarBatteryStateJSON" => json!({"enabled":true,"red":0,"green":120,"blue":200}),
                "GetStorageDrainJSON" => json!({"remaining_minutes":0,"target_percent":50}),
                "GetFanSwitchSpeedJSON" => json!({"enabled":false,"level":0}),
                "GetTccTargetTempAmd" => json!(-1),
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
