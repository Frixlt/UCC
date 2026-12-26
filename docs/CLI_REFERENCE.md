# CLI Reference (`ucc-cli` и сопутствующие утилиты)

Технический справочник командной строки `ucc-cli` (`crates/ucc-cli`, `v1.3.0-rc.1`) и вспомогательных бинарных файлов `ucc-rusted`.

## 1. Общие сведения о `ucc-cli`

```text
ucc-cli [GLOBAL_FLAGS] <COMMAND> [ARGS...]
```

Запуск без аргументов выводит справку (`arg_required_else_help = true`) и завершается с кодом `1`. Запуск только с `--json` / `-j` без подкоманды выводит `{"ok":false,"error":"No subcommand provided"}` в `stdout` (и сообщение в `stderr`) с кодом `1`.

### Глобальные флаги

| Флаг | Короткий | Алиас | Описание |
|---|---|---|---|
| `--json` | `-j` | — | Вывод структурированного JSON вместо текстовых таблиц (действует глобально до и после подкоманды; распознаётся также до разбора аргументов, чтобы ошибки валидации и парсинга выводились в формате `{"ok":false,"error":"..."}`). |
| `--version` | `-v` | `-V` | Вывод версии `ucc-cli` и завершение с кодом `0`. |
| `--help` | `-h` | — | Вывод справки по CLI или подкоманде и завершение с кодом `0`. |

В режиме `--json`:
- успешные записывающие команды возвращают `{"ok":true}` (в текстовом режиме — `OK` в `stdout`);
- отклонение операции демоном возвращает `{"ok":false,"error":"Command rejected by daemon"}` в `stdout` и `FAILED` в `stderr` (код `1`);
- любые ошибки (валидации, Polkit/D-Bus `AccessDenied`, транспорта D-Bus, таймауты, `UCC_READ_ONLY_PREVIEW`) выводят `{"ok":false,"error":"..."}` в `stdout` и текст ошибки в `stderr`.

### Коды возврата (Exit Codes)

| Код | Категория | Значение |
|---|---|---|
| `0` | Успех | Успешное выполнение команды (включая `--help`, `--version`, `completions`, `man`, `version`), а также штатное завершение при `BrokenPipe` (`SIGPIPE`) на `stdout`. |
| `1` | Валидация / Polkit (`AccessDenied`) / ошибка выполнения | Ошибка разбора аргументов `clap` или локальной валидации (невалидный JSON, выход за диапазон, запрещённый код помпы `1`, недопустимый enum клавиши/действия, `start >= end` и т.п.); отказ авторизации Polkit / D-Bus `AccessDenied` (`org.freedesktop.DBus.Error.AccessDenied`, `org.freedesktop.PolicyKit1.Error.NotAuthorized`, `*.AccessDenied` — как на этапе подключения/проверки `GetDeviceName`, так и при RPC-вызове, с сообщением `Permission denied (Polkit/D-Bus authorization failed): ...`); блокировка записи при активной `UCC_READ_ONLY_PREVIEW`; отклонение операции демоном (`FAILED`); невалидный JSON от демона; прочие нетранспортные ошибки RPC (включая `RPC call deadline exceeded`). |
| `2` | Транспорт / подключение D-Bus | Невозможность подключиться к шине D-Bus, невалидное имя сервиса, таймаут подключения (`2 с`) или проверки `GetDeviceName`, отсутствие владельца сервиса `com.uniwill.uccd` (или `UCCD_DBUS_SERVICE`) на шине (`NameHasOwner == false`), либо транспортная ошибка / разрыв соединения во время RPC (`InputOutput`, `Address`, `Handshake`, `org.freedesktop.DBus.Error.ServiceUnknown`, `org.freedesktop.DBus.Error.NameHasNoOwner`, `org.freedesktop.DBus.Error.Disconnected`). |
| `129` | Сигнал `SIGHUP` | Прерывание сигналом `SIGHUP` (`128 + 1`) на Unix при ожидании временного lease (`profile set --for`) или дочернего процесса (`run`). |
| `130` | Сигнал `SIGINT` | Прерывание сигналом `SIGINT` (`128 + 2`) при ожидании временного lease (`profile set --for`) или дочернего процесса (`run`). |
| `143` | Сигнал `SIGTERM` | Прерывание сигналом `SIGTERM` (`128 + 15`) на Unix при ожидании временного lease (`profile set --for`) или дочернего процесса (`run`). |

При параллельном выполнении нескольких RPC-запросов (например, `status`, `monitor`, `cpu`, `gpu`, `profile`, `fan`) ошибки приоритизируются в порядке: `AccessDenied` (код `1`) → транспортная ошибка D-Bus (код `2`) → первая прочая ошибка (код `1`).

### Переменные окружения и RPC-таймауты

| Переменная | Назначение |
|---|---|
| `UCCD_DBUS_SERVICE` | Переопределяет D-Bus имя сервиса (по умолчанию `com.uniwill.uccd`; пустые/пробельные значения игнорируются). Если `UCCD_DBUS_SESSION` не задана явно, установка `UCCD_DBUS_SERVICE` по умолчанию переключает подключение на `session` bus. |
| `UCCD_DBUS_SESSION` | Явный булев переключатель шины: `1`/`true`/`yes`/`on` — `session` bus, `0`/`false`/`no`/`off` — `system` bus (без учёта регистра; пустые или нераспознанные значения игнорируются). Имеет приоритет над автоматическим выбором `session` bus при заданном `UCCD_DBUS_SERVICE`. |
| `UCCD_PIPE_PATH` | На Windows переопределяет путь Named Pipe для подключения к `uccd` (по умолчанию `\\.\pipe\ucc-rusted`). |
| `UCC_READ_ONLY_PREVIEW` | При активации (`1`/`true`) блокирует все записывающие подкоманды (включая `cpu governor <NAME>`, `cpu epp <PREFERENCE>`, `cpu frequency <MIN> <MAX>`) до обращения к D-Bus с кодом выхода `1`. |

- **Таймауты и параллелизм D-Bus RPC**:
  - этап подключения к шине, `NameHasOwner` и сборка прокси: `2 с`;
  - операции чтения и первичная проверка `GetDeviceName`: `DEFAULT_RPC_TIMEOUT = 12 с` (`with_rpc_timeout`);
  - операции записи: `WRITE_RPC_TIMEOUT = 45 с` (`with_write_rpc_timeout`, с запасом на интерактивную авторизацию Polkit);
  - ограничение параллельных чтений одного клиента: `MAX_CONCURRENT_READ_RPCS = 6` (строго ниже лимита демона `MAX_PER_SENDER_READ_AUTH = 8`).
  - при превышении таймаута RPC возвращается ошибка `RPC call deadline exceeded` (код выхода `1`).
- Команды `completions`, `man`, `version`, `export` и `import` выполняются локально и не требуют запущенного `uccd`.

---

## 2. Подкоманды `ucc-cli`

### 2.1. `status`

Выводит сводку состояния системы: модель устройства, состояние питания, активный профиль, метрики CPU, dGPU, iGPU, яркость, веб-камеру, Fn-Lock, СЖО и зарядку АКБ.

```bash
ucc-cli status
ucc-cli status --json
```

Схема вывода `--json` (недоступные опциональные поля опускаются; `waterCooler.supported`/`enabled`/`fanSpeed`/`pumpLevel` включаются только при поддержке СЖО; секция `charging` включается только при доступности управления зарядкой):

```json
{
  "connected": true,
  "powerState": "power_ac",
  "activeProfile": { "id": "...", "name": "..." },
  "powerPolicy": { "real_power_source": "ac", "current_mode": "ac", "manual_mode": "auto", "profile_state": "power_ac", "water_cooler_connected": false, "registered_apps": [], "revision": 1 },
  "cpu": { "temperature": 55, "frequency": 3200, "power": 24.5, "fanPercent": 35, "fanRPM": 2400 },
  "gpu": { "temperature": 48, "frequency": 1350, "power": 18.2, "fanPercent": 30, "fanRPM": 2100 },
  "igpu": { "temperature": 45, "frequency": 800, "power": 5.1 },
  "hardware": { "displayBrightness": 80, "webcamEnabled": true, "fnLock": false },
  "waterCooler": { "connected": false, "supported": true, "enabled": false, "fanSpeed": 0, "pumpLevel": 4 },
  "charging": { "profile": "balanced", "priority": "battery", "type": "Standard", "startThreshold": 40, "endThreshold": 80 }
}
```

### 2.2. `monitor` (алиас: `mon`)

Периодически выводит однострочную сводку телеметрии CPU и dGPU.

| Флаг | Короткий | По умолчанию | Описание |
|---|---|---|---|
| `--count <N>` | `-n` | `0` | Количество итераций (`0` — бесконечно; значения `< 0` отклоняются с кодом `1`). |
| `--interval <SEC>` | `-i` | `2` | Интервал опроса в секундах (`1..=86400`; значения вне диапазона отклоняются с кодом `1`). |

```bash
ucc-cli monitor
ucc-cli mon -n 10 -i 1
ucc-cli monitor -n 5 --json
```

Схема каждой строки (NDJSON) при `--json` (недоступные метрики имеют значение `null`):

```json
{"cpu":{"fanPercent":35,"frequency":3200,"power":24.5,"temperature":55},"gpu":{"fanPercent":30,"frequency":1350,"power":18.2,"temperature":48}}
```

### 2.3. `profile` (алиас: `prof`)

Управление встроенными и пользовательскими профилями производительности. Без подкоманды выполняется `profile list`.

| Подкоманда | Алиасы | Аргументы | D-Bus метод | Описание |
|---|---|---|---|---|
| `list` | `ls` | — | `GetDefaultProfilesJSON`, `GetCustomProfilesJSON`, `GetProfilesJSON`, `GetActiveProfileJSON` | Список всех профилей с тегами привязок `[AC, BAT, ...]` и активным профилем. |
| `get` | `show`, `active` | `[ID]` | `GetActiveProfileJSON` / списки профилей | Детали активного профиля (если `ID` опущен) или профиля с указанным `ID`. |
| `set` | `activate` | `<ID> [--for <DURATION>]` | `SetActiveProfile` / `AcquireTempProfileLease` + `RenewTempProfileLease` + `ReleaseTempProfileLease` | Активация профиля по `ID`; с `--for` (`30s`, `5m`, `1h30m`, `500ms` или секунды; максимум `86400` с / 24 ч, согласовано с `ucc_contracts::MAX_LEASE_TTL_MS`) берёт серверный `TempProfile` lease с keepalive (и откатом при обрыве/сигнале/истечении срока). |
| `defaults` | `default` | — | `GetDefaultProfilesJSON` | Список встроенных профилей. |
| `customs` | `custom` | — | `GetCustomProfilesJSON` | Список пользовательских профилей. |
| `apply` | — | `<JSON>` | `ApplyProfile` | Применение профиля напрямую из JSON-строки. До обращения к D-Bus выполняются локальный разбор JSON, проверка безопасности помпы (`ucc_contracts::validate_profile_pump_safety`, отклоняет запрещённый `PumpVoltage::V12` / код `1`) и `ucc_dbus::validate_profile_json`. |
| `save` | `create` | `<JSON>` | `SaveCustomProfile` | Сохранение пользовательского профиля из JSON-строки. До обращения к D-Bus выполняются локальный разбор JSON, проверка безопасности помпы (`ucc_contracts::validate_profile_pump_safety`, отклоняет запрещённый `PumpVoltage::V12` / код `1`) и `ucc_dbus::validate_profile_json`. |
| `delete` | `del`, `rm` | `<ID>` | `DeleteCustomProfile` | Удаление пользовательского профиля по `ID`. |

Схема `--json` для `profile list`: `{"builtin": [...], "custom": [...], "active": {...}}`. Для `get` — объект `UccProfile`; для `defaults`/`customs` — JSON-массив `UccProfile[]`.

```bash
ucc-cli profile list --json
ucc-cli prof get
ucc-cli profile set __balanced__
ucc-cli profile set __performance__ --for 15m
ucc-cli profile delete custom-gaming
```

### 2.4. `statemap` (алиас: `state-map`)

Просмотр настроек и привязка профилей к состояниям питания (`power_ac`, `power_bat`, `power_wc`, `power_type_c`). Без подкоманды выполняется `statemap get`.

| Подкоманда | Алиасы | Аргументы | D-Bus метод | Описание |
|---|---|---|---|---|
| `get` | `show` | — | `GetSettingsJSON` | Вывод таблицы `stateMap` и флагов подсистем. При `--json` — полный объект `GetSettingsJSON`. |
| `set` | — | `<STATE> <PROFILE_ID>` | `SetStateMap` | Привязка состояния питания (`power_ac`, `power_bat`, `power_wc`, `power_type_c`) к `PROFILE_ID`. |

```bash
ucc-cli statemap get --json
ucc-cli state-map set power_bat __quiet__
```

### 2.5. `fan`

Управление профилями и кривыми вентиляторов. Без подкоманды выполняется `fan list`.

| Подкоманда | Алиасы | Аргументы | D-Bus метод | Описание |
|---|---|---|---|---|
| `list` | `ls` | — | `GetFanProfileNames`, `GetCustomFanProfilesJSON` | Список встроенных и пользовательских профилей вентиляторов. При `--json`: `{"builtin": [...], "custom": [...]}`. |
| `get` | `show` | `<ID>` | `GetFanProfile` / `GetCustomFanProfilesJSON` | Таблицы кривых (`tableCPU`, `tableGPU`, `tablePump`, `tableWaterCoolerFan`). При `--json` — объект кривых. |
| `set` | `activate` | `<ID>` | `ApplyFanProfiles` | Загружает профиль по `ID`, преобразует ключи `tableCPU->cpu`, `tableGPU->gpu`, `tablePump->pump`, `tableWaterCoolerFan->waterCoolerFan`, добавляет `"fanProfileId"` и применяет. |
| `apply` | — | `<JSON>` | `ApplyFanProfiles` | Прямое применение JSON с таблицами кривых. До обращения к D-Bus выполняются локальный разбор JSON и проверка безопасности помпы (`ucc_contracts::validate_fan_profile_pump_safety`, отклоняет запрещённый `PumpVoltage::V12` / код `1`). |
| `revert` | — | — | `RevertFanProfiles` | Возврат кривых вентиляторов к значениям по умолчанию активного профиля. |

```bash
ucc-cli fan list
ucc-cli fan get Balanced --json
ucc-cli fan set Balanced
ucc-cli fan revert
```

### 2.6. `cooler` (алиасы: `watercooler`, `wc`)

Управление внешней системой жидкостного охлаждения (LCT). Без подкоманды выполняется `cooler status`.

| Подкоманда | Алиасы | Аргументы | D-Bus метод | Описание |
|---|---|---|---|---|
| `status` | — | — | `GetWaterCoolerSupported`, `GetWaterCoolerConnected`, `IsWaterCoolerEnabled`, `GetWaterCoolerFanSpeed`, `GetWaterCoolerPumpLevel` | Статус СЖО. При `--json`: `{"supported", "connected", "enabled", "fanSpeed", "pumpLevel"}`. |
| `enable` | `on` | — | `EnableWaterCooler(true)` | Включение подключения СЖО. |
| `disable` | `off` | — | `EnableWaterCooler(false)` | Отключение СЖО. |
| `fan` | — | `<PERCENT>` (`0..=100`) | `SetWaterCoolerFanSpeed` | Скорость вентилятора СЖО в %. |
| `pump` | — | `<CODE>` | `SetWaterCoolerPumpVoltage` | Код напряжения помпы: `0`=11V High, `2`=7V Low, `3`=8V Med, `4`=Off. Запрещённый `PumpVoltage::V12` (код `1`) и любые прочие значения отклоняются локально (`validate_pump_code` / `ucc_dbus::is_valid_pump_voltage_code`) с кодом `1`. |
| `led` | — | `<R> <G> <B>` (`0..=255`) `<MODE>` (`0..=3`) | `SetWaterCoolerLEDColor` | Цвет RGB (`0..=255`) и режим (`0..=3`: `0=static`, `1=breathe`, `2=colorful`, `3=breathe_color`). |
| `led-off` | `led_off` | — | `TurnOffWaterCoolerLED` | Выключение LED СЖО. |

```bash
ucc-cli wc status --json
ucc-cli cooler enable
ucc-cli cooler fan 60
ucc-cli cooler pump 3
ucc-cli cooler led 0 128 255 0
ucc-cli cooler led-off
```

### 2.7. `cpu`

Информация о CPU, доступных governors, EPP и пределах частот. Без подкоманды выполняется `cpu status`.

| Подкоманда | Аргументы | D-Bus метод | Описание |
|---|---|---|---|
| `status` | — | `GetCpuCoreCount`, `GetFanDataCPU`, `GetCpuFrequencyMHz`, `GetCpuPowerValuesJSON`, `GetAvailableGovernors`, `GetAvailableEPPs`, `GetCpuFrequencyLimitsJSON` | Полная сводка CPU. При `--json`: `{"coreCount", "temperature", "frequency", "power", "availableGovernors", "availableEPPs", "minFrequencyMHz", "maxFrequencyMHz"}`. |
| `governor` | `[NAME]` | `GetAvailableGovernors` | Без аргумента — выводит список доступных governors (JSON-массив при `--json`). С аргументом возвращает код `1` (прямая запись через D-Bus не поддерживается, настройка выполняется через профиль). |
| `epp` | `[PREFERENCE]` | `GetAvailableEPPs` | Без аргумента — выводит список доступных EPP (JSON-массив при `--json`). С аргументом возвращает код `1` (прямая запись через D-Bus не поддерживается, настройка выполняется через профиль). |
| `frequency` | `<MIN> <MAX>` (`>= 0`, МГц) | — | Возвращает код `1`: прямая установка частот через D-Bus не поддерживается, выполняется через профиль. |

```bash
ucc-cli cpu status --json
ucc-cli cpu governor
ucc-cli cpu epp --json
```

### 2.8. `gpu`

Вывод телеметрии дискретного GPU, контроллера NVIDIA Power Control (cTGP) и встроенного GPU.

```bash
ucc-cli gpu
ucc-cli gpu --json
```

Схема `--json`:

```json
{
  "dgpu": { "temperature": 48, "frequency": 1350, "power": 18.2, "fanPercent": 30, "fanRPM": 2100 },
  "nvidiaPowerControl": { "available": true, "maxPowerLimit": 140, "defaultPowerLimit": 115, "ctgpOffset": 15 },
  "igpu": { "temperature": 45, "frequency": 800, "power": 5.1 }
}
```

### 2.8a. `dgpu-tuning`

Управление тюнингом и андервольтингом NVIDIA dGPU (`crates/ucc-cli/src/commands/dgpu_tuning.rs`).

| Подкоманда | Аргументы / флаги | D-Bus метод | Описание |
|---|---|---|---|
| `status` | — | `GetDGpuTuningJSON` | Текущее состояние тюнинга dGPU и кривой V/F. |
| `set` | `--core-offset <MHz> --mem-offset <MHz> [--lock-min <MHz> --lock-max <MHz>]` | `SetDGpuTuningJSON` | Применение смещений частот ядра/VRAM и опциональной фиксации диапазона частот (`--lock-min` и `--lock-max` задаются только парой, `min <= max`). |
| `undervolt` | `--boost <MHz> --max-mv <mV> [--mem-offset <MHz>]` | `SetDGpuTuningJSON` | Андервольтинг сглаживанием кривой V/F в 1 клик (`undervoltFlatten`). |
| `reset` | — | `ResetDGpuTuning` | Сброс всех смещений частот, ограничений и кривой V/F к заводским значениям. |

```bash
ucc-cli dgpu-tuning status --json
ucc-cli dgpu-tuning set --core-offset -100 --mem-offset 500
ucc-cli dgpu-tuning undervolt --boost 150 --max-mv 925 --mem-offset 300
ucc-cli dgpu-tuning reset
```

На Windows подкоманды `dgpu-tuning` возвращают ошибку с кодом `1` (`not supported on Windows`).

### 2.9. `power`

Чтение политики питания и переключение ручного режима питания.

| Подкоманда | Аргументы | D-Bus метод | Описание |
|---|---|---|---|
| `status` | — | `GetPowerPolicyJSON` | Вывод JSON политики питания (при `--json` — с форматированием). |
| `mode` | `<MODE>` | `SetManualPowerMode` | Установка ручного режима (`auto`, `ac`, `type_c` / алиас `type-c`, `bat`). |

```bash
ucc-cli power status --json
ucc-cli power mode ac
ucc-cli power mode auto
```

### 2.10. `power-limits` (алиас: `odm`)

Вывод ODM-лимитов мощности CPU (PL1 Sustained, PL2 Boost, PL4 Peak) через `ODMPowerLimitsJSON`.

```bash
ucc-cli power-limits
ucc-cli odm --json
```

### 2.11. `charging` (алиас: `charge`)

Управление профилями, приоритетами и порогами зарядки аккумулятора. Без подкоманды выполняется `charging status`.

| Подкоманда | Алиасы | Аргументы | D-Bus метод | Описание |
|---|---|---|---|---|
| `status` | — | — | `GetCurrentChargingProfile`, `GetChargingProfilesAvailable`, `GetCurrentChargingPriority`, `GetChargingPrioritiesAvailable`, `GetChargeType`, `GetChargeStartThreshold`, `GetChargeEndThreshold`, `GetChargeEndAvailableThresholds` | Текущее состояние зарядки. При `--json`: `{"available", "profile", "priority", "type", "startThreshold", "endThreshold", "availableProfiles", "availablePriorities"}`. |
| `set-profile` | `set_profile` | `<PROFILE>` | `SetChargingProfile` | Установка профиля зарядки. |
| `set-priority` | `set_priority` | `<PRIORITY>` | `SetChargingPriority` | Установка приоритета зарядки. |
| `set-thresholds` | `set_thresholds` | `<START> <END>` | `SetChargeStartThreshold`, `SetChargeEndThreshold` | Установка порогов (`start` в `20..=95`, `end` в `20..=100`, `start < end`). Применяет пороги в безопасном порядке относительно предыдущих `start`/`end` (с fallback, если предыдущие пороги недоступны) и откатывает первый порог при ошибке второго. На оборудовании, поддерживающем только верхний порог (`end-only`), выводит предупреждение в `stderr`, пропускает `start`, применяет `end`, завершается с кодом `0` и в режиме `--json` возвращает `{"ok":true,"partial":true,"appliedStart":false,"appliedEnd":true,"warning":"..."}` (в текстовом режиме — `OK`). Требует Polkit `manage-hardware`. |

```bash
ucc-cli charging status --json
ucc-cli charge set-profile balanced
ucc-cli charging set-thresholds 40 80
```

### 2.12. `keyboard` (алиас: `kb`)

Управление подсветкой клавиатуры и сохранёнными профилями подсветки. Без подкоманды выполняется `keyboard info`.

| Подкоманда | Алиасы | Аргументы | D-Bus метод | Описание |
|---|---|---|---|---|
| `info` | `caps` | — | `GetKeyboardBacklightCapabilitiesJSON` | Возможности подсветки (зоны, максимумы каналов, режимы). При `--json` — объект capabilities. |
| `get` | `show` | — | `GetKeyboardBacklightStatesJSON` | Текущее состояние зон (единый цвет или таблица по зонам). При `--json` — JSON состояний. |
| `set` | — | `<JSON>` | `SetKeyboardBacklightStatesJSON` | Применение конфигурации подсветки из JSON (JSON валидируется локально до обращения к D-Bus). |
| `color` | — | `<R> <G> <B> [BRIGHTNESS]` | `GetKeyboardBacklightCapabilitiesJSON`, `SetKeyboardBacklightStatesJSON` | Установка статического цвета (`mode: 0`, `R/G/B` в `0..=255`) на все зоны (число зон ограничивается `1..=256`); `BRIGHTNESS` проверяется по `0..=maxBrightness` из capabilities (по умолчанию `min(128, maxBrightness)`; при `maxBrightness == 0` отклоняется с кодом `1`). |
| `profiles` | `profile-list`, `ls` | — | `GetCustomKeyboardProfilesJSON` | Список пользовательских профилей подсветки с тегами привязок `[AC, ...]`. |
| `activate` | `use` | `<ID>` | `GetCustomKeyboardProfilesJSON`, `SetKeyboardBacklightStatesJSON` | Активация сохранённого профиля по `id` или `name`. |

```bash
ucc-cli kb info --json
ucc-cli keyboard get
ucc-cli keyboard color 255 128 0 200
ucc-cli keyboard activate night-amber
```

### 2.13. `lightbar`

Управление передней RGB-полосой Lightbar.

| Подкоманда | Аргументы | D-Bus метод | Описание |
|---|---|---|---|
| `get` | — | `GetLightbarSettingsJSON` | Чтение конфигурации Lightbar. |
| `status` | — | `GetLightbarStatusJSON` | Чтение текущего состояния Lightbar. |
| `set` | `<JSON>` | `SetLightbarSettingsJSON` | Применение настроек Lightbar из JSON (JSON валидируется локально до обращения к D-Bus). |
| `test` | — | `TriggerLightbarAnimation(true)` | Принудительный запуск тестовой анимации. |
| `notify` | — | `TriggerLightbarAnimation(false)` | Запуск анимации уведомления (с учётом `managed`/`silent_mode`). |
| `power-limit` | `get` / `set <PCT>` | `GetLightbarPowerLimitPercent` / `SetLightbarPowerLimitPercent` | Ограничитель мощности Lightbar (`10..=100%`, по умолчанию `39%`). На Windows возвращает ошибку с кодом `1`. |
| `battery` | — | EC extension | Состояние батареи Lightbar. На Windows возвращает ошибку с кодом `1`. |

```bash
ucc-cli lightbar get --json
ucc-cli lightbar status --json
ucc-cli lightbar test
```

### 2.14. `brightness` (алиас: `br`)

| Подкоманда | Аргументы | D-Bus метод | Вывод (текст / `--json`) |
|---|---|---|---|
| `get` | — | `GetDisplayBrightness` | `<VALUE>` / `{"brightness": 80}` (если яркость не поддерживается, возвращает код `1`). |
| `set` | `<VALUE>` (`0..=100`) | `SetDisplayBrightness` | `OK` / `FAILED` (в `--json`: `{"ok":true}` / `{"ok":false,"error":"..."}`). |

```bash
ucc-cli br get --json
ucc-cli brightness set 75
```

### 2.15. `webcam`

| Подкоманда | Аргументы | D-Bus метод | Вывод (текст / `--json`) |
|---|---|---|---|
| `get` | — | `GetWebcamSWStatus` | `enabled`/`disabled` / `{"webcamEnabled": true}`. |
| `set` | `<VALUE>` (`on`/`off`, `true`/`false`, `1`/`0`, `yes`/`no`, `enable`/`enabled`, `disable`/`disabled`) | `SetWebcam` | `OK` / `FAILED` (в `--json`: `{"ok":true}` / `{"ok":false,"error":"..."}`). |

```bash
ucc-cli webcam get --json
ucc-cli webcam set off
```

### 2.16. `fnlock` (алиас: `fn-lock`)

| Подкоманда | Аргументы | D-Bus метод | Вывод (текст / `--json`) |
|---|---|---|---|
| `get` | — | `GetFnLockStatus` | `on`/`off` / `{"fnLock": false}`. |
| `set` | `<VALUE>` (`on`/`off`, `true`/`false`, `1`/`0`, `yes`/`no`, `enable`/`enabled`, `disable`/`disabled`) | `SetFnLockStatus` | `OK` / `FAILED` (в `--json`: `{"ok":true}` / `{"ok":false,"error":"..."}`). |

```bash
ucc-cli fnlock get --json
ucc-cli fn-lock set on
```

### 2.17. `devices`

Управление подсистемой энергосбережения периферийных устройств (`powerDevices`).

| Подкоманда | Аргументы | D-Bus метод | Описание |
|---|---|---|---|
| `get` | — | `GetPowerDeviceSettingsJSON` | Чтение настроек устройств питания. |
| `status` | — | `GetPowerDeviceStatusJSON` | Чтение текущего статуса устройств питания. |
| `scan` | — | `ScanPowerDevices` | Запуск сканирования sysfs-устройств. |
| `set` | `<JSON>` | `SetPowerDeviceSettingsJSON` | Запись настроек устройств питания из JSON (JSON валидируется локально до обращения к D-Bus). |

```bash
ucc-cli devices status --json
ucc-cli devices scan
```

### 2.18. `hotkeys` (алиас: `hotkey`)

Переназначение 7 аппаратных WMI-клавиш.

| Подкоманда | Алиасы | Аргументы | D-Bus метод | Описание |
|---|---|---|---|---|
| `list` | `ls`, `get`, `show` | — | `GetHotkeyActionsJSON` | Вывод текущих привязок всех 7 аппаратных клавиш (при `--json` — JSON-объект ключ → действие). |
| `set` | — | `<KEY> <ACTION>` | `SetHotkeyAction` | Назначение действия для указанной клавиши (оба аргумента проверяются локально через `ValueEnum`). |

Допустимые значения `<KEY>` (`HotkeyKeyArg`):
- `mode_button` — Performance Mode (`0x00B0`)
- `fn_f2` — Fn+F2 (Win-Lock)
- `fn_f4` — Fn+F4 (`0x00A4`)
- `fn_f6` — Fn+F6 (Kbd Brightness -)
- `fn_f7` — Fn+F7 (Kbd Brightness +)
- `camera` — Camera (`Sc` / `0x00CF`)
- `fan_boost` — Fan Boost (`0x00A7`)

Допустимые значения `<ACTION>` (`HotkeyActionArg`):
- `default`, `firmware` (допустимо только для `mode_button`; для остальных клавиш отклоняется локально с кодом `1`), `disabled`, `lock_screen`, `cycle_profiles`, `toggle_custom_max`, `toggle_webcam`, `toggle_win_lock`, `emit_key_f13`, `emit_key_f14`, `emit_key_f15`, `emit_key_f16`, `emit_key_f17`, `emit_key_f18`, `emit_key_f19`, `emit_key_f20`.

```bash
ucc-cli hotkeys list --json
ucc-cli hotkey set mode_button cycle_profiles
ucc-cli hotkeys set fn_f4 emit_key_f13
```

### 2.19. `run`, `export`, `import`, `reset`

Команды запуска приложений с временным профилем, переноса конфигурации между Linux и Windows 11 и безопасного сброса:

| Подкоманда | Аргументы и флаги | Описание |
|---|---|---|
| `run` | `[-p/--profile <PROFILE_ID>] -- <COMMAND...>` | Запускает дочернюю команду (например, Steam `%command%`) с опциональным временным профилем на время её выполнения. При завершении восстанавливает предыдущий профиль и возвращает код выхода дочернего процесса (`128 + signal` при завершении по сигналу). |
| `export` | `[-o/--output <PATH>] [--platform auto\|linux\|windows] [--config <PATH>] [--schema <1.2\|1.0>]` | Экспортирует конфигурацию UCC в переносимый JSON-пакет (`format: "ucc-portable-bundle"`, `schemaVersion`, `sourcePlatform`, `settings`) в `stdout` или в файл `--output`. При `--json` и заданном `--output` выводит `{"ok":true,"output":"...","schemaVersion":"...","sourcePlatform":"..."}`. |
| `import` | `<INPUT> [--config <PATH>] [--downgrade-to-v1-0] [--dry-run]` | Импортирует переносимый пакет конфигурации или `settings.json` с валидацией (поддерживает `--dry-run` и явный даунгрейд до `v1.0` с проверкой журнала транзакций и `revocation_floor.json`). При `--json` выводит `{"ok":true,"dryRun":false,"sourcePlatform":"...","targetPlatform":"...","schemaVersion":"..."}`. |
| `reset` | `--safe` | Сбрасывает ручные переопределения вентиляторов и переводит систему в безопасный сбалансированный профиль (`__office__`; флаг `--safe` обязателен для подтверждения, иначе код `1`). При `--json` выводит `{"ok":true,"mode":"safe","fanProfilesReverted":true,"activeProfileId":"__office__"}`. |

### 2.20. `diagnostics`

Комбинированная диагностика демона (`GetDiagnosticsJSON`) и расширенного EC-интерфейса (`GetEcDiagnosticsJSON`).

```bash
ucc-cli diagnostics
ucc-cli diagnostics --json
```

Поведение и обработка ошибок:
- **Успех (Linux):** возвращает `{"diagnostics":{...},"ec_diagnostics":{...}}` без верхнеуровневых полей `ok`/`error` и завершается с кодом `0`.
- **Ошибка EC-диагностики (Linux):** если не удалось создать EC-клиент или завершился ошибкой вызов `GetEcDiagnosticsJSON` (либо вернулся невалидный JSON), основная диагностика демона `diagnostics` **сохраняется**, а JSON содержит верхнеуровневые поля `"ok":false` и `"error":"..."` вместе с `"ec_diagnostics":{"ok":false,"error":"..."}`. Сообщение также пишется в `stderr`, код выхода классифицируется стандартно: `2` для транспортных ошибок D-Bus, `1` для `AccessDenied`, невалидного JSON и прочих ошибок.
- **Асимметрия заглушек на Windows:** на Windows подкоманда `diagnostics` **не** возвращает ошибку и завершается с кодом **`0`**, выводя `ec_diagnostics: {"ok":false,"error":"unsupported on Windows"}`. Для сравнения, заглушки `ucc-cli ec`, `ucc-cli lightbar power-limit` и `ucc-cli lightbar battery` на Windows завершаются с кодом **`1`** (`{"ok":false,"error":"... not supported on Windows"}`).

### 2.21. `completions`, `man`, `version`

Локальные подкоманды (не требуют запущенного `uccd` и подключения к D-Bus):

| Подкоманда | Аргументы | Описание |
|---|---|---|
| `completions` | `<SHELL>` (`bash`, `zsh`, `fish`, `powershell`, `elvish`) | Генерация скрипта автодополнения в `stdout` через `clap_complete`. |
| `man` | — | Генерация man-страницы в формате groff в `stdout` через `clap_mangen`. |
| `version` | — | Вывод `ucc-cli <CARGO_PKG_VERSION>` в `stdout` (при `--json`: `{"version":"<CARGO_PKG_VERSION>"}`). |

---

## 3. Сопутствующие бинарные утилиты

### 3.1. `uccd` (`crates/uccd/src/main.rs`)

Системный демон управления оборудованием и D-Bus сервер `com.uniwill.uccd` / `de.uniwill.uccd`.

```text
uccd [OPTIONS]
```

| Флаг | Описание |
|---|---|
| `-v`, `--version` | Вывод версии `uccd` и выход с кодом `0`. |
| `-h`, `--help` | Вывод справки и выход с кодом `0`. |
| `--start` | Запуск демона (режим по умолчанию). |
| `--debug` | Запуск с подробным логированием (`debug,zbus=info`). |
| `--stop` | Остановка работающего экземпляра по PID-файлу на Unix (`SIGTERM`, ожидание 5 с, затем `SIGKILL`; на Windows управление службой выполняется через SCM). |
| `--console` | *(Windows)* Запуск в интерактивном консольном режиме вместо Windows Service Control Manager (SCM). |

- **PID-файл**: `/run/ucc/uccd.pid` (fallback при отсутствии прав записи: `/run/uccd.pid`, `$XDG_RUNTIME_DIR/uccd.pid`, `/run/user/<euid>/uccd.pid`). Проверяются отсутствие symlink (`O_NOFOLLOW`), владелец и `/proc/<pid>/comm == "uccd"`.
- **Переменные окружения**:
  - `RUST_LOG` — фильтр `tracing_subscriber` (по умолчанию `info`; перекрывается флагом `--debug`).
  - `UCC_ALLOW_SESSION_BUS=1` — разрешает fallback на сессионную шину D-Bus при запуске не от `root`.
  - `UCC_OFFLOAD_QUEUE_TIMEOUT_MS` — таймаут ожидания слота в D-Bus offload lane (по умолчанию `500` мс, минимум `100` мс).
- **Завершение**: обработка `SIGINT` и `SIGTERM` с ограниченным таймаутом остановки (`5` с).

### 3.2. `ucc-sleep` (`crates/uccd/src/bin/ucc-sleep.rs`)

Привилегированный (`root`-only) помощник systemd sleep/resume для сохранения и восстановления временного состояния демона при засыпании.

```text
ucc-sleep prepare|resume
```

- `prepare`: применяет политику пробуждения (`wakeOnlyLidAndKeyboard` из конфигурации), захватывает `manual_mode` и `IsWaterCoolerEnabled` по системному D-Bus (таймаут 5 с), сохраняет состояние в `SleepStateStore` и останавливает `uccd.service`.
- `resume`: запускает `uccd.service` (если был активен до сна) и восстанавливает сохранённое состояние.
- **Переменные окружения**: `UCC_SYSTEMCTL` (переопределение пути к `systemctl`, по умолчанию `/usr/bin/systemctl` или `systemctl`; таймаут каждого вызова — 20 с).
- **Ограничения**: требует `geteuid() == 0`; отключён в режиме read-only preview. Коды возврата: `0` — успех, `1` — ошибка аргументов, прав или выполнения.

### 3.3. `ucc-hardware` (`crates/uccd/src/bin/ucc-hardware.rs`)

Привилегированный инструмент прямой диагностики аппаратного бэкенда (`select_platform_backend`: `UCC_PLATFORM_BACKEND` → `settings.platformBackend` → `auto`: `/dev/uwcc` → `/dev/tuxedo_io`) и аварийного восстановления автоматического управления вентиляторами (используется в `ExecStopPost` systemd-юнита).

```text
ucc-hardware --audit | --fan-auto
```

| Флаг | Действие |
|---|---|
| `--audit` | Считывает температуру и EC duty cycle для всех вентиляторов (`fan=<i> EC-duty=<val> temp=<val>`). |
| `--fan-auto` | Отключает `PWUP` и `0x0741 BIT(0)` (`set_mode_enable(false)`), возвращает управление вентиляторами прошивке (`set_fans_auto()`), выводит `Firmware fan control restore: OK|FAILED` (пропускается при `UCC_READ_ONLY_PREVIEW`). |

Коды возврата: `0` — успех, `1` — аппаратная ошибка чтения/записи, `2` — неверные аргументы, `4` — поддерживаемый аппаратный бэкенд (`/dev/uwcc` или `/dev/tuxedo_io`) недоступен.

### 3.4. `ucc-import-check` (`crates/uccd/src/bin/ucc-import-check.rs`)

Офлайн-валидатор импорта конфигурации. Не обращается к оборудованию, D-Bus и установленным файлам настроек.

```text
ucc-import-check <SETTINGS_JSON> <CAPABILITIES_JSON>
```

Проверяет размер входных файлов (лимит `8 MiB`), синтаксис `UccSettings`, секции `powerDevices` и `lightbar`, соответствие `keyboardBacklightStates` и `customKeyboardProfiles` числу зон и `maxBrightness`/`ledIds` из `CAPABILITIES_JSON`, диапазоны и монотонность (`temp > prev_temp`, `speed >= prev_speed`) точек кривых `customFanProfiles` (`temp` `-20..=150`, `speed` `0..=100` для вентиляторов и `0..=3` для `tablePump`/`pump`), валидность всех профилей и наличие привязок `power_ac`, `power_type_c`, `power_bat` в `stateMap`.

- Успешный вывод (`exit 0`): `{"ok":true,"profiles":3,"keyboardZones":<N>,"devices":<M>}`.
- Коды возврата: `0` — валидно, `1` — импорт отклонён (причина в `stderr`), `2` — неверное число аргументов.

### 3.5. `ucc-desktop-tray` (`crates/ucc-desktop/src/main.rs`)

Иконка системного трея (`StatusNotifierItem`) для быстрого переключения привязанных профилей, авторежима вентиляторов, СЖО и запуска GUI.

```text
ucc-desktop-tray [--preview] [-h|--help] [-V|--version]
```

| Флаг | Описание |
|---|---|
| `--preview` | Режим предпросмотра (регистрирует имя `com.uniwill.UccDesktopTrayPreview`, игнорирует мутирующие действия). |
| `-h`, `--help` | Вывод краткой справки и выход. |
| `-V`, `--version` | Вывод версии и выход. |

- **Singleton на сессионной шине**: `com.uniwill.UccDesktopTray` (в preview — `com.uniwill.UccDesktopTrayPreview`).
- **Переменные окружения**: `UCC_PREVIEW` (`1`/`true`), `UCCD_DBUS_SERVICE`, `UCCD_DBUS_SESSION`, `UCC_DBUS_TIMEOUT_MS`, `UCC_DBUS_WRITE_TIMEOUT_MS`, `XDG_ACTIVATION_TOKEN`.
- **Защита**: отказывается запускаться от `root` (`exit 1`). При недоступности сессионной шины завершается с кодом `2`.

### 3.6. `ucc-session-agent` (`crates/ucc-session-agent/src/main.rs`)

Фоновый сессионный агент: транслирует уведомления рабочего стола на Lightbar, отслеживает `GetDriverHealthJSON`, выводит уведомления о смене источника питания и предлагает переключение частоты обновления экрана (KDE/Hyprland), а также обрабатывает события закрытия крышки (`logind` / `UPower`).

```text
ucc-session-agent [-h|--help] [-V|--version]
```

- **Блокировка единственного экземпляра**: `flock` на `$XDG_RUNTIME_DIR/ucc-session-agent.lock` (fallback `/tmp/ucc-session-agent-<euid>/ucc-session-agent.lock` в приватном каталоге с `O_NOFOLLOW | O_NONBLOCK` и правами `0600`).
- **Переменные окружения**: `UCCD_DBUS_SERVICE`, `UCCD_DBUS_SESSION`, `UCC_DBUS_TIMEOUT_MS`, `UCC_DBUS_WRITE_TIMEOUT_MS`, `UCC_HEALTH_POLL_MS`, `UCC_LID_BUS_SESSION` (переключает подписку `login1`/`UPower` на сессионную шину для тестов).
- **Коды возврата**: `0` — нормальное завершение (сигнал остановки, `--help`/`--version`, уже запущенный экземпляр или режим read-only preview), `1` — ошибка захвата lock-файла единственного экземпляра. При отказе подключения к D-Bus `uccd` (или сессионной/системной шины) агент **не** завершается с ошибкой: он логирует предупреждение и остаётся работать, автоматически переподключаясь с экспоненциальным backoff.

---

## 4. Автодополнение оболочек и man-страница

### Генерация автодополнений (`bash`, `zsh`, `fish`)

```bash
# Bash
ucc-cli completions bash | sudo tee /usr/share/bash-completion/completions/ucc-cli >/dev/null

# Zsh
ucc-cli completions zsh | sudo tee /usr/share/zsh/site-functions/_ucc-cli >/dev/null

# Fish
ucc-cli completions fish | sudo tee /usr/share/fish/vendor_completions.d/ucc-cli.fish >/dev/null
```

Также поддерживаются цели `powershell` и `elvish` (`ucc-cli completions <shell>`). Все скрипты автодополнения генерируются динамически бинарником `ucc-cli`.

### Man-страница (`ucc-cli.1`)

Актуальная man-страница генерируется напрямую из определений `clap` (и устанавливается пакетами в `/usr/share/man/man1/ucc-cli.1`):

```bash
ucc-cli man > ucc-cli.1
man ./ucc-cli.1
```
