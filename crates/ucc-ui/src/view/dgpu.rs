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
    update_tuning(ui, v, tile.sleeping);
    update_mux(ui, v);
}

fn update_tuning(ui: &Shell, v: &Vm, sleeping: bool) {
    let raw = v.get("GetDGpuTuningJSON");
    let supported = !sleeping && raw["supported"] == true;
    let vf_supported = supported && raw["vfCurveSupported"] == true;
    let read_only = crate::ipc::is_read_only_preview();

    let mut draft = v.dgpu_tuning.clone();
    if supported {
        draft.sync_if_needed(raw);
    }

    let raw_i32 = |key: &str, default: i64| {
        let val = raw[key].as_i64().unwrap_or(default);
        i32::try_from(val).unwrap_or(if val < 0 { i32::MIN } else { i32::MAX })
    };
    let core_min = raw_i32("coreOffsetMinMhz", -500);
    let core_max = raw_i32("coreOffsetMaxMhz", 500).max(core_min);
    let mem_min = raw_i32("memOffsetMinMhz", -1000);
    let mem_max = raw_i32("memOffsetMaxMhz", 3000).max(mem_min);
    let range_min =
        i32::try_from(raw["clockRangeMinMhz"].as_u64().unwrap_or(210)).unwrap_or(i32::MAX);
    let range_max = i32::try_from(raw["clockRangeMaxMhz"].as_u64().unwrap_or(3100))
        .unwrap_or(i32::MAX)
        .max(range_min);

    ui.set_dgpu_tune_supported(supported);
    ui.set_dgpu_tune_vf_supported(vf_supported);
    ui.set_dgpu_tune_read_only(read_only);
    ui.set_dgpu_tune_core_min(core_min);
    ui.set_dgpu_tune_core_max(core_max);
    ui.set_dgpu_tune_core_val(draft.core_offset_mhz.clamp(core_min, core_max));
    ui.set_dgpu_tune_core_badge(format!("{:+} MHz", draft.core_offset_mhz).into());
    ui.set_dgpu_tune_mem_min(mem_min);
    ui.set_dgpu_tune_mem_max(mem_max);
    ui.set_dgpu_tune_mem_val(draft.mem_offset_mhz.clamp(mem_min, mem_max));
    ui.set_dgpu_tune_mem_badge(format!("{:+} MHz", draft.mem_offset_mhz).into());
    ui.set_dgpu_tune_lock_enabled(draft.locked_enabled);
    ui.set_dgpu_tune_range_min(range_min);
    ui.set_dgpu_tune_range_max(range_max);
    ui.set_dgpu_tune_lock_min(i32::try_from(draft.locked_min_mhz).unwrap_or(i32::MAX));
    ui.set_dgpu_tune_lock_max(i32::try_from(draft.locked_max_mhz).unwrap_or(i32::MAX));
    ui.set_dgpu_tune_uv_mv(i32::try_from(draft.uv_target_mv).unwrap_or(i32::MAX));
    ui.set_dgpu_tune_uv_boost(draft.uv_boost_mhz);

    let g = super::vf_curve::build_vf_graph(raw, &draft);
    ui.set_dgpu_vf_has_curve(g.has_curve);
    ui.set_dgpu_vf_stock_path(g.stock_dashed_path.into());
    ui.set_dgpu_vf_tuned_path(g.tuned_path.into());
    ui.set_dgpu_vf_has_point(g.has_point);
    ui.set_dgpu_vf_point_x(g.point_x);
    ui.set_dgpu_vf_point_y(g.point_y);
    ui.set_dgpu_vf_point_label(g.point_label.into());
    ui.set_dgpu_vf_target_x(g.target_x);
    ui.set_dgpu_vf_target_label(g.target_label.into());
    ui.set_dgpu_vf_x_min(g.x_min_label.into());
    ui.set_dgpu_vf_x_mid(g.x_mid_label.into());
    ui.set_dgpu_vf_x_max(g.x_max_label.into());
    ui.set_dgpu_vf_y_min(g.y_min_label.into());
    ui.set_dgpu_vf_y_mid(g.y_mid_label.into());
    ui.set_dgpu_vf_y_max(g.y_max_label.into());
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

/// Normalizes the reported MUX boot mode for non-DDS chassis where EC reports
/// `"dynamic"` (Uniwill hybrid default) while `supportedModes` exposes `"mshybrid"`.
pub(crate) fn effective_mux_boot_mode(mux: &serde_json::Value) -> Option<&str> {
    let raw = mux["bootMode"].as_str()?;
    if raw == "dynamic"
        && mux["supportsDds"] != true
        && array(&mux["supportedModes"])
            .iter()
            .any(|m| m == "mshybrid")
    {
        return Some("mshybrid");
    }
    Some(raw)
}

pub(super) fn update_mux(ui: &Shell, v: &Vm) {
    let mux = v.get("GetMuxStateJSON");
    let effective_mode = effective_mux_boot_mode(mux);
    ui.set_mux_writable(mux["writable"] == true);
    let mux_c: Vec<Choice> = array(&mux["supportedModes"])
        .iter()
        .map(|m| {
            choice(
                mux_label(m.as_str().unwrap_or("")),
                format!("mux:{}", string(m)),
                effective_mode == m.as_str(),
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
