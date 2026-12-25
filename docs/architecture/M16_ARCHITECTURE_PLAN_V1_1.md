# M16 — Architecture Hardening & Extensibility Foundation (`UCC-Revorked v1.1.0`)

> **Статус документа (`A01-02`):** **Historical / Superseded where conflicting.** Первоначальная спецификация M16 (`v1.1.0`) сохранена для исторического контекста и детализации декомпозиции `uccd`. Нормативными источниками истины для `v1.1 → v2.0` являются [`REQUIREMENTS_TRACEABILITY.toml`](./REQUIREMENTS_TRACEABILITY.toml), [`ARCHITECTURE_CONTRACTS.md`](./ARCHITECTURE_CONTRACTS.md), [`FINAL_ROADMAP.md`](./FINAL_ROADMAP.md), [`TARGET_ARCHITECTURE.md`](./TARGET_ARCHITECTURE.md) и [`UCC_V1_1_TO_V2_0_MASTER_PLAN.md`](./UCC_V1_1_TO_V2_0_MASTER_PLAN.md).


**Базовый срез репозитория:** `rust/migration` @ `07ef0c6` (10 крейтов, 6 принятых ADR, Linux Rust CI & Windows CI GREEN; включает доработки Агента 1 по `ucc-hardware`: `nix`/`libc` в Unix deps, опциональный `zbus`).  
**Статус документа:** Финальная прагматичная спецификация `v1.1.0` (утверждена после `AR1–AR10`, `FR1–FR10`, согласования всех 4 агентов и повторного независимого аудита). Приоритет — надёжность управления физическим оборудованием без избыточных абстракций. Рабочий код `v1.0.0` не изменяется до стабилизации релиза; будущие плагины, периферия, бинды и автоматизация в M16 **не реализуются**.  
**Продолжение серии ADR:** `ADR-07` — `ADR-13` (существующие `ADR-01` — `ADR-06` расположены в `docs/rust/execution/decisions/`).

---

## 0. Диагностика фактического состояния `v1.0.0` (`rust/migration` @ `90c8344`)

После стабилизации `v1.0.0` демон `uccd` функционально надёжен, но архитектурно упёрся в потолок сопровождаемости:

| Метрика / компонент | Фактическое значение (`90c8344`) | Инженерная проблема |
| --- | --- | --- |
| Общий объём `crates/uccd/src/` | **15 327 LOC** (16 файлов) | Логика координации, железа, политики и IPC смешана в одном крейте |
| `crates/uccd/src/backend.rs` | **1 556 LOC**, **88 полей** в `LiveUccdBackend` | Классический God Object: **39 `Mutex`**, **8 `RwLock`**, **31 `Atomic*`**, 3 `Condvar`-пары |
| `crates/uccd/src/backend/profile_tx.rs` | **2 564 LOC** | Императивный 3-фазный транзакционный код с 6 ручными `*_write_seq` и 4 `in_flight_*_baselines` |
| `crates/uccd/src/backend/display_gpu.rs` (историч.; разделён на `display_mux.rs` и `nvml_cache.rs`) | **2 296 LOC** | Смешение NVML, cTGP, зарядки батареи, PRIME, backlight, webcam, PCI sysfs и кэша SystemInfo |
| `crates/uccd/src/backend/cooling.rs` | **1 641 LOC** | `FanController` + BLE GATT СЖО + валидация кастомных профилей в одном файле |
| `crates/uccd/src/backend/dbus_impl.rs` | **1 437 LOC** | 161 D-Bus/IPC методов и 7 сигналов (130 на базовом срезе `90c8344`; 137 в `v1.2.1-clean`; 161/7 в `v1.3.0` с v2 EC и dGPU tuning методами, переведено на `UccdFacade`) |
| `crates/uccd/src/orchestrator.rs` | **1 424 LOC** | Управление 8 OS-воркерами, WMI-поллером `0x00B0` и shutdown handoff через прямой доступ к бэкенду |

### Конкретные дефекты, проявленные на Фазе 2 ревью `v1.0.0` как следствие God Object

Каждое архитектурное решение M16 ниже привязано к реальному классу багов, вскрытому на аудите `v1.0.0`:

1. **Гонки между несвязанными мьютексами и атомиками:** `on_system_suspend()` вызывал `platform.set_fans_auto()` мимо `fan_controller` без блокировки `tick_fans_once()`, из-за чего `uccd-worker-fan` перезаписывал EC обратно в ручной режим перед S3/S0ix.
2. **Неявное состояние транзакций и `temp_profile_name`:** 200ms `reconcile_power_state` читал `temp_profile_name` вне `hw_reconcile_lock` и преждевременно обнулял его до Phase 3; откат `cTGP` зависел от порядка выставления флага `undo.wrote_ctgp` относительно `shutting_down`.
3. **Разрыв синхронизации EC и `settings.json`:** `SetModeButtonAction` изменял `0x0741 BIT(0)` и персистил настройки без единого арбитража, допуская расхождение при параллельных вызовах.
4. **Синхронные EC-чтения из D-Bus геттеров:** `GetCpuPowerValuesJSON`, `GetDGpuInfoValuesJSON`, `GetSystemInfoJSON` дёргают `platform.read_tdp`/`read_tcc_offset`/`read_ctgp_watts`/`read_pmsc_mode` напрямую при каждом опросе GUI вместо чтения единого `ObservedState` снапшота.
5. **Распылённая авторизация и сложность расширений:** добавление `nvidiaDynamicBoostW` и `cpu.maxTempC` потребовало ручной правки `profile_requires_manage_hardware()`, а кнопка `0x00B0` — отдельного `mode_button_custom_max_prev: Mutex<Option<String>>` и ручного `sync_channel` в `orchestrator.rs`.

### Существующие механизмы `v1.0.0`, которые НЕ дублируются, а переиспользуются

- **`PlatformBackend` (`crates/ucc-hardware/src/platform.rs`), `Sysfs` (`traits.rs`), `ucc_hardware::cpu::CpuController`, `FanController`, `CoolerController`, `TelemetryCollector`, `MetricsHistoryStore`:** сохраняются без breaking changes как нижний драйверный слой (согласовано с Агентом 1).
- **`OffloadLane` (`crates/ucc-dbus/src/interface.rs`):** 8 семафорных линий (`Read=16`, 6 мутационных линий по `4`, `Misc=8`). В M16 `Read` RPC явно разделяются на два класса: (а) **inline lock-free** (`StateStore`/`CapabilityRegistry` через `ArcSwap`, обходят `OffloadWorkerPool`: `GetCpuPowerValuesJSON`, `GetDGpuInfoValuesJSON`, `GetFanDataCPU/GPU1/GPU2`, `GetSystemInfoJSON`, `GetDriverHealthJSON`, `GetPowerPolicyJSON`, `GetActiveProfileJSON`, `GetSettingsJSON`, `GetCapabilitiesJSON`, `GetActiveLeasesJSON`, `GetDiagnosticsJSON`, capability-флаги) и (б) **blocking `OffloadLane::Read`** (сохраняется для `GetPrimeState`, `GetDisplayModesJSON`, `GetKeyboardBacklightStatesJSON`, `GetCharge*`, `GetFnLock*`, `ODMPowerLimitsJSON`, `GetMonitorDataSince` и прочих `Read`-методов с sysfs/HID/subprocess I/O до их перевода на `StateStore`). Мутационные линии работают как транспортный ingress-ограничитель перед `ActionExecutor` и `HardwareArbiter`.
- **`DbusSignalEvent` (`crates/uccd/src/backend.rs`, 7 сигналов):** эволюционирует в типизированную `EventBus` с 1:1 маппингом всех 7 сигналов на оба D-Bus интерфейса (`com.uniwill.uccd` и legacy-алиас `de.uniwill.uccd`).
- **`UwccHotkeyEvent` и `UinputEmitter` (`crates/ucc-hardware/src/uwcc/wmi_events.rs`, включая `KEY_F14 = 184`):** используются напрямую как встроенный источник событий (без дублирования).
- **`UccdBackend` (`crates/ucc-dbus/src/backend.rs`, 130 D-Bus/IPC методов + 3 внутренних `*_with_sender`/`on_client_disconnected`) + JSON-RPC/Named Pipe (`ipc.rs`, `named_pipe.rs`):** сохраняют 100% обратную совместимость для `ucc-gui` (`C++20 Qt6::Widgets` + `libucc-dbus`), `ucc-cli`, `ucc-desktop-tray`, `ucc-session-agent` и `ucc-gnome` (согласовано с Агентом 3).
- **`deny.toml`, `xtask`, CI (`build.yml`, `windows-check.yml`, `nix.yml`, `release.yml`), `arc-swap` (`1.9.3` уже в `Cargo.lock`), zero-dep property-тесты `ucc-core`:** переиспользуются и расширяются без раздувания зависимостей (согласовано с Агентом 4).

---

## 1. Архитектура ядра (`uccd` v1.1.0)

### 1.1 Декомпозиция `LiveUccdBackend` и слои владения

`LiveUccdBackend` перестаёт владеть 88 полями и сжимается до **тонкого D-Bus/IPC фасада `UccdFacade`** в `crates/uccd` (`≤ 12 полей`, `0` бизнес-мьютексов), разделяющего иммутабельный `Arc<DaemonContext>` (`device_name`, `sys_root`, `capabilities`).

Архитектура `ucc-daemon-core` строится строго иерархически (сверху вниз — **никаких циклов** между листовыми контроллерами):

1. **Coordinator Layer (верхний уровень `ucc-daemon-core`):** `ActionExecutor`, `Reconciler`, `ProfileTxEngine`, `LifecycleCoordinator`, `LeaseManager`, `CapabilityRegistry`, `EventBus`, `StateStore`.
2. **Domain Controllers (7 контроллеров с эксклюзивным владением состоянием):** листовые контроллеры (`C2`–`C7`) **не вызывают друг друга и не вызывают `ProfileController`** — любые междоменные эффекты идут строго через `EventBus` → `Reconciler` или через `ProfileTxEngine` (`TxStep`-адаптеры).
3. **Hardware Arbitration Layer:** `HardwareArbiter` владеет `PlatformBackend`, `Sysfs`, `NvmlHandle` (`Arc<OnceLock<Option<Arc<NvmlWrapper>>>>`) и маршрутизирует EC-хуки `LightingTransport`.

| Контроллер | Эксклюзивное владение состоянием | Аппаратные ресурсы |
| --- | --- | --- |
| **`ProfileController`** | `ConfigManager` / `SettingsStore`, `config_recovered`, `has_persisted_config`, `next_custom_profile_seq`, `mode_button_custom_max_prev` (до M18) | Координирует мульти-доменные транзакции через `ProfileTxEngine` |
| **`PowerThermalController`** | `PowerDeviceController`, `initial_tdp_defaults` (читает `PowerPolicy` из `StateStore`), управление зарядкой батареи (`/sys/class/power_supply/BAT*`), PL1/PL2/PL4, TCC (`maxTempC`), ODM/PMSC, NVIDIA cTGP / Dynamic Boost | EC TDP/ODM/TCC/GPU + NVML + battery sysfs через `HardwareArbiter` |
| **`CoolingController`** | `FanController` (выполняется через scoped EC-задачу арбитра), `CoolerController`, `custom_fan_profiles`, `custom_fan_profile_cache`, `temporary_saved_fan_profile_id`, `lid_saved_wc_rgb`, `water_cooler_user_disabled`, `fan_control_enabled`, BLE GATT СЖО, `PWUP` | EC fan/RamFan через `HardwareArbiter`, BlueZ BLE |
| **`CpuDomainController`** | Делегирует `ucc_hardware::cpu::CpuController` (без дублирования), `initial_cpu_defaults`, `cached_real_topology`, `cached_mock_core_types`, `cpu_reapply_attempts` | `/sys/devices/system/cpu` через `HardwareArbiter` (`SysfsCpu`) |
| **`DisplayDeviceController`** | `LidController`, `prime_state_cache`, `SystemInfoStaticCache`, `prime_degraded`, backlight, webcam, Fn/Win Lock, USB sleep charging, MUX | Backlight sysfs, `/usr/bin/prime-select` & `/sbin/prime-select`, EC switches через `HardwareArbiter` |
| **`LightingController`** | `KeyboardBacklightController` (с `BufferInputGuard`), `LightbarController`, `lid_saved_keyboard_states`, `lightbar_animating`, `lightbar_wake`, кастомные профили клавиатуры (лимит 64) | `LightingTransport` в домене `HidLighting`; короткие EC-шаги (`set_lightbar_power(true)` до HID; `set_lightbar_power(false)` и `set_lid_logo_ec` после HID) выполняются на `EcExecutor` раздельно, **без** удержания `EcExecutor` поверх USB HID I/O и без реентерабельного вызова арбитра |
| **`TelemetryStore`** | `MetricsHistoryStore`, `TelemetryCollector`, `sensor_data_collection`, `dgpu_d0_metrics`, `telemetry_poll_in_flight` | Read-only опрос через `HardwareArbiter` (`P4 Telemetry`) с публикацией в `StateStore::ObservedState` |

```mermaid
flowchart TB
    subgraph Transport["Transport & OS Auth (ucc-dbus)"]
        DBus["zbus D-Bus Interface<br/>(130 v1.0 + 4 M16 + TriggerLightbarNotification + LightbarPowerLimit = 137 methods + 7 signals, Polkit, OffloadLanes)"]
        Pipe["Windows Named Pipe<br/>(SDDL 0x0012019b, JSON-RPC)"]
    end

    subgraph DaemonBin["Binary & Facade Layer (uccd)"]
        Facade["UccdFacade<br/>(thin impl UccdBackend, <=12 fields)"]
        Orch["Orchestrator & OS Workers<br/>(WMI poller, systemd/SCM, PidLock)"]
    end

    subgraph Coord["Coordinator Layer (ucc-daemon-core)"]
        Exec["ActionExecutor"]
        Recon["Reconciler"]
        Tx["ProfileTxEngine<br/>(FSM + TxJournal)"]
        Life["LifecycleCoordinator"]
        Lease["LeaseManager<br/>(SessionIdentity: conn_id + gen)"]
        Cap["CapabilityRegistry<br/>(ArcSwap snapshot)"]
        Bus["Typed EventBus<br/>(broadcast 256 + watch)"]
        State["StateStore<br/>Snapshot Publisher (Desired | Applied | Observed)"]
    end

    subgraph Controllers["Domain Controllers (exclusive state ownership)"]
        C1["ProfileController"]
        C2["PowerThermalController"]
        C3["CoolingController"]
        C4["CpuDomainController"]
        C5["DisplayDeviceController"]
        C6["LightingController"]
        C7["TelemetryStore"]
    end

    subgraph HWLayer["Hardware Arbitration & Drivers"]
        Arb["HardwareArbiter<br/>(sync core, P0-P4, per-domain workers)"]
        Plat["PlatformBackend + Sysfs + NvmlHandle<br/>(Agent 1: uwcc / tuxedo_io / windows_wmi / mock)"]
        Wmi["UwccWmiInputSource<br/>(read-only Arbiter::poll_wmi_event, outside EC lock)"]
    end

    DBus --> Facade
    Pipe --> Facade
    Orch --> Life
    Wmi --> Bus
    Facade -->|mutations + AuthContext| Exec
    Facade -->|O(1) snapshot reads| State
    Facade -->|capabilities| Cap
    Exec --> Lease & C1 & C2 & C3 & C4 & C5 & C6 & C7
    Recon --> Tx & C2 & C3 & C4 & C5 & C6
    C1 --> Tx
    Tx -->|TxStep adapters| C2 & C3 & C4 & C5 & C6
    C2 & C3 & C4 & C5 & C6 & C7 --> Arb
    Life -->|P0 Shutdown/Suspend| Arb
    Arb --> Plat
    C1 & Lease & Exec -->|Desired| State
    Tx & Arb -->|Applied + write-through Observed| State
    C3 & C5 & C7 -->|Observed| State
    Exec & Recon & Tx & Life & Cap & C3 & C5 -->|events| Bus
    Bus --> DBus
    Bus -.->|v1.2+ push| Pipe
```

### 1.2 Полная карта владения 88 полями `LiveUccdBackend` и разрыв циклов

Все 88 полей `crates/uccd/src/backend.rs:351–444` детерминированно распределены без потерь:

| Группа полей `v1.0.0` (итого 88) | Новый владелец в `v1.1.0` |
| --- | --- |
| `device_name`, `sys_root`, `capabilities` (3) | Иммутабельный `Arc<DaemonContext>` |
| `platform`, `sysfs`, `nvml` (3) | `HardwareArbiter` (общие аппаратные хендлы) |
| `config_manager`, `config_recovered`, `has_persisted_config`, `next_custom_profile_seq`, `mode_button_custom_max_prev` (5) | `ProfileController` |
| `settings`, `active_profile`, `power_policy`, `last_power_state`, `last_applied_profile_state`, `last_effective_mode`, `last_policy_json`, `last_power_device_revision`, `mode_reapply_pending`, `latest_committed_profile`, `charging_commit_state`, `nvidia_power_offset`, `cpu_policy_applied_rev`, `latest_telemetry`, `latest_fans`, `latest_fan_rpms`, `nvidia_default_power_limit_w`, `lid_closed`, `water_cooler_available`, `water_cooler_connected` (20) | `StateStore` (`DesiredState` / `AppliedState` / `ObservedState` в едином `ArcSwap<StateSnapshot>`) |
| `temp_profile_name`, `temporary_fan_curves`, `disconnected_senders` (3) | `LeaseManager` (единый владелец `SessionIdentity { connection_id, generation, principal }`) |
| `power_devices`, `initial_tdp_defaults` (2) | `PowerThermalController` |
| `fan_controller`, `cooler_controller`, `custom_fan_profiles`, `custom_fan_profile_cache`, `temporary_saved_fan_profile_id`, `water_cooler_enabled`, `water_cooler_user_disabled`, `cooler_suspending`, `fan_control_enabled`, `lid_saved_wc_rgb` (10) | `CoolingController` |
| `initial_cpu_defaults`, `cached_real_topology`, `cached_mock_core_types`, `cpu_reapply_attempts` (4) | `CpuDomainController` |
| `lid_controller`, `prime_state_cache`, `cached_system_info`, `prime_degraded` (4) | `DisplayDeviceController` |
| `keyboard_ctrl`, `lightbar_ctrl`, `lightbar_animating`, `lightbar_wake`, `lid_saved_keyboard_states` (5) | `LightingController` |
| `history`, `telemetry`, `sensor_data_collection`, `dgpu_d0_metrics`, `telemetry_poll_in_flight` (5) | `TelemetryStore` |
| `shutting_down`, `shutdown_wait_expired`, `startup_degraded`, `hardware_activation_pending`, `hardware_activated`, `activation_wait`, `in_flight_ops_wait`, `nvml_init_handle`, `primed_read_only`, `sleep_state_pending_clear` (10) | `LifecycleCoordinator` |
| `signal_tx` (1) | `EventBus` |
| `hw_reconcile_lock`, `profile_commit_epoch`, `next_profile_tx_id`, `tdp_write_seq`, `odm_write_seq`, `charging_write_seq`, `charging_op_seq`, `ctgp_write_seq`, `kb_write_seq`, `in_flight_tdp_baselines`, `in_flight_odm_baselines`, `in_flight_ctgp_baselines`, `in_flight_kb_baselines` (13) | **Удаляются** (заменяются на `HardwareArbiter` + `StateStore` доменные ревизии + `ProfileTxEngine` FSM) |

**Разрыв 3 скрытых циклов `v1.0.0`:**
1. **Крышка (`Display` ↔ `Lighting` ↔ `Cooling`):** `DisplayDeviceController` владеет `LidController` и публикует `ObservedState.lid_closed` + `DeviceEvents::LidStateChanged { closed }`. `LightingController` (`lid_saved_keyboard_states`) и `CoolingController` (`lid_saved_wc_rgb`) независимо подписаны на событие и читают `ObservedState.lid_closed` + `DesiredState.lid_lighting_policy`.
2. **Подключение СЖО (`Cooling` ↔ `PowerThermal` ↔ `Profile`):** `CoolingController` только обновляет `ObservedState.water_cooler_connected` и публикует `DeviceEvents::WaterCoolerStatusChanged`; `Reconciler` сверху вниз оценивает `PowerPolicy` и запускает `ProfileTxEngine` + replay кривой СЖО.
3. **`SetPowerDeviceSettings` (`PowerThermal` ↔ `Cpu` ↔ `Display` ↔ `Profile`):** выполняется через `ActionExecutor`: `ProfileController` валидирует и персистит `settings.power_devices` (инкрементируя `power_devices_gen`), затем `Reconciler` сверху вниз вызывает `PowerThermalController`, `DisplayDeviceController` (wakeup/lid) и `CpuDomainController` (CPU overlay).

### 1.3 Разделение Desired / Applied / Observed State (`StateStore`)

**Граница ответственности `StateStore`:** контроллеры владеют своими внутренними изменяемыми состояниями, а `StateStore` служит **публикатором неизменяемых снимков `StateSnapshot`** (`desired: Arc<DesiredState>`, `applied: Arc<AppliedState>`, `observed: Arc<ObservedState>`, `transition_status: TransitionStatus::{Converged, InProgress, PartialDegraded, Unknown}`), а не новым глобальным хранилищем всего состояния демона. Механизм публикации — `ArcSwap<StateSnapshot>` либо `RwLock<Arc<StateSnapshot>>` (окончательный выбор по бенчмарку: если `RwLock<Arc<Snapshot>>` даёт те же задержки, допускается более простой вариант). Все записи сериализуются коротким внутренним `writer_lock: Mutex<()>`. *Примечание по сложности:* загрузка ссылки на снимок выполняется за `O(1)`, а сериализация JSON-ответа — за `O(payload_size)`.

**Атомарная публикация связанных переходов (`commit_transition`):** любые связанные изменения `Desired`/`Applied`/`Observed` (например, коммит P1-транзакции или P2 Interactive Override) публикуются **единым атомарным замыканием `commit_transition(|state| { ... })`**, формирующим ровно один новый `StateSnapshot` (исключая видимость промежуточных состояний между раздельными вызовами). Одиночные методы `patch_observed(...)` допускаются исключительно для независимого P4-обновления телеметрии (с проверкой `sample_started_at`/`sampled_committed_gen`). Естественное расхождение между `Desired` и `Applied`/`Observed` во время выполнения или после сбоя явно отражается через `transition_status` и состояние домена (`Healthy..Poisoned`, §4.2).

| Срез состояния | Состав и доменные ревизии | Писатели (через `StateStore`) | Читатели |
| --- | --- | --- | --- |
| **`DesiredState`** | `UccSettings`, активный профиль (`state_map` + активные `Lease`), `lid_lighting_policy`, `mode_button_action`, интерактивные P2-оверлеи + доменные ревизии (`profile_gen`, `cooling_gen`, `charging_gen`, `lighting_gen`, `power_devices_gen`, `cpu_overlay_rev`) | `ProfileController`, `LeaseManager`, `ActionExecutor` (P2 Interactive Override) | `Reconciler`, `ProfileTxEngine`, `UccdFacade` (`GetActiveProfileJSON`, `GetSettingsJSON`, `GetModeButtonAction`, `GetPowerPolicyJSON`, `GetPowerDeviceSettingsJSON`, `IsWaterCoolerEnabled`) |
| **`AppliedState`** | Доменные секции (`odm_tdp`, `tcc`, `gpu_ctgp_db`, `cpu` с `AppliedDomainStatus::{Applied, PartialRetry, Failed}`, `charging: ChargingCommittedState`, `display_webcam`, `lighting`) + `committed_gen` и `committed_at` | `ProfileTxEngine`, `HardwareArbiter` | `Reconciler` (расчёт diff), `Rollback`, `UccdFacade` |
| **`ObservedState`** | Поля обёрнуты в **`Observation<T> { Verified(T), Estimated(T), Stale(T), Unknown, Unsupported, Unavailable }`** с локальными монотонными `(measured_at, source, resource_rev)` + 5 метрик свежести (`last_tick_attempt`, **`last_valid_temperature`** при валидной `1..=150 °C`, `last_successful_write`, `last_verified_readback`, `last_device_contact`): `TelemetrySnapshot`, `FanTickSnapshot` + RPM, `EcLiveSnapshot` (`pl1W`, `pl2W`, `pl4W`, `tcc_offset` → `tccOffset`/`tccLimitC = 105 - tcc_offset`, `pmscMode`, `ctgpW`, `dynamicBoostW`, `tccSupported`, `tccMinC`, `tccMaxC`, `mux`, `tdp_limits`, `ctgp_limits`), readback-поля (`webcam_enabled`, `display_brightness`, `fn_lock_enabled`, `charging_profile`, `charge_thresholds`), проекции для re-sync (`power_device_status_json`, `lightbar_settings_json`, 3 флага СЖО `water_cooler_connected`/`water_cooler_enabled`/`fan_control_enabled`), `nvidia_default_power_limit_w`, `lid_closed`, `driver_health`, карта статусов 6 доменов `HardwareHealth::{Healthy, Degraded, Unknown, Unavailable, Recovering, Poisoned}` (`in_flight` — оперативный флаг) | `TelemetryStore` (P4 с проверкой монотонных `sample_started_at` / `sampled_committed_gen`) + **write-through** после P1/P2 мутаций | `UccdFacade` (`GetCpuPowerValuesJSON`, `GetDGpuInfoValuesJSON`, `GetFanDataCPU/GPU1/GPU2`, `GetSystemInfoJSON`, `GetDriverHealthJSON`, `GetWaterCoolerConnected`, `GetDiagnosticsJSON`), `Reconciler` (per-domain проверка `obs.is_verified() && obs.resource_rev >= applied.<domain>.committed_gen`) |

**Строгое разделение физического состояния и политики (6 слоёв):**
`Physical State → User Preferences → Temporary Overrides → Effective Policy → Hardware Safety Constraints → Hardware Commands`.
Выбор логического профиля (например, AC-профиля при работе от батареи) никогда не искажает представление о физическом источнике питания; профиль вентилятора задаёт желаемое поведение, которое всегда проходит через `Hardware Safety Constraints`.

**Раздельные метрики свежести и достоверности (вместо одной метки тика, с учётом `cooling.rs:761–769`):**
`last_tick_attempt` (контроллер пытался работать), **`last_valid_temperature`** (получена достоверная температура — единственный триггер sensor-watchdog), `last_successful_write` (команда дошла до устройства), `last_verified_readback` (фактическое состояние подтверждено), `last_device_contact` (устройство отвечает). Завершение цикла опроса без валидных показаний **не** сбрасывает watchdog достоверности датчика.

**Обязательные инварианты согласованности (`AR1`, `AR7`):**
- **Read-Your-Writes (Write-Through Snapshot) и защита от гонки P4:** каждая успешная мутация P1/P2 (`SetActiveProfile`, `ApplyProfile`, `SetTempProfile`, `SetManualPowerMode`, `SetStateMap`/`SetBatchStateMap`, `ApplyFanProfiles`, `RevertFanProfiles`, `SetNVIDIAPowerOffset`, `SetWaterCoolerFanSpeed`, `SetWaterCoolerPumpVoltage`, `SetWaterCoolerAutoControl`, `EnableWaterCooler`, `SetDisplayBrightness`, `SetWebcam`, `SetFnLockStatus`, `SetMuxBootMode`, `SetCharge*`, `SetPowerDeviceSettingsJSON`, `SetLightbarSettingsJSON`) обязана синхронно обновить `DesiredState`/`AppliedState` и записать верифицированные readback-значения в `ObservedState` (`SetModeButtonAction` и `SetKeyboardBacklightStatesJSON` обновляют `DesiredState` + `AppliedState`) **строго до возврата ответа D-Bus RPC и до публикации сигнала в `EventBus`**. Для P4 `TelemetryStore` метод `patch_observed(...)` обязан принимать `sample_started_at` и `sampled_committed_gen`, снятые **до** начала чтения железа: если `sample_started_at < current.applied.committed_at` (или `sampled_committed_gen < current.applied.committed_gen`), P4 пропускает перезапись EC/управляемых полей в `ObservedState`, обновляя только ортогональные сенсоры (температуры, `powerDraw`); прерванный по `is_cancelled` частичный P4-опрос отбрасывается целиком и не публикуется в `ObservedState`.
- **Interactive Override:** любая P2-команда обновляет соответствующий overlay в `DesiredState` и секцию в `AppliedState`, поэтому следующий тик `diff(Desired, Applied, Observed)` никогда не откатит ручное изменение пользователя.
- **Startup Priming & Preview/Sensor контракт:** в фазе `Starting -> Running` **до регистрации `com.uniwill.uccd` на D-Bus / `READY`** (и принудительно `force = true` в `Resuming → Running` с атомарной публикацией через `commit_transition` **только после завершения probe**, чтобы не сбрасывать `tccSupported`/`mux` в `false`/`Unknown` на время пробирования) выполняется независимый от `sensor_data_collection` read-only `probe_ec_live_snapshot()` (`tccSupported`, `tcc_offset`, `tccMinC=80`, `tccMaxC=105`, `pl1W..pl4W`, `tdp_limits`, `ctgpW`, `ctgp_limits`, `dynamicBoostW`, `pmscMode`, `mux`, `webcam_enabled`, `display_brightness`, `fn_lock_enabled`, `charging_profile`/`charge_thresholds`) **плюс первичный сэмпл `FanTickSnapshot` и `TelemetrySnapshot`** (с `timestamp > 0` или v1.0-сентинелами `0`, `-1`, `-1.0`, `-999`). При `sensor_data_collection == false` `GetCpuPowerValuesJSON`/`GetDGpuInfoValuesJSON` возвращают v1.0-сентинелы (`{"powerDraw": -1.0}`), но `probe_ec_live_snapshot()` продолжает работать для `GetSystemInfoJSON` и `ctgpW`/`dynamicBoostW`.

### 1.4 Единый арбитраж аппаратных операций (`HardwareArbiter`)

`HardwareArbiter` — **тонкий логический фасад над 6 независимыми исполнителями физических ресурсов** (`EcExecutor`, `CpuExecutor`, `GpuExecutor`, `HidExecutor`, `BleExecutor`, `DeviceExecutor` на синхронном ядре `std::sync::Condvar` + bounded queues + async `oneshot`-адаптер для Tokio), чтобы арбитр не стал новым God Object и не владел бизнес-логикой контроллеров.

**Межпроцессное владение оборудованием (вне границ одного процесса):**
Single Writer внутри `uccd` недостаточен, пока к EC могут обращаться предыдущий экземпляр демона, аварийная утилита `ucc-hardware` или сторонний инструмент (`IN_FLIGHT_SHUTDOWNS` в `orchestrator.rs:31–38` существует только внутри адресного пространства одного процесса). Полная цепочка владения формально связывает: `PidLock` (Unix; для Windows `L3` — Global Named Mutex) + эксклюзивный `D-Bus RequestName(DoNotQueue)` + `systemd`/Windows SCM + `HardwareArbiter` + `ucc-sleep` (пишет в EC строго после остановки `uccd` в `prepare_sleep_with_ec_handoff`) + `ucc-hardware` (обязательное требование M16.0: `--audit` открывает `UwccBackend` в read-only режиме **без EC-сброса в `Drop`**, а `--fan-auto` вне `ExecStopPost` проверяет отсутствие активного `PidLock`) + драйвер `uwcc`. Агент 1 исследует техническую осуществимость **driver-level exclusive ownership & watchdog** в `uwcc_dev_open`.

**Независимый логический Safety Plane (3 уровня защиты):**
`Control Plane` (профили, настройки, команды, будущая автоматизация) отделён от **`Safety Plane`** (температурные пределы, достоверность датчиков `last_valid_temperature`, watchdog, запрет опасных записей) — `Safety Plane` вправе отклонять обычные команды, но **не создаёт второго конкурирующего исполнителя EC**. Три эшелона защиты: (1) `Firmware / EC` (автономная защита), (2) `Kernel Driver` (контроль допустимых операций и владения), (3) `UCC Safety Policy`.

**4 независимых ортогональных автомата (вместо одного объединённого enum):**
Поскольку перегрев, shutdown и потеря СЖО могут происходить одновременно, система разделяет 4 автомата с явными правилами взаимодействия:
- **`Lifecycle`:** `Starting | Running | Suspending | Suspended | Resuming | ShuttingDown | Stopped` (переходы: `Starting → Running | ShuttingDown`, `Running → Suspending | ShuttingDown`, `Suspending → Suspended | ShuttingDown`, `Suspended → Resuming | ShuttingDown`, `Resuming → Running | ShuttingDown`, `ShuttingDown → Stopped`)
- **`ThermalSafety`:** `Normal | Warning | Emergency | SensorInvalid`
- **`HardwareHealth`** *(per domain)*: `Healthy | Degraded | Unknown | Unavailable | Recovering | Poisoned`
- **`Ownership`:** `Unclaimed | Claimed | Revoking | Fenced` (`Unclaimed → Claimed` после `PidLock` + `RequestName` + `wait_for_predecessor_shutdown()`; `Claimed → Revoking` на время P0 EC-триады в `ShuttingDown` → `Unclaimed`; `Claimed/Revoking → Fenced` на `Suspending` или при `Ec == Poisoned`, с возвратом `Fenced → Claimed` только в `Resuming → Running` после `Startup Priming`). **Правило fencing:** P1–P4 требуют `Ownership == Claimed && current_epoch == issued_epoch`; P0 safety/handoff исполняются под `Ownership::{Claimed, Revoking}` в новой инкрементированной эпохе.

**Эксклюзивное владение ресурсами и запрет удержания EC поверх медленных доменов:**
- Соответствие исполнителей доменам: `EcExecutor↔Ec`, `CpuExecutor↔SysfsCpu`, `DeviceExecutor↔SysfsDevice`, `GpuExecutor↔Nvml`, `HidExecutor↔HidLighting`, `BleExecutor↔BleCooler` (`BleExecutor` сериализует `CoolerController`/`CoolerCommandQueue`, тогда как async BlueZ GATT-цикл `run_water_cooler_ble_loop` остаётся в `orchestrator.rs`). Сериализация P1-транзакций выполняется **1-at-a-time на уровне `ProfileTxEngine`** (без одновременного multi-domain лока по `DomainMask`): каждый `TxStep` занимает ровно одного исполнителя и освобождает `EcExecutor` до ожидания `GpuExecutor`/`HidExecutor`/`BleExecutor`.
- Реентерабельные вызовы `HardwareArbiter` изнутри доменных воркеров **запрещены**.
- **`Ec` исполнитель** является единственным userspace-сериализатором многорегистровых RMW-последовательностей `UwccBackend`/`TuxedoIoBackend`/`WindowsWmiEcBackend` (`set_ctgp`, `set_dynamic_boost`, `enable_custom_mode_0x1a`, `apply_ramfan_curve`).
- **`EcLightbarPowerHook` и `EcLidLogoHook` (`UniwillHidTransport`, без удержания `EcExecutor` поверх HID):** синхронный обратный вызов `EcExecutor` изнутри `HidExecutor` и одновременный захват `Ec + HidLighting` **запрещены** (исключают и AB-BA deadlock, и priority inversion против `FanControlTick` при USB HID-ретраях). `LightingController` выполняет короткие EC-шаги на `EcExecutor` раздельно — **до** HID (`set_lightbar_power(true)`) и **после** HID (`set_lightbar_power(false)` после `write_lightbar_brightness(0)` и `set_lid_logo_ec` после HID-части `write_lid_logo` согласно `hid_transport.rs:891–922, 1182–1220`) через аддитивный режим `ucc-lighting` без скрытых EC-хуков (согласовано с Агентом 1).
- **`FanController::tick_cancellable` / `restore_auto`** исполняются внутри scoped-задачи `EcExecutor` с условием отмены `is_cancelled = p0_pending || current_epoch != issued_epoch || ownership != Ownership::Claimed`; при срабатывании отмены возвращённый `FanTickSnapshot` **отбрасывается** и не публикуется в `ObservedState` (встроенный `spawn_fan_worker` в `uccd` не используется).
- **`poll_wmi_event()` выведен из очереди `EcExecutor`:** вызывается через прямой read-only метод `HardwareArbiter::poll_wmi_event(&self)` (читает non-blocking ядерный ring-buffer `UWCC_WMI_RING_CAPACITY = 64` без `uwcc_ec_lock` и без утечки второй ссылки `PlatformBackend`), маршрутизируя хоткеи в `InputEvents` (`Edge`), а системные EC-коды (`0x00AB`, `0x00AE`, `0x00BB`, `0x00C2`) — в `PowerEvents` / `ThermalSafety` / `Lifecycle`.
- **Коалесцируемый Safety-регистр и Epoch Fencing:** переходы `ThermalSafety` и `Lifecycle` моделируются **не очередью с лимитом**, а независимыми атомарными состояниями (не зависят от переполнения P1–P4 очередей; повторные аварийные сигналы объединяются). Каждая команда помечается `issued_epoch` и `correlation_id`, а проверка fencing (`Ownership == Claimed` и совпадение `arbiter_epoch`) выполняется максимально близко к фактической записи.
- **Автомат восстановления EC и честные границы гарантий по бэкендам:** `EC Healthy → EC Timeout (стоп приёма обычных записей) → EC Fenced (отзыв поколения) → Recovery (попытка безопасного восстановления) → Verified | Unavailable/Poisoned`. При зависании `Ec`-воркера **второй параллельный EC-писатель НЕ создаётся**: ни userspace generation token, ни `tokio::spawn_blocking` abort не способны отменить уже начавшийся kernel `D-state` `ioctl` или освободить `uwcc_ec_lock` (`acpi_shim.c`). Гарантии различаются по бэкендам: для собственного `uwcc` совместно с Агентом 1 исследуется эксклюзивное владение ручным управлением вентиляторами и ядерный watchdog возврата в auto при потере владельца; в `acpi_shim.c` владелец `uwcc_ec_lock` зависает в `D-state` внутри `acpi_evaluate_*` (ACPICA), удерживая мьютекс, из-за чего `ExecStopPost` (`ucc-hardware --fan-auto`) ждёт `mutex_lock_interruptible` в `S-state` до `TimeoutStopSec`. На `Windows WMI` `WBEM_NEXT_TIMEOUT_MS = 5s` ограничивает только перечисление инстансов (`Next`), тогда как синхронный `IWbemServices::ExecMethod` (`windows_wmi.rs:1375`) также не прерывается из userspace; для `tuxedo_io` и `windows_wmi` одинаковые гарантии не обещаются до аппаратной проверки.

| Приоритет | Очередь (Lane) | Лимит | Примеры операций | Политика при переполнении / прерывании |
| :---: | --- | :---: | --- | --- |
| **P0 (высший)** | **`Safety Plane` (ортогональные автоматы `ThermalSafety` + `Lifecycle` + `Ownership`)** | O(1) state | `ThermalSafety::{Emergency, SensorInvalid}`, `Lifecycle::{Suspending, Stopping}` (`set_pwup(false, 0)` + `set_mode_enable(false)` + `set_fans_auto()`), `Ownership::Fenced` | Не зависит от переполнения очередей; инкрементирует **`arbiter_epoch`** (`Stopping` необратим; `Suspending` и `Emergency`/`SensorInvalid` снимаются при `Resuming → Running` / `< 80 °C` + свежем `last_valid_temperature`). При зависании **не-EC** домена он помечается `Poisoned`, а P0 EC-триада идёт штатно на `EcExecutor`; при зависании самого **`EcExecutor`** второй EC-писатель **не создаётся** (`Ec` → `Unavailable/Poisoned`) |
| **P1** | `ProfileTransaction` | 8 | `ApplyProfile` / `Rollback` / `DeleteProfileAndFallback` / `SetModeButtonAction` | Сериализуются 1-at-a-time в `ProfileTxEngine` (каждый `TxStep` берёт 1 исполнителя; `DomainMask` — декларативная метаинформация); pending-задачи коалесцируются по `profile_gen` |
| **P2** | `InteractiveControl` *(per-domain)* | 32 | `SetBrightness`, `SetKeyboardRGB`, `SetLightbar`, `SetChargeThresholds`, `SetNvidiaPowerOffset`, `SetWaterCoolerFanSpeed`, `ToggleCustomMax` | Идемпотентные слайдеры/сеттеры (`SetBrightness`, `SetKeyboardRGB`, `SetLightbar`, `SetChargeThresholds`, `SetNvidiaPowerOffset`, `SetWaterCoolerFanSpeed`) коалесцируются по ключу ресурса (`last-write-wins`); остальные fail-fast `ArbiterError::QueueFull` (маппится в `false` на `bool`-методах и в явный `fdo::Error::Failed("ArbiterQueueFull")` на void D-Bus сеттерах) |
| **P3** | `PeriodicControl` | 8 | 1 Hz `FanControlTick`, 200ms `PowerReconcile`, 30 Hz lightbar tick (в `HidLighting`), BLE cooler sync | `DropOldest` + **Anti-Starvation & Sensor Watchdog**: при `now - last_tick_attempt > 2 с` приоритет `FanControlTick` повышается до P1; при **`now - last_valid_temperature > 3 с`** (единый диапазон `1..=150 °C`, не сбрасывается пустыми тиками и write-through) — эскалация в `ThermalSafety::SensorInvalid`: `FanController::restore_auto` на единственном `EcExecutor` (при зависшем `Ec` → `Poisoned` без bypass) + `CoolerController::apply_profile_temperature(&profile, -1)` на `BleExecutor` независимо от `CoolerMode::Auto/Manual` (закрывает обход в `cooling.rs:761–769`) |
| **P4 (низший)** | `Telemetry` | 4 | Периодический опрос EC/TDP/TCC/PMSC/cTGP/NVML с кооперативной отменой `is_cancelled` между регистрами | Пропуск тика при занятости арбитра; отсутствие инициированных UCC пробуждений dGPU из D3cold в проверяемых сценариях (`ADR-04`; с учётом TOCTOU-окна Runtime PM в `nvml.rs:911–928`) |

**Аппаратная модель гарантий по бэкендам *(перечень проверок, а не неподтверждённые обещания)*:**

| Гарантия | `UWCC` | `Tuxedo` (`tuxedo_io`) | `Windows WMI` |
| --- | --- | --- | --- |
| Эксклюзивное владение на уровне драйвера | Исследовать (`uwcc_dev_open`) | Проверить | Проверить |
| Аппаратный readback | Зависит от операции | Зависит от операции | Зависит от операции |
| Отмена in-flight I/O | Ограничена (kernel `D-state` в `acpi_evaluate_*`) | Ограничена | Ограничена (синхронный `IWbemServices::ExecMethod` без таймаута) |
| Аппаратный watchdog | Исследовать | Проверить | Проверить |
| Автономный firmware/EC failsafe | Проверить на устройстве | Проверить | Проверить |
| Восстановление после сбоя | Аппаратная приёмка (HIL) | Аппаратная приёмка (HIL) | Аппаратная приёмка (HIL) |

### 1.5 Формальный автомат транзакций (`ProfileTxEngine`)

Поскольку физическое железо (EC, NVML, BLE) не поддерживает ACID-транзакции, 2 564 строки `profile_tx.rs` заменяются явной **компенсируемой Saga с аппаратным readback** (`Validate → Prepare → Apply → Verify → Persist → Publish`) на базе `TxRequest { target_profile, generation, config_mutation, expected_stored }`, композитных шагов `TxStep` и журнала `TxJournal`. Исходы: `Committed | RolledBack | PartiallyApplied | Unknown | Superseded | Cancelled | Failed | Coalesced` (вытесненная команда `Superseded` никогда не получает исход `Applied`):

```mermaid
stateDiagram-v2
    [*] --> Idle
    Idle --> Coalesced: Replaced in queue by newer profile_gen
    Idle --> Validating: BeginTx(TxRequest)
    Validating --> Failed: ReadOnlyPreview / ValidationError
    Validating --> Cancelled: P0 Shutdown / Suspend / Fenced (0 HW writes)
    Validating --> Persisting: SoftwareOnlyMode (DeviceVendor::Unsupported)
    Validating --> CapturingBaseline: Valid HW profile

    CapturingBaseline --> ApplyingHardware: All mandatory baselines captured
    CapturingBaseline --> Failed: Mandatory baseline unreadable
    CapturingBaseline --> Cancelled: P0 Shutdown / Suspend (0 HW writes)

    ApplyingHardware --> VerifyingCommit: All TxSteps applied or SkippedUnsupported
    ApplyingHardware --> RollingBack: StepError / ReadbackMismatch
    ApplyingHardware --> Reconciling: Superseded by newer profile_gen
    ApplyingHardware --> AbortingLifecycle: P0 Shutdown / Suspend

    VerifyingCommit --> Persisting: profile_gen current & readback verified
    VerifyingCommit --> Reconciling: Superseded by newer profile_gen
    VerifyingCommit --> RollingBack: Readback mismatch
    VerifyingCommit --> AbortingLifecycle: P0 Shutdown / Suspend

    Persisting --> Publishing: PersistOutcome::Durable (+ fallback TDP restore)
    Persisting --> Publishing: PersistOutcome::AppliedButDurabilityUnknown (no HW rollback, flag durability_unknown)
    Persisting --> RollingBack: PersistOutcome::NotApplied / CAS StaleRevision (old file intact)
    Persisting --> Unknown: PersistOutcome::RecoveryRequired (no blind rollback, mode_reapply_pending=true)
    Persisting --> AbortingLifecycle: P0 Shutdown / Suspend

    Publishing --> Committed: StateStore::commit_transition + EventBus emit

    RollingBack --> RolledBack: TxJournal reversed & readback OK (incl. StaleRevision reason)
    RollingBack --> PartiallyApplied: Rollback or readback error (Unknown/Degraded + mode_reapply_pending=true)
    RollingBack --> Reconciling: Superseded during rollback
    RollingBack --> AbortingLifecycle: P0 Shutdown / Suspend (shutdown_wait_expired)

    Reconciling --> Superseded: TxStep::reconcile_with_winner OK
    Reconciling --> Unknown: Repair or readback failed (Unknown/Degraded + mode_reapply_pending=true)
    Reconciling --> AbortingLifecycle: P0 Shutdown / Suspend

    AbortingLifecycle --> Cancelled: Bounded rollback OK + P0 EC handoff
    AbortingLifecycle --> Unknown: shutdown_wait_expired / Ec Poisoned

    Committed --> [*]
    RolledBack --> [*]
    PartiallyApplied --> [*]
    Unknown --> [*]
    Superseded --> [*]
    Cancelled --> [*]
    Failed --> [*]
    Coalesced --> [*]
```

**Контракт `TxStep` и ключевые инварианты:**
- Каждый доменный шаг реализует `TxStep { capture_baseline, apply -> Result<StepOutcome::{Applied, SkippedUnsupported}, StepError>, verify_readback, rollback, reconcile_with_winner(&winner, &baseline) }`.
- **Композитный `OdmTdpStep`:** инкапсулирует двойную запись `TDP -> ODM -> TDP` при `Unavailable` readback ODM и полный откат всех `tdp_channels` при записи ODM.
- **`DeleteProfileAndFallback`:** после успешного коммита fallback-профиля атомарно восстанавливает `initial_tdp_defaults` (если у удалённого профиля были `odm_power_limits`, а у fallback они пустые) и обновляет `AppliedState`.
- **Никакого слепого отката при `Superseded`:** при смене `profile_gen` вызывается `TxStep::reconcile_with_winner`, который не перезаписывает поля победителя.
- **Честная семантика частичного применения и отказа отката (без ложной атомарности):** если `rollback()` или `verify_readback()` завершается ошибкой (например, обрыв EC/NVML или `Unknown` состояние регистра), `ProfileTxEngine` **никогда не рапортует об успешном восстановлении**: затронутый домен переводится в `Unknown` или `Degraded` (при зависшем EC — в `Poisoned`), `StateStore.transition_status` получает `PartialDegraded`/`Unknown`, выставляется `mode_reapply_pending = true`, а возврат к `Healthy` происходит только через явный `Recovering` (readback-сверка или следующий успешный reconcile / рестарт).
- **Семантика персистентности и долговечности (`ucc-config/src/persistence.rs:379–387`, `write_atomic` + `write_atomic_restore`):** вводится аддитивный `ConfigManager::save_with_outcome` (сохраняя совместимость `save`/`save_to`) с **`PersistOutcome`**: `NotApplied` (ошибка до `renameat`/`fs::rename` → допускает `RollingBack`), `Durable` (`renameat` + `fsync(dir_fd)` OK на Unix; на Windows — `MoveFileExW(MOVEFILE_WRITE_THROUGH)` либо честный `AppliedButDurabilityUnknown`), `AppliedButDurabilityUnknown` (`renameat` OK, но `fsync(dir_fd)` упал → **без отката железа**, переход в `Publishing` с диагностическим флагом и верификацией на старте), `RecoveryRequired` (ошибка пост-верификации/повреждение при восстановлении → **без слепого отката**, переход в `Unknown` + `mode_reapply_pending = true`).
- **Семантика выполнения и отмены команд:** `NotStarted` при P0/fencing → `Cancelled` (0 записей в железо); `InFlight` (уже передана драйверу) не может быть «развёрнута» силами userspace — после возврата управления или рестарта домен верифицируется через readback, до этого считается `Unknown`.

### 1.6 LifecycleCoordinator, безопасное завершение и контракт `ucc-sleep`

Фазы `LifecycleCoordinator`: `Starting | Running | Suspending | Suspended | Resuming | ShuttingDown | Stopped` (допустимые переходы: `Starting → Running | ShuttingDown`, `Running → Suspending | ShuttingDown`, `Suspending → Suspended | ShuttingDown`, `Suspended → Resuming | ShuttingDown`, `Resuming → Running | ShuttingDown`, `ShuttingDown → Stopped`; переходы из `Suspending`/`Suspended` в `ShuttingDown` немедленно освобождают logind `sleep_inhibitor_fd`, когда `ucc-sleep prepare` вызывает `systemctl stop uccd.service`).

- **Фаза `Starting → Running`:** взвод барьера `activation_wait` → чтение `/run/ucc/sleep-state.json` (read-only до `RequestName`) → первичный read-only `Startup Priming` (`M8-PROD-02`) → экспорт D-Bus путей и эксклюзивный `RequestName(DoNotQueue)` → `wait_for_predecessor_shutdown()` (fail-closed при `ShutdownOutcome::Failed`) → повторное `load_sleep_state_read_only()` (`orchestrator.rs:637`) → `CpuDomainController::seed_inherited_cpu_defaults()` → `activate_hardware()` (`Ownership: Unclaimed → Claimed`) → двухфазная очистка `clear_consumed_sleep_state()` (`FULL-27-01`) → снятие барьера `activation_wait` (при таймауте priming/activation — перевод в `startup_degraded` со снятием барьера).
- **Фаза `Suspending`:** `StateStore` `Read` RPC (`GetPowerPolicyJSON`, `IsWaterCoolerEnabled`) остаются доступными для `ucc-sleep prepare`; очереди P1–P4 замораживаются (`Ownership: Claimed → Fenced`); P0 выполняет `CoolerController::on_prepare_for_sleep(true)` + `set_pwup(false, 0)` + `set_mode_enable(false)` + `FanController::restore_auto()` (с fallback на raw `set_fans_auto()` на `EcExecutor` при занятом `FanController`).
- **Фаза `Resuming → Running` (когда `uccd` получил `PrepareForSleep(false)` без перезапуска):** принудительный `Startup Priming` (`force = true`, атомарная публикация после probe) → `Ownership: Fenced → Claimed` (`arbiter_epoch += 1`) → снятие заморозки P1–P4 → `CoolerController::on_prepare_for_sleep(false)` + replay СЖО → `lightbar.on_resume()` → `restore_lid_lighting()` → `sync_mode_button_ec_enable(false)` → `reconcile_power_state(true)` → повторный захват `sleep_inhibitor_fd`.
- **Фаза `ShuttingDown` (`ShutdownBudget = 5 s`, согласовано с `TimeoutStopSec=10s` в `uccd.service` и 20 s таймаутом `ucc-sleep`):**
  1. `register_in_flight_shutdown` → `unregister_uccd_paths` + `release_name` (bounded, чтобы новый инстанс сразу увидел handoff-токен).
  2. Drain активной P1-транзакции до `2 s`: в штатной ветке выполняются `restore_cpu_defaults()` + `CoolerController::on_disconnected()` + `lightbar.shutdown()` + P0 `ShutdownHandoff` (`set_pwup(false, 0)` + `set_mode_enable(false)` + `FanController::restore_auto()`); при таймауте взводятся **`shutdown_wait_expired = true`** и **`arbiter_epoch += 1`** (необратимый `Lifecycle::ShuttingDown`, отмена всех `NotStarted` и кооперативных не-P0 записей; `InFlight` syscall/I/O не прерываются из userspace; пропуск `restore_cpu_defaults`/`lightbar.shutdown()`): при зависшем **не-EC** домене (помечается `Poisoned`) P0 `ShutdownHandoff` выполняется на единственном `EcExecutor` (под `Ownership::Revoking`, с fallback на raw `set_fans_auto()` при занятом `FanController`); при зависшем самом `EcExecutor` (`D-state` / `ExecMethod`) `Ec` переводится в `Poisoned` **без** запуска второго EC-писателя (Single Writer сохранён; 5-секундный выход в этом случае не гарантируется).
  3. Bounded join всех OS-воркеров (включая `uccd-nvml-init` ≤ `500 ms` строго **после** P0 EC handoff).
  4. `handoff_guard.complete(CpuDomainController::take_unrestored_cpu_defaults())` → снятие `PidLock` с `(dev, ino)` проверкой.

---

## 2. Расширяемость (`v1.1.0` Contracts & Extensibility Core)

### 2.1 Разделение `ucc-dbus` и `ucc-daemon-core` и Универсальный Action API

Чтобы не заморозить закрытый Rust `enum` для будущих плагинов и исключить *confused deputy*, в `ucc-contracts` разделяются два уровня действий: **`CoreCommand`** (строго типизированный встроенный `enum` операций `uccd` в `v1.1.0`) и будущий **`ExtensionAction { id, version, schema, payload }`** (маршрутизируется в `ucc-extension-host`, никогда не разбирается как новая аппаратная команда внутри `uccd`; динамический реестр в `v1.1.0` не реализуется). Также разделяются два типа:
- **`PrivilegeLevel`**: `Read | Control | ManageHardware | ManagePlugins` (в `v1.1.0` `ManagePlugins` зарезервирован и всегда отклоняется с `ActionErrorCode::UnsupportedInVersion`).
- **`CapabilityDescriptor`**: декларативное описание аппаратной возможности.

Граница ответственности:
- **`ucc-dbus` (Transport + OS AuthZ):** парсинг D-Bus / JSON-RPC (`IpcRequest`, разделение `MAX_IPC_REQUEST_BYTES = 256 KiB` и `MAX_IPC_RESPONSE_BYTES = 4 MiB` в `ipc.rs`/`named_pipe.rs`; в текущей реализации `crates/ucc-dbus/src/ipc.rs` унифицировано как `MAX_IPC_FRAME_BYTES = 256 * 1024`), аутентификация клиента через аддитивный метод `Authorizer::check_auth_principal(...) -> Pin<Box<dyn Future<Output = Result<CallerPrincipal, AuthError>> + Send + 'a>>` (с дефолтной реализацией поверх существующего `check_auth` для 100% совместимости моков и переопределением в `PolkitAuthorizer` без повторного `GetConnectionUnixUser`; на Windows — расширение `CallerIdentity` полями `user_sid: Option<String>` и `client_pid: Option<u32>` через `GetTokenInformation(TokenUser)` + `ConvertSidToStringSidW` с `LocalFree` и fail-closed отказом), вычисление требуемого уровня прав через `ActionPayload::required_privilege(&self)` из `ucc-contracts`, выполнение Polkit/SDDL и передача подтверждённого `AuthContext { principal, granted: PrivilegeLevel }` через аддитивные `*_with_ctx` методы `UccdBackend`.
- **`ucc-daemon-core` (`ActionExecutor`):** не вызывает Polkit/SDDL; выполняет defense-in-depth проверку `ctx.granted >= payload.required_privilege()`, доменную валидацию, управление `Lease` и маршрутизацию в контроллеры / `HardwareArbiter`.

```rust
/// Wire-DTO клиента для ExecuteActionJSON (строго НЕ содержит origin / AuthContext — защита от confused deputy).
#[serde(deny_unknown_fields)]
pub struct ActionRequest {
    pub id: ActionId,                       // обязан 1:1 совпадать с payload.action_id() — сверяется ДО авторизации!
    pub schema_version: ContractVersion,    // { major: 1, minor: 1, patch: 0 }
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,    // ключ (quota_principal, idempotency_key), ≤ 128 B ASCII, SHA-256(action_id, payload, lease), LRU 512 / 60s (≤ 64/principal)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,     // post-auth CAS проверка актуальности ревизии профиля/объекта
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,           // 1..=30_000 ms (отсчёт ПОСЛЕ Polkit/SDDL); до старта -> CancelledBeforeExecution, после старта -> OutcomeUnknown
    pub payload: ActionPayload,             // wire-обёртка #[serde(tag = "kind")] { Core(CoreCommand) /* v1.2+: Extension(ExtensionAction) */ }
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<LeaseSpec>,           // опциональный TTL (приоритет всегда назначается сервером!)
}

/// Внутренний конверт, собираемый исключительно в ucc-dbus / ядре из проверенного AuthContext.
pub struct ActionEnvelope {
    pub correlation_id: u64,                // сквозной ID для корреляции IPC -> ActionExecutor -> Tx -> Arbiter -> tracing
    pub request: ActionRequest,
    pub origin: ActionOrigin,               // Dbus { sender, uid }, NamedPipe { principal, sid }, HardwareKey, Internal
    pub auth: AuthContext,                  // { principal, granted: PrivilegeLevel, trust_zone: Zone1Core | Zone2Extension | Zone3UserSession }
    pub session: Option<SessionIdentity>,   // { connection_id, generation, principal } для LeaseManager
}

impl ActionPayload {
    /// Единый источник истины для ucc-dbus (до Polkit/SDDL) и ActionExecutor (defense-in-depth).
    /// Для ApplyProfile / Add|Save|UpdateCustomProfile динамически возвращает ManageHardware,
    /// если сработала любая из 8 привилегированных проверок профиля (ipc.rs:305-380):
    /// 1) odmPowerLimits / TDP, 2) fan.useControl=false, 3) top-level chargingProfile/chargingPriority/
    /// chargeStartThreshold/chargeEndThreshold/chargeType, 4) вложенный charging.*,
    /// 5) cTGP (nvidiaPowerCTRLProfile.cTGPOffset | ctgpOffset | nvidiaCTGPOffset),
    /// 6) fan.manualPumpVoltage, 7) nvidiaDynamicBoostW, 8) cpu.maxTempC.
    pub fn required_privilege(&self) -> PrivilegeLevel { /* ... */ }
}

/// Транспортно-независимый JSON-контракт ответа (на response DTO ЗАПРЕЩЁН deny_unknown_fields;
/// не обещает exactly-once для произвольных аппаратных операций — клиент опирается на idempotency_key и ревизию).
pub enum ActionOutcome {
    Applied { generation: u64, data: serde_json::Value },
    Coalesced { superseded_by: u64 },
    Superseded { superseded_by: u64 },
    CancelledBeforeExecution,
    PartiallyApplied { details: serde_json::Value },
    OutcomeUnknown { correlation_id: u64 },
    Rejected(ActionError),
}

pub struct ActionError {
    pub code: ActionErrorCode, // AuthDenied | ValidationError | QueueFull | LeaseLimitExceeded | UnsupportedSchemaVersion | ReadOnlyPreview | UnsupportedInVersion | StaleRevision (retryable) | IdempotencyConflict | CapabilityUnavailable | SafetyRejected | HardwareUnavailable (retryable)
    pub retryable: bool,
    pub message: String,
}
```
*7-ступенчатый конвейер безопасности и ingress для `ExecuteActionJSON`:* **(1) Pre-auth Parse & Structural Validation** (лимит 256 KiB, глубина JSON `≤ 16`, `schema_version`, формат `idempotency_key` и `deadline_ms` `1..=30_000 ms`, проверка `request.id == request.payload.action_id()`, fast-reject при `ManagePlugins` и `ReadOnlyPreview` **до** Polkit) → **(2) Authentication** (`CallerPrincipal` / `UID` / `Win32 SID` + `TrustZone`) → **(3) Authorization** (Polkit/SDDL по `payload.required_privilege()`; с этой точки стартует отсчёт `deadline_ms`) → **(4) Capability Scope, Idempotency & Post-Auth Revision Check** (дедупликация по `(quota_principal, idempotency_key)` с per-principal квотой `≤ 64`, `SHA-256(action_id, payload, lease)`, статусом `InFlight` и кэшированием только терминальных non-retryable исходов → `expected_revision` CAS) → **(5) Independent Safety Validation** (термозащита, бан `V12`, `PWUP <= 7`, повторный defense-in-depth `ReadOnlyPreview` — **нельзя обойти даже авторизованным клиентом**) → **(6) Resource Arbitration** (`LeaseManager` + `HardwareArbiter`) → **(7) Execution, Readback & Structured Audit** (`correlation_id`). Для Polkit-мутаций (включая `ExecuteActionJSON`) все клиенты (`UccdClient.cpp`, `ucc-desktop`, `ucc-gnome`) используют `35 000 ms` таймаут (при `1.5–3 s` на read-вызовы).

*Политика `ManagePlugins`, `ReadOnlyPreview` и state-dependent действий по ID:*
- **До Polkit/SDDL в `ucc-dbus` (`interface.rs` и `ipc.rs`):** если `payload.required_privilege() == PrivilegeLevel::ManagePlugins`, запрос отклоняется fail-closed (`ActionErrorCode::UnsupportedInVersion`) немедленно, без обращения к Polkit.
- **Централизованная проверка `ReadOnlyPreview`:** все мутирующие `ActionPayload` и `AcquireLease`/`ReleaseLease`/`RegisterPowerRequest` при `ucc_config::is_read_only_preview()` возвращают `ActionErrorCode::ReadOnlyPreview` (маппится в `false` на legacy v1-методах); `GetCapabilitiesJSON`, `GetActiveLeasesJSON` и `GetDiagnosticsJSON` (`PrivilegeLevel::Read`) всегда разрешены; на стороне демона сохраняются in-memory telemetry-исключения `v1.0.0` (`SetSensorDataCollectionStatus`, `SetMonitorHistoryHorizon`, `SetDgpuD0Metrics`), тогда как C++ GUI (`PreviewMode.hpp`) остаётся fail-closed.
- **Явная политика делегирования для действий по ID (`SetActiveProfile`, `SetTempProfile`, `SetStateMap`):** для `Zone 3` сохраняется делегирование `v1.0.0` (`PrivilegeLevel::Control` на активацию встроенных и ранее авторизованных кастомных профилей) с 4 ограничениями: (1) проверяется каноническая модель, её аппаратные эффекты и `expected_revision` (для legacy-методов без `expected_revision` — атомарная валидация под единым снимком `ProfileController`); (2) при импорте старой конфигурации привилегированные поля помечаются **in-memory** (без смены схемы `settings.json` v1) и валидируются до активации; (3) при `auth.trust_zone == TrustZone::Zone2Extension` активация профиля с `profile_requires_manage_hardware == true` отклоняется fail-closed (`ActionErrorCode::AuthDenied`) без явного `ManageHardware`/пользовательского opt-in; (4) `Add/Save/UpdateCustomProfile` с любым из 8 полей требуют `ManageHardware`.

### 2.2 Типизированный Event API (`EventBus`)

`EventBus` закрепляет **4-классовую таксономию событий** (сохраняя `broadcast(256)` + `watch` для существующих потоков `v1.1.0` и задавая семантику для будущей периферии без переделки шины):
- **`State`** *(профиль, питание, СЖО)*: семантика последнего значения (`broadcast(256)` + полный re-sync из `StateStore` при `Lagged`).
- **`Edge`** *(нажатие/отпускание кнопок и клавиш)*: изолированный bounded `mpsc(64)` с `InputEvents::HardwareKey { seq, edge: Tap | Press | Release, code, source, received_at }` — сохранение последовательности и детекция потерь (сброс виртуально нажатых клавиш при overflow/disconnect; никогда не идёт через `broadcast(256)`).
- **`Stream`** *(телеметрия, будущие координаты пера/мыши)*: ограниченный поток (`watch` для телеметрии `v1.1.0`; отдельный ring-buffer Data Plane вне `uccd` в M18).
- **`Safety`** *(перегрев, потеря датчика, `Poisoned`)*: независимая защёлка состояния в `Safety Plane` (не зависит от переполнения очередей).

**1:1 маппинг всех 7 существующих `DbusSignalEvent` (`v1.0.0`):**

| Существующий `DbusSignalEvent` | Целевой `SystemEvent` в `EventBus` |
| --- | --- |
| `ProfileChanged { profile_id, keyboard_profile_id, fan_profile_id }` | `ProfileEvents::Applied { profile_id, keyboard_profile_id, fan_profile_id, generation }` |
| `ModeReapplyPendingChanged { pending }` | `ProfileEvents::ModeReapplyPendingChanged { pending }` |
| `PowerStateChanged { state }` | `PowerEvents::SourceChanged { state }` |
| `PowerPolicyChanged { json }` | `PowerEvents::PolicyChanged { json }` |
| `PowerDeviceStatusChanged { json }` | `PowerEvents::DeviceStatusChanged { json }` |
| `LightbarSettingsChanged { json }` | `LightingEvents::LightbarSettingsChanged { json }` |
| `WaterCoolerStatusChanged { status }` | `DeviceEvents::WaterCoolerStatusChanged { status }` |

Дополнительные внутренние категории: `State` (`DeviceEvents::LidStateChanged { closed }`, `CapabilityEvents::SnapshotUpdated { generation }`), `Edge` (`InputEvents::HardwareKey` в `mpsc(64)`), `Safety` (`ThermalSafety` / `LifecycleEvents` через `watch`/атомарную защёлку, минуя `broadcast(256)`).  
При `RecvError::Lagged(n)` на `State`-канале D-Bus-мост логирует предупреждение и выполняет **re-sync эмит** всех 7 актуальных state-сигналов (`ProfileChanged`, `ModeReapplyPendingChanged`, `PowerStateChanged`, `PowerPolicyChanged`, `PowerDeviceStatusChanged`, `LightbarSettingsChanged` и детерминированной тройки `WaterCoolerStatusChanged`: `connected|disconnected`, `enabled|disabled`, `auto|manual`) из `StateStore`. Для Windows Named Pipe в `v1.1.0` сохраняется request-response (push-нотификации планируются в M17/v1.2).

### 2.3 Динамический `CapabilityRegistry`

Вместо статического набора флагов `CapabilityRegistry` хранит **версионируемый `ArcSwap<CapabilitySnapshot>`** (`contract_version: ContractVersion`, `generation: u64`, `entries: BTreeMap<CapabilityId, CapabilityDescriptor>`), обновляемый при асинхронной инициализации `uccd-nvml-init`, подключении СЖО, смене PRIME/AC или переходе домена в `Degraded` (при `Degraded` соответствующий legacy boolean-геттер возвращает `false`, а детализация причины публикуется в `GetDriverHealthJSON`):
- `CapabilityDescriptor { id, version, domain, supported: bool, availability: Available | Unavailable | Degraded { reason }, constraints: Range { min, max, step, unit } | Enum(Vec<String>) | Bool | Custom(Value), read_only }` (примеры: `cpu.tcc_offset { min: 0, max: 40, unit: "C" }`, `cpu.max_temp_c { min: 80, max: 105, unit: "C" }`, `gpu.dynamic_boost { min: 0, max: 25, unit: "W" }`).
- Все ~20 существующих D-Bus capability-геттеров (`IsDeviceSupported`, `GetCTGPAdjustmentSupported`, `GetNVIDIAPowerCTRL*`, `GetWaterCooler*`, `GetFnLockSupported`, `WebcamSWAvailable`, `ODMProfilesAvailable` и др.) становятся чистыми проекциями `CapabilityRegistry::snapshot()`.

### 2.4 Версионируемые контракты (`ucc-contracts`)

- Новый крейт **`crates/ucc-contracts`** (`#![forbid(unsafe_code)]`, зависимости: `ucc-core`, `serde`, `serde_json`, `thiserror`) с протокольной константой `CONTRACT_VERSION: ContractVersion = ContractVersion::new(1, 1, 0)` (независимой от `[workspace.package] version`, проверяемой `xtask check-versions`).
- **Граница с `ucc-core`:** `ucc-core` сохраняет доменные модели, математику охлаждения, `Legacy*Dto` и каноническую константу `VALID_MODE_BUTTON_ACTIONS` (единый источник истины; дубликаты в `crates/ucc-dbus/src/ipc.rs` и `crates/uccd/src/backend/dbus_impl.rs` удаляются, в `ucc-contracts` — `pub use ucc_core::VALID_MODE_BUTTON_ACTIONS;`); `ucc-contracts` содержит v1.1 контракты (`ActionRequest`/`ActionEnvelope`/`ActionPayload`, `SystemEvent`, `CapabilityDescriptor`, `Lease`, `PrivilegeLevel`, `ContractVersion`) и забирает `FORBIDDEN_PUMP_VOLTAGE_CODE` и `profile_requires_manage_hardware` из `ucc-dbus/src/ipc.rs`.
- **Политика совместимости:** в `1.x` допускаются только аддитивные опциональные поля (`#[serde(default, skip_serializing_if = "Option::is_none")]` на request DTO); на response DTO (`ActionOutcome`, `CapabilitySnapshot`, `LeaseSnapshot`, `DiagnosticsSnapshot`) **`deny_unknown_fields` запрещён** для forward-совместимости клиентов; `major != 1` → отказ `UnsupportedSchemaVersion`; для мутаций `minor > supported` → fail-closed отказ + `#[serde(deny_unknown_fields)]` на `ActionRequest`/`ActionPayload`.
- **Важно (не замораживать непроверенные публичные контракты раньше проверки ядра):** в `v1.1.0` обязательными и стабильными являются внутренние типизированные `CoreCommand` и 130 legacy D-Bus методов; публичный универсальный `ExecuteActionJSON` выпускается со статусом **`experimental` (`v1.1-exp`)** до валидации на всех встроенных функциях UCC, а схемы расширений M17–M19 (`PluginManifest`, `DeviceProviderProtocol`, `UiExtensionSchema`, внешние `InputEvent`) фиксируются только в `ADR-13`.

### 2.5 Независимость ядра и подключение нового оборудования

Ядро `ucc-daemon-core` оперирует абстракциями `CapabilityDescriptor`, `ActionPayload`, `SystemEvent` и будущим протоколом `DeviceProvider`, не хардкодя модели периферии. Новые устройства подключаются через изолированные провайдеры без правки `ProfileTxEngine`, `HardwareArbiter` или `UccdFacade`.

---

## 3. Фундамент будущих расширений *(только проектирование — НЕ реализуется в v1.1.0)*

Все компоненты ниже проектируются в `ADR-13`, но **не реализуются в runtime `v1.1.0`** и не добавляют поддержку сторонней периферии. Архитектура расширений жёстко разделяет **3 области жизни (Scopes)**: (1) **System Scope** (`uccd`, `Device Broker` — работает независимо от входа пользователя), (2) **User Session Scope** (`ucc-session-agent`, `Binding Engine`, `Automation Engine`, `Plugin Host` — привязана к конкретной сессии; корректно отрабатывает `logout`, `lock screen`, смену пользователя, сброс виртуально нажатых клавиш и ограничения Wayland/Windows Session 0), (3) **Extension Scope** (изолированные провайдеры устройств и интеграций).

```mermaid
flowchart LR
    subgraph SysScope["System Scope (root / SYSTEM)"]
        subgraph CoreZone["uccd — Trusted System Core"]
            Arb["HardwareArbiter<br/>(6 Executors + Fencing)"]
            Exec["ActionExecutor<br/>(Independent Safety Gate)"]
            Lease["LeaseManager"]
            CoreKeys["Built-in Hotkeys<br/>(0x00B0)"]
            Bus["EventBus<br/>(State/Edge/Stream/Safety)"]
            Cap["CapabilityRegistry"]
        end
        Broker["Device Broker &amp; Launcher<br/>(v1.2+, narrow system helper)"]
    end

    subgraph UserScope["User Session Scope (unprivileged user)"]
        GUI["ucc-gui (Qt6::Widgets)<br/>Declarative UI Renderer (v1.3+)"]
        Tray["ucc-desktop-tray"]
        Agent["ucc-session-agent<br/>(Win Session 0 input/process bridge)"]
        subgraph ExtHostZone["Optional: ucc-extension-host (v1.2+, 0 when unused)"]
            Sup["Plugin Supervisor<br/>(Wasm/Native/External/Declarative)"]
            Reg["Action &amp; Device Registry"]
            Bind["User Binding Engine"]
            Auto["Automation Engine"]
            UiProv["UI Schema Provider"]
        end
    end

    subgraph ExtScope["Extension Scope (ucc-plugin-runner sandbox, no D-Bus/Pipe access)"]
        Wasm["WASM/WIT &amp; Declarative Plugins"]
        DP["Native Device Provider<br/>(Brokered default / Direct opt-in)"]
        ExtSvc["External Service"]
    end

    CoreKeys --> Bus
    Bus --> Exec
    Exec --> Lease & Arb & Cap
    ExtHostZone <-->|"Restricted Action/Event IPC"| CoreZone
    Broker <-->|"Brokered Access (default)"| Reg
    Broker -.->|"Direct Handle Access (opt-in + kill-group)"| DP
    Wasm & DP & ExtSvc <-->|"Private IPC / Control Plane"| Sup
    Sup --> Reg & Bind & Auto & UiProv
    Bind & Auto --> Reg
    Agent <-->|"Process trigger (allowlist)"| Auto
    UiProv -->|"UiExtensionSchema JSON"| CoreZone
    DP -.->|"High-Freq Input Data Plane<br/>(100-8000 Hz, outside uccd)"| Agent
    GUI <-->|"D-Bus / Named Pipe + UiExtensionSchema"| CoreZone
    Tray <--> CoreZone
    Agent <--> CoreZone
```

| Компонент (проектирование M17–M19) | Назначение, протокол и жизненный цикл | Безопасность и кросс-платформенность Linux / Windows (`ADR-06`) |
| --- | --- | --- |
| **Extension Host & Pluggable Runtimes (`ucc-extension-host`)** *(M17)* | 5-уровневое разделение процессов: `uccd` (системные права: охлаждение/питание/safety), `ucc-session-agent` (сессия), опциональные `ucc-extension-host` (минимальные права: `Plugin Supervisor`, `Device/Action Registry`, `Binding`, `Automation`, `UI Schema Provider`), `ucc-plugin-runner` (песочница недоверенного кода) и `Device Broker` (узкий системный помощник). **0 фоновых процессов**, если расширения не установлены. Сменные **Plugin Runtimes** (design-only в `ADR-13`): **`WasmRuntime`** (Wasmtime/WIT), **`NativeProcessRuntime`**, **`ExternalServiceRuntime`**, **`DeclarativeRuntime`**. | **Запрет обхода Plugin API:** песочница обязана блокировать прямое подключение плагина к системному **и пользовательскому Session D-Bus** (`/run/dbus/system_bus_socket` и `$XDG_RUNTIME_DIR/bus` скрыты в mount/net namespace) и к Windows Named Pipe (`\\.\pipe\ucc-rusted` защищён SACL **`S:(ML;;NW;;;ME)`** + проверкой `!IsTokenRestricted`/integrity ≥ Medium при запуске плагинов в AppContainer/Low-IL). Обновление плагинов (M17+): проверка подписи пакета, атомарная установка и rollback. |
| **Device Provider API (Brokered vs Direct)** *(M17)* | Локальный IPC-протокол `DeviceProviderProtocol` (`Handshake`, `PollTelemetry`, `ExecuteCommand`, `HealthCheck`; схемы не замораживаются в `1.1.0` до первого реального провайдера). Обязательные требования контракта: стабильная идентификация экземпляра устройства (`DeviceInstanceId`), эксклюзивное владение при необходимости, обнаружение возможностей, hotplug и **гарантированная очистка виртуально нажатых клавиш при сбое провайдера**. Два режима: **(1) `Brokered Access` (по умолчанию)**; **(2) `Direct Handle Access` (только opt-in для доверенных высокочастотных провайдеров)**. | **Защита от неуправляемого отзыва FD и FD smuggling:** после передачи FD закрытие копии хоста не отзывает доступ, поэтому отзыв `Direct Handle Access` **обязательно завершает провайдер и все его дочерние процессы** (`cgroup.kill`/`StopUnit` на Linux с seccomp/mount-запретом `SCM_RIGHTS`-передачи наружу; `TerminateJobObject` на Windows без `JOB_OBJECT_LIMIT_BREAKAWAY_OK`). Доступ к firmware update / DFU и чувствительным HID-командам разрешается отдельным явным capability. Жёсткий deny-list: `/dev/uwcc`, `/dev/tuxedo_io`, FIDO2/U2F (`0xF1D0`), boot-клавиатуры. |
| **Universal Input API (Control Plane vs Data Plane)** *(M18)* | В `v1.1.0` работает только встроенный `UwccHotkeyEvent` (`0x00B0`) внутри `uccd`. Для будущей периферии (M18) в `ADR-13` фиксируется строгое разделение: **(1) Control Plane** (низкая частота `≤ 20 Hz` — макропады, кнопки, настройки, бинды, состояние) через `ucc-extension-host`; **(2) High-Frequency Input Data Plane** (высокая частота: графические планшеты `100–300+ Hz`, геймпады `125–1000 Hz`, игровые мыши `125–8000 Hz` — координаты пера, давление, оси, движение) через выделенный локальный ring-buffer/stream в обход очередей `uccd` и D-Bus. | Выделенная очередь ядра `uccd` для встроенного `UwccWmiInputSource` физически изолирована от расширений; для Control Plane плагинов — per-plugin token-bucket `≤ 20 ev/s`. На **Windows** (Session 0) синтез клавиш (`emit_key`) делегируется в `ucc-session-agent` по выделенному server-push/full-duplex каналу с `WTSGetActiveConsoleSessionId()`, сбросом при `WTS_SESSION_LOCK` и Medium-IL UIPI политикой (требует `#[cfg(unix)]`/`#[cfg(windows)]` разделения `crates/ucc-session-agent` перед M18); на Linux — `LinuxUinputEmitter`. |
| **Action Registry** *(M17)* | В `v1.1.0` — статический `ActionExecutor` для встроенных команд; в M17 добавляется динамическая регистрация `plugin.<id>.*` с флагами `allow_from_binding`, `allow_from_automation`, `allow_from_plugin`. | Строгий namespace `plugin.<id>.*`, запрет переопределения core-действий; плагинам **жёстко запрещены** P0 (`Shutdown`/`Suspend`/`Failsafe`), `ManagePlugins`, запись `settings.json` и произвольный `uinput`. |
| **Binding Engine** *(M18)* | Пользовательские бинды/макросы (`InputEvent + condition -> ActionId`) размещаются в **`ucc-extension-host`** (вне привилегированного `ucc-daemon-core`); встроенный аппаратный хоткей `0x00B0` остаётся в ядре `uccd` как критический fallback с 100% обратной совместимостью `modeButton0x00b0Action`. | Max depth = 1 (запрет рекурсии), rate-limit `10 actions/s`, ограничение памяти/CPU процесса `ucc-extension-host`; при исчезновении `plugin.<id>.*` правило переходит в `Inactive { reason: MissingAction }` без влияния на `uccd`. |
| **Automation Engine** *(M19)* | Декларативный движок правил `Trigger + Guard -> Action(Lease)` размещается в **`ucc-extension-host`** (вне критического `ucc-daemon-core`) и действует исключительно через ограниченный Action/Lease IPC `uccd` (запрет записи `settings.json`, обязательный `cooldown_ms`/hysteresis, разрешение конфликтов через серверный `Lease.priority`). | Детектор запуска процессов (`Process` trigger) работает в **`ucc-session-agent`** (решает Linux `hidepid=2` и Windows Session 0) с `PrivilegeLevel::Control` + проверкой активной локальной консоли, rule-driven allowlist-матчингом (без передачи сырых `argv`/`env`), rate-limit `≤ 10 ev/s` на соединение и привязкой всех создаваемых `Lease` к `LeasePriority::Auto (40)` + `SessionBound` на соединение агента. |
| **Declarative UI Extensions** *(M19)* | Pure-JSON контракт `UiExtensionSchema` через аддитивный `GetUiExtensionsJSON() -> s` (авто-разрешён в `PreviewMode.hpp`, + refresh/degraded контракт) строго под `Qt6::Widgets` CPU-raster (`ADR-01`, без QML/Quick/WebEngine/OpenGL/`QPluginLoader`, без пробуждения dGPU D3cold). Pull-on-start гидратация под «0 МБ Qt в фоне». Пререквизит Агента 3 перед M19: рефакторинг навигации `MainWindow` (добавление секций `hardware`/`extensions` вместо захардкоженных индексов). | Нативный маппинг `FluentTheme`: `SectionCard` → `createCard()` + `collapseWhenEmpty()` (с корректным скрытием заголовка карточки), `Toggle` → `FluentToggle`, `IntSlider(min, max, step, unit, commit_mode: OnRelease \| DebouncedMs(150..=2000))` → `QSlider` + `styleSliderRow()` (`isSliderDown()` + фильтр клавиатуры/колеса), `Select` → `createSelector()`, `Readout` → `QLabel#detailValue`. Обязательно: `Qt::PlainText` + экранирование tooltip/mnemonic (`&`), `UiIcon` allowlist enum (`FluentTheme::icon()`), неподделываемый бейдж атрибуции плагина, запрет inline QSS/цветов, привязка только к `plugin.<id>.*`, `busy`+откат+`QSignalBlocker`, disable в `readOnlyPreview`, per-plugin и глобальные лимиты (≤ 32 виджетов/плагин, ≤ 128 всего, ≤ 128B label, ≤ 64 опции). |
| **Изоляция сторонних драйверных провайдеров** *(M17)* | Транспорт без общего сокета: **Linux** — `socketpair(AF_UNIX, SOCK_SEQPACKET \| SOCK_CLOEXEC)` с передачей дочернего FD в `StartTransientUnit` через `StandardInputFileDescriptor` (и немедленным `close()` дочернего FD в `ucc-extension-host`; привилегированные операции `StartTransientUnit`/`StopUnit`/`cgroup.kill` и opt-in `open(O_NOFOLLOW)` для `Direct Handle Access` делегируются строго узкому привилегированному launcher/broker-помощнику без расширения прав самого `ucc-extension-host`), верификация PID/UID через **`SO_PASSCRED` + `SCM_CREDENTIALS`** на `Handshake` (канонический транспорт — без использования root-only `/run/ucc` с правами `0700`; опциональный per-plugin сокет размещается только в выделенном `/run/ucc-plugins/<id>.sock` или `$XDG_RUNTIME_DIR/ucc/plugins/<id>.sock`); **Windows** — персональный Named Pipe (`FILE_FLAG_FIRST_PIPE_INSTANCE \| PIPE_REJECT_REMOTE_CLIENTS`, `max_instances = 1`, SDDL с DACL на SID процесса/AppContainer и SACL **`S:(ML;;NW;;;LW)`** для Low Integrity MIC, проверка `GetNamedPipeClientProcessId`). | 256-bit CSPRNG `CapToken` (не `argv`/`env`): на Linux — по переданному `socketpair` с привязкой к `SCM_CREDENTIALS`, на Windows — out-of-band bootstrap имени пайпа и токена при `CreateProcessAsUser` через унаследованный анонимный `stdin`-пайп (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, одноразовое чтение и закрытие). Anti-TOCTOU под `StartTransientUnit`: доверенный helper `/usr/lib/ucc/ucc-plugin-launcher` (`root:root 0755`) внутри transient-юнита делает `open(O_NOFOLLOW \| O_CLOEXEC)` → проверку Ed25519 / pinned SHA-256 → `fexecve`; 3 сбоя IPC → backoff `1s→30s`, 3 crash/OOM за 5 мин → **`Quarantined`** (снятие только `plugin.unquarantine` с `ManagePlugins`). |

---

## 4. Безопасность и отказоустойчивость

### 4.1 Границы доверия (Trust Boundaries)

| Зона доверия | Компоненты | Привилегии и `unsafe` политика | Входной контроль |
| --- | --- | --- | --- |
| **Zone 0 — Kernel / EC** | `kernel/uwcc-rs`, ACPI/EC `0x1A` | Ring 0 (`GPL-2.0-only`) | Write allowlist, атомарный `uwcc_acpi_ec_rmw`, `PWUP <= 7`, запрет `0x0753`/`0x0762`/`0x07A4`/`0x07A5` (Агент 1) |
| **Zone 1 — Privileged Core** | `uccd`, `ucc-sleep`, `ucc-hardware` (`ucc-daemon-core`, `ucc-config`, `ucc-dbus`, `ucc-hardware`), а в M17+ узкие помощники System Scope `Device Broker` и `ucc-plugin-launcher` | `root` / `SYSTEM`; `ucc-core`/`ucc-contracts`/`ucc-config`/`ucc-daemon-core` — `#![forbid(unsafe_code)]`; `uccd`/`ucc-dbus` — `#![cfg_attr(not(windows), forbid(unsafe_code))]`; `ucc-hardware` — `unsafe` изолирован строго в `ioctl`/FFI/NVML (`ADR-04`) | Валидация схем до `ActionExecutor`, fail-closed auth (`Option<IpcAccessLevel>`), `openat`/`O_NOFOLLOW` конфиги (8 MiB max) |
| **Zone 2a — Extension Host** *(User Session Scope, v1.2+)* | Опциональный `ucc-extension-host` (`Plugin Supervisor`, `Device/Action Registry`, `Binding`, `Automation`, `UI Schema Provider`) | Непривилегированный процесс пользовательской сессии (0 процессов без расширений) | Ограниченный Action/Event IPC к `uccd` (`TrustZone::Zone2Extension`), запрет активации `ManageHardware`-профилей без opt-in |
| **Zone 2b — Extension Sandbox** *(Extension Scope, v1.2+)* | `ucc-plugin-runner` (`WASM`/Native/Declarative) + `External Service` | `StartTransientUnit`/`DynamicUser` + `KillMode=control-group` (Linux) или AppContainer / Low-IL Restricted Token + `JobObject` (`KILL_ON_JOB_CLOSE`, Windows) | `Brokered Access` по умолчанию (`Direct Handle Access` opt-in + kill-group + анти-FD-smuggling), запрет System/Session D-Bus и `\\.\pipe\ucc-rusted`, `SCM_CREDENTIALS`/`GetNamedPipeClientProcessId` + 256-bit CapToken |
| **Zone 3 — User Session** | `ucc-gui`, `ucc-cli`, `ucc-desktop-tray`, `ucc-session-agent` | Обычный пользователь сессии | Polkit (`Read` / `Control` / `ManageHardware`) или Win32 SDDL (`0x0012019b`, `ImpersonateNamedPipeClient` fail-closed) |

**Модель угроз (Threat Model — ключевые векторы и митигации):**
- **TOCTOU (файлы/бинарники/ревизии):** конфиги открываются через `openat` + `O_NOFOLLOW` (`ucc-config`); плагины M17 запускаются через `ucc-plugin-launcher` (`O_NOFOLLOW` + Ed25519/SHA-256 + `fexecve`); мутации профилей проверяют `expected_revision` (CAS) **после** авторизации.
- **Confused Deputy:** wire-DTO `ActionRequest` не содержит `origin` и `lease.priority` (назначаются только сервером); `request.id == payload.action_id()` проверяется до авторизации; независимый слой `Safety Validation` нельзя обойти даже авторизованному клиенту.
- **Replay & IPC Timeout:** опциональный `idempotency_key` (ключ `(quota_principal, idempotency_key)` `≤ 128 B ASCII` + сверка SHA-256 `(action_id, payload)`, bounded LRU 512 / 60 s, проверяется **до** `expected_revision` CAS) предотвращает дублирование и cross-principal утечки.
- **Resource Exhaustion / Multi-Session Conflicts:** `Safety Plane` независим от очередей P1–P4, квоты `Lease` по `UID`/`Win32 SID`, маскирование чужих `Lease` в `GetActiveLeasesJSON()`, проверка активной локальной консоли (`WTSGetActiveConsoleSessionId` / logind active session).
- **Plugin API Bypass & Device Handle Retention *(v1.2+)*:** блокировка System/Session D-Bus и `\\.\pipe\ucc-rusted` (`S:(ML;;NW;;;ME)` + `!IsTokenRestricted`) из песочницы; `Brokered Access` по умолчанию; kill-group revocation + анти-FD-smuggling для `Direct Handle Access`; отдельное capability на DFU/firmware; жёсткий deny-list (`/dev/uwcc`, `/dev/tuxedo_io`, FIDO2 `0xF1D0`, boot-клавиатуры).
- **Supply-Chain, UI Spoofing, Lock-Screen Injection & Data Plane DoS *(v1.2+)*:** Ed25519 / pinned SHA-256 + `fexecve`, `Quarantined` после 3 crash/OOM; `Qt::PlainText`, allowlist `UiIcon`, неподделываемый бейдж атрибуции; сброс виртуальных клавиш при краше провайдера/`logout`/`lock screen`; выделенный bounded High-Freq Data Plane в обход `uccd`/D-Bus.

### 4.2 Формальная семантика отказов и изоляция доменов (Fault Isolation)

Каждый аппаратный домен (`Ec`, `SysfsCpu`, `SysfsDevice`, `Nvml`, `HidLighting`, `BleCooler`) имеет явный конечный статус здоровья в `ObservedState` и диагностике:
`Healthy` (исправен) | `Busy` (выполняется операция) | `Degraded` (часть функций недоступна) | `Unknown` (фактическое состояние железа неизвестно после сбоя readback/rollback/crash) | `Recovering` (идёт верификация/reconcile) | `Unavailable` (устройство отсутствует) | `Poisoned` (дальнейшие операции запрещены из-за зависания/фатального сбоя).

| Сценарий отказа | Состояние домена | Поведение `uccd` и контракт восстановления |
| --- | --- | --- |
| **Сбой NVML / BlueZ / HID / одного контроллера** | `Degraded` (3 сбоя → backoff `1s→30s`) | Остальные домены и `Ec`-воркер продолжают работу; legacy boolean-геттеры отдают `false`, причина в `GetDriverHealthJSON` / `GetDiagnosticsJSON` |
| **Успешная запись в железо + ошибка `ConfigManager` (диск)** | `Recovering → Healthy` или `Unknown` | `PersistOutcome::NotApplied` (до `renameat`) → `TxJournal` rollback (`RolledBack` или `PartiallyApplied`/`Unknown`); `AppliedButDurabilityUnknown` (ошибка `fsync` после `renameat`) → **без отката железа** (флаг диагностики + сверка на старте); `RecoveryRequired` → **без слепого отката**, `Unknown` + `mode_reapply_pending = true` |
| **Невозможен readback или ошибка самого `rollback()`** | `Unknown` / `Degraded` | Домен помечается `Unknown`/`Degraded`, `StateStore.transition_status = Unknown`; восстановление только через явный reconcile + успешный readback |
| **Паника в воркере / IPC-задаче** | `Degraded` (задача прервана) | `catch_unwind` логирует панику с `correlation_id`, освобождает `Permit` и `SessionBound` `Lease`, `uccd` продолжает работу |
| **Зависший `Ec`-воркер (`acpi_evaluate_*` `D-state` удерживает `uwcc_ec_lock` / Win32 `ExecMethod`)** | `Poisoned` | Fencing `arbiter_epoch` (`Ownership::Fenced`), **0** новых не-P0 записей, **без** второго писателя (Single Writer сохранён); `ExecStopPost` ждёт `uwcc_ec_lock` (`S-state`) до `TimeoutStopSec`; опора на firmware/EC failsafe |
| **Падение демона (`SIGKILL`) или потеря питания посреди транзакции** | `Unknown` на старте | На следующем старте `Startup Priming` считывает фактическое состояние EC/sysfs, `settings.json` остаётся консистентным (atomic `openat` + `fsync` + `rename`), `Reconciler` приводит железо к `DesiredState` |

### 4.3 Ограниченные очереди и ресурсы

| Ресурс | Лимит | Политика при исчерпании |
| --- | --- | --- |
| D-Bus `OffloadLane` | `Profile/Charging/Lighting/PowerGpu/Cooler/Display=4`, `Misc=8`; `Read=16` (inline lock-free `StateStore`-геттеры обходят blocking pool; blocking `Read` с sysfs/HID/subprocess остаются в `OffloadLane::Read`) | Таймаут 500 мс → отказ; для `NamedPipeServer` (16 воркеров) — per-PID лимит (`GetNamedPipeClientProcessId` до спауна воркера, max 4) + per-SID квота и резерв 2 слота для `SY`/`BA` после аутентификации первого фрейма |
| `HardwareArbiter` `Safety Plane` + очереди P1–P4 *(per-executor)* | `Safety Plane` (`ThermalSafety`+`Lifecycle`+`Ownership`) = O(1) state; P1=8, P2=32, P3=8, P4=4 | Не зависит от переполнения очередей (`arbiter_epoch` fencing + строгий Single Writer); P1/P2(sliders)/P3 coalescing; P2(non-idempotent) fail-fast; P4 drop |
| `EventBus` broadcast + `watch` | `broadcast(256)` (только state-сигналы) + `watch` (телеметрия) | `Lagged(n)` → D-Bus мост делает re-sync эмит актуальных сигналов из `StateStore` |
| `InputEvent` каналы | Core WMI = 64 (изолирован); per-plugin = token-bucket ≤ 20 ev/s | Drop-on-full с rate-limited warning; плагин не может забить Core WMI |
| Кастомные профили | 64 profiles / 64 fan / 64 keyboard | Отклонение 65-го до записи на диск |
| Конфиги и IPC-фреймы | 8 MiB конфиги (`MAX_CONFIG_FILE_BYTES`); Named Pipe JSON-RPC: входящий запрос **≤ 256 KiB** (глубина JSON ≤ 16 до auth), исходящий ответ демона **≤ 4 MiB** (для 35–64 per-key RGB профилей) | Отказ до парсинга (`.take(limit + 1)`) |
| `Lease` квоты (по `quota_principal` = UID/SID) | `PowerInhibit`: 256 всего / 32 на UID (совместимость `PowerPolicy`); `ProfileOverride` + `TempFanCurves`: 32 всего / 4 на UID + 8 зарезервированных слотов Core (только Zone 1: `Safety`/`HardwareKey`; для Zone 2 `ucc-extension-host` / M19 `AutomationEngine` — отдельная ограниченная квота Zone 2) | Отказ `LeaseLimitExceeded` (защита от multi-connection DoS); в `GetActiveLeasesJSON()` / `GetDiagnosticsJSON()` (принимают `CallerPrincipal` через `check_auth_principal`) полные `conn_id`/`quota_principal` видят только `uid == 0` / `SY`/`BA`, чужие записи маскируются |
| IPC плагинов *(v1.2+, per-plugin)* | Телеметрия ≤ 2 Hz / ≤ 16 KiB, max 4 in-flight, timeout 500 ms, JSON depth ≤ 16, ≤ 10 actions/s | Backpressure / разрыв соединения → backoff/quarantine |

### 4.4 Механизм `Lease` для временных изменений (`LeaseManager`)

`LeaseManager` унифицирует `temp_profile_name`, `temporary_fan_curves` и `RegisterPowerRequest`, сохраняя 100% совместимость с короткоживущими CLI-клиентами и защитой от гонок `NameOwnerChanged` (`M8-REVIEW-19`):

```rust
pub enum LeaseLifetime {
    /// Автоотзыв при on_client_disconnected(conn_id) или истечении TTL (RegisterPowerRequest, AutomationOverride, плагины).
    SessionBound { ttl: Option<Duration> }, // max MAX_LEASE_TTL = 24h, с renew() и revoke() только от owner / root / SYSTEM
    /// Переживает закрытие соединения (100% совместимость для ucc-cli fan apply, SetTempProfile, кнопки 0x00B0).
    ExplicitOrProfileBound { revoke_on_power_state_change: bool },
}

pub struct Lease {
    pub id: LeaseId,
    pub session: SessionIdentity,      // { connection_id, generation: u64, principal } — закрытые/устаревшие поколения всегда отклоняются
    pub quota_principal: QuotaSubject, // Unix UID | Win32 SID | Core (квота не обходится открытием 8 соединений)
    pub resource: LeaseResource,       // ProfileOverride(ProfileId) | TempFanCurves | PowerInhibit(PowerRank)
    pub lifetime: LeaseLifetime,
    pub priority: u8,                  // назначается ТОЛЬКО сервером: Safety=255, HardwareKey=80, User=60, Auto=40, Plugin=20
    pub acquired_seq: u64,
}
```

- **Разрешение конфликтов по типу ресурса:**
  - `ProfileOverride` (объединяет `TempProfile` и будущий `AutomationOverride`) и `TempFanCurves`: **приоритетный стек** с tie-breaker `(priority DESC, is_active_console DESC, acquired_seq DESC)` (активная консоль инжектируется из `uccd` через платформо-независимый `ActiveConsoleProvider`: `logind` на Linux, `WTSGetActiveConsoleSessionId`+`ProcessIdToSessionId` на Windows). Для legacy single-slot API (`SetTempProfile`, `ApplyFanProfiles`/`TempFanCurves`) `ExplicitOrProfileBound` (`User=60`) работает в режиме **upsert** по `(quota_principal, resource_kind)`, а кнопка `0x00B0` (`HardwareKey=80`, `QuotaSubject::Core`) — в своём одиночном слоте; `SetActiveProfile`/`ApplyProfile`/`SetTempProfile("")`/`RevertFanProfiles` (и пользовательский `SetTempProfile` поверх `0x00B0`) отзывают активные `ExplicitOrProfileBound` с `priority <= HardwareKey` **независимо от `conn_id` и `quota_principal`** (не затрагивая `Safety=255`). `revoke_on_power_state_change = true` для `SetTempProfile` и `false` для `ApplyFanProfiles`.
  - `PowerInhibit`: **монотонная агрегация `max(rank)`** (`Ac=3 > TypeC=2 > Bat=1`) с сохранением `ManualPowerMode > PowerInhibit > physical source` (100% паритет с `PowerPolicy::evaluate()`).
- **Детерминированная защита от гонки отключения (без риска вытеснения 1024-записей):** `LeaseManager` хранит `active_sessions: HashMap<ConnId, u64>` и монотонный **`SessionIdentity { connection_id, generation: u64, principal }`** внутри одного владельца состояния. На D-Bus (где нет `on_client_connected`) при первом RPC от `sender` сначала регистрируется `SessionIdentity`, затем выполняется post-register `NameHasOwner` (`interface.rs:1483`): если клиент уже ушёл до регистрации — `NameHasOwner == false` закрывает сессию и отменяет `acquire`, если после — `on_client_disconnected` удаляет `(connection_id, generation)`, и `acquire` детерминированно отклоняется.
- **Семантика TTL при `suspend/resume`, рестарте и multi-session:** TTL считается по монотонному времени бодрствования (`Clock`, пауза при `PrepareForSleep` без остановки процесса, например Windows Modern Standby); при перезапуске демона (включая `ucc-sleep` на Linux) очищаются все in-memory `Lease` (`SessionBound`, `ExplicitOrProfileBound` `ProfileOverride` и `TempFanCurves`), переживают рестарт только профили в `settings.json`; в multi-session приоритет имеет активная локальная консоль (`ActiveConsoleProvider`).

### 4.5 Гарантии независимой работы критических функций UCC

Даже при деградации GUI, BlueZ, NVML или переполнении P2–P4 очередей ядро `uccd` гарантирует:
1. **Аварийную термозащиту (3 контура):** (а) аппаратный failsafe СЖО `!(1..=150) °C || temp_c >= 90 °C → FanSpeed(100) + PumpVoltage::V11` (сброс только при валидном `< 80 °C`, эскалация BLE-записи в P0, бан `PumpVoltage::V12` код `1`); (б) внутренние вентиляторы `CRITICAL_TEMPERATURE_C = 85 °C → speed >= 80%`, `OVERHEAT_TEMPERATURE_C = 90 °C → 100%`; (в) `TemperatureFilter::MIN_ALPHA = 1e-4` с fail-safe `90 °C` при `NaN`/`Inf` + watchdog устаревания телеметрии `> 3 с`.
2. **Чистый EC handoff при shutdown и suspend:** при отзывчивом `EcExecutor` (включая зависание любого не-EC домена) выполняется полная триада **`set_pwup(false, 0)` + `set_mode_enable(false)` + `set_fans_auto()`** в P0 (`ShuttingDown`/`Suspending`) + `ExecStopPost=-/usr/lib/ucc/ucc-hardware --fan-auto` (при зависшем в `D-state` `EcExecutor` — `Ec → Poisoned` с сохранением Single Writer и опорой на firmware/EC failsafe, §1.4, §6.6). Снапшот `/run/ucc/sleep-state.json` записывается `ucc-sleep prepare` до `systemctl stop uccd.service`, сохраняется благодаря **`RuntimeDirectoryPreserve=yes` в обоих юнитах** (`uccd.service`, `uccd-sleep.service` и обоих сервисах `nix/nixos-module.nix` вместе с `RuntimeDirectory = "ucc"`, `RuntimeDirectoryMode = "0700"` и `"/sys/devices"` в `ReadWritePaths` для `uccd-sleep`), и очищается `uccd` после `activate_hardware()`.
3. **Нулевой оверхед будущих расширений в `v1.1.0`:** `ucc-extension-host` и runtime-плагинов в `v1.1.0` не компилируются и не запускаются (**0** фоновых процессов при отсутствии расширений; флаги в `settings.json` до M17 не добавляются).

### 4.6 Наблюдаемость и структурированная диагностика (Observability)

Для диагностики многодоменной архитектуры в `v1.1.0` (M16.5) вводится структурированный read-only срез диагностики, читаемый **строго из снимка `StateStore` и атомарных счётчиков** (**0** дополнительного аппаратного опроса и **0** инициированных UCC обращений к dGPU):
- **Аддитивный метод `GetDiagnosticsJSON() -> s`** (`PrivilegeLevel::Read`, разрешён в `PreviewMode.hpp`, принимает `CallerPrincipal` для маскирования, без `deny_unknown_fields` на ответе): отдаёт состояние 4 ортогональных автоматов (`Lifecycle`, `ThermalSafety`, `Ownership`, `HardwareHealth` всех 6 доменов), текущую/максимальную глубину очередей `HardwareArbiter` P1–P4, P50/P95/P99 латентности IPC и очередей, счётчики отказов/повторных попыток, все 5 метрик свежести (`last_tick_attempt`, `last_valid_temperature`, `last_successful_write`, `last_verified_readback`, `last_device_contact`), состояние `ProfileTxEngine` и `PersistOutcome`, число активных `Lease` и `arbiter_epoch`.
- **Сквозная трассировка и приватность:** каждый IPC-запрос получает `correlation_id`, пробрасываемый через `ActionExecutor → ProfileTxEngine → HardwareArbiter → tracing`; логирование ошибок и деградации защищено rate-limiter'ом и редактирует чувствительные данные/чужие SID/UID.
- **Команды CLI-диагностики (координация с Агентом 3, `ucc-cli`):** `ucc-cli doctor`, `ucc-cli doctor --json`, `ucc-cli diagnostics export`, `ucc-cli health`, `ucc-cli metrics` — строятся поверх `GetDiagnosticsJSON()`, `GetDriverHealthJSON()`, `GetCapabilitiesJSON()` и `GetActiveLeasesJSON()` без добавления фоновой нагрузки.

---

## 5. Инженерное качество

### 5.1 Целевая структура Cargo Workspace и граф разрешённых зависимостей

К текущим 10 крейтам (`Cargo.toml` @ `90c8344`) добавляются **2 внутренних библиотечных крейта** (`ucc-contracts` и `ucc-daemon-core`, оба с `publish = false`, `version/edition/authors/license/rust-version.workspace = true` и `SPDX-License-Identifier: GPL-3.0-or-later`).

**Обязательный пререквизит M16.0 (согласовано с Агентами 1 и 4):**
- В `crates/ucc-hardware/Cargo.toml` (часть уже выполнена Агентом 1 в `9932f6c`: `nix`/`libc` под `cfg(unix)`, опциональный `zbus`, удалён дубль `libloading`, `IoctlError::IoctlFailed` на `std::io::Error`, `cpu/worker.rs:127` закрыт): переключить `default = ["bluez"]` → `default = []`, `bluez = ["dep:zbus"]`, поставить `required-features = ["bluez"]` **только** на `fake_bluez_cooler` (а в `hardware_safety.rs` закрыть `#[cfg(feature = "bluez")]` только тест `t_hw_13` и `FakeBluezObjectManager`, чтобы 8 non-BlueZ safety-тестов всегда выполнялись); в `crates/ucc-lighting/Cargo.toml` — `ucc-hardware = { workspace = true, default-features = false }`; включение `features = ["bluez"]` — **только** в `crates/uccd/Cargo.toml` под `[target.'cfg(target_os = "linux")'.dependencies]`; проверить `default-features = false` для `zbus` и `ksni`.
- В исходниках `crates/ucc-hardware/src/`: вынести все 5 чистых символов (`detect_lct_model`, `select_cooler`, `DiscoveredCooler`, `LctDeviceModel`, `SavedCoolerIdentity`) из `bluez_cooler.rs` в `cooler.rs` (сохраняя реэкспорты для `winrt_cooler.rs` и `crates/ucc-hardware/tests/metrics_and_ble_fuzz_corpus.rs`), а под `#[cfg(feature = "bluez")]` закрыть **оба** `zbus`-типа (`BluezCoolerClient` и `BluezGattSession`); в `ucc-daemon-core` `CoolingController` работает через `zbus`-free `BleTransport` / `set_cooler_connected_state` + `drain_cooler_commands`, инжектируемые из `uccd`.

```mermaid
flowchart TD
    core["ucc-core<br/>(domain models, validation, cooling math)"]
    contracts["ucc-contracts [NEW v1.1]<br/>(Action, Event, Capability, Lease, PrivilegeLevel)"]
    config["ucc-config<br/>(atomic openat persistence, import)"]
    hw["ucc-hardware<br/>(PlatformBackend, Sysfs, uwcc, cooler, NVML)<br/>feature: bluez (zbus)"]
    light["ucc-lighting<br/>(HID/EC keyboard & lightbar)"]
    dbus["ucc-dbus<br/>(zbus interface, Polkit, Named Pipe, JSON-RPC)"]
    dcore["ucc-daemon-core [NEW v1.1]<br/>(7 Controllers, StateStore, Arbiter, ProfileTxEngine, LeaseManager)"]
    uccd["uccd<br/>(UccdFacade, orchestrator, binaries: uccd/ucc-sleep/ucc-hardware/ucc-import-check)"]
    cli["ucc-cli"]
    desk["ucc-desktop"]
    sess["ucc-session-agent"]
    xtask["xtask"]

    contracts --> core
    config --> core
    hw --> core
    light --> core
    light --> hw
    dbus --> core
    dbus --> contracts
    dcore --> core
    dcore --> contracts
    dcore --> config
    dcore --> hw
    dcore --> light
    uccd --> core
    uccd --> contracts
    uccd --> dcore
    uccd --> dbus
    uccd --> config
    uccd --> hw
    uccd --> light
    cli --> dbus
    desk --> dbus
    desk --> config
    sess --> dbus
    sess --> config
    xtask --> cli
    xtask --> config
```

**Запрещённые зависимости (проверяются гибридным `xtask arch-check` после `cargo fetch --locked` в `build.yml`/`release.yml`):**
- `cargo metadata --format-version 1 --locked --offline` проверяет состав workspace, `forbid(unsafe_code)` на всех `lib`/`bin` корнях, отсутствие `tokio/full` и `async-io`.
- Per-crate `cargo tree -p <crate> --target <triple> --edges normal --locked --offline --prefix none --format "{p}"` по всем 3 таргетам `deny.toml` (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-pc-windows-msvc`) проверяет реальные target-specific feature-графы (на Windows для `ucc-hardware`/`ucc-lighting`/`ucc-daemon-core` — отсутствие `nix`/`libc`/`zbus`; на Linux — также `ucc-hardware --features bluez` без `async-io` и верхних крейтов):
  - `ucc-core` и `ucc-contracts` не зависят от `tokio`, `zbus`, `nix`, `ucc-hardware`, `ucc-dbus`;
  - `ucc-daemon-core` не зависит от `zbus` и `ucc-dbus`;
  - `ucc-hardware` и `ucc-lighting` не зависят от `ucc-config`, `ucc-dbus`, `ucc-daemon-core`;
  - `ucc-cli`, `ucc-desktop`, `ucc-session-agent` не зависят от `ucc-hardware` и `ucc-daemon-core`.
- Поэтапное включение правил `xtask arch-check` (флаги включаются строго в соответствующих PR для чистого `git revert`): **M16.0** (существующие крейты + `ucc-hardware --no-default-features`) → **M16.1** (`REQUIRE_M16_CRATES`, ориентир `≤ 800` non-test physical LOC) → **M16.2** (`REQUIRE_EC_ARBITER`: `0` прямых `PlatformBackend::set_*` в `crates/uccd/src/`) → **M16.5** (`REQUIRE_UCCD_FACADE`: `≤ 12` полей, `0` `Mutex`/`RwLock`, `--strict`).
- В `deny.toml` (v2 синтаксис) добавляется запрет `async-io`: `{ crate = "async-io", reason = "Use zbus with tokio backend only", use-instead = "tokio" }` и таргет `"x86_64-pc-windows-msvc"` в `[graph].targets`; `xtask arch-check` проверяет реальные target-specific feature-графы для каждого поддерживаемого target (а не только `--no-default-features`).

**Официальные уровни кроссплатформенной поддержки (чтобы не путать сборку библиотек с полной поддержкой ОС):**
`L1` (переносимая логика) → `L2` (нативная компиляция) → `L3` (IPC и системная служба) → `L4` (работоспособный GUI) → `L5` (проверенное физическое железо) → `L6` (полная релизная поддержка). На срезе `07ef0c6` Linux находится на `L5` (`L6` после HIL-приёмки и тега `v1.0.0`), а Windows CI подтверждает `L1/L2` для 3 крейтов (`ucc-core`/`ucc-config`/`ucc-dbus`) с расширением до `L2` на 7 библиотечных крейтов в `v1.1.0` (`L3` для `uccd` — пост-M16).

### 5.2 Архитектурные инварианты

1. **Строгий `unsafe`-контроль:** `#![forbid(unsafe_code)]` в `ucc-core`, `ucc-contracts`, `ucc-config`, `ucc-daemon-core`, `xtask`; `#![cfg_attr(not(windows), forbid(unsafe_code))]` в `ucc-dbus` и `uccd`; в `ucc-hardware` `unsafe` изолирован в `ioctl`/FFI/NVML (`ADR-04`).
2. **Единая точка записи в железо:** ни один модуль `ucc-daemon-core` не вызывает `PlatformBackend::set_*` в обход `HardwareArbiter` (приватное поле `platform` + scoped-выполнение `FanController` + раздельные EC-шаги `LightingController` на `EcExecutor`).
3. **Lock-free `Read` RPC с Read-Your-Writes:** все `StateStore`-геттеры (`GetCpuPowerValuesJSON`, `GetDGpuInfoValuesJSON`, `GetFanDataCPU/GPU1/GPU2`, `GetSystemInfoJSON`, `GetDriverHealthJSON`, `GetPowerPolicyJSON`, `GetActiveProfileJSON`, `GetSettingsJSON`, `GetCapabilitiesJSON`, `GetActiveLeasesJSON`, `GetDiagnosticsJSON`) загружают неизменяемый снимок `StateStore`/`CapabilityRegistry` за O(1) без синхронного EC I/O (сериализация JSON — `O(payload_size)`), а все P1/P2 мутации обновляют `ObservedState`/`AppliedState` до возврата ответа; blocking `Read` RPC с sysfs/HID/subprocess I/O остаются на `OffloadLane::Read` до миграции на `StateStore`.
4. **Запрет `let _ =` на критичных путях** (EC, rollback, persistence, lifecycle).
5. **Архитектурные инварианты первичны, LOC — вспомогательный ориентир:** главные критерии качества — эксклюзивное владение состоянием, ацикличный DAG зависимостей, строгий Single Writer, `0` бизнес-мьютексов в `UccdFacade` и проверяемые контракты отказов. Метрики `≤ 800` non-test physical LOC на файл в `ucc-daemon-core` и `≤ 12` полей в `UccdFacade` используются в `xtask arch-check` как вспомогательные эвристики против возврата God Object (не допускается формальная нарезка файлов без изоляции ответственности).
6. **100% обратная совместимость D-Bus API:** все 130 методов и 7 сигналов `v1.0.0` на `/com/uniwill/uccd` и `/de/uniwill/uccd` неизменны; 4 аддитивных метода v1.1 (`GetCapabilitiesJSON`, `ExecuteActionJSON`, `GetActiveLeasesJSON`, `GetDiagnosticsJSON`) проверяются через `contract_tests::introspection_and_auth` (`docs/rust/execution/dbus-status.json`) и утилиту экспорта `dbus_introspection_parity.rs` (superset-совместимость).

### 5.3 Стратегия инкрементальной миграции (Strangler Fig — 1:1 с Roadmap M16)

Рефакторинг выполняется **7 последовательными PR-этапами (`M16.0`–`M16.6`)**, без циклических зависимостей и без «большого взрыва»:
- **M16.0 (ADR + Guardrails):** фиксация `v1.0.0` baseline и поведенческих контрактов, публикация `ADR-07` — `ADR-13`, матрицы гарантий бэкендов (`uwcc`/`tuxedo_io`/`windows_wmi`) и Threat Model (TLA+ опционально), Unix/feature-гейтинг `nix`/`libc`/`zbus` в `crates/ucc-hardware` (Cargo + исходники `ioctl.rs`/`traits.rs`/`cpu/worker.rs`/`bluez_cooler`) и `ucc-lighting` (`default-features = false`), добавление `-p ucc-hardware -p ucc-lighting` в `windows-check.yml`, внедрение поэтапного `xtask arch-check` (+ `cargo fetch --locked` и `cargo check -p ucc-hardware --no-default-features --locked`) в `build.yml`/`release.yml`, обновление `deny.toml` (v2 `{ crate = "async-io" }`, `x86_64-pc-windows-msvc`) и полный паритет `nix/nixos-module.nix` (`RuntimeDirectoryPreserve = "yes"` для обоих юнитов, `RuntimeDirectory = "ucc"`/`"0700"`, `ReadWritePaths = [ "/run/ucc" "/sys/devices" ]` для `uccd-sleep`, выравнивание `after` + ревизия `ExecStartPre = uccd --stop`).
- **M16.1 (`ucc-contracts` + `ucc-daemon-core` + `StateStore` + `LeaseManager`):** создание обоих крейтов (с `[lints.rust] unexpected_cfgs = { level = "warn", check-cfg = ['cfg(loom)'] }` в `ucc-daemon-core/Cargo.toml`), добавление `-p ucc-contracts -p ucc-daemon-core` в `windows-check.yml` (cross-check, MSVC clippy, `cargo test`), промоут `arc-swap` (`1.9.3`) в `[workspace.dependencies]`, расширение `CallerIdentity` Win32 `TokenUser` SID в `named_pipe.rs`, ввод `StateStore` (с 5 метриками свежести и `Observation<T>`), аддитивного `ConfigManager::save_with_outcome` (`PersistOutcome`), разделения `MAX_IPC_REQUEST_BYTES`/`MAX_IPC_RESPONSE_BYTES` в `ucc-dbus` (в текущей реализации `crates/ucc-dbus/src/ipc.rs` унифицировано как `MAX_IPC_FRAME_BYTES = 256 * 1024`) и изолированного `LeaseManager` (`SessionIdentity`), добавление опционального `read_ec_live_snapshot()` в `PlatformBackend`, расширение **`poll_telemetry_once()`** сбором live EC-полей + Startup Priming + Write-Through.
- **M16.2 (`HardwareArbiter` + `LifecycleCoordinator`):** синхронный `HardwareArbiter` (P0–P4, per-domain workers, `DomainMask`, `arbiter_epoch` fencing, строгий Single Writer), переключение `TuxedoIoBackend::new` → `TuxedoIoBackend::with_sysfs(dev, Some(dmi), Arc::clone(sysfs))` в `crates/uccd/src/backend.rs:185` и `LifecycleCoordinator` (`sleep_state.rs` остаётся в `crates/uccd` за `SleepStateProvider`). **Инвариант безопасности промежуточных этапов (P0-08, compile-time):** в `M16.2` сырое поле `platform` удаляется из `LiveUccdBackend` и инкапсулируется приватным внутри `HardwareArbiter`/`EcExecutor`; все неперенесённые EC-записи (`profile_tx.rs`, `display_gpu.rs`, `dbus_impl.rs`, `cooling.rs`, `lighting_power.rs`, `backend.rs`) в этом же PR переводятся на временный мост `ArbiterHandle`, и включается `xtask arch-check` (`REQUIRE_EC_ARBITER`: `0` прямых `PlatformBackend::set_*` в `uccd`). Остальные 5 исполнителей забирают эксклюзивное владение атомарно при активации домена.
- **M16.3 (6 доменных контроллеров):** поочерёдный перенос `TelemetryStore` (переключение `StateStore`-геттеров `Get*JSON` на inline lock-free `ObservedState`), `LightingController`, `CpuDomainController` (замена `nix::libc::EBUSY` в `cpu.rs:448,613` на `ErrorKind::ResourceBusy`), `DisplayDeviceController` (`lid.rs` переносится в `ucc-daemon-core` с реэкспортом `pub use ucc_daemon_core::lid::*;` в `crates/uccd/src/lid.rs`), `CoolingController` (`run_water_cooler_ble_loop` остаётся в `crates/uccd/src/orchestrator.rs`, устранение обходов `cooling.rs:761–769` для `sensor_invalid`/`CoolerMode::Manual`, перевод `temporary_fan_curves` на `LeaseManager`) и `PowerThermalController` (перевод `RegisterPowerRequest` на `LeaseManager`, зарядка батареи, NVML/cTGP/DB). Переходный мост до M16.4: `LightingController` и `PowerThermalController` инкрементируют `StateStore` ревизии (`lighting_gen`, `charging_gen`, `gpu_ctgp_gen`), а `profile_tx.rs` читает их вместо локальных `*_write_seq`.
- **M16.4 (`ProfileController` + `ProfileTxEngine` FSM):** переписывание `profile_tx.rs` (2 564 LOC) на формальный FSM + `TxStep` (`OdmTdpStep` и др.) + `TxJournal`, перевод `temp_profile_name` на `LeaseManager` (`ExplicitOrProfileBound`), удаление `hw_reconcile_lock`, 6 `*_write_seq` и 4 `in_flight_*_baselines`.
- **M16.5 (`ActionExecutor` + `EventBus` + `CapabilityRegistry` + `UccdFacade`):** унификация мутаций (динамический `ActionPayload::required_privilege`, `ReadOnlyPreview` / `ManagePlugins` проверки), 1:1 маппинг 7 сигналов + `watch` для телеметрии, аддитивные `GetCapabilitiesJSON`/`ExecuteActionJSON`/`GetActiveLeasesJSON`/`GetDiagnosticsJSON`, сжатие `LiveUccdBackend` в `UccdFacade` (`≤ 12` полей, с сохранением `pub type LiveUccdBackend = UccdFacade;` и реэкспорта `DbusSignalEvent` в `crates/uccd/src/lib.rs`, обновлением `UccdProxy`, `crates/uccd/examples/interop_daemon.rs` с 5s shutdown timeout и опциональными CLI-командами `ucc-cli doctor/health/metrics`); подключение `NamedPipeServer` к `UccdFacade` в `crates/uccd/src/main.rs` (`#[cfg(windows)]`) остаётся опциональным за `windows_service::run_windows_service` + `stop_flag` (в v1.1.0 базовый минимум — библиотечный `ipc.rs`/`named_pipe.rs` с Win32 `TokenUser` SID).
- **M16.6 (Верификация, HIL и Release Engineering):** `loom` `0.7` (nightly на `1.99.1`), барьерные тесты с `ucc_hardware::Clock`/`MockClock` и `tokio` `test-util`, 2-уровневый Fault Injection, `proptest` `1.11` (`FileFailurePersistence::Off`), реальные межпроцессные тесты (`Real Multi-Process`), nightly `cargo-fuzz`, изолированный `soak_rss`, release-gate `cargo-mutants` (включая модули авторизации и термобезопасности), тесты upgrade/downgrade `v1.0.0 ↔ v1.1.0` и прохождение всех HIL + Release Gates (§5.5).

**Инварианты промежуточных коммитов и стратегия отката:** на каждом PR `M16.0`–`M16.6` неизменны on-disk схемы `settings.json` и `/run/ucc/sleep-state.json` (v1), D-Bus/Named Pipe контракт (130 методов + 7 сигналов) и публичные реэкспорты `crates/uccd/src/lib.rs` (`LiveUccdBackend`, `UccdDependencies`, `DbusSignalEvent`, `LidController`, `SleepStateStore`). Откат любого этапа `M16.k` выполняется стандартным `git revert` в обратном порядке (`M16.6 → M16.0`, вместе с соответствующим флагом `xtask arch-check`) без миграции пользовательских данных; при откате `M16.5` синхронно откатываются `docs/rust/execution/dbus-status.json` и потребители 4 новых методов (или используется graceful fallback на `UnknownMethod`).

### 5.4 Тестирование: Конкурентность, Fault Injection, Property и Mutation

| Метод верификации | Инструмент и интеграция в CI | Область покрытия |
| --- | --- | --- |
| **Детерминированные тесты конкурентности** | 1. `loom = { version = "0.7", default-features = false }` в `[target.'cfg(loom)'.dev-dependencies]` + `[lints.rust] unexpected_cfgs = { level = "warn", check-cfg = ['cfg(loom)'] }` в `ucc-daemon-core/Cargo.toml` (отдельный nightly job на Rust `1.99.1` с `RUSTFLAGS="--cfg loom"`, т.к. `generator 0.8.12` требует Rust 1.95 > MSRV 1.89).<br/>2. Управляемые барьеры (`Barrier`/`Condvar`) + существующий `ucc_hardware::Clock`/`MockClock` и `tokio = { workspace = true, features = ["test-util"] }` (только в `[dev-dependencies]`) в PR CI. | `loom`: строго малые `std::sync` примитивы (`LeaseManager` session disconnect/acquire race & quota enforcement, priority-gate арбитра — **без** `ArcSwap`/`tokio`).<br/>Барьеры + `MockClock`: `StateStore`, `ProfileTxEngine` FSM, `suspend vs fan-tick`, `temp_profile vs reconcile`, `shutdown vs in-flight tx`. |
| **Формальная верификация (TLA+ / PlusCal, опционально)** | Применяется точечно (`HardwareArbiter` / `ProfileTransaction` / `Lifecycle`) только там, где инвариант нельзя убедительно подтвердить простой моделью владения и детерминированными тестами (**0** runtime-зависимостей, не обязательный бюрократический барьер). | Проверка наиболее сложных safety/liveness-инвариантов (fencing, Single Writer, partial rollback) при необходимости. |
| **Fault Injection (2 уровня)** | 1. Unit-матрица `FaultyTxStep` внутри `ucc-daemon-core` (`baseline_err`, `apply_err`, `readback_mismatch`, `rollback_err`, `timeout`, `unsupported`).<br/>2. Программируемые per-op инжекторы в `MockPlatformBackend`/`MockSysfs` (`ucc-hardware`, без зависимости от `ucc-daemon-core`), сохраняя `fault_matrix.rs`. | Полный перебор сбоев на каждом шаге транзакции: при успешном откате `AppliedState == hardware_state` и `TxJournal` откатан; при отказе `rollback`/`readback` домен гарантированно переходит в `Unknown`/`Degraded` + `mode_reapply_pending = true` (без ложного «успеха»). |
| **Property-Based Testing** | Сохранить существующие zero-dep property-тесты в `crates/ucc-core/tests/` (`property_invariants.rs`, `power_policy_properties.rs`, `cpu_and_cooling_properties.rs`); добавить `proptest = { version = "1.11", default-features = false, features = ["std"] }` только в `[dev-dependencies]` `ucc-daemon-core` с `FileFailurePersistence::Off` (чтобы offline `PKGBUILD` `check()` не писал в read-only дерево исходников; проверка `cargo deny --locked check`, MSRV 1.89 и размера `make dist` tarball). | Автоматический shrinking stateful-последовательностей `ApplyProfile` / `AcquireLease` / `Disconnect` / `Suspend` / `PowerSourceChanged`: 0 утечек `Lease`, консистентность `Desired`/`Applied`/`Observed`. |
| **Mutation Testing** | Планируемый отдельный workflow `.github/workflows/nightly-mutants.yml` (planned, `schedule` + `workflow_dispatch`): `cargo mutants -p ucc-daemon-core --lib --cargo-arg=--locked -f crates/ucc-daemon-core/src/tx.rs -f crates/ucc-daemon-core/src/arbiter.rs -f crates/ucc-daemon-core/src/lease.rs -f crates/ucc-daemon-core/src/controllers.rs --timeout 60` (+ `crates/ucc-contracts/src/action.rs` `required_privilege`). | Формула `caught / (caught + missed) ≥ 85%` по `mutants.out/outcomes.json` с **прозрачным отчётом по skipped / excluded / timed-out мутантам** и **0 необъяснённых выживших мутантов** в проверках авторизации, термобезопасности и транзакционного восстановления — **release-gate перед тегом `v1.1.0`** (любое увеличение таймаута в тестах обязано сопровождаться разбором первопричины). |
| **Межпроцессные тесты (Real Multi-Process)** | Отдельный интеграционный сьют, запускающий **настоящие независимые OS-процессы** `uccd` (не два инстанса в одном процессе). | 2 экземпляра `uccd` → ровно 1 владелец оборудования; `SIGKILL` & restart; возобновление устаревшего исполнителя (`fencing`); потеря IPC-ответа + безопасный ретрай; обрыв клиента при выдаче `Lease`; насыщение очередей при живом `Safety Plane`; повреждённый `settings.json`; ошибка `rollback`. |
| **Fuzzing & Upgrade/Downgrade** | Nightly `cargo-fuzz` (libFuzzer) на парсерах `ucc-dbus` JSON-RPC, `ucc-contracts` `ActionRequest`, `ucc-config` (`settings.json`/`sleep-state.json`) и будущих схемах расширений; тесты чистой установки, обновления `v1.0.0 → v1.1.0` и отката `v1.1.0 → v1.0.0`. | 0 паник/OOM на некорректном/глубоко вложенном вводе; 100% сохранность пользовательских профилей при upgrade/downgrade; release-инжиниринг: SBOM, подпись релизов и provenance (Агент 4). |
| **Architecture Guardrails** | `cargo deny --locked check` + `cargo run -p xtask --locked -- arch-check` в `build.yml` (`rust-primary`) и `release.yml` (< 2 с). | Запрещённые рёбра графа, отсутствие `tokio/full` и `async-io`, `forbid(unsafe_code)`, `≤ 800 LOC` в `ucc-daemon-core`, `0` `Mutex`/`RwLock` в `UccdFacade`. |

### 5.5 Измеримые бюджеты производительности, методика сравнения и аппаратная приёмка (HIL)

| Метрика | Целевой порог (`v1.1.0`) | Способ измерения |
| --- | --- | --- |
| In-process латентность inline lock-free `UccdFacade` `Read` RPC (`GetCpuPowerValuesJSON`, `GetDGpuInfoValuesJSON`, `GetFanDataCPU/GPU1/GPU2`, `GetSystemInfoJSON`, `GetDriverHealthJSON`, `GetPowerPolicyJSON`) | **`p99 < 1 ms`** и строго **`0`** вызовов `PlatformBackend::read_*` на запрос (private D-Bus round-trip без Polkit: `p99 < 10 ms` информационно) | Benchmark-тест в `uccd` с `MockPlatformBackend` под нагрузкой P1/P2 |
| Реакция P0 EC handoff (`shutdown` / `on_system_suspend`) | **`< 250 ms`** после drain budget (`< 2.5 s` total) при зависшем не-EC домене (NVML/BlueZ/HID/sysfs) или очереди EC. Для прерываемых userspace-операций: выход в пределах `ShutdownBudget = 5 s`. Для блокирующего Linux kernel `D-state` (`acpi_evaluate_*` удерживает `uwcc_ec_lock`) и синхронного Windows `IWbemServices::ExecMethod` (`windows_wmi.rs:1375`, не ограничен `WBEM_NEXT_TIMEOUT_MS`): перевод `Ec` в `Poisoned` без создания второго писателя, **без** гарантии 5-секундного выхода (и с оговоркой, что `ExecStopPost` ждёт `uwcc_ec_lock` до `TimeoutStopSec`; опора на firmware/EC failsafe) | Интеграционный тест с барьерами в `MockPlatformBackend` / `MockSysfs` |
| Память (PSS / RSS и утечки) | **Сравнительный бюджет относительно `v1.0.0`:** без необоснованного роста PSS (ориентир дельты RSS **`≤ +2 MiB`** vs `v1.0.0`), отдельный контроль утечек — дрейф `VmRSS` на тиках `2 000 → 10 000` (`MockClock`) **`≤ max(2%, 512 KiB)`** + `0` активных `Lease` после отключения клиентов | Изолированный soak-тест `soak_rss` + A/B-замер `smaps_rollup` (`v1.0.0` vs `v1.1.0`) |
| CPU, latency, wakeups, battery, dGPU | **Сравнительные и абсолютные ориентиры:** idle CPU не хуже `v1.0.0` baseline; D-Bus latency (`P50/P95/P99`); hardware latency отдельно по каждому исполнителю + ограничение задержки `FanControlTick`; без необоснованного роста idle wakeups и расхода батареи vs `v1.0.0`; **0** пробуждений dGPU D3cold по вине UCC; **0** фоновых процессов расширений без установленных плагинов | **5-уровневые ворота:** `PR Gate` (fmt/clippy/unit/contract/arch-check) → `Nightly Gate` (fuzz/mutants/loom/stress/faults) → `Platform Gate` (Linux/Windows/пакеты) → `Hardware Gate` (HIL) → `Release Gate` (install/upgrade/rollback/SBOM/подпись/provenance) |
| Размер и чистота `UccdFacade` | **`≤ 12` полей**, **`0` `Mutex`/`RwLock`** бизнес-состояния; каждый файл `ucc-daemon-core` **`≤ 800` non-test physical LOC** | Автоматически в `xtask arch-check` |
| Совместимость и регрессии | **0 поведенческих регрессий** в 995+ Rust-тестах (допускается точечная адаптация white-box вызовов `prime_read_only()`/`poll_telemetry_once()` в `a2_backend_regressions.rs`, `uwcc_backend_integration.rs` и `daemon_integration/power_reconciliation.rs`), **100%** superset `contract_tests::introspection_and_auth` (`dbus-status.json`), **100%** CTest `ucc-gui` & `test_rust_uccd_interop` | `build.yml` + `windows-check.yml` + `nix.yml` |

**Обязательные Hardware-in-the-Loop (HIL) Release Gates перед тегом `v1.1.0` (физический ноутбук + СЖО):**
1. **72 часа** непрерывной работы (soak) без утечек памяти/FD и без деградации очередей.
2. **100 циклов `suspend/resume`** (проверка `ucc-sleep`, `RuntimeDirectoryPreserve=yes`, восстановления `fans_auto` и `Startup Priming`).
3. **100 переключений `AC/BAT`** и **1 000 переключений профилей** без рассинхронизации `Desired/Applied/Observed`.
4. **Аварийное завершение (`SIGKILL`) и имитация потери питания** с проверкой восстановления состояния при перезапуске.
5. **Проверка dGPU `D3cold`** на реальном железе (0 пробуждений от P4-телеметрии и `GetDiagnosticsJSON()`).
6. **Аппаратный замер температур, оборотов вентиляторов и СЖО**, а также A/B-сравнение CPU, RAM, PSS, энергопотребления и wakeups с `v1.0.0`.

---

## 6. Документация, ADR, согласование с агентами и Roadmap M16

### 6.1 Согласование контрактов с Агентами 1, 3 и 4

| Зона / Агент | Согласованные требования и обязательства для `v1.1.0` |
| --- | --- |
| **Агент 1** (`kernel/uwcc-rs`, `ucc-hardware`, `ucc-lighting`) *(ACK_M16)* | 1. Сигнатуры `PlatformBackend` (`read/set_tcc_offset`, `read/set_dynamic_boost_watts`, `read_pmsc_mode`, `poll_wmi_event`), `Sysfs`, `FanController`, `CoolerController` и `LightingTransport` остаются **без breaking changes**. 2. Пререквизит M16.0: `default = []`, `bluez = ["dep:zbus"]`, Unix-гейтинг `nix`/`libc` в `ucc-hardware` (Cargo + исходники `ioctl.rs`/`traits.rs`/`cpu/worker.rs`/`bluez_cooler` + чистые типы для `winrt_cooler.rs`) и `default-features = false` в `ucc-lighting`. 3. Опциональный `read_ec_live_snapshot(&self, is_cancelled)` с `Option<T>`-полями (partial-failure tolerant; `UWCC_IOC_EC_READ_BATCH` в `kernel/uwcc-rs` — опционально аддитивно позже). 4. Программируемые per-op инжекторы отказов в `MockPlatformBackend` / `MockSysfs`. |
| **Агент 3** (`ucc-gui`, `libucc-dbus`, `ucc-desktop`, `ucc-session-agent`, `ucc-cli`, `ucc-gnome`) *(ACK_M16)* | 1. **Нулевые breaking changes** для всех 130 методов и 7 сигналов на `/com/uniwill/uccd` и `/de/uniwill/uccd` (`UccdClient.cpp`, `ProfileManager`, `Dashboard`, `ucc-desktop-tray`, `ucc-session-agent`, `ucc-cli`). 2. 4 аддитивных метода v1.1: `GetCapabilitiesJSON() -> s` (`Read`), `GetActiveLeasesJSON() -> s` (`Read`, совместим с `PreviewMode.hpp`), `GetDiagnosticsJSON() -> s` (`Read`, 0 пробуждений dGPU), `ExecuteActionJSON(s) -> s` (динамический `PrivilegeLevel` до Polkit/SDDL, fail-closed для `ManagePlugins` и `ReadOnlyPreview`) с обновлением `docs/rust/execution/dbus-status.json` (`contract_tests::introspection_and_auth`) и `ipc.rs`. 3. Гарантия *Read-Your-Writes* + `Startup Priming` для `tccSupported`/`mux` и `ExplicitOrProfileBound` (upsert) lease для `ucc-cli fan apply` / `SetTempProfile`. 4. **Таймауты и декомпозиция GUI:** `35 000 ms` Polkit-таймаут для `ExecuteActionJSON` в `UccdClient.cpp::methodTimeoutMs()` и разделение read/write таймаутов (`1.5–3s`/`35s`) в `ucc-desktop` и `ucc-gnome`. Декомпозиция `MainWindow.cpp` (4 485 LOC, 10 разделов: `Overview`, `Profiles`, `Cooler`/`Watercool`, `Monitor`, `Lighting`, `Power & Devices`, `Battery & Processes`, `Experimental`, `About` с сохранением `objectName` и миграцией `tests/test_gui_audit/*` на `PageId`) в Application Shell + `Page Registry` выполняется как **pre-M19 этап** (не блокирует ядро `v1.1.0`; `Declarative UI Extensions` в M19 — строго `Qt6::Widgets` + `FluentTheme`). |
| **Агент 4** (`Cargo.toml`, `deny.toml`, CI, `xtask`, packaging) *(ACK_M16)* | 1. Новые `ucc-contracts` и `ucc-daemon-core` наследуют `[workspace.package]`, `publish = false`, строгий `SPDX: GPL-3.0-or-later` (`::error::`); `arc-swap` (`1.9.3`) в `[workspace.dependencies]`; `proptest` `1.11` (`default-features = false, features = ["std"]`, `FileFailurePersistence::Off`); `loom` `0.7` под `cfg(loom)` с `check-cfg = ['cfg(loom)']` (nightly на `1.99.1`). 2. `deny.toml` (v2): `"x86_64-pc-windows-msvc"` в `[graph].targets` и `{ crate = "async-io", use-instead = "tokio" }` в `[bans].deny`. 3. CI: гибридный поэтапный `xtask arch-check` (+ `cargo fetch --locked` и `cargo check -p ucc-hardware --no-default-features`) в `build.yml`/`release.yml`, поэтапный `windows-check.yml` (M16.0: `ucc-hardware`/`ucc-lighting`; M16.1: `ucc-contracts`/`ucc-daemon-core` + `cargo test`), планируемый `.github/workflows/nightly-mutants.yml` (`.cargo/mutants.toml` `exclude_re`, `outcomes.json`). 4. Packaging: `PKGBUILD`/`debian/*`/`ucc.spec`/`package.nix` структурно без изменений; в `nix/nixos-module.nix` — `RuntimeDirectoryPreserve = "yes"` в **обоих** `uccd` и `uccd-sleep` + `RuntimeDirectory = "ucc"`/`"0700"` и `ReadWritePaths = ["/run/ucc", "/sys/devices"]` в `uccd-sleep` (+ выравнивание `after` и ревизия `ExecStartPre = uccd --stop`). |

### 6.2 Реестр ADR для M16 (продолжение `ADR-01` — `ADR-06`)

Каждый файл создаётся в `docs/rust/execution/decisions/` по шаблону `ADR-01..06` (*Статус, Контекст, Рассмотренные альтернативы, Решение, Последствия, Связь с предыдущими ADR*):

| ADR | Файл и связь с `ADR-01..06` | Проблема `v1.0.0` | Принятое решение |
| --- | --- | --- | --- |
| **ADR-07** | `ADR-07-backend-decomposition.md` *(Amends ADR-02)* | 88 полей, 39 `Mutex`, 8 `RwLock`, 31 `Atomic*` в `backend.rs` (1 556 LOC) | Выделение `ucc-daemon-core` с 7 контроллерами и Coordinator Layer; `UccdFacade` ≤ 12 полей, 0 бизнес-мьютексов |
| **ADR-08** | `ADR-08-desired-applied-observed-state.md` *(Supersedes ADR-02 telemetry RwLock)* | Смешение конфигов, коммитов и телеметрии; синхронные EC-чтения; гонки `temp_profile_name` | Единый `ArcSwap<StateSnapshot>` с атомарным `commit_transition(...)`, `TransitionStatus`, доменными ревизиями, Read-Your-Writes и Startup Priming |
| **ADR-09** | `ADR-09-hardware-arbiter-priority-queues.md` *(Supersedes ADR-02 single actor; aligns ADR-04/05/06)* | Гонка `suspend` vs `tick_fans_once`, незащищённый `SetModeButtonAction`, риск пропуска EC handoff | Синхронный `HardwareArbiter` со строгим Single Writer, epoch fencing (`arbiter_epoch`), per-domain воркерами, `DomainMask`, P0–P4, anti-starvation и честной деградацией `Poisoned` при зависшем EC (без конкурирующего detached-писателя) |
| **ADR-10** | `ADR-10-profile-transaction-fsm.md` | 2 564 LOC императивного `profile_tx.rs`, 6 `*_write_seq`, 4 `in_flight_*_baselines` | Явный FSM (`Validating → CapturingBaseline → ApplyingHardware → VerifyingCommit → Persisting → Committed/RollingBack/Reconciling/AbortingLifecycle`), композитный `OdmTdpStep` и `TxJournal` |
| **ADR-11** | `ADR-11-unified-lease-manager.md` | 3 несовместимых временных механизма + риск multi-connection DoS и обрыва `ucc-cli` | Единый `LeaseManager` (`SessionBound` vs `ExplicitOrProfileBound`), квоты по UID/SID, монотонный `SessionIdentity { connection_id, generation, principal }` (без вытесняемого списка `departed_principals`), `ActiveConsoleProvider`, серверный приоритет |
| **ADR-12** | `ADR-12-versioned-contracts-action-event-capability.md` | Распылённая авторизация (пропуск `ManageHardware` для новых полей), хардкод `0x00B0` | Версионируемые схемы `CoreCommand`/`ActionRequest`/`Event` (4 класса)/`Capability`/`Diagnostics`/`PrivilegeLevel` в `ucc-contracts`; runtime `ActionExecutor`, `EventBus`, `CapabilityRegistry`, `GetDiagnosticsJSON()` и сквозной `correlation_id` в `ucc-daemon-core` |
| **ADR-13** | `ADR-13-extension-sandbox-and-ui-contracts.md` *(Aligns ADR-01 & ADR-06)* | Невозможность безопасно подключать стороннюю периферию, бинды и UI-расширения | Опциональный внешний процесс `ucc-extension-host` (Plugin Supervisor + user `Binding` + `Automation`), сменные runtimes (`WasmRuntime`/WIT, `NativeProcess`, `ExternalService`, `Declarative`), `Brokered Access` по умолчанию vs `Direct Handle Access` с kill-group отзывом, разделение Control Plane и High-Freq Input Data Plane, pure-JSON `Qt6::Widgets` UI |

### 6.3 Матрица ответственности компонентов (`v1.1.0`)

| Компонент | Владелец | Отвечает за | НЕ имеет права делать |
| --- | :---: | --- | --- |
| `kernel/uwcc-rs` | Агент 1 | Ring-0 ACPI/EC `0x1A` ioctl, allowlist, атомарный RMW, WMI ring-buffer (`GPL-2.0-only`) | Userspace-политики, хранение профилей |
| `ucc-hardware` / `ucc-lighting` | Агент 1 | `PlatformBackend`, `Sysfs`, `CpuController`, `FanController`, `CoolerController` (failsafe), NVML (`ADR-04`), HID/EC подсветка | Решения о политиках, `ucc-config`, `ucc-dbus`, `ucc-daemon-core` |
| `ucc-core` | Агент 2 | Доменные модели, валидация, математика охлаждения, `Legacy*Dto` (`#![forbid(unsafe_code)]`) | I/O, системные вызовы, `tokio`, `zbus`, `nix` |
| `ucc-contracts` *(NEW)* | Агент 2 | Версионируемые схемы `Action`/`Event`/`Capability`/`Lease`/`PrivilegeLevel` (`#![forbid(unsafe_code)]`) | Бизнес-логика, I/O, транспорт |
| `ucc-config` | Агент 2 | Атомарная `openat`-персистентность, миграция/импорт, квоты 8 MiB (`#![forbid(unsafe_code)]`) | Запись в железо, `unsafe` |
| `ucc-daemon-core` *(NEW)* | Агент 2 | 7 контроллеров, `StateStore`, `HardwareArbiter`, `ProfileTxEngine`, `LeaseManager`, `LifecycleCoordinator` (ядро), `ActionExecutor`, `EventBus`, `CapabilityRegistry` (`#![forbid(unsafe_code)]`) | Зависимость от `zbus` / `ucc-dbus`, прямое обращение к `PlatformBackend::set_*` мимо арбитра |
| `ucc-dbus` | Агент 2 | D-Bus (`zbus`) & Windows Named Pipe транспорт, Polkit/SDDL auth, `OffloadLanes`, граничная валидация | Бизнес-логика транзакций, прямой доступ к железу |
| `uccd` (бинарники) | Агент 2 | `UccdFacade` (≤ 12 полей), `Orchestrator`, OS-интеграция (`systemd`/SCM, `PidLock`), `ucc-sleep`, `ucc-hardware`, `ucc-import-check` | Хранение доменного состояния и бизнес-мьютексов |
| `ucc-gui` / `libucc-dbus` | Агент 3 | `Qt6::Widgets` CPU-raster UI (`ADR-01`), асинхронный D-Bus клиент, будущий `Declarative UI` рендер | Прямой доступ к sysfs/EC, синхронный Polkit на UI-потоке, QML/KF6 |
| `ucc-cli` / `ucc-desktop` / `ucc-session-agent` / `ucc-gnome` | Агент 3 | CLI, SNI-трей (`ADR-03`), сессионный агент (display/lid/Windows input & process bridge) | Зависимости от `ucc-hardware` / `ucc-daemon-core` |
| `xtask` / CI / Packaging | Агент 4 | `arch-check`, `check-versions`, `deny.toml`, GitHub Actions, PKGBUILD/deb/rpm/NixOS | Изменение доменной логики демона |

### 6.4 Пошаговый Roadmap M16 (разделение `v1.1.0` vs будущее `v1.2+`)

| Этап | Версия | Содержание | Критерий выхода (Exit Gate) | Обязательность |
| --- | :---: | --- | --- | :---: |
| **Pre-M16 (`M15.9`)** | `v1.0.x → v1.1.0` | **Архитектурные улучшения пред-M16 (event-driven воркеры и Win32 Overlapped IPC):** (1) **Win32 Named Pipe Overlapped I/O** (`crates/ucc-dbus/src/named_pipe.rs`): перевод `CreateNamedPipeW`/`ConnectNamedPipe`/`ReadFile` на `FILE_FLAG_OVERLAPPED` + `OVERLAPPED` + `WaitForMultipleObjects` (I/O event + manual-reset shutdown event) + `CancelIoEx` по shutdown/idle timeout для немедленной разблокировки при Windows SCM `SERVICE_CONTROL_STOP`; (2) **Event-driven WMI Hotkey Worker** (`crates/uccd/src/orchestrator.rs`, `uccd-worker-wmi`): замена 50 ms поллинга (20 Hz / 72 000 wakeups/ч) по `/dev/uwcc` на блокирующий `poll(2)` по `[uwcc_fd, shutdown_eventfd]` (через существующий `.poll = uwcc_dev_poll` в `kernel/uwcc-rs/src/acpi_shim.c`), с сохранением 50 ms `Condvar` fallback только для mock/non-fd транспортов (idle 20 Hz → 0 Hz, задержка хоткея ≤ 50 ms → < 1 ms); (3) **Event-driven Power & Telemetry Workers** (`crates/uccd/src/orchestrator.rs`, `uccd-worker-pow` и `uccd-worker-tel`): триггер `reconcile_power_state(false)` напрямую из UPower `OnBattery` `PropertiesChanged` / `NETLINK_KOBJECT_UEVENT` (`power_supply`) с ослаблением периодического fallback 200 ms → 2–5 s (−90–96% wakeups) и 5 s TTL-кэшем списка power-supply на реальном `/` sysfs; парковка `uccd-worker-tel` на `Condvar` при `sensor_data_collection == false` (аналогично `uccd-worker-lightbar`, пробуждение по `set_sensor_data_collection_status(true)` и `begin_shutdown()`, 1.25 Hz → 0 Hz) | Windows `named_pipe` shutdown/timeout тесты (`< 100 ms`), Linux idle wakeup-замер (`uccd-worker-wmi` & `uccd-worker-tel` = 0 Hz, `uccd-worker-pow` ≤ 0.5 Hz), `clippy -D warnings` + полный suite зелёные | **Обязательно (перед M16.0)** |
| **M16.0** | `v1.1.0` | Фиксация `v1.0.0` baseline и поведенческих контрактов; публикация `ADR-07`–`ADR-13`, карты гарантий бэкендов (`uwcc`/`tuxedo_io`/`windows_wmi`) и Threat Model (TLA+ опционально для критичных инвариантов); Unix/feature-гейтинг `ucc-hardware` (`default = []`) и `ucc-lighting`; гибридный `xtask arch-check`; `deny.toml` v2 (`async-io`, Windows target); `nix/nixos-module.nix` (оба юнита); golden superset тест интроспекции D-Bus (замена hardcoded `122`) + `test_gui_regressions` в `UCC_READ_ONLY_PREVIEW=ON` | `xtask arch-check`, `cargo deny --locked check`, `build.yml` + `windows-check.yml` зелёные | **Обязательно (v1.1.0)** |
| **M16.1** | `v1.1.0` | Создание `ucc-contracts` и `ucc-daemon-core`; промоут `arc-swap`; `StateStore` (`ArcSwap<StateSnapshot>`), `LeaseManager`, опциональный `read_ec_live_snapshot`, `poll_telemetry_once()` live EC + Startup Priming (`FanTickSnapshot`+`TelemetrySnapshot`) + Write-Through | Компиляция и тесты Linux + Windows MSVC (`-p ucc-contracts -p ucc-daemon-core`), unit-тесты `StateStore`/`LeaseManager`, 995/995 PASS + checkpoint CTest/CLI interop | **Обязательно (v1.1.0)** |
| **M16.2** | `v1.1.0` | Синхронный `HardwareArbiter` (P0–P4, per-domain workers, `DomainMask`, `arbiter_epoch` fencing, Single Writer) + `LifecycleCoordinator` (P0 триада + `unrestored_cpu_defaults` + `ucc-sleep` контракт) | Барьерные тесты P0 handoff `< 250 ms` при зависшем не-EC домене и `Suspending → ShuttingDown`, 995/995 PASS | **Обязательно (v1.1.0)** |
| **M16.3** | `v1.1.0` | Перенос 6 контроллеров в `ucc-daemon-core`: `TelemetryStore` (lock-free `Get*JSON`), `Lighting`, `CpuDomain`, `DisplayDevice`, `Cooling` (`TempFanCurves` → `Lease`), `PowerThermal` (`PowerInhibit` → `Lease`, charging, NVML/cTGP/DB) | 0 синхронных EC-чтений в `Get*JSON`, все файлы `≤ 800` non-test LOC, `xtask arch-check` PASS, 995+ PASS + checkpoint CTest/CLI interop | **Обязательно (v1.1.0)** |
| **M16.4** | `v1.1.0` | Выделение `ProfileController` + `ProfileTxEngine` FSM (`TxStep`, `OdmTdpStep`, `TxJournal`, `DeleteProfileAndFallback`); перевод `temp_profile_name` на `LeaseManager`; удаление `hw_reconcile_lock` и `*_write_seq` | Полная матрица `FaultyTxStep`, `StaleRevision`/`Superseded`/`SoftwareOnly` тесты PASS, 0 `hw_reconcile_lock` + checkpoint CTest/CLI interop | **Обязательно (v1.1.0)** |
| **M16.5** | `v1.1.0` | `ActionExecutor` (динамический `required_privilege`), `EventBus` (7 сигналов + `watch` + `Lagged` re-sync), `CapabilityRegistry` (`ArcSwap`), 4 аддитивных D-Bus метода (`GetCapabilitiesJSON`, `ExecuteActionJSON`, `GetActiveLeasesJSON`, `GetDiagnosticsJSON`), сжатие `LiveUccdBackend` → `UccdFacade` + `examples/interop_daemon.rs` | `UccdFacade ≤ 12` полей / `0` бизнес-мьютексов, superset `contract_tests::introspection_and_auth` (`dbus-status.json`), CTest `ucc-gui` & interop PASS | **Обязательно (v1.1.0)** |
| **M16.6** | `v1.1.0` | `loom` (`cfg(loom)`), `proptest`, per-op Fault Injection, реальные межпроцессные тесты (`Real Multi-Process`), nightly `cargo-fuzz`, `soak_rss`, `cargo-mutants` (вкл. auth/safety), upgrade/downgrade `v1.0.0 ↔ v1.1.0` | Все 5-уровневые ворота §5.5 (вкл. HIL Release Gates), `cargo-mutants` ≥ 85% + `0` safety/auth survivors | **Обязательно (v1.1.0)** |
| **M17** | `v1.2.0+` | Реализация опционального `ucc-extension-host`, сменных Plugin Runtimes (`WasmRuntime`/WIT, `NativeProcess`, `ExternalService`, `Declarative`), `Brokered` vs `Direct Handle` Device Provider API и `Action Registry` (`plugin.*`) | Изолированный референсный mock-провайдер + security/kill-group revocation/quarantine тесты | *Будущее (вне v1.1.0)* |
| **M18** | `v1.2.0+` | Реализация `Universal Input API` (Control Plane vs High-Freq Data Plane + Windows `ucc-session-agent` bridge) и пользовательского `Binding Engine` в `ucc-extension-host` | Миграция пользовательских биндов с сохранением встроенного `0x00B0` fallback в `uccd` | *Будущее (вне v1.1.0)* |
| **M19** | `v1.3.0+` | Реализация `Automation Engine` в `ucc-extension-host` (Lease-only + `ucc-session-agent` process trigger) и `Declarative UI Extensions` рендерера в Qt6 `ucc-gui` (`GetUiExtensionsJSON`) | CPU-raster `FluentTheme` тест (0 пробуждений dGPU D3cold, `Qt::PlainText`) | *Будущее (вне v1.1.0)* |

### 6.5 Definition of Done (критерии приёмки M16 / `v1.1.0`)

- [ ] Все 7 ADR (`ADR-07` — `ADR-13`) опубликованы в `docs/rust/execution/decisions/` и согласованы с Агентами 1, 3 и 4.
- [ ] `LiveUccdBackend` заменён на тонкий `UccdFacade` (`≤ 12` полей, `0` бизнес-мьютексов); каждый файл в `ucc-daemon-core` не превышает **800 LOC** (подтверждено `xtask arch-check`).
- [ ] Все `StateStore`-ориентированные D-Bus `Read` RPC читают `StateStore`/`CapabilityRegistry` inline (`p99 < 1 ms` in-process, `0` синхронных EC-вызовов) с гарантией *Read-Your-Writes* и *Startup Priming* (`tccSupported`, `mux`); blocking `Read` RPC изолированы в `OffloadLane::Read`.
- [ ] Все аппаратные мутации проходят через `HardwareArbiter` (P0–P4); P0 `Shutdown`/`Suspend` выполняет полную триаду (`set_pwup(false, 0)` + `set_mode_enable(false)` + `set_fans_auto()`) при отзывчивом `Ec`-воркере (включая зависание любого не-EC домена); при зависшем в `D-state` `Ec` домен переводится в `Poisoned` с сохранением Single Writer (§1.4, §6.6) + `CoolerController::on_prepare_for_sleep(true)` с соблюдением контракта `ucc-sleep` и `RuntimeDirectoryPreserve=yes` (включая `nix/nixos-module.nix`).
- [ ] `ProfileTxEngine` реализован как явный FSM (`TxStep`, `OdmTdpStep`, `TxJournal`) и покрыт матрицей Fault Injection + `proptest` (`FileFailurePersistence::Off`) + детерминированными тестами конкурентности (`loom` для `std::sync` + барьеры/`MockClock`).
- [ ] Все временные переопределения работают через `LeaseManager` (`SessionBound` для `RegisterPowerRequest` с автоотзывом через монотонный `SessionIdentity { connection_id, generation, principal }` на D-Bus `NameOwnerChanged` и Windows Named Pipe EOF; `ExplicitOrProfileBound` с upsert для `SetTempProfile` и `ApplyFanProfiles`).
- [ ] Подтверждены изоляция отказов (`Degraded` без остановки ядра), инвариант `ADR-04` (P4-телеметрия не будит dGPU из D3cold) и память (`steady-state RSS ≤ v1.0.0 + 2 MiB`, дрейф `≤ max(2%, 512 KiB)` в изолированном `soak_rss` на тиках `2 000 → 10 000`).
- [ ] Проходят на 100%: `xtask arch-check`, `cargo deny --locked check`, `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets --locked -- -D warnings` (Linux) и Windows MSVC clippy/tests (`windows-check.yml`), все 995+ Rust-тестов, superset `contract_tests::introspection_and_auth` (`dbus-status.json`), CTest `ucc-gui` и `test_rust_uccd_interop`.
- [ ] Release-gate `cargo-mutants` (`nightly-mutants.yml`, `--lib --cargo-arg=--locked` на `crates/ucc-daemon-core/src/{tx,arbiter,lease,controllers}.rs` и `crates/ucc-contracts/src/action.rs` + `ucc-contracts` `required_privilege`, `.cargo/mutants.toml` `exclude_re`): `caught / (caught + missed) ≥ 85%`, прозрачный отчёт по `skipped`/`timed-out` и **`0` необъяснённых выживших мутантов** в проверках авторизации, термобезопасности и восстановления.
- [ ] Опубликован read-only `GetDiagnosticsJSON()` (0 доп. аппаратных опросов, 0 пробуждений dGPU) и сквозной `correlation_id`; пройдены 5-уровневые ворота (`PR`, `Nightly` с fuzzing/mutants, `Platform`, `Hardware` HIL: 72h soak, 100 suspend/resume, 100 AC/BAT, 1000 профилей, crash recovery, D3cold, A/B vs `v1.0.0`, и `Release`: clean install, upgrade/downgrade `v1.0.0 ↔ v1.1.0`, SBOM, подпись, provenance).
- [ ] В `v1.1.0` **отсутствует** runtime-код `ucc-extension-host`/плагинов, флаги `plugins_enabled` в `settings.json` и поддержка конкретной сторонней периферии — только стабильные контракты `v1.1.0` в `ucc-contracts` и спецификация M17–M19 в `ADR-13`.

### 6.6 Матрица трассировки, реестр остаточных рисков и границы гарантий

**Матрица трассировки (Requirements Traceability Matrix):**

| Требование | ADR | Компонент | Верификация | Release Gate |
| --- | :---: | --- | --- | --- |
| Декомпозиция God Object (88 полей, 0 циклов) | `ADR-07` | `ucc-daemon-core`, `UccdFacade` | `xtask arch-check`, unit/integration tests | PR CI + `build.yml` |
| Консистентность `Desired/Applied/Observed`, Read-Your-Writes | `ADR-08` | `StateStore` (`commit_transition`, `Observation<T>`) | `proptest`, `interop` | PR CI + 1000 profile HIL |
| Single Writer, fencing, Safety Plane, 4 автомата | `ADR-09` | `HardwareArbiter`, `LifecycleCoordinator` | `loom`, barriers, `Real Multi-Process`, опц. `HardwareArbiter.tla`/`Lifecycle.tla` | PR CI + 100 suspend/resume HIL |
| Компенсируемая Saga, `PersistOutcome`, `Unknown`/`Degraded` | `ADR-10` | `ProfileTxEngine`, `TxStep`, `TxJournal`, `ucc-config` | 2-level Fault Injection, `cargo-mutants`, опц. `ProfileTransaction.tla` | Nightly mutants (`0` safety survivors) |
| Единые квоты, `SessionIdentity`, upsert и multi-session | `ADR-11` | `LeaseManager` | `loom`, `proptest`, `Real Multi-Process`, `soak_rss` | PR CI + 72h soak HIL |
| Версионируемый Action/Event/Capability/Diagnostics API | `ADR-12` | `ucc-contracts`, `ActionExecutor`, `EventBus`, `ucc-dbus` | `introspection_and_auth`, `cargo-fuzz`, CTest `ucc-gui` | PR CI + upgrade/downgrade |
| Изоляция будущих расширений, WASM/Native, Data Plane | `ADR-13` | `ucc-extension-host` *(M17–M19, design-only)* | Архитектурное ревью, 0 runtime-кода в `v1.1.0` | DoD check (`0` ext processes) |

**Реестр остаточных рисков и чёткое разделение гарантий:**

| Категория | Заявленные свойства / метрики | Остаточный риск / оговорка |
| --- | --- | --- |
| **Верифицируемые программные инварианты** | Проверяемое владение ресурсами и порядок блокировок (без ложного «никогда не возникает deadlock»); `#![forbid(unsafe_code)]` в core-крейтах + изоляция FFI; измеряемая семантика снимков (без ложного «все чтения wait-free»); отмена до исполнения или кооперативная отмена; подтверждённое применение или явная деградация `Unknown`/`Degraded`; `0` runtime-процессов расширений в `v1.1.0`; отсутствие инициированных UCC пробуждений dGPU в проверяемых сценариях | Не отменяет аппаратные/ядерные блокировки ниже границы syscall; драйверные гарантии (`uwcc`/`tuxedo`/`WMI`) подтверждаются аппаратной приёмкой (HIL) |
| **Целевые бюджеты (подлежат калибровке на железе)** | Idle CPU не хуже `v1.0.0` baseline, дельта RSS `≤ +2 MiB` vs `v1.0.0` (без необоснованного роста PSS), дрейф `VmRSS ≤ max(2%, 512 KiB)`, `p99 < 1 ms` (in-proc) / `< 10 ms` (IPC), 0 инициированных UCC пробуждений dGPU D3cold, без регрессии энергопотребления vs `v1.0.0` | Подтверждаются исключительно на HIL-приёмке и A/B-сравнении с `v1.0.0` |
| **Экспериментально неподтверждённые предположения и неустранимые риски** | Поведение конкретного OEM EC/BIOS при зависании ACPI `uwcc_ec_lock` в kernel `D-state`; точный запас времени `TimeoutStopSec=10s` при одновременном зависании NVML + EC | При зависшем kernel `D-state` `ioctl` userspace-таймаут и `ExecStopPost` не гарантируют 5-секундный выход — защита опирается на аппаратный/EC failsafe и watchdog платформы |