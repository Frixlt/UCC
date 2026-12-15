// SPDX-License-Identifier: GPL-3.0-or-later
//! Client-side strings. A language belongs to a view, never to the process or IPC.
#![forbid(unsafe_code)]

use icu_locale_core::locale;
use icu_plurals::PluralRules;
pub use icu_plurals::{PluralCategory, PluralOperands};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    En,
    Ru,
}

impl Language {
    pub fn from_tag(tag: &str) -> Self {
        match tag.split(['-', '_', '.']).next() {
            Some(s) if s.eq_ignore_ascii_case("ru") => Self::Ru,
            _ => Self::En,
        }
    }

    /// ICU4X uses compiled CLDR data. Decimal strings retain visible zeros.
    pub fn cardinal(self, count: impl Into<PluralOperands>) -> PluralCategory {
        let locale = match self {
            Self::Ru => locale!("ru"),
            Self::En => locale!("en"),
        };
        PluralRules::try_new_cardinal(locale.into())
            .map(|r| r.category_for(count))
            .unwrap_or(PluralCategory::Other)
    }
}

// Both columns are required for every key. Callers never index a translated array.
macro_rules! catalog {
    ($($key:ident: $en:literal, $ru:literal;)+) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum Message { $($key,)+ }
        impl Language {
            pub const fn text(self, key: Message) -> &'static str {
                match (self, key) {
                    $((Self::En, Message::$key) => $en,
                      (Self::Ru, Message::$key) => $ru,)+
                }
            }
        }
        #[cfg(test)]
        const KEYS: &[Message] = &[$(Message::$key,)+];
    }
}

catalog! {
    General: "General", "Общие";
    Experimental: "Experimental", "Экспериментальные";
    Summary: "Summary", "Сводка";
    Center: "Dashboard", "Главная";
    ControlCenterTitle: "Control Center", "Центр управления";
    Start: "Home dashboard", "Главная страница";
    Search: "Search", "Поиск";
    SearchHint: "Setting, page or profile", "Настройка, раздел или профиль";
    Shortcut: "Search shortcut", "Сочетание для поиска";
    Press: "Press a shortcut", "Нажмите сочетание";
    ResetShortcut: "Reset to Ctrl+Space", "Сбросить на Ctrl+Space";
    Lang: "Interface language", "Язык интерфейса";
    FindLang: "Find a language", "Найти язык";
    LangNotFound: "No matching languages", "Язык не найден";
    Connected: "Connected", "Подключён";
    Refresh: "Refresh", "Обновить";
    Active: "Active profile", "Активный профиль";
    ActiveWord: "Active", "Активен";
    Monitor: "Monitoring", "Мониторинг";
    ShowIntegrated: "Show iGPU", "Показать iGPU";
    ShowDiscrete: "Show dGPU", "Показать dGPU";
    Office: "Office", "Офис";
    Gaming: "Gaming", "Игры";
    ProfileLimits: "Profile limits", "Лимиты профиля";
    ChargeStartShort: "Start", "Начало";
    ChargeStopShort: "Stop", "Предел";
    MaxClock: "Max clock", "Макс. частота";
    NoSensorData: "No sensor data", "Нет показаний";
    Interval: "Update interval", "Интервал";
    RefreshRate: "Refresh", "Обновление";
    Pause: "Pause", "Пауза";
    Resume: "Resume", "Продолжить";
    LiveState: "● Live", "● Live";
    PausedState: "Paused", "Пауза";
    Fast: "250 ms when focused", "250 мс в фокусе";
    History: "History", "История";
    Thermals: "Temperature · °C", "Температура · °C";
    SplitView: "Split", "Раздельно";
    UnifiedView: "Unified", "Единый";
    ThreadsView: "CPU threads", "Потоки CPU";
    ChooseMetrics: "Select a metric to show its history", "Выберите метрику для отображения истории";
    RelativeScale: "Share of each scale · %", "Доля от шкалы каждой метрики · %";
    NoThreadData: "Waiting for /proc/stat CPU load sample…", "Ожидание замера нагрузки CPU (/proc/stat)…";
    LoadWord: "Load", "Загрузка";
    CpuAverage: "CPU average", "Среднее CPU";
    AverageOnly: "Average only", "Только среднее";
    AverageWord: "Average", "Среднее";
    PeakWord: "Peak", "Пик";
    ThreadHint: "Click threads below to add or remove lines.", "Нажмите на потоки ниже, чтобы добавить или убрать линии.";
    CpuLoad: "CPU %", "Загрузка CPU %";
    SensorMax: "Max sensor", "Макс. по датчикам";
    MetricsTitle: "Metrics", "Метрики";
    LogicalCpus: "Logical CPUs", "Логические CPU";
    NoneSel: "None", "Снять";
    MinShort: "m", " мин";
    SecShort: "s", " с";
    Asleep: "Asleep", "Спит";
    Charging: "Charging", "Заряжается";
    Discharging: "Discharging", "Разряжается";
    FullCharge: "Full", "Заряжен";
    LimitWord: "Limit", "Лимит";
    EditDashboard: "Edit dashboard", "Настроить главную";
    Configure: "Configure", "Настроить";
    ChargeLimit: "Charge limit", "Лимит заряда";
    FanBoost: "Fan boost", "Ускорение вентиляторов";
    Lighting: "Lighting", "Подсветка";
    ProfileModule: "Profile", "Профиль";
    SensorsModule: "Sensors", "Датчики";
    ShowAllModules: "Show all modules", "Показать все модули";
    ProfilesTab: "Catalog", "Каталог";
    NewProfile: "New profile", "Новый профиль";
    SearchProfiles: "Search profiles", "Поиск профилей";
    AllProfiles: "All profiles", "Все профили";
    Builtin: "Built-in", "Встроенный";
    Custom: "Custom", "Пользовательский";
    BuiltinNote: "Choose + New profile to create an editable copy based on this preset.", "Для правок нажмите «+ Новый профиль» и выберите этот профиль за основу.";
    Pin: "Pin", "Закрепить";
    Unpin: "Unpin", "Открепить";
    Rename: "Rename", "Переименовать";
    Delete: "Delete", "Удалить";
    HideProfile: "Hide", "Скрыть";
    ConfirmHideProfile: "Hide built-in profile “{}”?", "Скрыть встроенный профиль «{}»?";
    ConfirmDeleteProfile: "Delete profile “{}”?", "Удалить профиль «{}»?";
    CancelRemoval: "Cancel", "Отмена";
    AddWord: "Add", "Добавить";
    AddPointTitle: "Add point", "Добавить точку";
    DeletePointTitle: "Delete point", "Удалить точку";
    Cores: "CPU cores", "Ядра CPU";
    PrivateL2: "P-cores · Private L2", "P-cores · Отдельный L2";
    SharedL2: "E-cores · Shared L2 per four cores", "E-cores · Общий L2 на четыре ядра";
    ClearAll: "Clear all", "Снять все";
    SelectAll: "Select all", "Выбрать все";
    ProfileName: "Profile name", "Имя профиля";
    CloneProfile: "Duplicate", "Создать копию";
    Use: "Activate", "Активировать";
    Save: "Save", "Сохранить";
    Discard: "Discard", "Сбросить";
    Pending: "Unsaved changes", "Есть изменения";
    Import: "Import", "Импорт";
    Export: "Export", "Экспорт";
    Path: "File path", "Путь к файлу";
    Screenshot: "Display brightness", "Яркость экрана";
    KeysLevel: "Keyboard brightness", "Яркость клавиатуры";
    SetKbOnActivate: "Change keyboard brightness", "Изменить яркость клавиатуры";
    BrightnessColon: "Brightness:", "Яркость:";
    ViewChanges: "View changes", "Посмотреть изменения";
    DiscardAll: "Discard all", "Сбросить всё";
    GoTo: "Open", "Перейти";
    BasedOn: "Based on", "На основе";
    CreateWord: "Create", "Создать";
    GpuTdpTitle: "GPU TDP (cTGP)", "TDP видеокарты (cTGP)";
    GpuBaseLabel: "Base", "Базовый";
    CustomChargeHint: "Custom percentage limits appear automatically when supported by the laptop EC/driver.", "Ручные проценты ограничения заряда появятся автоматически, если их поддерживает EC/драйвер ноутбука.";
    EditDashboardBtn: "Edit dashboard", "Редактировать главную";
    ResetDefault: "Reset defaults", "По умолчанию";
    DoneWord: "Done", "Готово";
    ModuleHero: "Active profile", "Активный профиль";
    PinnedWord: "Pinned profiles", "Закреплённые профили";
    DeviceBatteries: "M18 · Device batteries", "M18 · Заряд периферии";
    QuickRules: "M19 · Quick rules", "M19 · Быстрые правила";
    ModuleSensors: "CPU / dGPU / Battery sensors", "Датчики CPU / dGPU / Батарея";
    ModuleChartCooling: "Temperature chart & cooling", "График температур и охлаждение";
    RestoreBuiltins: "Restore built-in", "Вернуть встроенные";
    StatusOkShort: "OK", "В сети";
    StatusOffShort: "Off", "Нет";
    AutoWc: "Automatic water cooling", "Автоуправление СВО";
    ParamsTab: "Settings", "Параметры";
    PowerCpuTab: "CPU, PCIe & devices", "CPU, PCIe и устройства";
    LevelMode: "Mode", "Уровень";
    Manage: "Manage", "Управление";
    Toggle: "Toggle", "Переключить";
    All: "All", "Все";
    Group: "Group", "Группа";
    Empty: "No data", "Нет данных";
    NoResults: "No matches", "Ничего не найдено";
    Unsupported: "Unsupported", "Недоступно";
    Coming: "Coming in v2.0", "Ожидается в v2.0";
    ComingHint: "This version of uccd does not support this module.", "В этой версии uccd нет поддержки модуля.";
    Advertised: "Advertised · read only", "Заявлено · только чтение";
    Fans: "Fans", "Вентиляторы";
    Cooler: "Liquid cooling", "СВО";
    CoolerShort: "Water", "СВО";
    Pump: "Pump", "Помпа";
    Curves: "Cooling profiles", "Профили охлаждения";
    PresetNames: "Presets", "Профили";
    AssignedTo: "Assigned to profiles", "Назначено профилям";
    AssignedHint: "Choose this preset in a custom profile.", "Назначьте набор в параметрах пользовательского профиля.";
    Assigned: "Assigned", "Назначен";
    Temporary: "Apply temporarily", "Применить временно";
    TemporarySuffix: "temporary", "временно";
    Reset: "Revert", "Вернуть";
    Safety: "Thermal protection", "Защита от перегрева";
    AirRange: "Air fans · 0 or 25–100%", "Воздушные вентиляторы · 0 или 25–100%";
    AirRangeOrZero: "Air fans · 0 or {}–100%", "Воздушные вентиляторы · 0 или {}–100%";
    AirRangeMin: "Air fans · {}–100%", "Воздушные вентиляторы · {}–100%";
    AirRangeFull: "Air fans · 0–100%", "Воздушные вентиляторы · 0–100%";
    WaterRange: "Liquid fan · 0–100%", "Вентилятор СВО · 0–100%";
    WaterBle: "Water · BLE", "СВО · BLE";
    AutoByCurves: "Auto · curves", "Авто по кривым";
    ManualMode: "Manual", "Вручную";
    PumpCurveNote: "Drag a dot vertically to change the voltage or a step edge horizontally to change the threshold. Below the first threshold the pump is off.", "Тяните точку вверх или вниз для выбора напряжения, а вертикальную линию ступени влево или вправо для изменения порога. Ниже первого порога помпа выключена.";
    WaterFanCurve: "Water fan curve", "Кривая вентилятора СВО";
    EditCurve: "Edit curve", "Открыть редактор";
    PowerTab: "Battery & sleep", "Батарея и сон";
    DevicesTab: "Devices", "Устройства";
    DgpuTab: "dGPU", "dGPU";
    Processes: "Devices & dGPU", "Устройства и dGPU";
    Leases: "Who controls settings", "Кто управляет настройками";
    NoLeases: "No external or temporary leases active — the active profile owns all hardware settings.", "Активных сторонних или временных аренд нет — всеми настройками управляет активный профиль.";
    ChargeHighCap: "Max capacity", "Макс. ёмкость";
    ChargeBalanced: "Balanced", "Сбалансированный";
    ChargeStationary: "Stationary AC", "От сети";
    ChargeHighCapDesc: "Charges up to 100% for maximum runtime away from wall power.", "Заряжает до 100% для максимальной автономности вдали от розетки.";
    ChargeBalancedDesc: "Applies a moderate upper ceiling to reduce battery wear during mixed AC and mobile use.", "Умеренно снижает верхний предел заряда для меньшего износа при смешанной работе.";
    ChargeStationaryDesc: "Holds a conservative upper threshold to protect battery longevity when mostly plugged in.", "Удерживает щадящий верхний порог заряда при преимущественной работе от сети.";
    PriorityPerf: "Performance", "Производительность";
    PriorityCharge: "Fast charge", "Быстрая зарядка";
    PriorityPerfDesc: "Gives CPU/dGPU full power headroom first; battery charges from remaining adapter capacity.", "Приоритет максимальной мощности CPU/dGPU; батарея заряжается из остатка бюджета БП.";
    PriorityChargeDesc: "Allocates extra adapter headroom to recharge the battery faster while plugged in.", "Выделяет больше мощности адаптера для ускоренной зарядки батареи от сети.";
    MoreBelow: "below in table", "ниже в таблице";
    ColorWheelTitle: "Color wheel", "Цветовой круг";
    SaveColor: "Save swatch", "Сохранить цвет";
    SavedColors: "Saved", "Сохранённые";
    LightInUse: "Check profile links before deleting this preset", "Проверьте привязки подсветки в профилях перед удалением";
    LightingProfiles: "Lighting profiles", "Профили подсветки";
    FxPreview: "Local preview · Save a still frame to use it on the keyboard", "Предпросмотр · На клавиатуру можно перенести статичный кадр";
    FxBarPreview: "Local animation · The device supports static settings via uccd", "Анимация в окне · Через uccd можно задать постоянный цвет";
    FreezeFx: "Use frame", "Взять кадр";
    FxTap: "Click a key or type in this window", "Нажмите клавишу на схеме или на клавиатуре";
    FxPaint: "Fill selection", "Залить";
    FxPick: "Eyedropper", "Пипетка";
    FxTest: "Test notification", "Тест уведомления";
    FxCopy: "Save a copy", "Сохранить копию";
    FxPalette: "Palette", "Палитра";
    FxSingle: "One color", "Один цвет";
    FxSaved: "Saved profiles", "Сохранённые профили";
    FxBuilt: "Built-in presets", "Встроенные пресеты";
    BacklightPreview: "Preview", "Предпросмотр";
    UndoWord: "Undo", "Отменить";
    RedoWord: "Redo", "Повторить";
    CurveHintShort: "Drag knots · Click curve: +point · Right-click knot: delete · Wheel ±1% · Ctrl ±5% · Ctrl+Z/Y", "Тяните узлы · Клик по линии: +точка · ПКМ по узлу: удалить · Колесо ±1% · Ctrl ±5% · Ctrl+Z/Y";
    ActualWord: "Actual", "Актуально";
    TargetForecastWord: "Forecast", "Прогноз";
    TargetWord: "Target", "Цель";
    BatteryWear: "Wear", "Износ";
    BatteryCycles: "Cycles", "Циклы";
    BatteryCells: "Battery cells", "Ячейки батареи";
    BatteryTime: "Estimated time", "Оценка времени";
    BatteryAndCharge: "Battery and charging", "Батарея и зарядка";
    SleepAndWake: "Sleep and wake", "Сон и пробуждение";
    ActiveProfilePolicy: "Active profile policy", "Политика активного профиля";
    CpuPcieMatrix: "CPU / PCIe policy by power source", "Политика CPU / PCIe по источнику питания";
    PowerPolicyEnabled: "Device power policy control", "Управление политикой питания устройств";
    ChargingProfile: "Charging profile", "Профиль зарядки";
    ChargingPriority: "Charging priority", "Приоритет зарядки";
    ChargeFrom: "Start charging", "Начало зарядки";
    ChargeTo: "Stop charging", "Предел зарядки";
    Mode: "Power mode", "Режим питания";
    Scan: "Rescan", "Пересканировать";
    GpuLimits: "Power limits", "Лимиты мощности";
    GpuProfile: "Profile limits", "Лимиты профиля";
    GpuNow: "GPU draw", "Потребление";
    GpuActive: "Active", "Активна";
    GpuClock: "Core", "Ядро";
    GpuVoltage: "Voltage", "Напряжение";
    GpuDriver: "Driver limit", "Лимит драйвера";
    GpuCurrent: "Now", "Сейчас";
    GpuBudgetHint: "Dynamic Boost is a separate power budget. NVML reports the limit currently enforced by the driver.", "Dynamic Boost задаёт дополнительный бюджет. NVML показывает лимит, который драйвер применяет сейчас.";
    GpuSleepHint: "Telemetry is paused while the GPU sleeps.", "Опрос приостановлен, пока видеокарта спит.";
    DisplayMux: "Display MUX", "Display MUX";
    MuxRestart: "A cold restart is required to change the display mode. Save your work before restarting.", "Для смены режима экрана нужна холодная перезагрузка. Сохраните работу перед перезапуском.";
    NvidiaProcesses: "NVIDIA processes", "Процессы NVIDIA";
    Terminate: "Terminate", "Завершить";
    Copy: "Copy", "Скопировать";
    NoProcesses: "No active processes on NVIDIA dGPU", "Активных процессов на NVIDIA dGPU нет";
    DevicesList: "Power-managed devices", "Устройства с управлением питанием";
    Keyboard: "Keyboard", "Клавиатура";
    Bar: "Lightbar", "Световая панель";
    Logo: "Logo", "Логотип";
    Layout: "Layout", "Раскладка";
    DetectLayout: "Detect layout", "Определить раскладку";
    Brightness: "Brightness", "Яркость";
    ColorName: "Color", "Цвет";
    MixedValues: "Mixed", "Разные";
    Color: "Color · #RRGGBB", "Цвет · #RRGGBB";
    Backlight: "Backlight", "Подсветка";
    Effect: "Effect", "Эффект";
    Speed: "Speed", "Скорость";
    Selected: "Selected", "Выбрано";
    Clear: "Clear", "Очистить";
    About: "About UCC", "О UCC";
    AboutFull: "About UCC and licenses", "О UCC и лицензии";
    Health: "Diagnostics", "Диагностика";
    Messages: "Notifications", "Уведомления";
    NoEvents: "No new notifications", "Новых событий нет";
    NoEventsHint: "Temperature, connection and driver alerts will appear here.", "Здесь появятся предупреждения о температуре, подключении и состоянии драйвера.";
    Plugins: "Plugins", "Плагины";
    Input: "Input", "Ввод";
    Automation: "Automation", "Автоматизация";
    Apply: "Apply", "Применить";
    Back: "Back", "Назад";
    Invalid: "Check the values and limits", "Проверьте значения и ограничения";
    CurveEndpointProtected: "Curve endpoints cannot be deleted", "Крайние точки кривой удалить нельзя";
    Busy: "Request pending", "Запрос выполняется";
    Failed: "Request failed", "Ошибка запроса";
    Done: "Completed", "Готово";
    Protect: "Save or discard changes first", "Сначала сохраните или сбросьте изменения";
    Defaults: "Platform defaults", "От платформы";
    AutoProfile: "Auto switching", "Автоактивация";
    OnSourceChange: "On source change", "При смене источника";
    EditCurveWord: "Edit curves", "Редактировать кривые";
    CompareProfiles: "Compare", "Сравнить";
    CompareAssigned: "Compare assigned profiles", "Сравнение назначенных профилей";
    FollowPower: "Follow power", "По питанию";
    FollowAc: "Follow AC", "Как AC";
    DefaultOpt: "Default", "По умолчанию";
    Now: "Now", "Сейчас";
    Select: "Select", "Выбрать";
    Manual: "Manual", "Вручную";
    Source: "Power source", "Источник питания";
    CoolingPreset: "Cooling profile", "Профиль охлаждения";
    Screen: "Display", "Экран";
    Hotkey: "Hardware hotkey", "Аппаратная клавиша";
    HotkeysCard: "Hardware hotkeys (WMI)", "Аппаратные клавиши (WMI)";
    Details: "Details", "Подробности";
    Ranges: "Limits in watts", "Лимиты в ваттах";
    Choose: "Choose profile", "Выберите профиль";
    ProcessHint: "Process control is unavailable in this IPC version", "Управление процессами недоступно в этой версии IPC";
    Wake: "Wake by lid or internal keyboard only", "Пробуждение только крышкой или встроенной клавиатурой";
    Close: "Close", "Закрыть";
    Overview: "Overview", "Обзор";
    Profiles: "Profiles", "Профили";
    Cooling: "Cooling", "Охлаждение";
    Power: "Power & devices", "Питание";
    Devices: "Peripherals", "Периферия";
    Extensions: "Extensions", "Расширения";
    Settings: "UCC settings", "Настройки UCC";
    Diagnostics: "Diagnostics", "Диагностика";
    Offline: "Offline", "Нет связи";
    Appearance: "Appearance", "Внешний вид";
    InterfaceTitle: "Interface", "Интерфейс";
    OpacityDensity: "Opacity and card density", "Прозрачность и плотность карточек";
    SearchUcc: "Search UCC", "Поиск по UCC";
    LayoutTitle: "Layout", "Макет";
    Navigation: "Navigation style", "Стиль навигации";
    Full: "Full sidebar", "Полная панель";
    Rail: "Compact rail", "Компактный Rail";
    Theme: "Theme", "Тема";
    ThemeAuto: "Auto", "Системная";
    Dark: "Dark", "Тёмная";
    Light: "Light", "Светлая";
    HcDark: "HC Dark", "HC тёмная";
    HcLight: "HC Light", "HC светлая";
    RenderTitle: "Rendering", "Рендеринг";
    RenderCpu: "CPU", "CPU";
    RenderIgpu: "Prefer iGPU", "Предпочитать iGPU";
    RenderIgpuTip: "Uses integrated GPU without waking dGPU; falls back to CPU automatically if iGPU is unavailable.", "Использует встроенную графику (iGPU) без пробуждения dGPU; если iGPU недоступна — автоматически использует CPU.";
    RenderDgpu: "dGPU", "dGPU";
    RenderBatteryEco: "Prefer iGPU / CPU on battery", "На батарее предпочитать iGPU / CPU";
    RenderBatteryHint: "Avoids waking the discrete GPU for UI rendering while running on battery power.", "Не задействует дискретную видеокарту для отрисовки интерфейса при работе от батареи.";
    RenderRestartHint: "Active renderer: {0}. Changing renderer takes effect after restart.", "Активный рендерер: {0}. Смена рендерера вступит в силу после перезапуска.";
    RenderRestartNeeded: "UI restart required to apply renderer change", "Требуется перезапуск UI для смены рендерера";
    RenderRestartBanner: "Restart UI to switch renderer ({0} → {1})", "Требуется перезапуск UI для смены рендерера ({0} → {1})";
    RenderBatteryRestartBanner: "On battery with dGPU renderer — restart UI to switch to {0}", "Питание от батареи при рендерере dGPU — перезапустите UI для перехода на {0}";
    RestartUi: "Restart UI", "Перезапустить UI";
    Later: "Later", "Позже";
    PkgSearchHint: "Package or license", "Пакет или лицензия";
    SourceCode: "Source code", "Исходный код";
    Window: "Window opacity", "Непрозрачность окна";
    Sidebar: "Sidebar opacity", "Непрозрачность панели";
    LinkToWindow: "Link to window (−10%)", "Связать с окном (−10%)";
    CardDensity: "Card density", "Плотность карточек";
    SurfaceTint: "Surface tint", "Оттенок";
    TintNeutral: "Neutral", "Нейтральный";
    TintTheme: "Theme", "Тема";
    TintAccent: "Accent", "Акцент";
    BlurMode: "Compositor blur", "Размытие композитора";
    GlassTitle: "Window · sidebar · cards", "Окно · меню · карточки";
    Motion: "Animations", "Анимации";
    MotionOff: "Off", "Отключены";
    MotionEconomy: "Economy", "Экономичные";
    MotionFull: "Full", "Полные";
    MotionBatterySave: "Reduce motion on battery", "Экономить заряд на батарее";
    MotionBatteryHint: "Wave and heavy visual animations pause on battery unless disabled above.", "Движение нитей и фоновые эффекты останавливаются от батареи, если не отключить опцию.";
    Automatic: "Auto", "Авто";
    Auto: "Auto · off on battery", "Авто · выкл. от батареи";
    On: "On", "Вкл";
    Off: "Off", "Выкл";
    Opaque: "Opaque fallback", "Непрозрачный режим";
    ForceOpaque: "Force opaque", "Отключить прозрачность";
    Compositor: "System compositor", "Системный композитор";
    Battery: "Battery", "Батарея";
    Unknown: "Power unknown", "Питание неизвестно";
    Paused: "Motion off", "Анимации выкл.";
    Running: "Motion on", "Анимации вкл.";
    Sample: "Profile preview", "Пример профиля";
    Quiet: "Quiet", "Тихий";
    Turbo: "Turbo", "Турбо";
    HardwareDetails: "Hardware details", "Сведения об оборудовании";
    DaemonDriver: "Daemon & kernel driver", "Служба uccd и драйвер";
    DriverWord: "Driver", "Драйвер";
    StatusWord: "Status", "Состояние";
    AvailableWord: "Available", "Доступен";
    ModelWord: "Board / model", "Плата / модель";
    LifecycleWord: "Lifecycle", "Жизненный цикл";
    ContractWord: "Contract", "Контракт IPC";
    ServiceVersion: "uccd version", "Версия uccd";
    LicensesTab: "Licenses", "Лицензии";
    PackagesTab: "Packages", "Пакеты";
    CreditsTab: "Credits", "Авторы";
    PagesGroup: "Pages", "Разделы";
    SettingsGroup: "Settings", "Настройки";
    ResultsCount: "Results", "Найдено";
    UccControl: "Managed by UCC", "Управление UCC";
    NoWarranty: "This program comes with ABSOLUTELY NO WARRANTY under GNU GPL v3+.", "Программа поставляется без каких-либо гарантий (GNU GPL v3+).";
    AuthorTitle: "Author & Maintainer", "Автор и разработчик";
    AuthorDesc: "Full Rust rewrite, uwcc-rs kernel driver, power & device policies, calibrated per-key RGB, lightbar integration, and 1.3 β Slint UI.", "Полная переработка на Rust, драйвер ядра uwcc-rs, политики питания и устройств, калиброванный per-key RGB, световая панель и Slint UI 1.3 β.";
    ThanksTitle: "Open-source Acknowledgements & Upstream Foundations", "Благодарности и исходные open-source проекты";
    ThanksNote: "Independent upstream projects referenced or derived from under their respective open-source licenses (not affiliated with or maintaining this fork):", "Независимые проекты, чьи идеи и исходный код использовались как отправная точка по их лицензиям (не являются участниками или мейнтейнерами данного форка):";
    ThanksNoteMaster: "Upstream UCC-Revorked fork and Mechrevo hardware research", "Исходный форк UCC-Revorked и исследование оборудования Mechrevo";
    ThanksNanomatters: "Original Uniwill Control Center project", "Первоначальный проект Uniwill Control Center";
    ThanksTuxedo: "Reference IO interface and driver UAPI (GPL)", "Референсный IO-интерфейс и драйвер UAPI (GPL)";
}

#[cfg(test)]
mod tests {
    use super::*;
    use PluralCategory::*;

    #[test]
    fn catalogs_and_fallback() {
        for &key in KEYS {
            for lang in [Language::En, Language::Ru] {
                assert!(!lang.text(key).trim().is_empty());
            }
        }
        for tag in ["ru", "RU-ru", "ru_RU.UTF-8"] {
            assert_eq!(Language::from_tag(tag), Language::Ru);
        }
        for tag in ["en", "en-US", "unknown", "rust", ""] {
            assert_eq!(Language::from_tag(tag), Language::En);
        }
    }

    #[test]
    fn cldr_cardinals() -> Result<(), Box<dyn std::error::Error>> {
        for (n, expected) in [
            (0, Many),
            (1, One),
            (2, Few),
            (4, Few),
            (5, Many),
            (11, Many),
            (12, Many),
            (14, Many),
            (21, One),
            (22, Few),
            (101, One),
            (111, Many),
            (-23, Few),
        ] {
            assert_eq!(Language::Ru.cardinal(n), expected, "{n}");
            assert_eq!(Language::En.cardinal(n), if n == 1 { One } else { Other });
        }
        for n in ["1.0", "1.5", "2.00"] {
            for lang in [Language::Ru, Language::En] {
                assert_eq!(lang.cardinal(&n.parse::<fixed_decimal::Decimal>()?), Other);
            }
        }
        Ok(())
    }
}
