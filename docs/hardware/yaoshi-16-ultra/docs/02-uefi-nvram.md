# 2. Карта UEFI NVRAM (`efivars`) для MECHREVO YAOSHI 16 Ultra (`X6AR55xY`)

ControlCenterX обращается к UEFI NVRAM двумя путями:
- **Путь A (`UEFI_Firmware.dll`, Cdecl):** `ReadUefi` / `WriteUefi` (`NVRAM_STRUCT`), `ReadUefiExt` / `WriteUefiExt(0,1)` («Door»), `ReadUefiGPU(0,1)`, `ReadSwitchUefi` / `WriteSwitchUefi`.
- **Путь B (`RWBiosVariable` в `GCUService.exe`):** прямые Win32 API `GetFirmwareEnvironmentVariable` / `SetFirmwareEnvironmentVariable` с привилегией `SeSystemEnvironmentPrivilege` (`TOKEN_ADJUST_PRIVILEGES=0x20 | TOKEN_QUERY=0x08`, `SE_PRIVILEGE_ENABLED=0x02`).

---

## 2.1 Живые переменные `/sys/firmware/efi/efivars/` с `X6AR55xY` (Верифицировано на железе!)

В Linux `efivarfs` первые **4 байта** файла — это UEFI-атрибуты (`07 00 00 00` = `NV | BS | RT`), а полезная нагрузка (payload) начинается со смещения **`+0x04`**.

| Имя переменной | GUID | Размер файла | Payload | Живое значение на `X6AR55xY` | Соответствие в ControlCenterX |
| :--- | :--- | :---: | :---: | :--- | :--- |
| **`OemMagicVariable`** | `9f33f85c-13ca-4fd1-9c4a-96217722c593` | **184 B** | **180 B (`0xB4`)** | См. полную расшифровку ниже | `UEFI_Firmware.dll!ReadUefi` / `WriteUefi` (`NVRAM_STRUCT`) |
| **`OemMagicDoor`** | `9f33f85c-13ca-4fd1-9c4a-96217722c593` | **5 B** | **1 B** | `0x01` | `ReadUefiExt` / `WriteUefiExt(0, 1)` (`GetFwVarsDoor`) |
| **`OemDgpuPresent`** | `9f33f85c-13ca-4fd1-9c4a-96217722c593` | **5 B** | **1 B** | `0x01` (dGPU присутствует) | `ReadUefiGPU(0, 1)` (`GetFwVarsGPU`) |
| **`OemEdpReset`** | `9f33f85c-13ca-4fd1-9c4a-96217722c593` | **5 B** | **1 B** | `0x00` | Флаг сброса eDP / дисплейного тракта при MUX |
| **`OemLightbarPresent`** | `9f33f85c-13ca-4fd1-9c4a-96217722c593` | **5 B** | **1 B** | `0x01` (лайтбар присутствует) | Флаг наличия аппаратного лайтбара |
| **`OemLightbarReset`** | `9f33f85c-13ca-4fd1-9c4a-96217722c593` | **5 B** | **1 B** | `0x00` | Флаг сброса контроллера лайтбара |
| **`TpvSetup`** | `1c3483d5-1e7e-4450-9806-dede002c974b` | **15 B** | **11 B** | `00 03 00 00 e0 9f 61 00 00 00 00` | `RWBiosVariable` → `BiosVarID::TpvSetup (9)` |

---

## 2.2 Подтверждение выравнивания **`#[repr(C)]` (`Pack=8`)** по реальному дампу!

Реальный дамп `OemMagicVariable` с вашего `X6AR55xY` **на 100% доказал выравнивание `#[repr(C)]` (`Pack=8`)**:
- По смещению **`+0x68..+0x6B`** лежит значение `74 02 ec 10` = **`0x10EC0274`** — это PCI/HDA ID аудиокодека **Realtek ALC274 (`10EC:0274`)** (`AudioCodecID`)!
- Следовательно, байт **`+0x63`** (`0x00`) — это **подтверждённый 1-байтный паддинг** перед `u16 ICpuCoreVoltageOffsetNegativeValue` (`+0x64..+0x65`)!
- **`OemDisplayMode`** находится строго по **`+0x62`** (`+0x66` в файле `efivars`) и равен **`0x04` (`Intel_Dynamic` / Advanced Optimus)** — что также подтверждает использование **Intel-кодировки MUX** (`1=iGPU_only, 2=dGPU_only, 4=Dynamic`)!
- **`FnKeyStatus`** находится строго по **`+0x67`** (`+0x6B` в файле `efivars`), а **`+0x66`** — это `ICpuCoreVoltageOffsetRangeType = 0x02`!
- Хвост `Reserved` в BIOS имеет длину **68 байт (`+0x70..+0xB3`)** вместо 76 байт в `DefaultTool.exe` (итого 180 байт), причём последний байт **`+0xB3 = 0x5D`** (проверено на живом дампе: `sum8(0x00..0xB2)=0x7E`, `xor8=0x18` — байт `+0xB3=0x5D` не является простой sum8/XOR-суммой и должен сохраняться без изменений при RMW).

---

## 2.3 Побайтовая расшифровка живого `OemMagicVariable` (`X6AR55xY`, 180 B)

*(Все смещения указаны от начала payload; для файла `/sys/firmware/efi/efivars/OemMagicVariable-*` прибавляйте `+0x04`.)*

| Payload Offset | File Offset | Размер | Тип | Поле (`NVRAM_STRUCT`) | Живое значение (`X6AR55xY`) | Расшифровка |
| :---: | :---: | :---: | :--- | :--- | :--- | :--- |
| `0x00` | `0x04` | 4 B | `u32` | `OemBoardSsid` | `05 1d 00 50` (`0x50001D05`) | SSID материнской платы `X6AR55xY` |
| `0x04` | `0x08` | 2 B | `u16` | `SupportByte` | `00 00` | Биты поддержки (лайтбар вынесен в `OemLightbarPresent=1`) |
| `0x06` | `0x0A` | 1 B | `u8` | `ProjectID` | **`0x1A`** (26) | Tongfang `0x1A` |
| `0x07` | `0x0B` | 1 B | `u8` | `KeyboardType` | **`0x18`** (24) | Тип клавиатуры |
| `0x08` | `0x0C` | 1 B | `u8` | `CustomerList` | `0x00` | OEM SKU |
| `0x09` | `0x0D` | 1 B | `u8` | `RGBLightbarMode` | `0x01` | `0x01` = Colorful/Rainbow (`0x00`=Off, `0xFE`=Static) |
| `0x0A..0x0C` | `0x0E..0x10` | 3 B | `u8[3]` | `RGBLightbarMode_R/G/B` | `00 00 00` | ШИМ-уровни RGB (не активны в режиме `0x01`) |
| `0x0D` | `0x11` | 1 B | `u8` | `ColorCalibrationSupport` | **`0x01`** | Поддержка калибровки цвета дисплея |
| `0x0E` | `0x12` | 1 B | `u8` | `TDRdata` | **`0x0A`** (10) | GPU TDR Delay = 10 сек |
| `0x0F..0x16` | `0x13..0x1A` | 8 B | `u8[8]` | `RGBKeyboard1A` | `1a 00 01 04 00 00 00 00` | `0x1A`: welcomeFx=`0`, **enable=`1`**, timeout=`4` |
| `0x17..0x1E` | `0x1B..0x22` | 8 B | `u8[8]` | `RGBKeyboard08` | `08 03 01 05 32 08 00 00` | `0x08`: ctrl=`0x03`(Welcome), fx=`0x01`(Static), spd=`5`, **light=`0x32`(50)**, clr=`0x08` |
| `0x1F..0x26` | `0x23..0x2A` | 8 B | `u8[8]` | `SmartLightbar1A` | `1a 00 00 00 00 00 00 00` | `0x1A`: welcome выкл (`enable=0`) |
| `0x27..0x2E` | `0x2B..0x32` | 8 B | `u8[8]` | `SmartLightbar08` | `ff ff ff ff ff ff ff ff` | Не инициализирован (`0xFF`) |
| `0x2F` | `0x33` | 1 B | `u8` | `PowerMode` | **`0x03`** | Активный профиль (`3` = Custom) |
| `0x30..0x32` | `0x34..0x36` | 3 B | `u8[3]` | `BatteryLimitation / Max / Min` | `ff ff ff` | Лимит заряда не задан в NVRAM |
| `0x33` | `0x37` | 1 B | `u8` | `MemoryOverClockSwitch` | `0x00` | Разгон памяти выкл |
| `0x34..0x41` | `0x38..0x45` | 14 B | `u16[7]` | `ICpuCoreVoltage* / Tau` | `00..00` | Дефолтные настройки Intel CPU |
| `0x42` | `0x46` | 1 B | `u8` | `ACpuOverClockSupport` | `0x00` | Не AMD |
| `0x43` | `0x47` | 1 B | `u8` | `APVersionCheck` | **`0x18`** (24) | Валидная ревизия NVRAM (`> 0`) |
| `0x44..0x5B` | `0x48..0x5F` | 24 B | `u32[6]` | `ACpuFreq* / ACpuVoltage*` | `00..00` | Не AMD |
| `0x5C` | `0x60` | 1 B | `u8` | `OverClockRecoveryFlag` | `0x00` | Нормальный запуск |
| `0x5D` | `0x61` | 1 B | `u8` | `ApExistFlag` | **`0x01`** | AP установлен |
| `0x5E..0x5F` | `0x62..0x63` | 2 B | `u8[2]` | `ACRecoverySupport / Status` | `00 00` | AC Recovery выкл |
| `0x60` | `0x64` | 1 B | `u8` | `MemoryOverClockSupport` | **`0x01`** | Поддержка разгона RAM в BIOS |
| `0x61` | `0x65` | 1 B | `u8` | `ApUseFlag` | **`0x01`** | AP активен |
| **`0x62`** | **`0x66`** | **1 B** | **`u8`** | **`OemDisplayMode`** | **`0x04`** | **MUX: `0x04` = `Intel_Dynamic` (DDS)** (`0x01`=iGPU, `0x02`=dGPU) |
| `0x63` | `0x67` | 1 B | *(pad)* | *(CLR `Pack=8` padding)* | `0x00` | **Подтверждённый байт выравнивания!** |
| `0x64..0x65` | `0x68..0x69` | 2 B | `u16` | `ICpuCoreVoltageOffsetNegativeValue` | `00 00` | Андервольтинг = 0 мВ |
| `0x66` | `0x6A` | 1 B | `u8` | `ICpuCoreVoltageOffsetRangeType` | **`0x02`** | Тип диапазона офсета = 2 |
| **`0x67`** | **`0x6B`** | **1 B** | **`u8`** | **`FnKeyStatus`** | **`0x00`** | **Fn-Lock выкл** (`0x01` = вкл) |
| `0x68..0x6B` | `0x6C..0x6F` | 4 B | `u32` | `AudioCodecID` | **`74 02 ec 10`** | **Realtek ALC274 (`0x10EC0274`)** |
| `0x6C` | `0x70` | 1 B | `u8` | `PowerPhase` | `0xFF` | Не задано |
| `0x6D` | `0x71` | 1 B | `u8` | `ICpuCoreVoltageOffsetSupport` | **`0x01`** | Поддержка андервольтинга Intel CPU |
| `0x6E` | `0x72` | 1 B | `u8` | `CPUPerformanceAndOverClockMenuSupport` | **`0x01`** | Меню OC в BIOS поддерживается |
| `0x6F` | `0x73` | 1 B | `u8` | `CPUPerformanceAndOverClockMenuSwitch` | **`0x01`** | Меню OC в BIOS включено |
| `0x70..0xB2` | `0x74..0xB6` | 67 B | `u8[67]` | `Reserved[0..66]` | `ff .. ff` | Зарезервировано (`0xFF`) |
| **`0xB3`** | **`0xB7`** | **1 B** | **`u8`** | `Reserved[67]` / Tail Marker | **`0x5D`** | Последний байт 180-байтной структуры *(сохранять при записи!)* |

---

## 2.4 Rust-структура для `ucc-rusted` (100% совпадает с живым `X6AR55xY`)

```rust
#[repr(C)]
#[derive(Debug, Copy, Clone)]
pub struct OemMagicVariable {
    pub oem_board_ssid: u32,                     // +0x00 (0x50001D05)
    pub support_byte: u16,                       // +0x04
    pub project_id: u8,                          // +0x06 (0x1A)
    pub keyboard_type: u8,                       // +0x07 (0x18)
    pub customer_list: u8,                       // +0x08
    pub rgb_lightbar_mode: u8,                   // +0x09
    pub rgb_lightbar_r: u8,                      // +0x0A
    pub rgb_lightbar_g: u8,                      // +0x0B
    pub rgb_lightbar_b: u8,                      // +0x0C
    pub color_calibration_support: u8,           // +0x0D
    pub tdr_data: u8,                            // +0x0E
    pub rgb_keyboard_1a: [u8; 8],                // +0x0F
    pub rgb_keyboard_08: [u8; 8],                // +0x17
    pub smart_lightbar_1a: [u8; 8],              // +0x1F
    pub smart_lightbar_08: [u8; 8],              // +0x27
    pub power_mode: u8,                          // +0x2F
    pub battery_limitation: u8,                  // +0x30
    pub charge_max_limit: u8,                    // +0x31
    pub charge_min_limit: u8,                    // +0x32
    pub memory_oc_switch: u8,                    // +0x33
    pub icpu_core_voltage: [u16; 7],             // +0x34..+0x41
    pub acpu_oc_support: u8,                     // +0x42
    pub ap_version_check: u8,                    // +0x43 (0x18)
    pub acpu_freq_voltage: [u32; 6],             // +0x44..+0x5B
    pub oc_recovery_flag: u8,                    // +0x5C
    pub ap_exist_flag: u8,                       // +0x5D
    pub ac_recovery_support: u8,                 // +0x5E
    pub ac_recovery_status: u8,                  // +0x5F
    pub memory_oc_support: u8,                   // +0x60
    pub ap_use_flag: u8,                         // +0x61
    pub oem_display_mode: u8,                    // +0x62 (1=iGPU, 2=dGPU, 4=Dynamic)
    pub _pad_63: u8,                              // +0x63 (явный padding = 0x00, padding-free для bytemuck/zerocopy)
    // implicit 1-byte #[repr(C)] padding at +0x63!
    pub icpu_core_voltage_offset_neg: u16,       // +0x64
    pub icpu_core_voltage_offset_range_type: u8, // +0x66
    pub fn_key_status: u8,                       // +0x67
    pub audio_codec_id: u32,                     // +0x68 (0x10EC0274 = ALC274)
    pub power_phase: u8,                         // +0x6C
    pub icpu_core_voltage_offset_support: u8,    // +0x6D
    pub cpu_perf_oc_menu_support: u8,            // +0x6E
    pub cpu_perf_oc_menu_switch: u8,             // +0x6F
    pub reserved: [u8; 68],                      // +0x70..+0xB3 (tail byte 0x5D at [67])
}
// static_assert!(core::mem::size_of::<OemMagicVariable>() == 180);
```

*(Перед записью в `efivarfs` обязательно снимите immutable-флаг `chattr -i`, сохраните резервную копию файла и сохраняйте первые 4 байта атрибутов `07 00 00 00` и последний байт `0x5D`.)*

## 2.5 Протокол безопасной записи `efivarfs` и классификация флагов (`QA-верификация`)

### Обязательные правила записи `OemMagicVariable` из Linux (`ucc-rusted`)
1. **Приоритет `MXDM`:** для смены `OemDisplayMode` всегда сначала используйте ACPI `MXDM` (SW SMI `0xB8`), и только при его недоступности (нет `SSDT25` / активен Kernel Lockdown) выполняйте прямой `efivarfs` RMW.
2. **Атомарный `write(fd, &buf_184, 184)` без `O_TRUNC` и без `BufWriter`:** драйвер `efivarfs` требует записать `[4B attrs || 180B payload]` одним системным вызовом `write()` длиной ровно 184 байта. Открытие с `O_TRUNC` или буферизованная запись по частям приводит к `EINVAL` или удалению переменной!
3. **Динамическое копирование 4B атрибутов:** берите первые 4 байта (`0x00000007` = `NV|BS|RT`) из только что прочитанного файла, а не хардкодьте их вслепую.
4. **RAII-восстановление `FS_IMMUTABLE_FL`:** снимайте `FS_IMMUTABLE_FL` (`ioctl FS_IOC_SETFLAGS` / `chattr -i`) на время записи и гарантированно возвращайте флаг (`chattr +i`) в `Drop` (RAII guard), даже при ошибке.
5. **Read-Compare-Write (защита SPI NOR Flash):** если целевой буфер идентичен текущему — **не выполняйте запись**, чтобы не расходовать ресурс циклов перезаписи SPI NOR.
6. **Хвостовой байт `+0xB3 = 0x5D`:** не является простой контрольной суммой (`sum8(0x00..0xB2) = 0x7E`, `xor8 = 0x18`), поэтому при любом RMW сохраняйте его исходное значение до отдельной проверки на железе.

### Compile-time проверка layout в Rust (padding-free)

```rust
const _: () = {
    assert!(core::mem::size_of::<OemMagicVariable>() == 180);
    assert!(core::mem::offset_of!(OemMagicVariable, oem_display_mode) == 0x62);
    assert!(core::mem::offset_of!(OemMagicVariable, _pad_63) == 0x63);
    assert!(core::mem::offset_of!(OemMagicVariable, audio_codec_id) == 0x68);
};
```

### Классификация сопутствующих переменных UEFI NVRAM
- **Только чтение (RO, аппаратное наличие):** `OemDgpuPresent` (`0x01`), `OemLightbarPresent` (`0x01`), `TpvSetup` (11 B, конфигурация BIOS/OEM — **не записывать** из Linux).
- **RW / триггерные флаги:** `OemMagicDoor` (`0x01`), `OemEdpReset` (`0x00`), `OemLightbarReset` (`0x00`).
