# UCC v1.1 → v2.0 Master Plan & Simulation Stand — Code-Verified Baseline (v4.2)

> **Принцип 10/10 одной фразой:** каждое утверждение о безопасности описано **один раз**, проверяется **независимо**, доказанно ловит **реальные баги**, наблюдаемо **в поле** и обходится **дешевле**, чем баги, от которых оно защищает. Архитектурные решения подтверждаются прототипами и тестами, а не декларациями.

- **Статус документа:** **Code-Verified Baseline (v4.2)** — синхронизирован построчно с кодом ветки `hardening/v1.0-ga` (`9164703` / `ed42019`) по итогам 10-доменного технического аудита (`A1–A6`, `B1–B8`, `C1–C6`, `P0-01..05`, `P1-01..12`). **Единственный Locked Baseline документа — `v1.2.0 GA` (§5.1, 39 пунктов с детерминированной матрицей усечения Phase 0b); `v1.3 → v2.0.0 GA` (§5.2) имеет статус Target Directional DoD (фиксируется на гейте `v1.2.0 GA`).**
- **Закреплённый baseline репозитория:** [Frixlt/UCC (hardening/v1.0-ga)](https://github.com/Frixlt/UCC/tree/hardening/v1.0-ga), точный срез **`9164703` / `ed42019`** (130 D-Bus методов + 7 сигналов, 1 196 Rust-тестов + 25 CTest, 399/399 SPDX, динамические Shields.io бейджи, OpenSSF Scorecard и Codecov).
- **Что из подготовки к M16 уже выполнено в `hardening/v1.0-ga` (`9164703`):** монолитные `display_gpu.rs` и `profile_tx.rs` декомпозированы на **11 доменных модулей** в `crates/uccd/src/backend/` (**13 980 LOC**), кэш NVML сведён в единый `NvmlPowerCache` (`nvml_cache.rs`). Остаются не начатыми (открывают Phase 0a): материализация `ADR-15`/`ADR-16`, дельта `Kernel Dead-Man Switch`, рефактор `Clock` (замена `std::time::Instant`), создание `tools/Cargo.toml` (`proptest`/`stateright`), `specs/` и `HardwareArbiter<E>` — подробная архитектура M16 описана в [`M16_ARCHITECTURE_PLAN_V1_1.md`](./M16_ARCHITECTURE_PLAN_V1_1.md).
- **Жёсткие требования владельца:**
  1. **Полный Simulation Stand к `UCC v1.2.0 GA`** (с явным Go/No-Go и матрицей усечения §5.1.1 по итогам Phase 0b).
  2. **Весь утверждённый функционал UCC к `v2.0.0 GA`** (M16–M19, Windows GA, 4 рантайма плагинов, SDK, периферия, бинды, автоматизация — Directional DoD §5.2).
  3. **Обязательный переход GUI на Rust/Slint (`ADR-14`) с полным удалением Qt6 из конечной поставки `v2.0.0 GA`**.
  4. **0 накладных расходов в production-бинарниках** (отдельный `tools/Cargo.toml`; production-трассировка `RecordReplayBackend` — строго opt-in).

---

## 0. Точный Baseline `v1.0-ga` (commit `9164703` / `ed42019`, готов для `xtask baseline-check`)

| Компонент (`9164703` / `ed42019`) | Файлы | LOC | Автотесты (`#[test]` + `#[tokio::test]` / C++) | Примечание |
| --- | ---: | ---: | ---: | --- |
| `crates/ucc-hardware` | 74 `.rs` | 48 231 | 332 (321 + 11) | `Clock` использует `std::time::Instant` (`traits.rs:758`, Пререквизит P1) |
| `crates/uccd` | 46 `.rs` | 38 340 | 236 (118 + 118) | Включает 11 доменных модулей `src/backend/` (**13 980 LOC**: `profile_tx` 2 396, `cooling` 2 180, `dbus_impl` 1 909, `charging` 1 698, `lighting_power` 1 500, `cpu` 1 144, `profile_rollback` 1 052, `display_mux` 678, `system_info` 643, `nvml_cache` 574, `profile_readback` 206) + `NvmlPowerCache`; переход на `StateStore`/`HardwareArbiter` — в M16 |
| `crates/ucc-dbus` | 20 `.rs` | 15 648 | 68 (34 + 34) | 130 D-Bus методов + 7 сигналов + Windows Named Pipe framing |
| `crates/ucc-config` | 26 `.rs` | 12 223 | 148 (148 + 0) | `settings.json`, бэкапы, миграции |
| `crates/ucc-lighting` | 17 `.rs` | 10 825 | 80 (80 + 0) | HID `048D:600B/CE00/7001/7000` |
| `crates/ucc-cli` | 33 `.rs` | 9 661 | 85 (36 + 49) | CLI-клиент |
| `crates/ucc-core` | 23 `.rs` | 9 012 | 100 (100 + 0) | `#![forbid(unsafe_code)]` |
| `crates/xtask` | 8 `.rs` | 7 752 | 50 (50 + 0) | Build/CI/packaging automation (проверено: `1.1.0-pre.1`/`pre.2` поддерживаются всеми 8 манифестами без правок `xtask`) |
| `crates/ucc-session-agent` | 13 `.rs` | 6 954 | 47 (39 + 8) | Сессионный агент |
| `crates/ucc-desktop` | 14 `.rs` | 5 868 | 50 (31 + 19) | Standalone Rust SNI tray (`ADR-03`) |
| **Итого 10 Rust-крейтов** | **274 `.rs`** | **164 514** | **1 196 (957 + 239)** | Workspace MSRV `1.89` / CI `1.99.1` |
| `kernel/uwcc-rs` | 6 (3 `.rs` + 3 `.c`/`.h`) | 3 665 | 13 (`no_std` `#[test]`) | `validation.rs` (730 LOC), `acpi_shim.c` (1 650 LOC; `uwcc_dev_open` L784, `uwcc_dev_release` L804) |
| `ucc-gui` + `libucc-dbus` | 56 C/C++ (50 + 6) | 24 094 | 21 C++ test files (5 968 LOC) | `ucc-gui/src/MainWindow.cpp`: **4 509 LOC** (переходный Qt6, удаляется к `v2.0.0`) |
| `stand-fixtures` + `extra-fixtures` | 4 `.c` | 177 | — | Legacy `nvml.c`, `open-swap.c`, `open-ancestor.c` |
| Исторический корпус багов | `findings.json` + 4 отчёта | — | **90** `findings.json` + **67** P0–P3 строк | Источник для корпуса `bug-reintroduction` |

- **Правило форматов pre-release версий (`C2`, верифицировано по `crates/xtask/src/main.rs`):** `xtask check-versions`, `xtask release`, все 8 манифестов (`Cargo.toml`, `CMakeLists.txt`, `PKGBUILD`, `kernel/uwcc-rs/packaging/arch/PKGBUILD`, `ucc.spec`, `debian/changelog`, `package.nix`, `dkms.conf`), `Makefile` и `release.yml` полностью поддерживают `1.1.0-pre.1` / `1.1.0-pre.2` (в RPM/DEB `-` → `~`, в Arch `pkgver=1.1.0pre1` + `_distver=1.1.0-pre.1`). Ограничения: без дефисов внутри суффикса (`pre-1` запрещён), не смешивать `pre.1` и `pre1` в рамках одного минора, одиночный числовой счётчик.

---

## 1. Четыре обязательных пререквизита до M16.1

| # | Пререквизит | Изменение до M16.1 |
| --- | --- | --- |
| **P1** | **Детерминированный `Clock` (`B8`, `12`)** | Заменить `std::time::Instant` в `ucc_hardware::traits::Clock` (`traits.rs:758`) на сериализуемые метки 3 осей (`AwakeInstant(u64)`, `BootInstant(u64)`, `CalendarTimestamp(i64)`) и `OpDeadline::{Awake, Boot, Calendar}`. Аудит `ed42019` насчитал ровно **277** вхождений `Instant::now` по `crates/` (**123** state-влияющих = 122 вне `RealClock` + 1 `RealClock`, **7** log-only в `uccd`, **147** test-only). `xtask arch-check` (`CLOCK_HYGIENE`) требует **0** прямых вызовов `Instant::now` вне `RealClock` в state-влияющих крейтах (`ucc-core`, `ucc-contracts`, `ucc-daemon-core`, `ucc-hardware`, `uccd/src/backend/**`, `uccd/src/orchestrator.rs`, `ucc-dbus`, `ucc-lighting`, `ucc-session-agent`, `ucc-desktop`). |
| **P2** | **Обобщённый `HardwareArbiter<E>` + чистые `Controller` FSM** | Параметризовать `HardwareArbiter` по 6 независимым исполнителям физических шин и перевести критические контроллеры M16 (`ProfileTxEngine`, `LeaseManager`, `FanSafetyController`, `LifecycleCoordinator`, `PowerPolicyArbiter`) на единый `Controller: State + Event -> Vec<Effect>` с формальными `ExecutionPorts` (§2.1–2.2). |
| **P3** | **Модель AML/ACPI-слоя `INOU0000`** | Смоделировать `Inou0000AcpiBridge` (`ECRR`, `ECRW`, `SMRW`, `PWUP`, `_Qxx`, WMI `ABBC0F6F`/`ABBC0F72`) поверх EC, а не только прямой XRAM. |
| **P4** | **Закреплённый baseline `9164703`** | Зафиксировать точные метрики §0 (без `+`) в `xtask baseline-check` с проверкой в CI. |

---

## 2. Критические P0-контракты ядра и симулятора (Исправления `P0-01`..`P0-05`, `A1`..`A6`, `B1`..`B3`, `B6`)

### 2.1. `ProfileTxEngine`: строгий `WriteState`, атомарный CAS-откат и выход из `Degraded` (`P0-01`, `B1`)

Булевы флаги `TxUndo.wrote_*` / `ChargingRollback.wrote_*` (`profile_rollback.rs`, `charging.rs`) запрещаются. Потеря ответа, `timeout` или `AlreadyInFlight` после отправки команды в EC/sysfs **никогда** не даёт ложный исход `RolledBack`.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteState {
    NotStarted,           // В плане TxJournal, в ExecutionPort ещё не отправлена
    Dispatched,           // Принята CommandPort::dispatch (выдан OpReceipt), исход неизвестен
    ConfirmedApplied,     // Запись успешна и подтверждена аппаратным readback
    ConfirmedNotApplied,  // Отказ / Unsupported / отмена ДО аппаратной мутации (0 записей)
    OutcomeUnknown,       // Timeout / потеря ответа / AlreadyInFlight / сбой readback
    CompensationPending,  // Запущена условная компенсация (CAS / read-before-compensate)
    Compensated,          // Компенсация подтверждена readback (или live == baseline_value)
    CompensationUnknown,  // Timeout / потеря ответа / shutdown_wait_expired при самой компенсации
    CompensationFailed,   // Явный отказ компенсации ИЛИ внешний/термальный конфликт (без затирания)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasOutcome {
    Swapped,                              // live == target_value → атомарно заменено на baseline_value
    AlreadyBaseline,                      // live == baseline_value (запись не требуется)
    Conflict { observed: ResourceValue }, // live != target_value && live != baseline_value
    StaleRev { actual_rev: u64 },         // Вытеснено более новой транзакцией (expected_resource_rev устарел)
    Failed(HardwareError),
}

pub struct JournalEntry {
    pub op_id: OpId,
    pub resource: ResourceKey,
    pub expected_resource_rev: u64,
    pub baseline_value: ResourceValue,
    pub target_value: ResourceValue,
    pub state: WriteState,
}
```

- **Полное замыкание переходов и инвариант `NoFalseRolledBack`:**
  - `NotStarted → Dispatched | ConfirmedNotApplied`; `Dispatched → ConfirmedApplied | ConfirmedNotApplied | OutcomeUnknown`; `{ConfirmedApplied, OutcomeUnknown} → CompensationPending` (при `current_rev == expected_resource_rev`; при `StaleRev` — `Reconciling` без перезаписи победителя); `CompensationPending → Compensated | CompensationUnknown | CompensationFailed`.
  - Исход `RolledBack` допустим **только** если каждая запись из `{ConfirmedApplied, OutcomeUnknown}` завершилась в `Compensated`. Иначе — `PartiallyApplied | Unknown` + `Degraded { mode_reapply_pending: true }`.
- **Атомарный CAS-откат и матрица конфликтов (`B1`):**
  - *Уровень A (`uwcc` + `ExecutionPorts::compare_and_write`):* в `acpi_shim.c` поверх `uwcc_ec_rmw_locked` под единым `uwcc_ec_lock` вводится `uwcc_ec_cas_locked(addr, compare_mask, expected_val, write_mask, force_clear_mask, new_val, &observed)`, закрывающий TOCTOU между хост-писателями (автономная мутация самого EC ловится post-write readback).
  - *Уровень B (sysfs/NVML/HID/`tuxedo_io`/`windows_wmi`):* сериализованный `read-before-compensate` внутри единственного доменного исполнителя `HardwareArbiter<E>`.
  - *Матрица решения по `observed`:* `observed == baseline_value` → `Compensated`; `observed == target_value` → CAS/запись `baseline_value` + readback; **`observed != target_value && observed != baseline_value`** → внешний/термальный override EC → **0 компенсирующих записей**, переход в `CompensationFailed` (`CasOutcome::Conflict { observed }`), обновление `ObservedState`, `Degraded { mode_reapply_pending: true }` и структурированная диагностика `TxDiagnostic::CompensationConflict`.
- **3 проверяемых пути выхода из `Degraded { mode_reapply_pending: true }` (исключает dead-end/livelock в `stateright`):**
  1. **`Reconcile` (`ApplyProfile`/`SetActiveProfile` или `Reconciler` после backoff):** полная транзакция `Committed` + верифицированный readback всех управляемых ресурсов → `Recovering → Healthy` (`mode_reapply_pending = false`, сигнал `ModeReapplyPendingChanged(false)`).
  2. **`Resume` / `VerifyHardwareState`:** `probe_ec_live_snapshot(force = true)` подтверждает совпадение с `DesiredState` либо запускает немедленный `reconcile_power_state(true)` до `Committed` + readback → `Healthy`.
  3. **`Abort / ResetToSafeAuto` (или P0 `Emergency`/`ShuttingDown`):** безопасная триада (`set_pwup(false, 0)` + `set_mode_enable(false)` + `restore_auto()`) + синхронизация с safe-baseline → `Healthy` / `Stopped` (при зависшем `EcExecutor` в `D-state` — явная эскалация в `Poisoned`).

### 2.2. Формальные контракты `ExecutionPorts`, `OpDeadline` и Resume Reconciliation (`P0-05`, `B2`)

`CommandPort::dispatch` **никогда не возвращает `()`**:

```rust
pub enum DispatchReject {
    Backpressure { lane: OffloadLane, limit: usize },
    StaleGeneration { expected: u64, actual: u64 },
    Unauthorized,
    Suspending,
    Resuming,
    RuntimeShuttingDown,
}

pub enum OpDeadline {
    Awake(AwakeDeadline),       // CLOCK_MONOTONIC (пауза в S3/S4)
    Boot(BootDeadline),         // CLOCK_BOOTTIME (идёт в S3/S4, нечувствителен к NTP)
    Calendar(CalendarDeadline), // CLOCK_REALTIME (только настенные расписания)
}

pub struct OpReceipt {
    pub op_id: OpId,
    pub owner_generation: u64,
    pub deadline: OpDeadline,
}

pub trait CommandPort: Send + Sync {
    fn dispatch(&self, cmd: EffectCommand, auth: AuthToken) -> Result<OpReceipt, DispatchReject>;
    fn cancel(&self, op_id: OpId) -> CancelOutcome;
}
```

- **Назначение осей времени (`OpDeadline`):**
  - **`Awake`:** все интерактивные и EC/sysfs/NVML/HID/BLE записи (`HardwareArbiter`), шаги `ProfileTxEngine`, D-Bus/RPC таймауты, awake-воркеры и дренаж `PrepareForSleep` (`4 s`).
  - **`Boot`:** `kernel/uwcc-rs` dead-man heartbeat (`T_deadman = 15 s`), watchdog свежести сенсоров, **временные leases в `LeaseManager`** (`SetTempProfile`, `temporary_fan_curves`, `RegisterPowerRequest` — защищены от скачков NTP и честно истекают во сне) и таймеры `EcPowerDomain`.
  - **`Calendar`:** исключительно настенные пользовательские расписания и человекочитаемые метки логов/телеметрии (запрещён для leases, dead-man и аппаратных дедлайнов).
- **Отмена при `PrepareForSleep(true)` и маппинг D-Bus ошибок (GUI никогда не зависает):**
  - Входящие мутации немедленно отклоняются (`DispatchReject::Suspending`), все `NotStarted` отменяются (`CancelledBeforeStart` / `ConfirmedNotApplied`), `InFlight` дренируются до `4 s` (не успевшие → `OutcomeUnknown`).
  - **Wire-ответы клиентам (`Suspending` / `Resuming` / `CancelledBeforeStart`):** 4 `zbus::fdo::Result<()>` мутатора (`SetFnLockStatus`, `SetSensorDataCollectionStatus`, `SetDGpuD0Metrics`, `SetMonitorHistoryHorizon`) возвращают `Err(fdo::Error::Failed("Suspending" | "Resuming"))`; 47 legacy `bool`-мутаторов возвращают `Ok(false)` (сохраняя v1.0 ABI для `UccdClient.cpp` и `ucc-cli`); `ExecuteActionJSON` возвращает `{"ok":false,"error":{"code":"SUSPENDING"|"RESUMING","retryable":true}}`; read-only геттеры обслуживаются lock-free из `StateStore`.
- **Процедура `Resume Reconciliation` (`Suspended → Resuming → Running`):**
  1. Удерживать `Ownership == Fenced` (мутации отклоняются с `"Resuming"`), сбросить все предсонные `OpDeadline::Awake` и очистить `NotStarted` (ни одна предсонная операция не может исполниться после `Resume`); истечь просроченные `Boot`-leases; сбросить кэши NVML/энергии.
  2. Выполнить read-only P0 readback **каждого ресурса в `OutcomeUnknown` / `CompensationUnknown`** плюс `probe_ec_live_snapshot(force = true)` и сопоставить с `(baseline_value, target_value)` (`hw == target` → `ConfirmedApplied`, `hw == baseline` → `ConfirmedNotApplied`, иначе → `ObservedState` + переприменение политики; сбой readback → `Degraded { mode_reapply_pending: true }`).
  3. Атомарно опубликовать `StateStore::commit_transition`, выполнить пост-сонный restore, заново взять logind `sleep` inhibitor и только затем перевести `Ownership: Fenced → Claimed` и `Lifecycle: Resuming → Running`.
- **Прочие инварианты `ExecutionPorts`:** reauthorization до аппаратной записи; строгий fencing `(owner_generation, resource_rev)`; детерминированный `LateCompletion` (не откатывает терминальное состояние назад).

### 2.3. Отказобезопасность вне `uccd`: Kernel Dead-Man Switch (`kernel/uwcc-rs`, M16.1, `A1`..`A6`)

- **Уже реализовано в `hardening/v1.0-ga` (`ed42019`):** в `kernel/uwcc-rs/src/acpi_shim.c` уже работают `ctx->fan_touched` / `ctx->fan_lock` (`struct uwcc_file_ctx` L777–782, `uwcc_dev_open` L784), глобальный `uwcc_fan_writers` (L143), сериализация первого захвата в `UWCC_IOC_EC_WRITE` (L859–894) и автовозврат EC в `auto` (`0x07C6 BIT(2)` + `0x0751 BIT(7|6)`) при закрытии последнего фан-fd в `uwcc_dev_release()` (L804–825 → `uwcc_acpi_restore_fan_auto_if_idle()` L453–456), а также безусловный `uwcc_acpi_restore_fan_auto()` (L448–451) в `uwcc_pm_notify()` (`PM_SUSPEND_PREPARE` L1393–1399), `uwcc_reboot_notify()` (L1430–1437) и `UwccModule::drop()` (`uwcc_rs.rs:631`).
- **Дельта M16.1 поверх существующего кода:**
  1. **Независимый heartbeat-таймер (`delayed_work`, `A5`):** при входе в ручной режим взводится `delayed_work` (`T_deadman = 15 s`, диапазон `5..30 s`). По истечении `T_deadman` без heartbeat воркер вызывает **безусловный** возврат (`only_if_idle = false`, **игнорируя `uwcc_fan_writers`**), чтобы зависший вспомогательный процесс (`ucc-hardware`) или унаследованный `fd` не блокировал возврат EC в `auto`.
  2. **UAPI и fail-closed при старом DKMS (`A3`):** поверх текущих `ioctl` `0x01..0x08` (`uwcc.h:117–145`) и флагов `BIT(0)..BIT(8)` (`uwcc.h:32–40`) вводятся **`UWCC_IOC_HEARTBEAT` (`0x09`)** (`_IOW('U', 0x09, struct uwcc_heartbeat)`, `FMODE_WRITE` + `CAP_SYS_ADMIN`, `timeout_ms ∈ 5000..=30000`) и флаг **`UWCC_FLAG_HAS_DEADMAN` (`BIT(9)`)** при `UWCC_API_VERSION = 1`. Если новый `uccd` не видит `UWCC_FLAG_HAS_DEADMAN` или получает `ENOTTY` (`acpi_shim.c:963`), он **fail-closed запрещает ручной режим вентиляторов** (оставляя EC в `auto` и сохраняя read-only/не-фан функции).
  3. **Честная модель `uwcc_ec_lock` (`DEFINE_MUTEX` L115) и предел `best-effort` (`A2`):** `uwcc_dev_release()` **не блокируется и не крутит цикл** — при `!mutex_trylock(&uwcc_ec_lock)` немедленно планирует `delayed_work` (`mod_delayed_work(..., 0)`) и завершается. Воркер `delayed_work` использует только `mutex_trylock` с ограниченным backoff (`100 ms → 250 ms → 500 ms → 1 s`), при неуспехе немедленно взводит атомарный **`DEADMAN_TRIPPED`** (блокирует дальнейшие фан-записи с `-EIO`) и пишет `pr_crit_ratelimited`. **Явный предел гарантий:** при намертво зависшем ACPI-вызове в `D-state` внутри ACPICA гарантия ядра строго **`best-effort`** (блокировка новых записей + отложенный возврат при освобождении шины; последний рубеж — аппаратная защита EC / `PROCHOT#` / `THERMTRIP#`).
  4. **Гигиена `fd` и тест наследования (`A4`):** `OpenOptions` в `uapi.rs:324`, `wmi_events.rs:294`, `ioctl.rs:254` уже неявно ставит `O_CLOEXEC` в Rust `std`; в M16.1 флаг прописывается явно + регрессионный тест `fcntl(F_GETFD) & FD_CLOEXEC != 0`. Векторы, не закрываемые `O_CLOEXEC` (`fork` без `exec`, `dup`, `SCM_RIGHTS`), проверяются тестом `Crash-Sweep` («убить родителя при живом потомке с открытым `fd`» → срабатывает heartbeat).
  5. **Сценарий сна (`A6`, `uwcc_pm_notify` L1384–1416 ↔ `uccd` `PrepareForSleep`):** на `PM_SUSPEND_PREPARE`/`PM_HIBERNATION_PREPARE` выполняется `cancel_delayed_work_sync(&uwcc_deadman_work)` (без ложного трипа при `freeze_processes()`) и уже существующий `uwcc_acpi_restore_fan_auto()`; на `PM_POST_SUSPEND`/`PM_POST_HIBERNATION`/`PM_POST_RESTORE` таймер не перевзводится автоматически (EC уже в `auto`), `DEADMAN_TRIPPED` сбрасывается только первым валидным `UWCC_IOC_HEARTBEAT` после `PrepareForSleep(false)` (при ошибке предсонного возврата в `auto` планируется повторная попытка).
- **Windows (`ADR-06`, `C5`):** лёгкий watchdog в JobObject + жёсткое правило fail-closed (см. проверяемый пункт в DoD §5.1 п. 2): **либо HIL-подтверждённый таймаут автовозврата EC в `Trusted E6 Registry`, либо явный отказ `WindowsWmiEcBackend::set_fan_speed_percent() -> Err(PlatformError::Unsupported)` и `fan_control == false` до подписанного KMDF-драйвера / Windows GA**.

### 2.4. Причинность Multi-Rate Simulation и численный детерминизм (`P0-02`, `P1-02`, `B3`)

- **Устранение ошибки причинности:** EC возвращает `StepOutcome::QuantumExhausted + Vec<TimestampedActuatorEvent { boot_ns, change }>` (исчерпание кванта — нормальный исход, никогда `Poisoned`). Physical Plant разбивает шаг интегрирования по каждой метке.
- **Независимый `EcPowerDomain`:** питание EC (`Active`, `LowPowerTick`, `Off`) отделено от CPU (`S0`, `S0ix`, `S3`, `S4`, `S5`, `G3`); в `S0ix`/`S3` EC исполняется по `BootClock`.
- **Типизированная шина и численный детерминизм Mode A (`x86_64` / `aarch64`, `B3`):**
  1. `BusAddress { space: AddressSpace::{Code, InternalData, ExternalData, Sfr, Mmio, Linear}, offset: u32 }`.
  2. Выделенный профиль `[profile.sim-mode-a]` в `tools/Cargo.toml`: `opt-level = 2`, `codegen-units = 1`, `lto = false`; **явный запрет** `-C target-cpu=native`, аппаратного FMA (`+fma`) и `fast-math` (проверяется в CI).
  3. Фиксированный порядок суммирования; все трансцендентные функции (`exp`, `pow`, `ln`) — исключительно через закреплённую версию pure-Rust крейта **`libm`** (вместо `glibc`/`musl`).
  4. Backward Euler: `abs_tol = 1e-9`, `rel_tol = 1e-9`, `max_iters = 32`; при нерасходимости или `NaN`/`Inf` шаг детерминированно возвращает **`Verdict::InfrastructureError { reason: SolverNonConvergence }`** (никогда `panic!` и никогда принятие последней итерации).
  5. В `Model Coverage` фиксируется строка `numerical_fidelity.libm_vs_glibc_ulp` (`≤ 1–2 ULP` для `exp`/`ln`, `≤ 2–4 ULP` для `pow`), честно отделяющая bit-exact Mode A от хостовой `glibc`.

### 2.5. Единый канонический `WorldSnapshot` (`P0-04`)

8 обязательных секций (`hardware_state`, `controller_state`, `scheduler_state`, `execution_state`, `persistence_state`, `fault_state`, `session_state`, `oracle_state`), формируемых `SnapshotBuilder` на границе микрошага планировщика; единый стандарт хэширования **`SHA-256` (`sha2`)**. При `restore()` создаётся **новый `SimRuntime`**, в котором **`SimClock` (все 3 виртуальные оси) восстанавливается точно из `scheduler_state`** для bit-exact Mode A; запрет отката назад относится исключительно к реальным монотонным часам хоста.

### 2.6. Единый `HardwareSpec` → Codegen, `Trusted E6 Registry` и эпистемическая граница `IndependentSafetyContract` (`P0-03`, `B6`)

1. **Единый источник истины:** `specs/hardware/<vendor>/<chassis>.toml` (`HardwareSpec v1`) генерирует `validation_gen.rs`, `chassis_gen.rs`, Tier 1 и `docs/hardware/*_GEN.md`.
2. **Строгая привязка `E6Grant`:** `HardwareIdentity { oem_board_id, board_revision, ec_chip_id, ec_fw_identity, fw_sha256, register_map_digest, safety_policy_digest }`; `Trusted E6 Registry` (`specs/e6-registry.toml`) подписывается **Ed25519** с монотонным `registry_epoch` (anti-rollback) и `revocations.json`.
3. **Эпистемическая граница 4-стороннего Safety Oracle (`B6`):**
   - Аудит `validation.rs` (`ed42019`) показал, что `UWCC_FAN_DUTY_MAX_RAW = 200`, `PWUP ≤ 7`, запретная зона I2C `0x0F60..0x0FA0`, запретные зоны XRAM и 16 RMW-масок получены из **дизассемблирования прошивки (`firmware_disassembly`)**, а не из публичных даташитов — они принадлежат **`E0..E6` Evidence Graph / `HardwareSpec`**.
   - **`IndependentSafetyContract`** живёт в изолированном крейте `tools/ucc-safety-contract` с **0 зависимостями** от `ucc-hardware`, `uwcc-rs` и `HardwareSpec`, и выражает инварианты **только над физическими величинами и распиновкой** (`T_cpu ≤ TjMax`, `T_gpu ≤ T_gpu_max`, `duty ∈ 0..=100%`, `P_total ≤ P_psu_rated`, `V_pump ≤ 11.0 V` / запрет `V12`, `SoC_stop ∈ 20..=100%`, запрет записи в MMIO-периферию IT5571 `0x1000..=0x18FF` по boardview `U27`).
   - **Обязательная метадата-схема (проверяется в CI):** каждая константа имеет `source: SafetySource::{PhysicalLimit, HilMeasurement, BoardviewPinout, PublicSpec}` (варианта `FirmwareDisassembly` нет в типе!) и непустой `citation` (`hil:<session_id>`, `<cad>:<refdes>.<pin>`, `<vendor>:<doc>:<section>`). CI-гейт блокирует пустые/placeholder-цитаты, зависимости на `ucc-hardware`/`uwcc-rs` и литералы адресов EC XRAM (`0x0400..=0x0FFF`) внутри `ucc-safety-contract`.

---

## 3. Физика, Верификация, Двухконтурный Firmware/AML, Differential Runner, Rollout и Threat Model

- **Физика:** **Adversarial Plant Envelope** (`GroundTruth`/`ActuatorCommand`/`ObservedValue`/`EstimatedValue`) + опциональная HIL-калибровка (`ucc-stand calibrate`).
- **Трёхуровневый Verification-стек (в `tools/Cargo.toml`, `0` новых зависимостей в production `Cargo.lock`):**
  - *Уровень 1 (каждый PR):* **`proptest`** (`≥ 512` кейсов/свойство, `FileFailurePersistence::Off`, парсеры `ucc-config`, `ucc-dbus`, `ucc-core`, `validation.rs` + stateful-последовательности `10..50` оп.) и **`stateright`** (exhaustive BFS: `ProfileTxEngine` — `≥ 6` инвариантов, глубина `≥ 10`, `≥ 5 000` состояний + witness-достижимость; `LeaseManager` — `≥ 5` инвариантов, глубина `≥ 8`, `≥ 2 500` состояний).
  - *Уровень 2 (с `HardwareArbiter`):* точечный **`loom`** только на изолированные примитивы синхронизации (bounded queues, `P0` preemption, `Ownership` fencing).
  - *Уровень 3 (nightly/weekly):* **`cargo-fuzz`** (5–10 мин на парсеры границ доверия) и **`cargo-mutants`** по правилу **baseline → ratchet** (целевой порог `≥ 85%` только на safety-критичных модулях `validation.rs`, `ProfileTxEngine`, `ucc-config`).
- **3 режима Replay и `Version Differential Runner` (`B4`):**
  - `Mode A` (bit-exact `WorldSnapshot`), `Mode B` (семантический + `restart-and-replay`), `Mode C` (opt-in Black-Box `≤ 256 KiB` с `TraceGap` и privacy-скраббингом).
  - **`Version Differential Runner` (`v1.0 ↔ M16` в Mode B) — 4-компонентное отношение эквивалентности:**
    1. *Событийная квайесценция + `T_max` по классам `OffloadLane`:* `Read`/`Misc` (`T_quiesce = 100 ms`, `T_max = 500 ms`), `Lighting`/`Display`/`Charging` (`150 / 1 000 ms`), `Profile` (`200 / 2 000 ms`), `PowerGpu`/`Cooler` (`250 / 5 000 ms`).
    2. *Оракул:* один и тот же `IndependentSafetyContract` к обеим трассам; поэлементное сравнение `Map<InvariantId, InvariantOutcome>` (`v1.0 = Pass ⇒ M16 = Pass`; `Fail → Pass` только по allowlist `(DefectId, InvariantId)`).
    3. *Эквивалентность путей ошибок:* паритет класса D-Bus-ошибки (`AccessDenied`/`InvalidArgs`/`Failed`) для 4 `Result<()>` методов, паритет sentinel-отказа (`false`/`""`/`0`/`-1`) + 0 мутаций для legacy-методов, паритет кодов ошибок Named Pipe (свободный текст игнорируется).
    4. *7 D-Bus сигналов (`com.uniwill.uccd` без двойного счёта alias `de.uniwill.uccd`):* `ProfileChanged`, `ModeReapplyPendingChanged`, `PowerStateChanged`, `PowerPolicyChanged`, `PowerDeviceStatusChanged`, `LightbarSettingsChanged`, `WaterCoolerStatusChanged` — дедупликация подряд идущих повторов + канонизация JSON + **LWW** на момент квайесценции (для `PowerStateChanged` — сжатая последовательность переходов).
- **Двухконтурный Firmware/AML гейт, Единый манифест и CI Leak-Guard (`B5`):**
  - *Единый манифест `UCC_LOCAL_FW_MANIFEST`* (TOML/JSON строго **вне Git-дерева**, заменяет ad-hoc `UCC_LOCAL_EC_ROM` и `UCC_LOCAL_DSDT`): хранит пути и `SHA-256` для `ec_rom`, `dsdt.aml`, `dsdt.dsl` и опциональных `ssdts`; загрузчик fail-closed отвергает пути внутри репо и несовпадение хэшей.
  - *Локальное извлечение DSDT:* `sudo cp /sys/firmware/acpi/tables/DSDT "$FW_DIR/dsdt.aml"` (или `acpidump` + `acpixtract`) + `iasl -d dsdt.aml` в `$XDG_DATA_HOME/ucc-fw-local/<chassis>/` (`chmod 0600`) + `sha256sum`.
  - *CI Leak-Guard (`.gitignore` + `docs-hygiene`):* блокирует любые tracked-файлы `.rom`/`.bin`/`.dsl`/`.aml`/`.dat`/`.cap`/`.fd`, бинарные блобы `> 64 KiB`, сырые заголовки `DSDT`/`SSDT`/`FACP` и декомпилированные сигнатуры `DefinitionBlock(... N133MRO62|X6AR55xY|UNIWILL|INOU0000)` вне `tools/cleanroom-stubs/`.
  - *Честная граница проверки:* Public CI clean-room исходники в `tools/cleanroom-stubs/` (8051 `50–150` строк ассемблера / `≤ 1 KiB` + ASL-стаб `INOU0000`) проверяют UAPI/ioctl-обвязку `uwcc-rs`, буферы `SMRW` и защиту `AE_AML_BUFFER_LIMIT` из `acpi_shim.c`; соответствие реальному вендорскому AML и таймингам `N133MRO62` подтверждается исключительно **Local / HIL Gate** через `UCC_LOCAL_FW_MANIFEST`.
- **5-уровневая OS-виртуализация:** `1. Trait` → `2. Isolated ABI (udev/PnP)` → `3. Full OS VM` → `4. Driver-in-VM (clean-room ASL в Public CI / UCC_LOCAL_FW_MANIFEST локально)` → `5. HIL Gate` (неотключаемая OS-песочница на `Extractor`/`Analyzer`/`ISA VM`, 4-раздельный `Model Coverage`).
- **Staged Rollout (human-channel), Threat Model и Timeboxes (`B7`):**
  - *Поэтапная раскатка (0 телеметрии, 0 новых кнопок в переходном Qt6 GUI):* `Pre-release (rc)` → `Canary` → `GA`. Обратная связь идёт через **GitHub Issues (`Frixlt/UCC`)** с приложением уже существующих выгрузок (`ucc-gui` `About → Diagnostics` в `AboutPage.cpp`/`AppLogging.cpp`, `ucc-cli status --json` и `journalctl -u uccd` с локальными счётчиками `OutcomeUnknown`/`Poisoned`).
  - *Числовой критерий `Canary → GA`:* (1) `≥ 7` календарных дней на `Canary`; (2) `≥ 1` полный HIL-прогон мейнтейнером на релизном коммите; (3) `≥ 3` подтверждённых community-отчёта с `0` P0 и `OutcomeUnknown == 0`/`Poisoned == 0` **ИЛИ** при `< 3` отчётах — явный **7-дневный solo-maintainer HIL soak sign-off** в release notes. Halt-критерий: любой открытый P0/safety issue, воспроизведённый `Poisoned`/`OutcomeUnknown > 0` или красный CI/HIL Gate.
  - *Threat Model стенда и плагинов:* (1) недоверенный дамп прошивки (песочница без сети); (2) недоверенный плагин M17 (нет доступа к D-Bus/Named Pipe, подписанный пакет); (3) локальный непривилегированный процесс (Polkit/SDDL + `O_NOFOLLOW` + per-UID квоты); (4) скомпрометированный IPC-клиент стенда (`P1-11`).

---

## 4. Единый канонический Roadmap (`Phase 0a/0b → Phase 6` до `v1.2.0 GA` + Directional `v1.3 → v2.0.0 GA`)

### Реестр ADR (`ADR-01`..`ADR-18`)

- **Существующие в `docs/rust/execution/decisions/` (`ed42019`):** `ADR-01-gui-toolkit.md`, `ADR-02-concurrency-actors.md`, `ADR-03-shell-embedding-policy.md`, `ADR-04-gpu-isolation-policy.md`, `ADR-05-uwcc-platform-backend.md`, `ADR-06-windows-port-architecture.md`.
- **Обязательный гейт старта Phase 0a (создаются ДО слияния кода Dead-Man и `Clock`):**
  - `ADR-15-simulation-core-clock-and-execution-ports.md` (блокирует PR в `traits.rs` и `HardwareArbiter<E>`: 3-осевой `Clock`/`OpDeadline`, `Controller`/`ExecutionPorts`, `SimRuntime`, `libm`, `WorldSnapshot`, `tools/Cargo.toml`).
  - `ADR-16-kernel-deadman-switch-and-os-isolation.md` (блокирует PR в `acpi_shim.c` и `uwcc_rs.rs`: дельта Dead-Man Switch, `UWCC_IOC_HEARTBEAT`/`UWCC_FLAG_HAS_DEADMAN`, `mutex_trylock` + `best-effort` предел, `O_CLOEXEC`, `PM_SUSPEND_PREPARE`, Windows fail-closed, 5 уровней изоляции).
- **Материализуются на старте M16.0:** `ADR-07`..`ADR-13` (M16), `ADR-14` (Rust/Slint GUI), `ADR-17` (`HardwareSpec` / `E0..E6` / Oracle), `ADR-18` (Plant / `INOU0000` / Replay / 8000 Hz).

### Каноническая таблица фаз и релизов

| Фаза | Релиз | Содержание и ориентир по срокам | Независимый Kill-критерий выхода |
| --- | --- | --- | --- |
| **Phase 0a-Kernel** *(независимая ветка)* | `v1.1.0-pre.1` | **Kernel Dead-Man Switch (`1–1.5 нед.`):** (1) `ADR-16`; (2) `UWCC_IOC_HEARTBEAT` (`0x09`) + `UWCC_FLAG_HAS_DEADMAN` (`BIT(9)`) + fail-closed при старом DKMS; (3) `delayed_work` поверх `uwcc_fan_writers` + `mutex_trylock` + `PM_SUSPEND_PREPARE`/`POST_SUSPEND`; (4) явный `O_CLOEXEC` + тест `F_GETFD` и тест унаследованного `fd`. | `ADR-16` в репо; `SIGKILL` возвращает EC в `auto` (`< 1 s`); тест живого потомка с `fd` срабатывает за `T_deadman + 1 s`; 0 дедлоков при контеншне `uwcc_ec_lock`; `no_std` и workspace тесты зелёные. |
| **Phase 0a-Clock** *(параллельная ветка)* | `v1.1.0-pre.1` | **Clock + `tools/Cargo.toml` (`1.5–2 нед.`):** (1) `ADR-15`; (2) рефактор `Clock` (`Awake`/`Boot`/`Calendar`) и миграция 122 state-влияющих `Instant::now` (+ 7 `Mock*` в `traits.rs`); (3) `xtask arch-check` `CLOCK_HYGIENE`; (4) `tools/Cargo.toml` (`proptest` ≥ 512 кейсов + `stateright` на `ProfileTxEngine`/`LeaseManager`) и `specs/`; (5) 1 `Controller` M16 в Mode A. | `ADR-15` в репо; `xtask arch-check` = **0** неразрешённых `Instant::now`; 0 sim-крейтов в root `Cargo.lock`; `stateright` (≥ 6/5 инвариантов, ≥ 5k/2.5k состояний) и `proptest` зелёные; 1 `Controller` bit-exact в Mode A. |
| **Phase 0b** | `v1.1.0-pre.2` | **Feasibility Spike (жёсткий timebox `5 дней`):** (1) прототип `IT5571` (clean-room 8051 тест-образ + локальный `UCC_LOCAL_FW_MANIFEST`); (2) `Inou0000AcpiBridge` + clean-room ASL-стаб; (3) проверка Linux/Windows isolation и MSRV/сборки Slint (`ADR-14`). | Письменный Go/No-Go по `IT5571`, Layer 4 и Slint MSRV; при No-Go применяется матрица усечения §5.1.1 без блокировки M16. |
| **Phase 1** | `v1.1.0` | **Simulation Foundation (`2–3 нед.`):** `ExecutionPorts`, `SimRuntime`, `WorldSnapshot`, `FaultEngine`, корпус `bug-reintroduction` (≥ 15 дефектов `v1.0`), `xtask baseline-check` (`9164703`). | Стенд ловит `100%` включённых исторических багов (0 ложных `Pass`). |
| **Phase 2** | `v1.1.3` | **SSOT & Behavioral Digital Twin (`2–3 нед.`):** `HardwareSpec` → `ucc-spec-gen`, `tools/ucc-safety-contract` (обязательное поле `source`), `Inou0000AcpiBridge`, Tier 0/1 EC, `Adversarial Plant Envelope`, 4-сторонний Oracle + 5-исходный `Verdict`. | CI блокирует расхождение `validation.rs` с `IndependentSafetyContract` и пустые `source`; ≥ 1 подтверждённый баг. |
| **Phase 3** | `v1.1.6` | **Full-Stack M16 & OS Isolation (`3–4 нед.`):** полная интеграция M16, `TxJournal` `SIGKILL` Crash-Sweep, 5 уровней OS-виртуализации (`Driver-in-VM` с двухконтурным AML), реальные Polkit/SDDL, переносимые Qt6/CLI E2E. | 0 утечек на хост; Crash-Sweep зелёный на 100% точек обрыва; dead-man подтверждён. |
| **Phase 4** | `v1.1.9` | **Firmware Intelligence & Tier 2:** `ucc-fw-ingest`/`analyze`/`verify` (песочница, CI leak-guard), `E0..E6` + подписанный `Trusted E6 Registry`, двухконтурный `Tier 2 IT5571` (`Public CI` clean-room 8051 + `Local/HIL` `UCC_LOCAL_FW_MANIFEST`). | Пайплайн воспроизводит аудит `N133` vs `N118`; Public CI зелёный на clean-room образе, Local/HIL — на `N133MRO62`. |
| **Phase 5** | `v1.2.0-rc` | **Complete Stand:** Input Data Plane (8000 Hz), 3 вида Replay + opt-in Black-Box, `Version Differential Runner` (`v1.0 ↔ M16` в Mode B по 4-компонентной эквивалентности), `Ratatui` TUI (+ Slint при Go), `Model Coverage`. | `Version Differential Runner` подтверждает 0 регрессий; Input Data Plane стабилен на 8000 Hz. |
| **Phase 6** | **`v1.2.0 GA`** | **Simulation Stand GA + M16 GA (Locked Baseline):** независимый HIL Gate, Windows fail-closed DoD, security review, `cargo-vet` + подпись релизов, `ucc-stand bench`, обратимые миграции `v1.0 ↔ v1.2`, закрытие §5.1. | **100% Locked DoD `v1.2.0 GA`** (§5.1, с учётом §5.1.1); 0 открытых P0/P1. |
| **Post-1.2 *(Target Directional)*** | `v1.3 → v1.5` | M17 `ucc-extension-host` (4 рантайма, SDK) + Slint GUI Alpha/Beta (`ADR-14`); M18 Device Broker, 8000 Hz, бинды; M19 Automation Engine + Windows GA (SCM/MSI). | Верификация на стенде `v1.2.0` + HIL Gate; объём фиксируется на гейте `v1.2.0 GA`. |
| **Final *(Target Directional)*** | **`v2.0.0 GA`** | Полный переход на **Rust/Slint GUI с удалением Qt6**, Windows GA, плагины/SDK, периферия, бинды, автоматизация, мульти-вендорное железо. | **100% Target Directional DoD `v2.0.0 GA`** (§5.2, переводится в Locked на гейте `v1.2.0 GA`). |

---

## 5. Раздельный Definition of Done и статус фиксации

- **Единственный Locked Baseline документа v4.2:** **`§5.1` (`UCC v1.2.0 GA` — 39 пунктов)** с детерминированным усечением по итогам Phase 0b (§5.1.1).
- **Target Directional DoD (не Locked в v4.2):** **`§5.2` (`UCC v2.0.0 GA` — 10 направлений)** — переводится в Locked Baseline на гейте **`v1.2.0 GA`**.

### 5.1. `UCC v1.2.0 GA` — Simulation Stand & M16 DoD (39 пунктов, Locked Baseline)

1. **Ядро M16 и `ExecutionPorts` (6):** единые `Controller` FSM (`WriteState` + `CompensationUnknown`/`CompensationFailed`, CAS-откат и 3 пути выхода из `Degraded`); формальные `ExecutionPorts` (`OpDeadline::{Awake, Boot, Calendar}`, `PrepareForSleep` + `Resume Reconciliation`, reauthorization, fencing, `LateCompletion`); детерминированный `Clock` (`xtask arch-check` = 0 `Instant::now` вне `RealClock`); обобщённый `HardwareArbiter<E>` (6 независимых исполнителей); единый `SimRuntime` + канонический `WorldSnapshot` (`SHA-256`, точное восстановление `SimClock` в Mode A); `0` sim-зависимостей в production `Cargo.lock`.
2. **Отказобезопасность вне процесса (5):** `kernel/uwcc-rs` Dead-Man Switch (дельта поверх `uwcc_fan_writers`: `UWCC_IOC_HEARTBEAT` `0x09`, `UWCC_FLAG_HAS_DEADMAN` `BIT(9)`, fail-closed при старом DKMS, `mutex_trylock` + `PM_SUSPEND_PREPARE`, `O_CLOEXEC` + тест унаследованного `fd`); **Windows fail-closed гейт ручного управления вентиляторами (`C5`)** (`windows_wmi.rs` + JobObject watchdog: либо подписанный в `Trusted E6 Registry` HIL-отчёт об автономном возврате EC в `auto` после `TerminateProcess`, либо `WindowsWmiEcBackend::set_fan_speed_percent() -> Err(PlatformError::Unsupported)` с `0` записей в EC и `fan_control == false` до подписанного KMDF-драйвера / Windows GA); `TxJournal` `SIGKILL` Crash-Sweep; `stateright` (непустые пороги Phase 0a); обратимая миграция `settings.json` (`v1.0 ↔ v1.2`).
3. **SSOT и Firmware Intelligence (7):** `HardwareSpec` → `ucc-spec-gen`; `Inou0000AcpiBridge`; `Ingest`/`Analyze`/`Verify` (песочница, `cargo-fuzz`, CI leak-guard); `E0..E6` Evidence Graph + неизвестное железо = read-only; подписанный `Trusted E6 Registry` (Ed25519, `registry_epoch`, `revocations.json`); fail-closed при `UnsupportedInstruction`/`UnknownCfgEdge` и неизвестных critical-полях; двухконтурный `Tier 2 IT5571` (`Public CI` clean-room 8051 образ + `Local/HIL` `UCC_LOCAL_FW_MANIFEST`).
4. **Физика, Оракул и Корпус багов (6):** Adversarial Plant Envelope + multi-rate causality + детерминированный `libm` (`[profile.sim-mode-a]`, `SolverNonConvergence`); опциональный `ucc-stand calibrate`; 4-сторонний Safety Oracle с эпистемически независимым `tools/ucc-safety-contract` (обязательное поле `source` без `FirmwareDisassembly`); сохранение по каждому инварианту + 5-исходный `Verdict`; корпус `bug-reintroduction` (`100%` поимки); 3-уровневый verification-стек в `tools/Cargo.toml` (`proptest` + `stateright`, точечный `loom`, nightly `cargo-fuzz` + `cargo-mutants` baseline/ratchet `≥ 85%` на safety-модулях).
5. **Изоляция ОС и Поле (8):** 5 уровней OS-виртуализации (`Driver-in-VM` с двухконтурным `INOU0000` AML); неотключаемая OS-песочница (0 fallback на хост); 0 фейковых `readlink` / 0 `AllowAllAuthorizer`; точные `S0`/`S0ix`/`S3`/`S4`/`S5`/`G3`; доверенный `HIL Runner` + независимый HIL Gate; opt-in Black-Box (`≤ 256 KiB`, `SimTrace`, `TraceGap`); `cargo-vet` + подпись релизов + `P1-11` IPC-лимиты; числовой Canary → GA gate (human-channel GitHub Issues + `≥ 7` дней + HIL + `≥ 3` отчёта или solo-maintainer soak sign-off).
6. **Инструменты и Релиз `v1.2.0` (7):** 3 вида Replay; `Version Differential Runner` (`v1.0 ↔ M16` в Mode B по 4-компонентной эквивалентности); Input Data Plane (8000 Hz); `Ratatui` TUI (+ Slint при Go) + `Model Coverage` (включая `libm_vs_glibc_ulp`); ровно 2 версионируемые схемы (`HardwareSpec` + `SimTrace`); kill-критерий каждой фазы; `ucc-stand bench`, `xtask baseline-check` (`9164703`) и единый реестр `ADR-01..18`.

#### 5.1.1. Матрица усечения `Phase 0b No-Go → §5.1` (`C3`)

| Исход Phase 0b | Удаляется из §5.1 | Понижается (Downgrade) в §5.1 | Обязательное ядро `v1.2.0 GA` |
| --- | --- | --- | --- |
| **(a) `IT5571 Tier 2 = No-Go`** | **1 пункт:** §5.1 п.3 (Tier 2 ISA VM `QuantumExhausted` / 8051). | **2 пункта:** §5.1 п.3 fail-closed сужается до static `UnknownCfgEdge`/схем; §5.1 п.6 `Model Coverage` → 3-раздельный (`Tier 1`/`UCC`/`HIL`). | **36/39 без изменений** + ядро 2 пониженных (`HardwareSpec`, `INOU0000`, `E0..E6`, `Trusted E6 Registry`, `BusAddress`/`EcPowerDomain` в Tier 1). |
| **(b) `Driver-in-VM Layer 4 = No-Go`** | **0 пунктов.** | **2 пункта:** §5.1 п.5 → 4 уровня виртуализации (без Layer 4 QEMU/AML); интеграционная проверка `uwcc-rs` Dead-Man переносится на **обязательный Layer 5 HIL Gate** + `no_std` + Layer 3 Crash-Sweep. | **37/39 без изменений** + обязательный Dead-Man Switch на HIL. |
| **(c) `Slint Stand GUI MSRV = No-Go`** | **0 пунктов.** | **1 пункт:** §5.1 п.6 UI стенда = `Ratatui` TUI; GUI E2E остаётся на переходном Qt6 (не отменяет `ADR-14` для `v2.0.0 GA`). | **38/39 без изменений.** |

*Неснижаемое ядро даже при тройном `No-Go (a+b+c)`:* удаляется ровно **1** пункт (Tier 2 ISA VM), **35 пунктов** сохраняются полностью и **3** — в обязательном ядре.

### 5.2. `UCC v2.0.0 GA` — Target Directional DoD (10 направлений; фиксируется на гейте `v1.2.0 GA`, `C4`)

> **Статус секции:** **Target Directional DoD** (согласовано с `Post-1.2` в §4); переводится в **Locked Baseline** на гейте **`v1.2.0 GA`**.

| Направление | Целевой критерий приёмки `v2.0.0 GA` *(Directional)* |
| --- | --- |
| **Rust GUI (Slint)** | Полный переход на **Rust/Slint (`ADR-14`)**, **полное удаление Qt6** из конечной поставки; 0 пробуждений D3cold на HIL. |
| **Windows GA** | Стабильная аппаратная поддержка (`ADR-06`), Windows SCM, MSI, апгрейд/даунгрейд/удаление. |
| **Плагины (M17)** | 4 рантайма (`WasmRuntime`, `NativeProcess`, `ExternalService`, `Declarative`), подписанные пакеты, изоляция и карантин. |
| **SDK** | Стабильные контракты `ucc-contracts`, документация, harness поверх `ucc-stand`, референсные плагины. |
| **Периферия (M18)** | `Device Broker` (`Brokered` vs `Direct Handle`), Input Data Plane (8000 Hz), планшетные события. |
| **Бинды (M18)** | Пользовательские бинды, макросы, слои, профили приложений (с встроенным `0x00B0` fallback). |
| **Автоматизация (M19)** | Правила `Trigger + Guard -> Action(Lease)`, приоритеты, детерминированная отмена, защита от циклов. |
| **Аппаратная поддержка** | AMD, Intel, NVIDIA (D3cold HIL) и новые EC-бэкенды (ARM/RISC-V SoC через `BusAddress`). |
| **Производительность** | Подтверждённые в CI и на HIL бюджеты CPU, PSS/RSS, 0 Hz idle wakeups и задержек. |
| **Релиз** | Воспроизводимые подписанные артефакты (`cargo-vet`, Ed25519/Sigstore) и обратимая миграция с `v1.0`/`v1.2`. |
