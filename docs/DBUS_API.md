# D-Bus API Reference (`uccd`)

Техническая спецификация D-Bus-интерфейса и кроссплатформенного IPC демона `uccd` (реализация `crates/ucc-dbus`, `crates/uccd`).

## 1. Адресация на шине и регистрация

На Linux демон `uccd` работает на системной шине D-Bus (`system` bus). При заданной переменной `UCC_ALLOW_SESSION_BUS=1` и запуске от непривилегированного пользователя (`geteuid() != 0`) допускается fallback на сессионную шину (`session` bus). На Windows аналогичная поверхность из 161 метода экспортируется через Windows Named Pipe `\\.\pipe\ucc-rusted` (см. раздел 6).

| Параметр | Основное значение (primary) | Устаревший псевдоним (legacy alias) |
|---|---|---|
| Bus Name (well-known name) | `com.uniwill.uccd` | `de.uniwill.uccd` |
| Object Path | `/com/uniwill/uccd` | `/de/uniwill/uccd` |
| Interface Name | `com.uniwill.uccd` | `de.uniwill.uccd` |

Регистрация объектов (`ucc_dbus::register_uccd_service`) выполняется до запроса well-known имени, чтобы `Type=dbus` активация systemd немедленно видела готовые endpoints:

- На `/com/uniwill/uccd` зарегистрированы оба интерфейса: `com.uniwill.uccd` (`UccdInterface`) и `de.uniwill.uccd` (`UccdLegacyInterface`).
- На `/de/uniwill/uccd` зарегистрированы оба интерфейса: `com.uniwill.uccd` и `de.uniwill.uccd`.
- Все 7 сигналов транслируются одновременно в оба интерфейса на обоих путях через `DaemonRuntime`.

### Политика шины D-Bus (`uccd/com.uniwill.uccd.conf`)

- Пользователь `root`: разрешено владение именами `com.uniwill.uccd` и `de.uniwill.uccd`, отправка вызовов и приём сообщений.
- Контекст `default`:
  - разрешены `method_call` к `com.uniwill.uccd` и `de.uniwill.uccd` по интерфейсам `com.uniwill.uccd`, `de.uniwill.uccd`, `org.freedesktop.DBus.Introspectable`, `org.freedesktop.DBus.Properties`, `org.freedesktop.DBus.Peer`;
  - разрешён приём `signal` от `com.uniwill.uccd` и от `de.uniwill.uccd` по обоим интерфейсам (`com.uniwill.uccd`, `de.uniwill.uccd`).

---

## 2. Модель авторизации Polkit и ограничения нагрузки

Авторизация всех 161 метода (`137` v1.2 + `21` v2 EC метода + `GetDGpuTuningJSON` + `SetDGpuTuningJSON` + `ResetDGpuTuning`) выполняется на стороне демона через `org.freedesktop.PolicyKit1.Authority` (`crates/ucc-dbus/src/auth.rs`, политика `uccd/com.uniwill.uccd.policy`). Классификация `Read` / `Control` / `ManageHardware` унифицирована 1-в-1 между D-Bus (`crates/ucc-dbus/src/interface.rs`, `crates/ucc-dbus/src/ec_ext_dbus.rs`) и JSON-RPC IPC (`crates/ucc-dbus/src/ipc.rs`, `method_privilege`): `96` статических `Read` (`83` v1.2 + `13` v2 EC / dGPU), `27` статических `Control`, `24` статических `ManageHardware` (`13` v1.2 + `11` v2 EC / dGPU) и `14` payload-зависимых методов (fail-closed в `ManageHardware` без валидированного payload).

### Действия Polkit (`AuthAction`)

| Уровень (`AuthAction`) | Основной Action ID | Legacy Fallback Action ID | `allow_any` | `allow_inactive` | `allow_active` | Флаг `CheckAuthorization` | Таймаут Polkit |
|---|---|---|---|---|---|---|---|
| `Read` | `com.uniwill.uccd.read` | `de.uniwill.uccd.read` | `no` | `no` | `yes` | `0x0` (неинтерактивный) | 5 с |
| `Control` | `com.uniwill.uccd.control` | `de.uniwill.uccd.control` | `no` | `no` | `yes` | `0x1` (`AllowUserInteraction`) | 30 с |
| `ManageHardware` | `com.uniwill.uccd.manage-hardware` | `de.uniwill.uccd.manage-hardware` | `no` | `no` | `auth_admin_keep` | `0x1` (`AllowUserInteraction`) | 30 с |

### Механизм проверки субъекта, эскалации и лимитов

1. **Идентификация вызывающего**: из заголовка D-Bus извлекается уникальное имя `sender` (например, `:1.42`). Через `org.freedesktop.DBus.GetConnectionUnixUser` определяется UID (кэш UID: `UNIX_USER_CACHE_TTL = 15 с`, таймаут запроса `UNIX_USER_LOOKUP_TIMEOUT = 4 с`).
2. **Обход для `root`**: если `uid == 0`, проверка немедленно возвращает `true`.
3. **Субъект Polkit**: используется `system-bus-name` с параметром `{"name": sender}` (защита от race condition PID reuse / CVE-2013-4288). При таймауте или отмене future `PolkitCancelGuard` вызывает `CancelCheckAuthorization` (таймаут 2 с).
4. **Legacy fallback (`should_try_legacy_action`)**: выполняется повторная проверка с `de.uniwill.uccd.*` только если `PolicyKit1` возвращает `org.freedesktop.PolicyKit1.Error.NotFound` либо `org.freedesktop.PolicyKit1.Error.Failed` с упоминанием канонического `com.uniwill.uccd.*` и текстом `"is not registered"`, `"does not exist"`, `"unknown action"` или `"not found"`.
5. **Динамическая эскалация (`Control | ManageHardware*`)**:
   - **Профили (`ApplyProfile`, `AddCustomProfile`, `SaveCustomProfile`, `UpdateCustomProfile`)** (`validate_and_classify_profile_json`): невалидный, слишком глубоко вложенный или превышающий 256 KiB JSON (как и запрещённый код напряжения помпы `1 = 12V` или не-объектные секции `fan`/`charging`/`cpu`/`nvidiaPowerCTRLProfile`) отклоняется **до Polkit** с возвратом `false` (без эскалации в `manage-hardware`). Валидные профили эскалируются до `com.uniwill.uccd.manage-hardware`, если заданы: непустой `odmPowerLimits` (`tdpValues`), `fan.useControl == false`, небулевый `fan.enableWaterCooler`, `fan.manualFanSpeed == 0` (или нецелое значение), непустой `fan.tablePump`, нулевая скорость (`<= 0`) в `fan.tableWaterCoolerFan`, `fan.tableCPU` или `fan.tableGPU` (безусловно требует `ManageHardware`, `F-07`), активные поля зарядки (`chargingProfile`, `chargingPriority`, `chargeStartThreshold`, `chargeEndThreshold`, `chargeType` или `charging.*`), ненулевой/не-`null` NVIDIA cTGP offset (`nvidiaPowerCTRLProfile.cTGPOffset`, `ctgpOffset`, `nvidiaCTGPOffset`), ручное напряжение помпы (`fan.manualPumpVoltage != -1`), `nvidiaDynamicBoostW` или `cpu.maxTempC`.
   - **Кривые и профили вентиляторов (`SetFanProfile`, `ApplyFanProfiles`, `SaveCustomFanProfile`, `SetFanProfileCPU`, `SetFanProfileDGPU`)** (`validate_and_classify_fan_profile_json`, `fan_points_require_manage_hardware`): JSON свыше 256 KiB отклоняется **до Polkit** (`false`) во всех пяти методах; в `SetFanProfile`, `ApplyFanProfiles` и `SaveCustomFanProfile` невалидный/слишком глубоко вложенный JSON и запрещённые параметры помпы также отклоняются **до Polkit** (`false`), не эскалируясь в `manage-hardware` (в `SetFanProfileCPU` / `SetFanProfileDGPU` некорректный JSON массива точек fail-closed эскалируется в `ManageHardware`). Валидные кривые эскалируются до `ManageHardware` при наличии непустого `tablePump`/`pump` либо любой точки со скоростью `<= 0` в `tableWaterCoolerFan`/`waterCoolerFan`, `tableCPU`/`cpu` или `tableGPU`/`gpu` (безусловно требует `ManageHardware`, `F-07`).
   - **СЖО (`EnableWaterCooler`, `SetWaterCoolerFanSpeed`, `SetWaterCoolerAutoControl`)**: `EnableWaterCooler(true)`, `SetWaterCoolerFanSpeed(1..=100)` и `SetWaterCoolerAutoControl(true)` требуют `Control`; отключение (`EnableWaterCooler(false)`, `SetWaterCoolerAutoControl(false)`) и нулевая скорость (`SetWaterCoolerFanSpeed(0)`) эскалируются до `ManageHardware`.
   - **Устройства питания (`SetPowerDeviceSettingsJSON`)** (`validate_and_classify_power_device_settings_json`): синтаксически невалидный, превышающий 256 KiB / лимит глубины или содержащий неверные типы полей JSON отклоняется **до Polkit** (`false`). Валидный JSON эскалируется до `ManageHardware` (симметрично в D-Bus и Named Pipe IPC), если содержит не-`null` `keepNvidiaAwake`, `devices` с `type` в `{"sys", "service", "pci", "wifi"}` / `*wakeup*`, `lid` с `wakeup`/`poweroff`/`hibernate`/`suspend` либо `cpu.*` с непустым `aspm` или `noTurbo`; обычные USB/governor/EPP настройки требуют `Control`.
6. **Лимиты размера полезной нагрузки и идентификаторов**:
   - `MAX_JSON_PAYLOAD_BYTES = 262144` байт (256 KiB, `ucc_contracts::MAX_ACTION_REQUEST_BYTES`; алиасы `MAX_DBUS_JSON_PAYLOAD_BYTES` и `MAX_IPC_FRAME_BYTES`, отметка `[256KB]` в таблицах) — проверяется на строковых и JSON-параметрах (`payload_within_limit`, `validate_and_classify_profile_json`).
   - `MAX_DBUS_IDENTIFIER_BYTES = 64` байта (отметка `[64B]` в таблицах) — проверяется на коротких идентификаторах (`SetDisplayRefreshRate`, `SetMuxBootMode`, `SetManualPowerMode`, `RegisterPowerRequest`, `UnregisterPowerRequest`, `SetStateMap(state)`, `SetChargingProfile`, `SetChargingPriority`, `SetChargeType`, `SetModeButtonAction`, `SetHotkeyAction`).
   - `MAX_PROFILE_LABEL_BYTES = 128` байт (отметка `[128B]` в таблицах) — проверяется симметрично на всех идентификаторах и именах профилей (`SetActiveProfile`, `SetTempProfile`, `DeleteCustomProfile`, `SetStateMap(profile_id)`, `GetFanProfile`, `SetFanProfile`, а также при создании/удалении пользовательских профилей).
   - Запрет напряжения помпы `1 = 12V` (`FORBIDDEN_PUMP_VOLTAGE_CODE = 1` / `PumpVoltage::V12`): отклоняется на всех границах (в `SetWaterCoolerPumpVoltage`, в `fan.manualPumpVoltage` внутри профилей и в Named Pipe IPC); допустимые ручные коды — строго `0` (`11V`), `2` (`7V`), `3` (`8V`), `4` (`Off`) (плюс сентинел `-1` / `null` в профиле).
7. **Ограничения конкурентности Polkit**:
   - Глобальный семафор чтения: `MAX_CONCURRENT_READ_POLKIT = 32` (ожидание пермита до 2 с).
   - Глобальные интерактивные семафоры: отдельные семафоры по `4` слота для `Control` и `4` слота для `ManageHardware` (ожидание пермита до 5 с для каждого).
   - Квоты на `sender` и UID: интерактивные квоты (`Control`, `ManageHardware`) привязаны к Unix UID (`MAX_PER_SENDER_INTERACTIVE_AUTH = 2` одновременных запроса на UID на каждое действие); чтение ограничено одновременно на `sender` (`MAX_PER_SENDER_READ_AUTH = 8` активных / `MAX_PER_SENDER_READ_QUEUED = 64` в очереди, таймаут ожидания 100 мс) и на UID (`MAX_PER_UID_READ_AUTH = 16` / `MAX_PER_UID_READ_QUEUED = 128`) в изолированных таблицах (`MAX_TRACKED_AUTH_SENDERS = 1024`).
8. **Отзыв `SessionBound` аренд (`NameOwnerChanged` / EOF)**:
   - На Linux демон подписывается на `org.freedesktop.DBus.NameOwnerChanged` **до** экспорта D-Bus объектов и захвата имени шины (`crates/uccd/src/orchestrator.rs`). При отключении клиента или потере владельца имени все привязанные `SessionBound` аренды (включая `RegisterPowerRequest` и `ExecuteActionJSON` с `LeaseScope::SessionBound`) немедленно отзываются.
   - При EOF потока `NameOwnerChanged` демон переходит в деградированный режим и пытается переподписаться; при неудаче переподписки все D-Bus `SessionBound` аренды отзываются fail-closed. Дополнительно в `ExecuteActionJSON` (`crates/ucc-dbus/src/interface.rs`) живость вызывающего (`sender_is_alive_with_timeout`) проверяется до, во время ошибок очереди и после выполнения `SessionBound` запроса с мгновенным вызовом `revoke_disconnected_client_fast` при отключении.
   - На Windows отзыв `SessionBound` аренд и `RegisterPowerRequest` выполняется при EOF/закрытии Named Pipe соединения через `backend.on_client_disconnected`.

### Изоляция очередей выполнения (`OffloadLane`)

Все операции чтения и управления аппаратурой выносятся в ограниченный пул OS-потоков (`MAX_OFFLOAD_WORKERS = 48`, idle-таймаут потока `5 с`) с раздельными семафорами по подсистемам, чтобы зависание одной подсистемы не блокировало остальные.

| Lane (`OffloadLane`) | Ёмкость семафора | Назначение |
|---|---|---|
| `Read` | 16 | Все операции чтения (телеметрия, профили, настройки, статусы, `HasTemporaryFanCurves`) |
| `Profile` | 4 | Применение, сохранение, удаление профилей, `StateMap`, пользовательских профилей вентиляторов |
| `Charging` | 4 | Профили, приоритеты, пороги и тип зарядки АКБ |
| `Lighting` | 4 | Подсветка клавиатуры, Lightbar, анимации |
| `PowerGpu` | 4 | Политика питания, устройства питания, GPU MUX, NVIDIA cTGP/D0, кривые вентиляторов CPU/dGPU |
| `Cooler` | 4 | Внешняя СЖО (LCT): подключение, вентилятор, помпа, LED, автоконтроль |
| `Display` | 4 | Яркость дисплея, частота обновления, программный переключатель веб-камеры |
| `Misc` | 8 | Fn-Lock, сбор телеметрии, `SetMonitorHistoryHorizon`, `ConsumeModeReapplyPending`, `SetModeButtonAction`, `SetLightbarPowerLimitPercent`, `SetHotkeyAction` |

- Таймаут ожидания слота в очереди (`UCC_OFFLOAD_QUEUE_TIMEOUT_MS`): по умолчанию `500` мс (минимум `100` мс).
- Если ожидание в очереди превысило `25` мс, проверяется живость клиента через `org.freedesktop.DBus.NameHasOwner` (таймаут `4 с`, подключено в `offload_or_checked`, `offload_try` / `offload_try_with_deadline` и `offload_fdo_result`); при отключении клиента задача отменяется.
- Большинство методов при отказе Polkit или ошибке очереди возвращают безопасное значение по умолчанию (`false`, `""`, `"{}"`, `[]`, `-1`, `0`). Методы с возвращаемым типом `zbus::fdo::Result<()>` (`SetFnLockStatus`, `SetSensorDataCollectionStatus`, `SetDGpuD0Metrics`, `SetMonitorHistoryHorizon`), `zbus::fdo::Result<bool>` (`IsDeviceSupported`) и `zbus::fdo::Result<String>` (`GetCapabilitiesJSON`, `GetActiveLeasesJSON`, `GetDiagnosticsJSON`) возвращают D-Bus ошибку `org.freedesktop.DBus.Error.AccessDenied`, `InvalidArgs` или `Failed`.

---

## 3. Методы D-Bus (всего 161)

Обозначения в столбце **Polkit**:
- `Read` = `com.uniwill.uccd.read`
- `Control` = `com.uniwill.uccd.control`
- `ManageHardware` = `com.uniwill.uccd.manage-hardware`
- `Control | ManageHardware*` = динамическая эскалация с `Control` до `ManageHardware` по правилам раздела 2 (профили с привилегированными параметрами, кривые вентиляторов с помпой или нулевой скоростью (CPU/GPU/WC), `SetPowerDeviceSettingsJSON` с `keepNvidiaAwake`/`pci`/`wifi`/`sys`/`service`/`*wakeup*`/`aspm`/`noTurbo`/`lid` wakeup или `poweroff`/`hibernate`/`suspend`, `EnableWaterCooler(false)`, `SetWaterCoolerFanSpeed(0)`, `SetWaterCoolerAutoControl(false)`).

### 3.1. Система, информация об устройстве и диагностика (10 методов)

| # | Метод | Сигнатура D-Bus | Rust-аргументы -> возврат | Polkit | Lane | Описание |
|---|---|---|---|---|---|---|
| 1 | `GetDeviceName` | `() -> (s)` | `() -> String` | `Read` | `Read` | Имя модели устройства (DMI / платформа). |
| 2 | `GetSystemInfoJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON с моделью ноутбука, CPU, dGPU, iGPU и параметрами TCC (`tccSupported`, `tccMinC`, `tccMaxC`, `tccOffset`, `tccLimitC`). |
| 3 | `IsDeviceSupported` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Признак поддержки платформы драйвером `tuxedo_io` / Clevo / Uniwill. |
| 4 | `UccdVersion` | `() -> (s)` | `() -> String` | `Read` | `Read` | Строка версии демона `uccd`. |
| 5 | `TuxedoWmiAvailable` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Доступность аппаратного бэкенда `tuxedo_io` / WMI. |
| 6 | `FanHwmonAvailable` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Доступность управления/чтения вентиляторов (`number_of_fans > 0`). |
| 7 | `GetDriverHealthJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON диагностики драйверов ядра (`/dev/uwcc` / `uwcc_rs`, `/sys/module/tuxedo_io`, `/dev/tuxedo_io`, ITE 8291, Lightbar). |
| 8 | `GetIsX11` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Флаг наличия X11-сессии (`false` на Wayland/headless). |
| 9 | `GetSensorDataCollectionStatus` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Текущий статус фонового сбора телеметрии датчиков. |
| 10 | `SetSensorDataCollectionStatus` | `(b) -> ()` | `(status: bool) -> zbus::fdo::Result<()>` | `Control` | `Misc` | Включает или приостанавливает фоновый сбор телеметрии. |

### 3.2. Дисплей, веб-камера и клавиша Fn-Lock (11 методов)

| # | Метод | Сигнатура D-Bus | Rust-аргументы -> возврат | Polkit | Lane | Описание |
|---|---|---|---|---|---|---|
| 11 | `GetDisplayModesJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON доступных режимов дисплея (разрешения и частоты обновления). |
| 12 | `GetForceYUV420OutputSwitchAvailable` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Доступность переключения принудительного вывода YUV420. |
| 13 | `GetDisplayBrightness` | `() -> (i)` | `() -> i32` | `Read` | `Read` | Текущая яркость экрана в процентах (`0..=100`, `-1` при ошибке). |
| 14 | `SetDisplayBrightness` | `(i) -> (b)` | `(brightness: i32) -> bool` | `Control` | `Display` | Устанавливает яркость экрана (`0..=100`). |
| 15 | `SetDisplayRefreshRate` | `(si) -> (b)` | `(display: &str, refresh_rate: i32) -> bool` | `Control` | `Display` `[64B]` | Сохранён для обратной совместимости D-Bus и всегда возвращает `false` (`displayRefreshRateSupported: false` в `GetCapabilitiesJSON`); переключение частоты обновления экрана выполняется через `ucc-session-agent` (compositor). |
| 16 | `WebcamSWAvailable` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Доступность программного выключателя веб-камеры (EC/WMI). |
| 17 | `GetWebcamSWStatus` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Текущее состояние веб-камеры (`true` — включена). |
| 18 | `SetWebcam` | `(b) -> (b)` | `(enabled: bool) -> bool` | `Control` | `Display` | Включает или отключает веб-камеру через EC-переключатель. |
| 19 | `GetFnLockSupported` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Поддержка управления Fn-Lock на текущей платформе. |
| 20 | `GetFnLockStatus` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Текущее состояние Fn-Lock (`true` — активен). |
| 21 | `SetFnLockStatus` | `(b) -> ()` | `(status: bool) -> zbus::fdo::Result<()>` | `Control` | `Misc` | Включает или отключает Fn-Lock. |

### 3.3. CPU, GPU, MUX, телеметрия и история мониторинга (25 методов)

| # | Метод | Сигнатура D-Bus | Rust-аргументы -> возврат | Polkit | Lane | Описание |
|---|---|---|---|---|---|---|
| 22 | `GetFanDataCPU` | `() -> (a{sv})` | `() -> HashMap<String, OwnedValue>` | `Read` | `Read` | Словарь `{"temp": {"timestamp": i64, "data": i32}, "speed": {"timestamp": i64, "data": i32}}` (и опционально `"realRpm": {"timestamp": i64, "data": i32}` при поддержке тахометра) для вентилятора CPU (индекс 0). |
| 23 | `GetFanDataGPU1` | `() -> (a{sv})` | `() -> HashMap<String, OwnedValue>` | `Read` | `Read` | Данные температуры и скорости вентилятора GPU1 (индекс 1). |
| 24 | `GetFanDataGPU2` | `() -> (a{sv})` | `() -> HashMap<String, OwnedValue>` | `Read` | `Read` | Данные температуры и скорости вентилятора GPU2 (индекс 2). |
| 25 | `GetDGpuInfoValuesJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON телеметрии дискретного GPU (температура, частоты, мощность, утилизация, VRAM, P-state, `ctgpW`, `dynamicBoostW`). |
| 26 | `GetIGpuInfoValuesJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON телеметрии встроенного GPU (температура, частоты, мощность). |
| 27 | `GetCpuPowerValuesJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON энергопотребления CPU (`powerDraw`, опционально `maxPowerLimit`, `pl1W`, `pl2W`, `pl4W`, `tccLimitC`, `pmscMode`). |
| 28 | `GetPrimeState` | `() -> (s)` | `() -> String` | `Read` | `Read` | Текущий режим NVIDIA PRIME / гибридной графики. |
| 29 | `GetMuxStateJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON состояния GPU MUX switch (`available`, `activeGpu`, `bootMode`, `pendingBootMode`, `coldRebootRequired`, `supportedModes`, `supportsDds`, `writable`); восстанавливает `pendingBootMode` из `OemMagicVariable` после перезапуска `uccd`. |
| 30 | `SetMuxBootMode` | `(s) -> (b)` | `(mode: &str) -> bool` | `ManageHardware` | `PowerGpu` `[64B]` | Задаёт режим GPU MUX на следующую загрузку: в приоритете через Uniwill `OemMagicVariable` (`9f33f85c-13ca-4fd1-9c4a-96217722c593`, смещение payload `0x62` -> `OemDisplayModeDxe`, `outb(0x0E, 0xCF9)` при обычной перезагрузке, `coldRebootRequired: false`, требует `CAP_LINUX_IMMUTABLE`), с fail-closed fallback на `UWCC_IOC_MUX_SET` (`MXDM` / DSDT `TPNV` `SMI 0xB8` -> `TpvDxe`, `coldRebootRequired: true`) при отсутствии или несовпадении схемы `OemMagicVariable` (включая `coreboot`). Требует `manage-hardware`. |
| 31 | `GetCpuFrequencyLimitsJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON пределов частоты CPU (`min`, `max` в кГц). |
| 32 | `GetAvailableGovernors` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON-массив доступных scaling governors ядра. |
| 33 | `GetAvailableEPPs` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON-массив доступных значений Energy Performance Preference (EPP). |
| 34 | `GetCpuCoreCount` | `() -> (i)` | `() -> i32` | `Read` | `Read` | Количество логических ядер CPU. |
| 35 | `GetCpuTopologyJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON топологии ядер CPU (физические ядра, потоки, кластеры). |
| 36 | `GetCpuFrequencyMHz` | `() -> (i)` | `() -> i32` | `Read` | `Read` | Текущая усреднённая/актуальная частота CPU в МГц. |
| 37 | `SetDGpuD0Metrics` | `(b) -> ()` | `(status: bool) -> zbus::fdo::Result<()>` | `Control` | `PowerGpu` | Разрешает или запрещает пробуждение спящего dGPU (D3cold -> D0) для опроса метрик. |
| 38 | `GetNVIDIAPowerCTRLAvailable` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Доступность управления NVIDIA cTGP / Power Limit. |
| 39 | `GetNVIDIAPowerCTRLDefaultPowerLimit` | `() -> (i)` | `() -> i32` | `Read` | `Read` | Базовый (default) лимит мощности NVIDIA dGPU в Вт. |
| 40 | `GetNVIDIAPowerCTRLMaxPowerLimit` | `() -> (i)` | `() -> i32` | `Read` | `Read` | Максимальный лимит мощности NVIDIA dGPU в Вт. |
| 41 | `SetNVIDIAPowerOffset` | `(i) -> (b)` | `(offset: i32) -> bool` | `ManageHardware` | `PowerGpu` | Устанавливает смещение NVIDIA cTGP (`-50..=100` Вт). Требует `manage-hardware`. |
| 42 | `GetCTGPAdjustmentSupported` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Аппаратная поддержка регулировки cTGP. |
| 43 | `GetHwpDynamicBoostSupported` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Поддержка Intel HWP Dynamic Boost. |
| 44 | `GetMonitorDataSince` | `(x) -> (ay)` | `(since_timestamp_ms: i64) -> Vec<u8>` | `Read` | `Read` | Бинарная выгрузка 10 временных рядов телеметрии с момента `since_timestamp_ms` (Unix мс). |
| 45 | `SetMonitorHistoryHorizon` | `(i) -> ()` | `(seconds: i32) -> zbus::fdo::Result<()>` | `Control` | `Misc` | Устанавливает горизонт хранения истории мониторинга (D-Bus принимает `1..=86400` с и возвращает `InvalidArgs` вне диапазона; в `uccd` значение клампится в `60..=7200` с). |
| 46 | `GetMonitorHistoryHorizon` | `() -> (i)` | `() -> i32` | `Read` | `Read` | Возвращает текущий горизонт хранения истории мониторинга в секундах (live-дефолт в `uccd` — `1800`; заглушка трейта `UccdBackend` — `60`). |

### 3.4. Профили производительности, настройки и StateMap (18 методов)

| # | Метод | Сигнатура D-Bus | Rust-аргументы -> возврат | Polkit | Lane | Описание |
|---|---|---|---|---|---|---|
| 47 | `GetActiveProfileJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON текущего активного профиля (`UccProfile`). |
| 48 | `GetProfilesJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON-массив всех доступных профилей (встроенных и пользовательских). |
| 49 | `GetDefaultProfilesJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON-массив встроенных профилей. |
| 50 | `GetCustomProfilesJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON-массив пользовательских профилей. |
| 51 | `GetDefaultValuesProfileJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON шаблонного профиля со значениями по умолчанию для текущей платформы. |
| 52 | `SetActiveProfile` | `(s) -> (b)` | `(id: &str) -> bool` | `Control` | `Profile` `[128B]` | Активирует профиль по его `id` (с обновлением конфигурации и аппаратного состояния). |
| 53 | `SetTempProfile` | `(s) -> (b)` | `(profile_name: &str) -> bool` | `Control` | `Profile` `[128B]` | Временно активирует профиль по имени/ID без изменения постоянной привязки. |
| 54 | `ApplyProfile` | `(s) -> (b)` | `(profile_json: &str) -> bool` | `Control \| ManageHardware*` | `Profile` `[256KB]` | Валидирует (включая запрет `manualPumpVoltage == 1`) и применяет переданный JSON-профиль к оборудованию. |
| 55 | `AddCustomProfile` | `(s) -> (b)` | `(profile_json: &str) -> bool` | `Control \| ManageHardware*` | `Profile` `[256KB]` | Валидирует и добавляет новый пользовательский профиль в хранилище настроек. |
| 56 | `SaveCustomProfile` | `(s) -> (b)` | `(profile_json: &str) -> bool` | `Control \| ManageHardware*` | `Profile` `[256KB]` | Валидирует и создаёт/перезаписывает пользовательский профиль по `id`. |
| 57 | `UpdateCustomProfile` | `(s) -> (b)` | `(profile_json: &str) -> bool` | `Control \| ManageHardware*` | `Profile` `[256KB]` | Валидирует и обновляет существующий пользовательский профиль. |
| 58 | `DeleteCustomProfile` | `(s) -> (b)` | `(profile_id: &str) -> bool` | `Control` | `Profile` `[128B]` | Удаляет пользовательский профиль по `profile_id`. |
| 59 | `GetSettingsJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON глобальных настроек (`stateMap`, `cpuSettingsEnabled`, `fanControlEnabled`, `fahrenheit`, `chargingProfile`, и др.). |
| 60 | `SetStateMap` | `(ss) -> (b)` | `(state: &str, profile_id: &str) -> bool` | `Control` | `Profile` `[64B/128B]` | Привязывает состояние питания (`power_ac`, `power_bat`, `power_type_c`, `power_wc`) к `profile_id`. |
| 61 | `SetBatchStateMap` | `(s) -> (b)` | `(state_map_json: &str) -> bool` | `Control` | `Profile` `[256KB]` | Атомарно обновляет несколько привязок `stateMap` из JSON-объекта (внутренний лимит бэкенда `uccd` — `64 KiB`, `MAX_STATE_MAP_JSON_BYTES`). |
| 62 | `ODMProfilesAvailable` | `() -> (as)` | `() -> Vec<String>` | `Read` | `Read` | Список имён аппаратных ODM-профилей (например, `quiet`, `balanced`, `enthusiast`). |
| 63 | `ODMPowerLimitsJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON текущих и допустимых ODM-лимитов мощности (PL1, PL2, PL4). |
| 64 | `ConsumeModeReapplyPending` | `() -> (b)` | `() -> bool` | `Control` | `Misc` | Атомарно считывает и сбрасывает флаг необходимости повторного применения режима; при сбросе `true -> false` шлёт `ModeReapplyPendingChanged(false)`. |

### 3.5. Политика питания и устройства питания (9 методов)

| # | Метод | Сигнатура D-Bus | Rust-аргументы -> возврат | Polkit | Lane | Описание |
|---|---|---|---|---|---|---|
| 65 | `GetPowerState` | `() -> (s)` | `() -> String` | `Read` | `Read` | Текущее состояние питания (`power_ac`, `power_bat`, `power_type_c`, `power_wc`). |
| 66 | `GetPowerPolicyJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON текущего решения политики питания (`real_power_source`, `current_mode`, `manual_mode`, `profile_state`, `registered_apps`, `revision`). |
| 67 | `SetManualPowerMode` | `(s) -> (b)` | `(mode_val: &str) -> bool` | `Control` | `PowerGpu` `[64B]` | Устанавливает ручной режим питания (`auto`, `ac`, `type_c`, `bat`). |
| 68 | `RegisterPowerRequest` | `(sss) -> (b)` | `(name: &str, reason: &str, mode_val: &str) -> bool` | `Control` | `PowerGpu` `[64B]` | Регистрирует запрос приложения на удержание режима питания (привязан к `sender`, автоматически снимается при отключении клиента). |
| 69 | `UnregisterPowerRequest` | `(s) -> (b)` | `(name: &str) -> bool` | `Control` | `PowerGpu` `[64B]` | Снимает ранее зарегистрированный запрос питания приложения по `name`. |
| 70 | `GetPowerDeviceSettingsJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON настроек управления питанием периферийных устройств (PCI/USB/крышка/NVIDIA wake). |
| 71 | `GetPowerDeviceStatusJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON актуального статуса обнаруженных и управляемых устройств питания. |
| 72 | `SetPowerDeviceSettingsJSON` | `(s) -> (b)` | `(json: &str) -> bool` | `Control \| ManageHardware*` | `PowerGpu` `[256KB]` | Валидирует, сохраняет и применяет настройки `powerDevices` (`keepNvidiaAwake`/`pci`/`wifi`/`sys`/`service`/`*wakeup*`/`aspm`/`noTurbo` → `ManageHardware`). |
| 73 | `ScanPowerDevices` | `() -> (b)` | `() -> bool` | `Control` | `PowerGpu` | Запускает повторное сканирование sysfs-устройств питания и обновляет статус. |

### 3.6. Профили и кривые вентиляторов (13 методов)

| # | Метод | Сигнатура D-Bus | Rust-аргументы -> возврат | Polkit | Lane | Описание |
|---|---|---|---|---|---|---|
| 74 | `GetFanProfileNames` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON-массив встроенных профилей вентиляторов. |
| 75 | `GetFanProfile` | `(s) -> (s)` | `(name: &str) -> String` | `Read` | `Read` `[128B]` | JSON таблиц кривых (`tableCPU`, `tableGPU`, `tablePump`, `tableWaterCoolerFan`) для указанного профиля вентиляторов. |
| 76 | `SetFanProfile` | `(ss) -> (b)` | `(name: &str, json: &str) -> bool` | `Control \| ManageHardware*` | `Profile` `[128B+256KB]` | Устанавливает/обновляет профиль вентиляторов по имени. |
| 77 | `SetFanProfileCPU` | `(s) -> (b)` | `(points_json: &str) -> bool` | `Control \| ManageHardware*` | `PowerGpu` `[256KB]` | Задаёт временную кривую вентилятора CPU (JSON-массив точек `{temp, speed}`). |
| 78 | `SetFanProfileDGPU` | `(s) -> (b)` | `(points_json: &str) -> bool` | `Control \| ManageHardware*` | `PowerGpu` `[256KB]` | Задаёт временную кривую вентилятора dGPU (JSON-массив точек `{temp, speed}`). |
| 79 | `ApplyFanProfiles` | `(s) -> (b)` | `(fan_profiles_json: &str) -> bool` | `Control \| ManageHardware*` | `PowerGpu` `[256KB]` | Применяет временный набор кривых (`cpu`, `gpu`, `pump`, `waterCoolerFan`) к контроллеру вентиляторов. |
| 80 | `RevertFanProfiles` | `() -> (b)` | `() -> bool` | `Control` | `PowerGpu` | Возвращает кривые вентиляторов к настройкам активного профиля / автоматическому управлению. |
| 81 | `HasTemporaryFanCurves` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Возвращает `true`, если активны временные кривые вентиляторов (до `RevertFanProfiles` или смены профиля). Доступен на `com.uniwill.uccd`, `de.uniwill.uccd` и Windows Named Pipe IPC. |
| 82 | `GetCustomFanProfilesJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON-массив пользовательских профилей вентиляторов. |
| 83 | `SaveCustomFanProfile` | `(sss) -> (b)` | `(id: &str, name: &str, json: &str) -> bool` | `Control \| ManageHardware*` | `Profile` `[128B+256KB]` | Сохраняет пользовательский профиль вентиляторов. |
| 84 | `DeleteCustomFanProfile` | `(s) -> (b)` | `(id: &str) -> bool` | `Control` | `Profile` `[128B]` | Удаляет пользовательский профиль вентиляторов по `id`. |
| 85 | `GetFansMinSpeed` | `() -> (i)` | `() -> i32` | `Read` | `Read` | Минимально допустимая скорость вентиляторов (в процентах). |
| 86 | `GetFansOffAvailable` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Поддерживается ли полная остановка вентиляторов (0%). |

### 3.7. Подсветка клавиатуры и Lightbar (11 методов)

| # | Метод | Сигнатура D-Bus | Rust-аргументы -> возврат | Polkit | Lane | Описание |
|---|---|---|---|---|---|---|
| 87 | `GetKeyboardBacklightControlSupported` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Флаг наличия поддерживаемой подсветки клавиатуры. |
| 88 | `GetKeyboardBacklightCapabilitiesJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON возможностей подсветки (`modes`, `zones`, `maxBrightness`, `maxRed`, `maxGreen`, `maxBlue`, `ledIds`) или `"null"`. |
| 89 | `GetKeyboardBacklightStatesJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON-массив текущих состояний зон подсветки (`[{brightness, red, green, blue}, ...]`). |
| 90 | `SetKeyboardBacklightStatesJSON` | `(s) -> (b)` | `(keyboard_backlight_states_json: &str) -> bool` | `Control` | `Lighting` `[256KB]` | Применяет состояние подсветки клавиатуры по зонам (поддерживает массив зон или объект `{brightness, states}`). |
| 91 | `GetCustomKeyboardProfilesJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON-массив пользовательских профилей подсветки клавиатуры. |
| 92 | `SaveCustomKeyboardProfile` | `(sss) -> (b)` | `(id: &str, name: &str, json: &str) -> bool` | `Control` | `Lighting` `[128B+256KB]` | Сохраняет пользовательский профиль подсветки клавиатуры. |
| 93 | `DeleteCustomKeyboardProfile` | `(s) -> (b)` | `(id: &str) -> bool` | `Control` | `Lighting` `[128B]` | Удаляет пользовательский профиль подсветки клавиатуры по `id`. |
| 94 | `GetLightbarSettingsJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON конфигурации передней полосы Lightbar (`managed`, `silent_mode`, `welcome_anim`, `power_settings`). |
| 95 | `GetLightbarStatusJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON текущего состояния Lightbar (доступность, активная анимация, базовый цвет). |
| 96 | `SetLightbarSettingsJSON` | `(s) -> (b)` | `(json: &str) -> bool` | `Control` | `Lighting` `[256KB]` | Нормализует, сохраняет и применяет настройки Lightbar; эмитит `LightbarSettingsChanged`. |
| 97 | `TriggerLightbarAnimation` | `(b) -> (b)` | `(force: bool) -> bool` | `Control` | `Lighting` | Запускает анимацию Lightbar (`force=true` — тестовый прогон даже при `silent_mode`; `force=false` — уведомление с учётом политики). |

### 3.8. Зарядка аккумулятора (14 методов)

| # | Метод | Сигнатура D-Bus | Rust-аргументы -> возврат | Polkit | Lane | Описание |
|---|---|---|---|---|---|---|
| 98 | `GetChargingProfilesAvailable` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON-массив доступных профилей зарядки (например, `["high_capacity", "balanced", "stationary"]`). |
| 99 | `GetCurrentChargingProfile` | `() -> (s)` | `() -> String` | `Read` | `Read` | Дескриптор активного профиля зарядки. |
| 100 | `SetChargingProfile` | `(s) -> (b)` | `(profile_descriptor: &str) -> bool` | `ManageHardware` | `Charging` `[64B]` | Устанавливает профиль зарядки АКБ. Требует `manage-hardware`. |
| 101 | `GetChargingPrioritiesAvailable` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON-массив доступных приоритетов зарядки. |
| 102 | `GetCurrentChargingPriority` | `() -> (s)` | `() -> String` | `Read` | `Read` | Дескриптор текущего приоритета зарядки. |
| 103 | `SetChargingPriority` | `(s) -> (b)` | `(priority_descriptor: &str) -> bool` | `ManageHardware` | `Charging` `[64B]` | Устанавливает приоритет зарядки АКБ. Требует `manage-hardware`. |
| 104 | `GetChargeStartAvailableThresholds` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON-массив допустимых порогов начала зарядки (%). |
| 105 | `GetChargeEndAvailableThresholds` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON-массив допустимых порогов окончания зарядки (%). |
| 106 | `GetChargeStartThreshold` | `() -> (i)` | `() -> i32` | `Read` | `Read` | Текущий порог начала зарядки (%, `-1` если недоступно). |
| 107 | `GetChargeEndThreshold` | `() -> (i)` | `() -> i32` | `Read` | `Read` | Текущий порог окончания зарядки (%, `-1` если недоступно). |
| 108 | `SetChargeStartThreshold` | `(i) -> (b)` | `(value: i32) -> bool` | `ManageHardware` | `Charging` | Устанавливает порог начала зарядки (%). Требует `manage-hardware`. |
| 109 | `SetChargeEndThreshold` | `(i) -> (b)` | `(value: i32) -> bool` | `ManageHardware` | `Charging` | Устанавливает порог окончания зарядки (%). Требует `manage-hardware`. |
| 110 | `GetChargeType` | `() -> (s)` | `() -> String` | `Read` | `Read` | Текущий sysfs `charge_type` аккумулятора. |
| 111 | `SetChargeType` | `(s) -> (b)` | `(type_val: &str) -> bool` | `ManageHardware` | `Charging` `[64B]` | Устанавливает sysfs `charge_type`. Требует `manage-hardware`. |

### 3.9. Система жидкостного охлаждения / Water Cooler LCT (15 методов)

| # | Метод | Сигнатура D-Bus | Rust-аргументы -> возврат | Polkit | Lane | Описание |
|---|---|---|---|---|---|---|
| 112 | `GetWaterCoolerSupported` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Признак аппаратной поддержки LCT СЖО. |
| 113 | `GetWaterCoolerAvailable` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Признак доступности BLE-транспорта / контроллера СЖО. |
| 114 | `GetWaterCoolerConnected` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Текущий статус BLE-подключения к внешнему блоку СЖО. |
| 115 | `IsWaterCoolerEnabled` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Включён ли режим работы с СЖО (автопоиск/удержание соединения). |
| 116 | `EnableWaterCooler` | `(b) -> (b)` | `(enable: bool) -> bool` | `Control \| ManageHardware*` | `Cooler` | Включает (`Control`) или отключает (`ManageHardware`) подключение к СЖО. |
| 117 | `GetWaterCoolerFanSpeed` | `() -> (i)` | `() -> i32` | `Read` | `Read` | Текущая скорость вентилятора СЖО (%, `-1` если не подключено). |
| 118 | `SetWaterCoolerFanSpeed` | `(i) -> (b)` | `(duty_cycle_percent: i32) -> bool` | `Control \| ManageHardware*` | `Cooler` | Задаёт скорость вентилятора СЖО (`1..=100` — `Control`, `0` — `ManageHardware`, вне `0..=100` отклоняется). |
| 119 | `TurnOffWaterCoolerFan` | `() -> (b)` | `() -> bool` | `ManageHardware` | `Cooler` | Останавливает вентилятор СЖО. Требует `manage-hardware`. |
| 120 | `GetWaterCoolerPumpLevel` | `() -> (i)` | `() -> i32` | `Read` | `Read` | Текущий код уровня/напряжения помпы СЖО. |
| 121 | `SetWaterCoolerPumpVoltage` | `(i) -> (b)` | `(voltage: i32) -> bool` | `ManageHardware` | `Cooler` | Устанавливает код напряжения помпы (`0`=11V High, `2`=7V Low, `3`=8V Med, `4`=Off; код `1`=12V и прочие коды строго отклоняются до Polkit). Требует `manage-hardware`. |
| 122 | `TurnOffWaterCoolerPump` | `() -> (b)` | `() -> bool` | `ManageHardware` | `Cooler` | Останавливает помпу СЖО. Требует `manage-hardware`. |
| 123 | `SetWaterCoolerLEDColor` | `(iiii) -> (b)` | `(red: i32, green: i32, blue: i32, mode_val: i32) -> bool` | `Control` | `Cooler` | Задаёт RGB-цвет (`0..=255`) и режим подсветки блока СЖО строго в диапазоне `0..=3` (`0`=static, `1`=breathe, `2`=colorful, `3`=breathe_color); значения вне `0..=3` отклоняются (`false` без записи в железо и `settings.json`). |
| 124 | `TurnOffWaterCoolerLED` | `() -> (b)` | `() -> bool` | `Control` | `Cooler` | Отключает LED-подсветку блока СЖО. |
| 125 | `IsWaterCoolerAutoControlEnabled` | `() -> (b)` | `() -> bool` | `Read` | `Read` | Включено ли автоматическое управление помпой и вентилятором СЖО по кривым. |
| 126 | `SetWaterCoolerAutoControl` | `(b) -> (b)` | `(enabled: bool) -> bool` | `Control \| ManageHardware*` | `Cooler` | Включает (`Control`) или отключает (`ManageHardware`) автоматическое управление СЖО. |

### 3.10. Аппаратная кнопка режима и горячие клавиши WMI (4 метода)

| # | Метод | Сигнатура D-Bus | Rust-аргументы -> возврат | Polkit | Lane | Описание |
|---|---|---|---|---|---|---|
| 127 | `GetModeButtonAction` | `() -> (s)` | `() -> String` | `Read` | `Read` | Текущее действие аппаратной кнопки режима (`0x00B0`). |
| 128 | `SetModeButtonAction` | `(s) -> (b)` | `(action: &str) -> bool` | `ManageHardware` | `Misc` `[64B]` | Назначает действие кнопки режима из `VALID_MODE_BUTTON_ACTIONS` (`firmware`, `cycle_profiles`, `toggle_custom_max`, `emit_key_f14`). Требует `manage-hardware`. |
| 129 | `GetHotkeyActionsJSON` | `() -> (s)` | `() -> String` | `Read` | `Read` | JSON-карта назначений WMI-горячих клавиш. |
| 130 | `SetHotkeyAction` | `(ss) -> (b)` | `(key: &str, action: &str) -> bool` | `ManageHardware` | `Misc` `[64B]` | Назначает действие для WMI-клавиши (`VALID_HOTKEY_IDS` / `VALID_HOTKEY_ACTIONS`). Требует `manage-hardware`. |

### 3.11. Аддитивные M16-методы, DND-уведомления и лимит мощности Lightbar (7 методов)

| # | Метод | Сигнатура D-Bus | Rust-аргументы -> возврат | Polkit | Lane | Описание |
|---|---|---|---|---|---|---|
| 131 | `GetCapabilitiesJSON` | `() -> (s)` | `() -> zbus::fdo::Result<String>` | `Read` | `Read` | Возвращает канонический JSON возможностей M16-демона и аппаратных доменов. |
| 132 | `ExecuteActionJSON` | `(s) -> (s)` | `(request_json: &str) -> String` | По `ActionPayload` | По `offload_lane_for_action` `[256KB]` | Единый транзакционный вход M16 с проверкой ревизии, идемпотентности и дедлайна. |
| 133 | `GetActiveLeasesJSON` | `() -> (s)` | `() -> zbus::fdo::Result<String>` | `Read` | `Read` | Возвращает список активных аренд `LeaseManager` (TempProfile, PowerInhibit и др.). |
| 134 | `GetDiagnosticsJSON` | `() -> (s)` | `() -> zbus::fdo::Result<String>` | `Read` | `Read` | Возвращает диагностический снимок состояния доменов, владения EC и dead-man lease. |
| 135 | `TriggerLightbarNotification` | `(b) -> (b)` | `(dnd_active: bool) -> bool` | `Control` | `Lighting` | Запускает анимацию уведомления на фронтальной панели и/или логотипе крышки с учётом статуса DND. |
| 136 | `GetLightbarPowerLimitPercent` | `() -> (i)` | `() -> i32` | `Read` | `Read` | Возвращает текущий программный лимит мощности передней полосы Lightbar (`10..=100`, по умолчанию `39`; sentinel `0` при отказе Polkit или ошибке чтения offload-пула). |
| 137 | `SetLightbarPowerLimitPercent` | `(i) -> (b)` | `(percent: i32) -> bool` | `ManageHardware` | `Misc` | Задаёт программный лимит мощности передней полосы Lightbar (`MIN_LIGHTBAR_POWER_LIMIT_PERCENT..=MAX_LIGHTBAR_POWER_LIMIT_PERCENT`) с немедленным пересчётом HID-яркости. |

### 3.12. Методы v2 EC (`EcExtendedFeatures` / `cpu_load_l2`) и NVIDIA dGPU Tuning (24 метода)

Определены в `crates/ucc-dbus/src/interface.rs` и `crates/ucc-dbus/src/ec_ext_dbus.rs` (только на основном интерфейсе `com.uniwill.uccd`, с проверкой Polkit `ec_ext_method_privilege` и возвратом `zbus::fdo::Result<T>`).

| # | Метод | Сигнатура D-Bus | Rust-аргументы -> возврат | Polkit | Lane | Описание |
|---|---|---|---|---|---|---|
| 138 | `GetEcExtendedStatusJSON` | `() -> (s)` | `() -> zbus::fdo::Result<String>` | `Read` | `Read` | JSON расширенного статуса EC v2 (`EcExtendedFeatures`). |
| 139 | `GetEcDiagnosticsJSON` | `() -> (s)` | `() -> zbus::fdo::Result<String>` | `Read` | `Read` | JSON расширенной диагностики EC (`uwcc` / батарея / питание). |
| 140 | `GetCpuLoadL2JSON` | `() -> (s)` | `() -> zbus::fdo::Result<String>` | `Read` | `Read` | JSON загрузки CPU по L2-кластерам. |
| 141 | `GetHasDiscreteGpuEc` | `() -> (b)` | `() -> zbus::fdo::Result<bool>` | `Read` | `Read` | Признак наличия дискретного GPU по данным EC. |
| 142 | `GetWinKeyLock` | `() -> (b)` | `() -> zbus::fdo::Result<bool>` | `Read` | `Read` | Текущее состояние блокировки клавиши Win. |
| 143 | `SetWinKeyLock` | `(b) -> (b)` | `(locked: bool) -> zbus::fdo::Result<bool>` | `ManageHardware` | `Misc` | Включает или отключает блокировку клавиши Win через EC. |
| 144 | `GetTouchpadLocked` | `() -> (b)` | `() -> zbus::fdo::Result<bool>` | `Read` | `Read` | Текущее состояние блокировки тачпада (EC). |
| 145 | `SetTouchpadLocked` | `(b) -> (b)` | `(locked: bool) -> zbus::fdo::Result<bool>` | `ManageHardware` | `Misc` | Включает или отключает аппаратную блокировку тачпада через EC. |
| 146 | `GetTypeCPowerPriority` | `() -> (s)` | `() -> zbus::fdo::Result<String>` | `Read` | `Read` | Текущий приоритет питания USB Type-C (`charging` / `performance`). |
| 147 | `SetTypeCPowerPriority` | `(s) -> (b)` | `(priority: String) -> zbus::fdo::Result<bool>` | `ManageHardware` | `Charging` | Устанавливает приоритет питания Type-C (`charging` или `performance`). |
| 148 | `GetAcAutoBoot` | `() -> (b)` | `() -> zbus::fdo::Result<bool>` | `Read` | `Read` | Состояние автозапуска при подаче питания AC. |
| 149 | `SetAcAutoBoot` | `(b) -> (b)` | `(enabled: bool) -> zbus::fdo::Result<bool>` | `ManageHardware` | `Misc` | Включает или отключает автозапуск от AC (только на поддерживаемых DMI-платах). |
| 150 | `GetLightbarBatteryStateJSON` | `() -> (s)` | `() -> zbus::fdo::Result<String>` | `Read` | `Read` | JSON состояния и RGB-цвета Lightbar при работе от батареи. |
| 151 | `SetLightbarBatteryStateJSON` | `(s) -> (b)` | `(json: String) -> zbus::fdo::Result<bool>` | `ManageHardware` | `Lighting` `[256KB]` | Задаёт состояние и RGB (`0..=200`) Lightbar от батареи (`parse_lightbar_battery_patch`). |
| 152 | `GetStorageDrainJSON` | `() -> (s)` | `() -> zbus::fdo::Result<String>` | `Read` | `Read` | JSON состояния режима разряда батареи для хранения (Storage Drain). |
| 153 | `SetStorageDrainJSON` | `(s) -> (b)` | `(json: String) -> zbus::fdo::Result<bool>` | `ManageHardware` | `Charging` `[256KB]` | Запускает (`minutes 1..=1440`, `target_percent 0..=100`) или останавливает Storage Drain (`parse_storage_drain_command`). |
| 154 | `GetFanSwitchSpeedJSON` | `() -> (s)` | `() -> zbus::fdo::Result<String>` | `Read` | `Read` | JSON настройки скорости реакции вентиляторов (`Fan Switch Speed`). |
| 155 | `SetFanSwitchSpeed` | `(by) -> (b)` | `(enabled: bool, level: u8) -> zbus::fdo::Result<bool>` | `ManageHardware` | `PowerGpu` | Задаёт скорость реакции вентиляторов (`level 0..=127`). |
| 156 | `GetTccTargetTempAmd` | `() -> (i)` | `() -> zbus::fdo::Result<i32>` | `Read` | `Read` | Текущая целевая температура TCC для AMD (в °C). |
| 157 | `SetTccTargetTempAmd` | `(i) -> (b)` | `(temp_c: i32) -> zbus::fdo::Result<bool>` | `ManageHardware` | `PowerGpu` | Задаёт целевую температуру TCC для AMD (`80..=120` °C). |
| 158 | `SetTurboMode0x1A` | `() -> (b)` | `() -> zbus::fdo::Result<bool>` | `ManageHardware` | `PowerGpu` | Активирует Turbo-режим шасси `0x1A`. |
| 159 | `GetDGpuTuningJSON` | `() -> (s)` | `() -> zbus::fdo::Result<String>` | `Read` | `Read` | JSON текущего тюнинга NVIDIA dGPU (офсеты частот, лимиты, кривая V/F). |
| 160 | `SetDGpuTuningJSON` | `(s) -> (b)` | `(payload: String) -> zbus::fdo::Result<bool>` | `ManageHardware` | `PowerGpu` `[256KB]` | Применяет офсеты частот, locked clocks или V/F undervolt (`validate_dgpu_tuning_json`). |
| 161 | `ResetDGpuTuning` | `() -> (b)` | `() -> zbus::fdo::Result<bool>` | `ManageHardware` | `PowerGpu` | Сбрасывает офсеты частот, locked clocks и V/F-кривую NVIDIA dGPU к заводским значениям. |

---

## 4. Сигналы D-Bus (всего 7)

Все сигналы публикуются на обоих интерфейсах (`com.uniwill.uccd` и `de.uniwill.uccd`) и на обоих путях (`/com/uniwill/uccd` и `/de/uniwill/uccd`).

| # | Сигнал (D-Bus / Rust `#[zbus(signal)]`) | Сигнатура D-Bus | Аргументы | Условие генерации |
|---|---|---|---|---|
| 1 | `ProfileChanged` (`profile_changed`) | `(sss)` | `profile_id: &str`, `keyboard_profile_id: &str`, `fan_profile_id: &str` | Смена активного профиля (`SetActiveProfile`, `ApplyProfile`, смена источника питания по `stateMap`), а также обновление связанного профиля вентиляторов или подсветки клавиатуры. |
| 2 | `ModeReapplyPendingChanged` (`mode_reapply_pending_changed`) | `(b)` | `pending: bool` | Изменение флага отложенного повторного применения режима (`true` при обнаружении рассинхронизации, `false` после вызова `ConsumeModeReapplyPending`). |
| 3 | `PowerStateChanged` (`power_state_changed`) | `(s)` | `state: &str` | Изменение активного состояния питания (`power_ac`, `power_bat`, `power_type_c`, `power_wc`). |
| 4 | `PowerPolicyChanged` (`power_policy_changed`) | `(s)` | `json: &str` | Изменение решения политики питания (смена источника питания, `SetManualPowerMode`, `RegisterPowerRequest`/`UnregisterPowerRequest`, подключение/отключение СЖО). Payload совпадает с `GetPowerPolicyJSON`. |
| 5 | `PowerDeviceStatusChanged` (`power_device_status_changed`) | `(s)` | `json: &str` | Обновление статуса периферийных устройств питания после сканирования (`ScanPowerDevices`), смены настроек (`SetPowerDeviceSettingsJSON`) или смены режима питания. Payload совпадает с `GetPowerDeviceStatusJSON`. |
| 6 | `LightbarSettingsChanged` (`lightbar_settings_changed`) | `(s)` | `json: &str` | Сохранение новых настроек Lightbar через `SetLightbarSettingsJSON`. Payload совпадает с `GetLightbarSettingsJSON`. |
| 7 | `WaterCoolerStatusChanged` (`water_cooler_status_changed`) | `(s)` | `status: &str` | Изменение состояния подключения, питания, вентилятора, помпы или автоконтроля СЖО LCT. |

---

## 5. Основные схемы данных

### 5.1. `ActiveProfile` (`GetActiveProfileJSON`, `ApplyProfile`, `SaveCustomProfile`)

Сериализация использует `camelCase` (`crates/ucc-core/src/profile.rs`):

```json
{
  "id": "frixit-ac",
  "name": "Performance",
  "description": "AC performance profile",
  "display": {
    "brightness": 100,
    "useBrightness": false,
    "refreshRate": 165,
    "useRefRate": true,
    "xResolution": -1,
    "yResolution": -1,
    "useResolution": false
  },
  "cpu": {
    "onlineCores": 16,
    "hwpDynamicBoost": false,
    "scalingMinFrequency": 400000,
    "scalingMaxFrequency": 5100000,
    "governor": "powersave",
    "energyPerformancePreference": "balance_performance",
    "noTurbo": false
  },
  "webcam": {
    "status": true,
    "useStatus": false
  },
  "fan": {
    "useControl": true,
    "fanProfile": "Balanced",
    "sameSpeed": true,
    "autoControlWC": true
  },
  "keyboard": {
    "keyboardProfileName": "",
    "keyboardProfileId": "",
    "keyboardProfileData": ""
  },
  "odmProfile": { "name": "enthusiast" },
  "odmPowerLimits": { "tdpValues": [45, 65, 90] },
  "nvidiaCTGPOffset": 15,
  "selectedKeyboardProfile": "default"
}
```

Примечание: `odmPowerLimits` при десериализации принимает как объект `{"tdpValues": [PL1, PL2, PL4]}`, так и плоский массив `[PL1, PL2, PL4]`.

В `fan.fanProfile` рекомендуется передавать ID кривой, например `fan-balanced`. Клиент Qt также принимает старые имена встроенных кривых (`Balanced` в примере) и однозначные имена пользовательских кривых без учёта регистра. При сохранении выбранной кривой клиент записывает её ID. Если ссылка не разрешается однозначно и пользователь не выбрал другую кривую, клиент сохраняет старую ссылку и вложенные таблицы.

При `fan.sameSpeed = true` оба вентилятора получают большую из двух рассчитанных скоростей. При `false` контроллер рассчитывает каналы раздельно. [Температурная защита и общий Fan Boost](HARDWARE_MATRIX.md#ramfan-control) действуют в обоих режимах.

### 5.2. `PowerPolicy` (`GetPowerPolicyJSON`, `PowerPolicyChanged`)

```json
{
  "real_power_source": "ac",
  "current_mode": "ac",
  "manual_mode": "auto",
  "profile_state": "power_ac",
  "water_cooler_connected": false,
  "registered_apps": [
    {
      "owner": ":1.84",
      "name": "blender",
      "reason": "render",
      "force_mode": "ac"
    }
  ],
  "revision": 4
}
```

Допустимые значения:
- `real_power_source`, `current_mode`: `"ac"`, `"type_c"`, `"bat"`.
- `manual_mode`: `"auto"`, `"ac"`, `"type_c"`, `"bat"`.
- `profile_state`: `"power_ac"`, `"power_type_c"`, `"power_bat"`, `"power_wc"`.

### 5.3. `FanData` (`GetFanDataCPU`, `GetFanDataGPU1`, `GetFanDataGPU2`)

Тип D-Bus: `a{sv}` (`HashMap<String, OwnedValue>`). Каждый ключ содержит вложенный словарь `a{sv}` с меткой времени (`i64`, Unix мс) и значением (`i32`, `-1` при недоступности). Ключ `"realRpm"` опционален и присутствует только когда аппаратный бэкенд поддерживает чтение тахометра RPM:

```text
{
  "temp":    { "timestamp": <i64 ms>, "data": <i32 °C> },
  "speed":   { "timestamp": <i64 ms>, "data": <i32 %> },
  "realRpm": { "timestamp": <i64 ms>, "data": <i32 RPM> } // опционально
}
```

### 5.4. `DGpuInfo` и `IGpuInfo` (`GetDGpuInfoValuesJSON`, `GetIGpuInfoValuesJSON`)

Для отсутствующих сенсоров на границе IPC возвращаются сентинелы `-1` / `-1.0` (для смещений частот `-999`, для строковых полей `""`, для `vendor` — `"unknown"`).

`GetDGpuInfoValuesJSON`:

```json
{
  "vendor": "nvidia",
  "isSleeping": false,
  "d0MetricsUsage": true,
  "temp": 52.0,
  "coreFrequency": 1410.0,
  "maxCoreFrequency": 2100.0,
  "vramFrequency": 7000.0,
  "powerDraw": 34.5,
  "maxPowerLimit": 140.0,
  "enforcedPowerLimit": 115.0,
  "computeUtilPct": 28,
  "memoryUtilPct": 14,
  "vramUsedMiB": 1536,
  "vramTotalMiB": 8192,
  "perfLimitReason": "None",
  "encoderUtilPct": 0,
  "decoderUtilPct": 0,
  "currentPstate": 0,
  "grClockOffsetMHz": 0,
  "memClockOffsetMHz": 0,
  "coreVoltageMv": 825
}
```

`GetIGpuInfoValuesJSON`:

```json
{
  "vendor": "amd",
  "temp": 46.0,
  "coreFrequency": 800.0,
  "maxCoreFrequency": 2200.0,
  "powerDraw": 6.2
}
```

### 5.5. `KeyboardBacklightStates` и `Capabilities`

`GetKeyboardBacklightCapabilitiesJSON`:

```json
{
  "modes": [0],
  "zones": 4,
  "maxBrightness": 255,
  "maxRed": 255,
  "maxGreen": 255,
  "maxBlue": 255,
  "ledIds": [0, 1, 2, 3]
}
```

`GetKeyboardBacklightStatesJSON` (массив длины `zones`):

```json
[
  { "brightness": 128, "red": 255, "green": 128, "blue": 0 },
  { "brightness": 128, "red": 255, "green": 128, "blue": 0 }
]
```

### 5.6. `LightbarSettings` (`GetLightbarSettingsJSON`, `SetLightbarSettingsJSON`)

```json
{
  "managed": true,
  "silent_mode": false,
  "welcome_anim": false,
  "power_settings": {
    "ac": {
      "enabled": true,
      "brightness_val": 255,
      "mode": "Pulse (stays on)",
      "color_mode": "Auto"
    },
    "type_c": {
      "enabled": true,
      "brightness_val": 150,
      "mode": "Pulse (stays on)",
      "color_mode": [0, 128, 255]
    },
    "bat": {
      "enabled": false,
      "brightness_val": 50,
      "mode": "Flash (stays off)",
      "color_mode": "Auto"
    }
  }
}
```

Допустимые значения `mode`: `"Pulse (stays on)"`, `"Pulse (stays off)"`, `"Flash (stays off)"`, `"Rainbow"`, `"Police Strobe"`, `"Disco"`.
Допустимые значения `color_mode`: `"Auto"` либо массив `[r, g, b]` (`0..=255`).

### 5.7. `PowerDeviceSettings` (`GetPowerDeviceSettingsJSON`, `SetPowerDeviceSettingsJSON`)

```json
{
  "enabled": false,
  "keepNvidiaAwake": false,
  "cpu": {},
  "devices": [],
  "lid": {
    "wakeOnlyLidAndKeyboard": true
  }
}
```

### 5.8. `DriverHealth` (`GetDriverHealthJSON`)

```json
{
  "healthy": true,
  "kernel": "7.3.8-1-cachyos",
  "platformBackend": "uwcc",
  "startupState": "ready",
  "deadman_supported": true,
  "deadman_status": "supported",
  "deadman_warning": "",
  "runningUccdVersion": "1.2.0",
  "installedUccdVersion": "unknown",
  "loadedDriverSrcversion": "3D2C8485BA15095DC88E996",
  "installedDriverSrcversion": "unknown",
  "pendingRestart": false,
  "pendingReboot": false,
  "issues": [],
  "message": ""
}
```

При наличии проблем `healthy` равен `false`, `issues` содержит массив описаний, `message` формируется в виде многострочной сводки с указанием версии ядра. На бэкенде `uwcc` диагностика RGB-клавиатуры и Lightbar проверяет как sysfs LED-интерфейсы (`/sys/class/leds/rgb:*`), так и активные нативные `hidraw`-контроллеры (`keyboard_ctrl` / `lightbar_ctrl`); поля `pendingRestart` и `pendingReboot` отслеживают несовпадение запущенной и установленной на диске версий `uccd` / `uwcc_rs`.

### 5.9. Бинарный формат `GetMonitorDataSince`

Метод `GetMonitorDataSince(since_timestamp_ms: i64) -> Vec<u8>` возвращает последовательность блоков в **little-endian** порядке байт (`crates/ucc-hardware/src/telemetry/history.rs`). Пустые серии опускаются.

Структура одного блока серии:

| Смещение | Размер | Тип | Поле |
|---|---|---|---|
| `0` | 1 байт | `u8` | `metric_id` (`0..=9`) |
| `1` | 4 байта | `u32` (little-endian) | `count` (число точек в серии) |
| `5 + k*16` | 8 байт | `i64` (little-endian) | `timestamp_ms` (Unix timestamp в миллисекундах) |
| `13 + k*16` | 8 байт | `f64` (little-endian) | `value` (значение метрики) |

Таблица идентификаторов `MetricId`:

| `metric_id` | Имя (`MetricId::name`) | Метрика |
|---|---|---|
| `0` | `cpuTemp` | Температура CPU (°C) |
| `1` | `cpuFanDuty` | Заполнение вентилятора CPU (%) |
| `2` | `cpuPower` | Потребление CPU (Вт) |
| `3` | `cpuFrequency` | Частота CPU (МГц) |
| `4` | `gpuTemp` | Температура dGPU (°C) |
| `5` | `gpuFanDuty` | Заполнение вентилятора dGPU (%) |
| `6` | `gpuPower` | Потребление dGPU (Вт) |
| `7` | `gpuFrequency` | Частота ядра dGPU (МГц) |
| `8` | `gpuVramFrequency` | Частота VRAM dGPU (МГц) |
| `9` | `gpuCoreVoltage` | Напряжение ядра dGPU (мВ) |

Ограничения буфера и fail-closed декодера (`decode_history_binary`):
- В памяти удерживается не более `MAX_POINTS_PER_SERIES = 10_000` точек на серию.
- Декодер отклоняет буфер при `count > 1_000_000` (`MAX_DECODE_POINTS_PER_SERIES`), суммарном числе точек `> 1_000_000` (`MAX_DECODE_TOTAL_POINTS`), дублирующемся `metric_id`, неизвестном `metric_id > 9` или усечённых байтах.

---

## 6. Windows Named Pipe IPC (`crates/ucc-dbus/src/ipc.rs`, `named_pipe.rs`)

На Windows демон обслуживает идентичный набор из 161 метода `UccdBackend` (включая `HasTemporaryFanCurves`, `Get/SetLightbarPowerLimitPercent` и `GetDGpuTuningJSON`/`SetDGpuTuningJSON`/`ResetDGpuTuning`) поверх именованного канала `\\.\pipe\ucc-rusted` (`WINDOWS_NAMED_PIPE_PATH`).

### Фрейминг и ограничения размера

- Протокол: построчные UTF-8 JSON-RPC фреймы (`\n`-delimited):
  - Запрос: `IpcRequest { "id": u64, "method": String, "params": Value }`
  - Ответ: `IpcResponse { "id": u64, "ok": bool, "result"?: Value, "error"?: String }`
- Ограничения размера фреймов: запросы клиента ограничены `MAX_IPC_FRAME_BYTES = 262144` байт (256 KiB, алиас `MAX_JSON_PAYLOAD_BYTES` / `ucc_contracts::MAX_ACTION_REQUEST_BYTES`), а ответы сервера клиенту — `MAX_IPC_RESPONSE_BYTES = 16777216` байт (16 MiB, декодируются через `decode_response_frame` для крупных ответов вроде `GetMonitorDataSince`, `GetProfilesJSON` и `GetDiagnosticsJSON`). Декодер `decode_frame_bounded` работает fail-closed: пустые и невалидные JSON-фреймы отклоняются с возвратом ответа об ошибке (сессия остаётся открытой), а превышающие лимит фреймы (`NamedPipeError::FrameTooLarge`) и ошибки транспорта/UTF-8 немедленно завершают соединение.
- Ограничение коротких идентификаторов: `MAX_IPC_IDENTIFIER_BYTES = 64` байта.
- Классификация доступа (`required_access_level` -> `IpcAccessLevel::{Read, Control, ManageHardware}`) полностью зеркалирует `AuthAction` из D-Bus, включая динамическую эскалацию и строгий запрет `FORBIDDEN_PUMP_VOLTAGE_CODE = 1` (`V12`). Неизвестные имена методов возвращают `None` и отклоняются.

### Политика SDDL ACL и изоляция клиентов

- Каноническая строка SDDL (`WINDOWS_PIPE_SDDL`):
  ```text
  D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x0012019b;;;IU)
  ```
- Инварианты валидатора `PipeAclPolicy::parse_and_validate`:
  - Обязательный защищённый DACL `D:P` (без наследования ACE).
  - Разрешённый allowlist субъектов строго ограничен `SY` (LocalSystem, `GA`), `BA` (Built-in Administrators, `GA`) и `IU` (Interactive Users, `0x0012019b` — только чтение/запись данных и атрибутов без `FILE_CREATE_PIPE_INSTANCE`, которое выдаёт `GW`; валидатор допускает для `IU` только `0x0012019b` или `GR`).
  - Явно запрещены/исключены `WD` (Everyone), `AN` (Anonymous), `NU` (Network), `AU` (Authenticated Users) и `BG` (Built-in Guests).
- Усиление Win32-транспорта (`Win32NamedPipeTransport`, `NamedPipeServer`):
  - Создание канала с `FILE_FLAG_FIRST_PIPE_INSTANCE` (для первого экземпляра) и `PIPE_REJECT_REMOTE_CLIENTS`; клиент открывает канал с `PIPE_CLIENT_ACCESS = 0x0012019b` и `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION_FLAG`.
  - Fail-closed идентификация клиента через `ImpersonateNamedPipeClient` (`validate_windows_client_security_context`) с проверкой уровня имперсонации `>= SECURITY_IDENTIFICATION` (`1`) и уровня целостности токена (`TokenIntegrityLevel`): для всех клиентов требуется `>= Medium`, для `SY`/`BA` строго требуется `>= High` (неповышенный токен `BA` уровня `Medium` отклоняется, а повышенные `SY`/`BA` получают `is_privileged = true`: `Read`/`Control`/`ManageHardware`), для `IU` дополнительно проверяется совпадение с активной консольной сессией (`TokenSessionId == WTSGetActiveConsoleSessionId()` и `!= 0xFFFFFFFF`, неконсольные/RDP/фоновые `IU`-сессии отклоняются, консольные получают `is_privileged = false`: `Read`/`Control`, отказ на `ManageHardware`), удалённые клиенты (`is_local = false`) всегда отклоняются. Захваченные атрибуты токена привязываются к `CallerIdentity` через структуру `WindowsTransportAuthority { session_id: u32, integrity_rid: u32, logon_id: u64 }` (`CallerIdentity::with_windows_authority`).
  - Перекрывающийся (overlapped) I/O с отменой через `CancelIoEx`, ограниченный пул воркеров (`DEFAULT_MAX_PIPE_WORKERS = 16`, ожидание слота `DEFAULT_WORKER_ACQUIRE_TIMEOUT = 5 с`), отдельный таймаут ожидания первого валидного фрейма `FIRST_FRAME_IO_TIMEOUT_MS = 5 с`, таймаут простоя (idle) соединения `DEFAULT_CONNECTION_TIMEOUT = 300 с` (обновляется при каждом валидном запросе и пересчитывается перед чтением и записью каждого фрейма) и гарантированный вызов `backend.on_client_disconnected` при EOF/закрытии соединения (отзыв `SessionBound` аренд и `RegisterPowerRequest`).

---

## 7. Примеры инспекции через `busctl` и `gdbus`

### Интроспекция и проверка доступности сервиса

```bash
busctl status com.uniwill.uccd
busctl introspect com.uniwill.uccd /com/uniwill/uccd com.uniwill.uccd
busctl introspect de.uniwill.uccd /de/uniwill/uccd de.uniwill.uccd
```

### Вызовы методов через `busctl`

```bash
# Версия демона и здоровье драйверов
busctl call com.uniwill.uccd /com/uniwill/uccd com.uniwill.uccd UccdVersion
busctl call com.uniwill.uccd /com/uniwill/uccd com.uniwill.uccd GetDriverHealthJSON

# Активный профиль, политика питания и статус временных кривых вентиляторов
busctl call com.uniwill.uccd /com/uniwill/uccd com.uniwill.uccd GetActiveProfileJSON
busctl call com.uniwill.uccd /com/uniwill/uccd com.uniwill.uccd GetPowerPolicyJSON
busctl call com.uniwill.uccd /com/uniwill/uccd com.uniwill.uccd HasTemporaryFanCurves

# Активация профиля (требует com.uniwill.uccd.control)
busctl call com.uniwill.uccd /com/uniwill/uccd com.uniwill.uccd SetActiveProfile s "__balanced__"

# Установка порога окончания зарядки (требует com.uniwill.uccd.manage-hardware)
busctl call com.uniwill.uccd /com/uniwill/uccd com.uniwill.uccd SetChargeEndThreshold i 80

# Бинарная телеметрия за последнюю минуту (since_timestamp_ms = 0 -> вся история)
busctl call com.uniwill.uccd /com/uniwill/uccd com.uniwill.uccd GetMonitorDataSince x 0
```

### Вызовы методов и мониторинг сигналов через `gdbus`

```bash
# Интроспекция XML
gdbus introspect --system --dest com.uniwill.uccd --object-path /com/uniwill/uccd

# Вызов метода
gdbus call --system \
  --dest com.uniwill.uccd \
  --object-path /com/uniwill/uccd \
  --method com.uniwill.uccd.GetDGpuInfoValuesJSON

# Подписка на все сигналы демона
gdbus monitor --system \
  --dest com.uniwill.uccd \
  --object-path /com/uniwill/uccd
```

---

## v1.0.0 Extended Platform, Schema & D-Bus Contract

### PlatformBackend Extensions (`crates/ucc-hardware/src/platform.rs`)
- `read_tcc_offset(&self) -> Result<u8, PlatformError>` — returns offset in °C from TjMax (e.g. `10` for `95 °C` at `TjMax = 105 °C`; on chassis `0x1A` reads `0x0463 & 0x7F`).
- `set_tcc_offset(&self, offset_c: u8) -> Result<(), PlatformError>` — on `0x1A` writes `0x80 | offset_c` to `0x0786` (valid range `0..=40`; user-facing `80..=105 °C` maps to `0..=25`).
- `read_dynamic_boost_watts(&self) -> Result<i32, PlatformError>` — on `0x1A` reads `0x07D5` live or `0x0746`.
- `set_dynamic_boost_watts(&self, watts: i32) -> Result<(), PlatformError>` — on `0x1A` writes `0x0743 BIT(1)`, `0x0745 = 0xFF/0x00`, `0x0746 = watts`, `PWDB`.
- `read_pmsc_mode(&self) -> Result<&'static str, PlatformError>` — returns one of `"office"`, `"gaming"`, `"turbo"`, `"custom"`.

### Profile & Settings Schema Extensions (`crates/ucc-core/`, `crates/ucc-config/`)
- `ProfileCpu.maxTempC` (`Option<u8>`, range `80..=105`, `None` = leave TCC unchanged).
- `UccProfile.nvidia_ctgp_offset` (`Option<i32>`, range `-50..=100`) and `nvidiaDynamicBoostW` (`Option<u8>`, range `0..=25`).
- `UccSettings` persisted top-level fields (optional, omitted when `None`): `waterCoolerEnabled`, `waterCoolerLed`, `fnLockEnabled`, `sensorDataCollection`, `dgpuD0Metrics`, `monitorHistoryHorizonSeconds` (`1..=86400`), and `experimental`:
  - `experimental.modeButton0x00b0Action`: `"firmware"` (default), `"cycle_profiles"`, `"toggle_custom_max"`, `"emit_key_f14"`.
  - `experimental.hotkeyActions`: map from `VALID_HOTKEY_IDS` (`fn_f2`, `fn_f4`, `fn_f6`, `fn_f7`, `camera`, `fan_boost`, `mode_button`) to `VALID_HOTKEY_ACTIONS` (`default`, `firmware`, `disabled`, `lock_screen`, `cycle_profiles`, `toggle_custom_max`, `toggle_webcam`, `toggle_win_lock`, `emit_key_f13`..`emit_key_f20`).

### D-Bus / IPC Extensions (`com.uniwill.uccd`, `de.uniwill.uccd`, `\\.\pipe\ucc-rusted`)
- `HasTemporaryFanCurves() -> b` (`AuthAction::Read` / `OffloadLane::Read`): additive read-only getter exposing live temporary fan-curve override state (161 methods / 7 signals total across canonical, legacy, and Windows Named Pipe IPC).
- `GetCpuPowerValuesJSON() -> s`: optional `"pl1W"`, `"pl2W"`, `"pl4W"`, `"tccLimitC"`, `"pmscMode"` (`"office"|"gaming"|"turbo"|"custom"`).
- `GetDGpuInfoValuesJSON() -> s`: optional `"ctgpW"`, `"dynamicBoostW"`.
- `GetSystemInfoJSON() -> s` может возвращать `dynamicBoostRangeW` в виде пары `[min, max]` в ваттах. Редактор ограничивает аппаратный диапазон пределами схемы профиля 0–25 Вт. Отсутствие поля исключает редактирование Dynamic Boost.
- `GetSystemInfoJSON() -> s` включает опциональный объект `powerAdapter` при успешном чтении контроллера питания. Поля `dcConnected`, `usbPdConnected`, `eprActive` и `turboSupported` имеют тип boolean. `dcWatts` и `usbPdWatts` обозначают номинал блока питания и доступную мощность PD в ваттах. `voltageMv` задаёт напряжение в милливольтах. Неизвестные числовые значения передаются как `null`. Источник выбирается по `real_power_source` из `GetPowerPolicyJSON`. Мощности двух входов не складываются.
- `GetSystemInfoJSON() -> s`: `"tccSupported"`, `"tccMinC": 80`, `"tccMaxC": 105`, `"tccOffset"`, `"tccLimitC"` (`105 - tccOffset`).
- Experimental & hotkey methods (`Read` for getters, `ManageHardware` for setters):
  - `GetModeButtonAction() -> s`, `SetModeButtonAction(action: s) -> b`
  - `GetHotkeyActionsJSON() -> s`, `SetHotkeyAction(key: s, action: s) -> b`

### v1.3.0 dGPU Tuning & Undervolting Methods
- `GetDGpuTuningJSON() -> s` (`Read` / `OffloadLane::Read`): returns current NVIDIA GPU tuning state and V/F curve as JSON.
- `SetDGpuTuningJSON(payload: s) -> b` (`ManageHardware` / `OffloadLane::PowerGpu`): applies core/VRAM clock offsets, optional locked clock bounds, or V/F curve flatten undervolt (`[256KB]`, validated via `ec_ext_dbus::validate_dgpu_tuning_json`).
- `ResetDGpuTuning() -> b` (`ManageHardware` / `OffloadLane::PowerGpu`): resets all NVIDIA GPU clock offsets, locked clocks, and V/F curve to stock.
