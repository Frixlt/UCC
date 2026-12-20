// SPDX-License-Identifier: GPL-3.0-or-later
use super::helpers::{choice, set_model};
use super::metrics;
use crate::model::*;
use ucc_i18n::Message::*;
use ucc_ui::{Choice, ProcessRowData, Shell};

pub(super) fn update_dgpu(ui: &Shell, v: &Vm) {
    let session = v.get("session");
    ui.set_session_available(!session.is_null() && session["processesSampled"] != false);
    ui.set_confirm_stop_label(
        v.confirmation
            .as_deref()
            .and_then(|s| s.strip_prefix("stop:"))
            .and_then(|target| {
                array(&session["processes"])
                    .iter()
                    .find(|p| format!("{}:{}", p["pid"], p["startTime"]) == target)
            })
            .map(|p| format!("{} · PID {}", string(&p["name"]), p["pid"]))
            .unwrap_or_default()
            .into(),
    );
    let procs: Vec<ProcessRowData> = array(&session["processes"])
        .iter()
        .take(512)
        .map(|p| ProcessRowData {
            name: string(&p["name"]).into(),
            pid: string(&p["pid"]).into(),
            detail: "".into(),
            cmd: format!("stop:{}:{}", p["pid"], p["startTime"]).into(),
        })
        .collect();
    set_model(ui.get_processes(), |m| ui.set_processes(m), procs);

    let tile = metrics::discrete(v);
    let gpu = v.get("GetDGpuInfoValuesJSON");
    ui.set_dgpu_name(tile.model_name);
    ui.set_dgpu_sleeping(tile.sleeping);
    let state = if tile.sleeping {
        format!("D3cold · {}", v.t(Asleep))
    } else if !v.online {
        v.t(Offline).to_string()
    } else if session["gpuState"] == "active" {
        v.t(GpuActive).to_string()
    } else {
        v.t(NoSensorData).to_string()
    };
    ui.set_dgpu_state(state.into());
    ui.set_dgpu_detail(
        [tile.badge.as_str(), tile.health.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("  ·  ")
            .into(),
    );
    let visible = !tile.sleeping && gpu.is_object();
    ui.set_dgpu_readings(if visible {
        metrics::gpu_readings(v)
    } else {
        Default::default()
    });
    ui.set_dgpu_limits(if visible {
        metrics::gpu_limits(v)
    } else {
        Default::default()
    });
    ui.set_dgpu_ratio(if visible {
        metrics::power_ratio(gpu)
    } else {
        -1.
    });
    update_mux(ui, v);
}

pub(super) fn mux_label(mode: &str) -> &str {
    match mode {
        "mshybrid" => "MSHybrid",
        "dynamic" => "Intel DDS",
        "dgpu_only" => "dGPU only",
        "igpu_only" => "iGPU only",
        other => other,
    }
}

pub(super) fn update_mux(ui: &Shell, v: &Vm) {
    let mux = v.get("GetMuxStateJSON");
    ui.set_mux_writable(mux["writable"] == true);
    let mux_c: Vec<Choice> = array(&mux["supportedModes"])
        .iter()
        .map(|m| {
            choice(
                mux_label(m.as_str().unwrap_or("")),
                format!("mux:{}", string(m)),
                mux["bootMode"] == *m,
            )
        })
        .collect();
    set_model(ui.get_mux_choices(), |m| ui.set_mux_choices(m), mux_c);
    ui.set_mux_confirm_mode(
        v.confirmation
            .as_deref()
            .and_then(|s| s.strip_prefix("mux:"))
            .map(mux_label)
            .unwrap_or("")
            .into(),
    );
}
