# UCC v1.1 → v2.0 Master Plan & Simulation Stand — Final Locked Baseline (v4.1)

> **Принцип 10/10 одной фразой:** каждое утверждение о безопасности описано **один раз**, проверяется **независимо**, доказанно ловит **реальные баги**, наблюдаемо **в поле** и обходится **дешевле**, чем баги, от которых оно защищает. Архитектурные решения подтверждаются прототипами и тестами, а не декларациями.

- **Статус документа:** **Final Locked Baseline (v4.1)** — объединяет все 6 пробелов и 4 пререквизита `@Frixit` + все 15 финальных технических правок ревью (`P0-01..05`, `P1-01..12`, согласованность `11..15`, отдельный `v2.0.0 GA Final DoD`). Глобальная переработка архитектуры завершена; следующий шаг — **Phase 0 и код**.
- **Закреплённый baseline репозитория:** [Frixlt/UCC (hardening/v1.0-ga)](https://github.com/Frixlt/UCC/tree/hardening/v1.0-ga), обновлённый срез **`9164703`** (поверх исходного замера `d15fe00`: 130 D-Bus методов + 7 сигналов, 1 194+ Rust-тестов + 25 CTest, 399/399 SPDX, динамические Shields.io бейджи, OpenSSF Scorecard и Codecov).
- **Что из подготовки к M16 уже выполнено в `hardening/v1.0-ga` (`9164703`):** монолитные `display_gpu.rs` и `profile_tx.rs` декомпозированы на **11 доменных модулей** в `crates/uccd/src/backend/` (~13 980 LOC), кэш NVML сведён в единый `NvmlPowerCache` (`nvml_cache.rs`). Остаются не начатыми (открывают Phase 0): замена `std::time::Instant` в `Clock`, создание `tools/Cargo.toml` (`proptest`/`stateright`), `specs/`, `HardwareArbiter<E>` и `Kernel Dead-Man Switch` — подробная архитектура M16 описана в [`M16_ARCHITECTURE_PLAN_V1_1.md`](./M16_ARCHITECTURE_PLAN_V1_1.md).
- **Жёсткие требования владельца:**
  1. **Полный Simulation Stand к `UCC v1.2.0 GA`** (включая `IT5571` Tier 2 по результатам Phase 0, автоматический анализ прошивок, физическую модель, Linux/Windows E2E, Replay, Fault Injection и 8000 Hz Input Data Plane).
  2. **Весь утверждённый функционал UCC к `v2.0.0 GA`** (M16–M19, Windows GA, 4 рантайма плагинов, SDK, периферия, бинды, автоматизация).
  3. **Обязательный переход GUI на Rust/Slint (`ADR-14`) с полным удалением Qt6 из конечной поставки `v2.0.0 GA`**.
  4. **0 накладных расходов в production-бинарниках** (отдельный `tools/Cargo.toml`; production-трассировка `RecordReplayBackend` — строго opt-in).

---

## 0. Пересчитанный Baseline `v1.0-ga` (commit `d15fe00`)

| Компонент (`d15fe00`) | Файлы | LOC | Автотесты (`#[test]` / C++) | Примечание |
| --- | ---: | ---: | ---: | --- |
| `crates/ucc-hardware` | 74 `.rs` | 47 915 | 331 | `Clock` использует `std::time::Instant` (Пререквизит P1) |
| `crates/uccd` | 40+ `.rs` | 34 983+ | 230+ | Начата декомпозиция: 11 доменных модулей в `backend/` (~13 980 LOC) + `NvmlPowerCache` (`9164703`); переход на `StateStore`/`HardwareArbiter` — в M16 |
| `crates/ucc-dbus` | 20 `.rs` | 15 209 | 68 | D-Bus + Windows Named Pipe framing |
| `crates/ucc-config` | 26 `.rs` | 12 140 | 147 | `settings.json`, бэкапы, миграции |
| `crates/ucc-lighting` | 17 `.rs` | 10 825 | 80 | HID `048D:600B/CE00/7001/7000` |
| `crates/ucc-cli` | 33 `.rs` | 9 443 | 83 | CLI-клиент |
| `crates/ucc-core` | 23 `.rs` | 8 886 | 98 | `#![forbid(unsafe_code)]` |
| `crates/xtask` | 8 `.rs` | 7 752 | 50 | Build/CI/packaging automation |
| `crates/ucc-session-agent` | 13 `.rs` | 6 601 | 46 | Сессионный агент |
| `crates/ucc-desktop` | 14 `.rs` | 5 752 | 52 | Standalone Rust SNI tray (`ADR-03`) |
| **Итого 10 Rust-крейтов** | **268 `.rs`** | **159 506** | **1 185** | Workspace MSRV `1.89` / CI `1.99.1` |
| `kernel/uwcc-rs` | 6 (`.rs`/`.c`/`.h`) | 3 519 | 13 (`no_std`) | `validation.rs` (619 LOC), `acpi_shim.c` (`INOU0000`, `uwcc_dev_release` L796) |
| `ucc-gui` + `libucc-dbus` | 56 C/C++ | 23 735 | 18 C++ test files (4 417 LOC) | `ucc-gui/src/MainWindow.cpp`: **4 431 LOC** (переходный Qt6, удаляется к `v2.0.0`) |
| `stand-fixtures` + `extra-fixtures` | 4 `.c` | 173 | — | Legacy `nvml.c`, `open-swap.c`, `open-ancestor.c` |
| Исторический корпус багов | `findings.json` + 4 отчёта | — | **90** `findings.json` + **67** P0–P3 строк | Источник для корпуса `bug-reintroduction` |

---

## 1. Четыре обязательных пререквизита до M16.1

| # | Пререквизит | Изменение до M16.1 |
| --- | --- | --- |
| **P1** | **Детерминированный `Clock`** | Заменить `std::time::Instant` в `ucc_hardware::traits::Clock` на сериализуемые типизированные метки 3 осей: `AwakeInstant(u64)`, `BootInstant(u64)`, `CalendarTimestamp(i64)` и типизированные дедлайны `AwakeDeadline` / `BootDeadline` / `CalendarDeadline` в `ExecutionPorts` (`P1-01`). |
| **P2** | **Обобщённый `HardwareArbiter<E>` + чистые `Controller` FSM** | Параметризовать `HardwareArbiter` по исполнителю и перевести критические контроллеры M16 (`ProfileTxEngine`, `LeaseManager`, `FanSafetyController`, `LifecycleCoordinator`, `PowerPolicyArbiter`) на единый `Controller: State + Event -> Vec<Effect>` с формальными `ExecutionPorts` (§2.1–2.2). |
| **P3** | **Модель AML/ACPI-слоя `INOU0000`** | Смоделировать `Inou0000AcpiBridge` (`ECRR`, `ECRW`, `SMRW`, `PWUP`, `_Qxx`, WMI `ABBC0F6F`/`ABBC0F72`) поверх EC, а не только прямой XRAM. |
| **P4** | **Закреплённый baseline `d15fe00`** | Зафиксировать метрики §0 в `xtask baseline-check` с проверкой в CI. |

---

## 2. Критические P0-контракты ядра и симулятора (Исправления `P0-01`..`P0-05`)

### 2.1. `ProfileTxEngine`: строгий `WriteState` и условный Rollback (`P0-01`)

Запрещается булев `journal.written: bool`. Потеря ответа / timeout после отправки команды в EC не доказывает, что запись не прошла, и **не может** приводить к ложному `RolledBack`. Каждая запись журнала хранит состояние эффекта и ревизию ресурса:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteState {
    NotStarted,
    Dispatched,           // Отправлено в ExecutionPort, исход ещё неизвестен
    ConfirmedApplied,     // Подтверждено успешное применение
    ConfirmedNotApplied,  // Подтверждён отказ ДО аппаратной мутации
    OutcomeUnknown,       // Timeout / потеря ответа / обрыв связи — возможна частичная мутация!
    CompensationPending,  // Запрошен условный откат
    Compensated,          // Откат подтверждён
    CompensationUnknown,  // Timeout / потеря ответа при самом откате — исход компенсации неизвестен
    CompensationFailed,   // Явный отказ компенсации
}

pub struct JournalEntry {
    pub op_id: OpId,
    pub resource: ResourceKey,
    pub expected_resource_rev: u64,   // Fencing: откат не имеет права затереть более новую правку!
    pub baseline_value: ResourceValue,
    pub target_value: ResourceValue,
    pub state: WriteState,
}
```

- **Правило отката и read-before-compensate:** при ошибке/timeout записи в состоянии `Dispatched` переходят в `OutcomeUnknown`. `start_rollback()` обязан компенсировать **и `ConfirmedApplied`, и `OutcomeUnknown`**, причём (а) проверять `expected_resource_rev` (защита от софтовых гонок) **и** (б) **перечитывать фактическое значение регистра EC перед записью `baseline_value`**, чтобы не затереть автономную термальную реакцию самого EC. Неудача или timeout самой компенсации переводит запись в `CompensationFailed` / `CompensationUnknown`, а домен — в `Degraded { mode_reapply_pending: true }`.

### 2.2. Формальные контракты `ExecutionPorts` (`P0-05`)

Чистые FSM не отменяют межпроцессные и аппаратные гарантии M16. `CommandPort::dispatch` **никогда не возвращает `()`**:

```rust
pub enum DispatchReject {
    QueueFull { capacity: usize },
    StaleGeneration { expected: u64, actual: u64 },
    Unauthorized,
    RuntimeShuttingDown,
}

pub enum OpDeadline {
    Awake(AwakeDeadline),       // По умолчанию для EC/пользовательских операций (не тикает в S3)
    Boot(BootDeadline),         // Для таймеров, переживающих сон (heartbeat, EC power-domain)
    Calendar(CalendarDeadline), // Для настенных расписаний / lease-истечений
}

pub struct OpReceipt {
    pub op_id: OpId,              // Глобально монотонный ID операции
    pub owner_generation: u64,    // Fencing token владельца
    pub deadline: OpDeadline,     // Явная ось дедлайна (P1-01)
}

pub trait CommandPort: Send + Sync {
    /// Admission + backpressure: каждый принятый Effect гарантированно завершится
    /// либо CompletionEvent(op_id, Result), либо явным OutcomeUnknown.
    fn dispatch(&self, cmd: EffectCommand, auth: AuthToken) -> Result<OpReceipt, DispatchReject>;
    /// Отмена различает: отменено ДО старта vs уже исполняется в железе.
    fn cancel(&self, op_id: OpId) -> CancelOutcome;
}
```

- **Правило осей дедлайнов и `PrepareForSleep`:** EC-записи и интерактивные операции используют `OpDeadline::Awake` (не протухают из-за сна S3); при `PrepareForSleep` все `NotStarted` операции отменяются (`Cancelled`), активные `InFlight` дренируются до таймаута `Suspending`, и только не завершившиеся до сна переходят в `OutcomeUnknown` (исключая массовый ложный `OutcomeUnknown` на `Resume`).
- **Обязательные инварианты `ExecutionPorts`:** повторная проверка авторизации (`reauthorization`) непосредственно перед аппаратным исполнением; проверка `resource_rev` + `owner_generation`; запрет передачи владения новому исполнителю, пока старый способен совершить запись (`fencing`); детерминированная обработка поздних ответов (`LateCompletion` после timeout); независимая реакция Safety Plane (`kernel/uwcc-rs` dead-man!) при отказе управляющего runtime.

### 2.3. Отказобезопасность вне `uccd`: Kernel Dead-Man Switch (`kernel/uwcc-rs`, M16.1)

- В `kernel/uwcc-rs/src/acpi_shim.c` (`.open = uwcc_dev_open` L777, `.release = uwcc_dev_release` L796) и `uwcc_rs.rs` вводится kernel-level dead-man switch:
  1. При входе в ручной режим вентиляторов драйвер фиксирует владельца `filp` и взводит `delayed_work` (`T_deadman = 15 s`, настраивается `5..30 s`). Все открытия `/dev/uwcc` в userspace обязаны выставлять **`O_CLOEXEC`** (чтобы наследование `fd` через `fork`/`exec` не удерживало `filp` открытым).
  2. При закрытии последней ссылки на `filp` (штатный выход, `SIGKILL`/OOM без унаследованных дескрипторов) ядро вызывает `uwcc_dev_release`; если же `fd` унаследован живым потомком, страхующим контуром срабатывает heartbeat-таймаут (`T_deadman`), что обязательно проверяется отдельным тестом `Crash-Sweep` («убить родителя при живом потомке с открытым `fd`»).
  3. **Защита от deadlock на `uwcc_ec_lock` (`DEFINE_MUTEX`):** `delayed_work` и `uwcc_dev_release` **не блокируются безусловно** на `mutex_lock(&uwcc_ec_lock)`: используется `mutex_trylock(&uwcc_ec_lock)` с ограниченным повтором/backoff и жёстким ограничением времени удержания лока в `ioctl`; при неуспехе захвата (зависший ACPI-вызов в `D-state`) выставляется атомарный флаг `DEADMAN_TRIPPED` (блокирующий дальнейшие записи) и выполняется аварийная ре-попытка/эскалация по освобождению шины (с честной фиксацией предела гарантий при неразблокируемом `D-state` внутри ACPICA).
- На Windows (`ADR-06`): отдельный легковесный watchdog в JobObject; для ручного режима вентиляторов действует жёсткое правило fail-closed — **либо аппаратно подтверждённый на HIL таймаут автовозврата EC, либо явный запрет ручного режима вентиляторов на Windows до появления kernel-драйвера / GA** (без недоказанных обещаний «аппаратного failsafe»).

### 2.4. Причинность Multi-Rate Simulation и независимый EC Power Domain (`P0-02`)

```mermaid
sequenceDiagram
    participant Sched as EventScheduler
    participant EC as EC Engine (Независимый EcPowerDomain)
    participant Plant as Physical Plant (Backward Euler)

    Sched->>EC: step_until(t_next) [работает и в S0ix/S3/S4!]
    EC-->>Sched: StepOutcome::QuantumExhausted + Vec<TimestampedActuatorEvent> (t1=3ms PWM=80%, t2=9ms PWM=100%)
    Sched->>Plant: integrate(t0 → t1=3ms, old_pwm)
    Sched->>Plant: apply(t1: PWM=80%) → integrate(t1 → t2=9ms)
    Sched->>Plant: apply(t2: PWM=100%) → integrate(t2 → t_next=10ms)
```

- **Устранение ошибки причинности:** EC возвращает список **событий актуаторов с точными временными метками** (`TimestampedActuatorEvent { boot_ns, change }`). Physical Plant разбивает шаг интегрирования по каждой метке — изменение PWM на 9-й мс никогда не применяется задним числом к интервалу `0..9 мс`.
- **Независимый `EcPowerDomain`:** состояние питания EC (`Active`, `LowPowerTick`, `Off`) отделено от состояния CPU хоста (`S0`, `S0ix` с `DRIPS`-пробуждениями, `S3`, `S4` с сохранением/восстановлением памяти процессов, `S5`, `G3`). В `S0ix`/`S3` EC продолжает автономно исполняться по `BootClock`.
- **Нормальное завершение кванта:** исчерпание бюджета инструкций всегда возвращает `StepOutcome::QuantumExhausted` (никогда `Poisoned` / watchdog reset!).
- **Типизированная шина и численная семантика (`P1-02`):** `BusAddress { space: AddressSpace::{Code, InternalData, ExternalData, Sfr, Mmio, Linear}, offset: u32 }`. Для кросс-архитектурного bit-exact детерминизма Mode A (`x86_64` / `aarch64`) фиксируются: (а) фиксированный порядок суммирования; (б) вычисление трансцендентных функций (`exp`, `pow`, `ln`) исключительно через закреплённую версию pure-Rust крейта `libm` (или fixed-point профиль) вместо системной `glibc`/`musl` `libm`, дающей расхождение в младших битах между архитектурами; (в) явные параметры итерационного решателя Backward Euler (`abs_tol = 1e-9`, `rel_tol = 1e-9`, `max_iters = 32`).

### 2.5. Единый канонический `WorldSnapshot` (`P0-04`)

Вместо разрозненных структур в разных частях документа закрепляется **один канонический бинарный версионируемый контракт** `WorldSnapshot`, формируемый `SnapshotBuilder` (никогда не дублируется как вторая живая копия мира):

| Обязательная секция | Содержимое |
| --- | --- |
| `hardware_state` | `SimWorld`: EC (XRAM/SFR/SoC/Board), Physical Plant (`GroundTruth`/`Observed`), периферия, `INOU0000` bridge |
| `controller_state` | Живое сериализованное состояние всех активных `Controller` FSM (`ProfileTxEngine`, `LeaseManager`, `FanSafetyController`, `LifecycleCoordinator`) |
| `scheduler_state` | `SimClock` (3 оси), `EventScheduler` (таймеры `TimerId`/`ExecutionId`, `MicrostepBudget`, `MissedTickPolicy`, ожидающие события) |
| `execution_state` | Все незавершённые `OpReceipt` / in-flight effects и `completion_queues` |
| `persistence_state` | Состояние виртуальной VFS (`settings.json`, бэкапы, `TxJournal` на диске) |
| `fault_state` | Активные правила `FaultEngine`, счётчики срабатываний, `RngRegistry` (`ChaCha20Rng` state) |
| `session_state` | Активные `Lease`, `owner_generation`, идентификаторы клиентов/сессий |
| `oracle_state` | Незавершённые проверки временных инвариантов (`Bounded Response` окна) |

- **Правило снятия снимка посреди транзакции:** `SnapshotBuilder` делает снимок на границе микрошага планировщика, сохраняя все `Dispatched` effects в `execution_state`; при `restore()` создаётся **новый экземпляр `SimRuntime`**, в котором **`SimClock` (все 3 виртуальные оси) восстанавливается точно из секции `scheduler_state` снапшота** для bit-exact воспроизведения Mode A; запрет отката назад относится исключительно к реальным монотонным часам хоста.
- **Хэширование:** `SHA-256` (`sha2`) — единственный стандарт для криптографической целостности снапшотов, профилей и прошивок (разнобой с `BLAKE3` устранён).

### 2.6. Единый Clean-Room `HardwareSpec` → Codegen, строгий `Trusted E6 Registry` (`P0-03`) и 4-сторонний Oracle

1. **Единый источник истины:** `specs/hardware/<vendor>/<chassis>.toml` (`HardwareSpec v1`) генерирует через `ucc-spec-gen`: `kernel/uwcc-rs/src/validation_gen.rs`, `crates/ucc-hardware/src/chassis_gen.rs`, поведенческую модель Tier 1 и `docs/hardware/*_GEN.md`.
2. **Строгая привязка `E6Grant` (`P0-03`):**
   ```rust
   pub struct HardwareIdentity {
       pub oem_board_id: String,
       pub board_revision: String,
       pub ec_chip_id: String,              // напр. "IT5571VG-128"
       pub ec_fw_identity: String,          // ProjectID + ECVER + ACPI INOU0000 hash
       pub fw_sha256: Option<[u8; 32]>,     // Если доступен локальный образ; при None действует явная политика рантайм-матчинга
       pub register_map_digest: [u8; 32],
       pub safety_policy_digest: [u8; 32],
   }
   ```
   - **Подпись, обновление и отзыв:** `SHA-256` проверяет только целостность; `Trusted E6 Registry` (`specs/e6-registry.toml`) подписывается **Ed25519** (с ротацией `key_id`), распространяется в подписанном бандле обновлений с **монотонным `registry_epoch` (anti-rollback)** и списком отзывов `revocations.json` (без ложных обещаний «мгновенного отзыва» в оффлайн-бинарнике без доставки обновления).
3. **4-сторонний независимый Safety Oracle и 5-исходный `Verdict`:** `ProductionUcc` × `HardwareSpec (Behavioral)` × `IndependentSafetyContract` × `HilEvidence`. Для реальной эпистемической независимости `IndependentSafetyContract` живёт в отдельном крейте без зависимости от `HardwareSpec` и `validation.rs`, выводится исключительно из даташитов и физических пределов (термопотолок, запрет `V12`, `CTR = 200`, `PWUP ≤ 7`, запретная зона I2C `0x0F60..0x0FA0`), а CI-линтер проверяет отсутствие импортов/копирования констант из `HardwareSpec`. Оракул сохраняет результат **по каждому инварианту отдельно** (`P1-06`), не теряя детали при агрегации в `Verdict::{Pass, Fail, Inconclusive, Unsupported, InfrastructureError}`.

---

## 3. Физика, Полевая эксплуатация, Replay и OS-виртуализация (`P1-03`..`P1-12`)

- **Физика как враждебная огибающая + опциональная калибровка:** безопасность доказывается на **Adversarial Plant Envelope** (запас тепловых констант, клин вентилятора, залипание/NaN датчика при разделении `GroundTruth` / `ActuatorCommand` / `ObservedValue` / `EstimatedValue`). Точная HIL-калибровка (`ucc-stand calibrate` по независимым экспериментальным сессиям с проверкой `L_inf`, lag, сохранения энергии, идентифицируемости и OOD) — опциональна для регрессий производительности.
- **Корпус `bug-reintroduction` + `Crash-Sweep` + `stateright`:**
  - Автоматический корпус реальных дефектов из `findings.json` (90) и `docs/hardening/v1.0-agent*.md` (67) с трассируемостью `Defect → Invariant → Test → Verdict::Fail`.
  - Встроенный **`ucc-stand crash-sweep`**: детерминированный `SIGKILL` после **каждого** эффекта `TxJournal`.
  - Формальная проверка протоколов через **`stateright`** / trace validation (связь с реальным Rust-кодом `Controller`), с опциональным `TLA+/PlusCal` только при наличии автоматической trace-валидации.
- **Трёхуровневый Verification-стек (в отдельном `tools/Cargo.toml`, `0` новых зависимостей в production `Cargo.lock`):**
  - *Уровень 1 — каждый PR (секунды):* `proptest` (парсеры границ доверия `settings.json`, D-Bus JSON, кривые вентиляторов, `validation.rs` + случайные последовательности команд `StateStore`/`ProfileTxEngine`) и `stateright` (model checking чистых FSM `ProfileTxEngine` / `LeaseManager`).
  - *Уровень 2 — с появлением `HardwareArbiter` (M16):* `loom` строго точечно на изолированные примитивы синхронизации (bounded queues, `P0` preemption, `Ownership` fencing), без запуска на всём `uccd`.
  - *Уровень 3 — отдельный nightly/weekly workflow:* `cargo-fuzz` (регулярные 5–10-минутные прогоны парсеров `ucc-config`, `ucc-dbus`, `validation.rs`, `ucc-fw-ingest`) и `cargo-mutants` по правилу **baseline → ratchet** (сначала фактический замер на `validation.rs`, `ProfileTxEngine`, `ucc-config`; новые PR не снижают % убитых мутантов; целевой порог `≥ 85%` только на safety-критичных модулях, а не на всём workspace).
- **Двухконтурный гейт Tier 2 `IT5571` (без проприетарных бинарников в Git):**
  - *Public CI Gate (100% воспроизводимо в GitHub Actions):* минимальный clean-room open-source тестовый образ 8051/IT5571 (порядка 50–150 строк ассемблера / `≤ 1 KiB` скомпилированного кода в `tools/`, достаточный для reset-vector, XRAM-обработчика, watchdog и `INOU0000`), имитирующий XRAM `0x0740`/`0x0751`/`0x07C5`, RamFan `0x0F00..0x0F5F`, запретную зону I2C `0x0F60..0x0FA0`, watchdog возврата в `auto` и `INOU0000` — на каждом PR проверяет CPU-ядро 8051, `BusAddress`, `QuantumExhausted`, `EcPowerDomain` и `Inou0000AcpiBridge`.
  - *Local / HIL Release Gate (реальный дамп `N133MRO62`):* бинарник передаётся только локально через `UCC_LOCAL_EC_ROM=/path/to/N133MRO62_ec_it5571_128k.bin` (никогда не коммитится), сверяет Tier 1 ↔ Tier 2 (`N133MRO62`) ↔ HIL и публикует только подписанный JSON-отчёт в `Trusted E6 Registry`.
- **Честные гарантии 3 видов Replay (`P1-03..05`, `P1-10..11`):**
  - `Mode A (Deterministic Replay)`: единственное место с побитовым детерминизмом (`WorldSnapshot`).
  - `Mode B (Concurrent Replay)`: семантическое воспроизведение и `restart-and-replay` от контрольной точки (не обещает bit-exact планирования OS-потоков!).
  - `Mode C (Hardware Trace Replay / RecordReplayBackend)`: **opt-in** кольцевой «чёрный ящик» в production `uccd` (`≤ 256 KiB`, `0` оверхеда при отключении, privacy-скраббинг), явная обработка неполных трасс и переполнения буфера (`TraceGap`), безопасная валидация при импорте недоверенных файлов.
  - **`Version Differential Runner`**: сравнивает старый многопоточный `v1.0` и новый `M16` через **реальные адаптеры Mode B** (без иллюзии запуска `v1.0` в Mode A) по явному отношению эквивалентности: сравниваются (а) установившееся итоговое состояние EC/sysfs/D-Bus после окна стабилизации `Δt ≤ 500 ms`, (б) множество пройденных safety-инвариантов и (в) итоговые проекции state-сигналов D-Bus (без требования побитового совпадения промежуточного порядка конкурирующих событий).
- **5-уровневая OS-виртуализация и границы доверия (`P1-07..09`):**
  1. `Trait Injection` (Mode A) → 2. `Isolated ABI` (полноценная эмуляция обнаружения через `sysfs`/`udev` и Windows `PnP`, без фейкового `readlink` и без `AllowAllAuthorizer`) → 3. `Full OS VM` (Linux KVM / Windows VM) → 4. `Driver-in-VM` (реальный `kernel/uwcc-rs` + двухконтурный `INOU0000` AML: clean-room open-source ASL/AML-стаб в `tools/` для Public CI и реальный вендорский DSDT только локально через `UCC_LOCAL_DSDT`, без коммита в Git + IRQ/event injection через опциональный QEMU/QTest адаптер) → 5. **Независимый HIL Gate** (обязательный для физического **D3cold, Slint GPU/compositor, охлаждения и Windows**).
  - Неотключаемая OS-песочница (`Bubblewrap`/namespaces/`seccomp`, Windows `AppContainer`/`JobObject`) на весь firmware-пайплайн (`Extractor`, `Analyzer` с закреплёнными версиями Ghidra/JDK/`iasl`, `ISA VM Worker`), ограничение доверия к управляющему IPC самого стенда (`P1-11`), и раздельный **`Model Coverage`** (`P1-12`: покрытие симулятора vs firmware vs UCC vs подтверждённых аппаратных возможностей).
- **Staged Rollout, Threat Model и Timeboxes (закрытие критериев 10/10):**
  - *Поэтапная раскатка и Halt-сигнал:* каждый минорный/мажорный релиз проходит `Pre-release (rc)` → `Canary (≥ 7 дней)` → `GA`. Чтобы избежать «слепой тишины» при малом числе opt-in участников, добавляются: (а) пассивный локальный счётчик `OutcomeUnknown`/`Poisoned` в журнале с явным баннером/кнопкой «Сообщить о проблеме» в GUI/CLI, и (б) критерий минимальной выборки (минимум подтверждённых активных установок/дней + прохождение локального HIL-чеклиста) до промоушена в GA. Halt-сигнал: любой P0/термальный инцидент, воспроизведённый `Poisoned`/`OutcomeUnknown` или красный `HIL Gate`.
  - *Явная модель угроз (Threat Model) стенда и плагинов:* (1) недоверенный дамп прошивки (`ucc-fw-ingest`/Ghidra/`iasl` строго в неотключаемой OS-песочнице без сети); (2) недоверенный плагин M17 (нет доступа к системному/сессионному D-Bus и Named Pipe, только подписанный манифест); (3) локальный непривилегированный процесс на хосте (Polkit/SDDL + `O_NOFOLLOW` + per-UID квоты); (4) скомпрометированный IPC-клиент стенда (`P1-11`: лимит размера/глубины JSON, запрет доступа к файловой системе хоста).
  - *Бюджеты времени (реалистичные ориентиры):* Phase 0a — `3–4 недели` (отдельно Kernel Dead-Man Switch с `O_CLOEXEC`/`trylock`-тестами и поэтапный рефактор `Clock`: сначала инвентаризация ~277 вызовов `Instant::now()` с выделением state-влияющих точек от логов), Phase 0b (Feasibility Spike) — жёсткий timebox `5 дней` (Go/No-Go), Phase 1 — `2–3 недели`, Phase 2–3 — `4–6 недель`.
- **Дисциплина объёма:** ровно **2 версионируемые схемы** (`HardwareSpec v1` + `SimTrace v1`), один CLI **`ucc-stand`** в `tools/Cargo.toml` (MSRV инструментов независим от `1.89` и учитывает требования Slint ≥ 1.92 уже к `v1.2.0`), **Ratatui TUI** + опциональный Slint Stand GUI / реальный `ucc-gui` (с полным отказом от дублирования логики), kill-критерий ≥ 1 пойманный реальный баг на фазу, `cargo-vet` + подписанные релизы.

---

## 4. Единый канонический Roadmap (`Phase 0 → Phase 6` до `v1.2.0 GA` + `v1.3 → v2.0.0 GA`)

*Единственный источник истины по фазам и версиям (все расхождения между прежними частями v3.0 полностью устранены).*

### Реестр ADR (`ADR-01`..`ADR-18`)

*(Файлы `ADR-01`..`ADR-06` уже лежат в `docs/rust/execution/decisions/`; **`ADR-15` и `ADR-16`** материализуются в **Phase 0a до написания кода** Dead-Man Switch и `Clock`, а остальные `ADR-07`..`ADR-14`, `ADR-17`..`ADR-18` — на старте M16.0.)*

- `ADR-01`..`ADR-06`: приняты (`v1.0`: Qt6 [переходный], акторы, Rust SNI tray, D3cold, `uwcc-rs`, Windows L1–L6).
- `ADR-07`..`ADR-13`: `M16` (`ucc-contracts`, `UccdFacade`, `StateStore`, `ProfileTxEngine`, `LeaseManager`, `HardwareArbiter`, Zone 1/2 M17–M19).
- `ADR-14`: **Миграция GUI на Rust/Slint с удалением Qt6 к `v2.0.0 GA`**.
- `ADR-15`: Core Stand, `Controller`/`ExecutionPorts`, `SimRuntime` (единый владелец), 3 режима, 3 оси времени, Multi-Rate Causality, `WorldSnapshot`.
- `ADR-16`: Kernel Dead-Man Switch (`uwcc-rs`), 5-уровневая OS-виртуализация (`Driver-in-VM`), неотключаемая песочница, HIL Gate.
- `ADR-17`: Единый clean-room `HardwareSpec` → Codegen, поатрибутный Evidence Graph `E0..E6`, подписанный `Trusted E6 Registry`, 4-сторонний Oracle + 5-исходный `Verdict`, `bug-reintroduction`.
- `ADR-18`: Adversarial Plant Envelope, `INOU0000` AML Bridge, `SimTrace` (Mode A/B/C + opt-in Black-Box), `Version Differential Runner`, Input Data Plane (8000 Hz).

### Каноническая таблица фаз и релизов

| Фаза | Релиз | Содержание (канонический порядок) | Kill-критерий выхода |
| --- | --- | --- | --- |
| **Phase 0a** | `v1.1.0-pre.1` | **Core Safety & Pre-M16 (`3–4 нед.`):** (1) материализация `ADR-15`/`ADR-16`; (2) **Kernel Dead-Man Switch** в `kernel/uwcc-rs` (`O_CLOEXEC`, `mutex_trylock` + тест унаследованного `fd`); (3) инвентаризация `Instant::now()` (state vs логи) и рефактор `Clock` на `Awake`/`Boot`/`Calendar`; (4) `tools/Cargo.toml` (`proptest` + `stateright` на `ProfileTxEngine`/`LeaseManager`) и `specs/`; (5) 1 реальный `Controller` M16 в Mode A. | `ADR-15`/`ADR-16` в репо; Dead-man возвращает EC в `auto` при `SIGKILL` и при унаследованном `fd`; state-критичный `Clock` сериализуем; `stateright`/`proptest` зелёные; 1 контроллер работает в Mode A. |
| **Phase 0b** | `v1.1.0-pre.2` | **Feasibility Spike (жёсткий timebox `5 дней`):** (1) прототип `IT5571` (clean-room 8051 тест-образ + локальный `N133MRO62`); (2) модель `Inou0000AcpiBridge`; (3) проверка Linux/Windows isolation и MSRV/сборки Slint (`ADR-14`). | Зафиксирован письменный Go/No-Go и бюджет по `IT5571` и Slint MSRV (при No-Go тяжёлые контуры отсекаются без блокировки M16). |
| **Phase 1** | `v1.1.0` | **Simulation Foundation:** `tools/Cargo.toml`, формальные `ExecutionPorts`, `SimRuntime` (3-осевое время, multi-rate causality, `WorldSnapshot`), `FaultEngine`, **корпус `bug-reintroduction` (≥ 15 дефектов `v1.0`)**, `stateright` для `ProfileTxEngine` (`WriteState`) и `LeaseManager`. | Стенд ловит `100%` включённых исторических багов (0 ложных `Pass`). |
| **Phase 2** | `v1.1.3` | **SSOT & Behavioral Digital Twin:** единый `HardwareSpec` → `ucc-spec-gen` (`X6AR55xY`), `IndependentSafetyContract`, `INOU0000` AML bridge, Tier 0/1 EC (независимый `EcPowerDomain`), **Adversarial Plant Envelope** (4 величины), 4-сторонний Oracle + 5-исходный `Verdict`, опциональный `ucc-stand calibrate`. | CI блокирует преднамеренное расхождение `validation.rs` с `IndependentSafetyContract`; ≥ 1 найденный/подтверждённый баг. |
| **Phase 3** | `v1.1.6` | **Full-Stack M16 & OS Isolation:** полная интеграция ядра **M16**, **`TxJournal` `SIGKILL` Crash-Sweep**, 5-уровневая OS-виртуализация (`Isolated ABI` `udev`/`PnP`, Linux KVM + `Driver-in-VM` с реальным `uwcc-rs`, Windows VM + AppContainer), реальные `Polkit`/SDDL, переносимые Qt6/CLI E2E. | 0 утечек на хост; Crash-Sweep зелёный на 100% точек обрыва; `Driver-in-VM` подтверждает dead-man. |
| **Phase 4** | `v1.1.9` | **Firmware Intelligence & Tier 2:** `ucc-fw-ingest`/`analyze`/`verify` (закреплённые Ghidra/JDK/`iasl`, `cargo-fuzz`, неотключаемая песочница), поатрибутный Evidence Graph `E0..E6` + подписанный `Trusted E6 Registry` (anti-rollback), **Tier 2 `IT5571`** (`BusAddress`, `QuantumExhausted`, Public CI clean-room 8051 образ + Local/HIL `UCC_LOCAL_EC_ROM`), дифференциальная проверка Tier 1/2/HIL. | Пайплайн воспроизводит аудит `N133` vs `N118` (`0x0751`/`PWBT`/`0x0787`); Public CI проходит clean-room 8051 тест-образ, Local/HIL Gate исполняет `UCC_LOCAL_EC_ROM` (`N133MRO62`). |
| **Phase 5** | `v1.2.0-rc` | **Complete Stand:** **Input Data Plane до 8000 Hz** (планшет `pressure`/`tilt`/`proximity`/`abs`, мыши), 3 вида Replay + opt-in **Black-Box Ring Buffer** (`SimTrace` + privacy-скраббинг), **`Version Differential Runner`** (`v1.0 ↔ M16` в Mode B), мульти-шасси матрица, `Ratatui` TUI (+ Slint Stand GUI при прохождении MSRV-гейта), `Model Coverage`. | `Version Differential Runner` подтверждает 0 незапланированных регрессий `v1.0 ↔ M16`; Input Data Plane стабилен на 8000 Hz. |
| **Phase 6** | **`v1.2.0 GA`** | **Simulation Stand GA + M16 GA:** независимый **HIL Gate** (D3cold, охлаждение, Windows, `X6AR55xY`), security review, `cargo-vet` + подпись релизов, реальные CI-бенчмарки (`ucc-stand bench`), обратимые миграции `v1.0 ↔ v1.2`, закрытие **`v1.2.0 GA` DoD**. | **100% `v1.2.0` Stand DoD**; 0 открытых P0/P1. |
| **Post-1.2 *(Directional, не Locked)*** | `v1.3 → v1.5` | `v1.3`: M17 `ucc-extension-host` (4 рантайма плагинов, подписанные пакеты, SDK) + **Slint GUI Alpha (`ADR-14`)**; `v1.4`: M18 Device Broker, Input Data Plane (8000 Hz), бинды/макросы + **Slint GUI Beta**; `v1.5`: M19 Automation Engine (leases/антициклы), ARM/RISC-V EC + **Windows GA (SCM/MSI)**. | Все подсистемы `v1.3–v1.5` верифицируются на стенде `v1.2.0` + независимом HIL Gate. |
| **Final** | **`v2.0.0 GA`** | **UCC v2.0.0 GA:** полный переход на **Rust/Slint GUI с удалением Qt6 из конечной поставки**, Windows GA, плагины/SDK, периферия, бинды, автоматизация, мульти-вендорное железо, подтверждённые бюджеты производительности. | **100% `v2.0.0 GA` Final DoD** (§5.2). |

---

## 5. Раздельный Final Definition of Done

### 5.1. `UCC v1.2.0 GA` — Simulation Stand & M16 DoD (38 пунктов)

1. **Ядро M16 и `ExecutionPorts` (6):** единые `Controller` FSM (`WriteState`, условный rollback по `resource_rev`); формальные `ExecutionPorts` (`dispatch -> Result<OpReceipt, DispatchReject>`, reauthorization, fencing, late completion, `OutcomeUnknown`); `MonotonicInstant` + типизированные `Awake`/`Boot`/`Calendar` deadlines; обобщённый `HardwareArbiter<E>`; единый владелец `SimRuntime` + канонический `WorldSnapshot` (8 секций, `SHA-256`); `0` sim-зависимостей в production `Cargo.lock` и бинарниках.
2. **Отказобезопасность вне процесса (4):** `kernel/uwcc-rs` Dead-Man Switch (`uwcc_dev_release` + heartbeat → EC `auto` triad, M16.1); встроенный `TxJournal` `SIGKILL` Crash-Sweep; код-близкая формальная проверка (`stateright` / trace validation); обратимая миграция `settings.json` (`v1.0 ↔ v1.2`).
3. **SSOT и Firmware Intelligence (7):** единый clean-room `HardwareSpec` → `ucc-spec-gen` (`validation.rs`, `ChassisProfile`, Tier 1, `docs/hardware`); `INOU0000` AML bridge; `Ingest`/`Analyze`/`Verify` (закреплённые Ghidra/JDK/`iasl`, `cargo-fuzz`, неотключаемая песочница); поатрибутный Evidence Graph `E0..E6` + неизвестное железо = read-only; подписанный `Trusted E6 Registry` (Ed25519, полная `HardwareIdentity`, anti-rollback `registry_epoch`, `revocations.json`); fail-closed при `UnsupportedInstruction`/`UnknownCfgEdge` и неизвестных critical-полях; двухконтурный `Tier 2 IT5571` (`BusAddress`, `QuantumExhausted`, независимый `EcPowerDomain`): Public CI Gate (clean-room 8051 образ) + Local/HIL Release Gate (`UCC_LOCAL_EC_ROM`, сравнение Tier 1/2/HIL).
4. **Физика, Оракул и Корпус багов (6):** Adversarial Plant Envelope (4 величины: `GroundTruth`/`ActuatorCommand`/`ObservedValue`/`EstimatedValue`) + multi-rate causality по timestamped EC events; опциональный `ucc-stand calibrate` по независимым HIL-сессиям (max error, lag, energy, identifiability, OOD); 4-сторонний Independent Safety Oracle (отдельный `IndependentSafetyContract`); сохранение результатов по каждому инварианту + 5-исходный `Verdict`; корпус `bug-reintroduction` (`100%` поимки включённых дефектов `v1.0`); 3-уровневый verification-стек в `tools/Cargo.toml` (`proptest` + `stateright` на PR; точечный `loom` на примитивы `HardwareArbiter`; nightly `cargo-fuzz` + `cargo-mutants` baseline/ratchet с порогом `≥ 85%` на safety-критичных модулях).
5. **Изоляция ОС и Поле (8):** 5 уровней OS-виртуализации (`Trait`, `Isolated ABI` с `udev`/`PnP`, `Full OS VM`, `Driver-in-VM` с реальным `uwcc-rs`/ACPI/IRQ, `HIL`); неотключаемая OS-изоляция (Linux namespaces/Bubblewrap/seccomp/VM, Windows VM/AppContainer/JobObjects, 0 fallback на хост); 0 фейковых `readlink`, 0 `AllowAllAuthorizer` в authz; точные `S0`/`S0ix`/`S3`/`S4`/`S5`/`G3`; отдельный доверенный `HIL Runner` + независимый HIL Gate (D3cold, охлаждение, Windows); opt-in production Black-Box (`≤ 256 KiB`, `SimTrace`, privacy-скраббинг, обработка `TraceGap`); `cargo-vet` + подпись релизов + ограничение доверия к IPC стенда.
6. **Инструменты и Релиз `v1.2.0` (7):** 3 вида Replay с честными гарантиями (bit-exact только в Mode A, семантический/incident replay в Mode B/C); `Version Differential Runner` (`v1.0 ↔ M16` в Mode B); Input Data Plane проверен **до 8000 Hz**; `Ratatui` TUI + интерактивный GUI-стенд + 4-раздельный `Model Coverage`; ровно **2 версионируемые схемы** (`HardwareSpec` + `SimTrace`); kill-критерий пройден на каждой фазе `0..5`; реальные CI-бенчмарки (`ucc-stand bench`), `d15fe00` baseline check и единый реестр `ADR-01..18`.

### 5.2. `UCC v2.0.0 GA` — Полный продуктовый Final DoD (10 направлений)

| Направление | Обязательный критерий приёмки `v2.0.0 GA` |
| --- | --- |
| **Rust GUI (Slint)** | Полный переход на **Rust/Slint (`ADR-14`)**, **полное удаление Qt6** из конечной поставки и зависимостей; подтверждён HIL-тестом на 0 пробуждений D3cold. |
| **Windows GA** | Стабильная аппаратная поддержка (`ADR-06`), Windows SCM-сервис, MSI-инсталлятор, проверяемый апгрейд, даунгрейд и чистое удаление. |
| **Плагины (M17)** | Все 4 рантайма (`WasmRuntime`, `NativeProcess`, `ExternalService`, `Declarative`), подписанные пакеты, изоляция без обхода Plugin API и карантин. |
| **SDK** | Стабильные публичные контракты (`ucc-contracts`), документация, тестовый harness поверх `ucc-stand` и референсные плагины. |
| **Периферия (M18)** | `Device Broker` (`Brokered` vs `Direct Handle` с kill-group отзывом), высокочастотный `Input Data Plane` (до 8000 Hz), планшетные события (`pressure`, `tilt`, `proximity`, `abs`). |
| **Бинды (M18)** | Пользовательские бинды, макросы, слои, профили приложений (с сохранением встроенного `0x00B0` fallback в ядре `uccd`). |
| **Автоматизация (M19)** | Правила `Trigger + Guard -> Action(Lease)`, приоритеты, детерминированная отмена и защита от рекурсивных циклов. |
| **Аппаратная поддержка** | Заявленные платформы AMD, Intel, NVIDIA (включая D3cold HIL) и новые EC-бэкенды (включая ARM/RISC-V SoC через `BusAddress`). |
| **Производительность** | Подтверждённые в CI и на HIL бюджеты CPU, PSS/RSS, энергопотребления (0 Hz idle wakeups) и задержек. |
| **Релиз** | Воспроизводимые подписанные артефакты (`cargo-vet`, Ed25519/Sigstore) и проверенная обратимая миграция с `v1.0`/`v1.2`. |
