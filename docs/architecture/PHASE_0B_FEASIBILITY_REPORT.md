# Phase 0b Feasibility Report (`F01..F20`)

- **Статус:** Зафиксирован письменный отчёт `Phase 0b` (`v1.1.0-pre.2`)
- **Дата:** 2026-12-03
- **Ветка / Baseline SHA:** `release/v1.1.0` @ `61c550f` (поверх ARB v4.4 baseline `ae34182` / `v1.0.0-rc2` `e46bfb7`)
- **Нормативные источники:** [`ARCHITECTURE_CONTRACTS.md`](./ARCHITECTURE_CONTRACTS.md) (`C01–C14`), [`FEASIBILITY_AND_PROOF_MATRIX.md`](./FEASIBILITY_AND_PROOF_MATRIX.md) (`F01..F23`), [`FINAL_ROADMAP.md`](./FINAL_ROADMAP.md) (`Stage 0..7`, `26` гейтов `G-*`), [`TECHNOLOGY_DECISIONS.md`](./TECHNOLOGY_DECISIONS.md), [`REQUIREMENTS_TRACEABILITY.toml`](./REQUIREMENTS_TRACEABILITY.toml) (`79+` обязательных требований)
- **Политика гейтов (`A01-01`):** исход `No-Go` или отсутствие аппаратного доказательства позволяет сменить **техническую реализацию или стек**, но **никогда не удаляет и не понижает обязательные требования** из `v1.2.0 GA` и `v2.0.0 GA`. Незакрытая доказательная ячейка удерживает целевой релиз в статусе **`BLOCKED`** (`scripts/check_arch_docs.py --mode release-gate`).

---

## 1. Резюме Phase 0b и политика статусов

Для каждой из 20 позиций [`FEASIBILITY_AND_PROOF_MATRIX.md`](./FEASIBILITY_AND_PROOF_MATRIX.md) (`F01..F20`) присвоен один из трёх честных статусов (без подмены `Pass` на `N/A` или doc-only декларации):

- **`Go`** — архитектурная и техническая реализуемость подтверждена на текущем графе/инструментарии; можно переходить к реализации в `Phase 1+` без смены стека (финальное закрытие гейта `G-*` по-прежнему требует артефактов CI/тестов).
- **`Conditional`** — реализуемость в целом подтверждена, но требуются нативный прототип/замер на целевой ОС (Windows MSVC, QEMU/KVM guest, Slint parity/IME, Wasmtime worker или cross-arch `aarch64` runner) до фиксации окончательного решения по стеку.
- **`Blocked-awaiting-HIL`** — ключевая физическая или OEM-гипотеза не может быть доказана синтетически и заблокирована до выполнения воспроизводимого автоматизированного прогона на реальном сертифицированном оборудовании (`N133MRO62` и независимые датчики) или с локальными OEM-артефактами.

---

## 2. Ключевые технические треки Phase 0b

### 2.1. Прототип clean-room 8051 (`IT5571`, `F04`) и двухконтурный `UCC_LOCAL_FW_MANIFEST`

- **Проблема:** `IT5571` (8051-совместимый EC с banking, IRQ, XRAM и вендорскими периферийными регистрами) требует проверки реального OEM-образа для `Tier 2` (`G-IT5571`), но распространение проприетарных ROM/DSDT в публичном Git-репозитории юридически и безопасностно недопустимо.
- **Решение (двухконтурный гейт):**
  1. **Public CI (clean-room pre-gate):** минимальный clean-room 8051-образ (`50–150` строк ассемблера, размер `≤ 1 KiB`) размещается в `tools/cleanroom-stubs/`. Он реализует базовый цикл инициализации, чтение/запись виртуальных XRAM-регистров (`0x0740`, `0x043E`, `0x044F`, `0x075B/0x075C`, `0x07C6`) и отклик на команды моста, позволяя тестировать ISA/SoC/board-обвязку и CI без проприетарных бинарников.
  2. **Local / HIL Gate (`UCC_LOCAL_FW_MANIFEST`):** реальные OEM-артефакты (`ec_rom`, `dsdt.aml`, `dsdt.dsl`, `ssdts`) описываются единым локальным манифестом `UCC_LOCAL_FW_MANIFEST` (TOML/JSON с точными `SHA-256`), расположенным строго **вне Git**; DSDT извлекается локально (`/sys/firmware/acpi/tables/DSDT` или `acpidump` + `iasl -d`).
  3. **CI Leak-Guard:** `.gitignore` и проверка `docs-hygiene` блокируют попадание в репозиторий файлов `.rom`, `.bin`, `.dsl`, `.aml`, `.dat`, бинарных блобов `> 64 KiB`, заголовков `DSDT`/`SSDT` и сигнатур `DefinitionBlock`.
- **Вывод Phase 0b (актуализировано в `phase3/v1.2.0`):** clean-room прототип подтвердил интерфейс ISA/SoC/board, а full 255-opcode banked MCS-51 + IT5571 VM (`tier2-oem-runner`) прошёл прогон на локальном OEM ROM `N133MRO62` со всеми 8 boot milestones и HIL-сверкой (`evidence/STAND.TIER2.evidence.json`, подписанная ревизия `32137353`), подтвердив реализуемость (`F04` → **`Go`**); в `REQUIREMENTS_TRACEABILITY.toml` `STAND.TIER2` имеет статус `status = "verified"`, `evidence_status = "verified"` (подписанная ревизия в `evidence/*.evidence.json`: `5a09c502`; переаттестация на текущий `HEAD` требуется для release-gate), при строгом запрете распространения OEM ROM через `UCC_LOCAL_FW_MANIFEST` + Leak-Guard.

### 2.2. `Inou0000AcpiBridge` + clean-room ASL-стаб (`F10`, Пререквизит P3)

- **Проблема:** драйвер `uwcc-rs` взаимодействует с EC не через сырой XRAM, а через ACPI-устройство `INOU0000` (`ECRR`, `ECRW`, `SMRW`, `PWUP`, `_Qxx`) и WMI GUID `ABBC0F6F` / `ABBC0F72`.
- **Решение:**
  - Проектируется поведенческий мост **`Inou0000AcpiBridge`**, транслирующий вызовы ACPI-методов в виртуальный EC и воспроизводящий реальные граничные эффекты firmware (включая `AE_AML_BUFFER_LIMIT` и таймауты).
  - Clean-room ASL-стаб `INOU0000` в `tools/cleanroom-stubs/` компилируется локальным `iasl` (проверено на `20251212`, upstream `20260930`) для генерации гостевой AML-таблицы в QEMU/KVM (`Layer 4 Driver-in-VM`).
  - **Честная граница доказательства (`TECHNOLOGY_DECISIONS.md`):** хостовая компиляция ASL через `iasl` **не подменяет** реальный guest kernel ACPICA probe. Полное закрытие `F10` / `G-LINUX-VM` требует прогона release-модуля `uwcc-rs` в QEMU/KVM (или TCG) госте с реальным `probe`, `ioctl`, `PM_SUSPEND_PREPARE` и QTest-наблюдением (`Conditional`).

### 2.3. Linux и Windows OS-изоляция (`F08`, `F10`, `F14`, `F15`)

- **Linux:**
  - `Bubblewrap` (`0.13.1`) + `seccomp` + user/net/mount namespaces подтверждены как рабочий контур `Layer 1` для `ucc-fw-ingest`, `Ghidra`/`iasl` и плагинов (fail-closed при недоступности unprivileged namespaces на хосте, 0 fallback на хост).
  - `CUSE`/`FUSE` (`libfuse 3.18.3`) ограничивается ролью `Layer 2` (ABI-тесты без ACPI/модуля ядра).
  - QEMU/KVM (`11.1.4`, TCG fallback) выбран для `Layer 3`/`Layer 4` (`G-LINUX-VM`).
- **Windows:**
  - `AppContainer` + `JobObject` + Named Pipe SACL (`S:(ML;;NW;;;ME)`) требуют нативного прототипа на Windows 11 MSVC (`Conditional`, `F08`/`F14`).
  - `windows-sys` (`0.61.2` транзитивно / `0.101.0` upstream) закреплён для Win32 SCM/ACL/Named Pipe/timers; `windows` (`0.101.0`) — только после прототипа для COM/WinRT (`WMI`/`BLE`).
  - Ручное управление вентиляторами на Windows переводится на строгий fail-closed в preview (`M16.WIN-PREVIEW-SAFETY`), а Windows GA удерживается гейтом `G-WIN-FAN` (`F12`, `Blocked-awaiting-HIL`).

### 2.4. Раздельные MSRV (`A02-01`, `F11`, `F15`, `F20`)

Аудит графов зависимостей (`TECHNOLOGY_DECISIONS.md`) показал, что единый MSRV `1.95` **несовместим** с комбинацией `Slint 1.19.1` и `Wasmtime 51.0.0`. В рамках `A02-01` закрепляется модель **раздельных package-уровневых MSRV**:

| Контур / Пакет | Закреплённый MSRV | Проверенный toolchain | Обоснование |
| :--- | :---: | :---: | :--- |
| **Root production workspace** (12 крейтов, 134 пакета) | **`1.89`** | `1.89.0` и `1.99.1` (CI pinned `1.99.1`) | Оба toolchain прошли `cargo test` на Linux `x86_64`; нет оснований поднимать MSRV ядра |
| **Slint GUI** (`slint 1.19.1`, `slint-build`, `i-slint-backend-winit`) | **`1.95`** | `1.100.1` (CPU-only probe) | Реализован в `crates/ucc-ui` (`82` `.rs` файла / `20,556` LOC); намеренный `default = ["gpu-femtovg"]` (`renderer-femtovg`) с автоматическим software/CPU fallback и dGPU battery protection (`21a08b4d`) |
| **Wasmtime Host** (`wasmtime 51.0.0`, `cranelift 0.138.0`) | **`1.97`** | `cargo metadata` probe (`116` Linux / `115` Win nodes) | Вынесен в отдельно поставляемый изолированный процесс `ucc-extension-host` (M17); не влияет на MSRV root workspace и GUI |

### 2.5. Скоуп запрета `async-io` (`A02-02`, `F11`, `F20`)

- По результатам `slint-probe-linux-tree.log` в Linux runtime-графе Slint крейт **AccessKit** (экранный диктор / accessibility) транзитивно разрешает `zbus 5.19.0` и **`async-io 2.6.0`** (на Windows граф иной).
- Глобальный бан `async-io` по всему репозиторию сломал бы нативную доступность GUI (`V2.GUI.UX`, `C13`).
- **Принятое решение (`A02-02`):** запрет `async-io` ограничивается **строго привилегированным демоном `uccd` (`uccd` only)**, где единственным async-рантаймом остаётся `tokio`. В клиентском user-session GUI наличие транзитивного `async-io` через AccessKit допускается при сохранении контроля runtime-зависимостей и бюджета ресурсов (`F11`/`F18`).

---

## 3. Матрица статусов `F01..F20` (политика `A01-01`)

| ID | Область | Связанный гейт | Статус Phase 0b | Текущая база и пробелы | Условие закрытия и альтернатива при No-Go (`A01-01`) |
| :---: | :--- | :--- | :---: | :--- | :--- |
| **F01** | Fence (`C01`) | `G-FENCE` | **Conditional** | Контракт `ExecutionPorts` / `PhysicalConflictSet` зафиксирован в `ADR-15a`; отсутствуют `stateright`-модель двух владельцев и реальные process-barrier + HIL тесты | Построить `stateright` + barrier tests в Phase 1/3A и подтвердить физическую границу на HIL. Альтернатива: `Retire` только через доказанный reset/drain, иначе `Fenced` |
| **F02** | Journal (`C05`) | `G-JOURNAL`, `G-RELEASE` | **Go** | Контракт `WriteState`/`PersistOutcome`/fsync зафиксирован в `ADR-15a`; проверяется автоматическим `SIGKILL` Crash-Sweep на Linux и Windows | Выполнить Crash-Sweep (ENOSPC, torn tail, rename/dir-fsync, Windows volume flush) в Phase 3A. Альтернатива: WAL с durable commit или backend-specific БД |
| **F03** | Linux Dead-Man (`C03`) | `G-LINUX-FAN`, `G-HIL` | **Blocked-awaiting-HIL** | Дельта UAPI (`0x09`/`BIT(10)` `UWCC_FLAG_HAS_DEADMAN_TOKEN`, неблокирующий `Tripped` latch, `mutex_trylock`, `O_CLOEXEC`) зафиксирована в `ADR-16`; физическое время до `auto` и автономный EC-guard не измерены | Пройти `no_std`, ABI, `Driver-in-VM` и HIL-замер `T_deadman + latency_to_safe + uncertainty < thermal_margin` на `N133MRO62`. Альтернатива: независимый board guard/OEM takeover, иначе manual gate остаётся `BLOCKED` |
| **F04** | `FIT-IT5571-OEM` | `G-IT5571` | **Go** | Full 255-opcode banked MCS-51 + virtual IT5571 SMFI/SPI-follow/timer VM (`tools/ucc-cleanroom-sim/src/tier2_it5571.rs`, `tier2-oem-runner`) прогнан на локальном OEM ROM `N133MRO62` (`ECVER 0x86`, `PROJECT_ID 0x1A`) на ревизии `32137353` (`evidence/STAND.TIER2.evidence.json`, отчёт `evidence/artifacts/stand_tier2_n133mro62_report.json`), но в `REQUIREMENTS_TRACEABILITY.toml` `STAND.TIER2` уже `status = "verified"`, `evidence_status = "verified"` (подписано на `5a09c502`; требуется переаттестация на текущий `HEAD`) | Переаттестовать подписанный артефакт `STAND.TIER2` (`32137353` → актуальный `HEAD`) для закрытия `G-IT5571`; распространение OEM ROM запрещено (`UCC_LOCAL_FW_MANIFEST` + Leak-Guard) |
| **F05** | `FIT-PLANT-CAUSE` / `VALID` | `G-PLANT` | **Blocked-awaiting-HIL** | Детерминированный `BackwardEuler` (`libm`, `1e-9`, `32` итер.) и multi-rate causality зафиксированы в `ADR-15b`; калибровка и holdout-данные на `N133MRO62` отсутствуют | Собрать независимые тепловые/мощностные/tach прогоны (CPU/GPU/combined/fan step/PD/СЖО) и пройти holdout-валидацию. Альтернатива: упростить идентифицируемые RC-узлы и расширить envelope |
| **F06** | Bit-exact (`C08`, `C09`) | `G-NUM` | **Conditional** | Профиль `[profile.sim-mode-a]`, `libm`, `clippy::disallowed_types` и 8-секционный `WorldSnapshot` зафиксированы в `ADR-15b`; нативный `aarch64` golden-прогон ещё не запускался | Прогнать одинаковый seed на `ubuntu-24.04` (`x86_64`) и `ubuntu-24.04-arm` (`aarch64`) с побитовым совпадением `SHA-256` и branch-from-snapshot. Альтернатива: ограниченный software/fixed-point набор с доказательством отсутствия переполнения |
| **F07** | `FIT-E6-IDENTITY` / `UPDATE` (`C10`) | `G-E6` | **Blocked-awaiting-HIL** | Схема `HardwareSpec` → codegen и гибридный ML-DSA-87 + Ed25519 `Trusted E6 Registry` (`schema_version = 3`, `registry_epoch`, `DurableTrustFloor`, `KeyStatus::Revoked` / `revocation_reason` в `RegistryBundle`) определены; отсутствуют парные board/FW corpus и HIL-проверка cross-board negatives | Прогнать независимый corpus, cross-board negatives, anti-rollback/key-rotation и HIL per-capability. Альтернатива: более строгий hardware fingerprint + внешний монотонный trust anchor |
| **F08** | Windows VM/WMI (`C01`, `C06`) | `G-WIN-VM` | **Conditional** | `ADR-06` и `windows-sys` готовы; отсутствуют нативный MSVC guest VM, тесты отмены `OVERLAPPED`/WMI и Session 0 Named Pipe auth | Запустить Windows MSVC guest с реальными токенами/SCM/Pipe и детерминированным OEM-двойником в Phase 3C. Альтернатива: карантинный service worker, доказанный queue reset |
| **F09** | Oracle (`C11`) | `G-ORACLE` | **Go** | Архитектура изолированного `tools/ucc-safety-contract` (0 зависимостей от `HardwareSpec`, обязательный `source` без `FirmwareDisassembly`) и 5-исходного `Verdict` определена | Реализовать в Phase 2 и прогнать seeded historical regressions (`findings.json`, 90+ дефектов) + null-execution negative control. Альтернатива: независимый инструмент / сужение области утверждений |
| **F10** | `FIT-L4-DRIVER` / `LINUX-E2E` | `G-LINUX-VM` | **Conditional** | `STAND.DRIVER` (`L4:Driver-in-VM`, QEMU/KVM guest с `uwcc_rs.ko` и clean-room `INOU0000` AML) имеет подписанный артефакт на ревизии `32137353` (`evidence/STAND.DRIVER.evidence.json`, отчёт `evidence/artifacts/stand_driver_vm_report.json`), в `REQUIREMENTS_TRACEABILITY.toml` `STAND.DRIVER` уже `status = "verified"`, `evidence_status = "verified"` (подписано на `5a09c502`; требуется переаттестация на текущий `HEAD`); в рамках `G-LINUX-VM` также открыты `STAND.LINUX` и `STAND.ISOLATION` | Переаттестовать подписанный артефакт `STAND.DRIVER` (`32137353` → актуальный `HEAD`) и закрыть `STAND.LINUX` и `STAND.ISOLATION` с полным roundtrip `probe`/`ioctl`/`PM`/WMI в QEMU/KVM (или TCG) guest. Альтернатива: минимальный QEMU EC device backend или другой VMM с тем же ABI |
| **F11** | Slint & alternatives (`C13`) | `G-GUI` | **Conditional** | Реализованы `crates/ucc-ui` (Slint `1.19.1`, `default = ["gpu-femtovg"]` + auto CPU fallback + dGPU battery protection) и `crates/ucc-i18n` (ICU4X `2.4`); легаси Qt6 удалён (`4ebc8e10`). Остаётся 12-пунктовый parity gate (IME, screen reader, HiDPI, Win11) | Выполнить нативный прототип на Wayland/X11/Win11 по 12-пунктовому parity gate (вкл. `ucc-i18n` и GPL-3.0-only аудит). Альтернатива: `Iced 0.14` software (MSRV `1.88`) или `egui 0.37` (MSRV `1.95`) |
| **F12** | `FIT-WIN-FAN` (`C03`) | `G-WIN-FAN`, `G-WIN-L6` | **Blocked-awaiting-HIL** | В preview введён честный fail-closed (`M16.WIN-PREVIEW-SAFETY`, `ADR-16`); независимый bounded auto fallback на Windows при hang/kill/S0ix не доказан | Подтвердить на HIL с реальной платой независимый OEM/EC watchdog или подписанный драйвер с автономным возвратом в `auto`. Альтернатива: без доказательства Windows manual fan / L6 остаётся `BLOCKED` |
| **F13** | 8000 Hz Input (`C12`) | `G-INPUT` | **Conditional** | Архитектура bounded data plane, `seq`-семантики, loss/release и приоритета `Safety > User > Automation` зафиксирована; 600 s нагрузка и P0 при насыщении не измерены | Прогнать 600 s нагрузочный тест (8000 Hz / 125 µs) + burst/reconnect/lock + планшет с tilt/pressure на Linux и Windows в Phase 5/M18. Альтернатива: батчинг, приоритетная изоляция, выделенный broker |
| **F14** | Plugin / Broker (`C07`) | `G-PLUGIN` | **Conditional** | Модель 4 рантаймов и 5 уровней OS-изоляции (`ADR-16`) зафиксирована; не проверены нативный revoke/drain и `AppContainer` confinement на Windows | Прогнать негативные тесты capability, межсессионный revoke и kill/drain на Linux и Windows (M17). Альтернатива: revocable broker proxy вместо raw direct handle |
| **F15** | Wasmtime (`C07`) | `G-WASM` | **Conditional** | Metadata probe `wasmtime 51.0.0` (`116` Linux / `115` Win nodes) подтвердил отдельный MSRV `1.97` и необходимость изолированного процесса; hostcall cancellation и AOT-кэш не проверены | Собрать минимальный WIT-компонент в изолированном supervisor на Linux и Windows с проверкой fuel/epoch/memory/cancellation. Альтернатива: поддерживаемый LTS Wasmtime или совместимый Component Model runtime |
| **F16** | HIL Matrix (`C10`, `C13`) | `G-HIL` | **Blocked-awaiting-HIL** | Модель воспроизводимого автоматизированного HIL-стенда с подписанными отчётами определена; физические прогоны (72 ч soak, 100 suspend, 100 AC/BAT, 1000 профилей) не выполнялись | Выполнить подписанные HIL-прогоны на сертифицированных платах Linux и Windows с независимыми приборами. Альтернатива: строгое ограничение совместимости только подтверждёнными tuples |
| **F17** | `FIT-DGPU-NOWAKE` (`C13`) | `G-D3COLD` | **Blocked-awaiting-HIL** | В `uwcc-rs` hwmon исключены обращения к PCI/NVML, Slint CPU-only не тянет Vulkan/wgpu; реальный counterfactual baseline + positive control на MSHybrid не измерены | Выполнить протокол атрибуции dGPU wakeups (Linux `runtime_pm` / Windows ETW, launch/close/hotplug/suspend/MUX) на реальном гибридном ноутбуке. Альтернатива: CPU-only артефакт или явный `Unknown/Unavailable` вне матрицы |
| **F18** | Energy / Cost (`C12`, `C13`) | `G-PERF` | **Blocked-awaiting-HIL** | Перфоманс-baseline `v1.0` создан (`specs/perf-baseline-v1.0.json`, статус `provisional_budget_pending_hil`), ждёт замеров на HIL; реальные p50/p95/p99, RSS/PSS и доверительные интервалы энергопотребления не сняты | Снять эталон `v1.0` и повторить независимые прогоны для `M16`/`v2.0` на контрольном железе. Альтернатива: устранение аллокаций на hot-path, разделение воркеров по `PhysicalConflictSet` |
| **F19** | Release / Upgrade (`C05`, `C13`) | `G-RELEASE` | **Go** | `xtask` синхронизирует все 10 манифестов, поддерживает `1.1.0-pre.1`/`pre.2`; `K-1 --mode release-gate` блокирует фиктивные evidence; требуются 2 независимых hermetic-билда и upgrade/downgrade прогоны | Прогнать hermetic builds, SBOM, Ed25519/Sigstore подписи и clean install/upgrade/downgrade на Arch/Deb/RPM/Nix/MSI в Phase 6/Stage 7. Альтернатива: staged platform artifacts до managed signing |
| **F20** | Support Lifetime (`C13`) | `G-RELEASE` | **Go** | Раздельные MSRV (`1.89` / `1.95` / `1.97`), скоуп `async-io` (`uccd` only), `cargo-deny` и `cargo-vet` зафиксированы в `TECHNOLOGY_DECISIONS.md` | Поддерживать target-specific graph audit, `cargo-vet` и репетиции миграции зависимостей на каждом релизном цикле. Альтернатива: pin LTS / поддерживаемый форк с назначенным владельцем |

---

## 4. Сводка распределения статусов и переход к Phase 1

| Статус | Количество | Позиции |
| :--- | :---: | :--- |
| **`Go`** | **5** | `F02`, `F04` *(артефакт `32137353` требует переаттестации на `HEAD`)*, `F09`, `F19`, `F20` |
| **`Conditional`** | **8** | `F01`, `F06`, `F08`, `F10` *(артефакт `32137353` требует переаттестации на `HEAD`)*, `F11`, `F13`, `F14`, `F15` |
| **`Blocked-awaiting-HIL`** | **7** | `F03`, `F05`, `F07`, `F12`, `F16`, `F17`, `F18` |
| **Итого** | **20** | **`F01..F20`** (0 пропущенных, 0 усечённых по `A01-01`) |

### Немедленные действия для перехода к `Phase 1` (`v1.1.0`) и разблокировки `Blocked-awaiting-HIL`

1. **Разблокировка `Phase 0a` → `Phase 1` (CI / хост, без HIL):**
   - завершить миграцию `Clock` Tier-1 и `xtask arch-check` (`ADR-15a`);
   - поднять `tools/Cargo.toml` (`[profile.sim-mode-a]`, `libm`, `clippy::disallowed_types`, `proptest`, `stateright`, `ADR-15b`) и прогнать кросс-арх `x86_64`/`aarch64` golden-test (`F06`);
   - реализовать дельту `UWCC_IOC_HEARTBEAT` (`0x09` / `BIT(10)` `UWCC_FLAG_HAS_DEADMAN_TOKEN`) + `O_CLOEXEC` + Windows fail-closed preview (`ADR-16`).
2. **Снятие `Conditional` в `Phase 2–3`:** собрать QEMU/KVM `Driver-in-VM` с clean-room `INOU0000` AML (`F10`), Windows MSVC guest (`F08`), нативный Slint parity + `ucc-i18n` прототип (`F11`) и Wasmtime `1.97` supervisor (`F15`).
3. **Статус `v1.2.0-rc.1` (canary) и оставшиеся `open`-пункты:** `40/47` требований `1.2.0` (включая `STAND.TIER2` / `F04` и `STAND.DRIVER` / `F10`, физический Linux HIL `M16.ARBITER`/`M16.LINUX-DEADMAN`/`STAND.PM`, `STAND.LINUX`/`STAND.ISOLATION`, `STAND.WINDOWS`/`M16.WIN-PREVIEW-SAFETY`) переводятся в `verified` с гибридной PQC-подписью (`Ed25519 + ML-DSA-87`) на коммите заморозки `v1.2.0-rc.1`. Оставшиеся `7/47` (`STAND.CANARY`, `STAND.MODE-C`, `STAND.PERIPH`, `STAND.INPUT`, `STAND.PLANT`, `STAND.CAL`, `STAND.ENVELOPE`) честно сохраняются `open` до завершения 7-дневного canary и кросс-ОС/приборных HIL-прогонов, поэтому GA-гейт `scripts/check_arch_docs.py --mode release-gate` остаётся в состоянии **`BLOCKED`**.
