# Технический анализ (Clean-Room): управление батареей, аппаратные переключатели, Display MUX и WMI/OSD-события контроллера EC Uniwill

Настоящий отчёт выполнен по принципу clean-room (извлечены исключительно адреса регистров EC, битовые маски, кодировки, последовательности записи и спецификации протоколов без копирования исходного кода) на основе перекрёстного аудита четырёх источников:

- [Liddo-kun/MechControl-RE](https://github.com/Liddo-kun/MechControl-RE) ([IDY_7Y.json](https://github.com/Liddo-kun/MechControl-RE/blob/main/Profiles/MECHREVO/IDY_7Y.json), [ec.h](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec.h), [ec.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec.cpp), [ec_session.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec_session.cpp), [controller.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/controller.cpp), [peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp), [architecture.md](https://github.com/Liddo-kun/MechControl-RE/blob/main/docs/architecture.md))
- [aspidovss/open-uniwill-cc](https://github.com/aspidovss/open-uniwill-cc) ([Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md), [regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py), [events.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/events.py))
- Официальный драйвер ядра Linux: [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [uniwill-wmi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.c)
- Локальный репозиторий `UCC-rust-migration`: `crates/ucc-hardware/src/uwcc/mod.rs`, `crates/ucc-hardware/src/uwcc/wmi_events.rs`, `kernel/uwcc-rs/src/validation.rs`, `kernel/uwcc-rs/src/acpi_shim.c`

---

## 1. Управление батареей и телеметрия питания

### 1.1 Пороги заряда (`0x07B9` и `0x07D0`)

| Регистр | Доступ | Биты / Маска | Кодировка и семантика | Источники |
|---|---|---|---|---|
| `0x07B9` (`EC_ADDR_CHARGE_CTRL`) | R/W (volatile) | `bits 6:0` (`0x7F`, `CHARGE_CTRL_MASK`) | Верхний порог заряда в процентах: допустимы **`0`** (отключено / 100 %) или **`20..=100`** (`kernel/uwcc-rs/src/validation.rs:237`; значения `1..19` и `> 100` отклоняются с `-EINVAL`). На `N133MRO62` действует при гейте `0x0742 BIT(2) == 1`; на legacy-прошивках `0` также интерпретируется как «порог не инициализирован / 100 %». | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md), [ec_register_reference_n133mro62.md](./ec_register_reference_n133mro62.md) |
| `0x07B9` (`EC_ADDR_CHARGE_CTRL`) | R (устанавливается EC) | `bit 7` (`0x80`, `CHARGE_CTRL_REACHED`) | Флаг достижения заданного порога заряда (устанавливается прошивкой EC). Из-за него регистр помечен как `volatile`. **Критическое правило:** при записи нового порога бит 7 **нельзя** записывать обратно в EC (обновлять только биты `6:0` либо обнулять бит 7). | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md) |
| `0x07D0` (`CHARGE_LIMIT_DOWN`) | R/W | `bits 7:0` (`1..95`) | Нижний порог возобновления заряда на legacy-шасси (напр. Tsunami X629). **На `N133MRO62` (`X6AR55xY`) 0 обращений (неактивен)** — отключён в `ChassisProfile::intel_x6ar55xy()`. Персистентный лимит на `N133MRO62` — `0x07B9[6:0]` (сохраняется в I2C EEPROM `0xA0:0xF3`; `UwccBackend` пропускает запись при неизменном значении) и альтернативный FlexiCharger `0x073F`. | [ec_register_reference_n133mro62.md](./ec_register_reference_n133mro62.md), [Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md) |

**Особенности персистентности:** на части плат Uniwill регистр `0x07B9` сбрасывается после выхода из сна (`S3`/`s2idle`). Драйвер [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) сохраняет значение `0x07B9` перед сном и восстанавливает биты `6:0` (`CHARGE_CTRL_MASK`) при пробуждении; служба [open-uniwill-cc](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md) дополнительно повторно применяет настройку после сна и подключения БП (сразу и через 6 с).

### 1.2 Режимы защиты батареи (`0x07A6`) и взаимоисключительность

| Регистр | Доступ | Поле / Маска | Значение поля | Режим / Sysfs (`charge_types`) | Снижение напряжения заряда (per-cell) | Источники |
|---|---|---|---|---|---|---|
| `0x07A6` (`EC_ADDR_OEM_4`) | R/W (volatile) | `bits 5:4` (`0x30`, `CHARGING_PROFILE_MASK`) | `0b00` (`0x00`; с `bit3=1`: `0x08`) | **High Capacity** (`Standard`) | `0 мВ` | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [IDY_7Y.json](https://github.com/Liddo-kun/MechControl-RE/blob/main/Profiles/MECHREVO/IDY_7Y.json), [peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |
| `0x07A6` (`EC_ADDR_OEM_4`) | R/W (volatile) | `bits 5:4` (`0x30`) | `0b01` (`0x10`; с `bit3=1`: `0x18`) | **Balanced** (`Long Life`) | `-100 мВ / ячейку` | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [IDY_7Y.json](https://github.com/Liddo-kun/MechControl-RE/blob/main/Profiles/MECHREVO/IDY_7Y.json), [peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |
| `0x07A6` (`EC_ADDR_OEM_4`) | R/W (volatile) | `bits 5:4` (`0x30`) | `0b10` (`0x20`; с `bit3=1`: `0x28`) | **Stationary** (`Trickle`) | `-200 мВ / ячейку` | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [IDY_7Y.json](https://github.com/Liddo-kun/MechControl-RE/blob/main/Profiles/MECHREVO/IDY_7Y.json), [peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |

**Ключевые аппаратные ограничения:**

- **Роль бита `0x07A6 BIT(3)`:** В [open-uniwill-cc](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py) бит 3 отвечает за индикатор (LED) тачпада, а в [MechControl-RE](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec_session.cpp) (`ec_session.cpp`) он считывается при старте как `battery_bit3 = reg(0x7A6) & 0x08` и сохраняется при записи маски `0x38` (давая `0x08/0x18/0x28` при `bit3=1` или `0x00/0x10/0x20` при `bit3=0`). В [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) модифицируется строго маска `GENMASK(5, 4)` (`0x30`), что автоматически не трогает `BIT(3)` и `BIT(6)`.
- **Взаимоисключительность `0x07B9` и `0x07A6`:** В драйвере [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) флаги `UNIWILL_FEATURE_BATTERY_CHARGE_LIMIT` (`0x07B9`) и `UNIWILL_FEATURE_BATTERY_CHARGE_MODES` (`0x07A6`) строго взаимоисключающие:
  - Старые платформы (`LAPQC71A/B`, `LAPAC71H`, `LAPKC71E/F`) поддерживают процентный порог `0x07B9`.
  - В upstream `uniwill-acpi.c` новые платформы (`GMx*`, `PHx*`, `GKx*`, `X4SP4NAL`, `xxxx55xx` включая `X6AR55xY` / MECHREVO Yaoshi и Aurora X) по DMI-дескриптору используют режимы `0x07A6`. Однако на `X6AR55xY` с прошивкой `N133MRO62` (см. `L20` и [ec_register_reference_n133mro62.md](./ec_register_reference_n133mro62.md)) регистр **`0x07B9[6:0]` фактически активен и персистентен** (при гейте `0x0742 BIT(2) == 1` EC сравнивает `0x04AB >= 0x07B9[6:0]`, выставляет `BIT(7)` и сохраняет порог в EEPROM), тогда как `0x07D0` имеет 0 обращений (неактивен). На других новых шасси без этого гейта `0x07B9`/`0x07D0` игнорируются прошивкой, и АКБ продолжает заряжаться до 100 % ([Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md), [architecture.md](https://github.com/Liddo-kun/MechControl-RE/blob/main/docs/architecture.md)).
- **Сброс при подключении БП:** EC может временно перезаписать `0x07A6` при подключении внешнего питания (`UNIWILL_OSD_DC_ADAPTER_CHANGED = 0xAB`) и после сна. Поэтому хост обязан кэшировать выбранный режим и восстанавливать его по событию `0xAB` и на `resume` ([uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c)).

### 1.3 Таймер `0x07F4..0x07F6` (Storage Drain / калибровка на `N133MRO62`; Charge Hold в MechControl-RE)

> **Уточнение по `N133MRO62` (`ECVER 0x86`):** в прошивке `N133MRO62` (`X6AR55xY`) связка `0x07F4..0x07F5` (16-битный таймер обратного отсчёта) + `0x07F6` (проверяемый по границам целевой параметр / целевой `%`, по умолчанию `30%`) реализует принудительный разряд до уровня хранения (*Storage Drain* / калибровка) и хостовый countdown-override, а не обходной «Charge Hold на 100%»; для ограничения заряда на `N133MRO62` используется нативный `0x07B9[6:0]` (при `0x0742.2 == 1`), а `0x07F4..0x07F6` закрыты в `uwcc-rs` v1.0. Дополнительно в `N133MRO62` доступны поячеечные напряжения 4S-АКБ (`0x053A..0x0541`, мВ) и согласованная мощность USB-C PD Port 1/2 (`0x07CD`/`0x07CE`, Вт; `0x07AC` при `ECVER >= 0x86`).

На прошивках Uniwill без активного процентного порога `0x07B9` (например, `IDY_7Y` EC 77.0 в [MechControl-RE](https://github.com/Liddo-kun/MechControl-RE/blob/main/docs/architecture.md)) эта же тройка регистров `0x07F4..0x07F6` используется как аппаратный таймер удержания заряда (Timed Charge Hold) путём явной записи `0x07F6 = 100` (чтобы подавить принудительный разряд):

| Регистр | Доступ | Формат | Назначение | Источники |
|---|---|---|---|---|
| `0x07F4` | R/W | `uint8` (старший байт) | Старший байт 16-битного таймера обратного отсчёта в минутах (`minutes >> 8`, Big-Endian, диапазон `0..65535`). EC уменьшает счётчик каждую минуту. | [ec.h](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec.h), [ec.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec.cpp) |
| `0x07F5` | R/W | `uint8` (младший байт) | Младший байт таймера обратного отсчёта в минутах (`minutes & 0xFF`). | [ec.h](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec.h), [ec.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec.cpp) |
| `0x07F6` | R/W | `uint8` (`0..100`) | Целевой уровень заряда (%) / параметр override. В режиме Charge Hold (`MechControl-RE`, пока таймер `> 0`) EC блокирует зарядку при `SoC <= target` и **разряжает** батарею при `SoC > target`, поэтому там всегда пишут `100` (по умолчанию `30 %`); на `N133MRO62` используется для *Storage Drain* / калибровки (проверяется по границам EC). | [ec.h](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec.h), [ec.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec.cpp) |

**Протокол безопасного применения Charge Hold (`MechControl-RE`, только для прошивок без активного `0x07B9`; не используется на `N133MRO62` в v1.0)** ([ec.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec.cpp), [controller.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/controller.cpp)):

1. **Предварительная проверка прошивки (до любой записи):**
   - Отклонить старые прошивки без `GPU_MODULE_ID` (`0x07D2 == 0` при `0x0456 BIT(7) == 1`), где `0x07F6` является посторонним счётчиком.
   - Проверить наличие исправной АКБ: `(EC[0x0490] & 0x06) == 0x06`.
   - Распознать семейство прошивки по переменным напряжения заряда (`0x0491 >> 6`, `0x030E..0x030F`, `0x0522..0x0523`).
   - Убедиться, что регистры `0x07F4..0x07F6` пусты (`minutes == 0` и `target == 0 | 100`) или уже содержат активное удержание (`minutes <= 10080` и `target == 100`).
2. **Порядок записи при постановке на удержание:** строго `0x07F6 = 100` → `0x07F4 = (minutes >> 8)` → `0x07F5 = (minutes & 0xFF)`.
3. **Порядок записи при снятии удержания:** строго `0x07F5 = 0` → `0x07F4 = 0`.
4. **Пробный обратный отсчёт при первом запуске:** сначала ставится пробный таймер на `2 минуты` (`probe_minutes = 2`) с опросом каждые `5 с` (до 18 проверок). Только после подтверждения декремента `2 -> 1` механизм признаётся рабочим и продлевается на `1 неделю` (`hold_minutes = 10080` мин) с обновлением каждый час (когда остаётся `< 10020` мин). Если декремент не зафиксирован — регистры восстанавливаются, а функция блокируется.
5. **Гистерезис и отключение БП:** проверка каждые `30 с`; удержание снимается при падении `SoC < (limit - 5 %)` или немедленно при отключении адаптера (`EC[0x0490] BIT(0) == 0`), чтобы ноутбук не застрял без зарядки во сне.

### 1.4 Приоритет питания USB Type-C (`0x07CC` / `0x0742`)

| Регистр | Доступ | Бит / Маска | Семантика | Источники |
|---|---|---|---|---|
| `0x0742` (`EC_CAPS_742` / `EC_ADDR_SUPPORT_5`) | R | `bit 5` (`0x20`) | В [open-uniwill-cc](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py) и [Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md): признак аппаратной поддержки приоритета зарядки Type-C (`0` = не поддерживается). *Примечание:* в [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) этот же бит назван `FAN_SUPPORT`, а наличие функции Type-C определяется по DMI-дескриптору (`UNIWILL_FEATURE_USB_C_POWER_PRIORITY`). | [Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md), [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x07CC` (`EC_ADDR_USB_C_POWER_PRIORITY` / `TYPEC_PRIO`) | R/W (volatile) | `bit 7` (`0x80`) | `0` = приоритет зарядки (`charging`), `1` = приоритет производительности (`performance`). Сбрасывается при смене адаптера и сне — требует восстановления по событию `0xAB` (`UNIWILL_OSD_DC_ADAPTER_CHANGED`) и на `resume`. | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py) |

### 1.5 Полная телеметрия батареи и сетевого адаптера (только чтение)

| Адреса | Разрядность / Порядок байт | Параметр и формула преобразования | Источники |
|---|---|---|---|
| `0x0400..0x0401` | 16-bit LE | `EC_ADDR_BAT_POWER_UNIT_1/2` (единицы мощности батареи) | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x0402..0x0403` | 16-bit LE | Паспортная (Design) ёмкость, мА·ч: `EC[0x402] \| (EC[0x403] << 8)` | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp), [Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md) |
| `0x0404..0x0405` | 16-bit LE | Ёмкость последнего полного заряда (Full Charge), мА·ч; здоровье АКБ = `round(100.0 * full / design)` % | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |
| `0x0408..0x0409` | 16-bit LE | Паспортное напряжение (Design Voltage), мВ: `EC[0x408] \| (EC[0x409] << 8)` | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md) |
| `0x0432..0x0433` | 8-bit × 2 | `EC_ADDR_BAT_STATUS_1/2`: `0x0432 BIT(0)` = `BAT_DISCHARGING` | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x0434..0x0435` | 16-bit LE | Ток батареи (Charge/Discharge Rate), мА: `EC[0x434] \| (EC[0x435] << 8)` | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |
| `0x0436..0x0437` | 16-bit LE | Остаточная ёмкость (Remaining Capacity), мА·ч | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |
| `0x0438..0x0439` | 16-bit LE | Текущее напряжение (Present Voltage), мВ | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |
| `0x0448` | 8-bit | Входное напряжение адаптера, В: `EC[0x448] / 10.0` | [ec_session.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec_session.cpp) |
| `0x0449` | 8-bit | Ток адаптера, А: `EC[0x449] / 10.0` | [ec_session.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec_session.cpp) |
| `0x0490` | 8-bit (флаги) | `BIT(0)` (`0x01`) — адаптер питания (AC) подключён; `BITS(2:1)` (`0x06`) — исправная батарея обнаружена (`(val & 6) == 6`) | [ec_session.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec_session.cpp), [controller.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/controller.cpp), [Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md) |
| `0x0491` | 8-bit | Код числа ячеек АКБ (`EC[0x491] >> 6`): `3 -> 4S`, `2 -> 3S`, иначе `2S` | [peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |
| `0x0494` | 8-bit | `EC_ADDR_BAT_ALERT`: ненулевое значение сигнализирует о неисправности заряда (`POWER_SUPPLY_HEALTH_UNSPEC_FAILURE`) | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md) |
| `0x049F` | 8-bit | `ADAPTER_CAPS`: `BIT(1)` — поддержка Turbo; `BITS(6:3)` — код мощности адаптера | [Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md), [regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py) |
| `0x04A2..0x04A3` | 16-bit LE | Температура АКБ в `0.1 K`: `((EC[0x4A2] \| (EC[0x4A3] << 8)) / 10.0) - 273.15` °C | [peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp), [Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md) |
| `0x04A6..0x04A7` | 16-bit LE | Счётчик циклов заряда (`EC_ADDR_BAT_CYCLE_COUNT_1/2`) | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |
| `0x04AB` | 8-bit | Уровень заряда АКБ (SoC), `0..100` % | [IDY_7Y.json](https://github.com/Liddo-kun/MechControl-RE/blob/main/Profiles/MECHREVO/IDY_7Y.json), [peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |
| `0x060C..0x060D` | 16-bit LE (АЦП) | Сырой канал АЦП №6 — ток блока питания (сырые отсчёты, не ватты): `(EC[0x60D] << 8) \| EC[0x60C]`, читать с перепроверкой старшего байта (`read_word`) | [ec_session.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec_session.cpp), [Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md) |
| `0x0700..0x0701` | 16-bit BE | Мгновенная входная мощность, Вт: `(EC[0x700] << 8) \| EC[0x701]`, обновляется EC каждые ~100 мс (читать с двойной проверкой старшего байта `0x700`) | [ec_session.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec_session.cpp), [architecture.md](https://github.com/Liddo-kun/MechControl-RE/blob/main/docs/architecture.md) |
| `0x030E..0x030F`, `0x0522..0x0523`, `0x039D`, `0x0314..0x0315` | Внутр. RAM EC | Запрошенное (`0x30E..0x30F`, BE) и целевое (`0x522..0x523`, LE) напряжение заряда (мВ); возраст АКБ в месяцах (`0x39D`); дата производства Smart Battery (`0x314..0x315`, BE: год `1980 + (d >> 9)`, месяц `(d >> 5) & 0xF`, день `d & 0x1F`) | [peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |

---

## 2. Аппаратные переключатели и Display MUX

### 2.1 Сводная таблица аппаратных переключателей EC

| Функция | Регистр и бит | Тип доступа и протокол | Платформенные особенности и источники |
|---|---|---|---|
| **Fn Lock** | **`0x074E BIT(4)`** (`EC_ADDR_BIOS_OEM`, `FN_LOCK_STATUS`) | R/W (volatile), RMW бита 4 (`1` = Fn Lock активен). Требует сохранения/восстановления при `suspend`/`resume`. | **Единственный реальный рабочий регистр** для всех платформ в [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) (включая `GMx*`, `PHx*`, `GKx*`, `LAP*`, `Machenike L16P`, `X4SP4NAL`, `xxxx55xx` = `X6AR55xY`) и в [open-uniwill-cc](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py) (`regs.py`, `events.py`). См. разъяснение про `0x07A4 BIT(3)` ниже. |
| **Win Lock (Super Key)** | Триггер: `0x0767 BIT(0)` (`TRIGGER_SUPER_KEY_LOCK`); Статус: `0x0768 BIT(0)` (`SUPER_KEY_LOCK_STATUS`); Флаг наличия: `0x0765 BIT(5)` | **Импульсный триггер:** прочитать `0x0768 BIT(0)` (`1` = заблокирована, `0` = разблокирована); если состояние не совпадает с целевым — записать `1` в `0x0767 BIT(0)` (EC сам сбрасывает бит триггера в `0`). Восстанавливать на `resume`. | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md) |
| **USB Sleep Charging (USB PowerShare)** | **`0x0767 BIT(4)`** (`EC_ADDR_TRIGGER`, `TRIGGER_USB_CHARGING`); Флаг наличия: `0x0766 BIT(1)` (`USB_CHARGING`) | R/W (volatile), RMW бита 4 (`1` = включено, `0` = выключено). Несмотря на расположение в регистре триггеров `0x0767`, этот бит хранит состояние (остальные биты-триггеры читаются как `0`). Восстанавливать на `resume`. | [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md), [regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py). **Регистр `0x0762` отсутствует во всех трёх эталонных источниках!** |
| **AC Auto Boot** | `0x0726 BIT(3)` (`EC_ADDR_OEM_9`, `AC_AUTO_BOOT_ENABLE`, маска `0x08`) | R/W, строго RMW (в этом же байте: `BIT(7)` — Custom power loop, `BITS(6:4)` — тепловые/энергетические защиты). `1` = автовключение при подаче питания от сети. | В EC нет бита-детектора — доступность определяется по списку плат (`UNIWILL_FEATURE_AC_AUTO_BOOT` в [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c); `Profiles/boards.json` в [architecture.md](https://github.com/Liddo-kun/MechControl-RE/blob/main/docs/architecture.md)). |
| **Touchpad LED / Disable** | `N133MRO62`: **`0x0767 BIT(1)`** (статус `0x0768.1`; `BIT(3)` — W1C SCI `0xA8`); legacy: `0x07A6 BIT(6)` | **Важно по `N133MRO62`:** в `0x07A6` бит `BIT(6)` — это служебный флаг ингибита (не тачпад!), а `BIT(0)` запускает SCI `0xB0` — на `X6AR55xY` безопасная маска `0x07A6` = `0x30` (`BIT(5:4)`). На legacy-платах (`LAPAC71H`, `LAPKC71E/F`) используется `0x07A6 BIT(6)`. | [ec_register_reference_n133mro62.md](./ec_register_reference_n133mro62.md), [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| **Local Dimming (mini-LED)** | WMI `AcpiTest_MULong.GetSetULong` (`ACPI\PNP0C14\1_1`); флаг EC `0x072B BIT(1)` | Двухшаговый вызов WMI с `Data = 0x0000_0500_0000_00XX`: шаг 1 (`0x02` вкл / `0x01` выкл, ответ `0xBB`/`0xAA`) меняет флаг EC `0x072B BIT(1)` и параметры NVIDIA; шаг 2 (`0x0E` вкл / `0x0D` выкл, ответ `0x0E`/`0x0D`) переключает физическую линию GPIO матрицы mini-LED. | [peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp), [Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md). Прямая запись `0x072B BIT(1)` **не переключает** подсветку матрицы. |

### 2.2 Разбор конфликта Fn Lock: `0x074E BIT(4)` против `0x07A4 BIT(3)`

Анализ исходников полностью проясняет источник путаницы:

1. В [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) действительно объявлены две константы: `EC_ADDR_BIOS_OEM` (`0x074E`, `FN_LOCK_STATUS = BIT(4)`) и `EC_ADDR_BIOS_BYTE` (`0x07A4`, `FN_LOCK_SWITCH = BIT(3)`).
2. Однако **`EC_ADDR_BIOS_BYTE` (`0x07A4`) и `FN_LOCK_SWITCH` (`BIT(3)`) ни разу не используются в коде `uniwill-acpi.c`** (нет ни в `uniwill_readable_reg`, ни в `uniwill_writeable_reg`, ни в `fn_lock_show`/`fn_lock_store`). Это справочный дефайн BIOS-байта конфигурации (`ApBiosByte`, где `BIT(7)` — наличие СЖО, а `BIT(3)` — флаг/настройка BIOS для переключателя Fn Lock).
3. Все без исключения операции чтения, записи и восстановления Fn Lock во всех поддерживаемых поколениях Uniwill — как в [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) (включая ветку `gmxixxx_xxxx45xx_xxxx55xx_xxxx57xx_descriptor`, покрывающую `X6AR55xY`), так и в [open-uniwill-cc](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md) — работают **исключительно через `0x074E BIT(4)`**.

### 2.3 Display MUX (`OemMagicVariable` EFI и ACPI `MXDS` / `MXDM`)

В `v1.2.0-rc.2` приоритетным механизмом переключения режима загрузки Display MUX на Uniwill/AMI (`MECHREVO YAOSHI Series-X6AR55xY`, `BIOS N.1.33MRO62`) является запись переменной UEFI **`OemMagicVariable`** (`crates/ucc-hardware/src/efi_mux.rs`, GUID `9f33f85c-13ca-4fd1-9c4a-96217722c593`, файл `/sys/firmware/efi/efivars/OemMagicVariable-9f33f85c-13ca-4fd1-9c4a-96217722c593`, 184 байта = 4B атрибутов `07 00 00 00` + 180B payload, целевой байт на смещении `0x62` payload / `0x66` файла) с fail-closed проверками (`O_NOFOLLOW`, `is_file()`, кросс-чек с `bootMode`), снятием/восстановлением `FS_IMMUTABLE_FL`, readback-проверкой и откатом при несовпадении.

Fallback-путь и чтение состояния выполняются через ACPI-методы на узле ЖК-панели (типовой путь `\_SB.PC00.RP09.PXSX.LCD0` либо поиск устройства с обоими методами `MXDS` и `MXDM`; в `dGPU-only` на AMI `N.1.33MRO62` — через корневую DSDT-область `TPNV`):

| ACPI-метод | Аргумент | Маска возврата | Значения и поведение |
|---|---|---|---|
| `MXDS(0)` | `0` (чтение) | `val & 0x0F` | Текущий активный владелец внутренней матрицы: `0` = Unknown, `1` = iGPU, `2` = dGPU. Вызов `MXDS` с ненулевым аргументом (живое переключение GPIO) в `uwcc-rs` запрещён для предотвращения гонок и чёрного экрана. |
| `MXDM(0)` | `0` (чтение) | `val & 0x07` | Текущий сохранённый в BIOS режим загрузки MUX (см. коды `1..4` ниже). |
| `MXDM(mode)` | `1..4` (запись) | `!= 0` (успех) | Сохраняет режим MUX в NVRAM BIOS через `SMI 0xB8` (применяется после перезагрузки): `1` = **iGPU Only** (Integrated; `DPMF == 1` пропускает `PMSF()`), `2` = **dGPU Only** (Discrete), `3` = **MSHybrid** (Optimus / Hybrid), `4` = **Dynamic** (NVIDIA DDS / Advanced Optimus; `DPMF == 4` обрабатывает живое переключение `IGPU 1↔2`). |

---

## 3. Полная таблица WMI/OSD-событий Uniwill и перехват кнопки режима (`0x0741 BIT(0)`)

### 3.1 Механизм перехвата физической кнопки режима через `0x0741 BIT(0)`

- Транспорт событий: WMI Event GUID **`ABBC0F72-8EA1-11D1-00A0-C90629100000`** (`AcpiTest_EventULong`, 32-битное целое; [uniwill-wmi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.c)).
- Регистр `0x0741` (`EC_ADDR_AP_OEM` / `AP_EXIST`), **`BIT(0)` (`ENABLE_MANUAL_CTRL`)** ([uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md)):
  - **`BIT(0) = 0` (автономный режим EC):** при нажатии физической кнопки смены профиля прошивка EC самостоятельно переключает профили питания/вентиляторов, а также сбрасывает пользовательские лимиты TDP (`0x0783..0x0785`).
  - **`BIT(0) = 1` (ручной режим хоста):** EC фиксирует присутствие управляющей службы (в `uniwill-acpi.c` устанавливается в `uniwill_ec_init` и снимается при выгрузке/выключении `uniwill_disable_manual_control`). Нажатие физической кнопки режима **перестаёт автономно циклить прошивку**, вместо этого EC генерирует WMI-событие **`0x00B0`** (`UNIWILL_OSD_PERFORMANCE_MODE_TOGGLE`), позволяя демону/ОС перехватывать и переназначать кнопку; аналогично в ручном режиме генерируется `0x00A4` (`UNIWILL_OSD_RFKILL`).

### 3.2 Полная таблица кодов WMI/OSD (`uniwill-wmi.h`, `uniwill-acpi.c`, `open-uniwill-cc`)

| Код (hex) | Символ (`uniwill-wmi.h` / `regs.py`) | Назначение события | Обработка в upstream [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) | Источник |
|---|---|---|---|---|
| `0x0001` | `UNIWILL_OSD_CAPSLOCK` | Caps Lock (дублирует KBC) | `KE_IGNORE` (`KEY_CAPSLOCK`) | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x0002` | `UNIWILL_OSD_NUMLOCK` | Num Lock (дублирует KBC) | `KE_IGNORE` (`KEY_NUMLOCK`) | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x0003` | `UNIWILL_OSD_SCROLLLOCK` | Scroll Lock | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x0004` | `UNIWILL_OSD_TOUCHPAD_ON` | Тачпад включён | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x0005` | `UNIWILL_OSD_TOUCHPAD_OFF` | Тачпад выключен | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x0006` | `UNIWILL_OSD_SILENT_MODE_ON` | Тихий режим вкл | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x0007` | `UNIWILL_OSD_SILENT_MODE_OFF` | Тихий режим выкл | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x0008` / `0x0009` | `UNIWILL_OSD_WLAN_ON` / `OFF` | Wi-Fi вкл / выкл | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x000A` / `0x000B` | `UNIWILL_OSD_WIMAX_ON` / `OFF` | WiMAX вкл / выкл | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x000C` / `0x000D` | `UNIWILL_OSD_BLUETOOTH_ON` / `OFF` | Bluetooth вкл / выкл | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x000E` / `0x000F` | `UNIWILL_OSD_RF_ON` / `OFF` | Радиомодуль вкл / выкл | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x0010` / `0x0011` | `UNIWILL_OSD_3G_ON` / `OFF` | 3G-модем вкл / выкл | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x0012` / `0x0013` | `UNIWILL_OSD_WEBCAM_ON` / `OFF` | Веб-камера вкл / выкл | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x0014` / `0x0015` | `UNIWILL_OSD_BRIGHTNESSUP` / `DOWN` | Яркость экрана +/- | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x001A` / `0x001B` | `UNIWILL_OSD_RADIOON` / `RADIOOFF` | Радио вкл / выкл | `KE_IGNORE` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x0031` / `0x0032` | `UNIWILL_OSD_POWERSAVE_ON` / `OFF` | Энергосбережение вкл / выкл | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x0034` / `0x0038` / `0x0042` | `UNIWILL_OSD_MENU` / `MENU_2` / `MENU_JP` | Клавиши меню | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x0035` | `UNIWILL_OSD_MUTE` | Отключение звука | `KE_IGNORE` (`KEY_MUTE`) | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x0036` / `0x0037` | `UNIWILL_OSD_VOLUMEDOWN` / `VOLUMEUP` | Громкость - / + | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x0039` / `0x003A` | `UNIWILL_OSD_LIGHTBAR_ON` / `OFF` | Световая полоса вкл / выкл | не в keymap (`EV_LIGHTBAR_ON/OFF` в `open-uniwill-cc`) | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py) |
| `0x003B..0x003F` | `UNIWILL_OSD_KB_LED_LEVEL0..4` | Уровень подсветки клавиатуры EC `0..4` | `uniwill_notify_kbd_led(data, 0..4)` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x0040` / `0x0041` | `UNIWILL_OSD_SUPER_KEY_DISABLE` / `ENABLE` | Блокировка / разблокировка Win-клавиши | `KE_IGNORE` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py) |
| `0x0090` / `0x0091` | `UNIWILL_OSD_CAMERA_ON` / `OFF` | Камера вкл / выкл | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x00A4` | `UNIWILL_OSD_RFKILL` | Режим полёта (в ручном режиме `0x741 BIT(0)`) | `KE_KEY` → `KEY_RFKILL` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x00A5` | `UNIWILL_OSD_SUPER_KEY_STATE_CHANGED` | Изменение состояния Win-клавиши | `KE_IGNORE` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x00A6` | `UNIWILL_OSD_LIGHTBAR_STATE_CHANGED` | Изменение состояния световой полосы | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x00A7` | `UNIWILL_OSD_FAN_BOOST_STATE_CHANGED` | Переключение Fan Boost | не в keymap (`EV_FAN_BOOST` в `open-uniwill-cc`) | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py) |
| `0x00A9` | `UNIWILL_OSD_LCD_SW` | Переключение дисплея | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x00AA` | `UNIWILL_OSD_FAN_OVERTEMP` | Перегрев / сброс Fan Boost (`EV_FAN_BOOST_OFF`) | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py) |
| `0x00AB` | `UNIWILL_OSD_DC_ADAPTER_CHANGED` | Подключение/отключение адаптера питания | Восстановление `0x07A6` (charge type) и `0x07CC` (Type-C priority) | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x00AC` | `UNIWILL_OSD_BAT_HP_OFF` | Выключение High Power батареи | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x00AD` | `UNIWILL_OSD_FAN_DOWN_TEMP` | Снижение температуры вентиляторов | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x00AE` | `UNIWILL_OSD_BATTERY_ALERT` | Предупреждение АКБ (`0x0494`) | `power_supply_changed()` для всех батарей | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x00AF` | `UNIWILL_OSD_TIMAP_HAIERLB_SW` | OEM-переключатель Haier | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x00B0` | `UNIWILL_OSD_PERFORMANCE_MODE_TOGGLE` | Нажатие кнопки смены профиля (при `0x741 BIT(0)=1`) | `KE_KEY` → `KEY_F14` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x00B1` | `UNIWILL_OSD_KBDILLUMDOWN` | Уменьшение яркости подсветки клавиатуры | `KE_KEY` → `KEY_KBDILLUMDOWN` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x00B2` | `UNIWILL_OSD_KBDILLUMUP` | Увеличение яркости подсветки клавиатуры | `KE_KEY` → `KEY_KBDILLUMUP` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x00B3` | `UNIWILL_OSD_BACKLIGHT_LEVEL_CHANGE` | EC изменил уровень подсветки клавиатуры | `KE_IGNORE` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py) |
| `0x00B4` | `UNIWILL_OSD_BACKLIGHT_POWER_CHANGE` | EC изменил питание подсветки клавиатуры | не в keymap (`EV_SINGLE_KB_POWER` в `open-uniwill-cc`) | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py) |
| `0x00B7` | `UNIWILL_OSD_MIC_MUTE` | Отключение микрофона | `KE_KEY` → `KEY_MICMUTE` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x00B8` | `UNIWILL_OSD_FN_LOCK` | Переключение Fn Lock | `sysfs_notify(..., "fn_lock")` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x00B9` | `UNIWILL_OSD_KBDILLUMTOGGLE` | Переключение подсветки клавиатуры | `KE_KEY` → `KEY_KBDILLUMTOGGLE` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x00BA` / `0x00BB` | `EV_LAUNCH_APP` / `EV_SAFETY` | Запуск OEM-приложения / аварийная защита вентиляторов | только `open-uniwill-cc` | [regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py) |
| `0x00BE` | `UNIWILL_OSD_BAT_CHARGE_FULL_24_H` | АКБ заряжена 100 % > 24 ч (`0x7C6 BIT(3)`) | `KE_IGNORE` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x00BF` | `UNIWILL_OSD_BAT_ERM_UPDATE` | Обновление статуса ERM АКБ (`0x7C6 BIT(4)`) | `KE_IGNORE` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x00C0` | `UNIWILL_OSD_BENCHMARK_MODE_TOGGLE` | Переключение режима Benchmark | `KE_IGNORE` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x00C2` / `0x00CB` | `EV_HWOC` / `EV_PROTECT` | Смена уровня мощности СЖО (`0x7C7 bits 4:2`) / защита | только `open-uniwill-cc` | [regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py) |
| `0x00CC` | `UNIWILL_OSD_SCREEN_STATE_CHANGED` | Изменение состояния экрана при сне/пробуждении | `KE_IGNORE` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x00CD` / `0x00CE` | `EV_LC_FAN_BOOST` / `EV_LC_PUMP_BOOST` | Fn-горячие клавиши boost вентилятора / помпы СЖО | только `open-uniwill-cc` | [regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py) |
| `0x00CF` | `UNIWILL_OSD_WEBCAM_TOGGLE` | Переключение веб-камеры | `KE_IGNORE` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |
| `0x00D0` | `UNIWILL_OSD_ROTATE_SCREEN` | Поворот экрана на 180° (клавиша «Sc» рядом с F12) | `KE_KEY` → `KEY_ROTATE_DISPLAY` | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h), [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x00F0` | `UNIWILL_OSD_KBD_BACKLIGHT_CHANGED` | Подсветка клавиатуры изменена | не в keymap | [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) |

---

## 4. Статус аудита и оставшиеся расхождения в локальном репозитории `UCC-rust-migration`

### 4.1 `crates/ucc-hardware/src/uwcc/mod.rs`

| # | Статус | Строки | Актуальное состояние |
|---|---|---|---|
| 1 | **Исправлено** | `L251–252`, `L1693–1705` | `FN_LOCK` переведён на `0x074E BIT(4)` (RMW, с ядерной маской `0x10` в `validation.rs:141`). `HIL PASS v1.2.0-rc.2`: подтверждены roundtrip Fn Lock и отключение/включение USB веб-камеры на `MECHREVO YAOSHI Series-X6AR55xY` (`0x1A`). |
| 2 | **Исправлено** *(с оговоркой)* | `L258–259`, `L1725–1747` | `USB_SLEEP_CHARGING` переведён на `0x0767 BIT(4)` (RMW). **Остаётся:** нет проверки флага наличия `0x0766 BIT(1)`. |
| 3 | **Исправлено** | `L262–265`, `L1749–1802` | Реализованы `0x07D0` (`CHARGE_LIMIT_DOWN`), санитизация `0 -> 100` и запись `end & 0x7F` без возврата `BIT(7)` (`CHARGE_CTRL_REACHED`), дополнительно принудительно очищаемого в ядре (`validation.rs:157`). |
| 4 | **Остаётся (P1)** | `L570`, `L1562–1572` | `UwccBackend` всё ещё одновременно выставляет `charging_thresholds = has_ec` и возвращает профили `0x07A6` в `charging_profiles_available()` — `ChassisProfile::uses_charge_modes` (`detection.rs:511`) не подключён к `UwccBackend`. |
| 5 | **Исправлено** | `L275–279`, `L1574–1614` | `BATTERY_CHARGE_MODE_MASK` исправлена на `0x30` (`0x00`/`0x10`/`0x20`), сохраняя `BIT(3)` и `BIT(6)`. |
| 6 | **Исправлено** | `L226`, `L241–243`, `L685–759`, `L1467–1483` | `TCC_OFFSET_C` перенесён на `0x0786` (чтение `0x0463`); `DB_TPP_TARGET = 0x0745` (`0xFF`/`0x00`) и `DYNAMIC_BOOST_WATTS = 0x0746` разделены. |
| 7 | **Остаётся (P2)** | Весь файл | По-прежнему отсутствуют AC Auto Boot (`0x0726 BIT(3)`), Type-C priority (`0x07CC BIT(7)`), Storage Drain / Charge Hold (`0x07F4..0x07F6`) и EC-телеметрия АКБ/БП (`0x0402..0x04AB`, `0x0448/0x0449`, `0x0490`, `0x060C/0x060D`, `0x0700/0x0701`). |

### 4.2 `crates/ucc-hardware/src/uwcc/wmi_events.rs`

Коды в `wmi_code` (`L27–73`) синхронизированы с [uniwill-wmi.h](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h) и живыми замерами `0x1A`:

| Константа в `wmi_events.rs` | Актуальный код | Статус и примечание |
|---|---|---|
| `TOUCHPAD_TOGGLE_ON` / `TOUCHPAD_TOGGLE_OFF` (`TOUCHPAD_TOGGLE`) | `0x0004` / `0x0005` | **Исправлено** (соответствует `uniwill-wmi.h`). |
| `WIN_LOCK_DISABLE` / `WIN_LOCK_ENABLE` / `WIN_LOCK_TOGGLE` | `0x0040` / `0x0041` / `0x00A5` | **Исправлено** (`0x0040`/`0x0041` игнорируются как парный статус, `0x00A5` эмитит `KEY_PROG3` однократно). |
| `FN_F4_HOTKEY` | `0x00A4` | **Добавлено** (живой замер `0x1A` `Fn+F4` → `KEY_F15`; в upstream `uniwill-wmi.h` — `UNIWILL_OSD_RFKILL` → `KEY_RFKILL`). |
| `FAN_BOOST_TOGGLE` | `0x00A7` | **Исправлено** (`UNIWILL_OSD_FAN_BOOST_STATE_CHANGED`). |
| `PERF_MODE_CYCLE` | `0x00B0` | **Совпадает** *(маппится на `KEY_PROG1`, в `uniwill-acpi.c` — `KEY_F14`)*. |
| `KBD_BRIGHTNESS_DOWN` / `KBD_BRIGHTNESS_UP` | `0x00B1` / `0x00B2` | **Исправлено**. |
| `FN_LOCK_TOGGLE` | `0x00B8` | **Совпадает**. |
| `WEBCAM_TOGGLE` / `WEBCAM_OFF` | `0x00CF` / `0x00D0` | **Исправлено** для `0x00CF` (`UNIWILL_OSD_WEBCAM_TOGGLE`); `0x00D0` на `0x1A` живым замером отдаёт противоположное состояние камеры (`KEY_CAMERA`), что расходится с upstream `UNIWILL_OSD_ROTATE_SCREEN` (`KEY_ROTATE_DISPLAY`). |

**Остаётся (P2):** системные коды `0x00AB` (`DC_ADAPTER_CHANGED`), `0x00AE` (`BATTERY_ALERT`), `0x00BB` (`EV_SAFETY`) и `0x00C2` (`EV_HWOC`) объявлены в `wmi_code`, но возвращают `UwccHotkeyEvent::Unknown` без обработчика восстановления `0x07A6`/`0x07CC`/`0x07B9` и синхронизации `PWUP`. Отсутствуют константы для `0x0039`/`0x003A`, `0x003B..0x003F`, `0x00AA`, `0x00B7`, `0x00B9`, `0x00C0`, `0x00CD`/`0x00CE`.

### 4.3 `kernel/uwcc-rs/src/validation.rs`

| # | Статус | Строки | Актуальное состояние |
|---|---|---|---|
| 1 | **Исправлено** | `validation_gen.rs`, `validation.rs:715,945` | `0x074E` добавлен с ядерной RMW-маской `0x10`; `0x07A4` удалён из allowlist. |
| 2 | **Исправлено** | `validation.rs:715,1085` | `0x0762` удалён из allowlist; используется `0x0767 BIT(4)`. |
| 3 | **Удалено/неактивно на N133MRO62** | `validation.rs:727-732,938,1077` | `0x07D0` (`CHARGE_LIMIT_DOWN`) переведён в список запрещённых/неактивных на `N133MRO62` (0 ссылок в прошивке). |
| 4 | **Остаётся** *(до внедрения Charge Hold)* | `L105–112` | `0x07F4..=0x07F6` пока не добавлены (добавлять вместе с реализацией Charge Hold). |
| 5 | **Исправлено** | `L91`, `L310` | Диапазон расширен до `0x0743..=0x0746`. |
| 6 | **Остаётся** *(до внедрения Charge Hold)* | `L34` | `EC_READ_ADDR_MIN = 0x0400` пока не снижен до `0x0300` (требуется только для детектирования прошивки Charge Hold `0x030E..0x039D`). |
| 7 | **Исправлено** | `L13`, `L226` | `UWCC_PWUP_MAX_LEVEL` повышен до `7`. |
