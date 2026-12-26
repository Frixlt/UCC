# Changelog

## В разработке

## 1.3.0-rc.1 — 2026-12-25

Кандидат-релиз **ucc-rusted `1.3.0-rc.1`**: полный переход на чистый стек **Rust / Slint** (`ucc-ui` вместо удалённого C++20/Qt6 `ucc-gui`), добавление крейта локализации **`ucc-i18n`** (ICU4X `2.4`), расширение D-Bus API до **161 метода и 7 сигналов**, добавление **`ucc-cli dgpu-tuning`** и режима **`ucc-ui --lab`** / `UCC_LAB=1`, синхронизация всех **10** версионируемых манифестов и исправления поведения `ucc-cli` и `run-preview.sh`. Подробные заметки о релизе:
[English](docs/releases/1.3.0-rc.1.md) | [Русский](docs/releases/1.3.0-rc.1.ru.md).

- **Чистый Rust / Slint GUI (`crates/ucc-ui`, `crates/ucc-i18n`, `third_party/softbuffer`):**
  - Удалены устаревшие C++20/Qt6 директории (`ucc-gui/`, `ucc-desktop/`, `libucc-dbus/`, `CMakeLists.txt`, `libucc-dbus/CMakeLists.txt`).
  - Добавлен автономный интерфейс **`ucc-ui`** (`1.3.0-rc.1`, `rust-version = "1.95"`, `#![forbid(unsafe_code)]`) на базе **Slint `=1.19.1`**, `i-slint-backend-winit` (`gpu-femtovg` + `renderer-software`) и вендоризованного `softbuffer 0.4.8` (`third_party/softbuffer`).
  - Добавлен крейт интернационализации **`ucc-i18n`** (`1.3.0-rc.1`, `rust-version = "1.89"`, `#![forbid(unsafe_code)]`) на базе **ICU4X `2.4`** (`icu_locale_core`, `icu_plurals`).
  - Скрипт `scripts/check_gui_ldd.sh` обновлён под проверку `ucc-ui` (запрет `libQt6*`, `KF6`, `Qt6Qml`, `Qt6Quick`, `Qt6Bluetooth` и разделяемого `libucc-dbus.so`).
- **D-Bus API (`crates/ucc-dbus`):** интерфейс `com.uniwill.uccd` / `de.uniwill.uccd` расширен до **161 `#[zbus(name)]` метода** и **7 сигналов** (при сохранении потолка IPC `256 KiB` и запрета `PumpVoltage::V12`), включая **`GetDGpuTuningJSON`**, **`SetDGpuTuningJSON`** и **`ResetDGpuTuning`**.
- **CLI и предпросмотр (`crates/ucc-cli`, `crates/ucc-ui`, `run-preview.sh`):**
  - Добавлена и задокументирована подкоманда **`ucc-cli dgpu-tuning {status|set|undervolt|reset}`** (всего **30 подкоманд `ucc-cli`**, включая `ec`, `mux`, `diagnostics`, `migrate`, `lightbar`, `hotkeys`, `run`, `export`, `import`, `reset`).
  - Добавлен CLI-режим «Стенд» **`ucc-ui --lab`** (также активируется через `UCC_LAB=1` / `true`).
  - `charging set-thresholds` на железе только с верхним порогом (`end-only`) предупреждает в `stderr`, пропускает `start`, применяет `end` и возвращает JSON `{"ok":true,"partial":true,"appliedStart":false,"appliedEnd":true,"warning":"..."}` с кодом `0`.
  - `diagnostics` на Linux возвращает `{"diagnostics":...,"ec_diagnostics":...}` (при ошибке EC сохраняет `diagnostics`, выставляет верхнеуровневый `ok: false` / `error` и возвращает код `2` для транспортных ошибок / `1` для остальных). На Windows зафиксирована асимметрия заглушек (`ec`, `lightbar power-limit`, `lightbar battery` завершаются с кодом `1`; `diagnostics` — с кодом `0`).
  - `run-preview.sh` выставляет `UCC_READ_ONLY_PREVIEW=1` и предупреждает, если не переданы флаги `--mock-window` / `--mock-battery` (доступные только с `--features render-png`).
- **Упаковка и 10 манифестов:** все **10** версионируемых манифестов (`Cargo.toml`, `tools/Cargo.toml`, `crates/ucc-i18n/Cargo.toml`, `crates/ucc-ui/Cargo.toml`, `PKGBUILD`, `ucc.spec`, `package.nix`, `debian/changelog`, `kernel/uwcc-rs/dkms.conf`, `kernel/uwcc-rs/packaging/arch/PKGBUILD`) синхронизированы на `1.3.0-rc.1`; команда `xtask capture-gallery` помечена как выведенная из эксплуатации (retired).
- **Документация:** обновлены `README.md`, `README.ru.md`, `CHANGELOG.md`, `CONTRIBUTING.md`, `SECURITY.md`, `THIRD_PARTY.md`, `PROJECT_ORIGINS.md`, `docs/CLI_REFERENCE.md`, добавлены `docs/releases/1.3.0-rc.1.{md,ru.md}`, восстановлен паритет заголовков в `docs/releases/1.0.0-rc2.ru.md`.

## 1.2.0-rc.3 — 2026-12-20

Кандидат-релиз (canary) **ucc-rusted `1.2.0-rc.3`**: полная синхронизация документации репозитория под `v1.2.0`, исправление таймаута сборки Arch-пакетов в `PKGBUILD` `check()`, отвязка PR-теста `tests/test_arch_docs.py` от дрейфа `Git HEAD` при сохранении полной проверки PQC-подписей и переподписанная гибридная аттестация (`ML-DSA-87 + Ed25519`) **`40/47`** требований (`7/47` остаются `open`). Подробные заметки о релизе:
[English](docs/releases/1.2.0-rc.3.md) | [Русский](docs/releases/1.2.0-rc.3.ru.md).

- **Arch Linux `PKGBUILD` и `release.yml`:** в `PKGBUILD` (`check()`) добавлен `CARGO_PROFILE_RELEASE_LTO=off` для компиляции `--release`-тестов (релизные бинарники в `build()` сохраняют `lto = "thin"`), а для джоба `arch-packages` в `.github/workflows/release.yml` увеличен `timeout-minutes` с `45` до `60`.
- **Тесты PQC-аттестации:** в `tests/test_arch_docs.py` (`test_live_repo_release_gate_is_blocked_until_evidence_verified`) отфильтрована только ошибка дрейфа `Git HEAD` для пост-аттестационных PR; проверки подписей, ключей, схем и SHA-256 артефактов, а также строгий `scripts/check_arch_docs.py` (`--mode rc-gate` / `--mode release-gate`) сохранены без ослаблений.
- **Документация:** синхронизированы `README`, `CHANGELOG`, `DBUS_API`, `CLI_REFERENCE`, `MIGRATION_AND_RECOVERY`, `ARCHITECTURE`, `UWCC_DRIVER`, `HARDWARE_MATRIX`, `BUILDING`, `TESTING`, `WINDOWS_PORT`, `COMPARISON`, `docs/releases/1.2.0-rc.3.{md,ru.md}` и `uccd/uccd.8`.
- **Зависимости и CI (PR #94, #95, #96):** обновлены `arc-swap 1.9.5` (фикс upstream type-confusion #210), `tokio 1.54.2`, `tracing 0.1.45`, `tracing-subscriber 0.3.24`, `ksni 0.3.9`, `syn 3.0.10`, `toml_edit 0.25.22`, `ml-dsa 0.1.3` (`module-lattice 0.2.7`) в `tools/Cargo.lock` и 11 GitHub Actions с SHA-pinning.

## 1.2.0-rc.2 — 2026-12-20

Кандидат-релиз (canary) **ucc-rusted `1.2.0-rc.2`** (**`946` non-merge коммитов с `v1.1.3`**): объединяет архитектуру **Phase 3 / `1.2.0`**, исправления Wave 1–12, живую аппаратную приёмку на `MECHREVO YAOSHI Series-X6AR55xY` (`0x1A`), гибридную постквантовую аттестацию (`ML-DSA-87 + Ed25519`) **`40/47`** требований (`7/47` остаются `open` до завершения 7-дневного canary и кросс-ОС HIL) и фикс таймаута `Release Staging`. Подробные заметки о релизе:
[English](docs/releases/1.2.0-rc.2.md) | [Русский](docs/releases/1.2.0-rc.2.ru.md).

- **CI и сборка:** в `.github/workflows/release.yml` (джоб `verify`) отключён `ThinLTO` для компиляции `--release`-тестов (`CARGO_PROFILE_RELEASE_LTO: "off"` только на шаге `Run workspace tests`; релизные бинарники собираются с `lto = "thin"`) и увеличен `timeout-minutes` с `30` до `60`, чтобы исключить таймаут линковки тестовых бинарников на `ubuntu-24.04`.
- **Состав workspace и бинарники:** **12** корневых крейтов + **9** крейтов `tools/` (`ucc-stand-ui`, `ucc-e6-registry` и др.); бинарники `uccd`, `ucc-cli`, `ucc-desktop-tray`, `ucc-session-agent`, `ucc-gui` (Qt6), вспомогательные утилиты `ucc-hardware`, `ucc-sleep`, `ucc-import-check`.
- **D-Bus и границы безопасности:** **137 методов** + **7 сигналов**, лимит IPC **`256 KiB`**, строгий отказ для `PumpVoltage::V12`, `is_deadman_lease_claimed`.
- **Ключевые функции:** M16 (`UccdFacade`, `ProfileTxEngine`, `HardwareArbiter` P0–P4), событийные воркеры M15.9, `OemMagicVariable` EFI MUX (`offset 0x62`), ограничитель мощности Lightbar `048D:7001` (`10–100%`, по умолчанию `39%`) + `TriggerLightbarNotification`, RamFan 1.5 (`0–100%` + изоляция Boost), `ucc-stand-ui`, `STAND.DRIVER` / `STAND.TIER2`, E6 PQC (`ML-DSA-87 + Ed25519`, `40/47` верифицировано, `7/47` `open`), CI Windows GNU/MSVC для **11** крейтов.
- **Подтверждённые метрики CI:** **`2 281`** release-тест workspace (`0` failed, `2` skipped), **`414`** тестов `sim-mode-a`, **`24`** `no_std`-теста `uwcc-rs`, **`12`** offline tarball smoke-проверок, Qt6 `ucc-gui` RelWithDebInfo + Preview `ldd`/CTest, нативный `windows-2022` MSVC clippy + tests (**11** крейтов).

## 1.2.0-rc.1 — 2026-12-20

Кандидат-релиз (canary) **ucc-rusted `1.2.0-rc.1`** поверх `1.2.0`: комплексный аудит и исправления Wave 1–12 (демон, ядро `uwcc-rs`, аппаратный слой, Windows-порт, Qt6 GUI, desktop/session-agent/CLI, `xtask` и скрипты проверок), живая аппаратная приёмка на `MECHREVO YAOSHI Series-X6AR55xY` (`0x1A`), а также гибридная постквантовая аттестация (`Ed25519 + ML-DSA-87`) **`40/47`** требований `1.2.0` (`7/47` остаются `open` до завершения 7-дневного canary и кросс-ОС HIL: `STAND.CANARY`, `STAND.MODE-C`, `STAND.PERIPH`, `STAND.INPUT`, `STAND.PLANT`, `STAND.CAL`, `STAND.ENVELOPE`).

- Исправлен периодический сброс управления вентиляторами при длительной нагрузке и подтверждённом охлаждении через `uwcc-rs`.
- На платах `0x1A` с RamFan 1.5 выход одного вентилятора на 100 % больше не включает общий Boost при низкой цели второго.
- В Qt исправлен выбор профиля охлаждения по старому имени. Если связанная кривая недоступна, сохранение других настроек оставляет исходную ссылку и таблицы без изменений.
- Wave 1–12: доменные IO-блокировки для 20 команд `ActionExecutor`, защита `suspend`-fallback и rollback в `uccd`, fail-closed обработка ошибок чтения Win32 power API и bounded `Drop`-гарды BLE-кулера, ограничение `0x0786` (`TCC <= 40°C`) и валидация `hwmon` RPM в `uwcc-rs`, усиление парсинга кривых и защиты несохранённых правок в `ucc-gui`, оффлоад блокирующих RPC в `ucc-session-agent` и защита `/proc/<pid>` от TOCTOU (`openat` + `fstat` + `O_NOFOLLOW`), fail-closed `rollback`/JUnit/SHA в `xtask`, исправление гонки `zbus` в тестах (`Builder::serve_at`) и пропуска `if( NOT _ucc_dbus_ver )` в `xtask release`.
- Аппаратная приёмка `M14.9` на `X6AR55xY` (`Linux 7.3.9-1-cachyos` / `6.18.68-1-cachyos-lts`, `uwcc_rs` `srcversion=9A919418AC1B4AC1A425704`): DKMS под оба ядра, UAPI `38/38`, `hwmon5` `20/20`, `SMRW(0, 12)`, `--audit`, `--fan-auto` (`0x0751: 0x80 -> 0x00`), `LCT22002` и запрет `V12` (`1`), 126-zone RGB + Lightbar, Fn Lock/Webcam, цикл `s2idle` suspend/resume (`825 ms`), clean-room QEMU/KVM `STAND.DRIVER` и `STAND.TIER2` (`N133MRO62`).

## 1.2.0 — 2026-12-07

Релиз **ucc-rusted `1.2.0`** завершает **Phase 3**: ядро и контракты **M16** (`ucc-contracts`, `ucc-daemon-core`), событийный рантайм **M15.9 и `UccdFacade`**, кроссплатформенную поддержку **Windows GNU/MSVC**, полный симуляционный стенд с интерактивным интерфейсом (`ucc-stand-ui`, `ucc-sim-cal`, `ucc-sim-periph`), гибридную постквантовую верификацию **E6 (`ML-DSA-87 + Ed25519`)** и релизные гейты Phase 3. Подробные заметки о релизе:
[English](docs/releases/1.2.0.md) | [Русский](docs/releases/1.2.0.ru.md).

- **Ядро M16, арбитр и транзакции (`ucc-contracts`, `ucc-daemon-core`):** добавлены `ucc-contracts` и `ucc-daemon-core` (`StateStore` на `ArcSwap`, `LeaseManager`, `HardwareArbiter` P0–P4 с `DomainMask`/`PhysicalConflictSet`/монотонным `arbiter_epoch` и P0-защёлкой bit-61, `LifecycleCoordinator`, `ProfileTxEngine` + durable `TxJournal`, 5 доменных контроллеров, `TelemetryStore`, `ActionExecutor`, `EventBus`), а также TLA+ спецификация `ucc_core_arbiter_lifecycle.{tla,cfg}` с проверкой TLC в CI и Kani/Loom-таргеты.
- **Событийный рантайм M15.9, `UccdFacade`, IPC и CLI (`uccd`, `ucc-dbus`, `ucc-config`, `ucc-cli`):** событийные воркеры (`poll(2)` / UPower / netlink / `Condvar`) и Win32 `FILE_FLAG_OVERLAPPED` `NamedPipeServer` (`< 100 ms`), интеграция `UccdFacade` с `ProfileTxEngine`/`HardwareArbiter`, расширение D-Bus до **137 методов** (`130` legacy + `4` M16 + `TriggerLightbarNotification` + `Get/SetLightbarPowerLimitPercent`) и **7 сигналов**, обратимая миграция `settings.json` `v1.0 ↔ v1.2` и новые команды `ucc-cli` (`profile set --for`, `export`/`import`, `reset --safe`).
- **Порт под Windows и кроссплатформенный CI (`ucc-hardware`, `ucc-lighting`, `uccd`, `ucc-cli`, `tools/`):** изоляция Linux-специфичных модулей (`sysfs`/`ioctl`/`hidraw`), кросс-проверка `x86_64-pc-windows-gnu` и нативный CI на `windows-2022` (`x86_64-pc-windows-msvc`) clippy + tests для `ucc-core`, `ucc-config`, `ucc-dbus`, `ucc-contracts`, `ucc-daemon-core`, `ucc-hardware`, `ucc-lighting`, `uccd`, `ucc-cli`, `ucc-e6-registry` и `ucc-stand-ui`.
- **Полный симуляционный стенд и UI (`tools/`):** `ucc-sim-cal` (holdout `G-PLANT`), `ucc-sim-periph` (8000 Hz `G-INPUT`), версионированный `SimTrace` + opt-in Black-Box, differential baseline vs M16, конкурентный Mode B IPC, интерактивный TUI и CPU-only HTML5/SVG веб-консоль `ucc-stand-ui` (`gui-serve` со строгим SHA-256 CSP, Replay/Seek/Time-Travel, O(1)-ветвлением и инъекцией неисправностей), плюс обязательные CI-гейты `ha3_09_verifier_mutation` и `ha3_high_assurance_tests`.
- **Гибридный постквантовый реестр E6, безопасность и релизные гейты (`ucc-e6-registry`, `xtask`, `.github/workflows/`):** `ucc-e6-registry`/`ucc-e6-verify` (`schema_version = 3`, `ML-DSA-87 + Ed25519` AND, ротация/отзыв/анти-откат `DurableTrustFloor`), `xtask phase3-check`/`semantic-check`/`wiring-check`, усиленный `scripts/check_arch_docs.py` (`--mode auto|design|rc-gate|release-gate`), `-D warnings` для host-тестов `kernel/uwcc-rs` и обновление `serde_json` до `1.0.157` (`RUSTSEC-2026-0649`, `RUSTSEC-2026-0650`).

## 1.1.3 — 2026-12-03

Релиз **ucc-rusted `1.1.3`** объединяет все изменения **Phase 0a/0b (`v1.1.0`)**, **Phase 1 (Simulation Stand)** и **Phase 2 (`v1.1.3` — SSOT & Behavioral Digital Twin)**: аппаратно-независимый kernel dead-man switch в `uwcc-rs`, миграцию `Clock` Tier-1 / `ExecutionPorts`, детерминированный симулятор, независимый контракт безопасности с 4-way оракулом, поведенческий цифровой двойник EC (Tier 0/1 + `Inou0000AcpiBridge`), параметрическую тепловую модель `AdversarialPlantEnvelope`, CI-гейты `phase2-check` и исправления переключения частоты обновления экрана под Hyprland Lua. Подробные заметки о релизе:
[English](docs/releases/1.1.3.md) | [Русский](docs/releases/1.1.3.ru.md).

- **Kernel Dead-Man Switch (`uwcc-rs` + `uccd` / `ucc-hardware`):** добавлен ioctl `UWCC_IOC_HEARTBEAT` (`UWCC_HB_CLAIM` с отказом на повторный захват активного владельца и `flags = 0` для продления), подключённый в рабочий цикл `UwccBackend` и `uccd` (включая переход в Custom/TDP `0x0751` на Uniwill `0x1A`); восстановление авто-управления кулерами при перезагрузке/PM ограничено по времени через workqueue + `wait_for_completion_timeout`; `O_CLOEXEC` и fail-closed поведение при устаревшем DKMS.
- **Clock Tier-1, `ExecutionPorts` и архитектурные гейты:** внедрены `Awake`/`BootTimestamp(boot_id)`/`Calendar` (`ADR-15a`/`ADR-15b`), миграция `uccd`/`ucc-hardware`/`ucc-dbus`/`ucc-lighting`, гейты `xtask arch-check`, `xtask baseline-check` и `xtask phase2-check` (zero-diff `validation_gen.rs`, эпистемическая изоляция `ucc-safety-contract`, сверка границ `validation.rs`, усиленный Leak-Guard `C07`).
- **Phase 1 & Phase 2 Digital Twin (`tools/`):** изолированный workspace симулятора (`tools/Cargo.toml`, 0 `HashMap`/`HashSet`, `#![forbid(unsafe_code)]`, 0 изменений в корневом `Cargo.lock` по внешним sim-крейтам) с `ucc-sim-runtime` (`BackwardEuler`, `WorldSnapshot`, `AdversarialPlantEnvelope`), `ucc-spec-gen` (`specs/hardware/uniwill/n133mro62.toml` SSOT → `validation_gen.rs` + `docs/hardware/N133MRO62_GEN.md`), `ucc-safety-contract` (`IndependentSafetyContract` + `FourWayOracle`), `ucc-cleanroom-sim` (`Tier0EcModel`, `Tier1EcModel` 100% покрытие масок `0x0400..=0x0FFF`, `Inou0000AcpiBridge`) и `ucc-sim-verify` (детерминированные property-тесты + исчерпывающий BFS FSM model checker).
- **GUI и Hyprland (`ucc-gui`, `ucc-session-agent`):** удалён захардкоженный фиктивный список частот в `MainWindow::rebuildRefreshRateCombo` (теперь отображаются только реально поддерживаемые частоты); добавлена поддержка смены герцовки в Hyprland с `hyprland.lua` через `hyprctl eval 'hl.monitor(...)'` с проверкой фактически применившейся частоты.
- **Стабильность тестов:** исправлено переполнение стека в debug-тестах `ucc-cli --test cli_tests` (боксирование D-Bus future) и обновлён контракт-тест `uwcc_backend` под `UWCC_FLAG_HAS_DEADMAN`.

## 1.0.1 — 2026-12-02

Хотфикс-релиз **ucc-rusted `1.0.1`** поверх `1.0.0` GA: исправлена из-коробочная сборка Arch Linux `makepkg -si`, падение `--release`-тестов, отображение температуры GPU на графике кривой кулера и обновлены зависимости (`nix 0.32`). Подробные заметки о релизе:
[English](docs/releases/1.0.1.md) | [Русский](docs/releases/1.0.1.ru.md).

- **Arch Linux `PKGBUILD` и релизный конвейер:** переход на `CARGO_ENCODED_RUSTFLAGS` (корректная сборка из путей с пробелами), запуск `cargo test --workspace --release` и `shellcheck PKGBUILD` в `release.yml`, автоматическая публикация артефактов и синхронизация `_release_sha256` после тега.
- **Интеграционные тесты `--release`:** `ScopedSysfs::normalize()` с сохранением защиты от path traversal; все интеграционные тесты (`ucc-hardware`, `ucc-lighting`, `uccd`) переведены с `RealSysfs` на `ScopedSysfs` + добавлен контракт-тест против регрессий.
- **NVML и GUI (`ucc-gui`):** убран флаг `NVML_INIT_FLAG_NO_ATTACH` и добавлен EC-фоллбэк `gpuFanTemp` для перекрестия кривой вентилятора GPU; добавлена поддержка корневых `QJsonArray`-профилей поклавишной RGB-подсветки в `ProfileManager` и `MainWindow` (без ложного варнинга `has empty JSON` и с корректным копированием/переименованием и синхронизацией визуализатора).
- **Зависимости и CI:** миграция `nix 0.29 → 0.32` (`OwnedFd`/`BorrowedFd`/`AsFd` без ослабления `#![forbid(unsafe_code)]`), обновление группы Cargo-зависимостей (`clap`, `clap_complete`, `clap_mangen`, `ksni`) и GitHub Actions, группировка PR в `.github/dependabot.yml`.
- **Дорожная карта `v1.3–v2.0`:** зафиксировано опциональное требование `V2.THERMAL.PID` (замкнутый RAPL-терморегулятор).

## 1.0.0 — 2026-12-01

Первый стабильный релиз **ucc-rusted `1.0.0` GA** — полная миграция Uniwill
Control Center (`UCC`) на Rust (`10` крейтов, встроенный драйвер ядра `uwcc-rs`,
автономный `Qt6::Widgets` GUI без `KF6`/`QML`, **0 внешней телеметрии**).
Подробные заметки о релизе:
[English](docs/releases/1.0.0.md) | [Русский](docs/releases/1.0.0.ru.md).

- **Промоушен `1.0.0-rc2` → `1.0.0` GA:** все **8 версионируемых манифестов** и `Cargo.lock` переведены на `1.0.0` (**0 новых внешних Cargo-зависимостей**, **0 ломающих изменений** D-Bus `130` методов + `7` сигналов и `settings.json` `v1`, `MSRV 1.89` / CI `1.99.1`, **`401/401` SPDX `100%`**).
- **Живая проверка `uwcc-rs` и `uccd`:** подтверждены сборка, подпись и загрузка `uwcc_rs` DKMS (`/dev/uwcc`, `project_id=0x1a`, `ec_ver=0x8600`, `flags=0x1ff`) и работа `uccd` / `ucc-gui` на целевом железе `X6AR55xY`.
- **CI, Nix и архитектурный baseline (`v1.1 → v2.0`):**
  - Исправлено форматирование `package.nix` и `flake.nix` под `nixfmt` (`treefmt-check` зелёный).
  - Завершён заключительный consistency audit **ARB v4.4** (`CA-01..CA-09`, `C01–C13`, `74` обязательных требования, `22` гейта `FINAL_ROADMAP.md`, `CONSISTENCY_AUDIT_REGISTRY.md`) и усилен валидатор `K-1` (`--mode design` / `--mode release-gate`).
  - В нормативную документацию `v2.0` добавлена спецификация клиентского крейта локализации **`ucc-i18n`** (`Rust GUI`, `ucc-desktop-tray`, `ucc-session-agent`; строго без `uccd`, `en`/`ru` + расширяемые каталоги).

## 1.0.0-rc2 — 2026-12-01

Второй релиз-кандидат `ucc-rusted` (`hardening/v1.0-ga`): аппаратный аудит EC
N133MRO62, раунды hardening 13–27, декомпозиция бэкенда `uccd` на **11 доменных
модулей**, пост-GA волны аудита клиентов и GUI, автоматизация CI/безопасности и
ARB-аудированный Master Plan v4.4 (`C01–C13`, `74` требования, `FINAL_ROADMAP.md`) с валидатором `K-1` (`design`/`release-gate`). Подтверждённые метрики: **`1 196` Rust-тестов
+ `27` целей CTest** (+ `13` `no_std` тестов ядра), **`130` методов D-Bus + `7`
сигналов**, **`401/401` SPDX**, **0 новых внешних Cargo-зависимостей** (`MSRV
1.89`, `edition = "2021"`). Подробные заметки о релизе:
[English](docs/releases/1.0.0-rc2.md) | [Русский](docs/releases/1.0.0-rc2.ru.md).

- **Ядро, EC N133MRO62, железо и подсветка (`kernel/uwcc-rs`, `ucc-hardware`, `ucc-lighting`):**
  - Единицы `1/8 Вт` для `PWBT`/`PWDB`, теневой AC-регистр `0x07E8`, калибровка `X6AR55xY`, защита `0x07A6`/`0x07B9`/`DCR2`/`DCR7`, строгие RMW-маски `0x0751`/`0x0767`/`0x078C`, `PlatformBackend::read_pwup_level()`, fail-close Windows absolute cTGP и справочник `ec_register_reference_n133mro62.md`.
- **Демон, D-Bus, IPC и конфигурация (`uccd`, `ucc-dbus`, `ucc-config`, `ucc-core`):**
  - Декомпозиция `display_gpu.rs` и `profile_tx.rs` в **11 доменных модулей** в `crates/uccd/src/backend/` с атомарной инвалидацией `NvmlPowerCache`; закрыты раунды hardening 13–27 (shutdown-гарды, seqlock/baseline зарядки, Phase 3 readback, `PumpVoltage::V12`, `supports_dds`, `OsStr` под `cfg(unix)`).
- **Qt6 GUI, CLI, трей и сессионный агент (`ucc-gui`, `ucc-cli`, `ucc-desktop`, `ucc-session-agent`):**
  - Гейтинг Display MUX (`DDS`/read-only/`supportedModes`), адаптация контролов зарядки/веб-камеры для `X6AR55xY`, минимум `25%` для ненулевых точек кривой вентилятора, синхронизация `HasTemporaryFanCurves` в трее и закрытие волн `REV-1/2`, 10-reviewer и Wave 1–2 `AUDIT-1..10`.
- **CI, безопасность, бейджи и архитектура:**
  - Динамические бейджи **Shields.io** (`scripts/badge_stats.py`, orphan-ветка `badges`), **OpenSSF Scorecard** (`scorecard.yml`), **Codecov** (`coverage.yml`), ARB-аудированный **Master Plan v4.4** + нормативный пакет (`ARCHITECTURE_CONTRACTS.md`, `FINAL_ROADMAP.md`, `REQUIREMENTS_TRACEABILITY.toml`, `CONSISTENCY_AUDIT_REGISTRY.md`) и усиленный CI-валидатор **`K-1`** (`scripts/check_arch_docs.py` с разделением `design` / `release-gate`).

## 1.0.0-rc1 — 2026-11-30

Полный переход runtime-стека на Rust (`uccd`, `ucc-cli`, `ucc-desktop-tray`,
`ucc-session-agent`, `ucc-sleep`, `ucc-hardware`, `ucc-lighting`, `uwcc-rs`) и
предрелизная волна hardening (`MSRV 1.89`, `edition = "2021"`, **0 новых
Cargo-зависимостей**). Подробные заметки о релизе:
[English](docs/releases/1.0.0-rc1.md) | [Русский](docs/releases/1.0.0-rc1.ru.md).
Linux-first релиз (поддержка Windows находится на уровне L1/L2 сборки и
контрактных тестов базовых крейтов `ucc-core`, `ucc-config`, `ucc-dbus`).

- **Ядро, железо, охлаждение, подсветка и NVML (`kernel/uwcc-rs`,
  `ucc-hardware`, `ucc-lighting`):**
  - Новый драйвер ядра `uwcc-rs` (Rust-for-Linux, `GPL-2.0-only`) с проверкой
    UAPI/ABI, кольцевым буфером WMI-событий и поддержкой `KEY_F14`; усилена
    сериализация `DRIVER_STATE` через `!Send StateGuard` и IRQ-safe spinlock,
    fail-closed валидация EC allowlist/RMW-масок, корректный `err_unwind` с
    возвратом auto-fan и tear-free spinlock fast-path кэш `hwmon` (`FAN0`/`FAN1`,
    минус 6 из 10 ACPI `ECRR`-чтений на горячем пути); добавлено udev-правило
    для клавиатуры ITE RGB `048d:ce00`.
  - Fail-closed `FanController` (`set_fans_auto()` при потере активного датчика
    на холодном старте и немедленный abort записи второго вентилятора при сбое
    первого); строгий D3cold zero-wakeup guard для NVIDIA (`NvidiaPowerGuard`,
    `nvmlInitWithFlags`, сброс `NvApiState` при TDR, `unsafe` `with_library_path`)
    и AMD dGPU (`CLOCK_BOOTTIME`-инвалидация кэша через suspend, проверка BDF),
    а также `TelemetryCollector::reset_energy_baselines()` на resume.
  - Жёсткий запрет `PumpVoltage::V12` на всех уровнях (Linux BlueZ и Windows
    WinRT), cancellation-safe `ConnectCleanupGuard`, refcount discovery и
    исправление MSVC-линковки `winrt_cooler.rs` (`runtimeobject`); для подсветки —
    ограниченные чтения sysfs (`O_NOFOLLOW | O_CLOEXEC`, проверка `/sys/`),
    fallback восстановления клавиатуры по `snapshot.states` и надёжный retry
    `pending_lid_logo_off` в `lightbar.rs`.
- **Демон, D-Bus и конфигурация (`ucc-core`, `ucc-config`, `ucc-dbus`, `uccd`,
  `ucc-sleep`):**
  - Добавлен аддитивный read-only D-Bus/IPC-метод `HasTemporaryFanCurves() -> bool`
    (итого **130 методов D-Bus + 7 сигналов**, без ломающих изменений контракта
    и схемы `settings.json` v1); унифицирована классификация Polkit
    `Read`/`Control`/`ManageHardware`, разделены per-UID/per-sender квоты,
    подключён `live_check` в `offload_result`, усилен Win32 Named Pipe
    overlapped I/O и SDDL allowlist.
  - Dirfd-pinned атомарная персистентность конфигов (`O_DIRECTORY | O_NOFOLLOW |
    O_CLOEXEC`, `openat`/`renameat`), ENOSPC-безопасный порядок `.bak`, лимит
    `MAX_CONFIG_FILE_BYTES`, отказ на dangling/parent симлинках и null-to-default
    десериализация legacy DTO (`#![forbid(unsafe_code)]` в `ucc-core` и
    `ucc-config`).
  - Усилены `PidLock`/`sleep_state` (`O_NOFOLLOW`, проверка `(dev, ino)`),
    ациклический порядок блокировок, 80 ms BLE write-gap, защита от гонки
    `tick_fans_once` при suspend, инвариант persist-before-mutate, защита откатов
    `profile_tx` (`ctgp_commit_seq`/`kb_direct_commit_seq`, восстановление
    неуправляемых ODM/TDP/cTGP/kb с readback) и логирование ошибок `ucc-sleep`
    в `stderr`.
- **Трей, CLI, сессионный агент и Qt6 GUI (`ucc-desktop`, `ucc-cli`,
  `ucc-session-agent`, `ucc-gui`):**
  - Qt6-интерфейс (асинхронные D-Bus вызовы, live-лимиты CPU/dGPU, слайдер TCC,
    режим кнопки `0x00B0`, ограниченное ожидание фонового потока в деструкторе
    `KeyboardVisualizerWidget`), Rust CLI, SNI-трей, сессионный агент и
    расширение GNOME Shell.
  - `ucc-desktop-tray` и `ucc-session-agent` переведены на `current_thread`
    Tokio runtime; трей перешёл на signal-driven синхронизацию + live
    `HasTemporaryFanCurves()` (с fallback на `UnknownMethod`), изолирован режим
    preview (`com.uniwill.UccGuiPreview`), ограничена конкурентность read RPC,
    усилены `WriteTaskTracker`, `pidfd`-терминатор и zero-alloc сканирование
    `/proc/<pid>/fd` без UB и без пробуждения NVIDIA dGPU.
  - В `ucc-session-agent` сохранены дробные частоты/раскладка Hyprland, усилены
    валидация имён выходов, таймауты/реконнекты D-Bus, single-instance lock
    (`0700`/`0600`, `O_NOFOLLOW | O_NONBLOCK`) и парсер уведомлений; в `ucc-cli`
    унифицирована классификация ошибок Polkit/D-Bus, ограничена конкурентность
    RPC и усилена валидация зон (`1..=256`) и запрет `V12`.
- **Сборка, CI, упаковка, Nix, `xtask` и `deny.toml`:**
  - `cargo-audit`, `cargo-deny` (добавлены Windows-таргеты и явные ignore для
    информационных `RUSTSEC-2026-0370/0371/0372` на `zbus 5.x`), реальная
    проверка `MSRV 1.89.0` в CI, 40-символьный SHA-pinning всех 9 GitHub
    Actions, `needs: [verify]` для `dist`, `strip = "symbols"` и
    `profile = "minimal"`, fail-closed `scripts/check_gui_ldd.sh`.
  - Усилен `xtask` (покомпонентная проверка симлинков, `O_NOFOLLOW | O_NONBLOCK`
    против FIFO DoS, приватный `0700`/`0600` staging, атомарный `EXDEV`-откат,
    валидация 64-hex `packageSha256`/`inputs[].sha256`, однопроходный `TeeReader`
    и streaming SHA-256).
  - Воспроизводимый `make dist` с vendored-зависимостями, SBOM/манифест релиза
    и пакеты Arch (`PKGBUILD` с `--remap-path-prefix`, единый `daemon-reload`),
    Debian (`polkitd`, `1:1.0.0~rc1`), RPM (`ucc.spec`) и NixOS (`pkgs.linkFarm`
    для user units, `makeBinaryWrapper`, man-страница и автодополнения `ucc-cli`,
    синхронизированный systemd-hardening и short-circuit для non-NVIDIA хостов).

## 0.3.0 — 2026-10-22

Первый релиз объединённого Frixit Control Center. Полные
[release notes](docs/releases/0.3.0.md), [сравнение с upstream](docs/COMPARISON.md)
и [сводка проверок](docs/TESTING.md).

Перенесены личные CPU/device power policies, Type-C и ручные режимы, физическая
клавиатура, Lightbar, уведомления и Qt-трей; добавлены предложения KScreen,
управление пользовательскими NVIDIA-процессами, диагностика драйверов и
активация GUI через Wayland token. Исправлены Flash idle, Linux 7.3 custom DKMS
и порядок загрузки модулей. Обновлены документация, снимки и публикация пакета.

## Upstream 0.2.0

Унаследованная основа UCC Revorked до объединения: `eb98bfa`.
Qt 6 GUI/Charts, профили, мониторинг, CPU/GPU и Bluetooth cooling,
Fluent Light/Dark/Auto, CLI, GNOME и Plasma-интеграции.
История исходных изменений сохранена в Git.
