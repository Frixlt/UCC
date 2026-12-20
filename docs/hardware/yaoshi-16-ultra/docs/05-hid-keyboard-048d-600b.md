# 5. Протокол клавиатуры ITE 8291 (`VID:PID 048D:600B`)

> Интерактивный визуальный предпросмотр всех эффектов и поклавишный генератор HID-пакетов: [`previews/keyboard-048d-600b.html`](../previews/keyboard-048d-600b.html)

---

## 5.1 Транспорт USB HID и тайминги

- **Устройство:** `VID = 0x048D`, `PID = 0x600B` (ITE 8291 Per-Key RGB).
- **Интерфейс HID:** `UsagePage = 0xFF03`, `Usage = 0x0001`.
- **Feature Reports:** **9 байт** (`buf[0] = 0x00` Report ID + 8 байт команды).
- **Output Reports:** **65 байт** (`buf[0] = 0x00` Report ID + 64 байта буфера матрицы).
- **Обязательные задержки (`HIDManager.WriteFeature`):**
  - Строгая сериализация под мьютексом + **`Sleep(20 мс)`** после каждого `SetFeature`.
  - Для запросов чтения (`0x80`, `0xA2`, `0x88`): `SetFeature` → `Sleep(1 мс)` → `GetFeature`.
  - Для `0x14` (палитра) и `0x09`: **`Sleep(100 мс)`** после записи.

---

## 5.2 Справочник 9-байтных Feature Report (`buf[0] = 0x00`)

| Opcode (`buf[1]`) | Назначение | `buf[2..8]` | Примечания |
| :---: | :--- | :--- | :--- |
| **`0x80`** | Get FW Version | `00 00 00 00 00 00 00` | Ответ: `[00, 80, Ver_High, Ver_Low, Ver_Test, Ver_Customer, ...]` (до 10 повторов) |
| **`0xA2`** | Get LED Vendor | `00 00 00 00 00 00 00` | Вызывается при `Ver_High == 0x14`; `rx[2] == 8` → `EVERGREEN_CIE`, иначе `LITEON_CIE_USUK` |
| **`0x08`** | Set Effect | `ctrl, effect, speed, light, colorIdx, dir, save` | Главная команда (`save`: `0`=RAM, `1`=Flash) |
| **`0x88`** | Get Effect | `00 00 00 00 00 00 00` | Ответ: `[00, 88, ctrl, effect, speed, light, colorIdx, dir, xx]` |
| **`0x14`** | Set Palette Slot | `00, slot, R', G', B', 00, 00` | `slot = 1..7` (для circular запись от `7` вниз к `1` с паузой 1 мс) |
| **`0x16`** | Select Row (Full) | `00, row, 00, 00, 00, 00, 00` | `row = 0..5` → `Sleep(1 мс)` → 65B planar BGR Output Report |
| **`0x26`** | Select Row (Diff) | `00, row, 00, 00, 00, 00, 00` | Только изменённые строки в динамическом режиме (пейсинг 30 мс) |
| **`0x12`** | Select Picture | `00, 00, 08, 00, 00, 00, 00` | `Sleep(1 мс)` → **8 × 65B** column-major Output Reports |
| **`0x1A`** | Timeout / Welcome | `ctrl, enable, timeout, 00, 00, 00, save` | Вкл/выкл приветственной анимации и таймаута |

---

## 5.3 Кодирование параметров `0x08`

- **`control` (`buf[2]`):** `0x01`=Off, `0x02`=Active/Default, `0x03`=Welcome, `0x04`=Night (в FW-режиме приводится к `0x02`), `0x05`=Pre-Off Stop, `0x06`=Power Gate (`2p1ndSeries`).
- **`effect` (`buf[3]`):**
  - `0x01` Static, `0x02` Breathing, `0x03` Wave, `0x04` Reactive, `0x05` Rainbow, `0x06` Ripple, `0x07` Dawn, `0x08` Nomo, `0x09` Marquee, `0x0A` Raindrop, `0x0E` Aurora, `0x11` Spark, `0x12` Flash, `0x13` Mix, `0x15` Gaming, `0x16` RippleO, `0x21` Thinking, `0x22` Music, `0x23` BatteryPercent, **`0x33` UserMode (Per-Key)**, `0x34` ColorfulWave, `0xA3` Sine (`0x03` + `dir=0x10/0x11`), `0xA4` Interlace (`0x03` + `dir=0x13`), `0xA5` Diagonal (`0x03` + `dir=0x20/0x21`).
- **`speed` (`buf[4]`, UI `0..4` → wire):** `[0x0A, 0x07, 0x05, 0x03, 0x01]` (меньше = быстрее).
- **`light` (`buf[5]`, UI `0..4` → wire):**
  - Стандарт ITE / `QC` / `2p2nd` / `3nd`: **`[0, 8, 22 (0x16), 36 (0x24), 50 (0x32)]`**.
  - `_2p1ndKeyboard_KC`: `[0, 25, 50, 72, 100]`.
- **`direction` (`buf[7]`):** `None=0`, `LeftRight=1`, `RightLeft=2`, `DownUp=3`, `UpDown=4`, `OnKeyPressed=1`, `Sync=3`.
- **`colorIdx` (`buf[6]`):** `0`=без палитры, `1`=один цвет в слоте 1 (`dir` обнуляется), `8`=7-слотовая циклическая палитра.

---

## 5.4 Поклавишный фреймбуфер `UserMode (0x33)` — 6 × 21 = 126 LED

1. Активация режима: `[00, 08, 02, 33, 00, light, 00, 00, save]`.
2. **Вариант A — Построчный Planar BGR (`0x16` / `0x26`):**
   - Аппаратные строки идут **снизу вверх**: `srcRow = 5 - row` (`row = 0..5`), логический индекс `idx = col + srcRow * 21`.
   - 65-байтный Output Report: `buf[0]=0x00`, `buf[1]=0x00`, **`buf[2..22] = B[0..20]`**, **`buf[23..43] = G[0..20]`**, **`buf[44..64] = R[0..20]`**.
3. **Вариант B — Пакетный Column-Major (`0x12`):**
   - Feature `[00, 12, 00, 00, 08, 00, 00, 00, 00]` → `Sleep(1 мс)` → **8 × 65B Output Reports**.
   - Порядок обхода: `for col in 0..21 { for row in 0..6 { srcRow = 5 - row; ... } }` (126 LED + 2 нулевых слота = 128).
   - Каждый 65B пакет несёт `buf[0]=0x00` и 16 кортежей `[0x00, R', G', B']`.

---

## 5.5 Роутинг по `Ver_High` + `KB_ID` (`EC[0x073C]`) и калибровка `WKDColor`

| `Ver_High` | `KB_ID` (`EC[0x073C]`) | Серия (`RGBKB_Type`) | Класс OEM |
| :---: | :--- | :--- | :--- |
| `0x12` (18) | `0x19/0x29` (101), `0x11/0x21` (102) | `MEZone_2nd` (5, 6) | `HIDKeyboard` |
| `0x13` / `0x16` | `0x19/0x11/0x49/0x41` | `MEZone_2p1nd` (11..14) | `_2p1ndKeyboard_QC/KC` |
| `0x14` (20) | `0x39/0x31/0x79/0x71` | `MEZone_2p2nd` (17..20) | `_2p2ndkeyboard` (`0xA2`) |
| `0x20` (32) | `0x18/0x10` | `MEZone_3nd` (21, 22) | `_3ndKeyboard` |
| `0x22` / `0x23` | `0x18/0x10/0x48/0x40` | `MEZone_3p1nd` (7..10) | `_3ndKeyboard` |

**Определение `LED_VENDOR` (`0..5`, по умолчанию `4 = LITEON_CLOUDY`):**
- `0` (`LITEON_GLOSSY`): `EC[0x0742] & 0x04`
- `1` (`EVERGREEN`): `EC[0x0742] & 0x08`
- `2` (`LITEON_CIE_JP`): `EC[0x0742] & 0x40`
- `3` (`LITEON_CIE_USUK`): `EC[0x0742] & 0x80` или `0xA2 != 8`
- `4` (`LITEON_CLOUDY`): дефолт или `EC[0x073D] & 0x80`
- `5` (`EVERGREEN_CIE`): только через `0xA2 == 8` *(в `WKDColor..cctor` баг `(EC[0x078E] & 0x80) == 1`, всегда `false`)*.

**Основные формулы `WKDColor` (целочисленное деление `/ 255`):**
- `2p2nd` (`VENDOR=5`): `(R, G*70/255, B*80/255)`; иначе `(R*220/255, G*120/255, B*110/255)`.
- `3nd`/`3p1nd` (`cheatRGB_HIDKeyboard3`): сквозной `(R, G, B)` с точечными подменами белого `(255,255,255)->(125,255,185)`, оранжевого `(255,165,0)->(255,125,0)`, жёлтого `(255,255,0)->(210,255,0)`, синего `(0,0,255)->(0,20,255)`, фиолетового `(139,0,255)->(110,0,255)`.

---

## 5.6 Последовательности сна и пробуждения

- **Выключение / Сон:** `0x08` Stop (`ctrl=0x05`) → `0x08` Off (`ctrl=0x01`) → (для `2p1nd`: `0x08 ctrl=0x06, speed=0, light=0x64`) → `0x1A` (`enable=0, timeout=0, save=1`).
- **Включение / Выход из сна:** (для `2p1nd`: `0x08 ctrl=0x06, speed=1, light=0x64`) → восстановление сохранённого эффекта `0x08` → `0x1A` (`enable=1, timeout=4, save=1`).
- **AC / DC:** при переходе на батарею применяется `_DC_LightLevel` (по умолчанию из `RGBKeyboard.reg`: `ACLight=3` → `36`, `DCLight=0` → выкл).

## 5.7 Уточнения протокола, кумулятивные тайминги и Linux `hidraw` (`QA-верификация`)

### Пропущенные опкоды и эффекты (`DefaultTool.exe` / `GCUService.exe`)
- **Опкод `0x09`:** `[00, 09, 02, level, 00, 00, 00, 00, 00]` — вспомогательная установка уровня подсветки (кумулятивная задержка `120 ms`).
- **Дополнительные коды эффектов `0x08`:** `0x0C` (`Stack`), `0x0D` (`Impact`), `0x0F` (`Neon`), `0x17` (`Alphabet`), `0x18` (`StarSpark`), `0x19` (`StarHitting`).
- **Power-Off на `_2p1ndKeyboard_KC`:** при выключении отправляется `0x1A` с параметрами `enable = 0x01, timeout = 0x00`.

### Кумулятивные тайминги (`WriteFeature` всегда включает базовые `20 ms`)
| Операция | Суммарная пауза |
| :--- | :---: |
| `SetFeature` → `GetFeature` (например, `0x80` / `0x88`) | **21 ms** (`20 ms + 1 ms`) |
| `0x14` (один слот палитры) / `0x09` | **120 ms** (`20 ms + 100 ms`) |
| 7-слотовая палитра (`7 → 1` через `0x14`) | **121 ms / слот** |
| `0x16` (начало кадра Planar BGR) | **22 ms** (`20 ms + 2 ms`) |
| `0x12` / `0x26` (Col-Major / вспомогательный блок) | **21 ms** (`20 ms + 1 ms`) |

### Уточнение калибровки `WKDColor`
- В `cheatRGB_2p2ndME` для оранжевого цвета `(255, 165, 0)` действуют спец-переопределения: `(255, 25, 0)` при `VENDOR == 5`, иначе `(220, 30, 0)`.
- `cheatRGB_HIDKeyboard3` применяется **только** в `0x12` (`3nd` / `3p1nd`) и `0x14` (`3nd`), но **не** применяется в `0x16` / `0x26`.

### Спецификация Linux `hidraw` для `ucc-rusted`
1. **Поиск интерфейса:** перебирайте `/dev/hidraw*` для `VID=0x048D, PID=0x600B` и фильтруйте дескриптор через `ioctl(fd, HIDIOCGRDESC, &desc)` по **`UsagePage = 0xFF03`** и **`Usage = 0x0001`** (не завязывайтесь на номер `hidrawN` или USB-интерфейса).
2. **Unnumbered Reports (`buf[0] = 0x00`):**
   - `HIDIOCSFEATURE(9)`: 9-байтный буфер с обязательным `buf[0] = 0x00`, полезная нагрузка в `buf[1..=8]`.
   - `HIDIOCGFEATURE(9)`: перед вызовом положите `buf[0] = 0x00`; драйвер вернёт ответ в `buf[1..=8]`.
   - `write(fd, &buf, 65)`: 65-байтный Output Report для `UserMode (0x33)` с `buf[0] = 0x00` (`buf[1..=64]` = полезные 64 байта строки/столбца).
