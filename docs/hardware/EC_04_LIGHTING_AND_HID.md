# Clean-room технический анализ: EC-регистры освещения Uniwill, персистентность логотипа крышки, управление световой полосой и HID-протоколы ITE

Настоящий отчёт представляет собой clean-room спецификацию аппаратных регистров встроенного контроллера (EC) платформ Uniwill/Tongfang, протоколов USB HID контроллеров ITE и аудит текущей реализации в репозитории `UCC` (`crates/ucc-hardware/src/uwcc/mod.rs`, `crates/ucc-lighting/src/` и `kernel/uwcc-rs/`, ветка `hardening/v1.0-ga`, коммит `d21f5fa`). Все сведения извлечены на уровне адресов регистров, битовых масок, кодировок и последовательностей пакетов без копирования исходного кода.

**Опорные источники:**
- [Linux uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) — официальный драйвер ядра Linux (`drivers/platform/x86/uniwill/uniwill-acpi.c`).
- [open-uniwill-cc Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md) — справочник регистров EC (`docs/EC/Registers.ru.md`), а также модули [regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py), [hw.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/hw.py), [ite.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/lighting/ite.py) и [keyboard.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/lighting/keyboard.py).
- [MechControl-RE IDY_7Y.json](https://github.com/Liddo-kun/MechControl-RE/blob/main/Profiles/MECHREVO/IDY_7Y.json), [peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp), [ec.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec.cpp), [ec.h](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec.h), [architecture.md](https://github.com/Liddo-kun/MechControl-RE/blob/main/docs/architecture.md) — спецификация профиля `IDY_7Y` (плата `X6AR55xY`, проект `0x1A`).

---

## 1. EC-регистры световой полосы (Lightbar)

Световая полоса на ноутбуках Uniwill реализуется в двух аппаратных вариантах: **напрямую через EC** (ШИМ-каналы RGB в памяти EC, типично для платформ без отдельного USB HID-контроллера полосы) или **через отдельный USB HID-контроллер ITE** (`048D:7000` / `048D:7001`), причём в ряде конфигураций EC-регистры продолжают отвечать за флаги возможностей, питание/статус и WMI-события.

### 1.1 Карта EC-регистров световой полосы

| Адрес EC | Имя / роль | Доступ | Битовая структура и кодировка | Источники |
|---|---|---|---|---|
| `0x0748` | `EC_ADDR_LIGHTBAR_AC_CTRL` *(legacy AC)* | R/W *(0 обращений в `N133MRO62`)* | `BIT(0)` `LIGHTBAR_APP_EXISTS`, `BIT(2)` `LIGHTBAR_S0_OFF`, `BIT(3)` `LIGHTBAR_S3_OFF`, `BIT(6)` `LIGHTBAR_MODERN_STANDBY_ON`, `BIT(7)` `LIGHTBAR_WELCOME`. **На `X6AR55xY` (`N133MRO62`) не используется:** 3 аналоговых PWM-канала `LB_RED/GREEN/BLUE_PWM` (`U27` N5/N6/M7) управляются через `0x0769..0x076B` + `0x078C` + `0x07AB` + `0x07C5` + `0x076F`. | [ec_register_reference_n133mro62.md](./ec_register_reference_n133mro62.md), [Linux uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x0749..=0x074B` | `EC_ADDR_LIGHTBAR_AC_RED / GREEN / BLUE` | R/W | Каналы R / G / B для режима AC (скважность ШИМ). Верхний предел зависит от шасси: `0..=36` (ранние/базовые модели) или `0..=200` (новые EC-полосы) | [Linux uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [MechControl-RE ec.h](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec.h) |
| `0x07E2` | `EC_ADDR_LIGHTBAR_BAT_CTRL` *(legacy Battery)* | R/W *(0 обращений в `N133MRO62`)* | Те же биты, что в `0x0748` (без S3/s2idle). **На `X6AR55xY` (`N133MRO62`) `0x07E2..0x07E5` неактивны.** Для v1.1 на `N133MRO62` также подтверждены аппаратные анимации EC: Rainbow (`0x0767.7`), 7-цветное дыхание (`0x07C5[2:0] = 1..7`), 25-шаговый fade (`0x076F = 0x01..0x03 / 0x0B..0x0D`) и ручной override `PWR_LED_PWM5` (`0x07F8 = 0x80 \| 0..100`, только `ECVER >= 0x86`). | [ec_register_reference_n133mro62.md](./ec_register_reference_n133mro62.md), [Linux uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x07E3..=0x07E5` | `EC_ADDR_LIGHTBAR_BAT_RED / GREEN / BLUE` | R/W | Каналы R / G / B для режима работы от батареи (синхронизируются с `0x0749..=0x074B` драйвером ядра) | [Linux uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x0765` | `EC_ADDR_SUPPORT_1` | RO | `BIT(6)` (`0x40`): `LIGHTBAR` — аппаратный флаг наличия световой полосы (в драйвере Linux помечен как ненадёжный на части моделей; в MechControl-RE используется как признак EC-полосы при отсутствии HID) | [Linux uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [MechControl-RE peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |
| `0x0767` | `EC_ADDR_TRIGGER` | R/W (триггер, не верифицируется чтением) | `BIT(0)` (`0x01`): `TRIGGER_SUPER_KEY_LOCK`; `BIT(1)` (`0x02`): на `X6AR55xY` (`N133MRO62`) — **Touchpad toggle** (статус в `0x0768 BIT(1)`, НЕ Lightbar; в legacy `uniwill-acpi.c` — `TRIGGER_LIGHTBAR`); `BIT(2)` (`0x04`): `TRIGGER_FAN_BOOST`; `BIT(3)` (`0x08`): на `X6AR55xY` (`N133MRO62`) — **W1C-триггер + SCI `0xA8`** (НЕ Silent Mode; в legacy `uniwill-acpi.c` — `TRIGGER_SILENT_MODE`); `BIT(4)` (`0x10`): `TRIGGER_USB_CHARGING` (stateful); `BIT(5)` (`0x20`): `RGB_APPLY_COLOR` (применить RGB из `0x0769..=0x076B`, EC очищает бит); `BIT(6)` (`0x40`): `RGB_LOGO_EFFECT`; `BIT(7)` (`0x80`): `RGB_RAINBOW_EFFECT` | [ec_register_reference_n133mro62.md](./ec_register_reference_n133mro62.md), [Linux uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [open-uniwill-cc Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md), [open-uniwill-cc regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py) |
| `0x0768` | `EC_ADDR_SWITCH_STATUS` | RO | `BIT(0)` (`0x01`): `SUPER_KEY_LOCK_STATUS`; `BIT(1)` (`0x02`): `LIGHTBAR_STATUS` (1 = световая полоса включена); `BIT(2)` (`0x04`): `FAN_BOOST_STATUS`; `BIT(3)`: `MACRO_KEY_STATUS`; `BIT(4)`: `MY_BAT_POWER_BAT_STATUS` | [Linux uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [open-uniwill-cc Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md) |
| `0x078E` | `EC_ADDR_FAN_CTRL` / `EC_CAPS_78E` | RO | `BIT(1)`: `FAN3P5`; `BIT(3)`: `CHARGING_PROFILE`; `BIT(4)` (`0x10`): наличие RGB-световой полосы (`rgb_lightbar`); `BIT(6)` (`0x40`): RamFan 1.5 (`UNIVERSAL_FAN_CTRL`); `BIT(7)` (`0x80`): идентификатор производителя светодиодов | [open-uniwill-cc Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md), [open-uniwill-cc regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py), [open-uniwill-cc hw.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/hw.py), [Linux uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |

### 1.2 Протокольные последовательности и особенности EC-полосы

- **Инициализация и переключение в S0 (`0x0748` / `0x07E2`)**: официальный драйвер ядра устанавливает `LIGHTBAR_APP_EXISTS` (`BIT(0)`) в `0x0748`, согласует `LIGHTBAR_S3_OFF` (`BIT(3)`) и `LIGHTBAR_MODERN_STANDBY_ON` (`BIT(6)`), а затем копирует маску в `0x07E2` с принудительно выставленным `LIGHTBAR_S3_OFF` и сброшенным `LIGHTBAR_MODERN_STANDBY_ON` ([Linux uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c)). Для включения статического цвета сбрасывается `LIGHTBAR_S0_OFF` (`BIT(2)`), для выключения — устанавливается `BIT(2)`.
- **Управление статическим цветом без радуги**: при записи цвета в `0x0749..=0x074B` (формула для шкалы `0..=200`: `round(channel * brightness / 100.0 * 200 / 255)`) в `0x0748` по маске `0x8C` (`BIT(7) | BIT(3) | BIT(2)`) записывается `0x08` (вкл, без радуги, тёмная в S3) или `0x0C` (выкл, тёмная в S3) ([MechControl-RE peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp)).
- **Сброс при перезагрузке/инициализации EC**: EC не сохраняет состояние EC-управляемой полосы после выключения питания, а повторная инициализация EC запускает радужную анимацию (`BIT(7)`), поэтому состояние должно восстанавливаться при старте службы и после переинициализации EC ([MechControl-RE architecture.md](https://github.com/Liddo-kun/MechControl-RE/blob/main/docs/architecture.md)).
- **WMI-события**: в `open-uniwill-cc` зафиксированы события `EV_LIGHTBAR_ON = 0x39` и `EV_LIGHTBAR_OFF = 0x3A` ([open-uniwill-cc regs.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/regs.py)).
- **Межрегистровая задержка EC**: драйвер Linux выдерживает задержку `6 мс` (`UNIWILL_EC_DELAY_US = 6000`) после операций чтения/записи EC для совместимости с OEM-прошивками ([Linux uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c)).

---

## 2. Персистентность логотипа крышки в EC и координация с HID

На платформе `X6AR55xY` (проект `0x1A` / `IDY_7Y`) подсветка логотипа крышки имеет **двойную архитектуру**: фактическое свечение в реальном времени управляется командами USB HID (Zone 3 контроллера `048D:7001`), тогда как регистры EC сохраняют выбранные параметры (персистентность и синхронизация состояния с прошивкой) ([open-uniwill-cc Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md), [MechControl-RE peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp)).

### 2.1 Карта EC-регистров логотипа крышки

| Адрес EC | Имя в `IDY_7Y.json` | Битовая структура / диапазон | Расхождения и особенности | Источники |
|---|---|---|---|---|
| `0x0769` | `logoR` | Канал R логотипа | `0..=50` по `IDY_7Y.json` (`defaultLogo.b = 50`) и `Registers.ru.md` (`round(HID * 50 / 255)`); **но `0..=60`** в `peripherals.cpp` (`round(c * 60.0 / 255)`) | [MechControl-RE IDY_7Y.json](https://github.com/Liddo-kun/MechControl-RE/blob/main/Profiles/MECHREVO/IDY_7Y.json), [open-uniwill-cc Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md), [MechControl-RE peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |
| `0x076A` | `logoG` | Канал G логотипа | Аналогично `0x0769` (`0..=50` vs `0..=60`). Адреса `0x0769..=0x076B` разделяются с EC-управляемой однозонной RGB-клавиатурой | [MechControl-RE IDY_7Y.json](https://github.com/Liddo-kun/MechControl-RE/blob/main/Profiles/MECHREVO/IDY_7Y.json), [Linux uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) |
| `0x076B` | `logoB` | Канал B логотипа | Аналогично `0x0769` (`0..=50` vs `0..=60`) | [MechControl-RE IDY_7Y.json](https://github.com/Liddo-kun/MechControl-RE/blob/main/Profiles/MECHREVO/IDY_7Y.json), [MechControl-RE peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |
| `0x07AB` | `logoOnOff` | `BIT(0)` (`0x01`): признак наличия логотипа (всегда `1`). Старшие биты — ступень яркости; `BIT(7)` (`0x80`) — в `IDY_7Y.json` помечен как `logoOnOff` | В `Registers.ru.md` §10.4: `0x01` (выкл), `0x21` (низкая), `0x41` (средняя), `0x81` (высокая). В `peripherals.cpp`: 5 уровней `{0x01, 0x21, 0x41, 0x61, 0x81}` (0 / 25 / 50 / 75 / 100%, индекс `(b - 1) / 25 + 1`). При чтении: `0x80 -> 100%`, `0x40 -> 75%`, `0x20 -> 50%`, `!= 0x01 -> 25%`, `0x01 -> 0%` | [open-uniwill-cc Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md), [MechControl-RE IDY_7Y.json](https://github.com/Liddo-kun/MechControl-RE/blob/main/Profiles/MECHREVO/IDY_7Y.json), [MechControl-RE peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |
| `0x078C` | `logoCommit` / `EC_ADDR_KBD_STATUS` | `BIT(4)` (`0x10`) — самосбрасывающийся коммит; `BIT(7:5)` — уровень/режим; `BIT(1)` / `BIT(0)` — флаги состояния. | **Исправлено в `hardening/v1.0-agent1` (`9f714f1`):** слепая запись `0x10` затирала `BIT(7:5)` и `BIT(1:0)` — в `uwcc-rs` и `UwccBackend` введена RMW-маска `0x078C => 0x10` (в v1.1 расширение до `0xF2` для полного EC Lightbar). | [ec_register_reference_n133mro62.md](./ec_register_reference_n133mro62.md) |
| `0x0767` | `logoTrigger` | В `peripherals.cpp` сбрасывается в `0x00` при полном включении логотипа (`!color_only`) | Общий регистр `EC_ADDR_TRIGGER`; полная запись `0x00` безопасна лишь потому, что триггеры однократные, но требует осторожности при конкурентных операциях | [MechControl-RE IDY_7Y.json](https://github.com/Liddo-kun/MechControl-RE/blob/main/Profiles/MECHREVO/IDY_7Y.json), [MechControl-RE peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |
| `0x07C5` | `EC_ADDR_UNIVERSAL_FAN_CTRL` | `BIT(5)` (`0x20`): флаг логотипа по `Registers.ru.md` §10.4; `BIT(7)`: раздельные кривые CPU/GPU | **Важное пересечение**: по `MechControl-RE/docs/architecture.md`, биты `6:5` регистра `0x07C5` на ряде плат управляют NVIDIA Whisper Mode (при инициализации сбрасываются) | [open-uniwill-cc Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md), [MechControl-RE architecture.md](https://github.com/Liddo-kun/MechControl-RE/blob/main/docs/architecture.md) |

### 2.2 Координация с USB HID (Zone 3 на `048D:7001` и `logo` на `048D:7000`)

Все HID Feature Reports контроллеров ITE имеют длину **9 байт** на шине (байт `0` = Report ID `0x00`, байты `1..=8` = полезная нагрузка).

**Последовательность для Zone 3 (`048D:7001`, Usage `0x0002`, контроллер световой полосы):**
1. **Включение / обновление цвета** ([MechControl-RE peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp)):
   - Питание зоны 3 (пропускается при `color_only`): `[0x00, 0x1A, 0x03, 0x01, 0x04, 0x00, 0x00, 0x00, 0x01]`
   - Запись цвета (зона 3, слот палитры 1): `[0x00, 0x14, 0x03, 0x01, R, G, B, 0x00, 0x00]`
   - Применение статического эффекта (`ctrl = 0x23`, эффект `0x01`, `speed = 0x01`, яркость `0..=100`, цвет `0x01`): `[0x00, 0x08, 0x23, 0x01, 0x01, brightness_0_100, 0x01, 0x00, 0x00]`
   - Затем запись персистентности в EC: `0x0767 = 0x00` (если `!color_only`), `0x0769..=0x076B`, `0x07AB`, `0x078C = 0x10`.
   - *Примечание*: запись во flash HID (`save = 1`) для Zone 3 запрещена — логотип сохраняется строго через EC ([MechControl-RE peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp)).
2. **Выключение Zone 3** ([MechControl-RE peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp)):
   - `[0x00, 0x12, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00]`
   - `[0x00, 0x08, 0x05, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]` (**критический побочный эффект**: глобальный `stop_fx`/`reset` гасит также переднюю полосу Zone 2 до повторного включения её эффекта/яркости!)
   - `[0x00, 0x08, 0x01, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00]`
   - `[0x00, 0x1A, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01]`
   - Затем в EC: `0x07AB = 0x01`, `0x078C = 0x10`.

**Альтернативный контроллер `048D:7000` (`HIDLightbar4`):**
- Опрос доступных зон выполняется Feature Report `[0x00, 0xA2, ...]` -> `GetFeature`, где байт `answer[2]` кодирует состав зон: `0 -> (hinge)`, `1 -> (hinge, logo)`, `4 -> (hinge, base, logo)`, `5 -> (hinge)`, `6 -> (hinge, base)` ([open-uniwill-cc ite.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/lighting/ite.py)).
- Для зоны `logo` используются `flag = 3` в `0x14` (`[0x00, 0x14, 0x03, palette_idx, R, G, B, 0, 0]`) и `ctrl = 0x23` в `0x08` (`[0x00, 0x08, 0x23, effect, speed, light_0_50, color_arg, dir, 0]`); выключение: `0x08 0x05`, затем `[0x00, 0x08, 0x01, 0x03, ...]` ([open-uniwill-cc ite.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/lighting/ite.py)).

---

## 3. EC-регистры клавиатуры и USB HID-устройства ITE

### 3.1 Реестр USB HID-устройств ITE (`VID = 0x048D`)

| VID:PID | Класс устройства | Usage Page / интерфейс | Протокол и ключевые параметры | Источники |
|---|---|---|---|---|
| `048D:600B` | Per-key RGB-клавиатура (ITE 8291r3, шасси `0x1A` X6AR55xY) | **Только `0xFF03`** (коллекция `0xFF89` на `MI_00` НЕ управляет светодиодами!) | 9-байтные Feature Reports (`0x08`, `0x09`, `0x12`, `0x14`, `0x16`, `0x80`); 65-байтные Output Reports: либо 6 строк × 21 столбец (`0x16 0x00 row` + `[0x00, 0x00, B[21], G[21], R[21]]`), либо 8 пакетов через `0x12`. Яркость `0..=50` (`0x32`). | [open-uniwill-cc ite.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/lighting/ite.py) |
| `048D:CE00` | 4-зонная RGB-клавиатура (`0xFF12`) **или** Per-key ITE 8291 rev `0.03` (`VersionNumber == 3`, `OutputLen == 65`) | `0xFF12` (4-зонная, напр. Tsunami `0x73C = 0x07`, FW `11.5`) или `0xFF03` / `Usage == 1` (per-key) | 4-зонная: цвета в слоты палитры `1..=4` командой `0x14`, применение `0x08 0x02 0x01 0x00 <light> 0x08 0x00 0x00`; перед сменой эффекта обязательна остановка `0x08 0x05` + `0x08 0x01` + пауза 30 мс. Per-key rev `0.03`: протокол строк `0x16` + 65-байтный Output Report и `0x08 0x02 0x33 0x00 <0..50> 0 0 <save>`. | [open-uniwill-cc ite.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/lighting/ite.py), [MechControl-RE peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |
| `048D:7000` | Многозонная световая полоса (`HIDLightbar4`: hinge / base / logo) | `0xFF03` | Опрос зон `0xA2`; яркость `0..=50` (`[0, 8, 0x16, 0x24, 0x32]`); `0x14` принимает `flag = 1|2|3` (зона) и `index = 1..7` (палитра); `0x08` принимает `ctrl = 0x21|0x22|0x23`. Для `base` (`0x22`) в статическом режиме требуется повторная отправка `0x08` через 500 мс. Сохраняет состояние после сна. | [open-uniwill-cc ite.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/lighting/ite.py) |
| `048D:7001` | Световая полоса 2025 (`0x1A` X6AR55xY / XMG NEO 16 E25 / Stellaris Gen7) + Zone 3 логотип | `0xFF03` (`Usage == 2`) | На FW `31.05`: `0x80` возвращает `31 05`, `0xA2` возвращает `01` (см. `§3.3.1`); яркость `0..=100` (`0x64`); обязательный `power_on`: `0x1A 0x02 0x01 0x04 0 0 0 0x01` (при старте и после сна!); цвет: `0x14 0x00 0x01 R G B` (`ite.py`) или `0x14 0x02 0x01 R G B` (`peripherals.cpp`, 7-слотовая палитра `1..=7`); эффект: `0x08 0x22 0x01 0x01 <0..100> 0x01 0 0`; выключение: `0x12 0x00 0x03`, `0x08 0x05`, `0x08 0x01 0x02`, `0x1A 0x02 0x00 ... 0x01`. | [open-uniwill-cc ite.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/lighting/ite.py), [MechControl-RE peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp) |
| Прочие ITE PID | Клавиатуры: `6000..6004, 6006, 6007, 600A`; полосы: `6005, 6008, 6010` | Клавиатуры: приоритет `0xFF03 > 0xFF12 > 0xFF02`; полосы: `0xFF03` | Единое семейство Feature Reports `0x08`/`0x09`/`0x12`/`0x14`/`0x16`/`0x80`/`0x88`/`0xA2`; калибровка цветов по `0x0742`/`0x073D`/`0xA2` (см. `calibration.rs` и [`yaoshi-16-ultra/docs/05-hid-keyboard-048d-600b.md`](./yaoshi-16-ultra/docs/05-hid-keyboard-048d-600b.md)). | [open-uniwill-cc ite.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/lighting/ite.py) |

### 3.2 EC-регистры клавиатуры и официальный драйвер `uniwill-acpi.c`

| Адрес EC | Имя / назначение | Доступ | Битовая структура и поведение | Источники |
|---|---|---|---|---|
| `0x073C` | `KB_ID` (подтип клавиатуры ITE) | RO | Используется совместно с `usage_page` и старшим байтом версии FW (`0x80`) для выбора таблицы раскладки и цветокоррекции (`FF02 -> type 4`; `FF12 -> type 2/3 (4-zone)`; `FF03` + `FW 0x14/0x13/0x16/0x12/0x20` + код `0x073C` -> per-key типы `5..0x12`). `0x073D` (`LED_VENDOR_2`) и `0x0742` (биты `2,3,6,7`) задают производителя диодов. | [open-uniwill-cc ite.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/lighting/ite.py), [open-uniwill-cc keyboard.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/lighting/keyboard.py), [open-uniwill-cc Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md) |
| `0x0741` | `EC_ADDR_AP_OEM` / `AP_EXIST` | R/W | `BIT(0)` (`0x01`): `ENABLE_MANUAL_CTRL` / приложение запущено; **`BIT(3)` (`0x08`): `ITE_KBD_EFFECT_REACTIVE`** — EC пересылает нажатия клавиш в ITE-контроллер для аппаратных реактивных эффектов (в `open-uniwill-cc`: `Reactive 0x04`, `Ripple 0x06`, `Aurora 0x0E`, `Spark 0x11` при `dir=1`; живая верификация на `X6AR55xY` / `048D:600B` подтвердила реактивные эффекты на кодах `0x07`, `0x08`, `0x0F`, `0x12` при `0x0741 BIT(3) = 1`, см. `§3.3.2`). | [Linux uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [open-uniwill-cc Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md), [open-uniwill-cc ite.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/lighting/ite.py) |
| `0x0766` | `EC_ADDR_SUPPORT_2` | RO | **`BIT(2)` (`0x04`): `RGB_KEYBOARD`** — однозонная RGB-клавиатура под управлением EC (без USB-контроллера ITE, напр. MECHREVO Aurora X); **`BIT(5)` (`0x20`): `CHINA_MODE`** — разрешает хосту управлять цветом (без него EC может сбрасывать/гасить подсветку; драйвер Linux при `BIT(5)=0` взводит `0x0782 BIT(6)` `ENABLE_CHINA_MODE`). | [Linux uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [MechControl-RE ec.h](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/ec.h), [open-uniwill-cc keyboard.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/lighting/keyboard.py) |
| `0x078C` | `EC_ADDR_KBD_STATUS` | R/W | `BIT(0)` (`0x01`): `KBD_WHITE_ONLY` (ненадёжен на части моделей); `BIT(1)` (`0x02`): `KBD_POWER_OFF` (1 = выкл); `BIT(3:2)`: `KBD_TURBO_LEVEL_MASK`; `BIT(4)` (`0x10`): `KBD_APPLY` (обязателен при каждой записи); `BIT(7:5)` (`0xE0`): `KBD_BRIGHTNESS_MASK` (`0..=4`; значения `5..=7` сбрасывают подсветку в `0`). | [Linux uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [open-uniwill-cc Registers.ru.md](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md), [open-uniwill-cc keyboard.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/lighting/keyboard.py) |
| `0x0769..=0x076B` + `0x0767 BIT(5)` | `EC_ADDR_RGB_RED/GREEN/BLUE` + `RGB_APPLY_COLOR` | R/W | Однозонная RGB-клавиатура через EC: каналы `0..=50` (`KBD_LED_MAX_INTENSITY = 50`). **Квирк EC**: `0x00, 0x00, 0x00` трактуется EC как сброс к заводскому цвету по умолчанию — `uniwill-acpi.c` подменяет его на `0x01, 0x01, 0x01`, а `MechControl-RE` выставляет яркость `level = 0`. После записи каналов обязательна запись `0x0767 BIT(5)` (`0x20`) и затем `0x078C` с `BIT(4)` (`0x10`). | [Linux uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c), [MechControl-RE peripherals.cpp](https://github.com/Liddo-kun/MechControl-RE/blob/main/src/peripherals.cpp), [open-uniwill-cc keyboard.py](https://github.com/aspidovss/open-uniwill-cc/blob/main/uwccd/lighting/keyboard.py) |

**О поддержке 4-зонной клавиатуры в `uniwill-acpi.c`**: в официальном драйвере ядра [uniwill-acpi.c](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) **нет** регистров для 4-зонной EC-клавиатуры — через EC управляются только одноцветная (белая, 2 или 4 уровня яркости, с маппингом WMI OSD `LEVEL0/2/4 -> 0/1/2` для 3-уровневых плат) и однозонная RGB-клавиатура (`0x0769..=0x076B` + `0x0767 BIT(5)` + `0x078C`). Четырёхзонные клавиатуры Uniwill работают поверх USB HID ITE (`048D:CE00`, `usage_page = 0xFF12`).

### 3.3 Верифицированные на железе карты аппаратных эффектов (`X6AR55xY`, 2026-12-14)

#### 3.3.1 Световая полоса `048D:7001` (`ITE Device(8233)`, FW `31.05`, Zone 2 / Zone 1 / Zone 3)

- **Идентификация и чтение состояния:** `0x80` -> `00 80 31 05 00 00 00 00 00`; `0xA2` -> `00 A2 01 00 00 00 00 00 00`; `0x88` -> чтение текущего пакета эффекта `[ctrl, eff, speed, bright, color_arg, dir, ...]`.
- **Пакет 7-слотовой палитры (зоны `1..=3`):** `[0x00, 0x14, zone, slot (1..=7), R, G, B, 0x00, save]`.
- **Пакет эффекта (строго без записи во flash, `save = 0x00`):** `[0x00, 0x08, ctrl (0x21 Hinge | 0x22 Front | 0x23 Logo), effect, speed, brightness_0_100, color_arg, dir (0..=4), save]`. При `color_arg = 0x01..=0x07` используется один выбранный слот палитры (проверено: `0x02` выводит цвет слота 2); при `color_arg = 0x08` используется вся 7-цветная палитра.
- **Инверсная шкала скорости и направления (`ControlCenterX 5.56.60.45`):**
  - Уровни скорости `0..=4` (от медленного к быстрому): `[10, 7, 5, 3, 1]` для Hinge/Front (`0x21`/`0x22`) и `[10, 7, 5, 2, 1]` для Logo (`0x23`).
  - Направление `dir`: `0` = None, `1` = Left->Right, `2` = Right->Left, `3` = Down->Up / Sync, `4` = Up->Down.
  - Позонное выключение: `[0x00, 0x08, ctrl, 0xFF, 0x01, 0x32, 0x00, 0x00, save]`.
  - Тайминги `SetFeature`: выдержка `>= 20 мс` после управляющих `0x08`/`0x14`/`0x1A` (и `100 мс` при `0x14` с `save = 1`), `1 мс` между `SetFeature` и `GetFeature` для `0x80`/`0x88`/`0xA2`.

| Код эффекта (`eff`) | Имя OEM / Поведение при `speed = 0x03, brightness = 0x64, color_arg = 0x08, dir = 0x01` |
|---|---|
| `0x01` | **`Static`** — сплошной статический цвет |
| `0x02` | **`Breathing`** — дыхание со сменой 7 цветов палитры по кругу |
| `0x03` | **`Wave`** — многоцветная волна (поддерживает `dir`) |
| `0x04` | **`Clash` (`Center Fill`)** — бегущие огни, поэтапно заполняющие полосу от центра |
| `0x05` | **`Catchup` (`Running Dots`)** — точечное перемещение цветных огней по отдельным светодиодам |
| `0x06` | **`Meteor`** — последовательные цветные кометы по 7-слотовой палитре (после прохода одной запускается следующий цвет) |
| `0x07..=0x16` | Не поддерживаются на FW `31.05` (полоса остаётся погашенной) |
| `0xFF` | **Zone Off** — позонное выключение (`color_arg = 0x00`, `speed = 0x01`, `brightness = 0x32`) |

- **Ограничения безопасности, лимит мощности и квирки FW `31.05` (`v1.2.0-rc.2`):**
  - **Программный ограничитель мощности RGB (`crates/ucc-lighting/src/hid_transport.rs`, `lightbar.rs`):** настраиваемый лимит `10–100%` (по умолчанию `39%`, `ITE_7001_DEFAULT_POWER_LIMIT_PERCENT = 39`, D-Bus методы `GetLightbarPowerLimitPercent` / `SetLightbarPowerLimitPercent`), рассчитываемый с учётом суммарной нагрузки по 4 зонам передней полосы.
  - **Уведомления на полосе:** метод `TriggerLightbarNotification` запускает анимацию уведомления с учётом статуса DND.
  - **Запрет `color_arg = 0x00`:** передача `color_arg = 0x00` вызывает аппаратный USB-сброс контроллера (`ENODEV`, перенумерация `/dev/hidraw*`). Допустимый диапазон `color_arg` — `0x01..=0x08`.
  - **Обязательный `Stop FX` (`0x08 0x05`) перед переключением эффектов:** прямой переход `0x02 -> 0x03` без предварительного `0x08 0x05` вызывает аппаратный USB-сброс (`ENODEV`). После `Stop FX` необходимо восстанавливать Zone 3 (логотип крышки), если он активен.
  - **Отсутствие хост-буфера per-LED на FW `31.05`:** пробы `0x12` (`0x12 0x00 0x01/0x02/0x03/0x08`, `0x12 0x02 0x01/0x04`) и `0x16` (`0x16 0x00/0x02 0x00..0x05`, планарные и interleaved 64-байтные Output Reports) как с `0x08 0x22 0x33`, так и без него не дали свечения полосы.
  - **HIL-верификация (`v1.2.0-rc.2`):** 126-зонный per-key RGB (`048D:600B`) и Lightbar (`048D:7001`) подтверждены на `MECHREVO YAOSHI Series-X6AR55xY` (`0x1A`).

#### 3.3.2 Per-key клавиатура `048D:600B` (`ITE Device(8291)`, Usage Page `0xFF03`)

- **Пакет 7-слотовой палитры:** `[0x00, 0x14, 0x00, slot (1..=7), R, G, B, 0x00, 0x00]`.
- **Пакет встроенного эффекта (`save = 0x00`):** `[0x00, 0x08, 0x02, effect, speed, brightness_0_50, color_arg, dir, 0x00]`.
- **Возврат в пользовательский per-key режим (`0x33`):** `[0x00, 0x08, 0x02, 0x33, 0x00, brightness_0_50, 0x00, 0x00, 0x00]`.
- **Реактивные режимы:** эффекты `0x07`, `0x08`, `0x0F`, `0x12` требуют взведённого `EC 0x0741 BIT(3) = 1` (проверено через `/dev/uwcc` в пределах маски RMW `0x0D` ядра `uwcc-rs`).

| Код эффекта (`eff`) | Поведение при `speed = 0x05, brightness = 0x32, color_arg = 0x08, dir = 0x00` | Требование `0x0741 BIT(3)` |
|---|---|---|
| `0x01` | `Static` — сплошной статический цвет | Нет |
| `0x02` | `Breathing` — дыхание со сменой цветов палитры | Нет |
| `0x03` | `Rainbow Wave` — радужная волна слева направо | Нет |
| `0x04` | `Raindrop / Twinkle` — редкое загорание случайных клавиш случайными цветами | Нет |
| `0x05` | `Multi-Zone Static` — позонная статика | Нет |
| `0x06` | `3-Zone Crystals` — распространение от 3 зон | Нет |
| `0x07` | `Reactive Ripple` — цветная волна/круги от нажатой клавиши | Да |
| `0x08` | `Reactive Wave Up` — волна вверх при печати | Да |
| `0x09` | `Snake` — ползающая разноцветная змейка | Нет |
| `0x0A` | `Fireflies` — частое загорание и затухание случайных клавиш | Нет |
| `0x0B` | `Sparkle / Flicker` — мерцание и затухание случайных клавиш | Нет |
| `0x0C`, `0x0D` | Без действия (сохраняется предыдущий активный эффект при переключении без сброса) | — |
| `0x0E` | `Row Fill` — поочерёдное заполнение и затухание случайных строк | Нет |
| `0x0F` | `Reactive Line` — линейная волна вдоль строки от нажатой клавиши | Да |
| `0x10` | Без действия (сохраняется `0x0F` при переключении без сброса) | — |
| `0x11` | `Cluster Spark` — мерцание и затухание случайной клавиши и соседних клавиш | Нет |
| `0x12` | `Reactive Cluster` — вспышка и затухание нажатой клавиши и соседних клавиш | Да |
| `0x13`, `0x14` | Без действия (сохраняется `0x12` при переключении без сброса) | — |
| `0x15` | `Gaming Highlight` — подсветка WASD и стрелок раздельными цветами на клавишу | Нет |
| `0x16` | Без действия (сохраняется `0x15` при переключении без сброса) | — |
| `0x33` | `User Per-Key Mode` — покадровая 126-клавишная раскладка с хоста (65B Output Reports) | Нет |

---

## 4. Статус аудита и оставшиеся пробелы в `crates/ucc-hardware`, `crates/ucc-lighting` и `kernel/uwcc-rs` (`d21f5fa`)

Ниже приведено актуализированное сопоставление эталонных аппаратных спецификаций с реализацией в `crates/ucc-hardware/src/uwcc/mod.rs`, `crates/ucc-lighting/src/hid_transport.rs`, `crates/ucc-lighting/src/hidraw_linux.rs`, `crates/ucc-lighting/src/windows_hid.rs`, `crates/ucc-lighting/src/lightbar.rs`, `kernel/uwcc-rs/src/validation.rs` и `kernel/uwcc-rs/udev/99-uwcc.rules`.

### 4.1 Статус критических и серьёзных багов

| # | Статус | Локация в коде | Актуальное состояние и оставшиеся нюансы |
|---|---|---|---|
| **B1** | **Исправлено** | `hid_transport.rs` (`ensure_7001_zone2_power_on`, `write_lid_logo`, `write_lightbar_brightness`, `write_lightbar_color`, `write_lightbar_zones`, `detect_lightbar`), `lightbar.rs` | `048D:7001` (Zone 2) использует `0x1A 0x02 0x01 0x04 ... 0x01` (сброс `lightbar_7001_powered` при `detect_lightbar()` и после `0x08 0x05` при выключении Zone 3), `0x14 0x02`, `0x08 0x22 0x01 0x01 <0..100> 0x01` и полную 4-пакетную последовательность выключения (`0x12 0x00 0x03`, `0x08 0x05`, `0x08 0x01 0x02`, `0x1A 0x02 0x00 ... 0x01`). |
| **B2** | **Исправлено** | `hid_transport.rs:30-37, 70-79, 701-742`, `hidraw_linux.rs:168-185`, `windows_hid.rs` | Реализован приоритет `0xFF03 > 0xFF12 > 0xFF02 > прочие >= 0xFF00` и явное исключение `0xFF89` как в Linux `hidraw`, так и в Windows HID. |
| **B3** | **Частично исправлено** | `hid_transport.rs:90-197, 794-884, 936-987, 1059-1083, 1296-1322, 1349-1364`, `lightbar.rs:771, 881` | Добавлен опрос топологии `0xA2` (`Hinge`/`Base`/`Logo`, невалидные/ошибочные ответы не кэшируются и временно откатываются к `ALL`), `flag = 1|2|3` в `0x14` и `ctrl = 0x21|0x22|0x23` в `0x08`. **Остаётся (P1/P2):** `write_lightbar_color`/`write_lightbar_zones` для `048D:7000` шлют только `0x14` без `0x08`; `write_lightbar_brightness` не повторяет `0x08` через 500 мс для `Base` (`0x22`) и не шлёт `0x08 0x05` перед `0x08 0x01` при выключении передней полосы; проверка `c.zones > 4` (`lightbar.rs:771, 881`) для `shared_zone_logo` остаётся `false` после перехода `048D:7000` на `1..=3` зоны. |
| **B4** | **Частично исправлено** | `crates/ucc-hardware/src/uwcc/mod.rs:2009-2025`, `hid_transport.rs:519-526, 658-686, 941-1022, 1275-1321` | `set_lightbar_power()` удерживает `BIT(0)` (`LIGHTBAR_APP_EXISTS`) и переключает `BIT(2)` (`LIGHTBAR_S0_OFF`). В `hid_transport.rs` добавлена координация EC-шины питания `0x0748` с логотипом крышки (`lid_logo_active`): включение логотипа крышки на `048D:7001` и `048D:7000` включает `0x0748`, `write_lightbar_brightness(0)` не снимает питание при активном логотипе, а `write_lid_logo(false, ...)` снимает питание `0x0748` при `cached_brightness == Some(0)` (`detect_lightbar()` сохраняет `lid_logo_active` при наличии устройства). **Остаётся (P2):** батарейный регистр `0x07E2` не синхронизируется (хотя разрешён в `validation.rs:112`), а `BIT(7)` (`LIGHTBAR_WELCOME`) не сбрасывается. |
| **B5** | **Исправлено** *(с примечанием)* | `crates/ucc-hardware/src/uwcc/mod.rs:778` (`read_lid_logo_ec`), `lightbar.rs:402, 471-595` | Добавлен уровень `0x61` (75%, таблица `{0x01, 0x21, 0x41, 0x61, 0x81}`), метод `read_lid_logo_ec()` и симметричный сброс `0x07C5 BIT(5)` с проверкой `BIT(6) == 0`. В `lightbar.rs` добавлен механизм `pending_lid_logo_off` / `flush_pending_lid_logo_off()` для гарантированного повтора выключения логотипа крышки после временных ошибок I/O (вкл. `configure()`, `apply_current()`, `on_resume()`, `shutdown()` и сброс устаревшей ошибки в unmanaged-режиме). *(Сброс `0x0767 = 0x00` не выполняется, т.к. `0x0767 BIT(4)` хранит состояние USB Sleep Charging.)* |

### 4.2 Архитектурные пробелы, усиление безопасности и оставшаяся функциональность

| Область | Текущее состояние в `UCC` (`d21f5fa`) | Что остаётся реализовать |
|---|---|---|
| **Поддержка ITE HID PID и `udev`** | Поддержаны `048D:600B`, `048D:CE00` (`0xFF12` 4-zone и `rev 0.03` per-key, `hid_transport.rs:20-28, 631-642`), `048D:7001`, `048D:7000` (с `0xA2`). Все 4 PID (`048d:600b`, `048d:ce00`, `048d:7001`, `048d:7000`) покрыты правилами `kernel/uwcc-rs/udev/99-uwcc.rules` (`OWNER="root", GROUP="root", MODE="0600"`). | **Остаётся (P1/P2):** для 4-зонной `048D:CE00` (`hid_transport.rs:1185-1195`) отсутствует пауза остановки `0x08 0x05` + `0x08 0x01` + 30 мс; не добавлены прочие PID (`6000..600A`, `6005, 6008, 6010`) и чтение версии FW (`0x80`). |
| **Безопасное ограниченное чтение sysfs `hidraw`** | **Реализовано (`hidraw_linux.rs:187-240`, `hid_transport.rs:484-508`):** `read_sysfs_attr_bounded` / `read_sysfs_attr_string_bounded` открывают `report_descriptor`, `uevent`, `bcdDevice` и `bInterfaceNumber` с `O_NOFOLLOW \| O_CLOEXEC`, проверяют `is_file()`, сверяют `/proc/self/fd` на принадлежность `/sys/` для `DEFAULT_SYSFS_HIDRAW_ROOT` и применяют жёсткие лимиты размера (`4096 B` для `report_descriptor`/`uevent`, `64 B` для `bcdDevice`/`bInterfaceNumber`). | Закрыто. |
| **Реактивные эффекты (`0x0741 BIT(3)`)** | В `validation.rs:77` (`ec_write_mask`) / тесте `validation.rs:773` маска `ec_write_mask(0x0741) = 0x0D` уже разрешает `BIT(3)` (`ITE_KBD_EFFECT_REACTIVE`); в `uwcc/mod.rs` определены только `BIT(0)` и `BIT(2)`. | **Остаётся (P2):** userspace-управление `0x0741 BIT(3)` (`ITE_KBD_EFFECT_REACTIVE`). |
| **EC-регистры возможностей** | Читается только `0x078E BIT(6)`. | **Остаётся (P2):** чтение `0x073C` (`KB_ID`), `0x0765 BIT(6)` (`LIGHTBAR`), `0x0766 BIT(2)/BIT(5)` (`RGB_KEYBOARD`/`CHINA_MODE`), `0x078E BIT(4)/BIT(7)` и `0x0768 BIT(1)`. |
| **EC-управляемые клавиатура и полоса** | Поддерживаются USB HID (`UniwillHidTransport`) и sysfs (`SysfsLedTransport`). | **Остаётся (P2):** EC-бэкенд для одноцветной/однозонной RGB-клавиатуры (`0x0766`, `0x0769..=0x076B`, `0x0767 BIT(5)`, `0x078C`) и EC-полосы (`0x0748..=0x074B`, `0x07E2..=0x07E5`). |
| **Allowlist драйвера ядра (`kernel/uwcc-rs/src/validation.rs`)** | `0x07E2..=0x07E5` неактивны на `N133MRO62` и запрещены (`validation.rs:727-732,938,1077`); `ec_write_mask(0x0741) = 0x0D` (`validation.rs:77,773`) разрешает `BIT(0,2,3)`. | **Остаётся (P2):** `0x0782` (`ENABLE_CHINA_MODE`) по-прежнему запрещён (`validation.rs:1085`). |
| **Ограничитель мощности Lightbar `048D:7001` и уведомления (`v1.2.0-rc.2`)** | **Реализовано (`hid_transport.rs`, `lightbar.rs`, D-Bus):** настраиваемый лимит мощности RGB Zone 2 для `048D:7001` (`ITE_7001_MIN_POWER_LIMIT_PERCENT = 10`, `ITE_7001_MAX_POWER_LIMIT_PERCENT = 100`, `ITE_7001_DEFAULT_POWER_LIMIT_PERCENT = 39`; D-Bus `GetLightbarPowerLimitPercent` / `SetLightbarPowerLimitPercent`) и метод `TriggerLightbarNotification(dnd_active: bool)`. Подтверждено на `X6AR55xY` (`126`-зонная per-key RGB + Lightbar `048D:7001`). | Закрыто. |
| **Сохранение карты клавиш и тайминги** | В Linux `hidraw_linux.rs` и в Windows `windows_hid.rs:988` добавлена пауза `1 мс` после отправки Feature Report (`HIDIOCSFEATURE` / `HidD_SetFeature`). | **Остаётся (P2):** в `hid_transport.rs:1150, 1222` байт `save` в `0x08 0x02 0x33 ...` всегда `0x00`. |

---

## 5. Оставшиеся задачи по приоритетам

1. **Приоритет 1 (`hid_transport.rs` / `lightbar.rs`)**: добавить `0x08 0x05` + `0x08 0x01` + 30 мс перед сменой цвета/эффекта `048D:CE00` (`0xFF12`), отправку `0x08` (с повтором через 500 мс для `Base`) и `0x08 0x05` при выключении передней полосы для `048D:7000`, а также исправить условие `shared_zone_logo` в `lightbar.rs:771, 881`.
2. **Приоритет 2 (`uwcc/mod.rs` + `hid_transport.rs`)**: синхронизировать `0x07E2` и сбрасывать `BIT(7)` (`LIGHTBAR_WELCOME`) в `set_lightbar_power()`, добавить константы `0x0741 BIT(3)`, `0x073C`, `0x0766`, `0x078E` и опцию `save = 1`.
3. **Приоритет 3 (`ucc-lighting`)**: расширить список ITE PID (`6000..600A`, `6005, 6008, 6010`) и при необходимости добавить EC-транспорт для однозонных клавиатур и EC-полос.
