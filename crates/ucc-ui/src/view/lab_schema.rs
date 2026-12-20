// SPDX-License-Identifier: GPL-3.0-or-later
pub(super) struct Field {
    pub(super) id: &'static str,
    pub(super) title: &'static str,
    pub(super) range: (i32, i32, i32),
    pub(super) unit: &'static str,
    pub(super) options: &'static str,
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
pub(super) fn tr(text: &str, en: bool) -> &str {
    text.split_once('~')
        .map_or(text, |(a, b)| if en { a } else { b })
}
pub(super) fn fields(page: usize) -> Vec<Field> {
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
pub(super) const PAGES: [&str; 17] = [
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
