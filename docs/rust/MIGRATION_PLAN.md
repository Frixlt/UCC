# UCC-Rusted — Единый план миграции (Single Source of Truth)

> **Статус:** Цикл миграции C++ → Rust (`M0`–`M15`, релиз-кандидат **`v1.0.0-rc2`**) и стабилизация **`hardening/v1.0-ga`** (срез `e46bfb7`) **завершены** в коде, упаковке и CI (**10 Rust-крейтов**, **11 доменных модулей** `uccd/src/backend/`, **130 D-Bus методов + 7 сигналов**, **1 196** Rust-тестов + **13** `no_std`-тестов ядра + **27** CTest, **401/401** SPDX `100%`, **8 версионируемых манифестов**, **6** SHA-pinned CI-воркфлоу).
>
> **Нормативная иерархия развития `v1.1 → v2.0` (после архитектурного аудита ARB):**
> - Реестр обязательных требований (`74` требования, `Locked`): [`docs/architecture/REQUIREMENTS_TRACEABILITY.toml`](../architecture/REQUIREMENTS_TRACEABILITY.toml)
> - Нормативные контракты (`C01–C13`): [`docs/architecture/ARCHITECTURE_CONTRACTS.md`](../architecture/ARCHITECTURE_CONTRACTS.md)
> - Последовательность этапов и гейтов (`Stage 0..7`, `G-PROCESS..G-RELEASE`): [`docs/architecture/FINAL_ROADMAP.md`](../architecture/FINAL_ROADMAP.md)
> - Матрица осуществимости и доказательств (`F01..F20`): [`docs/architecture/FEASIBILITY_AND_PROOF_MATRIX.md`](../architecture/FEASIBILITY_AND_PROOF_MATRIX.md)
> - Целевая архитектура и технологические решения: [`docs/architecture/TARGET_ARCHITECTURE.md`](../architecture/TARGET_ARCHITECTURE.md), [`docs/architecture/TECHNOLOGY_DECISIONS.md`](../architecture/TECHNOLOGY_DECISIONS.md)
> - Операционный мастер-план (`v4.4`, ARB Audit-Aligned): [`docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md`](../architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md)
> - Историческая спецификация M16 (`Historical / Superseded where conflicting`): [`docs/architecture/M16_ARCHITECTURE_PLAN_V1_1.md`](../architecture/M16_ARCHITECTURE_PLAN_V1_1.md)
> - Смежные технические документы: [`docs/UWCC_DRIVER.md`](../UWCC_DRIVER.md) (`M14`), [`docs/rust/WINDOWS_PORT.md`](WINDOWS_PORT.md) (`M15`), runbook перехода и отката: [`docs/MIGRATION_AND_RECOVERY.md`](../MIGRATION_AND_RECOVERY.md), журналы hardening: [`docs/hardening/`](../hardening/), решения `ADR-01..06`: [`docs/rust/execution/decisions/`](execution/decisions/).

## 1. Текущая архитектура (`v1.0.0-rc2`) и целевой переход (`v1.2 → v2.0`)

- **100% Rust в фоне (0 МБ Qt/KF6/QML/Bluetooth в фоновых процессах):**
  - `uccd` — системный демон (Tokio, **11 доменных модулей** в `src/backend/`, D-Bus `com.uniwill.uccd` + `de.uniwill.uccd` — **130 D-Bus методов + 7 сигналов**, Named Pipe JSON-RPC на Windows с SDDL `0x0012019b`, Polkit/SDDL, телеметрия, профили, охлаждение, BLE LCT22002, подсветка).
  - `ucc-cli` — кросс-платформенная CLI-утилита и диагностика.
  - `ucc-desktop-tray` — лёгкий SNI-трей на Rust (без Qt/KDE).
  - `ucc-session-agent` — пользовательский агент сессии (уведомления, Wayland/Hyprland/KDE refresh, `LidDisplayHandler` DPMS).
  - `ucc-sleep`, `ucc-hardware`, `ucc-import-check` — системные помощники.
  - `kernel/uwcc-rs/` — собственный Rust-модуль ядра Linux (`GPL-2.0-only`, `ADR-05`) для `INOU0000` (`ECRR`/`ECRW`/`SMRW`/`PWUP`/`PWBT`/`PWDB`), Parade `PS8461E` MUX (`MXDS`/`MXDM`), WMI-событий и D3cold-безопасного `hwmon`.
- **Переходный клиент GUI (`v1.0`–`v1.2`):** `ucc-gui` на чистом `Qt6::Widgets` (`ADR-01`, без `KF6`, `QML`, `Qt6Bluetooth`, `libucc-dbus.so`, контролируется `scripts/check_gui_ldd.sh`), запускается по требованию; плюс pure-GJS расширение `ucc-gnome`.
- **Целевой клиент GUI (`v2.0.0 GA`, `ADR-14`):** полная замена `ucc-gui` на **Rust/Slint GUI** (software-first рендерер с доказанным D3cold на HIL и accessibility) с **полным удалением Qt6** из конечной поставки `v2.0.0 GA`.

## 2. Сводная матрица завершённых этапов (`M0`–`M15` + `hardening/v1.0-ga`)

| Этап | Область | Статус (`v1.0.0-rc2` / `e46bfb7`) | Краткий итог |
| :--- | :--- | :--- | :--- |
| **M0** | Воспроизводимая база и инвентаризация | **Done** | Baseline, аудит контрактов, фикстуры и схемы готовы. |
| **M1** | Архитектурные решения (`ADR-01..06`) | **Done** | Все 6 ADR приняты; `M1.2–M1.4` отменены `ADR-01`. |
| **M2** | Доменная модель (`ucc-core`, `ucc-config`) | **Done** | Типы, валидация, атомарная `O_NOFOLLOW`-персистентность (`openat`/`renameat`), `platform_paths`, оффлайн-импорт в `0700`/`0600`. |
| **M3** | D-Bus API (**130 методов, 7 сигналов**) и `ucc-cli` | **Done** | Двойной алиас `com/de.uniwill.uccd`, Polkit `system-bus-name` с rate-limiting, offload-линии, `ucc-cli`. |
| **M4** | Аппаратный слой (`ucc-hardware`, `ucc-lighting`) | **Done** | `PlatformBackend`, CPU/RAPL, устройства, охлаждение, BLE LCT22002 (`PumpStabilizer`), 126-зонная RGB-клавиатура, Lightbar. |
| **M5–M6** | Интегрированный `uccd` + `ucc-sleep` + `ucc-hardware` + `LidController` | **Done** | Полный цикл жизни, декомпозиция `uccd/src/backend/` на **11 доменных модулей**, транзакции профилей с откатом, sleep/resume, wakeup policy. |
| **M7** | Телеметрия CPU/GPU и 10-серийная история | **Done (Code/CI)** | Код, единый `NvmlPowerCache`, D3cold-безопасный NVML (`unsafe with_library_path`) и кодек готовы; живая верификация `D3cold` остаётся в аппаратной приёмке (HIL). |
| **M8** | Расширенная валидация, fuzz/proptest/stress | **Done** | Property/fuzz/stress-сьют интегрирован и проходит в CI. |
| **M9** | Desktop & Session (`ucc-desktop-tray`, `ucc-session-agent`) | **Done (Code/CI)** | SNI-трей (`HasTemporaryFanCurves`), Wayland/KDE/Hyprland refresh, DPMS, `pidfd`, `ActivateWithToken` готовы; `M9.5` (X11) — **Deferred**. |
| **M10** | Автономный `Qt6::Widgets` `ucc-gui` | **Done (Code/CI)** | Отвязан от `KF6`/`QML`/`Bluetooth`/`libucc-dbus.so` (`scripts/check_gui_ldd.sh` в CI), `crates/ucc-gui` удалён, вкладка `Experimental` и `test_gui_audit` готовы. |
| **M11** | Утилиты и `ucc-gnome` | **Done** | Rust `import-offline`, `xtask maintenance` (`0700`/`0600` бэкапы), `parser-check`, чистая GJS-граница `ucc-gnome` готовы. |
| **M12** | Упаковка и CI/CD | **Done** | `xtask dist`, `xtask check-versions` (**8 версионируемых манифестов** синхронизированы на `1.0.0-rc2`), Arch `PKGBUILD`, `debian/`, `ucc.spec`, `package.nix`/`flake.nix`, 6 SHA-pinned CI-воркфлоу (`build`, `windows-check`, `nix`, `release`, `scorecard`, `coverage`), динамические бейджи и SBOM готовы. |
| **M13** | Финальный cutover, документация и удаление legacy C++ | **Done (`hardening/v1.0-ga`)** | Legacy C++ runtime и `contrib/` Python-скрипты удалены; ребрендинг `ucc-rusted`, заметки `1.0.0-rc2`, очистка чувствительных данных (BLE MAC) и 4-агентный hardening завершены. |
| **M14** | Собственный Rust-драйвер ядра `uwcc-rs` (`ADR-05`) | **Done (Code/CI)** | `kernel/uwcc-rs/` (`ECRR`/`ECRW`/`SMRW`/`PWUP`/`PWBT`/`PWDB`, MUX `PS8461E`, `UwccBackend`, `RamFan 1.5`, `hwmon`, USB webcam, `HidrawDeviceTransport`, DKMS/Arch/udev/modprobe и CI UAPI/`no_std`) готовы и закалены. |
| **M15** | Порт на Windows 11 (`ADR-06`) | **L1/L2 Done; Post-v1.0** | `platform_paths`, Named Pipe JSON-RPC (SDDL `0x0012019b`), SCM service (`ServiceLifecycle`), `WindowsWmiEcBackend`, `nvml.dll`/Power/Display/Lid, WinRT BLE seam, `WindowsHidTransport` и `windows-check.yml` в коде; перевод ручного управления вентиляторами на fail-closed до подписанного драйвера/GA и полная Windows-сборка вынесены в `FINAL_ROADMAP.md`. |

## 3. Осознанные отличия от legacy C++ baseline

| ID | Отличие | Поведение в `ucc-rusted` |
| :--- | :--- | :--- |
| `DIFF-01` | Дубликаты ключей `keyboardBacklightStates` | Сериализация только уникальных валидированных ключей. |
| `DIFF-02` | Расширение D-Bus интерфейса | Интерфейс `com.uniwill.uccd` расширен и зафиксирован на уровне **130 D-Bus методов + 7 сигналов** (включая `SetWebcam(b) -> b`). |
| `DIFF-03` | Несуществующий метод в `ucc-gnome` | Вызывается `GetKeyboardBacklightControlSupported`. |
| `DIFF-04` | Ложные `true` при ошибках записи железа | Строгое возвращение `false` / `Err` при отказе записи. |
| `DIFF-05` | Крах парсера YCbCr/YUV420 на пустом списке | Безопасная обработка пустого списка режимов дисплея. |
| `DIFF-06` | Схлопывание ошибок транспорта/Polkit в `false` | Типизированный `Result<bool, zbus::Error>` в Rust-клиентах и CLI. |
| `DIFF-07` | Жёсткий 1500 мс таймаут `AsyncRead` | Фоновый Tokio-опрос с lockless-снимками (`ADR-02`). |
| `DIFF-08` | Возврат `false` вместо D-Bus ошибки | Типизированные `zbus::fdo::Error` на невалидный JSON и отказ Polkit. |
| `DIFF-09` | Раздельные namespace `com/de.uniwill.uccd` | Одновременная регистрация обоих путей и имён на шине. |
| `DIFF-10` | Путаница ступеней помпы `0..4` и кода `1` (`12V`) | Нормализованные ступени `0..=4` в профилях; `12V` жёстко запрещён в энкодере. |

## 4. План миграции `v1.0 → v1.2 → v2.0` (Strangler Fig + правила аудита ARB)

Переход от `v1.0` к целевой платформе `v2.0` выполняется итеративно по паттерну **Strangler Fig** без «большого взрыва» и без ломки публичных контрактов (`130 D-Bus методов + 7 сигналов` и `settings.json` v1):

### 4.1. Инварианты процесса и запрет усечения требований (`A01-01`, `A01-02`)
1. **Единый реестр объёма (`REQUIREMENTS_TRACEABILITY.toml`):** все **74 обязательных требования** (`v1.2.0 GA` и `v2.0.0 GA`) зафиксированы в машиночитаемом реестре и привязаны к контрактам `C01–C13` и доказательным гейтам `F01–F20` / `G-PROCESS..G-RELEASE`.
2. **Жёсткое правило `BLOCKED` вместо усечения scope (`A01-01`):** исход `No-Go` по эксперименту или технологии позволяет **сменить реализацию/технологический стек**, но **никогда не удаляет** обязательные требования (`Tier 2 OEM IT5571`, `Driver-in-VM`, `Rust graphical UI`, объём `v2.0.0 GA`). Отсутствующее, неубедительное или неподдержанное доказательство по любому обязательному требованию переводит релизный гейт в состояние **`BLOCKED`** (никаких `N/A` и тихого вырезания).
3. **Раздельные MSRV-пороги и скоуп `async-io` (`A02-01`, `A02-02`):**
   - Базовый production workspace сохраняет **MSRV `1.89`** (`edition = "2021"`).
   - **Slint `1.19.1`** требует отдельный package MSRV **`1.95`** (в `ucc-gui` / стенде); **Wasmtime `51` / Cranelift `0.138`** требует отдельный package MSRV **`1.97`** (в изолированном процессе `ucc-extension-host`).
   - Запрет `async-io` ограничивается **привилегированным демоном `uccd`**; в Linux GUI Slint с accessibility (`accesskit_unix → zbus 5.19 → async-io 2.6`) граф проверяется отдельно с сохранением запрета на `wgpu`/GPU-пробуждение в CPU-first артефакте.
4. **Автоматический гейт согласованности (`K-1`, `A01-03`):** `scripts/check_arch_docs.py` в CI проверяет обязательное наличие всех нормативных документов, замкнутость всех переходов `WriteState`/FSM (необъявленное состояние = fail), отсутствие лазеек усечения scope, целостность `REQUIREMENTS_TRACEABILITY.toml` и точное совпадение живого количества D-Bus методов/сигналов и `8` манифестов.

### 4.2. Пошаговая траектория миграции (`Stage 0 → Stage 7` из `FINAL_ROADMAP.md`)

| Стадия (`FINAL_ROADMAP.md`) | Целевой релиз | Шаги миграции (Strangler Fig) | Гейты выхода и условия отката |
| :--- | :--- | :--- | :--- |
| **Stage 0: Governance & Pre-GA** | `v1.0.0 GA` | Закрытие `G-PROCESS`, `K-1` без false-greens, фиксация baseline (`perf-baseline-v1.0.json`), живая приёмка `v1.0.0-rc2` (clean install / upgrade / downgrade / soak). | `G-PROCESS`; откат `v1.0` на `tuxedo-drivers` по [`MIGRATION_AND_RECOVERY.md`](../MIGRATION_AND_RECOVERY.md). |
| **Stage 1: Safety & Deterministic Core** | `v1.1.0-pre` | `Kernel Dead-Man Switch` (`C03`: раздельные `CLAIM` cookie и `HEARTBEAT(seq)`, неблокирующий `PM_SUSPEND_PREPARE`, `T_deadman + latency_to_safe + uncertainty < thermal_margin`, `O_CLOEXEC`), 3-осевой `Clock` + `(boot_id, BootInstant)` (`C08`), `tools/Cargo.toml` (`0` sim-крейтов в root `Cargo.lock`). | `G-KERNEL-SAFETY`, `G-CLOCK-HYGIENE`; полная обратная совместимость UAPI `0x01..0x08` со старым `uccd`. |
| **Stage 2: Core Cutover (`M16`) & Isolation** | `v1.1.x` | Поэтапная замена `LiveUccdBackend` на `HardwareArbiter<E>` с очередями по **`PhysicalConflictSet`** (`C01`), `Retire`-fencing (`Started(g) → Retired`), `ProfileTxEngine` с `EffectStatus` + durable `PersistOutcome` (`C04`/`C05`), Windows fail-closed для вентиляторов (`C03`), OS-изоляция + `Driver-in-VM` (`Layer 4`). | `G-FENCING`, `G-SAGA-DURABILITY`, `G-DRIVER-VM`, `G-WIN-FAILCLOSED`; `Version Differential Runner` подтверждает 0 регрессий против `v1.0`. |
| **Stage 3: Simulation Stand & Firmware Intelligence** | **`v1.2.0 GA`** | `HardwareSpec` → `ucc-spec-gen` (zero-diff `validation_gen.rs`), независимый `ucc-safety-contract` (`C11`), двухконтурный `Tier 2 IT5571` (`C10`, `F09`), подписанный `Trusted E6 Registry` (`C07`, anti-rollback), `WorldSnapshot` + Replay (`C09`), автоматизированный HIL Gate + Canary (`≥ 7` дней). | `G-TIER2-OEM`, `G-E6-TRUST`, `G-STAND-GA`; обратимая миграция `settings.json` (`v1.0 ↔ v1.2`) и отзыв/yank GA за `≤ 24 ч`. |
| **Stage 4–6: Extensions, Input, Automation & Windows GA** | `v1.3 → v1.5` | `M17` (`ucc-extension-host` с Wasmtime `51` в отдельном процессе, 4 рантайма, SDK `ucc-contracts`), `M18` (Device Broker, `8000 Hz` Input Data Plane, бинды), `M19` (Automation Engine с защитой от циклов), Windows GA (SCM/MSI/upgrade-downgrade). | `G-PLUGINS`, `G-INPUT-8KHZ`, `G-AUTOMATION`, `G-WINDOWS-GA`; плагины и автоматизация изолированы от ядра `uccd`. |
| **Stage 7: Rust/Slint GUI Cutover & `v2.0.0 GA`** | **`v2.0.0 GA`** | Полноценный **Rust/Slint GUI** (`ADR-14`, software-first, `0` пробуждений `D3cold` на HIL, accessibility/IME), **полное удаление `ucc-gui` (Qt6)** из поставки `v2.0.0`, подпись релизов и `cargo-vet`. | `G-GUI-PARITY`, `G-D3COLD-HIL`, `G-RELEASE`; до прохождения `G-GUI-PARITY` + `G-D3COLD-HIL` релиз `v2.0.0 GA` остаётся `BLOCKED`. |

## 5. Критерии готовности и аварийный откат

- **Контроль качества в CI:** зелёные прогоны `.github/workflows/build.yml`, `windows-check.yml`, `nix.yml`, `release.yml`, `scorecard.yml`, `coverage.yml`, валидатор `scripts/check_arch_docs.py` (`K-1`) и контрактные тесты упаковки (`crates/xtask/tests/packaging_contracts.rs`, `tests/test_contrib_packaging.py`).
- **Аварийный откат:** процедура возврата на `tuxedo-drivers`, проверка `ucc-hardware --fan-auto` и восстановление резервных копий `/etc/ucc/` описаны в [`docs/MIGRATION_AND_RECOVERY.md`](../MIGRATION_AND_RECOVERY.md).
