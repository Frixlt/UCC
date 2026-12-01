# UCC v1.1 → v2.0 Master Plan & Simulation Stand — ARB Audit-Aligned Baseline (v4.4)

> **Принцип 10/10 одной фразой:** каждое утверждение о безопасности описано **один раз**, проверяется **независимо**, доказанно ловит **реальные баги**, наблюдаемо **в поле** и обходится **дешевле**, чем баги, от которых оно защищает. Архитектурные решения подтверждаются прототипами, тестами и автоматическим валидатором плана (`scripts/check_arch_docs.py`), а не декларациями.

- **Статус документа:** **ARB Audit-Aligned Baseline (v4.4)** — синхронизирован с кодом `v1.0.0-rc2` (`hardening/v1.0-ga` @ `e46bfb7`), каноническим пакетом архитектурного аудита (`REQUIREMENTS_TRACEABILITY.toml` — 74 требования, `ARCHITECTURE_CONTRACTS.md` `C01–C13`, `FINAL_ROADMAP.md` `Stage 0..7` / `G-PROCESS..G-RELEASE`, `FEASIBILITY_AND_PROOF_MATRIX.md` `F01..F20`, `TARGET_ARCHITECTURE.md`, `TECHNOLOGY_DECISIONS.md`) и усиленным валидатором **`K-1`** (`scripts/check_arch_docs.py`). **Оба релизных рубежа (`v1.2.0 GA` §5.1 и `v2.0.0 GA` §5.2) опираются на единый Locked реестр `REQUIREMENTS_TRACEABILITY.toml`; лазейка усечения обязательных требований при `No-Go` удалена (`A01-01`: при невыполнении обязательного гейта релиз получает статус `BLOCKED`).**
- **Закреплённый baseline репозитория:** [Frixlt/UCC (hardening/v1.0-ga)](https://github.com/Frixlt/UCC/tree/hardening/v1.0-ga), релиз-кандидат **`v1.0.0-rc2`** (`e46bfb7`: 130 D-Bus методов + 7 сигналов, 1 196 Rust-тестов + 13 `no_std`-тестов ядра + 27 CTest, 8 версионируемых манифестов, `401/401` SPDX 100%, 6 SHA-pinned CI-воркфлоу, динамические Shields.io бейджи, OpenSSF Scorecard и Codecov).
- **Что из подготовки к M16 уже выполнено в `hardening/v1.0-ga` (`9164703`):** монолитные `display_gpu.rs` и `profile_tx.rs` декомпозированы на **11 доменных модулей** в `crates/uccd/src/backend/` (**13 980 LOC**), кэш NVML сведён в единый `NvmlPowerCache` (`nvml_cache.rs`). Остаются не начатыми (открывают Phase 0a): материализация `ADR-15a`/`ADR-15b`/`ADR-16`, дельта `Kernel Dead-Man Switch`, рефактор `Clock`, перфоманс-baseline `v1.0`, создание `tools/Cargo.toml` (`proptest`/`stateright`), `specs/` и `HardwareArbiter<E>` — подробная архитектура M16 описана в [`M16_ARCHITECTURE_PLAN_V1_1.md`](./M16_ARCHITECTURE_PLAN_V1_1.md).
- **Жёсткие требования владельца:**
  1. **Полный Simulation Stand к `UCC v1.2.0 GA`** (включая `Tier 2 OEM IT5571` и `Driver-in-VM` без усечения обязательных требований — при сбое эксперимента меняется реализация, а невыполненный обязательный гейт переводит релиз в **`BLOCKED`**, см. §5.1.1 и `FINAL_ROADMAP.md`).
  2. **Весь утверждённый функционал UCC к `v2.0.0 GA`** (M16–M19, Windows GA, 4 рантайма плагинов, SDK, периферия, бинды, автоматизация — зафиксировано в `REQUIREMENTS_TRACEABILITY.toml` и §5.2).
  3. **Обязательный переход GUI на Rust/Slint (`ADR-14`) с полным удалением Qt6 из конечной поставки `v2.0.0 GA`**.
  4. **0 накладных расходов в production-бинарниках** (отдельный `tools/Cargo.toml`; production-трассировка `RecordReplayBackend` — строго opt-in).

---

## 0. Точный Baseline `v1.0-ga` (commit `9164703` / `ed42019`, готов для `xtask baseline-check`)

| Компонент (`9164703` / `ed42019`) | Файлы | LOC | Автотесты (`#[test]` + `#[tokio::test]` / C++) | Примечание |
| --- | ---: | ---: | ---: | --- |
| `crates/ucc-hardware` | 74 `.rs` | 48 231 | 332 (321 + 11) | `Clock` использует `std::time::Instant` (`traits.rs:758`, `RealClock` L768, Пререквизит P1) |
| `crates/uccd` | 46 `.rs` | 38 340 | 236 (118 + 118) | Включает 11 доменных модулей `src/backend/` (**13 980 LOC**: `profile_tx` 2 396, `cooling` 2 180, `dbus_impl` 1 909, `charging` 1 698, `lighting_power` 1 500, `cpu` 1 144, `profile_rollback` 1 052, `display_mux` 678, `system_info` 643, `nvml_cache` 574, `profile_readback` 206) + `NvmlPowerCache`; переход на `StateStore`/`HardwareArbiter` — в M16 |
| `crates/ucc-dbus` | 20 `.rs` | 15 648 | 68 (34 + 34) | 130 D-Bus методов + 7 сигналов + Windows Named Pipe framing |
| `crates/ucc-config` | 26 `.rs` | 12 223 | 148 (148 + 0) | `settings.json`, бэкапы, миграции |
| `crates/ucc-lighting` | 17 `.rs` | 10 825 | 80 (80 + 0) | HID `048D:600B/CE00/7001/7000` |
| `crates/ucc-cli` | 33 `.rs` | 9 661 | 85 (36 + 49) | CLI-клиент |
| `crates/ucc-core` | 23 `.rs` | 9 012 | 100 (100 + 0) | `#![forbid(unsafe_code)]` |
| `crates/xtask` | 8 `.rs` | 7 752 | 50 (50 + 0) | Build/CI/packaging automation (синхронизирует все **8 манифестов**; `1.1.0-pre.1`/`pre.2` поддерживаются без правок `xtask`) |
| `crates/ucc-session-agent` | 13 `.rs` | 6 954 | 47 (39 + 8) | Сессионный агент |
| `crates/ucc-desktop` | 14 `.rs` | 5 868 | 50 (31 + 19) | Standalone Rust SNI tray (`ADR-03`) |
| **Итого 10 Rust-крейтов** | **274 `.rs`** | **164 514** | **1 196 (957 + 239)** | Base workspace MSRV `1.89` / CI `1.99.1`; отдельные package-пороги (`A02-01`): Slint `1.19.1` → `1.95`, Wasmtime `51` / Cranelift `0.138` → `1.97` |
| `kernel/uwcc-rs` | 6 (3 `.rs` + 3 `.c`/`.h`) | 3 665 | 13 (`no_std` `#[test]`) | `validation.rs` (730 LOC), `acpi_shim.c` (1 650 LOC; `uwcc_dev_open` L784, `uwcc_dev_release` L804, `ENOTTY` L964) |
| `ucc-gui` + `libucc-dbus` | 56 C/C++ (50 + 6) | 24 094 | 21 C++ test files (5 968 LOC) | `ucc-gui/src/MainWindow.cpp`: **4 509 LOC** (переходный Qt6, удаляется к `v2.0.0`) |
| `stand-fixtures` + `extra-fixtures` | 4 `.c` | 177 | — | Legacy `nvml.c`, `open-swap.c`, `open-ancestor.c` |
| Исторический корпус багов | `findings.json` + 4 отчёта | — | **90** `findings.json` + **67** P0–P3 строк | Источник для корпуса `bug-reintroduction` |

- **Перфоманс-baseline `v1.0` (снимается в Phase 0a-Clock):** до начала M16 фиксируется эталонный замер `v1.0` (`uccd` idle CPU %, PSS/RSS, wakeups/s, p50/p99 latency D-Bus read/write) в `specs/perf-baseline-v1.0.json`, чтобы на Phase 5/6 сравнивать `M16` (`ArcSwap` + 6 исполнителей) с `v1.0` по объективным цифрам.
- **Правило форматов pre-release версий (`C2`, верифицировано по `crates/xtask/src/main.rs:945`):** `xtask check-versions`, `xtask release`, все **8 манифестов** (`Cargo.toml`, `CMakeLists.txt`, `PKGBUILD`, `kernel/uwcc-rs/packaging/arch/PKGBUILD`, `ucc.spec`, `debian/changelog`, `package.nix`, `dkms.conf`), `Makefile` и `release.yml` полностью поддерживают `1.1.0-pre.1` / `1.1.0-pre.2` (без дефисов внутри суффикса, без смешения `pre.1`/`pre1` в одном миноре, одиночный числовой счётчик).

---

## 1. Четыре обязательных пререквизита до M16.1 (с явным размещением в фазах)

| # | Пререквизит | Размещение в Roadmap | Изменение до M16.1 |
| --- | --- | --- | --- |
| **P1** | **Детерминированный `Clock` + `boot_id` (`B-3`, `B8`)** | **Phase 0a-Clock** (Tier-1) + **Phase 3A** (Tier-2) | Заменить `std::time::Instant` в `ucc_hardware::traits::Clock` (`traits.rs:758`) на сериализуемые метки 3 осей (`AwakeInstant(u64)`, `BootInstant(u64)`, `CalendarTimestamp(i64)`), `OpDeadline::{Awake, Boot, Calendar}` и пару **`(boot_id, BootInstant)`** (из `/proc/sys/kernel/random/boot_id`) для персистентных журналов/leases. Из **277** вхождений `Instant::now` по `crates/` (**123** state-влияющих = 122 вне `RealClock` + 1 `RealClock`, **7** log-only, **147** test-only) в Phase 0a-Clock мигрируется **Tier-1** (`uccd`, `ucc-hardware`, `ucc-dbus`, `ucc-lighting` — 89 точек, критичных для Mode A), а **Tier-2** (`ucc-session-agent` 28 + `ucc-desktop` 5) — в Phase 3A. `xtask arch-check` (`CLOCK_HYGIENE`) требует **0** прямых `Instant::now` вне `RealClock` в `ucc-core`, `ucc-hardware`, `uccd/src/backend/**`, `uccd/src/orchestrator.rs`, `ucc-dbus`, `ucc-lighting` (и в `ucc-contracts` / `ucc-daemon-core` *после создания* в M16.0). |
| **P2** | **Обобщённый `HardwareArbiter<E>` (`PhysicalConflictSet`) + `ExecutionPorts` + чистые `Controller` FSM** | **Phase 0a-Clock** (минимальный `ExecutionPorts` + 1 `Controller` в Mode A) → **Phase 1** (полные `ExecutionPorts`) → **Phase 3A** (`HardwareArbiter<E>`) | Параметр **`E: ExecutorBackend`** переключает среду исполнения (реальная OS vs `SimRuntime`). Очереди сериализации назначаются по **`PhysicalConflictSet`** (`A04-02`, `C01`), а не только по логическим доменам (`Ec`/`Gpu`/`Hid`), так как GPU power ioctl и Lightbar EC hooks делят общий `uwcc_ec_lock`; арбитр обслуживает **5 уровней приоритета (`P0–P4`)** и отделяет блокировку приёма от доказуемого **`Started(g) → Retired`** перед выдачей нового `owner_generation` (`A04-01`). |
| **P3** | **Модель AML/ACPI-слоя `INOU0000`** | **Phase 0b** (прототип) → **Phase 2** (полный мост) | Смоделировать `Inou0000AcpiBridge` (`ECRR`, `ECRW`, `SMRW`, `PWUP`, `_Qxx`, WMI `ABBC0F6F`/`ABBC0F72`) поверх EC, а не только прямой XRAM. |
| **P4** | **Закреплённый baseline `9164703` + перфоманс-baseline `v1.0`** | **Phase 0a-Clock** (`xtask baseline-check` + `specs/perf-baseline-v1.0.json`) | Зафиксировать точные метрики §0 (без `+`) и базовые метрики `v1.0` (idle CPU, RSS, wakeups/s) в CI. |

---

## 2. Критические P0-контракты ядра и симулятора (Исправления `P0-01`..`P0-05`, `A1`..`A6`, `B-1`..`B-5`, `B1`..`B6`)

### 2.1. `ProfileTxEngine`: замкнутый `WriteState`, `CompensationConflict`, порядок отката и выход из `Degraded` (`P0-01`, `B-4`, `B1`)

Булевы флаги `TxUndo.wrote_*` / `ChargingRollback.wrote_*` (`profile_rollback.rs`, `charging.rs`) запрещаются. Потеря ответа, `timeout` или `AlreadyInFlight` после отправки команды в EC/sysfs **никогда** не даёт ложный исход `RolledBack`.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteState {
    NotStarted,           // В плане TxJournal, в ExecutionPort ещё не отправлена
    Dispatched,           // Принята CommandPort::dispatch (выдан OpReceipt), исход неизвестен
    ConfirmedApplied,     // Запись успешна и подтверждена аппаратным readback
    ConfirmedNotApplied,  // Отказ / Unsupported / отмена ДО аппаратной мутации (0 записей)
    OutcomeUnknown,       // Timeout / потеря ответа / AlreadyInFlight / сбой readback
    Superseded,           // Вытеснена более новой транзакцией (StaleRev) — компенсация не запускается
    CompensationPending,  // Запущена условная компенсация (CAS / read-before-compensate)
    Compensated,          // Компенсация подтверждена readback (или live == baseline_value)
    CompensationUnknown,  // Timeout / потеря ответа / shutdown_wait_expired при самой компенсации
    CompensationFailed,   // Технический сбой записи/readback при компенсации (retryable)
    CompensationConflict, // Внешний/термальный override EC (live != target && != baseline; НЕ retryable!)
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

- **Замкнутость переходов `WriteState` (все состояния объявлены в `enum`, `B-4`):**
  - `NotStarted → Dispatched | ConfirmedNotApplied | Superseded`;
  - `Dispatched → ConfirmedApplied | ConfirmedNotApplied | OutcomeUnknown`;
  - `{ConfirmedApplied, OutcomeUnknown} → CompensationPending` (при `current_rev == expected_resource_rev`) **или** `→ Superseded` (при `StaleRev`, без перезаписи победителя);
  - `CompensationPending → Compensated | CompensationUnknown | CompensationFailed | CompensationConflict`.
  - Исход `RolledBack` допустим **только** если каждая запись из `{ConfirmedApplied, OutcomeUnknown}` завершилась в `Compensated`. Иначе — `PartiallyApplied | Unknown` + `Degraded { mode_reapply_pending: true }`.
- **Порядок, частичный сбой и ревизия компенсации (`B-4`):**
  - *Порядок (`A06-01`, `C04`):* планирование по **DAG ресурсных зависимостей** (при равных условиях — обратный порядок LIFO) с обязательными доменными инвариантами безопасности: **возврат вентиляторов в `auto` до снятия `PWUP`** (при HIL-подтверждении на плате), **ODM до восстановления TDP-каналов**, **`charging` `start < end`**. `Unsupported` при компенсации **никогда** не считается успехом; персистентный коммит различает `PersistOutcome::{NotApplied, AppliedDurable, AppliedDurabilityUnknown}` (`A06-02`, `C05` — ошибка `fsync` родительского каталога не может возвращать `AppliedDurable`).
  - *Сбой на середине отката:* `CompensationFailed` или `CompensationConflict` на записи `k` **не останавливает** компенсацию остальных независимых записей `k-1..0` (кроме шагов, прямо зависящих от провалившейся предусловием); транзакция завершается `PartiallyApplied | Unknown`.
  - *Ревизия компенсирующей записи:* успешная компенсация инкрементирует `resource_rev` с тегом `WriteOrigin::Compensation(tx_id)` — `Reconciler` проверяет `(origin, tx_id)` и **не** запускает повторный цикл «применить ↔ откатить».
- **CAS-откат (`B-2`, `B1`) и разделение `CompensationFailed` vs `CompensationConflict`:**
  - *Уровень A (Phase 3A, опциональный UAPI):* `UWCC_IOC_EC_CAS` (`0x0A`, `UWCC_FLAG_HAS_CAS` `BIT(10)`) поверх `uwcc_ec_cas_locked` в `acpi_shim.c` (см. §2.3 и Phase 3A); на старом DKMS без `BIT(10)` автоматически используется Уровень B.
  - *Уровень B (базовый, работает на всех бэкендах):* сериализованный `read-before-compensate` внутри единственного доменного исполнителя `HardwareArbiter<E>`.
  - *Матрица по `observed`:* `observed == baseline_value` → `Compensated`; `observed == target_value` → CAS/запись `baseline_value` + readback (`Compensated | CompensationFailed | CompensationUnknown`); **`observed != target_value && observed != baseline_value`** → **`CompensationConflict`** (`0` компенсирующих записей, `TxDiagnostic::CompensationConflict`).
- **3 пути выхода из `Degraded { mode_reapply_pending: true }` (без борьбы с EC и без livelock в `stateright`):**
  1. **`Reconcile` (`ApplyProfile`/`SetActiveProfile` или периодический `Reconciler` после backoff):** автоматический `Reconciler` срабатывает **только** для `CompensationFailed`/`CompensationUnknown` и **блокируется при наличии активного `CompensationConflict`** (чтобы не бороться с термальной защитой EC; для `CompensationConflict` требуется явное действие пользователя или `Resume`/снятие термальной тревоги EC).
  2. **`Resume` / `VerifyHardwareState`:** `probe_ec_live_snapshot(force = true)` подтверждает совпадение с `DesiredState` либо запускает `reconcile_power_state(true)` до `Committed` + readback → `Healthy`.
  3. **`Abort / ResetToSafeAuto` (или P0 `Emergency`/`ShuttingDown`):** безопасная триада (`restore_auto()` → `set_pwup(false, 0)` → `set_mode_enable(false)`) + синхронизация с safe-baseline → `Healthy` / `Stopped` (при зависшем `EcExecutor` в `D-state` → `Poisoned`).

### 2.2. Формальные контракты `ExecutionPorts`, `OpDeadline`, `(boot_id, BootInstant)` и Resume Reconciliation (`P0-05`, `B-3`, `B2`)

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

pub struct BootTimestamp {
    pub boot_id: [u8; 16], // Из /proc/sys/kernel/random/boot_id (Linux) / boot-epoch UUID (Windows)
    pub boot_ns: u64,      // CLOCK_BOOTTIME (поведение в S4 подтверждается тестом в Phase 0a-Clock!)
}

pub enum OpDeadline {
    Awake(AwakeDeadline),       // CLOCK_MONOTONIC (пауза в S3/S4)
    Boot(BootTimestamp),        // (boot_id, CLOCK_BOOTTIME) — иммунитет к NTP + детекция ребута (B-3)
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

- **Защита от перезагрузки через `boot_id` (`B-3`):** все персистентные записи `TxJournal` и временные leases на диске хранят пару `(boot_id, boot_ns)`. При загрузке после падения/перезагрузки несовпадение `boot_id` немедленно считает дедлайн истёкшим и запускает полную hardware-reconciliation (исключая «вечные» или «мгновенно умершие» leases). Поведение `CLOCK_BOOTTIME` в S4 (гибернация) проверяется отдельным тестом, а не принимается на веру.
- **Оси времени:** `Awake` — все EC/sysfs/NVML/HID/BLE записи, шаги `ProfileTxEngine`, D-Bus/RPC таймауты, awake-воркеры и дренаж `PrepareForSleep` (`4 s`); `Boot` — dead-man heartbeat, watchdog сенсоров, временные leases `LeaseManager` и `EcPowerDomain`; `Calendar` — исключительно настенные пользовательские расписания и логи.
- **Отмена при `PrepareForSleep(true)` и D-Bus маппинг:** `NotStarted` → `CancelledBeforeStart` (`ConfirmedNotApplied`); `InFlight` дренируются до `4 s` (не успевшие → `OutcomeUnknown`). На шине: 4 `zbus::fdo::Result<()>` мутатора возвращают `Err(fdo::Error::Failed("Suspending" | "Resuming"))`, 47 legacy `bool`-мутаторов — `Ok(false)`, `ExecuteActionJSON` — JSON `{"ok":false,"error":{"code":"SUSPENDING"|"RESUMING","retryable":true}}`, read-only геттеры — lock-free из `StateStore`.
- **`Resume Reconciliation` (`Suspended → Resuming → Running`):** удержать `Ownership == Fenced`, очистить предсонные `OpDeadline::Awake` и `NotStarted`, истечь просроченные `Boot`-leases, сбросить кэши NVML/энергии, выполнить P0 readback **каждого ресурса в `OutcomeUnknown`/`CompensationUnknown`** + `probe_ec_live_snapshot(force = true)`, атомарно опубликовать `StateStore::commit_transition`, перезахватить logind `sleep` inhibitor и только затем перевести `Ownership: Fenced → Claimed` и `Lifecycle: Resuming → Running`.

### 2.3. Отказобезопасность вне `uccd`: Kernel Dead-Man Switch (`kernel/uwcc-rs`, Phase 0a-Kernel, `A1`..`A6`, `B-1`, `B-2`)

- **Уже реализовано в `hardening/v1.0-ga` (`ed42019`):** в `kernel/uwcc-rs/src/acpi_shim.c` уже работают `ctx->fan_touched`/`ctx->fan_lock` (L777–782, `uwcc_dev_open` L784), `uwcc_fan_writers` (L143), `uwcc_dev_release()` (L804–825 → `uwcc_acpi_restore_fan_auto_if_idle()` L453–456, очистка `0x07C6 BIT(2)` + `0x0751 BIT(7|6)`), а также `uwcc_acpi_restore_fan_auto()` в `uwcc_pm_notify()` (`PM_SUSPEND_PREPARE` L1393–1399), `uwcc_reboot_notify()` (L1430–1437) и `UwccModule::drop()` (`uwcc_rs.rs:631`).
- **Дельта Phase 0a-Kernel поверх существующего кода:**
  1. **Раздельные `CLAIM` cookie и `HEARTBEAT(seq)`, неблокирующий `PM_SUSPEND_PREPARE` и точный бюджет `T_deadman` (`A05-01`, `A05-02`, `A05-03`, `C03`):**
     - **`CLAIM` и `HEARTBEAT` разделены (`A05-02`):** `CLAIM` выдаётся ядром в виде opaque cookie только после подтверждённого `VerifiedAuto` и `Retired` предыдущего владельца; `HEARTBEAT` валиден исключительно на активном file context с совпадением cookie и строго монотонного `seq` после полного подтверждённого цикла «датчик температуры → актуатор» (`tick_fans_once`).
     - **Неблокирующая публикация trip (`A05-01`):** таймер и публикация состояния `RestorePending → VerifiedAuto | UnknownLocked` отделены от потенциально блокирующего ACPICA, чтобы `PM_SUSPEND_PREPARE` **никогда не уходил в deadlock** на `cancel_delayed_work_sync` при зависшем AML-вызове.
     - **Обоснование `T_deadman` (`A05-02`):** вместо эвристики `t_thermal / 3` применяется строгое неравенство безопасности **`T_deadman + latency_to_safe + uncertainty < thermal_margin`**, проверяемое на HIL.
     - **Per-step статус handoff (`A05-03`):** `ucc-hardware --fan-auto`, teardown и kernel restore публикуют раздельные per-step исходы; `exit 0` допустим только при подтверждённом выполнении всего запрошенного контракта (`VerifiedAuto`).
  2. **UAPI, обратная совместимость и DKMS-диагностика (`A3`, `B-2`):**
     - Текущие `ioctl` `0x01..0x08` и флаги `BIT(0)..BIT(8)` (`uwcc.h:32–40, 117–145`) не меняются; **старый `uccd` на новом модуле ядра продолжает работать без поломок** (полная обратная совместимость UAPI).
     - В **Phase 0a-Kernel** добавляются **`UWCC_IOC_HEARTBEAT` (`0x09`)** (`{ __u64 seq; __u64 owner_generation; __u32 timeout_ms; __u32 flags; }` — включая флаг `UWCC_HB_CLAIM` для явного handshake смены владельца и сброса `DEADMAN_TRIPPED`) и бит **`UWCC_FLAG_HAS_DEADMAN` (`BIT(9)`)**.
     - **CAS UAPI (`UWCC_IOC_EC_CAS` `0x0A` + `UWCC_FLAG_HAS_CAS` `BIT(10)` поверх `uwcc_ec_cas_locked`) явно закреплён за Phase 3A** (с отдельным UAPI-дополнением к `ADR-16` и автоматическим fallback на сериализованный read-before-compensate при отсутствии `BIT(10)`).
     - **Fail-closed и диагностика при старом DKMS:** при отсутствии `UWCC_FLAG_HAS_DEADMAN` или `ENOTTY` (`acpi_shim.c:964`) `uccd` запрещает ручной режим вентиляторов (оставляя EC в `auto`), **явно выводит причину** в `ucc-cli status`, `GetDriverHealthJSON` и баннер `Overview` в `ucc-gui` («dead-man недоступен: требуется обновление `uwcc-rs` DKMS»), а в пакетах (`PKGBUILD`, `ucc.spec`, `debian/control`) задаётся версионное ограничение `uccd` ↔ `uwcc-dkms >= N`.
     - **Сгенерированный `validation_gen.rs` в DKMS:** коммитится в `kernel/uwcc-rs/src/` (т.к. DKMS на машине пользователя не запускает `ucc-spec-gen`), с CI-гейтом «регенерация даёт пустой `git diff`».
  3. **Блокировки `uwcc_ec_lock`, бесконечный отложенный ретрай и реальный последний рубеж (`A2`, `B-1`):**
     - `uwcc_dev_release()` не блокируется — при `!mutex_trylock(&uwcc_ec_lock)` немедленно планирует `delayed_work` (`delay = 0`) и завершается.
     - Воркер `delayed_work` использует только `mutex_trylock(&uwcc_ec_lock)` с backoff `100 ms → 250 ms → 500 ms → 1 s`, немедленно выставляет атомарный **`DEADMAN_TRIPPED`**, а далее **повторяет попытку возврата в `auto` раз в `1 s` бесконечно до успеха** с `pr_crit_ratelimited` (при этом `cancel_delayed_work_sync` вызывается **и в `PM_SUSPEND_PREPARE`, и в `uwcc_acpi_exit()` / `UwccModule::drop()`**).
     - **Честный предел гарантий:** при намертво зависшем `D-state` внутри ACPICA гарантия ядра — **`best-effort`**; **реальный последний рубеж для вентиляторов** — аппаратная термозащита самого EC, обеспечиваемая инвариантом `0x07C5 BIT(4)` (бит отключения термозащиты EC всегда принудительно сбрасывается в `validation.rs`, порог и срабатывание измеряются на HIL; `PROCHOT#`/`THERMTRIP#` — лишь защита кристалла CPU).
  4. **Гигиена `fd` (`A4`) и сценарий сна (`A6`):** `OpenOptions` в `uapi.rs:324`, `wmi_events.rs:294`, `ioctl.rs:257` явно дополняются `libc::O_CLOEXEC` + регрессионный тест `fcntl(F_GETFD) & FD_CLOEXEC != 0`; `Crash-Sweep` проверяет наследование `fd` через `fork`/`dup`/`SCM_RIGHTS` (heartbeat срабатывает независимо от `uwcc_fan_writers`). На `PM_SUSPEND_PREPARE` — `cancel_delayed_work_sync` + `uwcc_acpi_restore_fan_auto()`; на `PM_POST_SUSPEND` — сброс кэша без автоперевзвода таймера; сброс `DEADMAN_TRIPPED` (как после сна, так и после внесонного трипа) возможен **только через явный `CLAIM(new_owner_generation)` после полной сверки состояния `Resume Reconciliation` / `ResetToSafeAuto`**.
- **Windows (`ADR-06`, `C5`):** текущая реализация (`windows_wmi.rs:437, 1134`) заявляет `fan_control: true` и пишет регистры вентиляторов без watchdog — перевод на fail-closed является **явным осознанным удалением небезопасной функции до GA** (отражается в release notes и capability-флагах). Доступны 3 честных варианта (причём **вариант 2 — реалистичный дефолт**, т.к. EC сам не возвращается в `auto`): (1) HIL-подтверждённый таймаут автовозврата EC в `Trusted E6 Registry`; (2) **явный fail-closed отказ** (`set_fan_speed_percent() -> Err(PlatformError::Unsupported)`, `fan_control == false`) до подписанного KMDF-драйвера / Windows GA; (3) опциональный **ограниченный ручной режим с температурным нижним порогом (`floor(T)`)** (ограничение ущерба: мёртвый процесс не может оставить опасно низкий duty).

### 2.4. Причинность Multi-Rate Simulation и численный детерминизм (`P0-02`, `P1-02`, `B3`)

- EC возвращает `StepOutcome::QuantumExhausted + Vec<TimestampedActuatorEvent { boot_ns, change }>`; Physical Plant разбивает шаг по каждой метке; независимый `EcPowerDomain` работает в `S0ix`/`S3` по `BootClock`.
- **Численный детерминизм Mode A (`x86_64` / `aarch64`):**
  1. Профиль `[profile.sim-mode-a]` (`opt-level = 2`, `codegen-units = 1`, `lto = false`), явный запрет `-C target-cpu=native`, `+fma`, `fast-math`, плюс **`clippy::disallowed_types` запрещающий `std::collections::{HashMap, HashSet}` со случайным `RandomState`** в sim-крейтах (только `BTreeMap`/`BTreeSet` или детерминированный хешер).
  2. Трансцендентные функции (`exp`, `pow`, `ln`) — только через закреплённый pure-Rust крейт **`libm`**; Backward Euler (`abs_tol = 1e-9`, `rel_tol = 1e-9`, `max_iters = 32`) при нерасходимости или `NaN`/`Inf` возвращает **`Verdict::InfrastructureError { reason: SolverNonConvergence }`**; в `Model Coverage` фиксируется `numerical_fidelity.libm_vs_glibc_ulp`.
  3. **Кросс-архитектурный CI golden-test:** прогон одного и того же seed на `ubuntu-24.04` (`x86_64`) и `ubuntu-24.04-arm` (`aarch64`) с проверкой побитового совпадения `SHA-256` `WorldSnapshot`.

### 2.5. Единый канонический `WorldSnapshot` (`P0-04`)

8 обязательных секций (`hardware_state`, `controller_state`, `scheduler_state`, `execution_state`, `persistence_state`, `fault_state`, `session_state`, `oracle_state`), `SHA-256` (`sha2`). При `restore()` создаётся новый `SimRuntime`, где **`SimClock` восстанавливается точно из `scheduler_state`** для bit-exact Mode A; запрет отката назад относится только к реальным монотонным часам хоста.

### 2.6. Единый `HardwareSpec` → Codegen, `Trusted E6 Registry` и эпистемическая граница `IndependentSafetyContract` (`P0-03`, `B6`)

- `specs/hardware/<vendor>/<chassis>.toml` генерирует `validation_gen.rs` (коммитится для DKMS с CI zero-diff гейтом), `chassis_gen.rs`, Tier 1 и `docs/hardware/*_GEN.md`; `Trusted E6 Registry` (`specs/e6-registry.toml`) подписывается **Ed25519** с монотонным `registry_epoch` и `revocations.json`.
- **Эпистемическая граница (`B6`):** `UWCC_FAN_DUTY_MAX_RAW = 200`, `PWUP ≤ 7`, `0x0F60..0x0FA0` и RMW-маски получены из `firmware_disassembly` и живут в **`E0..E6` / `HardwareSpec`**. Изолированный крейт **`tools/ucc-safety-contract`** (`0` зависимостей от `ucc-hardware`/`uwcc-rs`/`HardwareSpec`) содержит только физические, HIL, boardview и публичные инварианты с обязательным полем **`source: SafetySource::{PhysicalLimit, HilMeasurement, BoardviewPinout, PublicSpec}`** (без `FirmwareDisassembly`) и непустым `citation`, проверяемым CI.

---

## 3. Верификация, Differential Runner, Двухконтурный Firmware/AML, Rollout и Threat Model

- **Трёхуровневый Verification-стек (в `tools/Cargo.toml`, `0` новых зависимостей в root `Cargo.lock`):**
  - *Уровень 1 (каждый PR):* **`proptest`** (`≥ 512` кейсов/свойство, парсеры `ucc-config`/`ucc-dbus`/`ucc-core`/`validation.rs` + stateful-последовательности `10..50` оп.; в CI **сохраняются и коммитятся `proptest-regressions`** в `tools/`, а `FileFailurePersistence::Off` включается только в read-only `PKGBUILD` `check()`) и **`stateright`** (содержательные критерии: **100% покрытие переходов FSM** + **каждый инвариант убивается ≥ 1 мутантом самой FSM**, плюс нижний порог `≥ 6`/`5` инвариантов, глубина `≥ 10`/`8`, `≥ 5 000`/`2 500` состояний и witness-достижимость).
  - *Уровень 2 (с `HardwareArbiter`):* точечный **`loom`** на примитивы синхронизации (bounded queues, `P0` preemption, `Ownership` fencing).
  - *Уровень 3 (nightly/weekly):* **`cargo-fuzz`** (5–10 мин) и **`cargo-mutants`** по правилу **baseline → ratchet** (`≥ 85%` только на safety-критичных модулях `validation.rs`, `ProfileTxEngine`, `ucc-config`).
- **`Version Differential Runner` (`v1.0 ↔ M16` в Mode B, `B4`):**
  - Поскольку `v1.0` многопоточный и недетерминированный, сравнение выполняется по **множествам исходов за `N` прогонов**: множество исходов `M16` обязано входить в `outcomes(v1.0) ∪ allowlist(DefectId, InvariantId)` (исключая плавающие красные CI).
  - 4-компонентная эквивалентность: (1) событийная квайесценция `T_quiesce` + `T_max` по классам `OffloadLane` (`Read`/`Misc` `100/500 ms`, `Lighting`/`Display`/`Charging` `150/1000 ms`, `Profile` `200/2000 ms`, `PowerGpu`/`Cooler` `250/5000 ms`); (2) один и тот же `IndependentSafetyContract` к обеим трассам (`Map<InvariantId, InvariantOutcome>`); (3) паритет путей ошибок (класс D-Bus-ошибки для 4 `Result<()>` методов, sentinel + 0 мутаций для legacy, коды Named Pipe); (4) LWW-дедупликация ровно 7 сигналов `com.uniwill.uccd` (`ProfileChanged`, `ModeReapplyPendingChanged`, `PowerStateChanged`, `PowerPolicyChanged`, `PowerDeviceStatusChanged`, `LightbarSettingsChanged`, `WaterCoolerStatusChanged`).
- **Двухконтурный Firmware/AML гейт (`B5`):** единый манифест **`UCC_LOCAL_FW_MANIFEST`** (TOML/JSON с `SHA-256` строго вне Git для `ec_rom`, `dsdt.aml`, `dsdt.dsl`, `ssdts`), локальное извлечение DSDT (`/sys/firmware/acpi/tables/DSDT` / `acpidump` + `iasl -d`), CI Leak-Guard в `.gitignore` + `docs-hygiene` (блокирует `.rom`/`.bin`/`.dsl`/`.aml`/`.dat`, блобы `> 64 KiB`, заголовки `DSDT`/`SSDT` и сигнатуры `DefinitionBlock`), и честное разделение: clean-room 8051 (`50–150` строк ассемблера / `≤ 1 KiB`) + ASL-стаб `INOU0000` в `tools/cleanroom-stubs/` проверяют обвязку `uwcc-rs` и `AE_AML_BUFFER_LIMIT` в Public CI; реальный вендорский AML и `N133MRO62` — исключительно в Local/HIL Gate.
- **Честная модель HIL, Canary-канал и политика отката GA (`B7`):**
  - *HIL Gate:* явно признаётся **процессно-независимым** (один мейнтейнер, bus factor = 1, один экземпляр `N133MRO62`), поэтому оформляется как воспроизводимый **автоматизированный стенд** с подписанным отчётом, а не ручной «чекбокс».
  - *Разделение Canary и отката GA (0 телеметрии, 0 новых виджетов Qt6):* Canary распространяется отдельным opt-in пререлизом (`-rc` / `-pre`), обратная связь через GitHub Issues (`AboutPage.cpp`/`AppLogging.cpp`, `ucc-cli status --json`, счётчики `OutcomeUnknown`/`Poisoned` в `uccd`). Промоушен в GA требует `≥ 7` дней на Canary + автоматизированный HIL-отчёт мейнтейнера без P0/`Poisoned`/`OutcomeUnknown`. **Политика отката плохого GA:** отзыв/yank пакета и GitHub Release в течение `≤ 24 ч`, публикация hotfix-тега или документированный путь даунгрейда (`settings.json` v1 полностью обратно совместим), предупреждение в release notes.
- **Матрица угроз (Threat Model стенда, драйвера и плагинов):**

| Актив | Граница доверия | Угроза | Контроль | Проверяющий тест |
| --- | --- | --- | --- | --- |
| UAPI `/dev/uwcc` (`EC_WRITE`, `HEARTBEAT`, `CAS`) | Userspace → ядро Linux | Подмена `seq`/`owner_generation`, DoS лока `uwcc_ec_lock`, запись в запретные зоны EC | `FMODE_WRITE` + `CAP_SYS_ADMIN`, `CLAIM(owner_generation)`, `validation_gen.rs`, `mutex_trylock` + `DEADMAN_TRIPPED` | `no_std` `validation.rs` + `proptest` + Phase 0a-Kernel `Crash-Sweep` |
| Сборка `uwcc-rs` DKMS на машине пользователя | Репозиторий/пакет → root-сборка ядра | Подмена генерируемого кода или рассинхронизация версий `uccd` ↔ `uwcc-rs` | Коммит `validation_gen.rs` (zero-diff CI), версионная связка в пакетах, fail-closed при отсутствии `UWCC_FLAG_HAS_DEADMAN` | CI zero-diff regen + тест `ENOTTY` fail-closed |
| `Trusted E6 Registry` (`specs/e6-registry.toml`) | Канал обновлений → `uccd` | Подмена реестра или откат на уязвимую запись (rollback attack) | Подпись **Ed25519** (`key_id`), монотонный `registry_epoch`, `revocations.json` | Контрактные тесты подписи и anti-rollback в `ucc-stand` |
| Конфиг `/etc/ucc/settings` (профили) | Диск/импорт → `uccd` | Опасная кривая вентиляторов (0% при 95 °C), `PumpVoltage::V12`, symlink/FIFO-атака | `O_NOFOLLOW | O_NONBLOCK`, `validation.rs`, `IndependentSafetyContract`, запрет `V12` | `config_hardening_regression.rs` + `proptest` парсеров |
| Дамп прошивки / DSDT (`ucc-fw-ingest`) | Недоверенный бинарник → хост-анализатор | RCE в Ghidra/`iasl`/ISA VM, утечка дампа в Git | Неотключаемая OS-песочница (`Bubblewrap`/seccomp, AppContainer) без сети + CI Leak-Guard | Layer 3 isolation test (0 утечек) + `docs-hygiene` leak-guard |
| Плагины M17 (`ucc-plugin-runner`) | Недоверенный плагин → D-Bus / Named Pipe | Обход Plugin API, эскалация привилегий | Скрытие сокетов D-Bus в namespace, SACL `S:(ML;;NW;;;ME)` на Named Pipe, подпись пакетов | M17 sandbox escape tests |
| Локальный непривилегированный процесс | User session → `uccd` | Неавторизованная мутация железа, DoS очередями | Polkit/SDDL + `OffloadLanes` backpressure + per-UID квоты `LeaseManager` | `a2_lifecycle_regressions.rs` + `stateright` `LeaseManager` |
| IPC-клиент стенда (`ucc-stand`) | Внешний клиент → стенд | Исчерпание памяти, обход путей на хосте (`P1-11`) | Лимит JSON `256 KiB` / глубина `≤ 16`, запрет путей внутри репо/вне песочницы | `cargo-fuzz` + unit-тесты `ucc-stand` IPC |

---

## 4. Единый канонический Roadmap (`Phase 0a/0b → Phase 6` до `v1.2.0 GA` + Directional `v1.3 → v2.0.0 GA`)

### Реестр ADR (`ADR-01`..`ADR-18`)

- **Существующие в `docs/rust/execution/decisions/` (`ed42019`):** `ADR-01-gui-toolkit.md` .. `ADR-06-windows-port-architecture.md` (6 файлов).
- **Обязательный гейт старта Phase 0a (создаются ДО слияния кода, `ADR-15` разбит на 2 сфокусированных файла):**
  - `ADR-15a-clock-boot-id-and-execution-ports.md` (блокирует PR в `traits.rs`: 3-осевой `Clock`, `(boot_id, BootInstant)`, `OpDeadline`, `ExecutionPorts`, `PrepareForSleep` + `Resume Reconciliation`).
  - `ADR-15b-sim-runtime-numerics-and-world-snapshot.md` (блокирует PR в `tools/Cargo.toml`: `SimRuntime`, `[profile.sim-mode-a]`, `libm`, `clippy::disallowed_types`, `WorldSnapshot`, `x86_64`/`aarch64` golden-test).
  - `ADR-16-kernel-deadman-switch-and-os-isolation.md` (блокирует PR в `acpi_shim.c`/`uwcc_rs.rs`: дельта Dead-Man, `CLAIM(owner_generation)`, `seq`-heartbeat `0x09`, `BIT(9)`, `mutex_trylock` + 1 s retry, `PM_SUSPEND_PREPARE`, `O_CLOEXEC`, Windows fail-closed, 5 уровней изоляции; `UWCC_IOC_EC_CAS` `0x0A`/`BIT(10)` оформляется отдельным дополнением в Phase 3A).
- **Материализуются на старте M16.0:** `ADR-07`..`ADR-13`, `ADR-14`, `ADR-17`, `ADR-18`.

### Карта соответствия `M16.0..M16.6 ↔ Phase 0a..Phase 6`

| Этап `M16_ARCHITECTURE_PLAN_V1_1.md` | Фаза Master Plan v4.3 | Связь |
| --- | --- | --- |
| `M16.0` (ADR-07..13, guardrails, `xtask arch-check`, `baseline-check`) | **Phase 0a-Clock + Phase 1** | Пререквизиты `P1`, `P4` и каркас `tools/Cargo.toml` |
| `M16.1` (`Kernel Dead-Man Switch`, `StateStore`, базовые контракты) | **Phase 0a-Kernel + Phase 1** | Dead-Man Switch идёт первым независимым треком |
| `M16.2`–`M16.3` (`HardwareArbiter<E>`, 6 исполнителей, `LeaseManager`, `ProfileTxEngine`) | **Phase 1 + Phase 2 + Phase 3A** | `ExecutionPorts` + `stateright` в Phase 1; полная интеграция в Phase 3A |
| `M16.4`–`M16.5` (контроллеры доменов, `UccdFacade`, 4 аддитивных D-Bus метода) | **Phase 3A** | Полная замена `LiveUccdBackend` |
| `M16.6` (hardening, `Crash-Sweep`, `Version Differential Runner`, HIL Gate) | **Phase 3A/3B/3C + Phase 5 + Phase 6** | Сквозная верификация и приёмка `v1.2.0 GA` |

### Каноническая таблица фаз и релизов (общий ориентир до `v1.2.0 GA`: `~16–22 недели`)

| Фаза | Релиз | Содержание и ориентир по срокам | Независимый Kill-критерий выхода |
| --- | --- | --- | --- |
| **Phase 0a-Kernel** *(независимая ветка)* | `v1.1.0-pre.1` | **Kernel Dead-Man Switch (`1–1.5 нед.`):** (1) `ADR-16`; (2) `UWCC_IOC_HEARTBEAT` (`0x09`, `seq` + `CLAIM(owner_generation)`) + `UWCC_FLAG_HAS_DEADMAN` (`BIT(9)`) + fail-closed/диагностика при старом DKMS + обратная совместимость со старым `uccd`; (3) `delayed_work` (`mutex_trylock`, 1 s retry, `cancel_delayed_work_sync` в PM и `drop/exit`); (4) `O_CLOEXEC` + тест `F_GETFD` + тест унаследованного `fd` + HIL-обоснование `T_deadman`. | `ADR-16` в репо; `SIGKILL` возвращает EC в `auto` (`< 1 s`); тест живого потомка с `fd` срабатывает за `T_deadman + 1 s`; 0 дедлоков при контеншне `uwcc_ec_lock`; `no_std` и workspace тесты зелёные. |
| **Phase 0a-Clock** *(параллельная ветка)* | `v1.1.0-pre.1` | **Clock Tier-1 + `tools/Cargo.toml` + Baseline (`1.5–2 нед.`):** (1) `ADR-15a`/`ADR-15b`; (2) рефактор `Clock` (`Awake`/`BootTimestamp(boot_id)`/`Calendar`, тест `CLOCK_BOOTTIME` в S4) и миграция **Tier-1** (`uccd`, `ucc-hardware`, `ucc-dbus`, `ucc-lighting` — 89 точек + 7 `Mock*`); (3) `xtask arch-check` (`CLOCK_HYGIENE`) + `xtask baseline-check` (`P4`, `9164703`) + `specs/perf-baseline-v1.0.json`; (4) `tools/Cargo.toml` (`proptest` ≥ 512 кейсов с `proptest-regressions` + `stateright` 100% переходов/мутантов FSM) + минимальный `ExecutionPorts` + 1 `Controller` M16 в Mode A. | `ADR-15a`/`15b` в репо; `xtask arch-check` = **0** неразрешённых `Instant::now` в Tier-1; `xtask baseline-check` и `perf-baseline` зафиксированы; 0 sim-крейтов в root `Cargo.lock`; `stateright` и `proptest` зелёные; 1 `Controller` bit-exact в Mode A. |
| **Phase 0b** | `v1.1.0-pre.2` | **Feasibility Spike (`F01..F20`):** (1) прототип `IT5571` (clean-room 8051 + `UCC_LOCAL_FW_MANIFEST`); (2) `Inou0000AcpiBridge` + ASL-стаб; (3) проверка Linux/Windows isolation, раздельных MSRV (`1.89` / Slint `1.95` / Wasmtime `1.97`) и скоупа `async-io` (`uccd` only, `A02-02`). | Письменный отчёт по `F01..F20`; при `No-Go` меняется реализация, но обязательный гейт релиза остаётся **`BLOCKED`** (§5.1.1, `A01-01`). |
| **Phase 1** | `v1.1.0` | **Simulation Foundation (`2–3 нед.`):** полные `ExecutionPorts`, `SimRuntime` (`[profile.sim-mode-a]`, `libm`, `x86_64`/`aarch64` golden-test), `WorldSnapshot`, `FaultEngine`, корпус `bug-reintroduction` (≥ 15 дефектов `v1.0`). | Стенд ловит `100%` включённых багов; кросс-арх `SHA-256` `WorldSnapshot` совпадает. |
| **Phase 2** | `v1.1.3` | **SSOT & Behavioral Digital Twin (`2–3 нед.`):** `HardwareSpec` → `ucc-spec-gen` (+ zero-diff `validation_gen.rs`), `tools/ucc-safety-contract` (обязательное поле `source`), `Inou0000AcpiBridge`, Tier 0/1 EC, `Adversarial Plant Envelope`, 4-сторонний Oracle + 5-исходный `Verdict`. | CI блокирует расхождение `validation.rs` с `IndependentSafetyContract` и пустые `source`; ≥ 1 подтверждённый баг. |
| **Phase 3A** *(параллельно с 3B/3C)* | `v1.1.6` | **Full-Stack M16 Core (`3–4 нед.`):** интеграция M16 (`HardwareArbiter<E>` с 6 исполнителями, `StateStore`, `ProfileTxEngine`, Tier-2 `Clock` в `session-agent`/`desktop`, `UWCC_IOC_EC_CAS` `0x0A`/`BIT(10)` + fallback), `TxJournal` `SIGKILL` Crash-Sweep, точечный `loom`. | Crash-Sweep зелёный на 100% точек обрыва; `loom` 0 гонок; 0 регрессий на 1 196+ тестах. |
| **Phase 3B** *(параллельно)* | `v1.1.6` | **Linux OS Isolation (`2–3 нед.`):** Layer 2 `Isolated ABI` (`udev`), Layer 3 KVM + Layer 4 `Driver-in-VM` (двухконтурный `INOU0000` AML), реальный Polkit, переносимые Qt6/CLI E2E. | 0 утечек на хост; `Driver-in-VM` (или HIL при No-Go) подтверждает dead-man. |
| **Phase 3C** *(параллельно)* | `v1.1.6` | **Windows Isolation & Fail-Closed (`2 нед.`):** Windows VM + AppContainer/JobObject, SDDL, Windows fail-closed DoD (`C5`). | 0 утечек; контрактные тесты `windows_wmi_backend.rs` зелёные. |
| **Phase 4** | `v1.1.9` | **Firmware Intelligence & Tier 2 (`3–4 нед.`):** `ucc-fw-ingest`/`analyze`/`verify` (песочница, `cargo-fuzz`, CI leak-guard), `E0..E6` + подписанный `Trusted E6 Registry`, двухконтурный `Tier 2 IT5571`. | Пайплайн воспроизводит аудит `N133` vs `N118`; Public CI зелёный на clean-room образе, Local/HIL — на `UCC_LOCAL_FW_MANIFEST`. |
| **Phase 5** | `v1.2.0-rc` | **Complete Stand (`2–3 нед.`):** Input Data Plane (8000 Hz), 3 вида Replay + opt-in Black-Box, `Version Differential Runner` (`outcomes(M16) ⊆ outcomes(v1.0) ∪ allowlist`), `Ratatui` TUI (+ Slint при Go), `Model Coverage`. | `Version Differential Runner` подтверждает 0 регрессий; Input Data Plane стабилен на 8000 Hz. |
| **Phase 6** | **`v1.2.0 GA`** | **Simulation Stand GA + M16 GA (`2 нед.`, Locked Baseline):** автоматизированный HIL Gate, сравнение с `perf-baseline-v1.0.json`, security review, `cargo-vet` + подпись релизов, обратимые миграции `v1.0 ↔ v1.2`, закрытие §5.1 и гейтов `FINAL_ROADMAP.md`. | **100% Locked DoD `v1.2.0 GA`** (§5.1 + `REQUIREMENTS_TRACEABILITY.toml`); 0 `BLOCKED` гейтов и 0 открытых P0/P1. |
| **Post-1.2 *(Locked Scope)*** | `v1.3 → v1.5` | M17 `ucc-extension-host` (изолированный процесс Wasmtime `51` с MSRV `1.97`, 4 рантайма, SDK) + Slint GUI Alpha/Beta (`ADR-14`, MSRV `1.95`); M18 Device Broker, 8000 Hz, бинды; M19 Automation Engine + Windows GA (SCM/MSI). | Верификация на стенде `v1.2.0` + HIL Gate + гейты `G-PLUGINS`, `G-INPUT-8KHZ`, `G-AUTOMATION`, `G-WINDOWS-GA`. |
| **Final *(Locked Scope)*** | **`v2.0.0 GA`** | Полный переход на **Rust/Slint GUI с удалением Qt6**, Windows GA, плагины/SDK, периферия, бинды, автоматизация, мульти-вендорное железо. | **100% Locked DoD `v2.0.0 GA`** (§5.2 + `REQUIREMENTS_TRACEABILITY.toml`); 0 `BLOCKED` гейтов. |

---

## 5. Раздельный Definition of Done и статус фиксации

- **Единый Locked Scope (`A01-01`):** оба рубежа — **`§5.1` (`UCC v1.2.0 GA`, 39 пунктов)** и **`§5.2` (`UCC v2.0.0 GA`, 10 направлений)** — привязаны к **74 обязательным требованиям** в [`REQUIREMENTS_TRACEABILITY.toml`](./REQUIREMENTS_TRACEABILITY.toml), контрактам [`ARCHITECTURE_CONTRACTS.md`](./ARCHITECTURE_CONTRACTS.md) (`C01–C13`) и гейтам [`FINAL_ROADMAP.md`](./FINAL_ROADMAP.md).

### 5.1. `UCC v1.2.0 GA` — Simulation Stand & M16 DoD (39 пунктов, Locked Baseline)

1. **Ядро M16 и `ExecutionPorts` (6):** (1) единые `Controller` FSM (`WriteState` с `Superseded`/`CompensationUnknown`/`CompensationFailed`/`CompensationConflict`, LIFO CAS-откат и 3 пути выхода из `Degraded`); (2) формальные `ExecutionPorts` (`OpDeadline::{Awake, Boot(boot_id), Calendar}`, `PrepareForSleep` + `Resume Reconciliation`, reauthorization, fencing, `LateCompletion`); (3) детерминированный `Clock` (`xtask arch-check` = 0 `Instant::now` вне `RealClock`); (4) обобщённый `HardwareArbiter<E>` (6 доменных исполнителей, 5 приоритетов `P0–P4`); (5) единый `SimRuntime` + канонический `WorldSnapshot` (`SHA-256`, точное восстановление `SimClock` в Mode A); (6) `0` sim-зависимостей в production `Cargo.lock`.
2. **Отказобезопасность вне процесса (5):** (1) `kernel/uwcc-rs` Dead-Man Switch (`UWCC_IOC_HEARTBEAT` `0x09` от `FanSafetyController` с `seq` + `CLAIM(owner_generation)`, `UWCC_FLAG_HAS_DEADMAN` `BIT(9)`, fail-closed/диагностика при старом DKMS, `mutex_trylock` + 1 s retry, `PM_SUSPEND_PREPARE`/`drop`, `O_CLOEXEC` + тест унаследованного `fd`, HIL-обоснование `T_deadman`); (2) **Windows fail-closed гейт ручного управления вентиляторами (`C5`)** (`windows_wmi.rs`: либо HIL-подтверждённый таймаут автовозврата EC, либо fail-closed `Err(PlatformError::Unsupported)` + `fan_control == false`, либо температурный `floor(T)`, подтверждённый контрактным тестом); (3) `TxJournal` `SIGKILL` Crash-Sweep; (4) `stateright` (100% покрытие переходов FSM + мутация каждого инварианта); (5) обратимая миграция `settings.json` (`v1.0 ↔ v1.2`).
3. **SSOT и Firmware Intelligence (7):** (1) `HardwareSpec` → `ucc-spec-gen` (+ CI zero-diff `validation_gen.rs`); (2) `Inou0000AcpiBridge`; (3) `Ingest`/`Analyze`/`Verify` (песочница, `cargo-fuzz`, CI leak-guard); (4) `E0..E6` Evidence Graph + неизвестное железо = read-only; (5) подписанный `Trusted E6 Registry` (Ed25519, `registry_epoch`, `revocations.json`); (6) fail-closed при `UnsupportedInstruction`/`UnknownCfgEdge` и неизвестных critical-полях; (7) двухконтурный `Tier 2 IT5571` (`Public CI` clean-room 8051 образ + `Local/HIL` `UCC_LOCAL_FW_MANIFEST`).
4. **Физика, Оракул и Корпус багов (6):** (1) Adversarial Plant Envelope + multi-rate causality + детерминированный `libm` (`[profile.sim-mode-a]`, `clippy::disallowed_types`, `SolverNonConvergence`, кросс-арх `x86_64`/`aarch64` golden-test); (2) опциональный `ucc-stand calibrate`; (3) 4-сторонний Safety Oracle с эпистемически независимым `tools/ucc-safety-contract` (обязательное поле `source` без `FirmwareDisassembly`); (4) сохранение по каждому инварианту + 5-исходный `Verdict`; (5) корпус `bug-reintroduction` (`100%` поимки); (6) 3-уровневый verification-стек в `tools/Cargo.toml` (`proptest` с `proptest-regressions`, `stateright`, точечный `loom`, nightly `cargo-fuzz` + `cargo-mutants` baseline/ratchet `≥ 85%` на safety-модулях).
5. **Изоляция ОС и Поле (8):** (1) 5 уровней OS-виртуализации (`Driver-in-VM` с двухконтурным `INOU0000` AML); (2) неотключаемая OS-песочница (0 fallback на хост); (3) 0 фейковых `readlink` / 0 `AllowAllAuthorizer`; (4) точные `S0`/`S0ix`/`S3`/`S4`/`S5`/`G3`; (5) автоматизированный `HIL Runner` + HIL Gate с подписанным отчётом; (6) opt-in Black-Box (`≤ 256 KiB`, `SimTrace`, `TraceGap`); (7) `cargo-vet` + подпись релизов + `P1-11` IPC-лимиты; (8) Canary-канал (`-rc` ≥ 7 дней + HIL) и документированная политика отката/yank GA.
6. **Инструменты и Релиз `v1.2.0` (7):** (1) 3 вида Replay; (2) `Version Differential Runner` (`outcomes(M16) ⊆ outcomes(v1.0) ∪ allowlist`); (3) Input Data Plane (8000 Hz); (4) `Ratatui` TUI (+ Slint при Go) + `Model Coverage` (включая `libm_vs_glibc_ulp`); (5) ровно 2 версионируемые схемы (`HardwareSpec` + `SimTrace`); (6) kill-критерий каждой фазы; (7) `ucc-stand bench` vs `perf-baseline-v1.0.json`, `xtask baseline-check` (`9164703`), `scripts/check_arch_docs.py` и единый реестр `ADR-01..18`.

#### 5.1.1. Политика гейтов `BLOCKED` (запрет усечения обязательных требований, `A01-01`)

По результатам архитектурного аудита (`A01-01`) прежняя матрица усечения `Phase 0b No-Go` **удалена**:

- Исход `No-Go` по эксперименту или технологии (`IT5571`, `Driver-in-VM Layer 4`, `Slint GUI`) позволяет сменить **техническую реализацию или стек**, но **никогда не удаляет и не понижает обязательные требования** из `v1.2.0 GA` и `v2.0.0 GA`.
- Любая отсутствующая, неубедительная или неподдержанная доказательная ячейка в [`FEASIBILITY_AND_PROOF_MATRIX.md`](./FEASIBILITY_AND_PROOF_MATRIX.md) (`F01..F20`) или гейте [`FINAL_ROADMAP.md`](./FINAL_ROADMAP.md) (`G-PROCESS..G-RELEASE`) переводит целевой релиз в статус **`BLOCKED`** до предоставления воспроизводимого доказательства (значения `N/A` и тихое исключение требований запрещены и блокируются валидатором `K-1`).

### 5.2. `UCC v2.0.0 GA` — Locked Target DoD (10 направлений; трассируется через `REQUIREMENTS_TRACEABILITY.toml`)

> **Статус секции:** **Locked Target Scope (`A01-01`)** — все требования зафиксированы в [`REQUIREMENTS_TRACEABILITY.toml`](./REQUIREMENTS_TRACEABILITY.toml) и привязаны к гейтам [`FINAL_ROADMAP.md`](./FINAL_ROADMAP.md).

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
| **Производительность** | Подтверждённые в CI и на HIL бюджеты CPU, PSS/RSS, 0 Hz idle wakeups и задержек vs `perf-baseline-v1.0.json`. |
| **Релиз** | Воспроизводимые подписанные артефакты (`cargo-vet`, Ed25519/Sigstore) и обратимая миграция с `v1.0`/`v1.2`. |
