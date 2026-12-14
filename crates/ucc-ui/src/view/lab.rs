// SPDX-License-Identifier: GPL-3.0-or-later
//! Interactive design mode. Values live only in this process, never in the daemon or preferences.
use super::{choice, list};
use crate::ipc::Route;
use std::collections::BTreeMap;
use ucc_ui::{LabData, LabRow, Shell};
#[derive(Default)]
pub struct Lab {
    pub open: bool,
    pub page: usize,
    values: BTreeMap<&'static str, i32>,
    timeline: Vec<String>,
    journal: Vec<String>,
    pub result: String,
    pub pending: bool,
    pub serial: i32,
}
struct Field {
    id: &'static str,
    title: &'static str,
    range: (i32, i32, i32),
    unit: &'static str,
    options: &'static str,
}
fn slider(
    id: &'static str,
    title: &'static str,
    low: i32,
    high: i32,
    default: i32,
    unit: &'static str,
) -> Field {
    Field {
        id,
        title,
        range: (low, high, default),
        unit,
        options: "",
    }
}
fn pick(id: &'static str, title: &'static str, options: &'static str) -> Field {
    Field {
        id,
        title,
        options,
        unit: "",
        range: (0, options.split('|').count() as i32 - 1, 0),
    }
}
fn switch(id: &'static str, title: &'static str) -> Field {
    pick(id, title, "Off~Выкл|On~Вкл")
}
fn tr(text: &str, en: bool) -> &str {
    text.split_once('~')
        .map_or(text, |(a, b)| if en { a } else { b })
}
fn fields(page: usize) -> Vec<Field> {
    match page{
 0=>vec![pick("runtime","Runtime","WasmRuntime · AOT|NativeProcess · Sandbox|ExternalService|Declarative"),pick("sig","ML-DSA-87 + Ed25519","Valid~Верна|Revoked~Отозвана|Unknown~Неизвестна"),pick("grant","Capabilities","Telemetry|Telemetry + RGB|Outbound Denied"),slider("quota","CPU",1,100,10,"%"),slider("ram","RAM",16,512,64," MiB"),slider("ipc","IPC",1,1000,60,"/s"),switch("plugin","Plugin enabled~Плагин включён"),switch("quarantine","Quarantine~Карантин")],
 1=>vec![pick("trust","Trust Store","UCC test root|Community test key"),slider("epoch","Registry epoch",1,99,15,""),slider("floor","DurableTrustFloor",1,99,12,""),switch("revoke","Revocation~Отзыв ключа")],
 2=>vec![pick("transport","Basilisk V3 Pro · DeviceId 01","USB · 1532:00aa|2.4 GHz · 1532:00ab|Bluetooth · 78%"),pick("owner","hidraw","Direct Handle|openrazer-driver-dkms"),slider("sleep","Sleep~Сон",1,60,8," min"),pick("dpi","DPI","400|800|1600|3200|6400"),slider("dx","DPI X",100,30000,400,""),slider("dy","DPI Y",100,30000,400,""),slider("sniper","Sniper",100,3200,400,""),pick("hz","Polling rate~Опрос","125 Hz|250 Hz|500 Hz|1000 Hz|2000 Hz|4000 Hz|8000 Hz"),pick("lift","Lift-Off","1 mm|2 mm|3 mm"),pick("wheel","Wheel~Колесо","Free|Tactile|Smart"),pick("slot","Slot~Слот","1|2|3|4|5"),switch("sync","RGB Sync")],
 3=>vec![pick("layer","Layer~Слой","Base|Gaming|Work|Fn-Layer"),pick("gesture","Trigger~Событие","Tap|Hold|Release|Chord"),pick("app","Application~Приложение","*|Steam|Blender|Firefox"),pick("button","Button~Кнопка","Mouse 4|Mouse 5|Sniper|Ctrl + Mouse 4"),pick("bind","Action~Действие","F13|F14|Macro 1|DPI Shift|Escape"),pick("event","Macro event~Событие макроса","A ↓|A ↑|Mouse 1 ↓|Mouse 1 ↑|Delay~Задержка"),slider("delay","Delay~Задержка",0,2000,100," ms"),pick("repeat","Repeat~Повтор","1×|2×|5×|Hold"),switch("record","Record test events~Запись тестовых событий")],
 4=>vec![pick("screen","Display~Монитор","eDP-1|HDMI-1|DP-1"),switch("aspect","Preserve aspect~Сохранить пропорции"),pick("rotation","Rotation~Поворот","0°|90°|180°|270°"),slider("pressure","Pressure curve~Кривая нажима",1,100,50,"%"),slider("tilt","Tilt~Наклон",-90,90,15,"°"),switch("proximity","Proximity~Приближение"),pick("express","Express key~Экспресс-клавиша","Undo|Brush|Eraser|Pan")],
 5=>vec![pick("trigger","Trigger~Триггер","AC|USB-C PD|Battery~Батарея|Charge~Заряд|Lid~Крышка|HDMI|Steam|Fullscreen|CPU °C|Cooler~СВО|USB|Schedule~Расписание"),slider("threshold","Threshold~Порог",0,100,75,""),slider("input","Input~Сигнал",0,100,82,""),slider("dwell","Dwell",0,60,3," s"),slider("hyst","Hysteresis~Гистерезис",0,20,3,""),slider("cool","Cooldown",0,300,30," s"),pick("priority","Priority~Приоритет","P3|P4"),switch("override","Manual override~Ручное управление"),pick("action","M16 · Lease","Profile~Профиль|Fan curve~Кривая|Boost|RGB|M18|Hz|Notification~Уведомление"),pick("target","Target~Цель","Silent|Office|Balanced|Gaming|Turbo"),slider("ttl","TTL",1,3600,120," s")],
 6=>vec![pick("rule","Template~Шаблон","AC → Gaming|Battery → Silent|Steam → Turbo|CPU ≥ 85°C → Boost|USB-C PD → Office"),switch("cycle","Loop simulation~Проверка цикла")],
 7=>vec![pick("status","RAPL","Supported|Unsupported|LockedByFirmware|ConflictExternalDaemon · thermald"),switch("pid","Thermal PID"),slider("temp","T target",60,100,85," °C"),slider("window","Window~Окно",1,5,3," s"),slider("pl","PL1 profile",5,420,65," W"),switch("clamp","PL2 clamp"),slider("dead","Deadband",2,30,3," W"),switch("backoff","EC[0x00c1] · Backoff"),switch("feed","energy_uj · Feed-forward")],
 8=>vec![pick("cpu","Platform~Платформа","Intel|AMD"),slider("uv","CPU Voltage Offset",-100,0,0," mV"),slider("tau","Tau",1,128,56," s"),slider("amd","AMD OC",2000,5000,3500," MHz"),slider("amdvolt","AMD Voltage",750,1200,950," mV"),switch("ramoc","RAM OC"),switch("recovery","OverClockRecoveryFlag")],
 9=>vec![slider("minfreq","CPU Min · ×100 MHz",4,60,8,""),slider("maxfreq","CPU Max · ×100 MHz",4,60,54,""),switch("hwp","HWP"),slider("tcc","TCC",80,105,90," °C"),slider("gt","GPU Target",75,87,83," °C"),slider("core","Core Offset",-250,250,0," MHz"),slider("mem","VRAM Offset",-500,500,0," MHz"),pick("refresh","Display~Экран","60 Hz|120 Hz|165 Hz|240 Hz"),pick("lid","Lid~Крышка","Default|screen_off|ignore|suspend|hibernate|poweroff|lock"),switch("lidrgb","Blank RGB on close~Гасить RGB при закрытии")],
 10=>vec![pick("ec","Controller~Контроллер","RamFan 1.5 · 0–100%|Legacy EC · 20–100%"),pick("rom","ROM","Gaming|Office|Turbo"),slider("step","FanSwitchSpeed · ×100 ms",1,50,5,""),pick("ble","BLE","Scan~Поиск|Pair~Сопряжение|Connected~Подключено|Emergency~Аварийный режим"),slider("cr","R",0,255,74,""),slider("cg","G",0,255,225,""),slider("cb","B",0,255,186,"")],
 11=>vec![pick("mux","Display MUX","MSHybrid|Intel Dynamic DDS|dGPU-only|iGPU-only"),switch("swap","AMW0 · Runtime iGPU-only"),pick("proc","Process~Процесс","Blender · Compute · 2684 MiB|Steam · Graphics · 178 MiB|All~Все"),switch("output","HDMI · dGPU"),switch("kill","SIGTERM → 3 s → SIGKILL")],
 12=>vec![pick("charge","Charge limit~Предел заряда","80%|90%|100%|Custom~Вручную"),slider("low","Start~Начало",1,99,40,"%"),slider("high","Stop~Конец",2,100,80,"%"),pick("rate","Charging~Зарядка","Eco|Fast"),pick("lidac","AC · Lid~AC · Крышка","Default|suspend|ignore|hibernate|screen_off|poweroff|lock"),pick("lidbat","Battery · Lid~Батарея · Крышка","Default|suspend|ignore|hibernate|screen_off|poweroff|lock"),switch("usb","Wake on USB"),switch("lan","Wake on LAN"),switch("reac","AC Power Recovery"),switch("always","USB S4/S5")],
 13=>vec![switch("fn","Fn-Lock"),switch("win","Win-Key Lock"),switch("pad","Touchpad Lock"),switch("cam","Webcam Kill-Switch"),switch("mic","Mic Mute LED"),switch("od","LCD Overdrive"),switch("boot","Boot Logo"),switch("batlogo","Battery Logo"),switch("air","Airplane Mode"),switch("hidden","Start minimized~Запускать свёрнутым"),switch("offer","Suggest Hz on battery~Предлагать смену Гц"),pick("wmi","WMI","Fn+F1|Fn+F2|Fn+F3|Fn+F4|Fn+F5|Fn+F6|Fn+F7|Fn+F8|Fn+F9|Fn+F10|Fn+F11|Fn+F12|0x00B0|Fan Boost|KB RGB|Lightbar|Touchpad|Camera|Mic"),pick("remap","Remap~Назначение","Firmware|UCC|Profile|F13|F14|F15|F16|F17|F18|F19|F20|F21|F22|F23|F24")],
 14=>vec![pick("cal","WKDColor","Auto|LITEON|EVERGREEN|Off"),slider("fade","0x1A",0,120,15," s"),slider("walk","LED Walk",1,126,1,""),switch("welcome","Welcome"),switch("forward","Reactive Forwarding"),switch("night","Silent mode~Ночной режим"),pick("zone","048D:7001 · FW 31.05","Sync|Front · 0x22|Hinge · 0x21|Logo · 0x23|MBALogo|Legacy · Gen 1–3"),switch("powerlogo","Logo · AC"),switch("batpower","Logo · Battery")],
 15=>vec![switch("bb","Black-Box · 256 KiB"),slider("seek","Replay · Seek",0,120,40," s"),pick("scenario","WorldSnapshot","AC → Battery|D3cold|Thermal|BLE"),pick("migration","Schema~Схема","1.0 → 1.2|1.2 → 2.0|2.0 → 1.2"),switch("safe","Safe Mode"),switch("degraded","Degraded")],
 16=>vec![pick("tray","Tray~Трей","Normal|Performance|Silent|WC|Error"),pick("osd","OSD","Profile~Профиль|Fan Boost|Keyboard RGB|Fn-Lock|Mic Mute|Polkit|Access denied~Доступ запрещён"),slider("osdlevel","Level~Уровень",0,100,65,"%"),switch("official","main · Official release~main · Официальная сборка")],
 _=>vec![],
 }
}
const PAGES: [&str; 17] = [
    "M17 · Plugins~M17 · Плагины",
    "M17 · Trust Store",
    "M18 · Mouse~M18 · Мышь",
    "M18 · Binds & macros~M18 · Бинды и макросы",
    "M18 · PenSample",
    "M19 · Rules~M19 · Правила",
    "M19 · Templates & log~M19 · Шаблоны и журнал",
    "RAPL · Thermal PID",
    "BIOS · OemMagicVariable",
    "CPU · GPU · Display~CPU · GPU · Экран",
    "RamFan · BLE",
    "dGPU · MUX",
    "Power · Sleep~Питание · Сон",
    "WMI · EC",
    "RGB · LED Walk",
    "Doctor · Replay",
    "Tray · OSD~Трей · OSD",
];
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
            launch: t("Lab~Стенд").into(),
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
