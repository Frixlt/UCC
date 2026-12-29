// SPDX-License-Identifier: GPL-3.0-or-later
pub mod catalog;
mod charts;
mod cooling;
mod curves;
mod dashboard;
mod dgpu;
pub(crate) mod ec_controls;
mod helpers;
pub mod lab;
mod lab_schema;
mod lighting;
pub(crate) mod metrics;
mod overview;
mod peripherals;
mod power;
mod profiles;
#[allow(dead_code)]
pub mod registry;
mod routes;
mod settings;
mod utility;
pub mod vf_curve;
use slint::Model;

use charts::{fmt_hms, spark_paths};
pub(crate) use charts::{sample_at, tip_rows};
#[cfg(test)]
pub(crate) use curves::fan_curve_path;
pub(crate) use curves::{builtin_preset_curves, curve_line_hit};
use curves::{curve_hit, curve_readout, mini_curve_path};
pub(crate) use dgpu::effective_mux_boot_mode;
pub(crate) use helpers::choice_removable;
use helpers::{
    coolant_path, fan_icon_path, first_str, list, localize_battery_status, scaled_num, scaled_unit,
};
use routes::TABS;
pub use routes::{results, valid_route};
use slint::{ComponentHandle, SharedString};
#[cfg(test)]
pub(crate) use {
    charts::{metric_scale, metric_unit},
    curves::stepped_pump_path,
    helpers::format_build_commit,
    routes::device_order,
};

use cooling::update_cooling;
use dgpu::update_dgpu;
use helpers::{choice, set_model};
use overview::update_overview;
use peripherals::update_peripherals;
use power::update_power;
use profiles::update_profiles;
use settings::{build_cpu_policy_rows, update_settings};
use utility::update_diagnostics;

use crate::{ipc::Route, model::*, settings::HUBS, style, threads, Result};
use serde_json::Value;
use ucc_i18n::Message::*;
use ucc_ui::{BannerItem, LeaseRowData, NotificationRow, SearchHit, Shell, Style};

pub struct View {
    tokens: Value,
    pub backend: &'static str,
    wave: threads::Wave,
    frame: Option<crate::effects::Frame>,
    wheel_cache: Option<(u8, slint::Image)>,
    hue_cache: Option<slint::Image>,
    sv_cache: Option<(u16, slint::Image)>,
    english: Option<bool>,
}

impl View {
    pub fn new(backend: &'static str) -> Result<Self> {
        Ok(Self {
            tokens: style::tokens()?,
            backend,
            wave: threads::Wave::default(),
            frame: None,
            wheel_cache: None,
            hue_cache: None,
            sv_cache: None,
            english: None,
        })
    }

    pub fn advance_wave(&mut self, ui: &Shell) {
        ui.set_phase((ui.get_phase() + 1) % threads::PERIOD as i32);
        if let Some(frame) = self.wave.advance() {
            ui.set_threads(frame);
        }
    }

    pub fn update(&mut self, ui: &Shell, v: &Vm) -> Result<()> {
        let t = |m| v.t(m);
        let p = &v.pref;
        let h = v.route.0;
        let tab = v.route.1;
        let eff_theme = p.effective_theme(v.system_dark);
        let opaque = p.opaque || p.blur_mode == 2 || eff_theme >= 2 || self.backend.is_empty();
        let side_eff = p.effective_side();
        let pal = style::palette(
            &self.tokens,
            eff_theme,
            p.window,
            side_eff,
            p.density,
            p.tint,
            opaque,
        )?;
        let wave_colors = [
            pal.accent,
            pal.gpu,
            pal.fan_w,
            pal.info,
            pal.warn,
            pal.light_w,
        ];
        let style = ui.global::<Style>();
        if self.english.is_none() {
            style.on_curve_hit(curve_hit);
            style.on_curve_line_hit(curve_line_hit);
            style.on_curve_readout(curve_readout);
            style.on_sample_at(sample_at);
            style.on_clock_at(|ms| fmt_hms(i64::from(ms)).into());
            style.on_tip_rows(tip_rows);
            style.on_fan_path(fan_icon_path);
            style.on_coolant_path(coolant_path);
        }
        style.set_p(pal);

        if ui.get_t().hubs.row_count() == 0 || self.english != Some(p.english) {
            ui.set_t(style::labels(v.lang()));
            self.english = Some(p.english);
        }

        ui.set_opaque(opaque);
        ui.set_rail(p.rail);
        ui.set_modular(p.modular);
        ui.set_english(p.english);
        ui.set_online(v.online);
        ui.set_dirty(!v.draft.dirty.is_empty());
        ui.set_is_utility(v.is_utility_route());
        ui.set_search(v.search.is_some());
        ui.set_hub(h as i32);
        ui.set_tab(tab as i32);
        ui.set_has_unread(v.has_unread || !v.online);
        ui.set_anim_active(p.animate(v.power, true));
        ui.set_wc_connected(v.get("GetWaterCoolerConnected") == true);
        let pump = v
            .get("GetWaterCoolerPumpLevel")
            .as_i64()
            .and_then(|n| i32::try_from(n).ok())
            .and_then(|n| ucc_core::SafePumpVoltage::from_discrete_code(n).ok());
        ui.set_wc_manual_level(pump.map_or(0, |p| i32::from(p.speed_level())));
        ui.set_theme_idx(eff_theme);
        ui.set_theme_auto(p.theme_auto);

        let full_dev = v
            .get("GetDeviceName")
            .as_str()
            .unwrap_or("MECHREVO YAOSHI / Series-X6AR55xY");
        let (dev_main, dev_sub) = full_dev
            .split_once('/')
            .map(|(a, b)| (a.trim(), b.trim()))
            .unwrap_or((full_dev.trim(), ""));
        ui.set_device_title(dev_main.into());
        ui.set_device_sub(dev_sub.into());

        ui.set_power(metrics::power_source(v).into());
        ui.set_connection(t(if v.online { Connected } else { Offline }).into());

        let active = v.get("GetActiveProfileJSON");
        let active_name = active["name"].as_str().unwrap_or("—");
        ui.set_active_profile_short(active_name.into());
        ui.set_shortcut(p.shortcut.clone().into());
        ui.set_search_label(t(Search).into());

        // Heading & Sub-tabs
        let mut tabs = Vec::new();
        if v.search.is_some() {
            ui.set_heading(t(Search).into());
        } else if v.route == Route(7, 1) {
            ui.set_heading(t(About).into());
        } else if v.route == Route(8, 0) {
            ui.set_heading(t(Messages).into());
        } else {
            ui.set_heading(t(HUBS[h]).into());
        }

        if v.search.is_none() && v.route != Route(7, 1) && v.route != Route(8, 0) && h != 7 {
            for (i, m) in TABS[h].iter().enumerate() {
                tabs.push(choice(t(*m), format!("tab:{i}"), i == tab));
            }
            if h == 1 {
                tabs.push(choice("RAPL PID", "tab:3", tab == 3));
            }
        }
        set_model(ui.get_tabs(), |m| ui.set_tabs(m), tabs);

        v.lab.draw(ui, v.pref.english);
        update_pending(ui, v);
        if let Some(item) = &v.confirm_removal {
            let (prompt, action) = if item.builtin {
                (ConfirmHideProfile, HideProfile)
            } else {
                (ConfirmDeleteProfile, Delete)
            };
            ui.set_remove_prompt(t(prompt).replace("{}", &item.name).into());
            ui.set_remove_action(t(action).into());
            ui.set_remove_cancel(t(CancelRemoval).into());
        } else {
            ui.set_remove_prompt(Default::default());
        }
        ui.set_can_undo_home(v.undo_home.is_some() && v.message == Some(Done));
        ui.set_can_undo_removal(
            v.undo_removal.is_some() && matches!(v.message, Some(Done | Failed | Busy)),
        );
        if v.online && matches!(v.route, Route(2, 0 | 2)) {
            if let Some(prompt) = v.curve_prompt {
                let levels = [t(Off), "7 V", "8 V", "11 V"];
                let val_str = |speed: u8| {
                    if v.channel == 3 {
                        (*levels.get(speed as usize).unwrap_or(&"—")).to_string()
                    } else {
                        format!("{speed}%")
                    }
                };
                ui.set_curve_prompt_x(prompt.anchor_x);
                ui.set_curve_prompt_y(prompt.anchor_y);
                match prompt.op {
                    CurvePointOp::Add { temp, speed } => {
                        let denom = if v.channel == 3 { 3.0 } else { 100.0 };
                        let val = val_str(speed);
                        ui.set_curve_prompt_kind(1);
                        ui.set_curve_pending_kind(1);
                        ui.set_curve_prompt_title(
                            format!("{} · {temp} °C · {val}", t(AddPointTitle)).into(),
                        );
                        ui.set_curve_prompt_ok(t(AddWord).into());
                        ui.set_curve_prompt_cancel(t(CancelRemoval).into());
                        ui.set_curve_pending_x(((temp as f32 - 20.0) / 80.0).clamp(0.0, 1.0));
                        ui.set_curve_pending_y(
                            (138.0 - 134.0 * (f32::from(speed) / denom)).clamp(2.0, 138.0) / 140.0,
                        );
                        ui.set_curve_pending_idx(-1);
                    }
                    CurvePointOp::Delete { index, temp, speed } => {
                        let val = val_str(speed);
                        ui.set_curve_prompt_kind(2);
                        ui.set_curve_pending_kind(2);
                        ui.set_curve_prompt_title(
                            format!("{} · {temp} °C · {val}", t(DeletePointTitle)).into(),
                        );
                        ui.set_curve_prompt_ok(t(Delete).into());
                        ui.set_curve_prompt_cancel(t(CancelRemoval).into());
                        ui.set_curve_pending_x(0.0);
                        ui.set_curve_pending_y(0.0);
                        ui.set_curve_pending_idx(index as i32);
                    }
                }
            } else {
                ui.set_curve_prompt_kind(0);
                ui.set_curve_pending_kind(0);
                ui.set_curve_pending_idx(-1);
            }
        } else {
            ui.set_curve_prompt_kind(0);
            ui.set_curve_pending_kind(0);
            ui.set_curve_pending_idx(-1);
        }
        ui.set_toast_text(
            match v.message {
                Some(Failed) => format!("{} · {}", t(Failed), v.failure),
                Some(m) => t(m).to_string(),
                None => String::new(),
            }
            .into(),
        );

        // Leases (shared on Overview / Power / Diagnostics)
        let leases_vec: Vec<LeaseRowData> = serde_json::from_value::<
            ucc_contracts::GetActiveLeasesResponseDto,
        >(v.get("GetActiveLeasesJSON").clone())
        .map(|dto| {
            dto.leases
                .into_iter()
                .map(|l| LeaseRowData {
                    resource: format!("{:?}", l.resource).into(),
                    priority: format!("{:?}", l.priority).into(),
                    principal: l.principal.into(),
                    scope: format!("{:?}", l.scope).into(),
                })
                .collect()
        })
        .unwrap_or_default();
        set_model(ui.get_leases(), |m| ui.set_leases(m), leases_vec);

        // Page-specific models
        ui.set_hero(
            v.search.is_none()
                && (v.route == Route(1, 0)
                    || v.route == Route(0, 0)
                        && v.online
                        && active["id"].is_string()
                        && v.pref.home_modules.first() == Some(&true)),
        );

        if ui.get_hero() {
            let preview = if v.route == Route(1, 0) {
                catalog::subject(v).and_then(|p| serde_json::to_value(p).ok())
            } else {
                None
            };
            if let Some(frame) = self.wave.update(
                preview.as_ref().unwrap_or(active),
                wave_colors,
                ui.get_anim_active(),
            ) {
                ui.set_threads(frame);
            }
        } else {
            self.wave = threads::Wave::default();
        }
        if v.search.is_some() {
            let hits = results(v);
            ui.set_search_query(v.search.as_deref().unwrap_or_default().into());
            ui.set_search_group(v.search_group as i32);
            ui.set_search_found_label(format!("{} · {}", t(ResultsCount), hits.len()).into());
            let hit_rows: Vec<SearchHit> = hits
                .iter()
                .enumerate()
                .map(|(i, (r, m))| SearchHit {
                    group: t(HUBS[r.0]).into(),
                    title: t(*m).into(),
                    location: t(HUBS[r.0]).into(),
                    cmd: format!("result:{i}").into(),
                    active: i == v.search_index,
                })
                .collect();
            set_model(ui.get_search_hits(), |m| ui.set_search_hits(m), hit_rows);
            return Ok(());
        }

        match h {
            0 => update_overview(ui, v),
            1 => update_profiles(ui, v),
            2 => update_cooling(ui, v),
            3 => update_power(ui, v),
            9 => update_dgpu(ui, v),
            4 => update_peripherals(self, ui, v),
            5 => {
                let f = [Feature::Plugins, Feature::Input, Feature::Automation][tab.min(2)];
                ui.set_policy_dirty(v.draft.dirty.contains(&3));
                ui.set_active_power_col(
                    string(&v.get("GetPowerPolicyJSON")["real_power_source"]).into(),
                );
                set_model(
                    ui.get_cpu_policy_rows(),
                    |m| ui.set_cpu_policy_rows(m),
                    build_cpu_policy_rows(v),
                );

                ui.set_gate_status(
                    t(if f.advertised(v.get("GetCapabilitiesJSON")) {
                        Advertised
                    } else {
                        Unsupported
                    })
                    .into(),
                );
            }
            6 => update_settings(ui, v, self.backend, opaque, side_eff),
            7 => update_diagnostics(ui, v),
            _ => {
                let en = v.pref.english;
                let total = v.events.len();
                let mut err_n = 0usize;
                let mut warn_n = 0usize;
                let mut info_n = 0usize;
                for e in &v.events {
                    match e.severity {
                        EventSeverity::Error => err_n += 1,
                        EventSeverity::Warning => warn_n += 1,
                        EventSeverity::Success | EventSeverity::Info => info_n += 1,
                    }
                }
                let fmt_tab = |label: &str, count: usize| -> String {
                    if count > 0 {
                        format!("{label} ({count})")
                    } else {
                        label.to_owned()
                    }
                };
                let filters = vec![
                    choice(
                        &fmt_tab(if en { "All" } else { "Все" }, total),
                        "event-filter:0",
                        v.event_filter == 0,
                    ),
                    choice(
                        &fmt_tab(if en { "Errors" } else { "Ошибки" }, err_n),
                        "event-filter:1",
                        v.event_filter == 1,
                    ),
                    choice(
                        &fmt_tab(if en { "Warnings" } else { "Предупр." }, warn_n),
                        "event-filter:2",
                        v.event_filter == 2,
                    ),
                    choice(
                        &fmt_tab(if en { "Events" } else { "События" }, info_n),
                        "event-filter:3",
                        v.event_filter == 3,
                    ),
                ];
                let mut ranked: Vec<(usize, &NotificationEvent)> = v
                    .events
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| match v.event_filter {
                        1 => e.severity == EventSeverity::Error,
                        2 => e.severity == EventSeverity::Warning,
                        3 => matches!(e.severity, EventSeverity::Success | EventSeverity::Info),
                        _ => true,
                    })
                    .collect();
                ranked.sort_by(|(ia, a), (ib, b)| {
                    b.severity.cmp(&a.severity).then_with(|| ia.cmp(ib))
                });
                let evs: Vec<NotificationRow> = ranked
                    .into_iter()
                    .map(|(_, e)| {
                        let sev_label = match e.severity {
                            EventSeverity::Error => {
                                if en {
                                    "Error"
                                } else {
                                    "Ошибка"
                                }
                            }
                            EventSeverity::Warning => {
                                if en {
                                    "Warning"
                                } else {
                                    "Предупр."
                                }
                            }
                            EventSeverity::Success => {
                                if en {
                                    "Done"
                                } else {
                                    "Готово"
                                }
                            }
                            EventSeverity::Info => {
                                if en {
                                    "Info"
                                } else {
                                    "Инфо"
                                }
                            }
                        };
                        NotificationRow {
                            id: e.id.to_string().into(),
                            severity: e.severity.code(),
                            severity_label: sev_label.into(),
                            source: e.source.clone().into(),
                            title: e.title.clone().into(),
                            detail: e.detail.clone().into(),
                            count_label: if e.count > 1 {
                                format!("×{}", e.count).into()
                            } else {
                                SharedString::default()
                            },
                        }
                    })
                    .collect();
                set_model(ui.get_events(), |m| ui.set_events(m), evs);
                set_model(ui.get_event_filters(), |m| ui.set_event_filters(m), filters);
                ui.set_event_total(total as i32);
                ui.set_event_clear_label(
                    if en {
                        "Clear all"
                    } else {
                        "Очистить всё"
                    }
                    .into(),
                );
                ui.set_event_empty_filter_label(
                    if en {
                        "No notifications in this category"
                    } else {
                        "Нет уведомлений в этой категории"
                    }
                    .into(),
                );
            }
        }
        Ok(())
    }
}

pub(crate) fn update_pending(ui: &Shell, v: &Vm) {
    let t = |m| v.t(m);
    // Priority Banners & Pending changes
    let mut banners = Vec::new();
    if !v.online {
        banners.push(BannerItem {
            level: 1,
            text: format!("uccd · {}", t(Offline)).into(),
            action_label: t(Refresh).into(),
            action_id: "refresh".into(),
            secondary_label: t(Diagnostics).into(),
            secondary_id: "jump:7:0".into(),
        });
    } else if v
        .get("GetDriverHealthJSON")
        .get("healthy")
        .and_then(Value::as_bool)
        .or_else(|| {
            v.get("GetDriverHealthJSON")
                .get("available")
                .and_then(Value::as_bool)
        })
        == Some(false)
    {
        banners.push(BannerItem {
            level: 1,
            text: format!("uwcc-rs · {}", t(Unsupported)).into(),
            action_label: t(Diagnostics).into(),
            action_id: "jump:7:0".into(),
            secondary_label: Default::default(),
            secondary_id: Default::default(),
        });
    }
    if let Some(warning) = v.profile_warning() {
        banners.push(BannerItem {
            level: if warning == ProfileJournalBlocked {
                0
            } else {
                1
            },
            text: t(warning).into(),
            action_label: t(Diagnostics).into(),
            action_id: "jump:7:0".into(),
            secondary_label: Default::default(),
            secondary_id: Default::default(),
        });
    }
    if let Some((target, battery_eco)) = v.pending_renderer_restart() {
        let text = if battery_eco {
            t(RenderBatteryRestartBanner).replace("{0}", target)
        } else {
            t(RenderRestartBanner)
                .replace("{0}", v.active_renderer)
                .replace("{1}", target)
        };
        banners.push(BannerItem {
            level: if battery_eco { 1 } else { 2 },
            text: text.into(),
            action_label: t(RestartUi).into(),
            action_id: "restart-ui".into(),
            secondary_label: t(Later).into(),
            secondary_id: "dismiss-renderer-restart".into(),
        });
    }
    let pending_vec = crate::changes::pending(v);
    ui.set_changes_open(v.changes_open && !pending_vec.is_empty());
    set_model(
        ui.get_pending_changes(),
        |m| ui.set_pending_changes(m),
        pending_vec,
    );
    set_model(ui.get_banners(), |m| ui.set_banners(m), banners);
}
