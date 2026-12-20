# Аппаратная матрица `ucc-rusted` (`v1.2.0-rc.2`)

Документ фиксирует поддерживаемые платформы, матрицу обнаружения шасси, EC-интерфейсы, `ioctl`-команды, `sysfs`/`procfs`-узлы, протоколы периферии и аппаратные ограничения, реализованные в `ucc-hardware`, `ucc-lighting`, `ucc-core` и `uccd` по состоянию пре-релиза `v1.2.0-rc.2`.

---

## 1. Платформы, EC-бэкенды (`PlatformBackend`) и обнаружение шасси

### 1.1. Сравнительная матрица EC-бэкендов

| Параметр | Uniwill (`UwccBackend`, `M14`) | Uniwill (`TuxedoIoBackend`) | Clevo (`TuxedoIoBackend`) | Windows WMI (`WindowsWmiEcBackend`) | Mock / Unsupported |
|---|---|---|---|---|---|
| `PlatformBackendKind` | `Uwcc` (`DeviceVendor::Uniwill`) | `TuxedoIo` (`DeviceVendor::Uniwill`) | `TuxedoIo` (`DeviceVendor::Clevo`) | `WindowsWmi` (`DeviceVendor::Uniwill`) | `Mock` / `Unsupported` |
| Транспорт | `/dev/uwcc` (`uwcc-rs` `v1.2.0`, `UWCC_API_VERSION = 1`, `O_NOFOLLOW`, 9 ioctl `0x01..=0x09` включая `UWCC_IOC_HEARTBEAT` / `is_deadman_lease_claimed()` + WMI ring) | `/dev/tuxedo_io` (`ioctl`, 64-bit pointer-size ABI = 8 байт) | `/dev/tuxedo_io` (`ioctl`, 64-bit pointer-size ABI = 8 байт) | `WmiEcTransport` (`root\WMI` `AcpiTest_MULong` через `wmiacpi.sys`) | In-memory `MockPlatformBackend` / no-op |
| Кол-во вентиляторов (`fan_idx`) | `2` (`0` = CPU, `1` = GPU) | `2` (`0` = CPU, `1` = GPU) | `3` (`0..=2`, упаковка 3 байт в один `i32`) | `2` (`0` = CPU, `1` = GPU) | Настраивается / `0` |
| Шкала скважности (raw <-> %) | `0..=200` (`RamFan 1.5` `0x0F00..=0x0F5F` + legacy `0x1804`/`0x1809`) | `0..=200` (`raw = round(200 * pct / 100)`, чтение `ceil(raw * 100 / 200)`) | `0..=255` (`raw = round(255 * pct / 100)`, чтение `round(raw * 100 / 255)`) | `0..=200` (`ec_duty = (pct * 200) / 100`, чтение `(raw * 100) / 200`) | `0..=100` |
| Возврат в авто-режим | Сброс `CUME`/`UFME` и ручного флага EC (`0x0727`/`0x0751`) + teardown драйвера | `W_UW_FANAUTO` (`_IO`) | `W_CL_FANAUTO` с битовой маской `0x0F` (`bit 0..3`) | Маскированный RMW-сброс `0x0751 BIT(7|6)` (плюс `0x07C6 BIT(2)`, `0x0751 BIT(5|4)` и флаги `0x1A` Custom на шасси `0x1A`) | Запись в журнал |
| Температуры вентиляторов | EC `0x043E` (CPU), `0x044F` (GPU) через `ECRR` / нативный `hwmon` (`D3cold`-safe) | `R_UW_FAN_TEMP` / `R_UW_FAN_TEMP2` (`0..=150 °C`) | Из битов `R_CL_FANINFO1..3` | EC `0x043E` (CPU), `0x044F` (GPU); `0` -> `SensorUnavailable` | Настраивается |
| Лимиты скорости вентиляторов | Таблица `SMRW` + `ChassisProfile` (`RamFan 1.5` / `CUME`) | `R_UW_FANS_MIN_SPEED`, `R_UW_FANS_OFF_AVAILABLE` | Через `FanControlLogic` | `WmiPlatformLimits` (default: `fans_min_speed = 20`, `fans_off_available = true`; в preview runtime `capabilities()` fail-closed сбрасывает `fan_control`/`fans_off_available` в `false` до `G-WIN-FAN`) | Настраивается |
| TDP-каналы (`0..=2`: PL1, PL2, PL4) | EC `0x0783`/`0x0784`/`0x0785` + заводские пределы `SMRW` + `PWUP`/`PWBT`/`PWDB` | `R_UW_TDP0..2`, `R_UW_TDP0..2_MIN/MAX`, `W_UW_TDP0..2` (канал `>= 3` отклоняется fail-closed) | Не поддерживаются (`tdp_channels = 0`) | EC `0x0783` (PL1), `0x0784` (PL2), `0x0785` (PL4, с учётом `0x0727 BIT(7)` `×2`); default bounds `[(15,90), (20,120), (25,140)]` | Настраивается / нет |
| ODM-профили производительности | EC `0x0752` (`PERF_MODE`) + Custom mode (`0x0706`/`0x0726`/`0x0727`) | `1` = `power_save`/`powersave`/`quiet`; `2` = `enthusiast`/`balanced`/`office`; `3` = `overboost`/`performance`/`high_performance` (при `R_UW_PROFS_AVAILABLE == 2` код зажимается до `<= 2` в `profile_readback.rs`) | `0` = `quiet`/`silent`; `1` = `power_saving`/`powersave`; `2` = `performance`/`balanced`; `3` = `entertainment`/`overboost` | EC `0x0752` (`PERF_MODE`), диапазон `1..=perf_profiles_available` (default `3`) | Настраивается / нет |
| Переключатель веб-камеры | USB-отключение UVC (в т.ч. комбинированной RGB+IR) | Нет ioctl в `tuxedo_io` | `R_CL_WEBCAM_SW` / `W_CL_WEBCAM_SW` | EC `0x0761` (`WEBCAM_SWITCH`) через `AcpiTest_MULong` | Опционально |
| Бренды DMI (`LaptopManufacturer`) | `MECHREVO`, `TUXEDO`, `XMG`, `PCSpecialist`, `Uniwill` (36 моделей `UniwillDeviceID`) | `TUXEDO`, `XMG`, `PCSpecialist`, `Uniwill`, `MECHREVO` (36 моделей `UniwillDeviceID`) | Clevo OEM | Uniwill `INOU0000` | — |

<a id="ramfan-control"></a>
#### Раздельное управление и защита вентиляторов

На платах проекта `0x1A` с RamFan 1.5 раздельные таблицы CPU и GPU поддерживают 100 % на одном канале. Автоматический общий Fan Boost включается, когда обе заданные скорости не ниже 98 %, и отключается, когда хотя бы одна опускается ниже 95 %. Ручное включение Fan Boost имеет приоритет.

Для активного управления вентиляторами через `uwcc-rs` превышение температурного порога само по себе не прерывает продление управления. При штатной политике для каждого нагретого канала с 80 °C требуется заданная и считанная скважность не менее 80 %, с 90 °C — 100 %. Тахометр соответствующего вентилятора должен подтвердить вращение. Пропуск измерения, ошибка записи, недостоверные обороты нагретого канала, устаревшие данные или внешний статус, отличный от `Normal`, блокируют продление. Время операций с EC входит в возраст измерения. При истечении таймера драйвер возвращает управление прошивке.

У `uwcc-rs` таймер по умолчанию составляет 15 с. Если драйвер уже отозвал управление при перегреве, демон ждёт штатного статуса и охлаждения всех отслеживаемых каналов ниже порога возврата (по умолчанию 77 °C). Отказ ранее доступного датчика температуры вызывает немедленный переход на автоматическое управление.

Регрессионные проверки выполняются на `MockUwccTransport` без доступа к оборудованию.

| Сценарий | Ожидаемый результат | Тест в `ucc-hardware` |
|---|---|---|
| CPU 86 °C, GPU 44 °C, `sameSpeed` выключен → включён → выключен | Цели 100/30 → 100/100 → 100/30 %, общий Boost включён только на втором этапе, владелец управления не меняется | `ramfan_same_speed_toggle_preserves_independent_curves_and_lease` |
| Нагрев до 95 °C при подтверждённом охлаждении | Продление на каждом из 60 циклов | `sustained_load_renews_verified_active_cooling_across_multiple_timeouts` |
| Недостаточная скважность, недостоверные обороты, устаревшие данные или внештатная политика | Продление заблокировано | `sustained_load_requires_real_cooling_on_every_hot_channel` |
| Управление уже отозвано при перегреве | Нет повторных запросов на захват до охлаждения | `revoked_fan_lease_waits_for_cooldown_without_claim_loop` |

### 1.2. Полная таблица `ioctl`-команд `/dev/tuxedo_io`

Минимальная версия API модуля ядра: `MOD_API_MIN_VERSION = "0.2.6"`. На 64-битном Linux все `_IOR`/`_IOW`-команды кодируют размер указателя `8` байт (`_ior_ptr` / `_iow_ptr`), строго сохраняя ABI `uccd/3rdparty/tuxedo_io_lib/tuxedo_io_ioctl.h`. (Для `/dev/uwcc` см. спецификацию 9 `ioctl`-команд `'U' 0x01..=0x09` в `docs/UWCC_DRIVER.md`.)

| Константа | Magic | Номер (`nr`) | Направление / макрос | Аргумент / назначение |
|---|---|---|---|---|
| `R_MOD_VERSION` | `0xEC` (`IOCTL_MAGIC`) | `0x00` | `_IOR(..., char*)` | Строка версии драйвера (буфер `20` байт) |
| `R_HWCHECK_CL` | `0xEC` (`IOCTL_MAGIC`) | `0x05` | `_IOR(..., int32_t*)` | Проверка наличия Clevo-интерфейса |
| `R_HWCHECK_UW` | `0xEC` (`IOCTL_MAGIC`) | `0x06` | `_IOR(..., int32_t*)` | Проверка наличия Uniwill-интерфейса |
| `R_CL_HW_IF_STR` | `0xED` (`MAGIC_READ_CL`) | `0x00` | `_IOR(..., char*)` | Строка интерфейса Clevo (буфер `50` байт) |
| `R_CL_FANINFO1` / `2` / `3` | `0xED` (`MAGIC_READ_CL`) | `0x10` / `0x11` / `0x12` | `_IOR(..., int32_t*)` | Статус вентиляторов Clevo `0..=2` (младший байт `0..255` — скважность) |
| `R_CL_WEBCAM_SW` | `0xED` (`MAGIC_READ_CL`) | `0x13` | `_IOR(..., int32_t*)` | Чтение состояния веб-камеры Clevo |
| `R_CL_FLIGHTMODE_SW` | `0xED` (`MAGIC_READ_CL`) | `0x14` | `_IOR(..., int32_t*)` | Чтение состояния режима полёта Clevo |
| `R_CL_TOUCHPAD_SW` | `0xED` (`MAGIC_READ_CL`) | `0x15` | `_IOR(..., int32_t*)` | Чтение состояния тачпада Clevo |
| `W_CL_FANSPEED` | `0xEE` (`MAGIC_WRITE_CL`) | `0x10` | `_IOW(..., int32_t*)` | Упакованные скорости 3 вентиляторов: `f0 \| (f1 << 8) \| (f2 << 16)` |
| `W_CL_FANAUTO` | `0xEE` (`MAGIC_WRITE_CL`) | `0x11` | `_IOW(..., int32_t*)` | Авто-режим вентиляторов (битовая маска `0x0F`) |
| `W_CL_WEBCAM_SW` | `0xEE` (`MAGIC_WRITE_CL`) | `0x12` | `_IOW(..., int32_t*)` | Переключатель веб-камеры Clevo (`0`/`1`) |
| `W_CL_FLIGHTMODE_SW` | `0xEE` (`MAGIC_WRITE_CL`) | `0x13` | `_IOW(..., int32_t*)` | Переключатель режима полёта Clevo |
| `W_CL_TOUCHPAD_SW` | `0xEE` (`MAGIC_WRITE_CL`) | `0x14` | `_IOW(..., int32_t*)` | Переключатель тачпада Clevo |
| `W_CL_PERF_PROFILE` | `0xEE` (`MAGIC_WRITE_CL`) | `0x15` | `_IOW(..., int32_t*)` | Профиль производительности Clevo (`0..=3`) |
| `R_UW_HW_IF_STR` | `0xEF` (`MAGIC_READ_UW`) | `0x00` | `_IOR(..., char*)` | Строка интерфейса Uniwill |
| `R_UW_MODEL_ID` | `0xEF` (`MAGIC_READ_UW`) | `0x01` | `_IOR(..., int32_t*)` | Идентификатор модели Uniwill |
| `R_UW_FANSPEED` / `FANSPEED2` | `0xEF` (`MAGIC_READ_UW`) | `0x10` / `0x11` | `_IOR(..., int32_t*)` | Скважность вентиляторов CPU / GPU (`0..=200`) |
| `R_UW_FAN_TEMP` / `FAN_TEMP2` | `0xEF` (`MAGIC_READ_UW`) | `0x12` / `0x13` | `_IOR(..., int32_t*)` | Температура датчиков CPU / GPU (°C) |
| `R_UW_MODE` / `MODE_ENABLE` | `0xEF` (`MAGIC_READ_UW`) | `0x14` / `0x15` | `_IOR(..., int32_t*)` | Текущий режим Uniwill и флаг программного переопределения |
| `R_UW_FANS_OFF_AVAILABLE` | `0xEF` (`MAGIC_READ_UW`) | `0x16` | `_IOR(..., int32_t*)` | Поддержка полной остановки вентиляторов (0%) |
| `R_UW_FANS_MIN_SPEED` | `0xEF` (`MAGIC_READ_UW`) | `0x17` | `_IOR(..., int32_t*)` | Минимальная допустимая скорость вентиляторов (%) |
| `R_UW_TDP0` / `TDP1` / `TDP2` | `0xEF` (`MAGIC_READ_UW`) | `0x18` / `0x19` / `0x1A` | `_IOR(..., int32_t*)` | Текущие лимиты мощности PL1 / PL2 / PL4 (Вт) |
| `R_UW_TDP0..2_MIN` | `0xEF` (`MAGIC_READ_UW`) | `0x1B` / `0x1C` / `0x1D` | `_IOR(..., int32_t*)` | Аппаратные минимумы PL1 / PL2 / PL4 (Вт) |
| `R_UW_TDP0..2_MAX` | `0xEF` (`MAGIC_READ_UW`) | `0x1E` / `0x1F` / `0x20` | `_IOR(..., int32_t*)` | Аппаратные максимумы PL1 / PL2 / PL4 (Вт) |
| `R_UW_PROFS_AVAILABLE` | `0xEF` (`MAGIC_READ_UW`) | `0x21` | `_IOR(..., int32_t*)` | Количество доступных ODM-профилей производительности |
| `W_UW_FANSPEED` / `FANSPEED2` | `0xF0` (`MAGIC_WRITE_UW`) | `0x10` / `0x11` | `_IOW(..., int32_t*)` | Установка скважности вентиляторов CPU / GPU (`0..=200`) |
| `W_UW_MODE` / `MODE_ENABLE` | `0xF0` (`MAGIC_WRITE_UW`) | `0x12` / `0x13` | `_IOW(..., int32_t*)` | Запись индекса режима (`>= 0`) и включение (`0`/`1`) |
| `W_UW_FANAUTO` | `0xF0` (`MAGIC_WRITE_UW`) | `0x14` | `_IO(...)` | Отмена всех `W_UW_FANSPEED*`, возврат в авто-режим EC |
| `W_UW_TDP0` / `TDP1` / `TDP2` | `0xF0` (`MAGIC_WRITE_UW`) | `0x15` / `0x16` / `0x17` | `_IOW(..., int32_t*)` | Запись PL1 / PL2 / PL4 (Вт) после валидации `[min..=max]` |
| `W_UW_PERF_PROF` | `0xF0` (`MAGIC_WRITE_UW`) | `0x18` | `_IOW(..., int32_t*)` | Запись ODM-профиля Uniwill (`1..=max`) |

### 1.3. Карта регистров EC для Windows WMI (`crates/ucc-hardware/src/windows_wmi.rs`)

| Константа `ec_reg` | Адрес EC | Назначение |
|---|---|---|
| `CPU_TEMP_C` / `GPU_TEMP_C` | `0x043E` / `0x044F` | Температура CPU / GPU (°C) |
| `PL1_WATTS` / `PL2_WATTS` / `PL4_WATTS` | `0x0783` / `0x0784` / `0x0785` | Лимиты TDP (Вт; `PL4` масштабируется `×2` при `0x0727 BIT(7)`) |
| `FAN_MANUAL_MODE` | `0x0751` | RMW `BIT(7)` (`0x80`): `1` = ручное управление вентиляторами (`UFME`), `0` = авто-режим EC |
| `PERF_MODE` | `0x0752` | Код профиля производительности (`1..=3`) |
| `CPU_FAN_DUTY` / `GPU_FAN_DUTY` | `0x1804` / `0x1809` | Скважность вентиляторов (`0..=200`) |

Чтение активного платформенного профиля в `TuxedoIoBackend` дополнительно опрашивает `/sys/bus/platform/devices/tuxedo_platform_profile/platform_profile` и (при отсутствии `DmiQuirks::has_acpi_platform_profile_quirk`) `/sys/firmware/acpi/platform_profile`.

### 1.4. Матрица обнаружения шасси, DMI и квирков (`crates/ucc-hardware/src/detection.rs`)

#### Приоритет определения платформы и бренда
- **Вендор EC (`detect_vendor`)**: сначала проверяется `R_HWCHECK_UW == 1` -> `DeviceVendor::Uniwill`, и только затем `R_HWCHECK_CL == 1` -> `DeviceVendor::Clevo` (иначе `DeviceVendor::Unsupported`). Такой порядок исключает ошибочную классификацию шасси Uniwill (например, `MECHREVO YAOSHI X6AR55xY` / `0x1A`), которые также экспонируют Clevo WMI GUID `ABBC0F6D`.
- **Бренд (`classify_manufacturer`)**: case-insensitive поиск по `sys_vendor` и `board_vendor` в порядке приоритета: `MECHREVO` -> `TUXEDO` -> `Schenker`/`XMG` -> `PCSpecialist` -> `Uniwill` -> `Unknown`.
- **Идентификация модели (`identify_device`, 36 вариантов `UniwillDeviceID`)**:
  1. Точный 4-польный кортеж `MECHREVO_EXACT_TUPLE` (`DmiQuirks::exact_dmi_match`): `sys_vendor = "MECHREVO"`, `product_sku = "0001"`, `board_name = "YAOSHI Series-X6AR55xY"`, `board_version = "Standard"` -> `STELLARIS16I07`.
  2. Расширенные платы MECHREVO (`match_mechrevo_expanded_board`, только при `LaptopManufacturer::Mechrevo`, case-insensitive):
     - Intel `X6AR5*` -> `STELLARIS16I07`: `X6AR55xY`, `X6AR55xY_mLED`, `YAOSHI Series-X6AR55xY_mLED`, `X6AR5xxY`, `X6AR5xxY_mLED`, `YAOSHI Series-X6AR5xxY`, `YAOSHI Series-X6AR5xxY_mLED`.
     - AMD `X6FR5*` -> `STELLARIS16A07`: `X6FR5xxY`, `X6FR57TY`, `X6FR559Y`, `YAOSHI Series-X6FR5xxY`, `YAOSHI Series-X6FR57TY`, `YAOSHI Series-X6FR559Y`.
  3. Сопоставление `product_sku`, затем `product_name` по таблице `match_sku` (`IBS1706`, `IBP1XI08MK1/MK2`, `IBP14I08MK2`, `IBP16I08MK2`, `OMNIA08IMK2`, `IBP14A10MK1 / IBP15A10MK1`, `IIBP14A10MK1 / IBP15A10MK1`, `POLARIS1X*`, `STELLARIS*`, `STEPOL1XA04`, `STELLSL15*`, `PULSE1403/1404/1502`, `AURA14GEN3/15GEN3`, `GEMINI17I04`/`GEMINIGEN4I`, `IBM15A10`, `SIRIUS1601/1602`, `XNE16A25`, `XNE16E25`, `X6FR559Y`).
  4. Fallback по ioctl `R_UW_MODEL_ID`: `0x12` -> `IBP14G6_TRX`, `0x13` -> `IBP14G6_TUX`, `0x14` -> `IBP14G6_TQF`, `0x17` -> `IBP14G7_AQF_ARX`.
- **Белый список поддерживаемых устройств (`is_device_supported`)**: `MECHREVO_EXACT_TUPLE`, расширенные платы MECHREVO (`MECHREVO_INTEL_BOARD_NAMES` / `MECHREVO_AMD_BOARD_NAMES`) и `SUPPORTED_DEVICE_SKUS` (`STELLARIS16A07`, `STELLARIS16I07`, `XNE16E25`, `XNE16A25`, `X6FR559Y`, `IBP14A10MK1 / IBP15A10MK1`, `IIBP14A10MK1 / IBP15A10MK1`).

#### Разрешение коллизии `ProjectID = 0x1A` (`disambiguate_chassis_profile`)

| Семейство (`ChassisFamily`) | Критерии сопоставления (приоритет сверху вниз) | `requires_0x07c6_rmw` | `cume_capable` | `uses_charge_modes` |
|---|---|---|---|---|
| `IntelX6AR55xY` | `board_name` начинается с `X6AR5` или содержит `-X6AR5`, либо `identify_device` = `STELLARIS16I07`/`XNE16E25`, либо `project_id == Some(0x1A)` + `CpuVendor::Intel` (при отсутствии противоречия с `CpuVendor::Amd`) | `true` | `true` | `true` |
| `AmdX6FR5xxY` | `board_name` начинается с `X6FR5` или содержит `-X6FR5`, либо `identify_device` = `STELLARIS16A07`/`XNE16A25`/`PCS_X6FR559Y`, либо `project_id == Some(0x1A)` + `CpuVendor::Amd` (при отсутствии противоречия с `CpuVendor::Intel`) | `true` | `true` | `true` |
| `Generic` | Все прочие шасси, `project_id == 0x1A` с `CpuVendor::Unknown`, а также fail-safe при конфликте между `board_name`/`device_id` и `CpuVendor` (из `/proc/cpuinfo` `vendor_id`) | `true` | `false` | `false` |

#### Специальные списки возможностей и DMI-квирки

| Политика / квирк | Модели / условие |
|---|---|
| `WATER_COOLER_DEVICES` (10 моделей) | `STELLARIS1XI04`, `STEPOL1XA04`, `STELLARIS1XI05`, `STELLARIS16I06`, `STELLARIS17I06`, `STELLARIS16A07`, `STELLARIS16I07`, `XNE16A25`, `XNE16E25`, `PCS_X6FR559Y` |
| `CTGP_HIDDEN_DEVICES` (6 моделей) | `IBP14G6_TUX`, `IBP14G6_TRX`, `IBP14G6_TQF`, `IBP14G7_AQF_ARX`, `IBPG8`, `IBPG10AMD` |
| `has_acpi_platform_profile_quirk` | `IBPG10AMD` (нерабочий `/sys/firmware/acpi/platform_profile`) |
| `has_display_mux_quirk` | `IBM15A10` (ограничение `prime-select` из-за Display MUX) |
| `has_no_epp_write_quirk` | AMD CPU + подстрока `NO_EPP_SUPPORT` в `dmi.board_name` |

---

## 2. Управление CPU (`crates/ucc-hardware/src/cpu/`)

### 2.1. Драйверы масштабирования и sysfs-узлы

| Параметр / драйвер | Sysfs-путь (относительно `/sys/devices/system/cpu/`) | Поддерживаемые значения / поведение |
|---|---|---|
| `ScalingDriver` | `cpu<N>/cpufreq/scaling_driver` | `intel_pstate`, `amd-pstate`, `amd-pstate-epp`, `acpi-cpufreq`, `Unknown` |
| Список ядер | `present` (fallback `possible`) | Парсинг диапазонов `0-1,8-9` (`<= 4096` ID) без вывода offline-ядер в online |
| Online / hotplug | `cpu<N>/online` | `1` / `0`. Ядро `cpu0` без файла `online` считается обязательным (`hotpluggable = false`, всегда `online = true`) |
| Governor | `cpu<N>/cpufreq/scaling_governor`, `scaling_available_governors` | Белый список: `""`, `performance`, `powersave`, `ondemand`, `conservative`, `schedutil`, `userspace` |
| EPP | `cpu<N>/cpufreq/energy_performance_preference`, `energy_performance_available_preferences` | Белый список: `""`, `default`, `performance`, `balance_performance`, `balance_power`, `power`. При `no_epp_write_quirk = true` запись пропускается |
| Частоты | `cpu<N>/cpufreq/scaling_{cur,min,max}_freq`, `scaling_available_frequencies` | Значения в kHz. Перед установкой новых границ `CpuWorker::apply_cpu_profile` сбрасывает `min`/`max` во избежание конфликта clamping |
| Intel Turbo / HWP Boost | `intel_pstate/no_turbo`, `intel_pstate/hwp_dynamic_boost` | `no_turbo`: `1` = выкл., `0` = вкл.; `hwp_dynamic_boost`: `1` = вкл., `0` = выкл. |
| AMD / ACPI Boost | `cpufreq/boost` | Инвертированная логика относительно `no_turbo`: `0` = turbo выкл., `1` = turbo вкл. |
| Контроль дрейфа | `CpuWorker` (`uccd-worker-cpu`, каждые `10 s`) | До `MAX_REAPPLY_ATTEMPTS = 3` попыток повторного применения при внешнем изменении |

### 2.2. Определение гибридной топологии P/E-ядер (`CpuTopology`)

| Источник данных | Механизм | Результат / кэширование |
|---|---|---|
| Физическое ядро и SMT | `cpu<N>/topology/core_id`, `cpu<N>/topology/thread_siblings_list` | Кэшируется в `CpuTopology.cache`, чтобы отключённые (`online = 0`) ядра сохраняли метаданные в UI/телеметрии |
| Тип ядра (`P` / `E`) | `CPUID` leaf `0x1A` (subleaf `0`, `eax >> 24`) на Linux x86/x86_64 с RAII `AffinityGuard` (`sched_getaffinity` -> `sched_setaffinity(id)` -> восстановление исходной маски) | `0x40` -> `"P"` (Performance), `0x20` -> `"E"` (Efficient), иначе `"unknown"`. Никогда не вызывается при нестандартном `root_path != /sys/devices/system/cpu` |

---

## 3. Телеметрия и управление питанием GPU (`ADR-04`)

### 3.1. Матрица вендоров GPU

| Вендор / драйвер | Источники телеметрии (`sysfs` / библиотеки) | Собираемые метрики | Управление питанием |
|---|---|---|---|
| **Intel iGPU (`i915` single-GT)** | `cardX/gt_act_freq_mhz` (fallback `gt_cur_freq_mhz` при RC6 = 0), `gt_RP0_freq_mhz`, `device/hwmon/hwmon*/{temp1_input,power1_average,power1_input,energy1_input}` | Частота (MHz), max RP0 (MHz), температура (°C, строго из per-GPU hwmon, без подмены CPU package), мощность (W) / энергия (uJ), PCI BDF (`device/uevent` `PCI_SLOT_NAME`) | RAPL fallback: `/sys/class/powercap/intel-rapl:*` с именем `uncore`/`gpu`/`graphics`, привязка к CPU package через `device/local_cpulist` -> `physical_package_id` (fail-closed при неоднозначности) |
| **Intel iGPU (`i915` multi-GT)** | `cardX/gt/gt0/rps_{act,cur,RP0}_freq_mhz` + `device/hwmon` | Аналогично single-GT | Аналогично single-GT |
| **Intel iGPU (`xe`)** | `cardX/device/tile0/gt0/freq0/{act_freq,cur_freq,rp0_freq}` + `device/hwmon` | Аналогично `i915` | Аналогично `i915` |
| **AMD GPU (`amdgpu`)** | `hwmon*/temp1_input` (`/1000`), `freq1_input` (`/1e6`), `power1_average` / `power1_input` (`/1e6`), `device/pp_dpm_sclk` (парсинг max `*MHz`), `device/uevent` | Температура (°C), частота ядра и max (MHz), мощность (W), PCI BDF | Sysfs / PowerDevices PCI PM + fail-closed `D3cold` guard |
| **NVIDIA dGPU (NVML + NvAPI)** | Динамическая загрузка через `libloading`: `libnvidia-ml.so.1` (Unix) / `nvml.dll` (Windows); `nvmlInitWithFlags`; опционально NvAPI (`NVAPI_INITIALIZE_ID = 0x0150E828`, `NVAPI_VOLTAGE_ID = 0x465F9BCF`, сопоставление по PCI bus/slot `0x1BE0B8E5`/`0x2A0A350F`) | Температура, GR/MEM частоты и offsets (`NVML_CLOCK_OFFSET_VER1`), VRAM (`NVML_MEMORY_V2`), загрузка GPU/MEM/ENC/DEC, P-state, мощность и лимиты (default/max/enforced), `perf_limit_reason` (9 битовых флагов троттлинга `0x01..0x100`), напряжение ядра (mV) | NVML `set_power_limit` (mW); cTGP offset через `/sys/devices/platform/tuxedo_nvidia_power_ctrl/ctgp_offset` или `/sys/devices/platform/tuxedo_nvidia_ctgp/ctgp_offset`; `nvidia-powerd.service` через PowerDevices |

### 3.2. Политика изоляции D3cold для NVIDIA и AMD dGPU (`ADR-04`, `NvidiaPowerGuard` / `telemetry/collector.rs`)

| Условие (`/sys/bus/pci/devices/<bdf>/`) | Поведение телеметрии и NVML / sysfs |
|---|---|
| `power/runtime_status != "active"` (например, `suspended` или файл нечитаем — fail-closed) | Вызовы NVML и опрос `amdgpu` hwmon **запрещены**. Возвращается спящий снимок (`is_sleeping = true`, все сенсоры `None`). |
| `power/runtime_status == "active"` и `power/control == "on"` | Опрос разрешён на каждом цикле. |
| `power/runtime_status == "active"` и `power/control == "auto"` | Опрос выполняется только при `cycle % 20 == 0` (~16 с окно покоя при шаге воркера `800 ms`), чтобы ядро успевало переводить dGPU в D3cold autosuspend. Кэши `nvidia_cache`/`amd_cache` учитывают разрыв `CLOCK_BOOTTIME` (suspend/S0ix) и сбрасываются в `TelemetryCollector::reset_energy_baselines()`. |

---

## 4. Внешняя СЖО (`LCT22002` / `LCT21001` / Aquaris BLE GATT)

Реализовано в `crates/ucc-hardware/src/cooler.rs`, `bluez_cooler.rs`, `winrt_cooler.rs` и `crates/uccd/src/backend/cooling.rs`.

### 4.1. Идентификаторы BlueZ GATT (Nordic UART Service)

| Параметр | Значение |
|---|---|
| Поддерживаемые модели (`LctDeviceModel`) | `Lct22002` (имя содержит `lct22002`), `Lct21001` (имя содержит `lct21001`, `coolingsystem`, `aquaris`) |
| Service UUID (`NORDIC_UART_SERVICE_UUID`) | `6e400001-b5a3-f393-e0a9-e50e24dcca9e` |
| TX Characteristic (`NORDIC_UART_CHAR_TX`) | `6e400002-b5a3-f393-e0a9-e50e24dcca9e` |
| RX Characteristic (`NORDIC_UART_CHAR_RX`) | `6e400003-b5a3-f393-e0a9-e50e24dcca9e` |
| CCCD (`CLIENT_CHAR_CONFIG_DESCRIPTOR_UUID`) | `00002902-0000-1000-8000-00805f9b34fb` |
| D-Bus интерфейсы BlueZ | `org.bluez`: `org.freedesktop.DBus.ObjectManager`, `org.bluez.Device1`, `org.bluez.GattCharacteristic1` |
| Конфигурация сопряжения и RGB | `/etc/ucc/aquaris.json` (`AQUARIS_CONFIG_PATH`): сохраняет MAC-адрес (приоритет 1), уникальное advertised-имя (приоритет 2 при ротации случайного BLE MAC) и последнее состояние RGB |

### 4.2. Формат 8-байтных пакетов (`0xFE ... 0xEF`) и коды помпы

| Команда | Байты `[0..8]` | Допустимые параметры и ограничения |
|---|---|---|
| `CMD_RESET` (`0x19`) | `FE 19 00 01 00 00 00 EF` | Сброс контроллера |
| `CMD_FAN` (`0x1B`) | `FE 1B 01 <duty> 00 00 00 EF` | `duty`: `0..=100` (%); выключение: `FE 1B 00 00 00 00 00 EF` |
| `CMD_PUMP` (`0x1C`) | `FE 1C 01 3C <voltage> 00 00 EF` | Фиксированная скважность `60` (`0x3C`); при `Off` отправляется `turn_off(0x1C)` (`FE 1C 00 00 00 00 00 EF`) |
| `CMD_RGB` (`0x1E`) | `FE 1E 01 <R> <G> <B> <state> EF` | `R/G/B`: `0..=255`; выключение: `FE 1E 00 00 00 00 00 EF` |

**Таблица кодов напряжения помпы (`PumpVoltage`):**

| Код (`u8`) | Enum | Напряжение | Статус |
|---|---|---|---|
| `0x00` | `PumpVoltage::V11` | `11 V` | Разрешено |
| `0x01` | `PumpVoltage::V12` | `12 V` | **ЗАПРЕЩЕНО (`CoolerError::V12Forbidden`)** — блокируется/ограничивается до `V11` на всех путях (`cooler.rs`, `bluez_cooler.rs`, `winrt_cooler.rs`) |
| `0x02` | `PumpVoltage::V7` | `7 V` | Разрешено |
| `0x03` | `PumpVoltage::V8` | `8 V` | Разрешено |
| `0x04` | `PumpVoltage::Off` | `0 V` (выкл.) | Разрешено (`turn_off(CMD_PUMP)`) |

**Режимы RGB СЖО (`RgbState`):** `0x00` = `Static`, `0x01` = `Breathe`, `0x02` = `Colorful`, `0x03` = `BreatheColor`, `0x04` = `Temperature`.

### 4.3. Таймауты, backoff и конечный автомат (`CoolerStateMachine`)

Состояния: `Disconnected`, `Discovering`, `Connecting`, `Connected`, `Reconnecting`, `Failed`.

| Константа | Значение | Назначение |
|---|---|---|
| `BLE_WRITE_GAP` | `80 ms` | Минимальный интервал между последовательными GATT-записями (`BleWriteLimiter`) |
| `KEEPALIVE_INTERVAL` | `10 s` | Интервал проверки активности соединения |
| `KEEPALIVE_MISS_THRESHOLD` | `3` | Число пропущенных keepalive до объявления разрыва (`Disconnected`) |
| `FAST_RECONNECT_MAX_FAILURES` | `3` | Число последовательных ошибок подключения до перехода в `Failed` (триггер полного сканирования) |
| `GATT_CACHE_PURGE_FAILURE_THRESHOLD` | `3` | Порог ошибок для сброса GATT-кэша |
| `DEFAULT_GATT_RESOLVE_TIMEOUT` / `GATT_POLL_INTERVAL` | `5 s` / `25 ms` | Ожидание появления характеристик TX/RX в `ObjectManager` |
| Отключение при выключении/сне | `3 s` timeout на `sess.disconnect()`, пауза цикла `500 ms` при `cooler_suspending` | Гарантия чистого разрыва BLE до перехода в suspend (без detached-тасков) |

---

## 5. Подсветка клавиатуры, Lightbar и логотип крышки (`crates/ucc-lighting`)

### 5.1. Клавиатура RGB (`SysfsLedTransport` и `UniwillHidTransport`)

| Режим / транспорт | Пути обнаружения / USB VID:PID | Зоны и протокол записи |
|---|---|---|
| Белая однозонная (sysfs) | `/sys/devices/platform/tuxedo_keyboard/leds/white:kbd_backlight`, `/sys/bus/platform/devices/tuxedo_nb05_kbd_backlight/leds/white:kbd_backlight` | `zones = 1`, `led_ids = [0]`, только `brightness` (`max_brightness`) |
| Per-key RGB (sysfs, 126 зон) | Драйверы в порядке приоритета: `/sys/bus/hid/drivers/tuxedo-keyboard-ite`, `ite_829x`, `ite_8291`, `/sys/bus/platform/drivers/tuxedo_nb04_kbd_backlight` -> `*/leds/*rgb:kbd_backlight*` | `multi_intensity` (`"R G B"`) + перезапись `brightness` для копирования в `row_data`. Атомарный батчинг через `device/controls/buffer_input` (`1` -> запись зон -> `0` под RAII `BufferInputGuard`) |
| 1..3-зонная RGB (sysfs fallback) | `/sys/devices/platform/tuxedo_keyboard/leds/rgb:kbd_backlight{,_1,_2}` | `zones = 1..3`, `multi_intensity` + `brightness`, опционально `buffer_input` |
| Прямой USB HID — Per-key (`UniwillHidTransport`) | `048D:600B` (`ITE_KEYBOARD_PRODUCT_ID`) и `048D:CE00` rev `0.03` (`usage_page == 0xFF03`, `version_number == 0x0003` или `output_report_byte_length == 65`) | `126` зон (`6 rows × 21 cols`, `led_ids = 0..126`), логическая яркость `0..=255` -> аппаратная `0..=50`. Строки: `SET_ROW_INDEX` `[0x16, 0x00, row, 0..]` + 64-байтный planar Output Report `[0x00, B[21], G[21], R[21]]`; commit: `[0x08, 0x02, 0x33, 0x00, level, 0, 0, 0]`; выключение: `[0x08, 0x01, 0, 0, 0, 0, 0, 0]` |
| Прямой USB HID — 4-зонная (`UniwillHidTransport`) | `048D:CE00` (`ITE_KEYBOARD_PRODUCT_ID_CE00`, Usage Page `0xFF12`, `IteKeyboardKind::FourZone`) | `4` зоны (`led_ids = 0..4`), яркость `0..=50`. Слоты палитры `1..=4`: `[0x14, 0x00, slot, R, G, B, 0, 0]`; применение: `[0x08, 0x02, 0x01, 0x00, level, 0x08, 0, 0]` |

- **Приоритет Usage Page (`usage_page_priority`)**: `0xFF03 (4) > 0xFF12 (3) > 0xFF02 (2) > прочие >= 0xFF00 (1)`; коллекция `0xFF89` и не-вендорные страницы `< 0xFF00` строго исключены.
- **Ограниченное чтение sysfs `hidraw` (`hidraw_linux.rs`)**: атрибуты `report_descriptor`, `uevent`, `bcdDevice` и `bInterfaceNumber` читаются через `read_sysfs_attr_bounded` / `read_sysfs_attr_string_bounded` с флагами `O_NOFOLLOW | O_CLOEXEC`, проверкой `is_file()`, проверкой `/proc/self/fd` в `/sys/` для `/sys/class/hidraw` и лимитами размера (`MAX_SYSFS_DESCRIPTOR_BYTES = 4096`, `MAX_SYSFS_UEVENT_BYTES = 4096`, `MAX_SYSFS_SHORT_ATTR_BYTES = 64`).
- **Калибровка физической раскладки Mechrevo / Uniwill `0x1A` (`keyboard.rs`)**: `MECHREVO_EXPECTED_ZONES = 126`, `MECHREVO_PHYSICAL_KEY_COUNT = 101`, якорные `led_id`: `LCtrl = 0`, `LShift = 21`, `Enter = 56`. Функция `map_states_by_led_id` при `states.len() > caps.zones` индексирует цвета строго по `caps.led_ids`, исключая сдвиг клавиш.

### 5.2. Передняя полоса Lightbar, логотип крышки и 6 анимаций (`lightbar.rs`, `hid_transport.rs`)

| Транспорт | Пути / USB VID:PID | Зоны / протокол |
|---|---|---|
| Sysfs (`ite_8291_lb` / LED class) | `/sys/class/leds/*` (приоритет `rgb:lightbar` > `lightbar` > имена с `lightbar`/`front`, исключая `keyboard`/`kbd`/`input`) | `brightness` (`max_brightness <= 65535`), `multi_intensity` (число RGB-триплетов = `zones`) |
| Прямой USB HID — 2025 Lightbar + Zone 3 (`UniwillHidTransport`) | `048D:7001` (`ITE_LIGHTBAR_PRODUCT_ID_4ZONE`, `0xFF03`, предпочтение `Usage == 0x0002`) | `4` зоны передней полосы (Zone 2, яркость `0..=100`): `power_on` `[0x1A, 0x02, 0x01, 0x04, 0, 0, 0, 0x01]`, цвет `[0x14, 0x02, slot, R, G, B, 0, 0]`, эффект `[0x08, 0x22, 0x01, 0x01, lvl, 0x01, 0, 0]`, 4-пакетное выключение (`0x12 0x00 0x03`, `0x08 0x05`, `0x08 0x01 0x02`, `0x1A 0x02 0x00 ... 0x01`). Логотип крышки (Zone 3): `[0x1A, 0x03, ...]`, `[0x14, 0x03, 0x01, R, G, B, 0, 0]`, `[0x08, 0x23, ...]` + EC-персистентность через `EcLidLogoHook` |
| Прямой USB HID — Многозонная `HIDLightbar4` (`UniwillHidTransport`) | `048D:7000` (`ITE_LIGHTBAR_PRODUCT_ID_5ZONE`, `0xFF03`) | Опрос топологии `0xA2` -> `Hinge`/`Base`/`Logo` (`1..=3` зоны; невалидный/ошибочный ответ не кэшируется и временно откатывается к `ALL`), яркость `0..=50`; `0x14` с `flag = 1|2|3`, `0x08` с `ctrl = 0x21|0x22|0x23` |

- **Выбор регистра питания Lightbar по DMI.** Для семейства `IntelX6AR55xY` Linux UWCC и Windows WMI пропускают обращения к устаревшему `0x0748`. Передней полосой управляет USB HID. Регистры логотипа крышки независимы. Одного `ProjectID = 0x1A` недостаточно для выбора схемы, поскольку он встречается и у AMD.
- **На платах с поддержкой старой схемы питания.** Координация EC-шины питания (`0x0748`) между Lightbar и логотипом крышки — включение логотипа крышки (`write_lid_logo(true, ...)`) на `048D:7001` и `048D:7000` включает EC-шину `0x0748` (`ensure_lightbar_ec_power_on`) и удерживает флаг `lid_logo_active = true`. Обнуление яркости передней полосы (`write_lightbar_brightness(0)`) не отключает `0x0748`, пока активен логотип; питание снимается только после выключения обоих потребителей (и передней полосы `cached_brightness == Some(0)`, и логотипа крышки). В `lightbar.rs` отложенное выключение `pending_lid_logo_off` гарантирует повторную отправку при временных ошибках I/O.

**Анимации Lightbar (частота кадров: `LIGHTBAR_FRAME_INTERVAL = 20 ms` / 50 Гц):**

| Идентификатор (`as_str`) | Длительность цикла (`duration_ms`) | Алгоритм кадра |
|---|---|---|
| `Pulse (stays on)` | `1640 ms` | Треугольная огибающая `abs(1.0 - t / 820.0)` к базовому цвету |
| `Flash (stays off)` | `1640 ms` | Инвертированная огибающая `1.0 - abs(1.0 - t / 820.0)` |
| `Rainbow` | `3000 ms` | Полный цикл HSV hue `t / 3000.0` |
| `Police Strobe` | `1440 ms` | Шаг `60 ms`: фаза `0` = `(255,0,0)`, фаза `2` = `(0,0,255)`, фазы `1,3` = `BLACK` |
| `Disco` | `1350 ms` | Шаг `90 ms`: `0..60 ms` цвет `hue((step*137 + 41) % 360)`, `60..90 ms` = `BLACK` |

Настройки `LightbarSettings` хранят независимые профили (`enabled`, `brightness_val`, `mode`, `color_mode = Auto | Fixed(RGB)`) для режимов `ac` (default brightness `255`), `type_c` (`150`) и `bat`, а также флаги `managed`, `silent_mode`, `welcome_anim`. Дополнительно в `experimental.lightbar_power_limit_percent` (диапазон `10–100%`, по умолчанию `39%`, константа `ITE_7001_DEFAULT_POWER_LIMIT_PERCENT = 39`, D-Bus методы `GetLightbarPowerLimitPercent`/`SetLightbarPowerLimitPercent`) задаётся программный лимит мощности для HID-пакетов яркости `UniwillHidTransport` (`048D:7001`), рассчитываемый с учётом суммарной нагрузки по всем 4 зонам передней полосы; уведомления через переднюю полосу с учётом DND вызываются методом `TriggerLightbarNotification`.

---

## 6. Зарядка, дисплей, крышка, пробуждение и Power Devices

### 6.1. Управление зарядкой батареи (`crates/uccd/src/backend/charging.rs`)

| Функция | Sysfs-путь | Семантика и транзакционность |
|---|---|---|
| Пороги заряда | `/sys/class/power_supply/BAT*/charge_control_start_threshold`, `charge_control_end_threshold` | Запись с сохранением предыдущих значений в `ChargingRollback` для отката при ошибке |
| Тип зарядки | `/sys/class/power_supply/BAT*/charge_type` | Токен с проверкой чтения (`write_charging_token_checked`) |
| Профиль зарядки | `/sys/devices/platform/tuxedo_keyboard/charging_profile/{charging_profiles_available,charging_profile}` | Проверка принадлежности списку `*_available` перед записью |
| Приоритет зарядки | `/sys/devices/platform/tuxedo_keyboard/charging_priority/{charging_priorities_available,charging_priority}` | Проверка принадлежности списку `*_available` перед записью |

### 6.2. Подсветка и частота обновления дисплея

| Подсистема | Механизм / пути | Детали реализации |
|---|---|---|
| Подсветка (`uccd`) | `/sys/class/backlight/*` (`brightness`, `actual_brightness`, `max_brightness`, `type`) | Выбор устройства по `score = topology_score * 10 + type_bonus` (внутренний DRM-коннектор + приоритет `raw(2) > platform(1) > firmware(0)`). Для `amdgpu_bl*` применяется инверсия `max_val - raw`. Верификация рампы: до `250 ms` с шагом `5 ms` и откатом при несовпадении |
| Режимы дисплея (`uccd`) | `/sys/class/drm/card*-*/{status,modes,mode}` | Приоритет внутренних панелей (`eDP*`, `LVDS*`, `DSI*`) со `status == connected`; экспорт `GetDisplayModesJSON` |
| Частота обновления и DPMS (`ucc-session-agent`) | **Hyprland**: `hyprctl` (`dispatch dpms on/off <mon>`, JSON `monitors` -> `availableModes`); **KDE Plasma**: `kscreen-doctor` (`output.<mon>.enable/disable`); **X11 / прочие**: `RefreshBackend::Unsupported` (без мутаций композитора) | Детект по `XDG_CURRENT_DESKTOP`. Применяется только к внутренним панелям `eDP-*` / `LVDS-*`; проверяется принадлежность к NVIDIA (`0x10de`) в DRM |
| Display MUX (`uwcc-rs` / `uccd`) | **Чтение (`UWCC_IOC_MUX_GET`)**: Primary ACPI `MXDS`/`MXDM` (`NvDDSN20` / `LCD0`), Fallback (`dGPU-only`) корневая DSDT `TPNV` (`\TPNB`, `\TPNL`, `\VEND`, `\DPMF`, `\SDMF`, `\SSMP` + EC `BLSC`). **Запись**: Приоритет 1 — Uniwill EFI `OemMagicVariable` (`9f33f85c-13ca-4fd1-9c4a-96217722c593`, смещение payload `0x62` -> `OemDisplayModeDxe`, `Setup`/`SaSetup`/`PchSetup` + `outb(0x0E, 0xCF9)`, `coldRebootRequired: false`); Приоритет 2 — `UWCC_IOC_MUX_SET` (`MXDM` / `TPNV` `SMI 0xB8` с guard `uwcc_mux_staged_mode`, `REBOOT_COLD` + `FADT CF9 0x0E`, `coldRebootRequired: true`) | На `MECHREVO YAOSHI X6AR55xY` (`BIOS N.1.33MRO62`, `PS8461E`) таблица `NvDDSN20` отсутствует в `dGPU-only`, поэтому чтение состояния выполняется через верифицированный fallback `TPNV`. Штатная запись через `OemMagicVariable` не активирует `TpvDxe` (`outb(0x06, 0xCF9)`) и подтверждена на оборудовании в обе стороны без чёрного экрана (`dGPU-only -> MSHybrid` 38 с, `MSHybrid -> dGPU-only` 36 с). При отсутствии `OemMagicVariable` (включая `coreboot`) `uccd` выполняет fail-closed откат на `UWCC_IOC_MUX_SET` (`MXDM`). |

### 6.3. Политика крышки и пробуждения (`crates/uccd/src/lid.rs`)

| Параметр | Значения / пути | Правила применения |
|---|---|---|
| Действия крышки (`powerDevices.lid.{ac,type_c,bat}`) | `screen_off`, `ignore`, `suspend`, `hibernate`, `poweroff`, `lock` | Default: `ac = ignore`, `type_c = ignore`, `bat = suspend`. Ингибитор `systemd-logind` `handle-lid-switch` удерживается, если действие `!= suspend`. Debounce после отключения AC: `DEFAULT_AC_UNPLUG_DEBOUNCE = 3 s` |
| Дополнительные флаги крышки | `wakeOnlyLidAndKeyboard` (default `true`), `turnOffKeyboardBacklightOnLidClose` (default `true`), `turnOffWaterCoolerLedOnLidClose` (default `false`) | Выключение подсветки клавиатуры / LED СЖО при закрытии крышки |
| `WakeupPolicy` (`sysfs`) | `/sys/devices/.../power/wakeup` (обход до глубины `16`, без перехода по симлинкам, запрет `..`) | При `wakeOnlyLidAndKeyboard = true` включаются **только**: `platform/PNP0C0D:<id>` (ACPI Lid Switch) и `platform/i8042/serio<N>` с `"KBD"` в `description`; все остальные `enabled` переводятся в `disabled` |
| `WakeupPolicy` (`procfs`) | `/proc/acpi/wakeup` | Все устройства со статусом `*enabled` переключаются записью имени устройства `<dev>\n` (однократно на устройство) |

### 6.4. Матрица Power Devices (`ac` / `type_c` / `bat`, `crates/ucc-hardware/src/devices/`)

Все записи проходят строгий белый список (`whitelist.rs`, максимум `2048` устройств, длина имени `<= 512`, запрет `..`, таймаут внешних команд `iw`/`systemctl`/`nvidia-smi` = `3 s`, запуск без shell-интерполяции).

| Тип (`type`) | Разрешённый шаблон `path` | Допустимые значения (`ac_val`, `type_c_val`, `bat_val`) | Способ применения |
|---|---|---|---|
| `pci` | `/sys/bus/pci/devices/[0-9a-fA-F]{4}:[0-9a-fA-F]{2}:[0-9a-fA-F]{2}.[0-7]/power/control` | `on`, `auto` | Запись в `sysfs` |
| `usb` | `/sys/bus/usb/devices/[A-Za-z0-9_.:-]+/power/control` | `on`, `auto` | Запись в `sysfs` |
| `wifi` | Имя интерфейса `1..=32` символов `[A-Za-z0-9_.:-]` | `on`, `off` | `/usr/bin/iw` (или `/usr/sbin/iw`, `/sbin/iw`) |
| `service` | `nvidia-powerd`, `nvidia-powerd.service` | `active`, `inactive` | `/usr/bin/systemctl` |
| `sys` | `/sys/module/snd_hda_intel/parameters/power_save` | Целое `0..=3600` | Запись в `sysfs` |
| `sys` | `/proc/sys/vm/dirty_writeback_centisecs` | Целое `0..=60000` | Запись в `procfs` |
| `sys` | `/proc/sys/kernel/nmi_watchdog` | `0`, `1` | Запись в `procfs` |
| `sys` | `/sys/devices/system/cpu/intel_pstate/no_turbo` | `0`, `1` | Запись в `sysfs` |
| `cpu.{ac,type_c,bat}` | `governor`, `epp`, `aspm`, `noTurbo` | `aspm`: `""`, `default`, `performance`, `powersave`, `powersupersave` (`/sys/module/pcie_aspm/parameters/policy`); `governor`/`epp` по белым спискам раздела 2.1 | Применение при смене режима питания |

---

## 7. Живая приёмка HIL (`v1.2.0-rc.2`)

Проверка выполнена на `MECHREVO YAOSHI Series-X6AR55xY` (`project_id = 0x1A`), ядрах `Linux 7.3.9-1-cachyos` и `6.18.68-1-cachyos-lts`, драйвере `uwcc-dkms 1.2.0`:

| Подсистема / тест | Результат |
|---|---|
| UAPI `/dev/uwcc` | `38/38` PASS (включая `UWCC_IOC_HEARTBEAT`, `is_deadman_lease_claimed()`, `0x0786` `TCC <= 40°C`) |
| `hwmon5` RPM | `20/20` tear-free чтений (`hi -> lo -> hi2`, отсечение `0xFFFF` и `> UWCC_EC_FAN_MAX_VALID_RPM`) |
| `SMRW` и аудит | Нативный `SMRW(0, 12)` подтверждён; `sudo /usr/lib/ucc/ucc-hardware --audit` PASS |
| `--fan-auto` | `0x0751: 0x80 -> 0x00` |
| D-Bus `com` / `de` | Паритет методов и ошибок PASS |
| BLE СЖО `LCT22002` | Roundtrip PASS; `PumpVoltage::V12` (`1`) отклонён на `com` и `de` |
| Подсветка | 126-зонная per-key RGB + Lightbar `048D:7001` (`10–100%`, default `39%`) + `TriggerLightbarNotification` |
| Переключатели | Roundtrip Fn Lock (`0x074E BIT(4)`) и USB веб-камеры |
| `s2idle` suspend/resume | `825 ms`, без предупреждений ядра `uwcc_rs` |
| QEMU/KVM стенды | Clean-room `STAND.DRIVER` и `STAND.TIER2` (`IT5571`, `N133MRO62`) PASS |
