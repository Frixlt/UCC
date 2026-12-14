# ADR-15a: Трёхосевой `Clock`, `(boot_id, BootInstant)`, `ExecutionPorts`, `WriteState` и `Resume Reconciliation`

- **Статус:** Принято (Accepted) — обязательный гейт старта `Phase 0a-Clock` (`v1.1.0-pre.1`), блокирует PR в `crates/ucc-hardware/src/traits.rs`.
- **Дата:** 2026-12-03
- **Ветка / Baseline:** `release/v1.1.0` (`61c550f`)
- **Нормативные контракты:** [`C01`](../../../architecture/ARCHITECTURE_CONTRACTS.md#c01--владение-и-fencing), [`C02`](../../../architecture/ARCHITECTURE_CONTRACTS.md#c02--жизненный-цикл-приоритеты-liveness), [`C04`](../../../architecture/ARCHITECTURE_CONTRACTS.md#c04--ревизии-эффекты-исходы), [`C05`](../../../architecture/ARCHITECTURE_CONTRACTS.md#c05--persistence-и-совместимость), [`C06`](../../../architecture/ARCHITECTURE_CONTRACTS.md#c06--авторизация-и-ipc), [`C08`](../../../architecture/ARCHITECTURE_CONTRACTS.md#c08--scheduler-время-и-причинность)
- **Связанные гейты:** `G-PROCESS`, `G-FENCE`, `G-JOURNAL` ([`FINAL_ROADMAP.md`](../../../architecture/FINAL_ROADMAP.md))
- **Связи с ADR:** уточняет [`ADR-02`](./ADR-02-concurrency-actors.md) и [`ADR-05`](./ADR-05-uwcc-platform-backend.md); парный документ — [`ADR-15b`](./ADR-15b-sim-runtime-numerics-and-world-snapshot.md).

## Контекст

1. В базовом срезе `v1.0` (`crates/ucc-hardware/src/traits.rs:775–795`) трейт `Clock` возвращает непрозрачный `std::time::Instant`, который:
   - не сериализуется в `TxJournal` и `WorldSnapshot` (блокирует воспроизводимый Mode A и восстановление после рестарта);
   - не различает монотонное время бодрствования (`CLOCK_MONOTONIC`, пауза в S3/S4), время с учётом сна (`CLOCK_BOOTTIME`) и настенное время (`CLOCK_REALTIME`);
   - не защищает персистентные leases и журналы на диске от перезагрузки хоста (после ребута счётчик `CLOCK_BOOTTIME` обнуляется, что без `boot_id` создаёт «вечные» или «мгновенно истёкшие» leases).
2. По всему workspace (`crates/`) насчитывается **277** вхождений `Instant::now`: **123** state-влияющих (122 вне `RealClock` + 1 внутри `RealClock`), **7** log-only и **147** test-only. Прямые вызовы `Instant::now()` в контроллерах, бэкенде и оркестраторе разрушают детерминизм и делают невозможной проверку `Mode A` на тех же production reducers.
3. В `v1.0` мутации железа не имеют единого типизированного контракта возврата (`CommandPort`), а откат профилей и зарядки (`profile_rollback.rs`, `charging.rs`) опирается на булевы флаги `TxUndo.wrote_*` / `ChargingRollback.wrote_*`. При таймауте, потере ответа или `AlreadyInFlight` после отправки команды булевы флаги допускают ложный исход `RolledBack`, хотя аппаратный исход неизвестен (`OutcomeUnknown`).
4. При переходе системы в сон (`PrepareForSleep(true)`) и выходе из сна (`Suspended → Resuming → Running`) требуется строгая дисциплина отмены, дренажа, сохранения `Ownership == Fenced` и сверки состояния железа до открытия обычного admission.

## Решение

### 1. Трёхосевой детерминированный `Clock` и `BootTimestamp`

Трейт `ucc_hardware::traits::Clock` переводится с `std::time::Instant` на три явно типизированные и сериализуемые оси времени (`C08`):

```rust
/// Монотонное время текущей активной сессии без учёта сна (CLOCK_MONOTONIC, нс).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AwakeInstant(pub u64);

/// Монотонное время с учётом suspend (CLOCK_BOOTTIME, нс) в пределах одной загрузки.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct BootInstant(pub u64);

/// Персистентная метка Boot-оси с привязкой к конкретной загрузке ОС.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BootTimestamp {
    /// Linux: `/proc/sys/kernel/random/boot_id`; Windows: boot-epoch UUID.
    pub boot_id: [u8; 16],
    /// Монотонные наносекунды по `CLOCK_BOOTTIME`.
    pub boot_ns: u64,
}

/// Настенное время UTC (CLOCK_REALTIME, нс от Unix epoch) — только расписания и аудит.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CalendarTimestamp(pub i64);
```

- Сравнение наблюдений и дедлайнов допускается **только** в рамках одной оси времени (`C05`, `C08`); преобразование между осями требует явного timestamp mapping.
- **Защита от перезагрузки через `boot_id`:** все персистентные записи `TxJournal` и временные leases на диске хранят `BootTimestamp { boot_id, boot_ns }`. При загрузке после сбоя или ребута несовпадение `boot_id` немедленно признаёт дедлайн истёкшим и запускает полную аппаратную сверку (hardware reconciliation).
- **Проверка S4 (гибернация):** поведение `CLOCK_BOOTTIME` при переходе через S4 на целевом ядре не принимается на веру и подтверждается отдельным тестом в `Phase 0a-Clock`.

### 2. Типизированные дедлайны `OpDeadline`

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpDeadline {
    Awake(AwakeInstant),
    Boot(BootTimestamp),
    Calendar(CalendarTimestamp),
}
```

Политика назначения осей:
- **`OpDeadline::Awake`:** все аппаратные записи (EC, sysfs, NVML, HID, BLE), шаги `ProfileTxEngine`, D-Bus/RPC таймауты, awake-воркеры и окно дренажа `PrepareForSleep` (`4 s`).
- **`OpDeadline::Boot`:** dead-man heartbeat (`C03`), watchdog сенсоров, временные leases `LeaseManager` и независимый `EcPowerDomain`.
- **`OpDeadline::Calendar`:** исключительно пользовательские настенные расписания и временные метки аудита/логов.

### 3. Формальный порт исполнения `ExecutionPorts`

Вводится узкий шов исполнения `ExecutionPorts`, позволяющий запускать одни и те же чистые `Controller` FSM как поверх реальной ОС, так и поверх `SimRuntime` (`ADR-15b`) без единого service locator (`C01`, `C06`).

`CommandPort::dispatch` **никогда не возвращает `()`**:

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchReject {
    Backpressure { lane: OffloadLane, limit: usize },
    StaleGeneration { expected: u64, actual: u64 },
    Unauthorized,
    Suspending,
    Resuming,
    RuntimeShuttingDown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

- Параметр `E: ExecutorBackend` в `HardwareArbiter<E>` переключает реальный OS-исполнитель и `SimRuntime`.
- Сериализация очередей строится по **`PhysicalConflictSet`** (`C01`), а не только по логическим доменам (`Ec`/`Gpu`/`Hid`), поскольку GPU power ioctl и Lightbar EC hooks делят общий `uwcc_ec_lock`.
- Арбитр поддерживает **5 уровней приоритета (`P0–P4`)** (`C02`) и отделяет закрытие admission от доказуемого **`Started(g) → Retired`** перед выдачей нового `owner_generation` (`C01`).
- Отмена (`cancel`) сохраняет in-flight reservation до подтверждённого `Retired` (`C06`).

### 4. Замкнутый `WriteState` (11 состояний), `CasOutcome` и LIFO/DAG-компенсация

Булевы флаги `TxUndo.wrote_*` и `ChargingRollback.wrote_*` запрещаются (`C04`). Каждая запись журнала транзакции (`JournalEntry`) несёт явный автомат из **11 состояний**:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteState {
    NotStarted,           // В плане TxJournal, в CommandPort ещё не отправлена
    Dispatched,           // Принята CommandPort::dispatch (выдан OpReceipt), исход неизвестен
    ConfirmedApplied,     // Запись успешна и подтверждена аппаратным readback
    ConfirmedNotApplied,  // Отказ / Unsupported / отмена ДО аппаратной мутации (0 записей)
    OutcomeUnknown,       // Timeout / потеря ответа / AlreadyInFlight / сбой readback
    Superseded,           // Вытеснена более новой транзакцией (StaleRev) — компенсация не запускается
    CompensationPending,  // Запущена условная компенсация после retire (см. C04)
    Compensated,          // Компенсация подтверждена readback (или live == baseline_value)
    CompensationUnknown,  // Timeout / потеря ответа / shutdown_wait_expired при самой компенсации
    CompensationFailed,   // Технический сбой записи/readback при компенсации (retryable)
    CompensationConflict, // Внешний/термальный override EC (live != target && != baseline; НЕ retryable)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CasOutcome {
    Swapped,                              // live == target_value → атомарно заменено на baseline_value
    AlreadyBaseline,                      // live == baseline_value (запись не требуется)
    Conflict { observed: ResourceValue }, // live != target_value && live != baseline_value
    StaleRev { actual_rev: u64 },         // Вытеснено более новой транзакцией (expected_resource_rev устарел)
    Failed(HardwareError),
}
```

- **Замкнутые переходы `WriteState`:**
  - `NotStarted → Dispatched | ConfirmedNotApplied | Superseded`
  - `Dispatched → ConfirmedApplied | ConfirmedNotApplied | OutcomeUnknown`
  - `{ConfirmedApplied, OutcomeUnknown} → CompensationPending` (при совпадении `expected_resource_rev`) или `→ Superseded` (при `StaleRev`)
  - `CompensationPending → Compensated | CompensationUnknown | CompensationFailed | CompensationConflict`
- **Условие исхода `RolledBack`:** допустим **только** если каждая запись из `{ConfirmedApplied, OutcomeUnknown}` перешла в `Compensated`. Иначе транзакция завершается `PartiallyApplied | Unknown` и переводит контроллер в `Degraded { mode_reapply_pending: true }`.
- **Порядок и инварианты компенсации:** компенсация планируется по DAG ресурсных зависимостей (при равных условиях — обратный порядок **LIFO**) с обязательными доменными инвариантами безопасности:
  1. возврат вентиляторов в `auto` до снятия `PWUP` (подтверждается HIL на плате);
  2. восстановление ODM до восстановления TDP-каналов;
  3. соблюдение инварианта `charging` `start < end`.
- Сбой (`CompensationFailed` или `CompensationConflict`) на шаге `k` **не прерывает** компенсацию независимых шагов `k-1..0`. Успешная компенсация инкрементирует `resource_rev` с тегом `WriteOrigin::Compensation(tx_id)` для исключения циклов «применить ↔ откатить».
- **Ограничение атомарности (`C04`):** compare-write против firmware разрешён **только** при наличии подтверждённого аппаратного/драйверного примитива (например, `UWCC_IOC_EC_CAS` в Phase 3A). Универсальный fallback на сериализованный read-before-compensate для firmware-shared ресурсов запрещён; при подозрении на внешнюю мутацию ресурс переходит в `CompensationConflict` / безопасную политику.
- **Персистентность (`C05`):** коммит журнала различает `PersistOutcome::{NotApplied, AppliedDurable, AppliedDurabilityUnknown}`; ошибка `fsync` родительского каталога никогда не возвращает `AppliedDurable`.
- **3 пути выхода из `Degraded { mode_reapply_pending: true }`:**
  1. `Reconcile` (периодический `Reconciler` с backoff — только для `CompensationFailed`/`CompensationUnknown`; при `CompensationConflict` авторетрай заблокирован во избежание борьбы с термальной защитой EC);
  2. `Resume` / `VerifyHardwareState` (`probe_ec_live_snapshot(force = true)` → `reconcile_power_state(true)` → `Healthy`);
  3. `Abort / ResetToSafeAuto` (P0 безопасная триада `restore_auto()` → `set_pwup(false, 0)` → `set_mode_enable(false)` → `Healthy` / `Stopped`, либо `Poisoned` при зависшем `EcExecutor`).

### 5. `PrepareForSleep` и `Resume Reconciliation`

- **При `PrepareForSleep(true)` (`Running → Suspending`):**
  - Admission для обычных мутаций немедленно закрывается (`Ownership: Claimed → Revoking`).
  - Записи в `NotStarted` переводятся в `CancelledBeforeStart` (`ConfirmedNotApplied`).
  - Активные `InFlight` операции дренируются до `4 s` по оси `Awake`; не успевшие завершить дренаж маркируются как `OutcomeUnknown` (без ложного `ConfirmedNotApplied`).
  - **Маппинг отказов на D-Bus/IPC:**
    - 4 метода с `zbus::fdo::Result<()>` возвращают `Err(fdo::Error::Failed("Suspending" | "Resuming"))`;
    - 47 legacy `bool`-мутаторов возвращают `Ok(false)` (0 аппаратных мутаций);
    - `ExecuteActionJSON` возвращает `{"ok":false,"error":{"code":"SUSPENDING"|"RESUMING","retryable":true}}`;
    - read-only геттеры продолжают обслуживаться lock-free из `StateStore`.
- **При пробуждении (`Suspended → Resuming → Running`, `Resume Reconciliation`):**
  1. Удержать `Ownership == Fenced` (обычный admission закрыт, прежний `ManualArmed` не переносится, `C02`).
  2. Очистить предсонные `OpDeadline::Awake` и незапущенные `NotStarted`.
  3. Истечь просроченные `OpDeadline::Boot` leases (с проверкой `boot_id`).
  4. Сбросить кэши NVML и энергии.
  5. Выполнить P0 readback **каждого ресурса в `OutcomeUnknown` / `CompensationUnknown`** и `probe_ec_live_snapshot(force = true)`.
  6. Атомарно опубликовать обновлённый снимок через `StateStore::commit_transition`.
  7. Перезахватить logind `sleep` inhibitor.
  8. Перевести `Ownership: Fenced → Claimed` и `Lifecycle: Resuming → Running`.

### 6. Поэтапная миграция `Instant::now` и гейт `xtask arch-check` (`CLOCK_HYGIENE`)

| Этап | Фаза | Крейты | Объём |
| :--- | :--- | :--- | :--- |
| **Tier-1** | `Phase 0a-Clock` (`v1.1.0-pre.1`) | `uccd`, `ucc-hardware`, `ucc-dbus`, `ucc-lighting` | **89** state-влияющих точек + **7** `Mock*` |
| **Tier-2** | `Phase 3A` (`v1.1.6`) | `ucc-session-agent` (28) + `ucc-desktop` (5) | **33** точки |

- Команда **`xtask arch-check`** включает правило **`CLOCK_HYGIENE`**: **0** прямых вызовов `Instant::now` вне реализации `RealClock` в `ucc-core`, `ucc-hardware`, `crates/uccd/src/backend/**`, `crates/uccd/src/orchestrator.rs`, `ucc-dbus`, `ucc-lighting` (и автоматически распространяется на `ucc-contracts` и `ucc-daemon-core` после их создания в `M16.0`).
- Вызовы `Instant::now` в unit/integration тестах (`#[cfg(test)]`) допускаются только там, где тест не проверяет детерминизм `Clock`, но новые тесты контроллеров обязаны использовать контролируемый `Clock`.

## Последствия

- Production reducers и контроллеры M16 становятся полностью отвязанными от системных часов ОС и пригодными для побитово-воспроизводимого прогона в `SimRuntime` (`ADR-15b`).
- Персистентный журнал `TxJournal` и leases защищены от смещения часов NTP и сброса `CLOCK_BOOTTIME` при перезагрузке.
- Исключается класс багов с ложным `RolledBack` и гонками между `PrepareForSleep`, `Resume` и D-Bus мутаторами.
- Возрастает объём рефакторинга в `Phase 0a-Clock` (89 точек Tier-1 + обновление 7 `Mock*`), что компенсируется автоматической проверкой `xtask arch-check` в каждом PR.

## Критерии приёмки и верификация

1. `xtask arch-check` (`CLOCK_HYGIENE`) возвращает **0** нарушений по всему Tier-1.
2. Зафиксирован тест поведения `CLOCK_BOOTTIME` при S4 (гибернации) и юнит-тест инвалидации `BootTimestamp` при смене `boot_id`.
3. `stateright` покрывает 100% переходов 11-состоянного `WriteState` и `PrepareForSleep` / `Resume Reconciliation`, причём каждый инвариант убивается ≥ 1 мутантом FSM.
4. Минимальный `ExecutionPorts` + ≥ 1 `Controller` M16 проходят детерминированный прогон в `Mode A` без прямых вызовов `std::time::Instant::now`.
