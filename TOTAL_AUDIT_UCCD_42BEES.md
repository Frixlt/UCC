# Тотальный аудит ucc-rusted v1.3 (Мега-улей из 42 агентов)

- **Swarm ID:** `ucc-v13-total-audit-42`
- **Репозиторий:** `/home/frixit/Projects/ucc-rusted-v1.3`
- **Охват:** 40 аудиторских агентов (`bee01..bee40`, из них 35 backend/core/hardware/lighting/kernel/cli/security/concurrency/persistence/ci и 5 GUI+PNG визуальных аудиторов) + `bee41_synthesizer_invariants` (синтез, перепроверка P0/P1 в исходном коде и инварианты) + `bee42_overseer_watchdog` (мониторинг полноты).
- **Режим:** строго read-only (ни один файл исходного кода не изменён; единственный записанный файл — этот отчёт).
- **Объём визуального аудита:** 67 отрендеренных PNG из `/tmp/ucc-ui-audit-renders/` (22 `bee36` + 10 `bee37` + 12 `bee38` + 6 `bee39` + 15 `bee40` = 65 уникальных кадров в отчётах; `dropdown.png` и `overview-hover.png` оказались побайтовыми дубликатами `curves.png` и `overview.png`).

---

## 1. Итоговый вердикт и сводка находок

**Вердикт: УСЛОВНО НЕ ГОТОВ К РЕЛИЗУ (NO-GO до закрытия P0 и критичных P1).**

Аппаратная база (запрет 12 В / `0x01` на всех уровнях TX, отсутствие `unwrap()`/`expect()` в 310 non-test Rust-файлах, `#![forbid(unsafe_code)]`, защита от symlink/TOCTOU, Polkit `allow_any=no`/`allow_inactive=no`, D3cold guard в `NvmlWrapper`, корректная работа `uwcc-rs` C/Rust) находится на очень высоком уровне. Однако сквозной аудит выявил **1 подтверждённый P0-баг в редакторе кривых GUI**, **38 уникальных P1-находок** (в основном в арбитре `run_arbited_write`, откатах/журнале `profile_tx.rs`, сохранении/чтении boot Flash и `hwEffect`, расхождении уровней `SAFE-HW-003`, гонке `std::env::remove_var`, отсутствии `bluetooth.service` в `nix/nixos-module.nix`, пропусках `xtask arch-docs`/`coverage_check` и логике тулбара/профилей/слайдера заряда в `ucc-ui`).

### Сводная таблица (после дедупликации)

| Уровень | Всего уникальных | Backend / Core / HW / Kernel / CLI / CI | GUI (логика + код) | Visual PNG (рендеры) |
|---|---:|---:|---:|---:|
| **P0** | **1** | 0 | **1** | 0 |
| **P1** | **38** | **29** | **7** | **2** |
| **P2** | **102** | **77** | **17** | **8** |
| **P3** | **93** | **74** | **16** | **3** |
| **ИТОГО** | **234** | **180** | **41** | **13** |

*(Часть P1/P2 отмечена несколькими пчёлами — например, `boot_lighting_saved` нашли `bee04`, `bee10`, `bee34`; `run_arbited_write` — `bee02` [P1] и `bee33` [P2]; `SAFE-HW-003` — `bee31` [P1], `bee03` [P2], `bee16` [P2]; `Save/Apply` и `Shutdown WC` — `bee03`/`bee09`/`bee23`. В таблице выше приведены дедуплицированные уникальные дефекты.)*

---

## 2. Матрица покрытия 40 аудиторских пчёл

| Пчела | Область | Статус | Проверено файлов / PNG | P0 | P1 | P2 | P3 |
|---|---|---|---|---:|---:|---:|---:|
| `bee01_uccd_main_facade_orch` | `uccd`: `main.rs`, `lib.rs`, `facade.rs`, `orchestrator.rs`, `windows_service.rs` | DONE (WARN) | 5 файлов (9 242 стр.) | 0 | 0 | 6 | 7 |
| `bee02_uccd_backend_core` | `uccd`: `backend.rs`, `system_info.rs`, `ec_ext_backend.rs`, `dbus_impl.rs` | DONE | 4 файла (13 678 стр.) | 0 | 1 | 3 | 5 |
| `bee03_uccd_cooling_sleep_lid` | `uccd`: `cooling.rs`, `lid.rs`, `sleep_state.rs`, `bin/ucc-sleep.rs` | DONE | 4 файла (5 837 стр.) | 0 | 0 | 8 | 4 |
| `bee04_uccd_lighting_power` | `uccd`: `lighting_power.rs`, `keyboard_brightness.rs`, `charging.rs` | DONE | 3 файла (7 300 стр.) | 0 | 3 | 3 | 3 |
| `bee05_uccd_cpu_dgpu_mux` | `uccd`: `cpu.rs`, `cpu_load_l2.rs`, `dgpu_tuning.rs`, `display_mux.rs` | DONE | 4 файла (4 068 стр.) | 0 | 0 | 5 | 5 |
| `bee06_uccd_nvml_telemetry` | `uccd`: `nvml_cache.rs`, `adaptive_telemetry.rs` | DONE | 2 файла (1 199 стр.) | 0 | 0 | 7 | 7 |
| `bee07_uccd_profile_tx_rollback` | `uccd`: `profile_tx.rs`, `profile_readback.rs`, `profile_rollback.rs` | DONE | 3 файла (8 118 стр.) | 0 | 5 | 6 | 2 |
| `bee08_uccd_bins_systemd_sec` | Бинарники, systemd, Nix, packaging, D-Bus/Polkit | DONE | 23 файла | 0 | 1 | 8 | 4 |
| `bee09_uccd_tests_coverage` | Тесты `crates/uccd` (498 интеграционных + 41 inline) | DONE | 40+14 файлов (58 747 стр.) | 0 | 2 | 2 | 2 |
| `bee10_uccd_uncommitted_diff` | Незакоммиченный `git diff` + последние 5 коммитов (`f94fce1d..b1e68795`) | DONE | 4 diff + 5 коммитов | 0 | 1 | 3 | 4 |
| `bee11_daemon_core_fsm_cooling` | `ucc-daemon-core`: PID, охлаждение, СВО, lifecycle | DONE | 10 файлов | 0 | 1 | 4 | 1 |
| `bee12_daemon_core_profiles_state` | `ucc-daemon-core`: state, tx, journal, idempotency | DONE | 12 файлов | 0 | 3 | 2 | 2 |
| `bee13_daemon_core_remaining` | `ucc-daemon-core`: arbiter, executor, leases, event_bus | DONE | 26 модулей | 0 | 0 | 3 | 3 |
| `bee14_ucc_config_part1` | `ucc-config`: settings, dual-path, миграции v1→v2 | DONE | 10 файлов (8 529 стр.) | 0 | 0 | 6 | 4 |
| `bee15_ucc_config_part2` | `ucc-config`: профили, кривые, валидация, recovery | DONE | 7 файлов (7 514 стр.) | 0 | 0 | 2 | 4 |
| `bee16_ucc_contracts_core` | `ucc-contracts` + `ucc-core` | DONE | 27 файлов (12 155 стр.) | 0 | 0 | 7 | 6 |
| `bee17_ucc_i18n_strings` | `ucc-i18n` + EN/RU строки `ucc-ui` | DONE | 6 файлов + скан `ucc-ui` | 0 | 0 | 5 | 5 |
| `bee18_ucc_dbus_protocol` | `ucc-dbus`: интерфейсы, IPC, Named Pipe, auth | DONE | 13 файлов (16 797 стр.) | 0 | 0 | 4 | 4 |
| `bee19_hw_ec_wmi_sysfs` | `ucc-hardware`: EC/uwcc ioctl/sysfs/ramfan/WMI | DONE | 14 файлов (14 888 стр.) | 0 | 0 | 1 | 7 |
| `bee20_hw_cpu_rapl_pstate` | `ucc-hardware`: CPU freq, RAPL PL1-PL4, EPP | DONE | 6 файлов + 3 targeted | 0 | 0 | 6 | 6 |
| `bee21_hw_gpu_nvml_mux` | `ucc-hardware`: NVML/NVAPI, V/F, EFI MUX, D3cold | DONE | 11 файлов | 0 | 1 | 5 | 4 |
| `bee22_hw_battery_sensors_ac` | `ucc-hardware`: батарея, заряд, AC 420W, hwmon | DONE | 9 файлов | 0 | 0 | 2 | 6 |
| `bee23_hw_water_cooler_ble` | `ucc-hardware`: BLE СВО (BlueZ/WinRT) | DONE | 4 файла (6 991 стр.) | 0 | 1 | 4 | 3 |
| `bee24_lighting_hid_kbd` | `ucc-lighting`: `hid_transport.rs`, ITE 8291, Flash/0x88 | DONE | 5 файлов | 0 | 2 | 6 | 4 |
| `bee25_lighting_bar_logo_fx` | `ucc-lighting`: `lightbar.rs`, `keyboard.rs`, `hidraw` | DONE | 8 файлов (9 671 стр.) | 0 | 0 | 2 | 4 |
| `bee26_kernel_uwcc_rust` | `kernel/uwcc-rs` (Rust + UAPI header) | DONE | 5 файлов (3 117 стр.) | 0 | 0 | 3 | 4 |
| `bee27_kernel_uwcc_acpi_c` | `kernel/uwcc-rs` (C `acpi_shim.c/h` + scripts) | DONE | 4 файла (3 335 стр.) | 0 | 0 | 2 | 4 |
| `bee28_ucc_cli_full` | `crates/ucc-cli` (все подкоманды) | DONE | 29 файлов | 0 | 2 | 5 | 2 |
| `bee29_ucc_desktop_session` | `crates/ucc-desktop` + `crates/ucc-session-agent` | DONE | 15 файлов (13 661 стр.) | 0 | 0 | 2 | 7 |
| `bee30_xtask_scripts_ci` | `crates/xtask` + `scripts/` | DONE (после wake watchdog) | 28 файлов | 0 | 3 | 6 | 4 |
| `bee31_sim_safety_contract` | `tools/ucc-safety-contract` + `tools/ucc-sim-verify` | DONE | 13 файлов (8 908 стр.) | 0 | 1 | 4 | 4 |
| `bee32_security_priv_ipc` | Сквозной аудит безопасности | DONE | 15 файлов + greps | 0 | 0 | 4 | 3 |
| `bee33_concurrency_deadlocks` | Сквозной аудит конкурентности и дедлоков | DONE | 12 файлов + greps | 0 | 1 | 5 | 3 |
| `bee34_persistence_reboot_sync` | Сквозной аудит персистентности (reboot/sleep) | DONE | 12 файлов | 0 | 4 | 4 | 1 |
| `bee35_error_handling_panics` | Сквозной поиск panics/unwrap/swallowed errors | DONE | 310 non-test файлов (231 676 стр.) | 0 | 1 | 7 | 7 |
| `bee36_gui_shell_overview_nav` | **[GUI 1/5]** Shell, Header, Sidebar, Overlays, Overview | DONE | 27 файлов (7 733 стр.) + **22 PNG** | 0 | 0 | 8 | 7 |
| `bee37_gui_cooling_wc_curves` | **[GUI 2/5]** Cooling, Curves, Presets, WC | DONE | 14 файлов + **10 PNG** | **1** | 3 | 4 | 1 |
| `bee38_gui_profiles_power_dgpu` | **[GUI 3/5]** Profiles, Power, dGPU (V/F, MUX) | DONE | 16 файлов + **12 PNG** | 0 | 2 | 4 | 3 |
| `bee39_gui_peripherals_rgb_boot` | **[GUI 4/5]** Peripherals, Keyboard, Lightbar, Logo, Boot Flash | DONE | 10 файлов + **6 PNG** | 0 | 0 | 4 | 4 |
| `bee40_gui_settings_util_ipc` | **[GUI 5/5]** Settings, EC Controls, Utility, Lab, IPC | DONE | 27 файлов + **15 PNG** | 0 | 2 | 6 | 3 |

---

## 3. Верификация сквозных инвариантов

| Инвариант | Статус | Доказательство / ссылка |
|---|---|---|
| **Запрет 12 В (`0x01`) на помпе СВО** | **PASS** | `ucc-core/src/fan.rs`, `ucc-contracts/src/action.rs`, `ucc-hardware/src/cooler.rs:220` (`validate_tx_packet`), `ucc-config`, `ucc-cli`, `ucc-dbus` и `ucc-safety-contract` безусловно блокируют `V12`/`0x01`. *Оговорка:* `ucc-daemon-core/src/executor_reconcile.rs:514-588` не перепроверяет `validate_pump_voltage_code` напрямую (P1-19). |
| **SAFE-HW-003 (критические пороги вентиляторов)** | **FAIL (дрейф порогов)** | Двухуровневый конфликт: `ucc-safety-contract/src/catalog.rs:108-115`, `oracle.rs:479-559`, `domain_guards.rs:10-58` и `ramfan.rs:294-322` допускают `1%` при `80 °C` и `30%` при `90 °C`, тогда как `ucc-core/src/cooling.rs:193-204`, `ucc-config/src/defaults.rs:408-414` и UI-бейдж требуют `>= 80%` при `80 °C` и `100%` при `90 °C` (P1-24). |
| **Чистое выключение СВО (CMD_FAN off + gap + CMD_PUMP off)** | **PARTIAL** | В штатном выходе `cooling.rs:3823-3858` порядок соблюдён, но: (a) прямые `BluezGattSession::disconnect()` / `WinRtCoolerTransport::disconnect()` не шлют turn-off (P1-21); (b) `nix/nixos-module.nix:94-103` пропускает `After=bluetooth.service` (P1-23); (c) 0 тестов на shutdown-цикл `run_cooler_ble_loop` (P1-25); (d) `stop_rx` гасит СВО даже при ручном рестарте `uccd` под нагрузкой (`bee03` P2). |
| **Арбитраж и блокировки (`HardwareArbiter` / DAG)** | **FAIL** | `crates/uccd/src/backend/ec_ext_backend.rs:117-146`: `run_arbited_write` запускает `op()` ПОСЛЕ выхода из `arbiter.execute_sync`, без токена активной операции и без `PhysicalBus` guard (P1-01). |
| **D3cold safety (dGPU не будится во сне)** | **PASS (с оговорками P2)** | `nvml.rs`, `check_pre_load_power_guard`, `are_all_dgpus_awake()`, `telemetry/gpu.rs`, `dgpu_tuning.rs` соблюдают ADR-04. Оговорки: fail-open при ошибках чтения `power/runtime_status` в `nvml_cache.rs:280,1002` и отсутствие явной проверки `is_dgpu_pci_active()` в `active_nvml_for_tuning()`. |
| **Boot Flash Save & `0x88` readback** | **FAIL** | `boot_lighting_saved` хранится только в RAM (P1-02); `get_hardware_boot_lighting_json_impl` без `enter_hardware_op()`/арбитра и дублирует `lb_live` в `lid_logo` (P1-03); `save_hardware_boot_lighting_json_impl` имеет TOCTOU и не держит `hw_reconcile_lock` (P1-04); `read_*_hw_effect` без ретраев и глотает несовпадение `0x88` (P1-07); `048D:7001` `Stop FX` не восстанавливает соседнюю зону (P1-08). |
| **EC Logo boot sync (`0x07AB` / `0x07C5`)** | **PARTIAL** | Хук `ec_lid_logo_hook` подключён только для `Hidraw` + `Uwcc|WindowsWmi` (`lighting_power.rs:141-150`); в `ec_features.rs:42-43,527-532` `WHISPER_MASK = 0x60` сбрасывает `0x07C5 BIT(5)` (`OEM_BYTE5_LOGO_BIT`). |
| **UI Save / Apply / Revert / Reset → IPC → uccd → диск** | **FAIL** | Сломан `curve-end` (`curve_drag` залипает, P0-01); общий ключ `"fan-name"` конфликтует между Tab 1 и тулбаром (P1-33); `set_edit_builtin(false)` захардкожен (P1-35); `RangeSlider` шлёт недискретные значения (P1-36); `hwEffect` не пишется в `settings.json` (P1-05); `type_c_power_priority` только в RAM (P1-15). |
| **Safety-гигиена Rust (no panic / no unsafe)** | **PASS** | 0 `.unwrap()`, 0 `.expect()`, 0 `.unwrap_err()` во всех 310 non-test Rust-файлах (`bee35`). Единственный рукописный `unsafe` в `ucc-ui` — Win32 DWM (`dwm.rs`). |
| **Dual config `/etc/ucc/settings` + `settings.json`** | **PASS (с оговорками P2)** | Обе локации поддержаны в `ConfigManager`, есть защита symlink/TOCTOU и `.bak`/`.backup`. Оговорки: дефолтный fallback различается между `MigrationPaths` и `ConfigManager` (`bee14` P2). |
| **Защита от отката к `tray.rs`** | **WARN** | `crates/ucc-desktop/src/tray.rs` всё ещё присутствует в дереве и экспортирован (`bee29` P2). |
| **Независимость `evidence/*.evidence.json`** | **PASS** | Не тронуты ни одним аудитором (`bee30`). |

---

## 4. Полный дедуплицированный реестр находок

### 4.1. P0 — Критические дефекты (блокируют релиз)

| ID | Локация | Пчела | Перепроверка | Механизм, влияние и фикс |
|---|---|---|---|---|
| **P0-01** | `crates/ucc-ui/src/actions/cooling.rs:125-126`, `crates/ucc-ui/src/model/curve_points.rs:251-256`, `crates/ucc-ui/src/model/curves.rs:226-228` | `bee37` | **CONFIRMED** | Ветка `"curve-end" => {}` никогда не сбрасывает `vm.curve_drag`. После любого перетаскивания узла мышью все последующие правки (`+`/`-`/стрелки/колёсико/`step:*`) в `set_point()` клонируют устаревший снимок `self.curve_drag.as_ref().or(self.draft.fans.as_ref())` и молча откатывают кривую, ломая и undo. **Фикс:** ставить `vm.curve_drag = None` в `"curve-end"`, а также при смене пресета/канала/revert/discard. |

### 4.2. P1 — Высокий приоритет (38 уникальных находок)

| ID | Локация | Пчела | Перепроверка | Механизм, влияние и фикс |
|---|---|---|---|---|
| **P1-01** | `crates/uccd/src/backend/ec_ext_backend.rs:117-146` | `bee02`, `bee33` | **CONFIRMED** | `run_arbited_write` вызывает `op()` ПОСЛЕ выхода из `arbiter.execute_sync` (внутри замыкания читает лишь `issued_epoch()`), а в `ExecuteFree` не использует `exec_with_bus_guard`. Конкурентные записи перекрываются и обходят P0 suspend fence. **Фикс:** делегировать в `run_arbited_write_owned` или держать `PhysicalBus` guard на время `op()`. |
| **P1-02** | `crates/uccd/src/backend.rs:825,1325`, `crates/uccd/src/backend/lighting_power.rs:2308-2394` | `bee04`, `bee10`, `bee34` | **CONFIRMED** | `boot_lighting_saved` — только in-memory `Mutex<Map>`. После рестарта `uccd`/ребута `GetHardwareBootLightingJSON` возвращает `"saved": null`. **Фикс:** сохранять метаданные на диск и загружать при старте. |
| **P1-03** | `crates/uccd/src/backend/lighting_power.rs:2308-2337` | `bee04`, `bee10` | **CONFIRMED** | `get_hardware_boot_lighting_json_impl` читает `keyboard_ctrl`/`lightbar_ctrl` без `enter_hardware_op()`, арбитра `HidLighting`, проверок poison/suspend/shutdown/preview и копирует `lb_live` в `lid_logo.live_0x88`. **Фикс:** обернуть в гейты + арбитр и возвращать `null` либо отдельное чтение для `lid_logo`. |
| **P1-04** | `crates/uccd/src/backend/lighting_power.rs:2339-2394` | `bee04` | **CONFIRMED** | `save_hardware_boot_lighting_json_impl` не перепроверяет lifecycle/poison/journal/preview под мьютексом (TOCTOU), не берёт `hw_reconcile_lock` и не бампает `kb_write_seq`/`kb_hw_writer_seq` для `"keyboard"`, а для `"lid_logo"` не арбитрирует `Ec`. **Фикс:** добавить post-lock проверки, `hw_reconcile_lock`, sequence counters и `Ec` арбитраж. |
| **P1-05** | `crates/uccd/src/backend/lighting_power.rs:1611-1668` | `bee34` | Reported | Ветка `hwEffect` в `set_keyboard_backlight_states_json_impl` применяет эффект без сохранения в `settings.json`; рестарт запускает `activate_hardware()` и затирает эффект старым `keyboard_backlight_states`. **Фикс:** персистить активный `hwEffect` и восстанавливать в `activate_hardware()`. |
| **P1-06** | `crates/ucc-lighting/src/keyboard.rs:488-508,606-615` | `bee34` | **CONFIRMED** | `KeyboardController::apply_effect` не сохраняет `current_effect: Option<HwEffectSpec>`; `on_resume()` восстанавливает только статический `current_states`. **Фикс:** запоминать `current_effect` и переприменять его в `on_resume()`. |
| **P1-07** | `crates/ucc-lighting/src/hid_transport.rs:2321-2367` | `bee24` | **CONFIRMED** | `read_keyboard_hw_effect` и `read_lightbar_hw_effect` обходят `with_cached_device_retry`, а `HwEffectReadback::from_raw(raw)` молча возвращает `Ok(None)` при `resp[0] != 0x88`. **Фикс:** обернуть в retry-хелпер и возвращать `Err(InvalidData)` при чужом заголовке. |
| **P1-08** | `crates/ucc-lighting/src/hid_transport.rs:2499-2561` | `bee24`, `bee10` | **CONFIRMED** | В `save_lightbar_boot_effect` (`048D:7001`) команда `Stop FX` (`0x08 0x05`) гасит обе зоны, но не чистит `lid_logo_active` при `is_logo == false`, не восстанавливает соседнюю зону и не выключает EC-шину `0x0748` при `active == false`. **Фикс:** восстанавливать соседнюю зону и синхронизировать `lid_logo_active`/EC rail. |
| **P1-09** | `crates/uccd/src/backend/profile_tx.rs` (указаны строки `2193,2976` — при проверке на `2193` оказалась ветка `Dynamic Boost`, строка смещена) | `bee07` | Partial (line shift) | Phase 2c/3 вызывают `set_webcam_internal(...)` и при ошибке откатывают транзакцию без `undo.wrote_webcam = true`. **Фикс:** добавить хелпер `(ok, wrote_hw)` и выставлять `undo.wrote_webcam = wrote_hw`. |
| **P1-10** | `crates/uccd/src/backend/profile_tx.rs:2014-2050,2383-2392` | `bee07` | Reported | Phase 2b (`set_tcc_offset_tracked`) и Phase 2f (`apply_platform_dynamic_boost`) оставляют `undo.wrote_tcc = false` / `undo.wrote_dynamic_boost = false` при не-`Unsupported` ошибках. **Фикс:** выставлять флаг записи при любой не-`Unsupported`/не-`InvalidArgument` ошибке. |
| **P1-11** | `crates/uccd/src/backend/profile_tx.rs:1466-1470,1624-1627` | `bee07` | Reported | Phase 2 ставит `undo.wrote_odm = true` безусловно даже при `odm_ok == false && undo.hw_odm_prev == None`, форсируя `CompensationFailed`. **Фикс:** не ставить `wrote_odm` при `Unsupported`/`InvalidArgument` и различать отсутствие prior state. |
| **P1-12** | `crates/uccd/src/backend/profile_tx.rs:365-380` | `bee07` | **CONFIRMED** | `apply_profile_txn_with_deleted_name` маппит любой `ApplyOutcome::Failed` в `WriteState::Compensated`, даже для pre-hardware отказов до Phase 1. **Фикс:** отслеживать `hw_dispatched: bool` и завершать pre-hw сбои как `ConfirmedNotApplied`. |
| **P1-13** | `crates/uccd/src/backend/profile_tx.rs:3777-3805` | `bee07` | **CONFIRMED** | В `deferred_by_active_lease` сначала пишется смешанный `PartiallyApplied` (`finish_with_states`), а потом открывается второй `DurableProfileJournalGuard` для `profile:settings` (два отдельных fsync). **Фикс:** атомарно финализировать в рамках одной транзакции журнала. |
| **P1-14** | `crates/uccd/src/backend/charging.rs:645-649` | `bee04` | **CONFIRMED** | `apply_charging_settings_for_reconcile_inner` не проверяет `CHARGE_START/END_THRESHOLD_MIN..=MAX` и молча пропускает persisted `start >= end`. **Фикс:** валидировать диапазоны и пару `start < end` на обоих путях. |
| **P1-15** | `crates/uccd/src/backend.rs:946,1442`, `crates/uccd/src/backend/ec_ext_backend.rs:454-466` | `bee34` | **CONFIRMED** | `ec_set_type_c_priority_impl` обновляет только RAM-only `desired_type_c_priority` без записи в `settings.json`. **Фикс:** сохранять в `settings.json` и переприменять на старте/resume. |
| **P1-16** | `crates/ucc-daemon-core/src/tx.rs:341-348,369-376` | `bee12` | **CONFIRMED** | `StepError::ReadbackMismatch` ставит `WriteState::OutcomeUnknown`, но не ставит `has_unknown_outcome = true` и `unknown_domain = Some(step.domain())` — нарушается инвариант C04 (компенсация бежит сразу). **Фикс:** выставлять оба поля. |
| **P1-17** | `crates/ucc-daemon-core/src/tx_superseded.rs:143-147` | `bee12` | **CONFIRMED** | `commit_persist_state` безусловно перезаписывает `st.desired.base_profile_id = req.target_profile_id.clone()` при любом `is_newest_desired` (временные/автопрофили затирают базовый). **Фикс:** добавить `update_base_profile: bool` в `TxRequest`. |
| **P1-18** | `crates/ucc-daemon-core/src/tx.rs:203-212`, `tx_superseded.rs:148-151` | `bee12` | **CONFIRMED** | `req.software_only` (при `any_hw_applied = false`) всё равно обновляет `st.applied.committed_profile_id` и `committed_profile_gen`. **Фикс:** обновлять `applied.committed_profile_*` только при `any_hw_applied`. |
| **P1-19** | `crates/ucc-daemon-core/src/executor_reconcile.rs:514-588` | `bee11` | **CONFIRMED** | `dispatch_domain_command` отправляет `SetWaterCooler*` напрямую в `port.execute_domain_command` без проверки `ThermalSafetyState::{Emergency, SensorInvalid}` и `validate_pump_voltage_code`. **Фикс:** проверять состояние и код напряжения до вызова порта. |
| **P1-20** | `crates/ucc-hardware/src/nvml_tuning/nvapi_vf.rs:34-40,444-455`, `nvapi_ops.rs:58-82` | `bee21` | **CONFIRMED** | `PreparedVfWrite` хранит сырой `handle: *mut c_void` между освобождением мьютекса и `commit_prepared_vf` без `session_epoch` (риск use-after-unload при конкурентном `reset_nvml_session()`). **Фикс:** добавить монотонный `session_epoch` в `NvApiState` и `PreparedVfWrite`. |
| **P1-21** | `crates/ucc-hardware/src/bluez_cooler.rs:1346-1355`, `winrt_cooler.rs:647-661,718-722` | `bee23` | **CONFIRMED** | Прямые вызовы `disconnect()` и `WinRtCoolerTransport::Drop` закрывают GATT без предварительных `turn_off(CMD_FAN)` / `turn_off(CMD_PUMP)`. **Фикс:** гарантировать bounded turn-off последовательность на уровне транспорта/сессии. |
| **P1-22** | `crates/ucc-hardware/src/fan_controller.rs:700,736,741,745` | `bee35` | **CONFIRMED** | `FanWorkerHandle::shutdown()` fallback и `Drop` глотают ошибки `backend.set_fans_auto()` через `let _ = ...` без логирования. **Фикс:** логировать `tracing::error!`/`warn!` с текстом ошибки. |
| **P1-23** | `nix/nixos-module.nix:94-103` | `bee08` | **CONFIRMED** | Отсутствует `"bluetooth.service"` в `after = [...]` (в `uccd/uccd.service:5` присутствует). На NixOS `bluetooth.service` может остановиться раньше `uccd` и сорвать безопасное отключение СВО. **Фикс:** добавить `"bluetooth.service"`. |
| **P1-24** | `tools/ucc-safety-contract/src/catalog.rs:108-115`, `oracle.rs:479-559` vs `ucc-core/src/cooling.rs:193-204`, `defaults.rs:408-414` | `bee31` (`bee03`/`bee16` P2) | Reported | Двойной стандарт `SAFE-HW-003`: оракул и `ramfan.rs` разрешают `1%` при `80 °C` и `30%` при `90 °C`, а `ThermalSafetyPolicy::DEFAULT`, дефолты и UI требуют `80%`/`100%`. **Фикс:** свести к единому канону (или явно разделить ID порогов). |
| **P1-25** | `crates/uccd/tests/` + `lighting_power.rs:2308-2398`, `cooling.rs:3823-3858` | `bee09` | Reported | 0 тестов для `get/save_hardware_boot_lighting_json_impl` (`0x88`/Flash) и 0 тестов чистого завершения BLE-цикла СВО (`CMD_FAN off` → `gap` → `CMD_PUMP off` → `disconnect`). **Фикс:** добавить mock-тесты для обоих путей. |
| **P1-26** | `crates/ucc-cli/src/commands/lightbar.rs:133-138` | `bee28` | **CONFIRMED** | `LightbarAction::Notify` вызывает `trigger_lightbar_animation(false)` вместо `trigger_lightbar_notification(dnd_active)` и не имеет флага `--dnd`. **Фикс:** добавить `--dnd` и вызывать `trigger_lightbar_notification(dnd)`. |
| **P1-27** | `crates/ucc-cli/src/commands/lightbar.rs`, `cli.rs` | `bee28` | Reported | Нет CLI-паритета для `GetHardwareBootLightingJSON` и `SaveHardwareBootLightingJSON`. **Фикс:** добавить `lightbar boot-lighting get|set <JSON>`. |
| **P1-28** | `crates/xtask/src/arch_docs/mod.rs:90-103` | `bee30` | **CONFIRMED** | `resolve_release_gate_routing()` маппит `major == 1 && minor >= 2` в `Some("1.2.0")` без ветки `minor >= 3`, пропуская требования `1.3.0`. **Фикс:** добавить ветку `minor >= 3 => Some("1.3.0")`. |
| **P1-29** | `crates/xtask/src/arch_docs/evidence.rs:191-233` | `bee30` | Reported | `verify_signed_evidence_record()` не проверяет `schema_version == 3`, диапазон `target_release`, `status == "passed"`, `expires_at_epoch` и `artifact_sha256` на диске. **Фикс:** перенести все 5 проверок из `scripts/check_arch_docs.py`. |
| **P1-30** | `crates/xtask/src/coverage_check.rs:50-75` | `bee30` | **CONFIRMED** | Отсутствие `--llvm-cov-json` / `--mutants-json` даёт тихий `passed: true`, если найдены строки `sync_all`/`ensure_parent_dir_durable`. **Фикс:** требовать аргументы, если не указан явный `--durability-only`. |
| **P1-31** | `crates/ucc-ui/src/desktop/activation.rs:41-42` (вызов из `desktop/mod.rs:431`) | `bee33` | **CONFIRMED** | `clear_startup_activation_token()` вызывает `std::env::remove_var` на UI-потоке ПОСЛЕ спавна потока `ucc-ipc` (`desktop/mod.rs:261`) — гонка окружения / POSIX UB. **Фикс:** очищать env до спавна любых потоков. |
| **P1-32** | `crates/ucc-ui/ui/pages/cooling.slint:101-147` + `fan-compact.png` | `bee37` | Visual PNG | Непереносимый `HorizontalLayout` тулбара охлаждения: на компактной ширине «Сбросить» и «Отменить» обрезаются справа. **Фикс:** перенос кнопок на 2-ю строку при `root.width < 820px`. |
| **P1-33** | `crates/ucc-ui/src/model/curve_points.rs:321-351`, `cooling.slint:117-123` | `bee37` | Reported | Общий ключ черновика `"fan-name"` используется одновременно для ввода нового профиля на Tab 1 и для кнопки Save на тулбаре; остаточный текст создаёт новый профиль вместо сохранения текущего. **Фикс:** разделить на `"new-fan-name"` и `"save-fan-name"`. |
| **P1-34** | `crates/ucc-ui/ui/pages/cooling/water_cooler_tab.slint:66-108` + `auto.png`, `manual.png` | `bee37` | Visual PNG | В шапке СВО нет живого значения напряжения помпы и раздельной кнопки BLE Disconnect/Shutdown. **Фикс:** вывести напряжение помпы (`Off/7V/8V/11V`) в карточку статуса. |
| **P1-35** | `crates/ucc-ui/src/view/profiles.rs:125` | `bee38` | **CONFIRMED** | `ui.set_edit_builtin(false)` захардкожен; баннер и `disabled: root.edit-builtin` мертвы. **Фикс:** `ui.set_edit_builtin(!custom_ids.contains(&p.id.as_str()))`. |
| **P1-36** | `crates/ucc-ui/src/view/power.rs:116-176`, `actions/power_dgpu.rs:76` | `bee38` | Reported | Непрерывный `RangeSlider` при `avail.len() > 6` шлёт любые целые значения, а обработчик требует точного вхождения в дискретный список. **Фикс:** привязывать значение к ближайшему допустимому шагу. |
| **P1-37** | `crates/ucc-ui/ui/pages/settings/general_tab.slint:174`, `src/settings.rs:133` + `language.png` | `bee40` | **CONFIRMED** | Захардкожено `root.shortcut != "Ctrl+Space"` вместо `"Ctrl+K"`, поэтому кнопка Reset видна на дефолтном `Ctrl+K` (подтверждено на `language.png`). **Фикс:** сравнивать с `"Ctrl+K"` / `default-shortcut`. |
| **P1-38** | `crates/ucc-ui/src/view/settings.rs:198-208` | `bee40` | **CONFIRMED** | `effective-alpha` проверяет сырой `p.theme >= 2` вместо `p.effective_theme(v.system_dark) >= 2`. **Фикс:** использовать `effective_theme`. |

### 4.3. P2 — Средний приоритет (полный дедуплицированный реестр по подсистемам)

#### `uccd` (Backend, Orchestrator, Systemd, Tests)
1. `orchestrator.rs:1290` (`bee01`) — `clear_consumed_sleep_state()` вызывается на таймауте `uccd-activate`, пока поток ещё не прочитал снимок.
2. `orchestrator.rs:3220` (`bee01`, `bee33`) — fallback suspend path использует `tokio::task::spawn_blocking` вместо `run_detached_blocking`.
3. `orchestrator.rs:2112` (`bee01`, `bee33`) — критичные EC-события (`EV_SAFETY`, `MY_FAN_OVER_TEMP`) делят 16-слотовую очередь с hotkey-спамом.
4. `windows_service.rs:648` (`bee01`) — `begin_stop` выставляет `stop_requested` до `report_status?`, вызывая десинхронизацию состояния при сбое.
5. `windows_service.rs:344,978` (`bee01`) — `.ok()` глотает сбой спавна потоков `PowerEventDispatcher` / `periodic_worker`.
6. `facade.rs:1969` (`bee01`) — `revoke_session_leases` строит `SessionIdentity` без `stable_quota_key` (риск утечки `SessionBound` lease на Windows).
7. `dbus_impl.rs:2560-2616,2624-2680` (`bee02`) — `set_charge_start/end_threshold` передают пустое `|| ()` в `run_arbited_write`, выполняя sysfs-запись вне арбитра.
8. `dbus_impl.rs:3140-3200` (`bee02`) — `set_lightbar_power_limit_percent` читает `prev_pct` до лока и без `hw_reconcile_lock` (потерянное обновление / старый откат).
9. `system_info.rs:582-621` (`bee02`) — `OnceLock` навсегда кэширует пустые поля или `"NVIDIA GPU"`, если первый опрос пришёлся на D3cold.
10. `cooling.rs:222-561` (`bee03`) — встроенные кривые `build_builtin_fan_profiles()` ниже `SAFE-HW-003` (`53–75%` @ `80°C`, `83–97%` @ `90°C`), зависят от clamping ниже по стеку.
11. `cooling.rs:3842-3858` (`bee03`) — выход `stop_rx` безусловно выключает вентилятор и помпу СВО даже при ручном рестарте `uccd` под нагрузкой.
12. `cooling.rs:2848-2863` (`bee03`) — `apply_fan_profiles_impl_inner` на ветке `resolved_named` не вызывает `sync_latest_committed_profile`.
13. `cooling.rs:1986,2060-2090` (`bee03`) — гонка между `is_lid_closed()` и выключением LED СВО при одновременном открытии крышки.
14. `lid.rs:163-189` (`bee03`) — 3-секундный debounce отключения AC применяется только к `Suspend`, но не к `Hibernate`/`PowerOff`.
15. `lid.rs:423-425` (`bee03`) — выключение `wake_only_lid_and_keyboard` не восстанавливает ранее отключённые wakeup-ноды.
16. `sleep_state.rs:606-630` (`bee03`) — `prepare_sleep()` оставляет устаревший снимок `was_active=true`, когда демон неактивен.
17. `bin/ucc-sleep.rs:394-409` (`bee03`) — `WakeupPolicy::apply()` мутирует `/sys` до проверки успешности `prepare_sleep_with_ec_handoff()`.
18. `lighting_power.rs:1611-1668` (`bee04`) — `hwEffect` при закрытой крышке не сохраняет unblanked-эффект для открытия, не зовёт `lb.keyboard_changed()` и не обновляет snapshot/baselines.
19. `lighting_power.rs:1559-1580` (`bee04`) — `restore_lid_lighting` делает `.take()` до `cooler.set_rgb(...)` и выбрасывает `Result`.
20. `lighting_power.rs:141-150` (`bee04`, `bee34`) — `EcLidLogoHook` подключается только для `Hidraw` + `Uwcc|WindowsWmi`.
21. `dgpu_tuning.rs:156-205` (`bee05`) — `active_nvml_for_tuning()` возвращает кэш без явной проверки `self.is_dgpu_pci_active()`.
22. `dgpu_tuning.rs:82-94` (`bee05`) — `parse_and_validate_tuning_request` не проверяет границы `pt.offset_mhz` и `undervolt_flatten` pre-lock.
23. `dgpu_tuning.rs:196-205` (`bee05`) — `vfOffsets: []` ставит `dgpu_tuning_active = true`.
24. `cpu.rs:1423-1645` (`bee05`) — `validate_and_reapply_cpu_once` не отслеживает дрейф EPP/boost/turbo/HWP/online cores и глотает ошибку исчерпания попыток.
25. `display_mux.rs:1244-1259` (`bee05`) — fallback к `platform.set_mux_boot_mode` после реальной ошибки EFI без перепроверки `pending_mux_boot_mode`.
26. `display_mux.rs:1244-1266,1318-1325` (`bee34`) — `pending_mux_boot_mode` хранится только в RAM (индикатор «нужна перезагрузка» теряется при рестарте `uccd`).
27. `display_mux.rs:289` (`bee35`) — ошибка чтения `actual_brightness` (`EIO`/`EACCES`) считается успешной верификацией яркости.
28. `nvml_cache.rs:280-290` (`bee06`) — `reapply_nvml_ctgp_if_pending` делает fail-open (`is_active = true`) при любой ошибке чтения `power/runtime_status`.
29. `nvml_cache.rs:1002-1007` (`bee06`) — `read_ctgp_baseline` использует `.unwrap_or(true)` для `runtime_status`.
30. `nvml_cache.rs:870-879` (`bee06`) — `set_nvidia_power_offset_internal_outcome` не проверяет `runtime_status` под `hw_reconcile_lock` (TOCTOU).
31. `nvml_cache.rs:897-899` (`bee06`) — после успешного `set_power_limit_by_bdf` и readback `GpuSuspended` кэш `power_offset` не инвалидируется.
32. `nvml_cache.rs:954-959` (`bee06`) — poisoned `SysfsDevice` обходит живой EC/platform путь в `read_ctgp_baseline`.
33. `adaptive_telemetry.rs:46-67` (`bee06`) — `record_monitor_poll` не сбрасывает истёкший lease до возврата интервала (`250ms` вместо `800ms`).
34. `adaptive_telemetry.rs:46-66` (`bee06`) — глобальный `last_poll` без разбивки по клиентам удерживает режим `TURBO` от двух медленных клиентов.
35. `profile_tx.rs:146-188` (`bee07`) — `apply_fan_and_device_state_locked_checked` без `TxUndo`; ошибки `apply_active_cooler_targets_locked` не попадают в `device_ok`.
36. `profile_tx.rs:1388-1391` vs `profile_rollback.rs:841-843` (`bee07`) — асимметрия обработки `Unsupported` при readback `ODM`.
37. `profile_tx.rs:3439-3460` (`bee07`) — сбой `record_stage_applied(SETTINGS)` после `save_with_gate` оставляет `self.settings` в RAM устаревшим.
38. `profile_rollback.rs:698-779,1068-1197` (`bee07`) — на конкурентном direct commit предпочтение `latest.hw_*` перед `last_direct_*`.
39. `profile_readback.rs:152-160` (`bee07`) — `.unwrap_or(true)` при чтении `online` CPU.
40. `profile_tx.rs:5932-5947` (`bee07`) — синхронный `replay_and_recover()` под `tx_journal_io_lock` на каждом коммите после 50% размера журнала.
41. `ec_ext_backend.rs:478-568` (`bee34`) — `ac_auto_boot`, `lightbar_battery_json`, `fan_switch_speed` не сохраняются в `settings.json`.
42. `ec_ext_backend.rs:281-319` (`bee34`) — `reapply_volatile_ec_state_best_effort()` пропускает `charge_start_threshold`.
43. `uccd/uccd.service:21`, `nix/nixos-module.nix:132` (`bee08`) — нет явного `KillMode=`, узкий запас `TimeoutStopSec=10s`.
44. `uccd/uccd.service:18`, `nix/nixos-module.nix:123` (`bee08`) — `ExecStopPost=-...` маскирует все ненулевые коды выхода `ucc-hardware --fan-auto`.
45. `bin/ucc-hardware.rs:41-45` (`bee08`) — `load_with_recovery().ok()` молча падает обратно на `"auto"`.
46. `bin/ucc-import-check.rs:269-277` (`bee08`) — нет проверки взаимоисключения между каноническим и alias-ключами кривых (`tableCPU`/`cpu`).
47. `uccd/com.uniwill.uccd.conf:14-56` (`bee08`, `bee32`) — `context="default"` разрешает любым локальным аккаунтам слать `method_call` (всё держится на in-daemon Polkit).
48. `uccd/com.uniwill.uccd.policy:29-37` (`bee08`, `bee32`) — `control` разрешает активным пользователям менять кривые без пароля (multi-seat риск).
49. `packaging/systemd/ucc-desktop-tray.service:23-24` (`bee08`) — нет `LockPersonality=yes` и `RestrictSUIDSGID=yes`.
50. `PKGBUILD:31` (`bee08`) — плейсхолдер `_release_sha256='0000...'` (заполнить в `cargo xtask release`).
51. `crates/uccd/src/backend/dbus_impl.rs` (`bee09`) — нет inline unit-тестов; 0 проверок `fdo::Error` в legacy-тестах.
52. `crates/uccd/src/backend/cooling.rs` (`bee09`) — нет единого матричного теста одновременного отказа сенсоров + poisoned BLE + deadman lease.

#### `ucc-daemon-core`, `ucc-config`, `ucc-contracts`, `ucc-core`, `ucc-dbus`
53. `ucc-daemon-core/src/thermal_pid.rs:12-13,124-129` (`bee11`) — диапазон `0.0..=125.0` расходится с `telemetry::is_valid_temperature_c` (`1.0..=150.0`), спайк `>125°C` сбрасывает PL1 обратно к 45 Вт.
54. `ucc-daemon-core/src/thermal_pid.rs:81-91,154-175` (`bee11`) — не валидируются `f64`-поля `ThermalPidConfig` (NaN отравляет `integral_mw` и даёт `pl1_mw=0`).
55. `ucc-daemon-core/src/executor_helpers.rs:727-790` (`bee11`) — `dispatch_fan_profiles_command` не проверяет `ThermalSafetyState::{Emergency, SensorInvalid}`.
56. `ucc-daemon-core/src/telemetry.rs:229-245,253-271` (`bee11`, `bee13`) — `cpu_temp_seen`/`gpu_temp_seen` навсегда ставятся в `true` даже на невалидном (`NaN`/`0.0`) сэмпле.
57. `ucc-daemon-core/src/tx.rs:695-705` (`bee12`) — при `CasOutcome::StaleRev` журнал пишет `Compensated`, а память ставит `Superseded`.
58. `ucc-daemon-core/src/state.rs:815-822` (`bee12`) — несовпадающий домен времени может навсегда зафиксировать `committed_at_ns` в будущем и заморозить P4 readback.
59. `ucc-daemon-core/src/ports.rs:233-242` (`bee13`) — `ArbiterCommandPort::dispatch` не проверяет истечение `cmd.deadline` и не режет timeout.
60. `ucc-daemon-core/src/executor.rs:820-831` (`bee13`) — `idempotency_cv.wait_timeout` ждёт полный интервал без перепроверки `awake_now()`.
61. `ucc-config/src/settings.rs:48-55`, `manager.rs:699-711` (`bee15`) — `CustomFanProfile` без `#[serde(flatten)]` молча теряет top-level ключи кривых.
62. `ucc-config/src/manager.rs:768-898`, `legacy.rs:956-1089` (`bee15`) — пустые массивы кривых `[]` проходят валидацию вопреки сообщению `2..=512`.
63. `ucc-config/src/migrate_v1_to_v2.rs:581-585` (`bee14`) — `revocationFloor` парсится через `serde_json::from_str` на ненормализованном v1 JSON.
64. `ucc-config/src/migrate_v1_to_v2.rs:592,931` (`bee14`) — хардкод `Some(0o600)` затирает `0o644` при миграции/откате системного конфига.
65. `ucc-config/src/persistence.rs:2594-2597` (`bee14`) — `existing_mode` не ограничивается сверху при `mode == None`.
66. `ucc-config/src/persistence.rs:1862-1878,2062-2104` (`bee14`) — ошибки чтения `.bak` трактуются как «бэкап отсутствует», перезаписывая здоровый бэкап.
67. `ucc-config/src/migrate_v1_to_v2.rs:108-136` vs `manager.rs:319-332` (`bee14`) — расхождение дефолтного пути при отсутствии обоих файлов (`/etc/ucc/settings` vs `settings.json`).
68. `ucc-config/src/manager.rs:146-163` (`bee14`) — `entry_exists` вместо `entry_present_or_denied` скрывает `PermissionDenied`/`ELOOP`.
69. `ucc-contracts/src/action.rs:1711-1895` (`bee16`) — неизвестные top-level ключи `powerDevices` классифицируются как `Control` вместо fail-closed `ManageHardware`.
70. `ucc-core/src/cooling.rs:193-194,207-259` (`bee16`) — `MIN_CRITICAL_SPEED_PERCENT = 50` и `MIN_EMERGENCY_SPEED_PERCENT = 80` ниже `SAFE-HW-003` (`80`/`100`).
71. `ucc-core/src/schema_v2/mod.rs:391-489` (`bee16`) — нет `HotkeyConfigV2::validate()`.
72. `ucc-core/src/schema_v2/profile.rs:15-17` vs `cpu.rs:8-9` (`bee16`) — верхний предел TCC `105` (v1) vs `120` (v2 AMD).
73. `ucc-core/src/schema_v2/profile.rs:285-296` vs `profile.rs:107` (`bee16`) — расхождение enum `LidCloseAction` (`screen_off`/`lock` отсутствуют в v2).
74. `ucc-core/src/dto.rs:1022-1044` (`bee16`) — `LegacyProfileDto::from_profile` молча насыщает `u32 > i32::MAX`.
75. `ucc-core/src/dto.rs:1244-1266` (`bee16`) — `LegacySettingsDto` не валидирует `charge_start/end_threshold` при десериализации.
76. `ucc-dbus/src/proxy.rs:1040,1072` (`bee18`) — `call_with_timeout` возвращает `Failure(...)`, не распознаётся `is_disconnect_error` для retry идемпотентных чтений.
77. `ucc-dbus/src/proxy.rs:1040-1180`, `ec_ext_dbus.rs:198` (`bee18`) — reconnect-хелперы хардкодят system bus и `com.uniwill.uccd`.
78. `ucc-dbus/src/interface.rs:840-4090` (`bee18`) — legacy-методы возвращают пустые сентинелы при `AccessDenied`/таймаутах.
79. `ucc-dbus/src/interface.rs:270`, `ipc.rs:889` (`bee18`) — `profile_label_within_limit` не проверяет пустоту/пробелы/control-символы.
80. `ucc-dbus/src/auth.rs:451-540` (`bee32`) — глобальные семафоры Polkit (`4` Control / `4` ManageHardware) можно временно занять двумя зависшими запросами.
81. `ucc-dbus/src/ipc.rs:25,220-265` (`bee32`) — клиентский потолок ответа 16 MiB DOM JSON (риск по памяти для ограниченных клиентов).

#### `ucc-hardware`, `ucc-lighting`, `kernel/uwcc-rs`, `ucc-cli`, `desktop/session`, `xtask`, `sim`
82. `ucc-hardware/src/uwcc/ec_features.rs:42-43,527-532` (`bee19`) — `WHISPER_MASK = 0x60` сбрасывает `0x07C5 BIT(5)` (`OEM_BYTE5_LOGO_BIT`).
83. `ucc-hardware/src/uwcc/ec_features.rs:217,221,222`, `mod.rs:2572,3358-3364`, `ramfan.rs:726-732` (`bee35`) — откаты `ec_write` проглатывают ошибки без логирования.
84. `ucc-hardware/src/cpu/worker.rs:286-308` (`bee20`) — одна ошибка readback EPP навсегда выставляет `no_epp_write_quirk = true`.
85. `ucc-hardware/src/cpu/worker.rs:101-116` (`bee20`) — `.unwrap_or(false)` на `read_online()` может выключить онлайн-ядро при откате.
86. `ucc-hardware/src/cpu/worker.rs:125-136` (`bee20`) — `prev_gov`/`prev_epp` снимаются только с первого ядра.
87. `ucc-hardware/src/cpu/controller.rs:500-528` (`bee20`) — `set_enabled_cores` подставляет противоположный bool при `online == None`.
88. `ucc-hardware/src/cpu/controller.rs:584-596,312-316` (`bee20`) — медиана `scaling_available_frequencies` берётся без сортировки.
89. `ucc-hardware/src/cpu/worker.rs:582-625` (`bee20`) — ошибки чтения governor/EPP маскируются как «валидно».
90. `ucc-hardware/src/nvml_tuning/nvapi_vf_types.rs:274-381` (`bee21`) — разреженная `vf_points_mask` итерируется по `0..count_ones()` вместо проверки битов.
91. `ucc-hardware/src/nvml_tuning/ops.rs:549-607` (`bee21`) — пропускается откат полей, если pre-read вернул `Ok(None)`.
92. `ucc-hardware/src/nvml_tuning/ops.rs:267-347` (`bee21`) — `locked_clocks` keyed по сырому `*mut c_void` вместо PCI BDF.
93. `ucc-hardware/src/nvml_tuning/nvapi_vf.rs:172-203` (`bee21`) — `reset_vf_curve_for_bdf` превращает ошибки NvAPI в `Ok(false)` (ложный успех).
94. `ucc-hardware/src/nvml_tuning/nvapi_vf_types.rs:344-350` (`bee21`) — `build_curve_control` обходит `MIN_VF_OFFSET_MHZ` (`-1000`).
95. `ucc-hardware/src/uwcc/mod.rs:1126-1129,1159` (`bee22`) — `voltage_mv` читается даже без подключённого AC/PD.
96. `ucc-hardware/src/windows_wmi.rs:822-846` (`bee22`) — лишняя запись `0x07D0` без проверки `prev_start != start_percent` (износ EEPROM).
97. `ucc-hardware/src/bluez_cooler.rs:1199-1211` (`bee23`) — backoff без jitter и с нулевым минимумом при `backoff == 0`.
98. `ucc-hardware/src/bluez_cooler.rs:219-360` (`bee23`) — `DiscoveryGuard`/`ConnectCleanupGuard`/`PendingStopGuard` в `Drop` не делают async cleanup вне Tokio.
99. `ucc-hardware/src/bluez_cooler.rs:845,640,863-965,1123-1135` (`bee23`, `bee33`) — локи `adapter_lock`/`device_lock`/`AdapterDiscoveryState` держатся через длинные RPC без учёта оставшегося бюджета.
100. `ucc-hardware/src/cooler.rs:220-230` (`bee23`) — `validate_tx_packet` не проверяет `CMD_RGB raw[6] <= 0x04` и padding-байты.
101. `ucc-lighting/src/hid_transport.rs:2372-2561` (`bee24`) — ретраи полной Flash-записи без проверки `0x88`; пропуск `Stop FX` на `FourZone`; пропуск `ensure_lightbar_ec_power_on` на `7000`; `cached_brightness` не обновляется на `7001`.
102. `ucc-lighting/src/hid_transport.rs:2644-2796` (`bee24`) — частичные кадры и неполный rollback на `PerKey126`/`FourZone` (`0x14` слоты).
103. `ucc-lighting/src/lightbar.rs:1086-1095,1558-1591,1798-1970,2213-2222` (`bee25`) — `keyboard_changed()` и завершение анимации затирают `hw_effect` статическим RGB на `lid_logo`/передней панели.
104. `kernel/uwcc-rs/src/uwcc_rs.rs:413-444` (`bee26`) — `uwcc_rs_ioctl_ec_write` не вызывает Rust-хелперы `is_manual_fan_*`.
105. `kernel/uwcc-rs/include/uapi/uwcc.h:155-169` (`bee26`) — нет Rust-зеркала `struct uwcc_heartbeat` (24B) и compile-time `size_of` проверки.
106. `kernel/uwcc-rs/src/uwcc_rs.rs:229-243` (`bee26`) — `uwcc_ktime_get_ns()` вызывается до `uwcc_state_lock`.
107. `kernel/uwcc-rs/src/acpi_shim.c:2617,2977` (`bee27`) — `system_freezable_wq` (проверить для ядра 7.3) и объявление `bool fan_restore_needed` после кода (`-Wdeclaration-after-statement`).
108. `crates/ucc-cli/src/commands/ec.rs:102`, `cooler.rs`, `dgpu_tuning.rs:209-225`, `keyboard.rs:365-379` (`bee28`) — `range(1..)` вместо `1..=1440`, нет `fan-off`/`pump-off`/`auto-control`, лишний второй `UccdProxy`, невалидный JSON уходит в D-Bus, прочие D-Bus parity gaps.
109. `crates/ucc-session-agent/src/main.rs:2224-2269,2794-2807` (`bee29`) — in-flight `alert_notify_task` не отменяется при рестарте демона уведомлений (риск закрытия чужого уведомления).
110. `crates/ucc-desktop/src/tray.rs:1-552` (`bee29`) — файл всё ещё присутствует и экспортирован вопреки запланированному удалению.
111. `crates/xtask/src/{formal_check,phase3_check,layer_freeze}.rs`, `arch_docs/{evidence,crypto}.rs`, `maintenance.rs:622` (`bee30`, `bee35`) — текстовый поиск `#[kani::proof]`, хардкод `1.2.0` в `phase3_check`, обход `layer_freeze` через `package = ...`, `CARGO_TARGET_DIR` в `crypto.rs`, проглатывание `self.save()` в `maintenance.rs`.
112. `tools/ucc-safety-contract/src/{catalog.rs:384-425,oracle.rs:942-995,2065-2100,3541-3550}` (`bee31`) — отсутствует `0x07D0` в allowlist, multiset-подсчёт переходов вместо per-entry, ложные нарушения RMW без `prior_value`, константный fallback SHA-256 при ошибке сериализации.

*(Полный список P2 по GUI и i18n вынесен в раздел 5 для удобства навигации.)*

### 4.4. P3 — Низкий приоритет / гигиена / полировка

Краткий дедуплицированный перечень (все 93 пункта из отчётов `bee01..bee40` учтены):
- **Backend / Core (`bee01..bee16`, `bee33`, `bee35`):** `spawn_detached_blocking_inner` синхронный `join()` (`orchestrator.rs:321`); `SleepWorker::drop` 25 мс (`orchestrator.rs:2835`); `ScopedLiveHardwarePort` busy-sleep 1 мс (`facade.rs:150`); `stop_daemon` безусловно удаляет PID-файл после 200 мс (`main.rs:515`); дубль `prepare_first_instance()` (`main.rs:1045`); `Vec::remove(0)` (`windows_service.rs:647`); `SupersededReconciled` возвращает `false` в `set_state_map`/`set_batch_state_map` (`dbus_impl.rs:1495,1670`); `resolve_platform_backend_choice` вместо `_checked` (`system_info.rs:1045`); пересчёт `next_power_request_expiry_ns` (`dbus_impl.rs:4641`); `requeue_front` аварийнаяочередь (`cooling.rs:3212`); `Ok(Ok(()))` перед `BLE_WRITE_GAP` (`cooling.rs:3847`, `bee10`); дефолт 50 °C при отсутствии датчика (`cooling.rs:1954`); ранний `water_cooler_connected = true` (`cooling.rs:3638`); `let _ = timeout(..., sess.disconnect())` (`cooling.rs:3351,3396,3491,3590,3840`); `clamp(0, 30)` vs `1..=30` для `timeout` (`lighting_power.rs:2360`, `bee10`, `bee34`); мёртвые match-ветки в `charging.rs:3541`; `policy_json_matches_meta` строковый парсинг (`profile_tx.rs:40`); `BTreeMap` сортировка `cpu10` до `cpu2` (`cpu.rs:1244`); `u128` в `cpu_load_l2.rs:125`; `card >= 0` в `display_mux.rs:976`; `has_baseline` без `stored_bdf == dgpu_bdf` (`nvml_cache.rs:250`); очистка кэша при неудачном rollback (`nvml_cache.rs:678,743,916`); `saturating_sub` (`nvml_cache.rs:736`); округление `base_w` (`nvml_cache.rs:854`); ретраи lazy-init NVML (`nvml_cache.rs:128`); монотонный `last_poll` и `checked_add` (`adaptive_telemetry.rs:48,56`); dead code / комментарии в `ucc-hardware.rs`, `ucc-import-check.rs`, `uccd.service:76`, `ucc.spec`/`debian/control`; 11 `assert!(*.is_ok())` и 13 модулей без inline-тестов (`bee09`); `unknown_domains` в `tx.rs:669`; удержание `entries` при сбое pre-dispatch (`tx.rs:285`); anti-windup в `thermal_pid.rs:134`; `FAN_TEMP_MAX_C` / control-chars / `to_json_pretty()` (`ucc-config`); `BTreeMap` O(N²) в `ucc-contracts/src/dto.rs:103`; проверка SID в `privilege.rs:58`; `u128` в `downsample_to_ec_16`; `deny_unknown_fields` единообразие; whitespace ID в `controllers.rs:64`; откат EC-гейта в `apply_lightbar`; `profile_gen` в `CpuDomainController`.
- **Hardware / Lighting / Kernel / CLI / Security / CI (`bee18..bee32`, `bee35`):** `DEFAULT_READ/WRITE_RPC_TIMEOUT` в `interface_offload.rs:238`; порядок auth-before-parse для legacy mutators (`interface.rs`); LRU вместо FIFO в `auth.rs:130`; инвалидация `unix_user_cache` на `NameOwnerChanged` и усечение `sender` в логах (`auth.rs`); `read_ec_u16_le` tear-free (`uwcc/mod.rs:1244`); `0xFF` sentinel в `BAT_CELL_TOPOLOGY` (`uwcc/mod.rs:1174`); `cycle_count == 0` (`uwcc/mod.rs:1203`); документация `0x00 -> 330W` (`uwcc/mod.rs:1940`); `target_percent == 0` в `start_storage_drain`; `has_deadman()` лишний ioctl (`uapi.rs:348`); `0x0751` при `reset_to_rom_table_controller`; `PumpVoltage::V12` `#[deprecated]` (`cooler.rs:50`); `FanTarget::Off` при 0% (`cooler.rs:1058`); `parse_gddr_temp` `1..=120` (`nvapi_vf_types.rs:384`); P0 vs current pstate в телеметрии (`nvml.rs:2383`); `self.protocol_delay` вместо `sleep(5ms)` (`hid_transport.rs:1312`); `compile-core.sh` `${VAR:-}`; `BUILD_BUG_ON(UWCC_SMRW_TABLE_LIMIT > 256)` (`acpi_shim.c:1357`); `req.data[len..]` zeroing (`uwcc_rs.rs:460`); `WMI_RING_CAPACITY` в `validation_gen.rs`; `try_get_active_profile_json()` в `ucc-cli`; `skip_next` флаги в `ucc-cli/src/lib.rs:176`; `charge_now * voltage_now` fallback в `ucc-desktop/src/telemetry.rs:430`; `poll_ms` +1 мс в `pidfd.rs:151`; `UCC_DRM_ROOT` `is_absolute()` в `session-agent`; `#[cfg(test)]` обрезка в `parsers.rs:344` и `badge_stats.py:183`; алиасы в `test_hygiene.rs:64`; токен `version` в `release.rs:188`.
- **i18n / GUI (`bee17`, `bee36..bee40`):** переименование `Message::Screenshot` → `DisplayBrightness` (`core.rs:212`); префиксы `M18 ·`/`M19 ·` в пользовательских строках (`core.rs:195,218`); 24 неиспользуемых ключа `Message`; 18 EN / 16 RU дублей значений; неиспользуемый `Language::cardinal`; устаревшие строки `"1.2.0 / 1.3 β"` и `"Slint 1.19"` в `about_view.slint`; `Scene::time` `min(5)` и `max_brightness.max(1)` (`effects.rs:257,295`); `boot_flash_summary()` двойной пробел при неизвестном `ctrl`; `wheel-*` мёртвый код и неиспользуемые импорты в `peripherals.slint`; `lb-welcome` пустые `on-text`/`off-text`; `root.lab.rows[idx]` без проверки длины; `DropdownPicker` не закрывается при ресайзе/скролле; `ProfileHeroCard` жёсткие ширины; `DaemonStatusCard` accessibility; `rapl pid` поиск по 1 символу; `cpu_avg_load.unwrap_or(0)`; `theme-toggle` выход из HC; `home-move` проверка длины; `time_series.slint` hover Y-pill в unified режиме; `create-profile` мутация до ответа демона.

---

## 5. Детальный разбор GUI и визуального аудита (67 PNG)

Все 5 GUI-пчёл (`bee36..bee40`) провели построчный аудит Slint/Rust-кода и визуальную инспекцию рендеров из `/tmp/ucc-ui-audit-renders/`:

| Зона | Пчела | PNG-файлы | Статус и ключевые дефекты |
|---|---|---|---|
| **Shell, Header, Sidebar, Overlays, Overview, Monitor, Changes/Undo** | `bee36` | 22 PNG (`overview`, `overview-hover`, `dashboard`, `dashboard-wide`, `monitor`, `monitor-hover`, `center`, `changes`, `notifications`, `osd`, `search`, `offline`, `compact`, `narrow`, `narrow-hover`, `summary-compact`, `threads`, `processes`, `unified`, `light`, `hcDark`, `hcLight`) | **Визуально чисто** (нуль P0/P1, хороший контраст во всех темах). Дефекты P2: английские кнопки `"Front"`/`"Logo"` в RU (`dashboard-wide.png`, `overview.slint:351`); `metric_tile.slint:119` сравнивает display-строку `== "dGPU"`; `home-rgb` хардкодит цвет `(150,102,238,209)`; `home-boost` оптимистичный без сверки с ответом; `display-slider` шлёт `unapplied`; `total_profiles` считает скрытые встроенные; `ShellChangesPopover` без `ScrollView`/`clip`; `ShellHeader` без `overflow: elide`. *Рендер:* `overview-hover.png` побайтово равен `overview.png`. |
| **Cooling, Curves, Presets, Water Cooler** | `bee37` | 10 PNG (`curves`, `fan`, `fan-hover`, `fan-compact`, `pump`, `pump-hover`, `manual`, `auto`, `dropdown`, `templates`) | **1 P0 + 3 P1.** **P0-01:** `"curve-end" => {}` не чистит `vm.curve_drag`. **P1-32:** `fan-compact.png` — клиппинг кнопок «Сбросить»/«Отменить» в тулбаре справа. **P1-33:** общий `"fan-name"` между Tab 1 и тулбаром Save. **P1-34:** `auto.png`/`manual.png` — нет живого напряжения помпы в шапке и кнопки disconnect. **P2:** `dropdown.png` побайтово равен `curves.png` (меню не открыто); мёртвый `water` action; `curve_trail` не масштабирует канал помпы `c==3`; английские `"Off"`/`"Static"`/`"Breathe"`/`"Colorful"`/`"BreatheColor"` на `pump.png`/`manual.png`. |
| **Profiles, Power, dGPU (V/F, MUX)** | `bee38` | 12 PNG (`profiles`, `comparison`, `cores`, `automation`, `power`, `battery`, `rapl`, `d3cold`, `d3cold-hover`, `gpu-compact`, `gpu-sleep`, `igpu`) | **2 P1, все 12 PNG визуально чистые.** **P1-35:** `ui.set_edit_builtin(false)` захардкожен. **P1-36:** непрерывный `RangeSlider` шлёт недискретные значения при `avail.len() > 6`. **P2:** таблица сравнения автопереключения пропускает `PowerSlot::WaterCooler`; пунктирная стоковая V/F кривая рисуется через `i % 2 == 0`; негвардированный `root.readings[0]`/`limits[2]` в `dgpu.slint:142`; подпись целевого напряжения `54px` может обрезаться справа (`dgpu.slint:358`). |
| **Peripherals, Keyboard, Lightbar, Logo, Boot Flash / `0x88`** | `bee39` | 6 PNG (`keyboard`, `iso`, `lightbar`, `logo`, `effects`, `fx-compact`) | **Нуль P0/P1.** **P2:** в `iso.png` 105-я клавиша получает `zone == 104` и становится некликабельной на 104-зонной клавиатуре (`Выбрано · 2 / 104` при `ISO · 105`); `fx-compact.png` — `PeripheralsBacklightEditor` без stacked-фоллбэка на `< 720px`; `color-popup` с жёстким `y: -214px` может обрезаться сверху; кнопка Save lighting profile не триммит и не проверяет дубликаты. |
| **Settings, EC Controls, Utility, Lab, IPC** | `bee40` | 15 PNG (`appearance`, `language`, `devices`, `about`, `diagnostics`, `experimental`, `experimental-en`, `experimental-compact`, `lab17`, `lab18`, `lab19`, `lab-compact`, `pen`, `plugins`, `filtered`) | **2 P1, визуальных наложений нет.** **P1-37:** `language.png` — кнопка Reset видна при дефолтном `Ctrl+K` (сравнение с `"Ctrl+Space"`). **P1-38:** `effective-alpha` проверяет `p.theme >= 2` вместо `effective_theme`. **P2:** 4 EC v2 команды (`ec-lightbar-limit`, `ec-lightbar-bat`, `ec-fan-switch`, `ec-tcc-amd`) без UI-контролов; `appearance.png` дублирует `"Рендеринг интерфейса"` на двух строках; `experimental.png` и `diagnostics.png` содержат английские заголовки/строки сенсоров (`CPU Temp`, `EC, Power & Battery Sensors`, `Display MUX`, `BIOS / EC`); фиксированный `height: 46px` у `TouchArea` в `about_view.slint`; фиксированный `height: 22px` без `elide` в `diagnostics_view.slint`. |

---

## 6. Рекомендуемый порядок исправления

1. **Блокеры (P0 + Safety/Persistence/Concurrency P1):** `P0-01` (`curve-end`), `P1-01` (`run_arbited_write`), `P1-31` (`remove_var` до спавна `ucc-ipc`), `P1-16..P1-19` (`ucc-daemon-core` TX/base_profile/WC gate), `P1-20` (`PreparedVfWrite` `session_epoch`), `P1-22` (`set_fans_auto` логи), `P1-23` (`bluetooth.service` в NixOS), `P1-24` (унификация `SAFE-HW-003`).
2. **Персистентность и Boot Flash/Lighting:** `P1-02..P1-08`, `P1-14`, `P1-15`, `P1-09..P1-13` (с уточнением точной строки `set_webcam_internal` в `profile_tx.rs`).
3. **GUI, CLI и CI-гейты:** `P1-32..P1-38`, `P1-26..P1-30`, `P1-25` (недостающие тесты boot Flash и WC shutdown).
4. **Пакет P2/i18n:** локализация оставшихся EN-строк (`bee17`/`bee36`/`bee37`/`bee40`), удаление мёртвого кода, выравнивание компактных рендеров (`fan-compact.png`, `fx-compact.png`) и пересборка эталонов `dropdown.png` / `overview-hover.png`.
