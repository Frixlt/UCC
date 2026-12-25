# Целевая архитектура UCC

**Статус — проект решений Architecture Review Board.** Владелец фиксирует полный v1.2 и v2 объём в [реестре](REQUIREMENTS_TRACEABILITY.toml). [Контракты C01–C14](ARCHITECTURE_CONTRACTS.md) задают единственные нормативные формулировки. ADR хранят выбор, альтернативы, статус, связи replaces/amends и ссылки на contract IDs. [Roadmap](FINAL_ROADMAP.md) задаёт порядок и точки остановки.

## Компоненты, зависимости и процессы

```mermaid
flowchart TD
    CLI["ucc-cli, Rust GUI, tray, session agent"] --> CLIENT["ucc-ipc-client"]
    CLIENT --> WIRE["ucc-contracts"]
    DAEMON["uccd: composition + platform IPC"] --> WIRE
    DAEMON --> CORE["ucc-daemon-core: admission, reducers, transactions"]
    DAEMON --> HAL["ucc-hardware / ucc-lighting: execution adapters"]
    DAEMON --> CFG["ucc-config: conversion, journal storage"]
    CORE --> WIRE
    CORE --> DOMAIN["ucc-core: domain types and validation"]
    CFG --> DOMAIN
    HAL --> DOMAIN
    STAND["tools workspace: stand + Rust UI + TUI"] --> CORE
    STAND --> MODELS["ISA, SoC, board, plant, OS fixture"]
    STAND --> ORACLE["independent oracle"]
    STAND --> ANALYSIS["firmware parser workers and analysis"]
    HOST["ucc-extension-host and Device Broker"] --> WIRE
    SDK["public SDK / WIT artifacts"] -. versions wire .-> WIRE
    KERNEL["kernel/uwcc-rs + C shim"] -. UAPI consumed by .-> HAL
```

D-Bus/Named Pipe DTO, schema и errors живут на границе `ucc-contracts` (`ucc-ipc-client` и `ucc-extension-host` на диаграмме выше — целевые/планируемые компоненты `v2.0`). Compatibility adapters разрешают поэтапный перенос клиентов. Production workspace не импортирует tools. Тот же reducer подключается как path dependency в отдельном tools workspace; тестовые feature switches, дополнительные dependencies и graph исключаются из release. Oracle принимает открытый наблюдаемый trace schema и отдельные исходные ограничения, не импортирует production validation, generated constants или estimator plant. Публичный SDK публикует отдельные DTO/WIT+fixtures с dependency и license review. Реализация привилегированного core остаётся private.

```mermaid
flowchart LR
    UI["GUI / CLI / per-session agent"] -->|"OS peer identity"| UCCD["Service uccd"]
    PL["Native, Wasm, ExternalService, declarative data"] -->|"scoped IPC"| HOST["Extension host + bounded session state"]
    HOST -->|"capabilities"| BR["Device broker"]
    HOST -->|"typed, policy-gated commands"| UCCD
    BR -->|"allowed lease"| DEV["Approved peripherals"]
    UCCD -->|"serialized issuing per physical domain"| OS["Linux driver / Windows provider"]
    OS --> EC["EC and physical plant"]
    ARM["Independent board safety authority"] --> EC
    LAB["Stand GUI, TUI"] -->|"bounded trace and scenario IPC"| RUN["Isolated stand / guest / authenticated HIL runner"]
```

Обычный control/safety orchestration делит trust domain service, но аварийная защита имеет независимый исполнительно-физический путь. Safety plane в пользовательском процессе включает latch, admission fence и диагностику. Замыкать тот же hardware channel из отдельного процесса при неизвестном исходе опасно. Quarantine хранится durable и видна в UI. Read/observe capability сохраняется там, где она доказана безопасной.

## M16, ExecutionPorts и StateStore

Сложные переходы — lifecycle, safety, lease/binding, profile saga — чистые переходы над входными событиями с явными effects. Parsing, сериализация DTO, IO и stateless transformations используют обычные функции и адаптеры. Все существенные внешние результаты, таймеры и fault injection пересекают C01/C04/C08. Детерминированный host держит очередь и source clocks. Production исполняет эффекты по локальным очередям доменов, выносит async completion в typed inbox. Runtime принимает clock/messaging/hardware/persistence через узкие порты с отдельным injection point на каждую границу. Один общий сервис локатор вернул бы скрытые зависимости и блокировки.

StateStore — coherent immutable publication с reader epochs, C05. Сначала один writer и короткий state lock. ArcSwap для публикации при измеримом выигрыше, без независимых cross-domain атомарных обновлений. Кэши live IO не участвуют в atomic committed state. LeaseManager хранит intents, expiry, priority и owner отдельно от executor rights. Командный handler не вызывает доменного писателя напрямую. Границы crates проверяют imports, права и unit/API ownership. Размер файла используется как сигнал, cross-domain ownership и outdegree важнее.

HardwareArbiter владеет admission, domain arbitration, lifecycle fencing и P0 latch по C01–C04. Размещение workers следует hardware conflict map. Пять приоритетов допускают коалесцирование диагностики и отдельный контроль задержек. ProfileTxEngine связывает receipts и состояния шагов с журналом, разделяет desired intent, наблюдение и durable commit. LIFO допустим только внутри явно доказанного dependency order. Hardware CAS и универсальная атомарная транзакция остаются за пределами общей Saga. Support matrix включает semantics операций idempotent, verify-only, unknown, irreversible.

Структура `PowerThermalController` подготовлена в `crates/ucc-daemon-core/src/controllers.rs`, а модуль `ThermalPidController` реализован и покрыт unit-тестами в `crates/ucc-daemon-core/src/thermal_pid.rs` (ещё не подключён в `PowerThermalController` / `uccd`). В линейке `v1.3 → v2.0.0 GA` (`V2.THERMAL.PID`) `PowerThermalController` дополняется строго opt-in (`default: false`) замкнутым PI/PID-контуром терморегуляции CPU поверх `SysfsPowercap`/`CpuExecutor` без захвата `uwcc_ec_lock`: динамическое управление `intel-rapl-mmio:0` `PL1`, сжатие `constraint_0_time_window_us` (`1–5 s`) и опциональное поджатие `PL2` при сохранении `intel-rapl:0`/EC в качестве потолка `PL1_profile`; пробуждение по `thermal` netlink (`AF_NETLINK` и `ReadWritePaths=/sys/devices` уже разрешены в `uccd.service`) и тик `250–500 ms` при `T >= T_target - 10 °C` с deadband `|ΔPL1| >= 2 W`, проактивный `PL1` backoff по `0x00c1`, аддитивный feed-forward кулеров/СЖО по `energy_uj` в `CoolingController` строго при активном `fan.useControl == true` (под защитой C03) или для СЖО, мягкий runtime-детект `thermald.service` (`ConflictExternalDaemon`, без `Conflicts=` в unit-файле), runtime-probe с readback в `CapabilityDescriptor` (`Unsupported`/`LockedByFirmware` на AMD/Windows/залоченном BIOS), гарантированный откат в P0 `HardwareArbiter` при `Suspending`/`ShuttingDown`/смене профиля, восстановление baseline из `/run/ucc/` через `ExecStopPost` (`ucc-hardware --restore-rapl`) при `SIGKILL` и калибровка/верификация в `STAND.PLANT` Mode A.

## Linux UAPI и Windows

Protected UAPI проходит feature negotiation и отделяет старые читающие операции от lease-authorized mutators. Единый driver admission охватывает ioctl и другие mutating endpoints, включая shim. Kernel выполняет быстрое закрытие admission и bounded state mediation. Если same-channel Auto способен застрять, гарантируемый fallback требует board safety или независимого сертифицированного контроллера. C03 ведёт гарантию, драйвер сохраняет reference/работу до безопасного завершения. При недостаточном ABI оба направления upgrade/downgrade требуют диагностируемый безопасный режим и доказанное восстановление совместимой парой.

Windows service в Session 0 владеет hardware policy и SCM/power integration, перезапускает изолируемые noncritical worker processes лишь по C01. Per-session agent владеет display/input/BLE-UX, связан с token + logon/session identity. Named Pipe выступает транспортом, роли проверяются на start, I/O завершения контролируются до освобождения buffer. WMI/WinRT OEM маппируются в capability table. Ручное управление требует независимого возврата в безопасный режим. Сначала OEM/EC, затем проверяемый подписанный driver при наличии независимого маршрута. Driver wrapper над тем же непрерываемым WMI обычно сохраняет исходное ограничение. Отсутствие варианта оставляет Windows L6 gate закрытым.

## Стенд и измерения

- **Mode A.** Целочисленный scheduler/tie-break, virtualized Boot/Awake, точное replay/time travel, квоты и diagnostics. Tier 0 — scripted bus, Tier 1 — behavioral SoC/board, Tier 2 — исходный OEM image в ISA VM. Интерфейс ISA/SoC/board не выставляет ширину адресов 8051 наружу. EC и plant соединяются sample/hold и event time (C08–C09).
- **Mode B.** Те же reducers в настоящих workers, Linux/Windows full OS E2E, настоящее IPC, service lifecycle, restart, fault injection. Observed replay и Version Differential Runner. Изоляция VM предпочтительна для driver, PM, ACPI и namespace gaps. Trait/ABI isolation остаются быстрыми тестовыми уровнями. CUSE годится для проверок части ABI; настоящий uwcc-rs в госте требует ACPI namespace / AML, QEMU device model, kernel configuration, исключённый host passthrough. Windows guest проверяет service/IPC/virtual peripheral; производитель WMI и hardware power остаются отдельным HIL.
- **Mode C.** Доверенный runner, bitwise fixture identity, independent instrumentation, аварийное отключение и явные операторские границы. Измеряется реальное устройство. Methods и hardware classes фиксируются в [матрице](FEASIBILITY_AND_PROOF_MATRIX.md).
- **Физика.** Валидируемая RC сеть с positive C/G, монотонный implicit integration, bounded thermal/mechanical fan response, отдельные ambient/power/coupling, battery/PD and liquid cooling, sensor lag/noise/stale/dropout. Calibration, identified parameter ranges и holdout split неизменяемы при оценке. Plant Envelope тестирует допустимый диапазон и корреляции ошибок. Вне области применимости вывод Unknown.
- **Firmware.** Изолированный ingestion хэширует локальные raw images; Analyze сохраняет provenance, unknown edges и unresolved effects. Verify сравнивает доступные наблюдения с независимым corpus. Evidence Graph связывает точное утверждение с артефактами/tuple и ревизией. HardwareSpec генерирует operational bounds и fixtures. E6 подписывается отдельно, с отзывами и re-check. OEM-образы не распространяются через пакет.
- **Управление.** Stand IPC запускает сценарии, предоставляет live/paused/replay диаграммы и результаты oracle в Rust graphical UI и TUI. UI не держит DUT scheduler locks и не вызывает host HAL.

## GUI, плагины, Universal Input

Оба Rust GUI используют один набор сертифицируемых базовых UI-компонентов, раздельные модели данных. `crates/ucc-ui` (`Slint 1.19.1`, `82` `.rs` файла / `20,556` LOC, max `485` LOC, `9,571` `.slint` LOC, max `458` LOC) реализован с намеренным `default = ["gpu-femtovg"]`, **автоматическим software/CPU fallback** и **dGPU battery protection** (`21a08b4d`). Если IME, accessibility, licensing или perf не проходят, первой альтернативой становится Iced с software renderer. Egui оценивается при наличии конкретного CPU-only integration. Toolkit, renderer, driver and compositor имеют отдельные gates. Runtime renderer hint недостаточен для строгого D3cold. **Легаси Qt6 (`ucc-gui/`, `libucc-dbus/`, `CMakeLists.txt`) полностью удалён (commit `4ebc8e10`).** Подсистема локализации user-session клиентов (i18n/l10n) реализована в общем клиентском крейте `crates/ucc-i18n` (ICU4X `2.4`, `6` `.rs` файлов, `1,371` LOC; используется `ucc-ui`, `ucc-desktop-tray` и `ucc-session-agent`, строго без включения в привилегированный `uccd`), строится на едином каталоге строк (`en` как эталонный fallback + полный `ru` + расширяемые локали, plural-формы, переключение языка на лету без рестарта `uccd`, выбор механизма Slint `@tr`/gettext vs Fluent фиксируется на прототипе `F11`) и полностью изолирована от locale-independent wire-контрактов `ucc-contracts`. Declarative plugin UI пропускает typed widget model, ограниченные actions/values, локализованные plain-text подписи с fallback, доступность и attribution. Ни interpreter, ни произвольный UI-модуль не включается в privileged service.

Host поддерживает четыре runtimes из C07 за единым capability interface. Сборка native plugin в process sandbox, appcontainer / broker на Windows, WASI host functions узкие и бюджетированные. Broker всегда владеет capture stream для недоверенного code. Direct Handle имеет отдельную область сертификации как утверждённая расширенная возможность, запасная реализация через revocable proxy handle сохраняет семантику высокоскоростного доступа, а не идентичность OS descriptor. Если владелец требует именно raw handle для класса и confinement недоказуем, его gate остаётся открытым. Device Broker обеспечивает общий механизм объединения нескольких транспортов и USB VID:PID/Bluetooth-адресов любого одного физического устройства (провод, 2.4 GHz донгл, BT) в единый логический `DeviceId` с общими профилями и биндами, а также арбитраж эксклюзивного доступа к интерфейсам управления при наличии любых драйверов ядра/DKMS (включая вендорские HID- и `openrazer`-драйверы) через единую политику сосуществования (прямой `hidraw` при отсутствии/отвязке драйвера vs sysfs/driver-адаптер без гонок). Universal Input поддерживает input/output devices, HID, tablet pressure/tilt/proximity, rebind, focus и lock. Laptop safety actions идут через тот же C06/C01, с разрешённым rate и состоянием rollback. Automation использует прикладной rule evaluator и lease action; попытки циклов прекращаются за bounded causal budget.

## Release, ADR и migration

ADR-01 и ADR-03 сохраняют v1 совместимость. ADR-14 заменяет toolkit decision к cutover, сохраняет политику внешней интеграции оболочек. ADR-02 уступает C01–C05 через ADR-07–11. ADR-04 уточняется C13, ADR-05 C01/C03/C10, ADR-06 Windows target C03/C06/C13. ADR-12 — IPC/versioning, ADR-13 — plugin/security, ADR-15a/b — clocks и stand state, ADR-16 — driver watchdog, ADR-17 — settings migration + durable journal, ADR-18 — evidence/oracle/stand. Назначения ADR-15/16/17 в историческом Roadmap архивируются с migration map. `ADR-15a`, `ADR-15b` и `ADR-16` уже приняты как отдельные файлы в `docs/rust/execution/decisions/`; решения `ADR-07–14` и `ADR-17–18` остаются в статусе `pending` до ратификации; текущие отдельные файлы `01–06` остаются историческим источником.

Release runner строит пакет и immutable manifest из checked SHA, внешние E6/HIL attestations и signature proofs пересекают отдельный promotion gate (`rc-gate` строго fail-closed: `verify_revision=True` + обязательный `ucc-e6-verify`). В `v1.3–v1.5` валидатор `scripts/check_arch_docs.py` (5,235 LOC) декомпозируется либо поэтапно переносится в модульный `crates/xtask` (`arch-check`/`k1-check`). MSRV/target rows относятся к реальному graph каждого пакета. Source reproducibility, signing/timestamp и Windows MSI upgrade описаны раздельно. Migration проводится Strangler Fig с wire compatibility fixtures, atomic config conversion и безопасным rollback при совместимом open-intent state. Старые ABI и конфиг не оживляют revoked capability. Исторические планы и результаты снабжаются явными статусами archived/current/superseded со ссылками на registry. В новой норме K-1 заменяет счётчики проверками schema links, transitions, dependency cycles и exact artifact evidence.
