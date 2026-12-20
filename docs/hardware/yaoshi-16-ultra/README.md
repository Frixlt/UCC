# MECHREVO YAOSHI 16 Ultra (`X6AR55xY`) — Hardware & Protocol Documentation

Чистая (clean-room) техническая спецификация аппаратных интерфейсов ноутбука **MECHREVO YAOSHI 16 Ultra (`MECHREVO YAOSHI Series-X6AR55xY`, платформа Tongfang)** для разработки открытого Linux-драйвера и демона **`ucc-rusted`**.

Документация составлена на основе статического реверс-инжиниринга OEM-пакета `ControlCenterX 5.56.60.45` (без копирования проприетарного кода) и сопоставлена с реальным дампом UEFI `efivars` с целевого устройства `X6AR55xY`.

---

## Быстрая навигация по документации

| Раздел | Файл | Содержание |
| :--- | :--- | :--- |
| **1. MUX Switch, `AMW0.OEMG` и перезагрузка** | [`docs/01-mux-and-reboot.md`](docs/01-mux-and-reboot.md) | Display MUX (`PS8461E`/`SSDT25`), полный диспетчер `AMW0.OEMG` (включая LCD Overdrive и Rust API `mux.rs`/`amw0.rs`/`lcd_od.rs`), runtime iGPU-only и Linux Cold Reboot (`reboot=efi,cold`). |
| **2. UEFI NVRAM (`efivars`)** | [`docs/02-uefi-nvram.md`](docs/02-uefi-nvram.md) | Реальные GUID с `X6AR55xY` (`OemMagicVariable` 180B, `OemMagicDoor`, `OemDgpuPresent`, `OemEdpReset`, `OemLightbarPresent/Reset`, `TpvSetup`), карта `NVRAM_STRUCT` (Pack=8 vs Pack=1). |
| **3. Карта EC RAM (153 регистра)** | [`docs/03-ec-ram-map.md`](docs/03-ec-ram-map.md) | Полная таблица регистров `0x0400..0x0FFF`, матрица коллизий и правила безопасного RMW. |
| **4. WMI-события и сканкоды** | [`docs/04-wmi-events.md`](docs/04-wmi-events.md) | Полный enum из 80 кодов `AcpiTest_EventULong` (`0x01..0xF0`), разбор коллизии `0xC7`, заготовка для `wmi_events.rs`. |
| **5. Клавиатура ITE 8291 (`048D:600B`)** | [`docs/05-hid-keyboard-048d-600b.md`](docs/05-hid-keyboard-048d-600b.md) | 9B Feature и 65B Output отчёты (`0x16`/`0x26` planar BGR, `0x12` column-major), `KB_ID`, `WKDColor` CIE-калибровка, сон/welcome/AC-DC. |
| **6. Лайтбар и Лого ITE 8233 (`048D:7001`)** | [`docs/06-hid-lightbar-048d-7001.md`](docs/06-hid-lightbar-048d-7001.md) | Протокол FW 31.05 (Зоны `0x21`/`0x22`/`0x23`), защита от USB `ENODEV`, EC-fallback для логотипа (`0x0767..0x07C5`) и legacy-лайтбара (`0x0748..0x074B`). |
| **7. Питание, лимиты и SMAPCTable** | [`docs/07-power-and-thermals.md`](docs/07-power-and-thermals.md) | CPU PL1/PL2/PL4/TCC, GPU cTGP/Dynamic Boost, VRM, детекция БП 40–420 Вт (`0x049F`), USB-C PD (`0x07CC..0x07CE`), `GetSetULong2` (`0x0C`/`0x0D`) и IOCTL `0x9C40A500`. |
| **8. Вентиляторы и RamFan1.5** | [`docs/08-fan-control-and-ramfan.md`](docs/08-fan-control-and-ramfan.md) | Регистры `0x0751`/`0x0706`, баг перевёрнутых байтов RPM Fan 2, карты `RamFan1/1.5/2`, защита `0x0F5D..0x0F5F`, `GetBiosProjctID` off-by-one, таблицы `PH6ARxx`. |
| **9. Границы анализа и диагностика** | [`docs/09-audit-boundaries.md`](docs/09-audit-boundaries.md) | Что закрыто Virbox Protector 3, какие live-команды на Linux закрывают оставшиеся пробелы (`efivars`, `acpidump`). |

---

## Интерактивные HTML-предпросмотры подсветки (`previews/`)

Все HTML-файлы полностью автономны (zero CDN, чистый HTML/CSS/JS) и открываются локально в любом браузере:

- [`previews/index.html`](previews/index.html) — общая стартовая панель со ссылками на все симуляторы.
- [`previews/keyboard-048d-600b.html`](previews/keyboard-048d-600b.html) — интерактивный предпросмотр **клавиатуры ITE 8291 (`048D:600B`, 6×21 Per-Key RGB)**: все OEM-эффекты, скорость, яркость, направление, 7-слотовая палитра, поклавишный редактор `UserMode (0x33)`, калибровка `WKDColor` и живой инспектор HID-пакетов (9B Feature / 65B Output).
- [`previews/lightbar-048d-7001.html`](previews/lightbar-048d-7001.html) — интерактивный предпросмотр **фронтального лайтбара и петли ITE 8233 (`048D:7001`, зоны `0x22` и `0x21`)**: эффекты `0x01..0x06`, `Dawn/Sync`, симулятор защиты от `ENODEV` (`0x08 0x05` Stop FX) и живой hex-дамп 9-байтных Feature Report.
- [`previews/lid-logo-048d-7001-ec.html`](previews/lid-logo-048d-7001-ec.html) — интерактивный предпросмотр **логотипа крышки A-Cover**: переключение между режимами **USB HID Zone 3 (`ctrl=0x23`)** и **EC Logo Fallback (`0x0767`, `0x0769..0x076B`, `0x07AB`, `0x07C5`, `0x078C`)** с живым расчётом регистров.

---

## Идентификация аппаратной платформы (`X6AR55xY`)

| Подсистема | Идентификатор / Параметр |
| :--- | :--- |
| **Модель** | `MECHREVO YAOSHI Series-X6AR55xY` (YAOSHI 16 Ultra) |
| **WMI EC / OEM интерфейс** | `root\WMI` → `AcpiTest_MULong.GetSetULong` (`ACPI\PNP0C14\1_1`) ↔ `\_SB.AMW0.WMBC(Arg1=4)` → `OEMG(AC00)`; `AcpiODM_Demo` на `N.1.33MRO62` отсутствует |
| **Display MUX (SSDT25)** | `PS8461E` (`\_SB.PC00.RP09.PXSX.LCD0`): `MXDS` (GPIO `0x0014040A`), `MXDM` (SW SMI `0xB8`), `LRST` (GPIO `0x00140406`) |
| **BIOS / EC ревизия** | BIOS `N.1.33MRO62`, EC `IT5571` `2.06` (`ECVER=0x86`) |
| **WMI События** | `AcpiTest_EventULong` (raw `ULong` int `0x01..0xF0`, без битовой маски) |
| **USB HID Клавиатура** | `VID:PID 048D:600B` (ITE 8291, `UsagePage 0xFF03`, `Usage 0x0001`, 6×21 = 126 LEDs) |
| **USB HID Лайтбар / Лого** | `VID:PID 048D:7001` (ITE 8233, FW `31.05`, `UsagePage 0xFF03`, `Usage 0x0002`) |
| **UEFI OEM GUID** | `9f33f85c-13ca-4fd1-9c4a-96217722c593` (`OemMagicVariable`, `OemMagicDoor`, `OemDgpuPresent`, `OemEdpReset`, `OemLightbarPresent`, `OemLightbarReset`) |
| **UEFI TpvSetup GUID** | `1c3483d5-1e7e-4450-9806-dede002c974b` (`TpvSetup`, 11B payload) |

---

## 7 критических ловушек для разработчиков `ucc-rusted`

1. **Порядок байтов RPM второго вентилятора (GPU Fan 2) и отличие `N133MRO62`:**
   - Fan 1 (CPU): `MSB = EC[0x0464]`, `LSB = EC[0x0465]`.
   - Fan 2 (GPU) на `X6AR55xY` (`N133MRO62`, EC `2.06` / `2.11`, верифицировано по прошивке `IT5571` и в `uwcc-rs`): **`MSB = EC[0x046C]`**, **`LSB = EC[0x046D]`**. *(Схема `0x046C` / `0x046B` из `DefaultTool.exe` относится только к более старым шасси Tongfang.)*
2. **Двойное назначение `0x0F5D..0x0F5F` в `RamFan1.5` (верифицировано по EC `IT5571` `N133MRO62`):**
   - Байты `0x0F5D..0x0F5F` — это одновременно слоты 13–15 GPU Duty и **3-байтный триггер перезагрузки заводской ROM-таблицы** (`[0xFD, 0xC9, 0x01..0x07]` → `memcpy` 96 байт из `0x6BB0` в `0x0F00..0x0F5F`). Запись всех 16 байт GPU Duty (`0..100%`) безопасна, но нельзя писать `RamFan2` (`0x0F60..0x0FEF`) и нельзя случайно сформировать `[0xFD, 0xC9, 1..7]`.
3. **Коллизия `0x0743..0x0746`:**
   - На `X6AR55xY` это регистры **GPU cTGP / Dynamic Boost**, а НЕ старые уровни `MyFan2 PWM`. Нельзя писать кривую вентиляторов в `0x0743..0x0747`!
4. **USB `ENODEV` на ITE 8233 (`048D:7001` FW 31.05):**
   - Обязательно выдерживать `>= 20 мс` после каждого `SetFeature` (`>= 100 мс` до и после `0x14` с `save=1`).
   - При переходе между эффектами (особенно `0x02 Breathing -> 0x03 Wave`) сначала отправлять Stop FX `[00, 08, 05, 00, 00, 00, 00, 00, 00]`.
   - Никогда не отправлять `color_arg = 0x00` на палитро-зависимых эффектах.
5. **Полный механизм Display MUX (`SSDT25` `PS8461E` + `AMW0` + `efivars`):**
   - Переключение режима BIOS MUX выполняется через `\_SB.PC00.RP09.PXSX.LCD0.MXDM(mode)` (`1..4` → `SDMF = mode; SSMP = 0xB8` AMI SW SMI) и/или `OemDisplayMode` (`+0x62` в `OemMagicVariable`), с предварительным сбросом runtime iGPU-only (`AMW0.OEMG` `0x30000000000`) и **холодной перезагрузкой** (`reboot=efi,cold`).
6. **Выравнивание `NVRAM_STRUCT` (`OemMagicVariable` = 180B vs 188B):**
   - В живом Linux `/sys/firmware/efi/efivars/OemMagicVariable-*` имеет размер **184 байта** = 4B атрибутов + **180 байт данных (`0xB4`)**. Обязательно верифицируйте байт `+0x62` (`OemDisplayMode`) и `+0x66`/`+0x67` (`FnKeyStatus`) через `hexdump` перед записью!
7. **Сдвиг на `-1` в `GetBiosProjctID()`:**
   - Сырой байт из `EC[0x074D]` / `EC[0x074C]` меньше enum-значения `BIOS_PROJECT_ID` на 1 (`0x06 -> IDY (0x07)`, `0x0B -> IDZ (0x0C)`, `0x19 -> IDF (0x1A)`, `0x27 -> IDX6J (0x28)`).

## Статус QA-аудита документации

Все 9 технических разделов и 4 офлайн HTML-предпросмотра прошли перекрёстный аудит (10 независимых проверок) по первичным бинарникам `ControlCenterX 5.56.60.45`, живому дампу `/sys/firmware/efi/efivars/`, `DSDT.dsl`, `SSDT25` и прошивке EC `IT5571` (`N133MRO62`). Исправлены тайминги `WriteFeature` / Flash (`save=1`), padding-free Rust-структура `OemMagicVariable`, таблица `GetBiosProjctID()` (74 кейса), маски RMW EC RAM, инвариант 7 слотов `ENODEV` в предпросмотре логотипа, а также добавлены готовые Rust-модули (`mux.rs`, `amw0.rs`, `lcd_od.rs`, `wmi_events.rs`), Linux `hidraw` и интеграция с RAPL/`nvidia-powerd`.
