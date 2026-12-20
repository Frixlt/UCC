# ADR-16: Kernel Dead-Man Switch (`kernel/uwcc-rs`), Windows Fail-Closed Preview и 5 уровней OS-изоляции

- **Статус:** Принято (Accepted) — обязательный гейт старта `Phase 0a-Kernel` (`v1.1.0-pre.1`), блокирует PR в `kernel/uwcc-rs/src/acpi_shim.c`, `kernel/uwcc-rs/src/uwcc_rs.rs` и `kernel/uwcc-rs/include/uapi/uwcc.h`.
- **Дата:** 2026-12-03
- **Ветка / Baseline:** `release/v1.1.0` (`61c550f`)
- **Нормативные контракты:** [`C01`](../../../architecture/ARCHITECTURE_CONTRACTS.md#c01--владение-и-fencing), [`C02`](../../../architecture/ARCHITECTURE_CONTRACTS.md#c02--жизненный-цикл-приоритеты-liveness), [`C03`](../../../architecture/ARCHITECTURE_CONTRACTS.md#c03--dead-man-и-автономная-безопасность), [`C04`](../../../architecture/ARCHITECTURE_CONTRACTS.md#c04--ревизии-эффекты-исходы), [`C07`](../../../architecture/ARCHITECTURE_CONTRACTS.md#c07--изоляция-плагины-и-доверие)
- **Связанные гейты:** `G-LINUX-FAN`, `G-WIN-FAN`, `G-WIN-L6`, `G-LINUX-VM`, `G-WIN-VM`, `G-HIL` ([`FINAL_ROADMAP.md`](../../../architecture/FINAL_ROADMAP.md))
- **Связи с ADR:** уточняет [`ADR-05`](./ADR-05-uwcc-platform-backend.md) и [`ADR-06`](./ADR-06-windows-port-architecture.md) по контрактам `C01–C04`, `C07`.

## Контекст

1. В `hardening/v1.0-ga` (`kernel/uwcc-rs/src/acpi_shim.c` и `kernel/uwcc-rs/include/uapi/uwcc.h`) уже реализованы ioctl `0x01..0x08` (`UWCC_FLAG_HAS_EC`..`UWCC_FLAG_GPU_POWER_EIGHTH_WATTS`, `BIT(0)..BIT(8)`), учёт `ctx->fan_touched` / `uwcc_fan_writers`, а также возврат вентиляторов в `auto` (`0x07C6 BIT(2)` + `0x0751 BIT(7|6)`) при `uwcc_dev_release()`, `PM_SUSPEND_PREPARE`, `uwcc_reboot_notify()` и `UwccModule::drop()`.
2. Однако закрытие файлового дескриптора не защищает ноутбук, если `uccd` завис в бесконечном цикле, ушёл в deadlock/D-state или потерял актуальность датчиков температуры, **удерживая `/dev/uwcc` открытым**, либо передал унаследованный `fd` дочернему процессу без `O_CLOEXEC`.
3. На Windows текущий бэкенд (`windows_wmi.rs` поверх `wmiacpi.sys` / `AcpiTest_MULong`) не имеет независимого watchdog-контура, способного гарантированно вернуть вентиляторы в `auto` при зависании/убийстве процесса или уходе в `S0ix`.
4. Для доказательной проверки драйвера, UAPI, PM-цикла, плагинов и недоверенных прошивок требуется чёткая 5-уровневая модель OS-изоляции без утечек на хост.

## Решение

### 1. Дельта Kernel Dead-Man Switch в `kernel/uwcc-rs` (`C03`)

#### 1.1. Расширение UAPI (`kernel/uwcc-rs/include/uapi/uwcc.h`) и разделение `CLAIM` / `HEARTBEAT`

Добавляются новый capability-флаг и защищённый ioctl-контур:
- **`UWCC_FLAG_HAS_DEADMAN`** = `(1U << 9)` (`BIT(9)`) и **`UWCC_FLAG_HAS_DEADMAN_TOKEN`** = `(1U << 10)` (`BIT(10)`) в `struct uwcc_info.flags`.
- **`UWCC_IOC_HEARTBEAT`** = `_IOWR(UWCC_IOCTL_MAGIC, 0x09, struct uwcc_heartbeat)` (Phase 0a-Kernel preview UAPI, размер `24` байта, выравнивание `8`) с полями:
  - `seq: __u64` — строго монотонный номер подтверждённого цикла контроля (`tick_fans_once`, включая свежесть датчиков температуры в пределах age budget и отсутствие unresolved опасной записи);
  - `owner_generation: __u64` — строго монотонный идентификатор владения, выдаваемый ядром через `_IOWR` (`>= 1`, привязан к конкретному open file description `ctx`): при `CLAIM` (`flags == BIT(0)`) клиент обязан передать `owner_generation == 0`, а ядро возвращает выданный монотонный токен в этом же поле;
  - `timeout_ms: __u32` — запрашиваемый бюджет lease (`0` → `15_000` мс по умолчанию, допустимый диапазон `5_000..=30_000` мс);
  - `flags: __u32` — управляющие флаги (`0` для регулярного `HEARTBEAT`; `BIT(0)` для явного `CLAIM` handshake в Phase 0a-Kernel preview; остальные биты отклоняются с `-EINVAL`).
- **Нормативное разграничение `CLAIM` и `HEARTBEAT` (`C03`, `CA-02`):** операции захвата владения (`CLAIM`) и продления lease (`HEARTBEAT`) строго разделены семантически на уровне автомата ядра (и в Phase 3A GA могут быть дополнительно разнесены по отдельным ioctl-кодам рядом с `UWCC_IOC_EC_CAS` без изменения контракта `C03`):
  1. **`CLAIM`** (явный `CLAIM` handshake с `flags == BIT(0)` и входным `owner_generation == 0`) допустим **только** на open file description с правами `FMODE_WRITE + CAP_SYS_ADMIN` при отсутствии `restore_pending`/`suspending`/`shutting_down` и не занятом активном владельце; ядро выделяет строго монотонный `owner_generation >= 1` и возвращает его вызывающему через `_IOWR`. Повторный `CLAIM` на уже занятом домене или при `restore_pending` отклоняется (`-EBUSY` / `-EAGAIN`).
  2. **`HEARTBEAT`** (`flags == 0`) валиден **исключительно** на активном open file description при точном совпадении `owner_generation`, неистёкшем дедлайне, сброшенном `tripped` и строго возрастающем `seq > last_seq`; `HEARTBEAT` никогда не выполняет неявный захват владения и никогда не сбрасывает `tripped`.
  3. Каждая опасная запись в регистры ручного управления вентиляторами авторизуется в последней проверяемой точке по активному `owner_generation` и неистёкшему lease.
- **Отложенный `UWCC_IOC_EC_CAS`:** ioctl **`UWCC_IOC_EC_CAS` (`0x0A`)** и флаг **`UWCC_FLAG_HAS_CAS` (`BIT(11)`)** (`BIT(10)` занят `UWCC_FLAG_HAS_DEADMAN_TOKEN`) **отложены в Phase 3A** (`v1.1.6`) и не входят в дельту Phase 0a-Kernel. В соответствии с `C04` compare-write против firmware допустим только при подтверждённой семантике примитива, без универсального fallback на сериализованный read-before-compensate для firmware-shared ресурсов.

#### 1.2. Границы legacy UAPI и fail-closed при старом DKMS (`C03`)

- **Legacy UAPI совместим исключительно для чтения и подтверждённого безопасного `auto`.** Старый клиент (`uccd` v1.0) не может обходить защищённый контур ручного управления вентиляторами.
- **Fail-closed при старом DKMS:** если `UWCC_IOC_GET_INFO` не выставляет `UWCC_FLAG_HAS_DEADMAN_TOKEN` (`BIT(10)`) (модуль намеренно не выставляет устаревший `BIT(9)` `UWCC_FLAG_HAS_DEADMAN`) или `UWCC_IOC_HEARTBEAT` возвращает `-ENOTTY`, `uccd` переходит в fail-closed: **запрещает ручной режим вентиляторов** (оставляя EC в `auto`) и публикует явную причину в `ucc-cli status`, `GetDriverHealthJSON` и `ucc-gui`.
- **Бюджет таймаута `T_deadman`:** вместо эвристики `t_thermal / 3` применяется строгое неравенство безопасности, проверяемое на HIL для конкретного hardware/firmware tuple:
  $$T_{\text{deadman}} + \text{latency\_to\_safe} + \text{uncertainty} < \text{thermal\_margin}$$

#### 1.3. Неблокирующий `Tripped` latch, `mutex_trylock` и backoff-ретраи (`C02`, `C03`)

- **Неблокирующий `Tripped` latch:** при истечении `timeout_ms` или отсутствии прогресса `seq` watchdog-таймер немедленно (без ожидания ACPICA и `uwcc_ec_lock`) закрывает admission для ручных записей и переводит защёлку в состояние **`Tripped` / `RestorePending`**.
- **Попытка восстановления без deadlock:** обработчик восстановления пытается захватить `uwcc_ec_lock` через **`mutex_trylock(&uwcc_ec_lock)`**; при успешном захвате выполняет `uwcc_acpi_restore_fan_auto()` и переводит состояние в `VerifiedAuto` (сохраняя `Tripped` до нового `CLAIM`).
- **Ступенчатый retry при контеншне:** если `uwcc_ec_lock` занят зависшим или долгим AML-вызовом, обработчик **не блокируется**, а перепланирует повторную попытку по лестнице **`100ms → 250ms → 500ms → 1s`** (далее с шагом `1s` до успеха, `PM_SUSPEND_PREPARE` или выгрузки).
- **Честная граница гарантий (`C03`):** fallback, использующий тот же ACPI transport (`uwcc_ec_lock`), классифицируется как **`best-effort`**. Физический предел безопасности при полном зависании хоста/ACPICA обеспечивается автономной watchdog/thermal-защитой EC (аппаратный флаг `0x07C5 BIT(4)`), подтверждаемой на HIL (`G-LINUX-FAN` / `G-HIL`).

#### 1.4. PM / Unload drain и гигиена файловых дескрипторов (`O_CLOEXEC`)

- **`PM_SUSPEND_PREPARE` и выгрузка модуля (`C02`, `C03`):**
  - запрещают новые callbacks, `CLAIM`, `HEARTBEAT` и rearm таймера до завершения drain;
  - **`cancel_delayed_work_sync` не задаёт deadline** и **не используется** как блокирующий гарант в пути suspend при потенциально зависшем ACPICA (во избежание deadlock в `PM_SUSPEND_PREPARE`);
  - выгрузка модуля (`exit` / `drop`) не освобождает разделяемую память, пока жив любой callback, обращающийся к ней.
- **`PM_POST_SUSPEND`:** выполняется сброс кэша `hwmon` без автоматического перевзвода ручного режима; снятие `Tripped` и повторный `ManualArmed` возможны только через новый `CLAIM` после завершения `Resume Reconciliation` (`ADR-15a`).
- **Гигиена `fd` (`O_CLOEXEC`):** все `OpenOptions` в `uapi.rs`, `wmi_events.rs` и `ioctl.rs` обязаны открывать `/dev/uwcc` и сопутствующие дескрипторы с `libc::O_CLOEXEC`, что проверяется автоматическим тестом `fcntl(F_GETFD) & FD_CLOEXEC != 0`. Дублирование дескриптора (`dup`/`fork`/`SCM_RIGHTS`) может продлить жизнь file context, но **никогда не продлевает lease** (`C03`).
- Генерируемый `validation_gen.rs` коммитится в `kernel/uwcc-rs/src/` с CI zero-diff гейтом для воспроизводимой сборки DKMS.

### 2. Windows Fail-Closed Preview (`M16.WIN-PREVIEW-SAFETY` / `G-WIN-FAN`)

- В соответствии с `C03` и `CA-04` программные полумеры (такие как нижний температурный порог или полагание на перезапуск SCM/helper) **исключены** из критериев безопасности ручного управления вентиляторами на Windows.
- **В preview / `v1.2.0` (`M16.WIN-PREVIEW-SAFETY`):** `WindowsWmiEcBackend` (`windows_wmi.rs`) переводится на явный **fail-closed**:
  - `set_fan_speed_percent()` возвращает `Err(PlatformError::Unsupported)`;
  - `CapabilityDescriptor` явно репортит `fan_control == false`.
- **Для Windows GA (`G-WIN-FAN` / `G-WIN-L6`, `v2.0.0`):** требуется HIL-подтверждённый независимый bounded auto fallback из допустимого manual-режима при hang, kill и `S0ix` (сначала квалифицируется OEM/EC watchdog, при его отсутствии — подписанный драйвер с независимым путём актуации; helper/SCM restart считается только best-effort).

### 3. Пять уровней OS-изоляции (Linux и Windows)

Для верификации стенда, драйвера, плагинов и парсеров прошивок закрепляется строгая 5-уровневая иерархия изоляции (0 fallback на хост, `C07`):

| Уровень | Название | Реализация (Linux / Windows) | Назначение и границы |
| :-: | :--- | :--- | :--- |
| **Layer 0** | **In-Process Trait / Port Injection** | `SimRuntime` Mode A (`ExecutionPorts`, `Clock`) | Быстрые bit-exact тесты контроллеров, `stateright`, `proptest`, `FaultEngine` (`G-SIM`, `G-NUM`) |
| **Layer 1** | **Process Sandbox** | Linux: `Bubblewrap` (`0.13.1`) + `seccomp` + user/net/mount namespaces; Windows: `AppContainer` + `JobObject` + SDDL/SACL (`S:(ML;;NW;;;ME)`) | Неотключаемая песочница для `ucc-fw-ingest`, `Ghidra`/`iasl` и плагинов M17 (`ucc-plugin-runner`, Wasmtime worker); 0 доступа к сети и реальным устройствам |
| **Layer 2** | **Isolated ABI** | Linux: `CUSE`/`FUSE` (`libfuse 3.18.3`), виртуальные `udev`/sysfs; Windows: изолированные Named Pipe / виртуальные HID fixtures | Проверка сериализации UAPI, `O_CLOEXEC`, прав, framing и парсинга ABI без реального ядра/ACPI |
| **Layer 3** | **OS / VM Isolation** | Linux: QEMU/KVM (или TCG) guest с нативными D-Bus/Polkit/systemd; Windows: MSVC guest VM с Session 0 SCM, реальными токенами и Named Pipe | Полный OS E2E в `Mode B`, проверка `Version Differential Runner`, 0 утечек на хост (`G-WIN-VM`) |
| **Layer 4** | **`Driver-in-VM`** | QEMU/KVM Linux guest с реальным release-модулем `uwcc-rs`, сгенерированным двухконтурным `INOU0000` AML и виртуальным EC/QTest (без host passthrough) | Проверка реального `probe`, `ioctl`, `Tripped` latch, `PM_SUSPEND_PREPARE`, WMI ring buffer и негативных сценариев (`G-LINUX-VM`, `G-LINUX-FAN`) |

*(Реальное оборудование `N133MRO62` и независимые физические измерения тахометра/температуры/питания образуют отдельный контур **Mode C HIL**, `G-HIL`.)*

## Последствия

- Устраняется критический вектор перегрева при зависании `uccd` с открытым `/dev/uwcc` и исключается deadlock в `PM_SUSPEND_PREPARE` при зависшем ACPICA.
- Несовместимая пара `uccd` ↔ старый DKMS `uwcc-rs` и preview-сборка Windows честно уходят в fail-closed (`auto` / `Unsupported`) вместо тихого опасного управления вентиляторами.
- `UWCC_IOC_EC_CAS` не перегружает Phase 0a-Kernel и внедряется в Phase 3A вместе с `ProfileTxEngine` и полным `HardwareArbiter<E>`.
- Пять уровней OS-изоляции дают воспроизводимую матрицу проверки от миллисекундных Mode A тестов до реального модуля ядра в VM без риска для хост-системы разработчика.

## Критерии приёмки и верификация

1. `no_std` тесты `validation.rs`, ABI-тесты `UWCC_IOC_HEARTBEAT` (`0x09`, `_IOWR`) / `UWCC_FLAG_HAS_DEADMAN_TOKEN` (`BIT(10)`) и тест `F_GETFD` (`O_CLOEXEC`) зелёные.
2. Негативные тесты подтверждают: fail-closed при `ENOTTY` / отсутствии `BIT(10)` (`UWCC_FLAG_HAS_DEADMAN_TOKEN`), отказ legacy manual-записей без `CLAIM`, неблокирующий `Tripped` latch и backoff `100ms → 250ms → 500ms → 1s` при удержанном `uwcc_ec_lock`, отсутствие deadlock в `PM_SUSPEND_PREPARE`.
3. Контрактные тесты `windows_wmi.rs` подтверждают `Err(PlatformError::Unsupported)` и `fan_control == false` в preview (`M16.WIN-PREVIEW-SAFETY`).
4. Физический бюджет `T_deadman + latency_to_safe + uncertainty < thermal_margin` и автономный возврат EC подтверждаются на HIL (`G-LINUX-FAN`, `G-HIL`).
