# ADR-15b: `tools/Cargo.toml`, `SimRuntime`, численный детерминизм (`libm` / `BackwardEuler`) и канонический `WorldSnapshot`

- **Статус:** Принято (Accepted) — обязательный гейт старта `Phase 0a-Clock` (`v1.1.0-pre.1`), блокирует PR в `tools/Cargo.toml`.
- **Дата:** 2026-12-03
- **Ветка / Baseline:** `release/v1.1.0` (`61c550f`)
- **Нормативные контракты:** [`C08`](../../../architecture/ARCHITECTURE_CONTRACTS.md#c08--scheduler-время-и-причинность), [`C09`](../../../architecture/ARCHITECTURE_CONTRACTS.md#c09--checkpoint-replay-и-time-travel), [`C11`](../../../architecture/ARCHITECTURE_CONTRACTS.md#c11--oracle-fault-injection-и-differential)
- **Связанные гейты:** `G-NUM`, `G-SIM`, `G-PLANT`, `G-ORACLE` ([`FINAL_ROADMAP.md`](../../../architecture/FINAL_ROADMAP.md))
- **Связи с ADR:** парный документ к [`ADR-15a`](./ADR-15a-clock-boot-id-and-execution-ports.md); опирается на [`TECHNOLOGY_DECISIONS.md`](../../../architecture/TECHNOLOGY_DECISIONS.md).

## Контекст

1. Целевой Simulation Stand к `UCC v1.2.0 GA` обязан воспроизводить баги побитово-детерминированно в `Mode A` (включая time-travel / branch-from-snapshot и кросс-архитектурный прогон на `x86_64` и `aarch64`), одновременно сохраняя жёсткое требование владельца: **0 накладных расходов и 0 sim/verification-зависимостей в production-бинарниках и root `Cargo.lock`**.
2. Использование стандартного `libm` хоста (glibc vs musl vs MSVC), инструкций FMA (`+fma` / `-C target-cpu=native`), недетерминированного `std::collections::HashMap` (`RandomState`) и неконтролируемых численных солверов приводит к расхождению трасс между `x86_64` и `aarch64` и к ложным срабатываниям golden-тестов.
3. Без канонического атомарного снимка мира (`WorldSnapshot`) с криптографическим дайджестом невозможно гарантировать, что ветвление из чекпоинта (`restore()`) совпадает побитово с непрерывным прогоном от `t = 0`.

## Решение

### 1. Изолированный workspace `tools/Cargo.toml`

Весь стек симуляции, формальной верификации, фаззинга и стендовых утилит выносится в отдельный Cargo workspace **`tools/Cargo.toml`** со своим `tools/Cargo.lock`:
- **Инвариант `0` sim-зависимостей в root `Cargo.lock`:** корневой `Cargo.toml` никогда не импортирует крейты из `tools/`.
- Production reducers (`ucc-core`, затем `ucc-daemon-core`) подключаются в `tools/` как локальные `path`-зависимости; тестовые/симуляционные feature-флаги не попадают в release-граф.
- **Трёхуровневый verification-стек внутри `tools/Cargo.toml`:**
  - *Уровень 1 (каждый PR):* `proptest` (`≥ 512` кейсов/свойство, с сохранением и коммитом `proptest-regressions` в `tools/`; `FileFailurePersistence::Off` допускается только в read-only `PKGBUILD` `check()`) и `stateright` (`100%` покрытие переходов FSM + каждый инвариант убивается ≥ 1 мутантом FSM, порог `≥ 6`/`5` инвариантов, глубина `≥ 10`/`8`, `≥ 5 000`/`2 500` состояний и witness-достижимость).
  - *Уровень 2 (с `HardwareArbiter` в Phase 3A):* точечный `loom` на примитивы синхронизации (bounded queues, `P0` preemption, `Ownership` fencing).
  - *Уровень 3 (nightly/weekly):* `cargo-fuzz` (5–10 мин) и `cargo-mutants` по правилу baseline → ratchet (`≥ 85%` на safety-критичных модулях `validation.rs`, `ProfileTxEngine`, `ucc-config`).

### 2. `SimRuntime` и причинность Multi-Rate Simulation (`C08`)

`SimRuntime` реализует детерминированный discrete-event scheduler для `Mode A`:
- **Тотальный порядок событий:** каждое событие упорядочивается ключом `(t, phase, microstep, source_id, seq)` с целыми проверяемыми тиками (`tick`); `seq` закреплён за `(source_id, incarnation)`.
- **Causal frontier:** ключ нового события обязан лежать строго после текущего causal frontier; уже закрытая фаза повторно не открывается. Retro-события отклоняются либо явно перепланируются на следующий разрешённый тик по контракту типа. При превышении лимита same-time transitions фиксируется диагностический изолированный отказ.
- **Multi-rate causality (EC ↔ Physical Plant):**
  - модель EC возвращает `StepOutcome::QuantumExhausted` вместе с `Vec<TimestampedActuatorEvent { boot_ns, change }>`;
  - Physical Plant разбивает шаг интегрирования по каждой метке `boot_ns`;
  - изменения управляющего сигнала отражаются в plant только после фазовой границы; CPU/EC и сенсоры читают прошлое/текущее опубликованное значение;
  - независимый `EcPowerDomain` продолжает тикать в `S0ix`/`S3` по `BootClock`.
- **Детерминированные RNG-потоки:** на этапе Phase 1 offline baseline реализован самодостаточный pure-Rust детерминированный PRNG с domain separation по стабильным `label`/`ID` (`tools/ucc-sim-runtime/src/math.rs`, SplitMix64/ChaCha-совместимый поток, 0 внешних сетевых зависимостей); в Phase 2+ допускается переход на закреплённый крейт `rand_chacha` с сохранением тестовых векторов. CLI/UI не влияют на порядок событий и потребление RNG.
- **Разделение режимов (`C08`):** `Mode A` гарантирует bit-exact воспроизводимость в рамках зафиксированного профиля/target/toolchain; `Mode B` фиксирует наблюдённый порядок и частичный happens-before; `Mode C` (HIL) измеряет реальные физические распределения и неопределённость.

### 3. Профиль компиляции `[profile.sim-mode-a]` и запрет недетерминированных коллекций

В `tools/Cargo.toml` закрепляется обязательный профиль для всех bit-exact прогонов Mode A:

```toml
[profile.sim-mode-a]
inherits = "dev"
opt-level = 2
codegen-units = 1
lto = false
```

- **Явные запреты codegen:** запрещены `-C target-cpu=native`, `+fma`, `fast-math` и любые флаги, меняющие порядок ассоциативности/округления IEEE 754 между `x86_64` и `aarch64`.
- **Политика `NaN` / `-0.0` / subnormals (`C08`):** каноническая нормализация `-0.0 → +0.0` и единый канонический quiet-`NaN` при сериализации; появление `NaN`/`Inf` в шаге солвера считается ошибкой инфраструктуры, а не валидным состоянием модели.
- **Запрет `HashMap`/`HashSet` через Clippy:** в `tools/clippy.toml` (и в `tools/Cargo.toml` lints) активируется правило **`clippy::disallowed_types`**, запрещающее `std::collections::HashMap` и `std::collections::HashSet` (использующие случайный `RandomState`) во всех sim-крейтах. Вместо них применяются `std::collections::BTreeMap` / `BTreeSet` либо явно проверенный детерминированный хешер с фиксированным seed.

### 4. Детерминированная математика: `libm` и `BackwardEuler`

- **Трансцендентные функции:** все вызовы `exp`, `pow`, `ln` и родственных трансцендентных операций в моделях plant/EC выполняются **исключительно через pure-Rust реализацию** без обращения к системной `glibc`/`MSVC` `libm` (в Phase 1 offline baseline — через pure-Rust IEEE-754 модуль `tools/ucc-sim-runtime/src/math.rs` с `canonicalize_f64`; в Phase 2+ возможна замена на закреплённый крейт `libm` без изменения контракта `C08`).
- **Неявный интегратор `BackwardEuler`:**
  - `abs_tol = 1e-9`
  - `rel_tol = 1e-9`
  - `max_iters = 32`
- **Обработка отказов солвера:** при несходимости за `max_iters = 32`, либо при возникновении `NaN` или `Inf`, `SimRuntime` немедленно останавливает шаг и возвращает **`Verdict::InfrastructureError { reason: SolverNonConvergence }`** (без тихого зажимания или продолжения симуляции).
- **Отчётность по точности:** в отчёт `Model Coverage` записывается метрика `numerical_fidelity.libm_vs_glibc_ulp`, сравнивающая расхождение с референсной реализацией.

### 5. Канонический `WorldSnapshot` (`C09`)

Атомарный чекпоинт `Mode A` формируется строго на границе durable frontier и состоит из **8 обязательных секций**:

| # | Секция `WorldSnapshot` | Содержимое |
| :-: | :--- | :--- |
| 1 | `hardware_state` | Состояние модели EC/SoC/board, регистры, MMIO/IRQ буферы, plant outputs, PWM, `EcPowerDomain`, остаток цикла EC и ISR |
| 2 | `controller_state` | Состояния всех чистых `Controller` FSM, `WriteState`, `Desired`/`Applied`/`Observed`, `Degraded`-флаги |
| 3 | `scheduler_state` | `SimClock` (`Awake`/`Boot`/`Calendar`), очередь событий `(t, phase, microstep, source_id, seq)`, таймеры, счётчики RNG |
| 4 | `execution_state` | Pending effect descriptors, очереди `ExecutionPorts`, `leases` и `owner_generation`, виртуальный IPC |
| 5 | `persistence_state` | Виртуальный диск, `TxJournal`, `durability`-маркеры, `settings.json`, `registry_epoch` |
| 6 | `fault_state` | Активные и запланированные сценарии `FaultEngine`, их счётчики и состояния триггеров |
| 7 | `session_state` | Состояние клиентских/сессионных подключений, виртуального ввода и подписок |
| 8 | `oracle_state` | Состояние 4-стороннего оракула, буферы наблюдений, накопленные witness/violation и `TraceGap` |

- **Кодирование и целостность:** в Phase 1 offline baseline используется канонический компактный UTF-8 JSON с детерминированным порядком ключей (`BTreeMap`, без `HashMap`) и встроенным pure-Rust контрольным дайджестом **`SHA-256`** (`tools/ucc-sim-runtime/src/math.rs`), покрывающим версию схемы, идентичность сценария и все 8 секций в каноническом порядке (в Phase 2+ возможен апгрейд на компактное каноническое бинарное кодирование + `sha2` без нарушения `C09`). Квоты на размер и глубину проверяются **до аллокации** при десериализации (`C09`).
- **Несерилизуемые эффекты:** `Future` и потоки ОС представлены исключительно через explicit effect protocol; при наличии несерилизуемого эффекта checkpoint ожидает барьер либо отклоняется.
- **Точное восстановление `SimClock` в Mode A:** вызов `SimRuntime::restore(snapshot)` создаёт **новый экземпляр `SimRuntime`**, в котором **`SimClock` восстанавливается точно из `scheduler_state`**, обеспечивая побитовую эквивалентность ветвления и прямого прогона. Запрет отката монотонных часов назад относится исключительно к реальным часам хоста (`RealClock`), а не к новому экземпляру `SimRuntime`.
- **`TraceGap`:** любая потеря трассы немедленно прекращает точный replay с точки потери и фиксируется в вердикте (`C09`, `C11`).

### 6. Кросс-архитектурный `x86_64` / `aarch64` golden-test

- В CI запускается один и тот же детерминированный сценарий (фиксированный seed, профиль `[profile.sim-mode-a]`, закреплённые toolchain/target pairs) на двух нативных раннерах: `ubuntu-24.04` (`x86_64`) и `ubuntu-24.04-arm` (`aarch64`).
- Критерий прохождения гейта `G-NUM` (`F06`):
  1. побитовое совпадение `SHA-256` итогового `WorldSnapshot` между `x86_64` и `aarch64`;
  2. побитовое совпадение `SHA-256` при `branch-from-snapshot` на каждой фазовой границе относительно непрерывного прогона;
  3. негативные тесты на неподдержанную версию схемы, усечённый/oversize вход и `SolverNonConvergence`.

## Последствия

- Production-сборка `uccd`, `ucc-cli`, `ucc-desktop`, `ucc-session-agent` и `kernel/uwcc-rs` не получает ни одной зависимости из `tools/Cargo.toml`.
- Разработчики sim-крейтов обязаны соблюдать ограничения `[profile.sim-mode-a]`, `libm` и `BTreeMap`/`BTreeSet` (автоматически контролируется `clippy::disallowed_types` и кросс-арх CI).
- Любое расхождение численной воспроизводимости между `x86_64` и `aarch64` обнаруживается на этапе PR до слияния, а не при отладке полевых багов.

## Критерии приёмки и верификация

1. `Cargo.lock` в корне репозитория содержит **0** зависимостей `proptest`, `stateright`, `loom`, `libm`, `rand_chacha`, `ratatui` и иных sim-крейтов.
2. `cargo clippy --manifest-path tools/Cargo.toml` блокирует любое использование `std::collections::HashMap` и `std::collections::HashSet` в sim-крейтах.
3. Кросс-архитектурный golden-test `x86_64` ↔ `aarch64` подтверждает побитовое совпадение `SHA-256` `WorldSnapshot` и ветвления из чекпоинта (`G-NUM`).
4. Тесты `BackwardEuler` подтверждают сходимость в пределах `abs_tol = 1e-9`, `rel_tol = 1e-9`, `max_iters = 32` и возврат `Verdict::InfrastructureError { reason: SolverNonConvergence }` при искусственном расхождении / `NaN` / `Inf`.
