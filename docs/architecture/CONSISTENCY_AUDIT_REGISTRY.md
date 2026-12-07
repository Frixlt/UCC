# Итоговый реестр заключительного Consistency Audit (ARB v4.4)

Настоящий реестр фиксирует результаты заключительного аудита согласованности архитектурной и миграционной документации на ветке `hardening/v1.0-ga` перед переходом к обязательным feasibility-прототипам (`Stage 1` в [`FINAL_ROADMAP.md`](./FINAL_ROADMAP.md)).

## 1. Нормативная иерархия источников истины (зафиксировано)

| Область | Единственный нормативный источник | Статус |
| :--- | :--- | :--- |
| Семантика и инварианты (`C01–C13`) | [`ARCHITECTURE_CONTRACTS.md`](./ARCHITECTURE_CONTRACTS.md) | **Normative (Locked)** |
| Объём обязательных требований (`75` ID) | [`REQUIREMENTS_TRACEABILITY.toml`](./REQUIREMENTS_TRACEABILITY.toml) | **Normative (Locked)** |
| Стадии и релизные гейты (`Stage 0..7`, `22` гейта `G-*`) | [`FINAL_ROADMAP.md`](./FINAL_ROADMAP.md) | **Normative (Locked)** |
| Матрица экспериментов и доказательств (`F01..F20`) | [`FEASIBILITY_AND_PROOF_MATRIX.md`](./FEASIBILITY_AND_PROOF_MATRIX.md) | **Normative (Locked)** |
| Технологические решения и MSRV | [`TECHNOLOGY_DECISIONS.md`](./TECHNOLOGY_DECISIONS.md) | **Normative (Locked)** |
| Целевая архитектура компонентов | [`TARGET_ARCHITECTURE.md`](./TARGET_ARCHITECTURE.md) | **Normative (Locked)** |
| Операционный обзор и сводка | [`UCC_V1_1_TO_V2_0_MASTER_PLAN.md`](./UCC_V1_1_TO_V2_0_MASTER_PLAN.md), [`docs/rust/MIGRATION_PLAN.md`](../rust/MIGRATION_PLAN.md) | **Executive Summary (подчинены `C01–C13` и `FINAL_ROADMAP.md`)** |
| Исходная спецификация M16 (`v1.1.0`) | [`M16_ARCHITECTURE_PLAN_V1_1.md`](./M16_ARCHITECTURE_PLAN_V1_1.md) | **Historical / Superseded where conflicting** |

## 2. Реестр закрытых замечаний заключительного аудита (пункты 1–9)

| # | Замечание аудита | Выявленное расхождение до фикса | Принятое исправление | Проверка / гейт |
| :--- | :--- | :--- | :--- | :--- |
| **CA-01** | Единственный нормативный источник семантики | `UCC_V1_1_TO_V2_0_MASTER_PLAN.md` содержал конкурирующие дубли семантики `C01–C05`. | `ARCHITECTURE_CONTRACTS.md` закреплён единственным нормативным источником семантики; противоречащие дубли в Master Plan удалены и сведены к ссылкам на `C01–C13`. | `K-1 --mode design` |
| **CA-02** | Расхождения `CLAIM`/`HEARTBEAT`, `cancel_delayed_work_sync`, PM lifecycle и legacy UAPI | В Master Plan и `MIGRATION_PLAN.md` сохранялись флаг `UWCC_HB_CLAIM` внутри `HEARTBEAT`, обязательный `cancel_delayed_work_sync` в `PM_SUSPEND_PREPARE` и заявление о «полной обратной совместимости legacy UAPI». | Приведено в строгое соответствие с `C03`, `ADR-16` и `kernel/uwcc-rs/include/uapi/uwcc.h`: семантически раздельные `CLAIM` (явный handshake с `flags == BIT(0)` вместе с `owner_generation == 0` на open file description с выдачей kernel token) и `HEARTBEAT(seq)` (`flags == 0`) поверх `_IOWR` `UWCC_IOC_HEARTBEAT` (`0x09`) в Phase 0a-Kernel preview UAPI; `K-1` обеспечивает согласованность терминологии в документации (запрет устаревшего токена `UWCC_HB_CLAIM`), не утверждая удаление `flags == BIT(0)` из kernel UAPI; legacy UAPI совместим только для чтения и безопасного `auto`; `cancel_delayed_work_sync` не трактуется как deadline в PM/unload; watchdog закрывает admission без ожидания ACPICA. | `K-1` (согласованность терминологии доков: запрет `UWCC_HB_CLAIM`) + `G-LINUX-FAN` |
| **CA-03** | Универсальный `read-before-compensate` fallback | Master Plan §2.1 и §2.3 разрешали базовый `read-before-compensate` fallback на всех бэкендах при отсутствии `UWCC_IOC_EC_CAS`. | Универсальный fallback исключён (`C04`): compare-write против firmware допустим только с подтверждённым примитивом, сериализованный check-and-write — только для доказуемо UCC-owned ресурсов без автономной мутации firmware. | `K-1` (запрет формулировок fallback) + `G-JOURNAL` |
| **CA-04** | `floor(T)` в критериях Windows fan safety | Master Plan §2.3 и §5.1 перечисляли температурный нижний порог `floor(T)` как вариант Windows fan safety. | `floor(T)` полностью удалён (`C03` / `G-WIN-FAN`): в preview/v1.2 действует fail-closed (`Err(PlatformError::Unsupported)`, `fan_control == false`); в Windows GA требуется HIL-подтверждённый независимый bounded auto fallback (OEM/EC или драйвер). | `K-1` (запрет `floor(T)`) + `G-WIN-FAN` |
| **CA-05** | Единственный нормативный roadmap и проверка всех gate IDs | Master Plan и `MIGRATION_PLAN.md` ссылались на 15 несуществующих gate IDs (`G-KERNEL-SAFETY`, `G-FENCING`, `G-PLUGINS`, `G-WINDOWS-GA` и др.), расходящихся с `FINAL_ROADMAP.md`. | `FINAL_ROADMAP.md` закреплён единственным нормативным roadmap; все ссылки в Master Plan и `MIGRATION_PLAN.md` переведены на точные `22` gate IDs из `FINAL_ROADMAP.md`. | `K-1` (`_check_gate_references_text`) |
| **CA-06** | Усиление `K-1` на целостность графа требований | `check_arch_docs.py` проверял лишь минимальное число строк TOML, не блокируя удаление конкретного ID, подмену gate/contract ID, циклы и зависимости `1.2.0 → 2.0.0`. | В `scripts/check_arch_docs.py` зафиксированы все `75` `APPROVED_REQUIREMENT_IDS` (baseline `74` + `V2.THERMAL.PID`), валидация `invariants` (`C01–C13`), `gate` (`FINAL_ROADMAP.md`), `dependencies`, отсутствие циклов (DAG) и запрет межрелизных зависимостей `1.2.0 → 2.0.0`. | `K-1 --mode design` + `tests/test_arch_docs.py` |
| **CA-07** | Разделение проверки проекта документации и реального release evidence gate | Одна проверка смешивала структурную целостность документации и готовность релиза. | В `scripts/check_arch_docs.py` разделены `--mode design` (структурная согласованность) и `--mode release-gate --target-release <1.2.0\|2.0.0>` (строгий гейт `BLOCKED` для `open`/`required`/фиктивного или doc-only evidence; исходно требовались 40-символьный SHA / `sha256:`, с `phase3/v1.2.0` по [`RFC_E6_HYBRID_PQC_SIGNATURES.md`](./RFC_E6_HYBRID_PQC_SIGNATURES.md) голые 40-символьные SHA-строки запрещены и заменены обязательной криптографической проверкой подписанных `evidence:<path>.evidence.json`). | `K-1 --mode release-gate` (`BLOCKED` до реальных доказательств) |
| **CA-08** | Negative tests для блокировки деградации | Отсутствовали регрессионные тесты на удаление требования, подмену gate ID, циклы/межрелизные зависимости и фиктивное evidence. | Добавлены negative tests в `tests/test_arch_docs.py`, доказывающие отказ при удалении `STAND.TIER2`, подмене `G-FAKE-GATE`, цикле/зависимости `1.2.0 → 2.0.0` и doc-only/placeholder evidence. | `tests/test_arch_docs.py` |
| **CA-09** | Реестр замечаний и точные SHA доказательств | Требовалась единая фиксация результатов аудита и базовых SHA перед переходом к feasibility-прототипам. | Создан настоящий реестр `CONSISTENCY_AUDIT_REGISTRY.md` с точными SHA ветки `hardening/v1.0-ga`. | `K-1` (обязательный файл в `MANDATORY_FILES`) |

## 3. Точные SHA доказательств (`hardening/v1.0-ga`)

| Коммит (полный SHA) | Короткий SHA | Зафиксированное доказательство |
| :--- | :--- | :--- |
| `d21f5fa0bea5839b1c2a73b650f8a546dffa6625` | `d21f5fa` | Базовый срез Master Plan v4.3 и первичный валидатор `K-1` (исходный объект внешнего аудита). |
| `e46bfb7584cc36dfe7ff68ba95b027bc1222b181` | `e46bfb7` | Подготовка `v1.0.0-rc2`: 8/8 манифестов, очистка BLE MAC, заметки релиза `1.0.0-rc2`, `130/7` D-Bus, `401/401` SPDX. |
| `d0192eed0b77296a3e7fc6d4d4fe24135aa78b8e` | `d0192ee` | Синхронизация документации репозитория Агентом 1 (исторический SHA перебазированной/удалённой ветки `hardening/v1.0-agent1`). |
| `62d6dca4a10fd6f562a1d37f4ece4c64f44a690e` | `62d6dca` | Интеграция канонического пакета ARB (`C01–C13`, `74` требования, `FINAL_ROADMAP`, `FEASIBILITY_AND_PROOF_MATRIX`), закрытие обоих `K-1` false-greens. |
| `ae3418246f037ef22d42e7fd2b134acd04760a06` | `ae34182` | Интеграция 24 непересекающихся файлов документации Агента 1 в `hardening/v1.0-ga`. |

## 4. Статус гейтов на момент фиксации архитектуры

- **Design consistency (`scripts/check_arch_docs.py --mode design`):** **OK** (все `75` требований, включая `V2.THERMAL.PID`, `13` контрактов `C01–C13`, `22` гейта `FINAL_ROADMAP.md`, `0` циклов, `0` запрещённых противоречий).
- **Release evidence gate (`scripts/check_arch_docs.py --mode release-gate --target-release 1.2.0` / `2.0.0`):** **BLOCKED** (ожидаемо: все `75` требований имеют `status = "open"`, `evidence_status = "required"` до выполнения обязательных feasibility-прототипов `Stage 1` и последующих этапов `FINAL_ROADMAP.md`).
