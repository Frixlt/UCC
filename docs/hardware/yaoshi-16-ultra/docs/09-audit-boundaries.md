# 9. Статус верификации и оставшиеся границы анализа

## 9.1 Матрица верификации (`MECHREVO YAOSHI 16 Ultra / X6AR55xY`, BIOS `N.1.33MRO62`, EC `2.06` / `IT5571`)

| Источник / Подсистема | Статус | Что подтверждено |
| :--- | :---: | :--- |
| `DefaultTool.exe` & `CCUWinUI.dll` | **100% открыты** | `WMIEC`, `NvramVariable`, `MyEcCtrl`, `LM_ITE_RGB`, `WKDColor`, `HIDKeyboard*`, `HIDLightbar4*`, `ECSpec`, UI MUX-поток. |
| Живой `efivars` (`X6AR55xY`) | **100% верифицировано** | `OemMagicVariable` (180 B, `Pack=8`, ALC274 `0x10EC0274` на `+0x68`, `OemDisplayMode` на `+0x62 = 0x04`, `FnKeyStatus` на `+0x67`, хвост `0x5D` на `+0xB3`), `OemMagicDoor`, `OemDgpuPresent`, `OemEdpReset`, `OemLightbarPresent/Reset`, `TpvSetup` (11 B). |
| Живой `DSDT.dsl` (`\_SB.AMW0`) | **100% верифицировано** | Полный диспетчер `OEMG(AC00)`: EC R/W (`0x0000`/`0x0100`), Runtime iGPU-only (`0x0300` → `EC0.IGPS`/`DGPS`), **LCD Overdrive (`0x0500` `0x16/0x17/0x18` → GPIO `0x00161081`)**, `CTAF`/`GAMM`/`PMSF`. Подтверждено отсутствие `AcpiODM_Demo` на `N.1.33MRO62`. |
| Живой `SSDT25` (`NvDDS` / `LCD0`) | **100% верифицировано** | Чип MUX `PS8461E`, `MXDS` (GPIO `0x0014040A` + `EC0.BLSC`), **`MXDM` (`SDMF = arg & 7; SSMP = 0xB8` AMI SW SMI)**, `LRST` (GPIO `0x00140406`). |
| Дизассемблированный EC `IT5571` (`N133MRO62`) | **100% верифицировано** | Двойное назначение `0x0F5D..0x0F5F` (GPU Duty[13..15] + 3-байтный триггер `[0xFD, 0xC9, 0x01..0x07]` → `memcpy` 96 B ROM-таблицы из `0x6BB0`). |
| `GCUService.exe` (Virbox Protector 3) | **Частично закрыт** | Из некритичных подсистем вне `X6AR55xY` закрытыми остаются только 128-битные BLE GATT UUID внешней СЖО Aquaris (не требуется для воздушного охлаждения). |

---

## 9.2 Итоговая готовность для `ucc-rusted`

Все ключевые подсистемы **MECHREVO YAOSHI 16 Ultra (`X6AR55xY`)** — Display MUX (`PS8461E` / `MXDS` / `MXDM` / `OemMagicVariable`), Runtime iGPU-only (`AMW0` `0x0300`), LCD Overdrive (`AMW0` `0x0500` `0x16..0x18`), 153 регистра EC RAM, WMI-сканкоды (`0x01..0xF0`), RamFan1.5 с точным хендшейком `[0xFD, 0xC9, 1..7]`, клавиатура ITE 8291 (`048D:600B`) и лайтбар/логотип ITE 8233 (`048D:7001`) — **полностью закрыты и готовы к реализации в коде**.
