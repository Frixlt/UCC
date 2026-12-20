# UCC v1.3 — Тотальный план переработки: отказ от Legacy Qt6, Schema v2, авто-миграция `yay` и идеальная архитектура Slint GUI

> Актуально для ветки `phase4/v1.3.0` (база: `docs/UCC_FULL_FEATURE_MATRIX.md`, коммит `93c36d02`).  
> Спроектировано по результатам аудита 5 независимых направлений: доменная модель (`ucc-core`/`ucc-config`), cutover и миграция (`packaging`/`PKGBUILD`/`uccd`), программная архитектура `crates/ucc-ui`, информационная архитектура и UX Slint GUI, D-Bus/IPC v2 и фазовый план внедрения.

---

## Оглавление

1. [Чеклист тотального фикса и отказа от Legacy Qt6](#1-чеклист-тотального-фикса-и-отказа-от-legacy-qt6)
2. [Чистая доменная модель (`Schema v2` — единый SSOT)](#2-чистая-доменная-модель-schema-v2--единый-ssot)
3. [Механизм бесшовной авто-миграции при обновлении через `yay` / `pacman`](#3-механизм-бесшовной-авто-миграции-при-обновлении-через-yay--pacman)
4. [Идеальная программная архитектура `crates/ucc-ui` (Slint + Rust)](#4-идеальная-программная-архитектура-cratesucc-ui-slint--rust)
5. [Идеальная информационная архитектура и UX (7 хабов, ноль дублей)](#5-идеальная-информационная-архитектура-и-ux-7-хабов-ноль-дублей)
6. [Контракт D-Bus / IPC v2, подключение 12 `ec_features.rs` и `ucc-cli`](#6-контракт-d-bus--ipc-v2-подключение-12-ec_featuresrs-и-ucc-cli)
7. [Поэтапный план выполнения (`Phase 0 → Phase 6`)](#7-поэтапный-план-выполнения-phase-0--phase-6)

---

## 1. Чеклист тотального фикса и отказа от Legacy Qt6

### 1.1. Что удаляется полностью (Hard Cutover)

| Категория | Точные пути | Действие |
| :--- | :--- | :--- |
| Qt6 GUI | `ucc-gui/` (`CMakeLists.txt`, `src/`, `inc/`, `resources/`, `tests/`, `ucc-gui.desktop`) | Удалить целиком; заменить desktop-файлом и иконками `ucc-ui` |
| C++ D-Bus клиент | `libucc-dbus/` | Удалить целиком (`ucc-ui` использует Rust `ucc-dbus`) |
| C++ desktop helper | `ucc-desktop/` (C++ исходники и `CMakeLists.txt`) | Удалить C++; перенести `ucc-desktop-tray.desktop` в `packaging/xdg/autostart/` |
| CMake / Qt6 сборка | Корневой `CMakeLists.txt`, цели `cmake`/`check-gui-ldd` в `Makefile`, `scripts/check_gui_ldd.sh`, `qt6-*` и `cmake`/`ninja` в `PKGBUILD`, проверки `ucc-gui` в `scripts/build_arch_repo.sh` | Перевести сборку на чистый `cargo build --workspace` (включив `crates/ucc-ui` и `crates/ucc-i18n` в корневой `Cargo.toml` после синхронизации MSRV `1.95`) |
| Ссылки на `ucc-gui` | `crates/ucc-desktop/src/launcher.rs` (`FALLBACKS`, `UCC_GUI_BIN`), `crates/xtask/src/maintenance.rs:434,673` | Перевести на `/usr/bin/ucc-ui` и `UCC_UI_BIN` |
| Legacy DTO и сентинелы | `crates/ucc-core/src/dto.rs` (`LegacyProfileDto`, `use_*`, `-1`/`-2` сентинелы), `crates/ucc-config/src/legacy.rs` | Убрать из runtime-пути; оставить read-only v1-парсер **только** внутри одноразового конвертера `ucc-config::migrate_v1_to_v2` |
| Двойные временные оверрайды | `temp_profile_name` в `crates/uccd/src/backend/profile_tx.rs`, `temporary_fan_curves` и `temporary_saved_fan_profile_id` в `crates/uccd/src/backend/cooling.rs` | Заменить на единый типизированный `LeaseManager` |

### 1.2. Что чинится в архитектуре (конкретные баги из аудита)

1. **Удалить скрытую перезапись CPU (`overlay_cpu`)**: убрать `PowerDeviceController::overlay_cpu()` (`crates/ucc-hardware/src/devices/controller.rs:332–370`) и оба вызова в `crates/uccd/src/backend/cpu.rs:658,1477`. Запретить `powerDevices.cpu` и запись `/sys/devices/system/cpu/intel_pstate/no_turbo` в `devices[]`.
2. **Убрать перевёрнутый приоритет кривых и несовпадение длин (`5` / `16` / `17` точек)**: удалить `resolve_profile_with_fan_preset` (`crates/uccd/src/backend/cooling.rs:820–885`), сузить `FanPoint` (`crates/ucc-core/src/fan.rs`) до `0..=115 °C`, `1..=16` точек (1-в-1 под `RamFan 1.5`), перевести все дефолты в `defaults.rs` и `cooling.rs` на `<= 16` точек.
3. **Исправить баг ключей `stateMap` и сломанные дефолты**: заменить строковые ключи (`power_ac` vs `ac`) на единый `enum PowerSlot` во всех крейтах; исправить `create_default_settings()` (`crates/ucc-config/src/settings.rs:641–648`), где `power_bat` получал `High Performance`, а `power_type_c` — `Office`.
4. **Исправить баг привязки `fan_profile` (`name` вместо `id`)**: убрать запись `name` в `crates/ucc-ui/src/view/profiles.rs:144–156` и `actions/profiles.rs:420–433`, убрать нечёткий поиск `get_profile` по алиасам в `ucc-config/src/settings.rs` — ссылки строго по `ProfileId` / `FanPresetId`.
5. **Убрать нетипизированный JSON из `UccSettings` и IPC**: заменить `serde_json::Value` в `UccSettings` (`powerDevices`, `lightbar`, `customFanProfiles[].json`) и `crates/ucc-ui/src/ipc/protocol.rs` на строгие DTO.
6. **Убрать прямые чтения `/proc/stat` и `/sys` L2 из `crates/ucc-ui`**: перенести в `uccd` (`adaptive_telemetry.rs` и `system_info.rs`) и удалить `crates/ucc-ui/src/ipc/telemetry.rs`.
7. **Разбить `crates/ucc-ui/src/tests.rs` (2185 LOC)**: вынести в `crates/ucc-ui/tests/*.rs` (`<= 500 LOC` на файл), перевести `crates/ucc-ui/Cargo.toml` на D3cold-безопасный `default = []` (`renderer-software`).

---

## 2. Чистая доменная модель (`Schema v2` — единый SSOT)

### 2.1. Четыре базовых принципа модели
1. **CPU живёт только в `ProfileV2.cpu`**: `PL1/PL2/PL4`, `factory_turbo_0x1a`, `TCC` (Intel offset / AMD direct), `governor`, `epp`, `turbo_enabled`, `hwp_dynamic_boost`, `min/max_freq_khz`, `enabled_cores`. В `DevicePolicyV2` нет ни одного CPU-поля.
2. **Периферия PCI/USB — отдельный каталог `device_policies` + опциональный override в профиле**:
   - По умолчанию `DevicePolicyV2` маршрутизируется по `PowerSlot` (`power_routing.device_policy_map[slot]`), включая новый слот **`WaterCooler`**.
   - В `ProfileV2` есть `device_policy_override: Option<DevicePolicyId>` — не заставляет дублировать PCI/USB-таблицу в каждом профиле, но позволяет игровому/тихому профилю переопределить политику устройств.
3. **Вентиляторы — явный `FanBinding`, единый формат `1..=16` точек (`0..=115 °C`)**:
   - `FanBinding::Preset(FanPresetId) | FanBinding::Inline(FanCurvesV2)` — никаких скрытых слияний и перевёрнутых приоритетов.
   - При удалении `FanPresetV2`, на который ссылается профиль, — либо отказ с показом ссылающихся профилей, либо явный перевод ссылающегося профиля в `Inline` с копией кривых.
4. **Единый `LeaseV2` (`LeaseManager`)**: заменяет `temp_profile_name`, `temporary_fan_curves` и `temporary_saved_fan_profile_id`. Порядок резолва в `uccd`:
   `PowerSlot` → `ProfileV2 (state_map[slot])` → `DevicePolicyV2 (override ?? device_policy_map[slot])` → стек активных `LeaseV2` по возрастанию `LeasePriority` (`Automation 10 < AppRequest 20 < UserTemporary 30 < UiPreview 40 < ThermalSafety 100`).

### 2.2. Структура `ConfigV2` (`crates/ucc-core/src/schema_v2.rs`)

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerSlot { Ac, TypeC, Battery, WaterCooler }

pub struct ConfigV2 {
    pub schema_version: u32, // 2
    pub profiles: BTreeMap<ProfileId, ProfileV2>,
    pub fan_presets: BTreeMap<FanPresetId, FanPresetV2>,
    pub power_routing: PowerRoutingV2,           // state_map + device_policy_map + manual_slot_override
    pub device_policies: BTreeMap<DevicePolicyId, DevicePolicyV2>,
    pub charging: ChargingConfigV2,              // thresholds + profile + TypeCPowerPriority + StorageDrain default
    pub hardware: HardwareConfigV2,              // ac_auto_boot, touchpad, fn/win_lock, usb_sleep, lightbar_power_limit, lightbar_battery, ec_handshake, reapply_volatile
    pub hotkeys: HotkeyConfigV2,                 // BTreeMap<HotkeyId, HotkeyAction>
    pub ui: UiPreferencesV2,                     // start_minimized, refresh_rate_notifications
}
```

Ключевые типы без legacy-мусора (`use_*` и `-1` полностью заменены на `Option<T>`):
- `ProfileV2`: `id`, `name`, `description: Option<String>`, `builtin`, `cpu: CpuPolicyV2`, `gpu: GpuPolicyV2`, `fan: FanBinding`, `display: DisplayPolicyV2`, `lid: LidPolicyV2`, `keyboard: ProfileKeyboardV2`, `webcam_enabled: Option<bool>`, `device_policy_override: Option<DevicePolicyId>`.
- `CpuPolicyV2`: `factory_turbo_0x1a: bool`, `power_limits_w: Option<CpuPowerLimitsW>`, `governor`, `epp`, `turbo_enabled`, `hwp_dynamic_boost`, `min_freq_khz`, `max_freq_khz`, `enabled_cores: Option<BTreeSet<u16>>`, `tcc: Option<TccTargetV2>` (`IntelOffsetC(0..=40)` | `AmdDirectC(80..=120)`).
- `FanCurvesV2`: `sync_cpu_gpu`, `cpu: FanCurve16`, `gpu: FanCurve16`, `wc_fan: Option<FanCurve16>`, `wc_pump: Option<PumpCurve16>` (`SafePumpVolt`: `V11 | V8 | V7 | Off` — `V12` невозможен на уровне типов), `wc_auto_control`, `manual_speed_pct: Option<u8>`, `fan_switch_speed: Option<FanSwitchSpeedV2>` (`0x0787`).

---

## 3. Механизм бесшовной авто-миграции при обновлении через `yay` / `pacman`

### 3.1. Как работает цепочка при `yay -Syu` (v1.2 → v1.3)

1. **`PKGBUILD`**: сохраняет `epoch=1`, `provides`/`conflicts`/`replaces` (включая `ucc-gui` при необходимости), удаляет все `qt6-*`, `cmake`, `ninja`, добавляет зависимости Slint (`libxkbcommon`, `wayland`, `fontconfig`), устанавливает `/usr/bin/ucc-ui`, `ucc-ui.desktop` и системные юниты.
2. **`ucc.install` (`pre_upgrade` / `post_upgrade`)**: сохраняет существующую защиту `/etc/ucc/settings` и `*.pacsave` (`ucc_preserve_settings` / `ucc_restore_settings`), **не** правит JSON на bash; после `systemctl daemon-reload` запускает `ucc-cli migrate --auto --dry-run-on-error` (или откладывает на `ExecStartPre` при перезапуске `uccd`).
3. **`uccd/uccd.service`**: перед `ExecStart=/usr/bin/uccd --start` добавляется:
   ```ini
   ExecStartPre=/usr/bin/ucc-cli migrate --auto --quiet
   ```
   Выполняется от `root` в существующем `ReadWritePaths=/etc/ucc /var/lib/ucc` (без ослабления `ProtectSystem=strict` и `ProtectHome=yes`). Если `schema_version == 2`, мгновенно выходит с кодом `0` (идемпотентный no-op).
4. **Первый запуск `ucc-ui` (пользовательский `~/.config`)**: при `Preferences::load()`, если `~/.config/ucc-ui/appearance.json` отсутствует, а `~/.config/uniwill/ucc-gui.conf` существует — автоматически вызывает расширенный `Preferences::import_qt()` (переносит язык, тему, анимации, геометрию/плотность/интервал опроса), атомарно сохраняет `appearance.json` (`.tmp` + `rename`) и **не удаляет** `ucc-gui.conf` (остаётся read-only бэкапом).

### 3.2. Строгие правила конвертации `v1.2 → v2.0` (`ucc-cli migrate --auto`)

1. **Атомарный бэкап**: перед любыми изменениями копирует `/etc/ucc/settings` с `O_NOFOLLOW` (`0600`) в `/etc/ucc/settings.v1.backup-<UTC>.json` + `fsync` файла и каталога `/etc/ucc`. Опирается на `MigrationGuardState` (`crates/ucc-config/src/migration.rs`) — не стартует при незавершённой аппаратной транзакции.
2. **`stateMap` и баг `power_bat`**: нормализует все ключи (`power_ac`/`ac` → `ac`, `power_type_c`/`type_c` → `type_c`, `power_bat`/`bat` → `battery`, `power_wc`/`wc` → `water_cooler`). Исправляет баг `power_bat → High Performance` на `Quiet [Built-in]` **только если** весь `stateMap` полностью совпадает с нетронутым v1.2-дефолтом; любые ручные назначения пользователя сохраняются без изменений.
3. **Разрешение пересечения `powerDevices.cpu` ↔ `UccProfile.cpu`**: приоритет у явно заданных полей `UccProfile.cpu`; уникальные поля `powerDevices.cpu` (например `aspm`) переносятся в `DevicePolicyV2`. Каждое разрешённое пересечение построчно фиксируется в `/var/lib/ucc/migration-1.3.log` (`0600`).
4. **Даунсемплинг кривых `> 16` точек → `RamFan 1.5` (`16` точек)**: первая `[0]` и последняя `[last]` (аварийный 100%) точки фиксируются точно, 14 промежуточных передискретизируются с сохранением строгой монотонности `temp_c` и неубывания `duty_pct`; исходная 17-точечная кривая логируется в `migration-1.3.log`.
5. **Нормализация `fan_profile` (`name` → `id`)**: заменяет отображаемые имена на канонические `FanPresetId`. При коллизии двух одинаковых имён — fail-closed (ошибка и откат, никаких угадываний).
6. **Атомарный откат (`sudo ucc-cli migrate --rollback`)**: при любом сбое валидации v2 временный файл удаляется, а рабочий `/etc/ucc/settings` не трогается. Команда `--rollback` проверяет валидность бэкапа и `revocation_floor.json`, сохраняет текущий v2 в `settings.v2.pre-rollback-<ts>.json`, атомарно восстанавливает v1-бэкап через `.tmp` + `fsync` + `rename` и пишет событие в `migration-1.3.log`.

---

## 4. Идеальная программная архитектура `crates/ucc-ui` (Slint + Rust)

### 4.1. Однонаправленный поток данных (`UDF`)
- **Slint UI (`ui/*.slint`)** — чисто декларативный слой (ноль бизнес-логики и парсинга строк); каждое действие испускает типизированный `Intent`.
- **`AppStore` (`src/store/`)** — единственный источник истины на UI-потоке:
  - `reduce(&mut self, intent) -> Vec<IpcCommand>`;
  - **единый стек `Undo/Redo`** (`src/store/undo.rs`) для черновиков профилей, кривых и RGB;
  - **optimistic updates + детерминированный rollback** (`src/store/optimistic.rs`) по `correlation_id` при `IpcError` (устраняет текущий `sync_channel(1)` и `Message::Busy`).
- **`IpcActor` (`src/ipc/`)** — выделенный `tokio`-поток, принимающий очередь команд и подписку `EventStream { event_seq, payload }`. При пропуске `event_seq` автоматически запрашивает повторный `GetStateSnapshot`. Ноль обращений к `/proc` и `/sys` в `ipc/linux.rs` (полная симметрия с `ipc/windows.rs`).
- **`ViewProjector` (`src/view/`)** — чистая функция `project(&AppStore, &Locale) -> UiDelta`, обновляющая свойства Slint только по `dirty_slices`.

### 4.2. Целевое дерево модулей (каждый `.rs` и `.slint` строго `<= 500 LOC`)
- `src/lib.rs` (`#![deny(unsafe_code)]` из-за макроса Slint `ItemTreeVTable_static!`), `src/main.rs` (`#![forbid(unsafe_code)]`), `src/dwm.rs` (локальный `#[allow(unsafe_code)]` только под Win32).
- `src/app/{mod,events,renderer,tray_bridge}.rs` — `default = []` (`renderer-software`, D3cold-safe), `gpu-femtovg` как опциональный feature с iGPU-only guard.
- `src/store/{mod,intent,undo,optimistic,domain,telemetry,settings}.rs`.
- `src/ipc/{mod,dto,stream,linux,windows}.rs` (без `telemetry.rs` и без `serde_json::Value`).
- `src/view/{mod,registry,overview,profiles,cooling,power,dgpu,peripherals,settings,utility,charts,lab}.rs` (убрать inline `"EN~RU"` из `lab_schema.rs`, перевести на `ucc-i18n` и `ucc-contracts`).
- `tests/{navigation,profiles_state_map,cooling_curves,telemetry_stream,optimistic_rollback,i18n_layout}.rs` (заменяет монолитный `src/tests.rs` 2185 LOC).
- `crates/ucc-i18n`: разбить `lib.rs` (486 LOC) на модули доменов `catalog/{common,profiles,cooling,power,peripherals,settings,tray,agent}.rs` и подключить единый `ucc-i18n` в `ucc-ui`, `ucc-desktop-tray` и `ucc-session-agent`.
- Патч `third_party/softbuffer` (`Argb8888` для Wayland `wl_shm`) сохраняется до upstream-релиза `softbuffer`.

---

## 5. Идеальная информационная архитектура и UX (7 хабов, ноль дублей)

Вместо 10 разрозненных хабов — **7 чистых верхнеуровневых хабов**; уведомления (`Messages`) и поиск (`Ctrl+Space` / `Ctrl+K`) выносятся в глобальные оверлеи шапки, а статус СЖО — в компактный чип футера сайдбара.

| # | Хаб | Вкладки | Единственный канонический дом для настроек (без пересечений) |
| :--- | :--- | :--- | :--- |
| 1 | **Обзор** | `Сводка` · `Монитор` | Активный профиль, 3 пина, плитки CPU/GPU/Bat, RPM/duty, `Fan Boost`; графики 250/500 мс, crosshair, sticky marks, zoom |
| 2 | **Профили** | `Каталог и редактор` · `Автопереключение` · `Импорт / Экспорт` | Master-detail редактор с 5 секциями: **CPU** (`PL1/2/4`, `Factory Turbo 0x1A`, Intel/AMD `TCC`, `Governor`, `EPP`, `Turbo`, `Min/Max freq`, `HWP`, `Cores`), **GPU/экран/крышка** (`cTGP`, `Dynamic Boost`, яркость, `Hz`, `Lid close` + гашение RGB/СВО), **Охлаждение** (`FanPresetId`, `auto_control_wc`), **Клавиатура/камера** (`KeyboardPresetId`, яркость, `Webcam`), **Политика устройств** (опциональный override). В `Автопереключении` — 4 карточки `AC / Type-C / Battery / Water Cooler` + сводная таблица сравнения |
| 3 | **Охлаждение** | `Пресеты и кривые` · `СЖО (LCT22002)` | Превью-плитки пресетов, сравнение 2 кривых, холст **`RamFan 1.5` (16 точек, `0..115 °C`)** с визуальными зонами безопасности (`80 °C → ≥80%`, `90 °C → 100%`), `Split/Unified`, **`Fan Switch Speed` (`0x0787`)**, `Undo/Redo (40)`, dead-man индикатор; вкладка СЖО (BLE, помпа `0/7/8/11 V`, вентилятор, RGB 4 режима) |
| 4 | **Питание и GPU** | `Батарея и питание` · `Устройства PCI/USB` · `dGPU и MUX` | **Ноль CPU-строк!** Ручной режим питания, БП/USB-C PD/EPR, **4S ячейки (`мВ`/`Δ мВ`)**, пороги и профили зарядки, **`Storage Drain` (`0x07F4..=0x07F6`)**, **`Type-C Power Priority` (`0x07CC`)**, **`AC Auto Boot` (`0x0726`)**. Таблица PCI/USB/Wi-Fi/Service с живой BDF/USB-миграцией, **`Show advanced PCIe`** и **`Last application`**. `dGPU` (D3cold/процессы до 512) + `Display MUX` |
| 5 | **Периферия** | `Клавиатура` · `Корпус и логотип` · `Переключатели и хоткеи` · `Ввод M18 [v2.0]` | 101-клавишная клавиатура `MECHREVO YAOSHI`, цветовой круг, эффекты; Lightbar AC/USB-C + **`Lightbar Battery` (`0x07E2..=0x07E5`)** + **`Lightbar Power Limit (10–100%)`** + Lid Logo; переключатели **`Webcam`**, **`Touchpad EC` (`0x0767 BIT(1)`)**, `Fn Lock`, `Win Lock`, `USB Sleep Charging`; 2-колоночная таблица **7 WMI-хоткеев** с локализованными подписями RU/EN |
| 6 | **Расширения** | `Правила M19` · `Плагины M17` | `[v2.0 Capability-Gated]` |
| 7 | **Система** *(футер)* | `Настройки UI` · `Диагностика и EC` · `Аренды M16` · `О UCC` | Язык, темы, прозрачность/blur/tint, рендер, motion, **`startMinimized`**, **`refreshRateNotifications`**; железо/EC/ROMID, `has_discrete_gpu_ec`, **расширенная RO-телеметрия EC** (VRM A, SSD °C, GPU D-state, Tau, заводские пресеты), статус **`EC Handshake`** и **auto-restore после resume**; активные `LeaseV2` (`ReleaseLease`); лицензии |

---

## 6. Контракт D-Bus / IPC v2, подключение 12 `ec_features.rs` и `ucc-cli`

### 6.1. Новые типизированные методы (`com.uniwill.uccd`)
- **`GetStateSnapshot()`** (`Read`): возвращает единый `StateSnapshotV2Dto` (`schema_version`, `active_profile`, `effective_power_slot`, `state_map`, `fan_presets`, `leases`, `ec_features`, `ec_telemetry`, `cpu_topology` с `l2_id`, `cpu_load` из `/proc/stat`, `capabilities`).
- **`ApplyConfigV2(patch_json)`** (`Control` → эскалация `ManageHardware` для привилегированных полей): транзакционное применение с `expected_revision`.
- **`SetProfileWithKeyboard(profile_id, kb_json)`** (`Control`): атомарная смена профиля и подсветки под одним `hw_reconcile_lock`.
- **10 публичных эндпоинтов из `ec_features.rs`**: `GetHasDiscreteGpuEc`, `Get/SetAcAutoBoot`, `Get/SetTypeCPowerPriority`, `Get/SetFanSwitchSpeed`, `Get/SetLightbarBatteryState/Power/Rgb`, `Get/SetTouchpadEnabled`, `GetStorageDrainState` / `StartStorageDrain` / `StopStorageDrain`, `SetTurboMode0x1A`, `Get/SetTccTargetTempAmd`, `GetExtendedEcTelemetryJSON`.
- **2 внутренних хука `ec_features.rs` в `uccd`** (без публичного D-Bus):
  - `activate_ec_handshake(true)` — при старте `uccd` до запуска `uccd-worker-fan` (fail-soft на неподдерживаемых шасси).
  - `reapply_volatile_ec_state(profile, end_pct, type_c_prio)` — в `on_system_resume_epoch_inner`, `recover_from_failed_resume` (`backend.rs:4766+`) и `handle_wmi_system_event("dc_adapter_changed")` (`backend.rs:2038+`, WMI `0x00AB`).
- **Перенос `/proc/stat` и L2 в `uccd`**: семплер `/proc/stat` → `crates/uccd/src/backend/adaptive_telemetry.rs`; `read_cpu_l2_ids` → `crates/uccd/src/backend/system_info.rs`.
- **Legacy-шина `de.uniwill.uccd`**: в v1.3 сохраняется как тонкий deprecated alias только для старых v1-методов (`legacy ⊆ primary` + rate-limited `tracing::warn!`), новые v2-методы публикуются **только** на `com.uniwill.uccd`; полное удаление `de.uniwill.uccd` — в v2.0.

### 6.2. Новые команды `ucc-cli`
- `ucc-cli migrate [--auto | --rollback | --dry-run | --quiet]`
- `ucc-cli ec <status|telemetry|ac-auto-boot|type-c-priority|fan-switch-speed|touchpad|storage-drain|turbo-0x1a|amd-tcc>`
- `ucc-cli mux <status|set>`
- `ucc-cli lightbar <power-limit|battery>`
- `ucc-cli leases`, `ucc-cli diagnostics`, а также `statemap set-batch`, `gpu set-offset`, `keyboard save/delete`, `cooler auto-control` / `turn-off`.

---

## 7. Поэтапный план выполнения (`Phase 0 → Phase 6`)

| Фаза | Содержание | Основные крейты / файлы | Обязательные гейты проверки |
| :--- | :--- | :--- | :--- |
| **Phase 0** *(Заморозка контрактов)* | Утвердить `ConfigV2`, `PowerSlot`, `FanBinding`, `StateSnapshotV2Dto`, `ConfigPatchV2Dto`, матрицу Polkit; исправить комментарий «135 → 137+ методов» | `ucc-core/src/schema_v2.rs`, `ucc-core/src/dto.rs`, `ucc-dbus/src/{lib,backend,interface}.rs` | `arch-check`, `test-hygiene`, snapshot-тесты DTO |
| **Phase 1** *(Schema v2 + авто-миграция `yay`)* | Реализовать `ConfigV2` + `migrate_v1_to_v2` (бэкап, `stateMap`, `powerDevices.cpu` дедупликация, 17→16 pt даунсемплинг, `fan_profile` `name→id`, `--rollback`); добавить `ExecStartPre` в `uccd.service` и хук в `ucc.install` | `ucc-core`, `ucc-config`, `ucc-cli/src/commands/lifecycle.rs`, `uccd/uccd.service`, `ucc.install` | Migration roundtrip тесты (`v1.0/v1.2 → v2 → rollback` на фикстурах), DAL-A `validate()`, `arch-check` |
| **Phase 2** *(D-Bus v2 + `ec_features` + `uccd`)* | *Трек A*: пробросить 12 `ec_features.rs` + подключить `activate_ec_handshake` (старт) и `reapply_volatile_ec_state` (resume + `0x00AB`). *Трек B*: `GetStateSnapshot`, `ApplyConfigV2`, `SetProfileWithKeyboard`, перенос `/proc/stat` и L2 в `uccd`, удаление `overlay_cpu` и замена `temp_profile_name`/`temporary_fan_curves` на `LeaseManager` | `ucc-hardware`, `ucc-dbus`, `uccd/src/{main,backend}.rs`, `uccd/src/backend/*` | `dbus_security_limits`, `dbus_auth_and_payloads`, `a2_lifecycle_regressions` (resume + `0x00AB`), `arch-check`, `test-hygiene` |
| **Phase 3** *(Паритет `ucc-cli`)* | Добавить `migrate`, `ec`, `mux`, `lightbar power-limit/battery`, `leases`, `diagnostics` и недостающие подкоманды; перевести `client.rs` на `com.uniwill.uccd` и `GetStateSnapshot` | `ucc-cli/src/{cli,client}.rs`, `ucc-cli/src/commands/*` | Интеграционные тесты CLI на mock D-Bus, `completions`/`man`, `arch-check` |
| **Phase 4** *(Идеальный Slint GUI)* | *Трек A*: `AppStore` + `Undo/Redo` + `optimistic/rollback` + `IpcActor` на `GetStateSnapshot`/`EventStream`, удалить `/proc` и `/sys` из `ucc-ui`, разбить `tests.rs` (2185 LOC) и `ucc-i18n/lib.rs`, подключить `ucc-i18n` к tray/agent, авто-импорт `ucc-gui.conf`. *Трек B*: пересборка на 7 хабов, закрытие всех пробелов Qt6 (`TCC`, `Min/Max freq`, `HWP`, `Webcam`, `Lightbar Power Limit`, `Refresh Rate`, `Lid Close`, `Show advanced PCIe`, `Last application`, хоткеи) + UI для новых `ec_features.rs` | `crates/ucc-ui/`, `crates/ucc-i18n/`, `crates/ucc-desktop/`, `crates/ucc-session-agent/` | Slint headless тесты (`1200×780` & `860×600`, RU/EN), 0 `>500 LOC` файлов, 0 `"/proc/"`/`"/sys/"` в `ucc-ui`, 0 D3cold wakeups, `arch-check` |
| **Phase 5** *(Hard Cutover — удаление Qt6)* | Удалить `ucc-gui/`, `libucc-dbus/`, C++ `ucc-desktop/`, `CMakeLists.txt`, Qt6-зависимости из `PKGBUILD` и CI; включить `ucc-ui` и `ucc-i18n` в корневой `Cargo.toml`; переключить launcher в `ucc-desktop` на `/usr/bin/ucc-ui` | `ucc-gui/`, `libucc-dbus/`, `PKGBUILD`, `Cargo.toml`, `Makefile`, `scripts/build_arch_repo.sh`, `crates/ucc-desktop/src/launcher.rs` | Полная сборка workspace без Qt6 в системе; e2e-тест обновления «пакет v1.2 (Qt6 + settings v1) → пакет v1.3 (Slint + авто-миграция v2)» |
| **Phase 6** *(Стабилизация и v2.0)* | Stage 4.5 (branch coverage, `cargo-mutants` на `ec_features`/`profile_tx`, Kani/Loom), 7-дневный canary на `X6AR55xY`, подготовка удаления deprecated `de.uniwill.uccd` в v2.0 | `crates/xtask/`, `verification/`, `crates/ucc-dbus/` | `rc-gate`, `arch-check`, `test-hygiene`, HIL/canary sign-off (resume, `0x00AB`, D3cold) |
