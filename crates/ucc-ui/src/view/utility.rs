// SPDX-License-Identifier: GPL-3.0-or-later
use super::helpers::{build_commit_label, first_str, set_model};
use super::metrics;
use crate::{about_docs, ipc::sleeping, model::*};
use serde_json::Value;
use ucc_i18n::Message::*;
use ucc_ui::{AboutDocBlock, AboutDocItem, AboutPackageRow, DiagPair, Shell};

pub(super) fn update_diagnostics(ui: &Shell, v: &Vm) {
    let t = |m| v.t(m);
    let sys = v.get("GetSystemInfoJSON");
    let health = v.get("GetDriverHealthJSON");
    let diag = v.get("GetDiagnosticsJSON");
    let active = v.get("GetActiveProfileJSON");
    let limits: Vec<String> = array(metrics::profile_limits(active))
        .iter()
        .filter_map(|n| n.as_u64().map(|w| w.to_string()))
        .collect();
    let limits_str = if active["id"] == "unapplied" {
        String::from("—")
    } else if limits.is_empty() {
        t(Defaults).to_string()
    } else {
        format!("{} W", limits.join(" / "))
    };
    let dgpu_cold = sleeping(&v.data);
    let gpu_name = first_str(sys, &["dGpuModel", "dGPU"]);
    let igpu_name = first_str(sys, &["iGpuModel", "iGPU"]);
    let model = first_str(sys, &["boardName", "laptopModel", "deviceName"]);
    let cpu_name = first_str(sys, &["cpuModel", "CPU"]);

    let hw_left = vec![
        DiagPair {
            label: t(ModelWord).into(),
            value: if model.is_empty() { "—" } else { model }.into(),
            tone: 0,
        },
        DiagPair {
            label: "CPU".into(),
            value: if cpu_name.is_empty() { "—" } else { cpu_name }.into(),
            tone: 0,
        },
        DiagPair {
            label: "PL1 / PL2 / PL4".into(),
            value: limits_str.into(),
            tone: 0,
        },
    ];
    let hw_right = vec![
        DiagPair {
            label: "dGPU".into(),
            value: if dgpu_cold {
                if gpu_name.is_empty() {
                    "D3cold".to_string()
                } else {
                    format!("{gpu_name} · D3cold")
                }
            } else if gpu_name.is_empty() {
                "—".to_string()
            } else {
                gpu_name.to_string()
            }
            .into(),
            tone: if dgpu_cold { 2 } else { 0 },
        },
        DiagPair {
            label: t(Source).into(),
            value: ui.get_power(),
            tone: 0,
        },
        DiagPair {
            label: t(Active).into(),
            value: active["name"].as_str().unwrap_or("—").into(),
            tone: 1,
        },
    ];
    set_model(ui.get_hw_left(), |m| ui.set_hw_left(m), hw_left);
    set_model(ui.get_hw_right(), |m| ui.set_hw_right(m), hw_right);

    let drv_ok = health
        .get("healthy")
        .and_then(Value::as_bool)
        .or_else(|| health.get("available").and_then(Value::as_bool))
        .unwrap_or(false);
    let drv_raw = first_str(health, &["platformBackend", "driver"]);
    let drv_name = if drv_raw.is_empty() {
        if drv_ok {
            "uwcc_rs"
        } else {
            "—"
        }
    } else {
        drv_raw
    };
    let kernel = first_str(health, &["kernel"]);
    let drv_display = if kernel.is_empty() {
        format!(
            "{drv_name} · {}",
            t(if drv_ok { AvailableWord } else { Unsupported })
        )
    } else {
        format!(
            "{drv_name} ({kernel}) · {}",
            t(if drv_ok { AvailableWord } else { Unsupported })
        )
    };
    let contract_ver = if diag["contract_version"].is_object() {
        let c = &diag["contract_version"];
        format!(
            "v{}.{}.{}",
            c["major"].as_u64().unwrap_or(1),
            c["minor"].as_u64().unwrap_or(0),
            c["patch"].as_u64().unwrap_or(0)
        )
    } else {
        let s = first_str(diag, &["contract_version", "contract"]);
        if s.is_empty() {
            "—".into()
        } else {
            s.into()
        }
    };
    let lifecycle_val = first_str(diag, &["lifecycle"]);
    let mut svc_rows = vec![
        DiagPair {
            label: t(ServiceVersion).into(),
            value: string(v.get("UccdVersion")).into(),
            tone: if v.online { 1 } else { 3 },
        },
        DiagPair {
            label: t(DriverWord).into(),
            value: drv_display.into(),
            tone: if drv_ok { 1 } else { 3 },
        },
        DiagPair {
            label: t(LifecycleWord).into(),
            value: if lifecycle_val.is_empty() {
                "—"
            } else {
                lifecycle_val
            }
            .into(),
            tone: 0,
        },
        DiagPair {
            label: t(ContractWord).into(),
            value: contract_ver.into(),
            tone: 0,
        },
    ];
    if let Some(blocked) = diag["durability_unknown"].as_bool() {
        svc_rows.push(DiagPair {
            label: "TxJournal".into(),
            value: format!("durability_unknown = {blocked}").into(),
            tone: if blocked { 3 } else { 0 },
        });
    }
    let safety = first_str(diag, &["thermal_safety"]);
    if !safety.is_empty() {
        svc_rows.push(DiagPair {
            label: t(Safety).into(),
            value: safety.into(),
            tone: if safety.eq_ignore_ascii_case("normal") {
                1
            } else {
                2
            },
        });
    }
    if !v.failure.is_empty() {
        svc_rows.push(DiagPair {
            label: t(Failed).into(),
            value: v.failure.clone().into(),
            tone: 2,
        });
    }
    set_model(ui.get_service_rows(), |m| ui.set_service_rows(m), svc_rows);

    let mut sensor_rows = build_diagnostics_sensor_rows(v, dgpu_cold);
    sensor_rows.extend(super::ec_controls::build_ec_diag_rows(v));
    set_model(ui.get_sensor_rows(), |m| ui.set_sensor_rows(m), sensor_rows);

    ui.set_about_tab(v.about_tab as i32);
    ui.set_about_build_commit(build_commit_label().into());
    ui.set_diag_model(model.into());
    ui.set_diag_cpu(cpu_name.into());
    ui.set_diag_igpu(igpu_name.into());
    ui.set_diag_gpu(gpu_name.into());
    ui.set_diag_driver(if drv_ok { drv_name } else { "missing" }.into());

    let lic_docs: Vec<AboutDocItem> = about_docs::license_docs()
        .into_iter()
        .map(|d| AboutDocItem {
            id: d.id.into(),
            title: d.title.into(),
            summary: d.summary.into(),
            body: d.body.into(),
            expanded: v.about_doc_open == d.id,
        })
        .collect();
    set_model(
        ui.get_about_license_docs(),
        |m| ui.set_about_license_docs(m),
        lic_docs,
    );
    let cr_docs: Vec<AboutDocItem> = about_docs::credit_docs()
        .into_iter()
        .map(|d| AboutDocItem {
            id: d.id.into(),
            title: d.title.into(),
            summary: d.summary.into(),
            body: d.body.into(),
            expanded: v.about_doc_open == d.id,
        })
        .collect();
    set_model(
        ui.get_about_credit_docs(),
        |m| ui.set_about_credit_docs(m),
        cr_docs,
    );
    let (pkg_total, pkgs) = about_docs::packages(&v.about_pkg_query);
    ui.set_about_pkg_query(v.about_pkg_query.clone().into());
    ui.set_about_pkg_total(pkg_total as i32);
    let pkg_rows: Vec<AboutPackageRow> = pkgs
        .into_iter()
        .map(|p| AboutPackageRow {
            name: p.name.into(),
            version: p.version.into(),
            license: p.license.into(),
        })
        .collect();
    set_model(
        ui.get_about_packages(),
        |m| ui.set_about_packages(m),
        pkg_rows,
    );
    let open_blocks: Vec<AboutDocBlock> = about_docs::open_doc_blocks(&v.about_doc_open)
        .into_iter()
        .map(|b| AboutDocBlock {
            kind: b.kind,
            text: b.text.into(),
            col2: b.col2.into(),
            col3: b.col3.into(),
        })
        .collect();
    set_model(
        ui.get_about_open_doc_blocks(),
        |m| ui.set_about_open_doc_blocks(m),
        open_blocks,
    );
}

fn build_diagnostics_sensor_rows(v: &Vm, dgpu_cold: bool) -> Vec<DiagPair> {
    let mut rows = Vec::new();
    let last = v.history.back();
    let sample_f64 = |key: &str| last.and_then(|r| r.get(key)).and_then(Value::as_f64);

    if let Some(temp) = v
        .fan_sample("GetFanDataCPU", "temp")
        .map(f64::from)
        .or_else(|| sample_f64("0"))
    {
        let tone = if temp >= 90.0 {
            3
        } else if temp >= 78.0 {
            2
        } else {
            1
        };
        rows.push(DiagPair {
            label: "CPU Temp".into(),
            value: format!("{:.0} °C", temp).into(),
            tone,
        });
    }
    if let Some(rpm) = v.fan_sample("GetFanDataCPU", "realRpm") {
        let pct = v.fan_sample("GetFanDataCPU", "speed").unwrap_or(0);
        rows.push(DiagPair {
            label: "CPU Fan".into(),
            value: format!("{rpm} RPM · {pct}%").into(),
            tone: 0,
        });
    }
    if let Some(w) = sample_f64("2") {
        rows.push(DiagPair {
            label: "CPU Package Power".into(),
            value: format!("{:.1} W", w).into(),
            tone: 0,
        });
    }
    if let Some(mhz) = sample_f64("3") {
        rows.push(DiagPair {
            label: "CPU Frequency".into(),
            value: format!("{:.0} MHz", mhz).into(),
            tone: 0,
        });
    }
    if dgpu_cold {
        rows.push(DiagPair {
            label: "dGPU Sensors".into(),
            value: "D3cold (sleeping)".into(),
            tone: 2,
        });
    } else {
        if let Some(temp) = v
            .fan_sample("GetFanDataGPU1", "temp")
            .map(f64::from)
            .or_else(|| sample_f64("4"))
        {
            let tone = if temp >= 86.0 {
                3
            } else if temp >= 75.0 {
                2
            } else {
                1
            };
            rows.push(DiagPair {
                label: "dGPU Temp".into(),
                value: format!("{:.0} °C", temp).into(),
                tone,
            });
        }
        if let Some(rpm) = v.fan_sample("GetFanDataGPU1", "realRpm") {
            let pct = v.fan_sample("GetFanDataGPU1", "speed").unwrap_or(0);
            rows.push(DiagPair {
                label: "dGPU Fan".into(),
                value: format!("{rpm} RPM · {pct}%").into(),
                tone: 0,
            });
        }
        if let Some(w) = sample_f64("6") {
            rows.push(DiagPair {
                label: "dGPU Power".into(),
                value: format!("{:.1} W", w).into(),
                tone: 0,
            });
        }
        if let Some(mhz) = sample_f64("7") {
            rows.push(DiagPair {
                label: "dGPU Clock".into(),
                value: format!("{:.0} MHz", mhz).into(),
                tone: 0,
            });
        }
    }

    let bat_session = &v.get("session")["batteries"][0];
    let bat_ec = &v.get("GetSystemInfoJSON")["batteryEc"];
    if let Some(pct) = bat_session["chargePercent"]
        .as_f64()
        .or_else(|| bat_session["percentage"].as_f64())
        .or_else(|| bat_ec["chargePercent"].as_f64())
        .or_else(|| bat_ec["percentage"].as_f64())
    {
        rows.push(DiagPair {
            label: "Battery Charge".into(),
            value: format!("{:.0}%", pct).into(),
            tone: if pct <= 15.0 {
                3
            } else if pct <= 30.0 {
                2
            } else {
                1
            },
        });
    }
    if let Some(mv) = bat_ec["packVoltageMv"]
        .as_u64()
        .filter(|&mv| mv > 0)
        .or_else(|| bat_session["voltageMv"].as_u64().filter(|&mv| mv > 0))
    {
        let ma = bat_ec["currentMa"]
            .as_i64()
            .or_else(|| bat_session["currentMa"].as_i64())
            .unwrap_or(0);
        rows.push(DiagPair {
            label: "Battery Pack".into(),
            value: format!("{:.2} V · {} mA", mv as f64 / 1000.0, ma).into(),
            tone: 0,
        });
    }
    if let Some(cells) = bat_ec["cellVoltagesMv"]
        .as_array()
        .filter(|a| !a.is_empty())
    {
        let joined: Vec<String> = cells
            .iter()
            .filter_map(Value::as_u64)
            .map(|c| format!("{c}"))
            .collect();
        if !joined.is_empty() {
            rows.push(DiagPair {
                label: "Battery 4S Cells".into(),
                value: format!("{} mV", joined.join(" / ")).into(),
                tone: 0,
            });
        }
    }
    if v.get("GetWaterCoolerConnected") == true {
        let fan = v.get("GetWaterCoolerFanSpeed").as_i64().unwrap_or(0);
        rows.push(DiagPair {
            label: "Water Cooler".into(),
            value: format!("Connected · Fan {fan}%").into(),
            tone: 1,
        });
    }
    rows
}
