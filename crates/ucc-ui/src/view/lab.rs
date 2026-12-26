// SPDX-License-Identifier: GPL-3.0-or-later
//! Interactive design mode. Values live only in this process, never in the daemon or preferences.
use super::helpers::{choice, list};
use super::lab_schema::{fields, tr, Field, PAGES};
use crate::ipc::Route;
use std::collections::BTreeMap;
use ucc_ui::{LabData, LabRow, Shell};
#[derive(Default)]
pub struct Lab {
    pub enabled: bool,
    pub open: bool,
    pub page: usize,
    values: BTreeMap<&'static str, i32>,
    timeline: Vec<String>,
    journal: Vec<String>,
    pub result: String,
    pub pending: bool,
    pub serial: i32,
}
pub fn page_for(route: Route) -> usize {
    match route {
        Route(5, 0) => 0,
        Route(5, 1) => 2,
        Route(5, 2) => 5,
        Route(1, 3) => 7,
        Route(1, _) => 9,
        Route(2, _) => 10,
        Route(9, _) => 11,
        Route(3, 0) => 12,
        Route(3, _) => 13,
        Route(4, _) => 14,
        Route(6, 2) => 8,
        Route(7, 0) => 15,
        _ => 16,
    }
}
impl Lab {
    fn value(&self, f: &Field) -> i32 {
        self.values
            .get(f.id)
            .copied()
            .unwrap_or(f.range.2)
            .clamp(f.range.0, f.range.1)
    }
    fn get(&self, key: &str) -> i32 {
        fields(self.page).iter().find(|f| f.id == key).map_or_else(
            || self.values.get(key).copied().unwrap_or_default(),
            |f| self.value(f),
        )
    }
    fn label(&self, key: &str, en: bool) -> String {
        fields(self.page)
            .iter()
            .find(|f| f.id == key)
            .and_then(|f| f.options.split('|').nth(self.value(f) as usize))
            .map(|s| tr(s, en))
            .unwrap_or_default()
            .into()
    }
    pub fn switch(&mut self, n: usize) {
        self.open = n < PAGES.len();
        self.page = n.min(16);
        self.result.clear();
        self.pending = false;
        self.serial = self.serial.wrapping_add(1);
    }
    pub fn command(&mut self, cmd: &str, arg: &str, route: Route, en: bool) -> Option<()> {
        let t = |s: &'static str| tr(s, en);
        match cmd {
            "lab" if !self.enabled => return None,
            "lab" => self.switch(if arg.is_empty() {
                if self.open {
                    17
                } else {
                    page_for(route)
                }
            } else {
                arg.parse().ok()?
            }),
            _ if !self.open => return None,
            "lab-reset" => {
                for f in fields(self.page) {
                    self.values.remove(f.id);
                }
                if self.page == 3 {
                    self.timeline.clear()
                }
                self.switch(self.page)
            }
            "lab-set" => {
                let (k, n) = arg.split_once(':')?;
                let n = n.parse::<i32>().ok()?;
                let f = fields(self.page).into_iter().find(|f| f.id == k)?;
                if !(f.range.0..=f.range.1).contains(&n) {
                    return None;
                }
                self.values.insert(f.id, n);
                match k {
                    "high" if self.get("low") >= n => {
                        self.values.insert("low", n - 1);
                    }
                    "low" if self.get("high") <= n => {
                        self.values.insert("high", n + 1);
                    }
                    "charge" if n < 3 => {
                        self.values.insert("high", 80 + 10 * n);
                        self.values.insert("low", 40);
                    }
                    "minfreq" if self.get("maxfreq") < n => {
                        self.values.insert("maxfreq", n);
                    }
                    "maxfreq" if self.get("minfreq") > n => {
                        self.values.insert("minfreq", n);
                    }
                    "mux" if n == 2 => {
                        self.values.insert("swap", 0);
                    }
                    "swap" if self.get("mux") == 2 => {
                        self.values.insert("swap", 0);
                    }
                    "event" if self.get("record") == 1 => self.record(en),
                    "dpi" => {
                        for key in ["dx", "dy"] {
                            self.values.insert(key, 400 << n);
                        }
                    }
                    "sig" | "quarantine" | "revoke" | "epoch" | "floor" => {
                        self.values.remove("installed");
                        self.values.remove("plugin");
                    }
                    _ => {}
                }
                self.result.clear();
                self.pending = false;
            }
            "lab-add" if self.page == 3 => self.record(en),
            "lab-remove" if self.page == 3 => {
                self.timeline.pop();
            }
            "lab-cancel" => {
                self.pending = false;
                self.result = t("Rolled back~Отменено").into();
            }
            "lab-run" => {
                self.serial = self.serial.wrapping_add(1);
                self.result = match self.page {
                    0 => {
                        let stopped = self.get("sig") != 0
                            || self.get("quarantine") != 0
                            || self.get("revoke") != 0
                            || self.get("floor") > self.values.get("epoch").copied().unwrap_or(15);
                        let step = if stopped {
                            0
                        } else {
                            (self.get("installed") + 1).min(3)
                        };
                        self.values.insert("installed", step);
                        t(["Quarantine · Invalid trust chain~Карантин · Ошибка доверия","1/3 · Test signature valid · Review permissions~1/3 · Тестовая подпись верна · Проверьте права","2/3 · Quotas reviewed · Confirm~2/3 · Квоты проверены · Подтвердите","3/3 · Demo package installed~3/3 · Демопакет установлен"][step as usize]).into()
                    }
                    3 if !self.pending => {
                        self.pending = true;
                        t("Confirm within 15 s · Emergency Ungrab~Подтвердите за 15 с · Emergency Ungrab").into()
                    }
                    3 => {
                        self.pending = false;
                        format!(
                            "{} → {} · {}",
                            self.label("button", en),
                            self.label("bind", en),
                            self.label("repeat", en)
                        )
                    }
                    5 => {
                        let line = if self.get("override") > 0
                            || self.get("cycle") > 0
                            || self.get("input") < self.get("threshold") + self.get("hyst")
                        {
                            t("Guard blocked · No lease~Условие не выполнено · Без аренды")
                                .to_owned()
                        } else {
                            format!(
                                "{} → {} · {} · {} · TTL {} s",
                                self.label("trigger", en),
                                self.label("action", en),
                                self.label("target", en),
                                self.label("priority", en),
                                self.get("ttl")
                            )
                        };
                        self.journal.insert(0, line.clone());
                        self.journal.truncate(8);
                        line
                    }
                    6 => {
                        let i = self.get("rule") as usize;
                        self.values.insert("trigger", [0, 2, 6, 8, 1][i]);
                        self.values.insert("action", if i == 3 { 2 } else { 0 });
                        self.values.insert("target", [3, 0, 4, 0, 1][i]);
                        self.values
                            .insert("threshold", if i == 3 { 85 } else { 70 });
                        self.switch(5);
                        self.summary(en)
                    }
                    7 => {
                        self.values.remove("pid");
                        self.values.remove("clamp");
                        t("Baseline restored~Восстановлен исходный режим").into()
                    }
                    15 => format!(
                        "{} · {}",
                        self.summary(en),
                        t("Replay checkpoint~Контрольная точка")
                    ),
                    _ => self.summary(en),
                };
            }
            _ => return None,
        }
        Some(())
    }
    fn record(&mut self, en: bool) {
        if self.timeline.len() < 32 {
            self.timeline.push(format!(
                "{} · {} ms",
                self.label("event", en),
                self.get("delay")
            ));
        }
    }
    fn summary(&self, en: bool) -> String {
        let n = |s| self.get(s);
        let l = |s| self.label(s, en);
        let t = |s: &'static str| tr(s, en);
        match self.page {
            0 => format!(
                "UCC · telemetry.uccpkg · {} · CPU {}% · RAM {} MiB · {}/s",
                l("runtime"),
                n("quota"),
                n("ram"),
                n("ipc")
            ),
            1 => format!(
                "{} · {}",
                l("trust"),
                if n("revoke") > 0 || n("floor") > n("epoch") {
                    "Revoked"
                } else {
                    "Trusted"
                }
            ),
            2 => format!(
                "{} · {} × {} DPI · {} · CPU {}",
                l("transport"),
                n("dx"),
                n("dy"),
                l("hz"),
                if n("hz") >= 5 { "↑↑" } else { "↓" }
            ),
            3 => format!(
                "{} · {} · {} → {} · {} ms",
                l("layer"),
                l("app"),
                l("gesture"),
                l("bind"),
                n("delay")
            ),
            4 => format!(
                "{} · {} · PenSample {}°",
                l("screen"),
                l("rotation"),
                n("tilt")
            ),
            5 => format!(
                "{} ≥ {} + {} → {} · dwell {} s · cooldown {} s",
                l("trigger"),
                n("threshold"),
                n("hyst"),
                l("action"),
                n("dwell"),
                n("cool")
            ),
            6 => l("rule"),
            7 => format!(
                "{} · PID {} · PL1 {} W · {} °C",
                l("status"),
                if n("status") == 0 && n("pid") == 1 {
                    "ON"
                } else {
                    "OFF"
                },
                n("pl"),
                n("temp")
            ),
            8 => format!(
                "{} · {} mV · Tau {} s · RAM OC {}",
                l("cpu"),
                n("uv"),
                n("tau"),
                l("ramoc")
            ),
            9 => format!(
                "CPU {}–{} MHz · GPU {} °C · {}",
                n("minfreq") * 100,
                n("maxfreq") * 100,
                n("gt"),
                l("refresh")
            ),
            10 => format!(
                "{} · {} ms · BLE {} · #{:02X}{:02X}{:02X}",
                l("ec"),
                n("step") * 100,
                l("ble"),
                n("cr"),
                n("cg"),
                n("cb")
            ),
            11 => format!(
                "{} · {} · {}",
                l("mux"),
                if n("mux") == 2 {
                    "Hot-Swap locked"
                } else if n("swap") == 1 {
                    "iGPU-only"
                } else {
                    "Hybrid"
                },
                l("proc")
            ),
            12 => format!(
                "{}% → {}% · {} · Blackwell suspend",
                n("low"),
                n("high"),
                l("rate")
            ),
            13 => format!("{} → {}", l("wmi"), l("remap")),
            14 => format!("{} · LED {} / 126 · {}", l("cal"), n("walk"), l("zone")),
            15 => format!(
                "t + {} s · {} · Safety Oracle {}/4 · {}",
                n("seek"),
                l("scenario"),
                if n("degraded") == 1 { 3 } else { 4 },
                l("migration")
            ),
            _ => format!(
                "{} · {} · {}% · {}",
                l("tray"),
                l("osd"),
                n("osdlevel"),
                if n("official") == 1 {
                    "main"
                } else {
                    t("Dev preview~Превью dev")
                }
            ),
        }
    }
    pub fn draw(&self, ui: &Shell, en: bool) {
        let t = |s: &'static str| tr(s, en);
        let mut data = LabData {
            open: self.open,
            launch: if self.enabled {
                t("Lab~Стенд").into()
            } else {
                "".into()
            },
            ..Default::default()
        };
        if self.open {
            data.page = self.page as i32;
            data.title = t(PAGES[self.page]).into();
            data.notice=t("Interactive preview · Changes stay in this window. Hardware and services are unaffected.~Интерактивный стенд · Изменения остаются в окне. Оборудование и службы работают в прежнем режиме.").into();
            data.pages = list(
                PAGES
                    .iter()
                    .enumerate()
                    .map(|(i, name)| choice(t(name), format!("lab:{i}"), self.page == i))
                    .collect(),
            );
            data.rows = list(
                fields(self.page)
                    .iter()
                    .map(|f| {
                        let value = self.value(f);
                        LabRow {
                            title: t(f.title).into(),
                            id: f.id.into(),
                            unit: f.unit.into(),
                            low: f.range.0,
                            high: f.range.1,
                            value,
                            label: self.label(f.id, en).into(),
                            options: list(if f.options.is_empty() {
                                vec![]
                            } else {
                                f.options
                                    .split('|')
                                    .enumerate()
                                    .map(|(i, s)| {
                                        choice(
                                            t(s),
                                            format!("lab-set:{}:{i}", f.id),
                                            i as i32 == value,
                                        )
                                    })
                                    .collect()
                            }),
                        }
                    })
                    .collect(),
            );
            data.summary = self.summary(en).into();
            data.run = t(match self.page {
                0 => "Install .uccpkg~Установить .uccpkg",
                3 if self.pending => "Confirm~Подтвердить",
                5 => "Dry-Run",
                6 => "Use template~Взять шаблон",
                7 => "Restore baseline~Вернуть исходные",
                15 => "Replay",
                16 => "Show OSD~Показать OSD",
                _ => "Test~Проверить",
            })
            .into();
            data.result = self.result.as_str().into();
            data.pending = self.pending;
            data.serial = self.serial;
            data.duration = if self.get("osd") == 5 { 10000 } else { 1500 };
            data.history = list(
                match self.page {
                    3 => self.timeline.as_slice(),
                    5 | 6 => self.journal.as_slice(),
                    _ => &[],
                }
                .iter()
                .map(|s| s.as_str().into())
                .collect(),
            );
            data.walk = self.get("walk");
            data.pressure = self.get("pressure");
            data.rgb = slint::Color::from_rgb_u8(
                self.get("cr") as u8,
                self.get("cg") as u8,
                self.get("cb") as u8,
            );
        }
        ui.set_lab(data)
    }
}
