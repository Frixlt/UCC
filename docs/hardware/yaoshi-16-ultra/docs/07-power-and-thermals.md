# 7. Лимиты питания, теплопакет, детекция БП и `SMAPCTable`

---

## 7.1 Регистры EC RAM для CPU/GPU Power & Thermals

| Группа | Адреса EC RAM | Назначение |
| :--- | :--- | :--- |
| **Активные лимиты CPU** | `0x0783`, `0x0784`, `0x0785`, `0x0738` | `PL1`, `PL2`, `PL4` (Вт), `CPU Tau` (сек) |
| **Дефолты Gaming** | `0x0730..0x0733`, `0x07D8` | `PL1`, `PL2`, `PL4`, `D`, `TCC Offset` |
| **Дефолты Office** | `0x0734..0x0737`, `0x07D9` | `PL1`, `PL2`, `PL4`, `D`, `TCC Offset` |
| **Дефолты Battery Saver** | `0x07A7..0x07AA` | `PL1`, `PL2`, `PL4`, `D` |
| **Дефолт Turbo TCC** | `0x07DA` | `TCC Offset` для Turbo |
| **Активный TCC Offset** | `0x0786` | `ADDR_TimAP_TccOffset_Setting` (на RamFan1.5) |
| **GPU cTGP / Dynamic Boost** | `0x0743`, `0x0744`, `0x0745`, `0x0746`, `0x078B` | Control byte, `cTGP` (Вт), `DB Total Target` (Вт), `DB Max TGP` (Вт), `GPU Setting` |
| **CPU VRM Current Limit** | `0x0753`, `0x0754` | Текущий и максимальный лимит тока VRM |
| **GPU частоты (телеметрия)** | `0x0D4B`, `0x0D4C..0x0D4D` | Core freq (`u8`), Mem freq `((0xD4D & 0x7F) << 8) \| 0xD4C` |

**Ограничения разгона GPU (`GCUService.exe`):**
- `GpuCoreClockOffset`: `0..250` МГц (`0x00..0xFA`).
- `GpuMemoryClockOffset`: `-2000..2000` МГц.
- `WhisperMode`: `-1` (Disable), `0` (Quieter / 30 FPS), `1` (Quiet / 40 FPS), `2` (Balanced / 60 FPS).

---

## 7.2 Детекция блока питания (40–420 Вт) и USB-C PD

### Сетевой адаптер (DC Barrel) — `EC[0x049F] & 0x78`
| `EC[0x049F] & 0x78` | Мощность | `EC[0x049F] & 0x78` | Мощность |
| :---: | :---: | :---: | :---: |
| `0x00` | **330 Вт** | `0x38` | 40 Вт |
| `0x08` | 230 Вт | `0x40` | **280 Вт** |
| `0x10` | 180 Вт | `0x48` | 210 Вт |
| `0x18` | 150 Вт | `0x50` | 250 Вт |
| `0x20` | 120 Вт | `0x58` | **420 Вт** |
| `0x28` | 90 Вт | `0x60` | **240 Вт** |
| `0x30` | 65 Вт | Прочее | 150 Вт (fallback) |

- **Наличие DC Barrel:** `EC[0x07CC] & 0x01`; если `(EC[0x07CC] & 0x0F) == 0`, fallback на `EC[0x0490] & 0x01`.
- **USB-C PD статус:** `EC[0x07CC] & 0x36` (биты 1, 2, 4, 5).
- **USB-C PD мощность (Вт):** `max(EC[0x07CD], EC[0x07CE])`.

---

## 7.3 Протокол `SMAPCTable`

Структура `SMAPCTABLE_STRUCT` состоит из 9 байтов: `PL1`, `PL2`, `PL4`, `TccOffset`, `ConfigurableTGP`, `DynamicBoost`, `TargetTemperature`, `DefaultTGP`, `DynamicBoostCpuTdp`.

### Транспорт 1: WMI `GetSetULong2` (`ACPI\PNP0C14\1_1`)
64-битный аргумент `Data`:
```text
bits [31:0]  = Addr
bits [39:32] = Value
bits [55:40] = Offset
bits [63:56] = Cmd   (0x0C = READ_SMART_APC_TABLE, 0x0D = WRITE_SMART_APC_TABLE)
```

### Транспорт 2: `\\.\ACPIDriver` IOCTL (Windows)
- `SMAPCTABLE = 0x9C40A500` (также `ECREAD=0x9C40A488`, `ECWRITE=0x9C40A48C`, `CUSTOMCTL=0x9C40A504`).
- Чтение: вход `[0xBB, key]` → выход 4 байта.
- Запись: вход `[0xAA, ...payload]` → выход 4 байта.

---

## 7.4 Базовые OEM JSON-профили (`Mode 1..4`)

| Режим | Таблицы | CPU PL1 / PL2 / PL4 | GPU cTGP / Core OC | DB Switch / DB / Total | TargetTemp / TCC |
| :--- | :--- | :---: | :---: | :---: | :---: |
| **Mode 1 — Gaming** | `M1T1..M1T2` | 80 / 80 / 215 Вт | On, 150 Вт, +0 МГц | `0` / 25 Вт / 255 Вт | 87 °C / 5 °C |
| **Mode 2 — Office/Silent** | `M2T1..M2T2` | 35 / 35 / 215 Вт | Off, 150 Вт, +0 МГц | `0` / 25 Вт / 255 Вт | 87 °C / 5 °C |
| **Mode 3 — Turbo** | `M3T1..M3T2` | 95 / 95 / 215 Вт | On, 175 Вт, +50 МГц | `0` / 25 Вт / 255 Вт | 87 °C / 5 °C |
| **Mode 4 — Custom** | `M4T1..M4T5` | 80 / 80 / 215 Вт | On, 150 Вт, +0 МГц | **`1`** / 25 Вт / 255 Вт | 87 °C / 5 °C |

## 7.5 Коллизии регистров, Linux RAPL и `nvidia-smi` / `nvidia-powerd` (`QA-верификация`)

### Недостающие регистры и предупреждения о коллизиях
- **`0x0727` (`ADDR_CPU_DOUBLE_FLAG_SUPPORT`, `CPU_PL4_Double_Flag`, RMW):** поскольку `0x0785` (`PL4`) — однобайтный регистр (`0..255`), проверяйте флаг удвоения перед чтением/записью PL4 > 255 Вт.
- **Коллизии `RamFan1.5` vs `MYFAN2/3`:**
  - Перед записью `0x0786` (`TCC Offset`) обязательно проверяйте `EC[0x078E] & 0x40` (`IsSupportRamFan1p5`), иначе регистр конфликтует с `ADDR_L1_PWM_DEFAULT_MYFAN3`.
  - Регистры `0x0743..0x0746` (`cTGP / Dynamic Boost`) и `0x078B` (`ADDR_MYFAN3_GPU_SETTING`) разделяют адреса с `MYFAN2_L1..L4_PWM` и `L3_PWM_DEFAULT_MYFAN2`. Точная раскладка битов `0x0743` и `0x078B` требует верификации на живом дампе EC.
- **Поле `D` (`0x0733`, `0x0737`, `0x07AA`):** в `Define.PLDefaultValue` это `DState`.
- **Единицы измерения `0x0753..0x0754` (VRM) и `0x0D4B..0x0D4D` (GPU):** на живом `X6AR55xY` не верифицированы (учтите, что `u8` в `0x0D4B` не может хранить абсолютную частоту RTX в МГц — вероятнее всего это offset `0..250` МГц).
- **`0x049F` (`[SHARED]`):** кроме мощности БП (`& 0x78`), бит 1 (`0x02`) отвечает за поддержку Turbo.
- **Граница аудита `SMAPCTable` / `GetSetULong2`:** наличие метода `GetSetULong2` (`0x0C`/`0x0D`) в живом `DSDT.dsl` `N.1.33MRO62` не подтверждено, а логика `SmartApcTableCtrl` в `GCUService.exe` защищена Virbox Protector 3; транспорт `\\.\ACPIDriver` является Windows-only. OEM JSON-профили (`Mode 1..4`) в разделе 7.4 — это базовые UI-шаблоны с `PL1_Enabled=false`, `PL2_Enabled=false`, `TccOffsetSwitch=0`.

### Взаимодействие с Linux RAPL (`intel-rapl`) и NVIDIA (`nvidia-powerd` / NVML)
1. **CPU Power Limits (`min(MSR, MMIO, EC)`):** на Intel-платформе действуют `/sys/class/powercap/intel-rapl:0/` (MSR) и `/sys/class/powercap/intel-rapl-mmio:0/` (MCHBAR). EC (при смене `0x0751` или событиях `0xAB`/`0xC7`) и `thermald` могут перезаписывать MMIO-лимиты. В Custom Mode `ucc-rusted` должен задавать профиль в EC, затем синхронизировать `intel-rapl-mmio:0` и `intel-rapl:0` (или координироваться с `thermald`). Если BIOS выставил `LOCK` на `PL4` или `MSR 0x1A2` (`intel_tcc_cooling`), EC-регистры `0x0785`/`0x0786` остаются единственным каналом управления.
2. **GPU cTGP / Dynamic Boost / OC:** в Windows `GpuCoreClockOffset`, `GpuMemoryClockOffset` и `WhisperMode` идут через **NVAPI**, а не через EC. На Linux для частот используйте NVML (`nvmlDeviceSetGpcClkVfOffset` / `nvmlDeviceSetMemClkVfOffset`); `WhisperMode` в Linux-драйвере NVIDIA отсутствует. Dynamic Boost управляется демоном `nvidia-powerd`, а `nvidia-smi -pl <W>` работает в пределах `[Min..Max]`, заданных VBIOS/SBIOS для текущего режима EC и БП (`0x049F` / USB-C PD).
