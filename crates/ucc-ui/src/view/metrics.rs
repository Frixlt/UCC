// SPDX-License-Identifier: GPL-3.0-or-later
use super::{first_str, list, localize_battery_status, scaled_num, scaled_unit, spark_paths};
use crate::{ipc::sleeping, model::Vm};
use serde_json::Value;
use slint::{ModelRc, SharedString};
use ucc_i18n::Message::*;
use ucc_ui::{MetricStat, MetricTileData};

pub(crate) fn profile_limits(active: &Value) -> &Value {
    if active["id"] == "unapplied" {
        return &Value::Null;
    }
    let limits = &active["odmPowerLimits"];
    limits.get("tdpValues").unwrap_or(limits)
}

fn reading(v: &Value) -> Option<f64> {
    v.as_f64().filter(|x| *x >= 0.)
}

fn watts(v: &Value) -> String {
    reading(v).map_or_else(|| "—".into(), |w| format!("{w:.1} W"))
}

fn percent(label: &str, value: &Value) -> String {
    reading(value)
        .filter(|n| *n <= 100.)
        .map_or_else(String::new, |n| format!("{label} {n:.0}%"))
}

fn line(parts: &[&str]) -> SharedString {
    parts
        .iter()
        .copied()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("  ·  ")
        .into()
}

fn stat(label: &str, value: &Value, suffix: &str) -> MetricStat {
    MetricStat {
        label: label.into(),
        value: scaled_unit(value, suffix).into(),
    }
}

fn stats(items: impl IntoIterator<Item = MetricStat>) -> ModelRc<MetricStat> {
    list(items.into_iter().collect())
}

pub(crate) fn cpu(v: &Vm, temp: &Value, samples: &[f64]) -> MetricTileData {
    let sys = v.get("GetSystemInfoJSON");
    let cpu = v.get("GetCpuPowerValuesJSON");
    let profile = profile_limits(v.get("GetActiveProfileJSON"));
    let freq = reading(v.get("GetCpuFrequencyMHz"))
        .map_or_else(|| "—".into(), |f| format!("{:.1} GHz", f / 1000.));
    let live = ["pl1W", "pl2W", "pl4W"].map(|key| {
        if v.get("GetActiveProfileJSON")["id"] == "unapplied" && cpu[key].as_f64() == Some(0.) {
            &Value::Null
        } else {
            &cpu[key]
        }
    });
    // Never mix a configured target or a hardware maximum into a live readback.
    let use_profile = live.iter().all(|n| reading(n).is_none()) && profile.is_array();
    let limits = ["PL1", "PL2", "PL4"]
        .into_iter()
        .enumerate()
        .map(|(i, label)| stat(label, if use_profile { &profile[i] } else { live[i] }, " W"));
    let tcc = reading(&cpu["tccLimitC"])
        .or_else(|| reading(&sys["tccLimitC"]))
        .map_or_else(String::new, |n| format!("TCC {n:.0} °C"));
    let mode = if use_profile {
        v.t(ProfileLimits)
    } else {
        match first_str(cpu, &["pmscMode"]) {
            "custom" => v.t(ManualMode),
            "office" => v.t(Office),
            "gaming" => v.t(Gaming),
            "turbo" => v.t(Turbo),
            other => other,
        }
    };
    let (fill, path) = spark_paths(samples, 100.);
    MetricTileData {
        kind: 0,
        title: "CPU".into(),
        model_name: first_str(sys, &["cpuModel", "CPU"]).into(),
        badge: percent(v.t(LoadWord), &v.get("session")["cpuLoad"]["avg"]).into(),
        value: reading(temp)
            .map_or_else(
                || {
                    v.fan_sample("GetFanDataCPU", "temp")
                        .map_or_else(|| "—".into(), |n| n.to_string())
                },
                |n| format!("{n:.0}"),
            )
            .into(),
        unit: "°C".into(),
        footer: line(&[&freq, &watts(&cpu["powerDraw"])]),
        health: line(&[&tcc, mode]),
        stats: stats(limits),
        spark_fill: fill.into(),
        spark_line: path.into(),
        ..Default::default()
    }
}

pub(crate) fn gpu(v: &Vm, dgpu_samples: &[f64]) -> MetricTileData {
    gpu_tile(v, dgpu_samples, v.show_igpu)
}

pub(crate) fn discrete(v: &Vm) -> MetricTileData {
    gpu_tile(v, &[], false)
}

fn gpu_tile(v: &Vm, dgpu_samples: &[f64], show_igpu: bool) -> MetricTileData {
    let sys = v.get("GetSystemInfoJSON");
    let integrated = v.get("GetIGpuInfoValuesJSON");
    let name = first_str(sys, &["iGpuModel", "iGPU"]);
    let switchable = v.has_igpu
        || (!name.is_empty() && !matches!(name, "—" | "unknown" | "N/A"))
        || ["temp", "coreFrequency", "powerDraw"]
            .iter()
            .any(|k| reading(&integrated[k]).is_some());
    let igpu = show_igpu && switchable;
    let gpu = if igpu {
        integrated
    } else {
        v.get("GetDGpuInfoValuesJSON")
    };
    let cold = !igpu && (sleeping(&v.data) || gpu["isSleeping"] == true);
    let mut tile = MetricTileData {
        kind: 1,
        title: if igpu { "iGPU" } else { "dGPU" }.into(),
        model_name: if igpu {
            name
        } else {
            first_str(sys, &["dGpuModel", "dGPU"])
        }
        .into(),
        switch_label: if switchable {
            v.t(if igpu { ShowDiscrete } else { ShowIntegrated })
        } else {
            ""
        }
        .into(),
        sleeping: cold,
        ..Default::default()
    };
    if cold {
        tile.value = "—".into();
        tile.footer = format!("D3cold · {}", v.t(Asleep)).into();
        return tile;
    }
    let freq = scaled_unit(&gpu["coreFrequency"], " MHz");
    let power = watts(&gpu["powerDraw"]);
    tile.badge = percent(v.t(LoadWord), &gpu["computeUtilPct"]).into();
    let has_temp = reading(&gpu["temp"]).is_some();
    let (fill, path) = if igpu {
        let series: Vec<_> = v.igpu_history.iter().copied().collect();
        spark_paths(&series, 100.)
    } else {
        spark_paths(dgpu_samples, 100.)
    };
    if has_temp {
        tile.value = scaled_num(&gpu["temp"]).into();
        tile.unit = "°C".into();
        tile.spark_fill = fill.into();
        tile.spark_line = path.into();
        tile.footer = line(&[&freq, &power]);
    } else if let Some(mhz) = reading(&gpu["coreFrequency"]) {
        tile.value = format!("{:.2}", mhz / 1000.).into();
        tile.unit = "GHz".into();
        tile.footer = power.into();
    } else if let Some(draw) = reading(&gpu["powerDraw"]) {
        tile.value = format!("{draw:.1}").into();
        tile.unit = "W".into();
    } else {
        tile.value = "—".into();
        tile.footer = v.t(NoSensorData).into();
    }
    if igpu {
        if reading(&gpu["maxCoreFrequency"]).is_some() {
            tile.stats = stats([stat(v.t(MaxClock), &gpu["maxCoreFrequency"], " MHz")]);
        }
    } else {
        let vram = match (reading(&gpu["vramUsedMiB"]), reading(&gpu["vramTotalMiB"])) {
            (Some(used), Some(total)) if total > 0. && used <= total => {
                format!("VRAM {:.1} / {:.0} GiB", used / 1024., total / 1024.)
            }
            _ => percent("VRAM", &gpu["memoryUtilPct"]),
        };
        let pstate = gpu["currentPstate"]
            .as_u64()
            .filter(|n| *n <= 15)
            .map_or_else(String::new, |n| format!("P{n}"));
        tile.health = line(&[&vram, &pstate]);
        tile.stats = stats([
            stat("cTGP", &gpu["ctgpW"], " W"),
            stat("Boost", &gpu["dynamicBoostW"], " W"),
            stat(v.t(GpuCurrent), &gpu["enforcedPowerLimit"], " W"),
        ]);
    }
    tile
}

pub(super) fn gpu_readings(v: &Vm) -> ModelRc<MetricStat> {
    let gpu = v.get("GetDGpuInfoValuesJSON");
    let mut items = vec![
        MetricStat {
            label: v.t(GpuNow).into(),
            value: watts(&gpu["powerDraw"]).into(),
        },
        stat("GPU", &gpu["temp"], " °C"),
    ];
    if gpu["hotspotTemp"].as_u64().is_some_and(|n| n > 0) {
        items.push(stat("Hotspot", &gpu["hotspotTemp"], " °C"));
    }
    if gpu["vramTemp"].as_u64().is_some_and(|n| n > 0) {
        items.push(stat("VRAM", &gpu["vramTemp"], " °C"));
    }
    items.push(stat(v.t(GpuClock), &gpu["coreFrequency"], " MHz"));
    items.push(stat("VRAM", &gpu["vramFrequency"], " MHz"));
    items.push(stat(v.t(GpuVoltage), &gpu["coreVoltageMv"], " mV"));
    stats(items)
}

pub(crate) fn power_ratio(gpu: &Value) -> f32 {
    match (
        reading(&gpu["powerDraw"]),
        reading(&gpu["enforcedPowerLimit"]),
    ) {
        (Some(draw), Some(limit)) if limit > 0. => (draw / limit).min(1.) as f32,
        _ => -1.,
    }
}

pub(super) fn gpu_limits(v: &Vm) -> ModelRc<MetricStat> {
    let gpu = v.get("GetDGpuInfoValuesJSON");
    stats([
        stat("cTGP", &gpu["ctgpW"], " W"),
        stat("Dynamic Boost", &gpu["dynamicBoostW"], " W"),
        stat(v.t(GpuDriver), &gpu["enforcedPowerLimit"], " W"),
    ])
}

pub(crate) fn power_source(v: &Vm) -> String {
    use crate::settings::PowerSource;
    let adapter = &v.get("GetSystemInfoJSON")["powerAdapter"];
    let (label, connected, watts) = match v.power {
        PowerSource::Unknown => return v.t(Unknown).to_owned(),
        PowerSource::Battery => return v.t(Battery).to_owned(),
        PowerSource::Ac if v.get("GetPowerPolicyJSON")["real_power_source"] == "type_c" => {
            ("USB-C PD", "usbPdConnected", "usbPdWatts")
        }
        PowerSource::Ac => ("AC", "dcConnected", "dcWatts"),
    };
    if adapter[connected] == true {
        if let Some(w) = adapter[watts].as_u64().filter(|w| (1..=420).contains(w)) {
            return format!("{label} {w} W");
        }
    }
    label.to_owned()
}

pub(crate) fn battery(v: &Vm) -> MetricTileData {
    let bat = &v.get("session")["batteries"][0];
    let status = localize_battery_status(v, bat["status"].as_str().unwrap_or(""));
    let samples: Vec<_> = v.battery_history.iter().copied().collect();
    let (fill, path) = spark_paths(&samples, 100.);
    let source = match v.get("GetPowerPolicyJSON")["real_power_source"].as_str() {
        Some("ac") => "AC",
        Some("type_c") => "USB-C",
        Some("bat") => v.t(Battery),
        _ => "",
    };
    MetricTileData {
        kind: 2,
        title: v.t(Battery).into(),
        badge: first_str(bat, &["name"]).into(),
        model_name: status,
        value: scaled_num(&bat["capacity"]).into(),
        unit: "%".into(),
        footer: line(&[source, &watts(&bat["powerWatts"])]),
        health: v.t(ChargeLimit).into(),
        stats: stats([
            stat(v.t(ChargeStartShort), v.get("GetChargeStartThreshold"), "%"),
            stat(v.t(ChargeStopShort), v.get("GetChargeEndThreshold"), "%"),
        ]),
        spark_fill: fill.into(),
        spark_line: path.into(),
        ..Default::default()
    }
}
