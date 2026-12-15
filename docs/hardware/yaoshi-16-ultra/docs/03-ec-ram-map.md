# 3. Полная карта регистров EC RAM (`0x0400..0x0FFF`)

Сводная дедуплицированная карта всех **153 уникальных адресов EC RAM** из `Define.ECSpec`, `RamFan1/1p5/2_ECSpec`, `LightingModel.EC_SPEC`, `ITE_SPEC`, `WKDColor`, `LiquidCooling` и `MyECIO.MyEcCtrl`.

Доступ к EC RAM осуществляется через WMI `AcpiTest_MULong.GetSetULong` (`ACPI\PNP0C14\1_1`):
- **Чтение:** `Data = 0x0000_0100_0000_0000 | addr`
- **Запись:** `Data = ((val & 0xFF) << 16) | addr`

---

## 3.1 Полная таблица регистров (отсортирована по адресу)

| Адрес | Символ(ы) | Доступ | Битовая маска / кодировка | Группа |
| :---: | :--- | :---: | :--- | :--- |
| `0x0402..0x0403` | `ADDR_EC_BIF_DC_BYTE1..2` | R | Design Capacity АКБ (16-bit, mAh/mWh) | Battery |
| `0x0408..0x0409` | `ADDR_EC_BIF_DV_BYTE1..2` | R | Design Voltage АКБ (16-bit, mV) | Battery |
| `0x0434..0x0435` | `ADDR_EC_BST_BPR_BYTE1..2` | R | Present Rate / ток заряда-разряда (16-bit) | Battery |
| `0x0436..0x0437` | `ADDR_EC_BST_BRC_BYTE1..2` | R | Remaining Capacity АКБ (16-bit) | Battery |
| `0x0438..0x0439` | `ADDR_EC_BST_BPV_BYTE1..2` | R | Present Voltage АКБ (16-bit, mV) | Battery |
| `0x0454` | `ecOEM_EC_VER` | R | Мажорная версия OEM EC (`u8`) | Identification |
| `0x0456` | `ADDR_SystemID` | R | Бит 7 (`0x80`): System ID | Identification |
| `0x045B` | `ADDR_SILENTMODE_STATUS_BYTE` | R | Флаги состояния Silent/Office | Status |
| `0x0464` | `ADDR_EC_MAIN_FAN_RPM_BYTE1` | R | **Fan 1 (CPU) RPM MSB** | Fans |
| `0x0465` | `ADDR_EC_MAIN_FAN_RPM_BYTE2` | R | **Fan 1 (CPU) RPM LSB** (`(0x464<<8)\|0x465`) | Fans |
| `0x0466` | `ADDR_EC_BIOS_INFO5` | R | Флаги BIOS Info 5 | Identification |
| `0x046B` | `ADDR_EC_SECOND_FAN_RPM_BYTE2` *(legacy)* | R | **Fan 2 (GPU) RPM LSB (только для старых шасси Tongfang)**; на `X6AR55xY` (`N133MRO62`) используется `0x046D` | Fans |
| `0x046C` | `ADDR_EC_SECOND_FAN_RPM_BYTE1` | R | **Fan 2 (GPU) RPM MSB** (`N133MRO62` / `X6AR55xY`: `(0x046C<<8)\|0x046D`; старые шасси Tongfang: `(0x046C<<8)\|0x046B`) | Fans |
| `0x046D` | `UWCC_EC_REG_FAN2_RPM_LO` | R | **Fan 2 (GPU) RPM LSB на `X6AR55xY` (`N133MRO62`, EC `2.06`/`2.11`, верифицировано по EC `IT5571` и `uwcc-rs`)** | Fans |
| `0x0476` | `BIOSFuncReg` | R/W | Регистр функций BIOS | Toggles |
| `0x047D` | `ecOEM_SUB_VER2` | R | Суб-версия OEM EC 2 (`u8`) | Identification |
| `0x0490` | `ecPowSource` | R | Бит 0 (`0x01`): fallback наличия AC barrel | Power |
| `0x0491` | `ADDR_BATTERY_CELL_TOPOLOGY` *(EC IT5571)* | R | Биты `[7:6]` (`0xC0`): число последовательных ячеек АКБ (`0xC0`=4S, `0x80`=3S, `0x40`=2S) | Battery |
| `0x0494` | `ADDR_BATTERY_ALERT_BYTE` | R | Предупреждения АКБ | Battery |
| `0x049F` | `ADDR_BIOS_INFO_3_BYTE` | R | **[SHARED]** Бит 1 (`0x02`): Turbo support; Биты `[6:3]` (`0x78`): мощность БП (40–420 Вт) | Power |
| `0x04A2` | `ecBt1Temperature` | R | Температура АКБ 1 | Battery |
| `0x04A6..0x04A7` | `ADDR_EC_BT1CycleCount_BYTE1..2` | R | Счётчик циклов АКБ 1 (`u16` LE, SBS `0x17`) | Battery |
| `0x04AB` | `ecBt1RSOC` | R | Заряд АКБ 1 (0–100%) | Battery |
| `0x0502..0x0503` | `SBS_BT1_Temperature` *(EC IT5571)* | R | Температура АКБ 1 в `0.1 K` (`u16` LE, SBS `0x08`) | Battery |
| `0x0506..0x0507` | `SBS_BT1_Voltage` *(EC IT5571)* | R | Напряжение сборки АКБ в `mV` (`u16` LE, SBS `0x09`) | Battery |
| `0x053A..0x0541` | `SBS_BT1_CellVoltage4..1` *(EC IT5571)* | R | Поячеечные напряжения (`u16` LE, `mV`, SBS `0x3C..0x3F`): Cell 4 = `0x053A..0x053B`, Cell 3 = `0x053C..0x053D`, Cell 2 = `0x053E..0x053F`, Cell 1 = `0x0540..0x0541` | Battery |
| `0x0706` | `ADDR_AP_BIOS_CONTROL_BYTE` | R/W | Custom Mode: `0x41` (ON) / `0x40` (OFF) | Toggles |
| `0x0726` | `ADDR_AP_OEM_BYTE9` | R/W | Бит 3 (`0x08`): AC Recovery (`& 0xF7` сброс) | Power |
| `0x0727` | `ADDR_AP_OEM_BYTE10_*` / `ADDR_ESHUTTER_STATUS` / `ADDR_CPU_DOUBLE_FLAG_SUPPORT` | R/W | **[SHARED, RMW!]** Бит 6 (`0x40`): сброс перф-режима; e-shutter; CPU double-flag | Toggles |
| `0x0728` | `ADDR_AP_OEM_BYTEB` | R/W | Флаги управления OEM B | Toggles |
| `0x072A` | `ADDR_GPU_STATUS` | R | Бит 1 (`0x02`): fallback наличия dGPU | Identification |
| `0x0730..0x0733` | `ADDR_GAMING_{PL1,PL2,PL4,D}_DEFAULT_VALUE` | R | Дефолтные PL1/PL2/PL4/D профиля Gaming | Power Limits |
| `0x0734..0x0737` | `ADDR_OFFICE_{PL1,PL2,PL4,D}_DEFAULT_VALUE` | R | Дефолтные PL1/PL2/PL4/D профиля Office | Power Limits |
| `0x0738` | `ADDR_MYFAN3_CPU_TAU` | R/W | CPU Tau (окно турбо, сек) | Power Limits |
| `0x073C` | `ITE_SPEC.EC_MEZone_2n1p_ID_BYTE` | R | `KB_ID` для роутинга клавиатуры ITE 8291 | RGB |
| `0x073D` | `WKDColor.m_SupportByte4` | R | Бит 7 (`0x80`): LED vendor = 4 (`LITEON_CLOUDY`) | RGB |
| `0x0740` | `ADDR_PROJECT_ID_BYTE` | R | Базовый EC Project ID (`u8`) | Identification |
| `0x0741` | `ADDR_AP_OEM_BYTE` / `ADDR_FAN_ALERT_BYTE` | R/W | **[SHARED, RMW!]** Бит 0 (`0x01`): `APExist` heartbeat; биты `[7:1]` fan alert / ITE | Toggles |
| `0x0742` | `ADDR_SUPPORT_BYTE5` / `WKDColor` | R | Биты `0x04/0x08/0x40/0x80`: LED vendor 0..3 | RGB |
| `0x0743` | `ADDR_ConfigurableTGP_DynamicBoost_CTRL_BYTE` / `MYFAN2_L1_PWM` | R/W | **[SHARED]** На `X6AR55xY`: cTGP/DB Control (НЕ MyFan2!) | Power Limits |
| `0x0744` | `ADDR_ConfigurableTGP_VALUE` / `MYFAN2_L2_PWM` | R/W | **[SHARED]** На `X6AR55xY`: Configurable TGP (Вт) | Power Limits |
| `0x0745` | `ADDR_DynamicBoost_TotalProcessingPowerTarget_VALUE` / `MYFAN2_L3_PWM` | R/W | **[SHARED]** На `X6AR55xY`: Dynamic Boost Total Target (Вт) | Power Limits |
| `0x0746` | `ADDR_DynamicBoost_MaxinumTGP_VALUE` / `MYFAN2_L4_PWM` | R/W | **[SHARED]** На `X6AR55xY`: Dynamic Boost Max TGP (Вт) | Power Limits |
| `0x0747` | `ADDR_MYFAN2_L5_PWM` | R/W | Legacy MyFan2 L5 PWM (не используется cTGP) | Fans |
| `0x0748..0x074B` | `ADDR_LIGHTBAR_CONTROL_BYTE` / `RED/GREEN/BLUEBAR` | W | Legacy EC-лайтбар (только если нет `048D:7001` и `0x078E & 0x10`) | RGB |
| `0x074C` | `ADDR_OEMSERVICE_PROJECT_ID_BYTE` | R | Legacy BIOS Project ID (`& 0x0F` или `& 0x3F` при `0x07CA & 1`) | Identification |
| `0x074D` | `ADDR_OEMSERVICE_PROJECT_ID_BYTE_NEW` | R | Новый BIOS Project ID (`> 0` имеет приоритет над `0x074C`) | Identification |
| `0x074E` | `ADDR_BIOS_OEM_BYTE` | R | Флаги BIOS OEM 1 | Status |
| `0x0751` | `ADDR_MAFAN_CONTROL_BYTE` | R/W | `0x00`=Normal, `0x10`=Turbo, `0x40`=FanBoost, `0x80..0x85`=User, `0xA0`=HiMode | Fans |
| `0x0753..0x0754` | `ADDR_CPU_VRM_{CURRENT,MAXI_CURRENT}_LIMIT_BYTE` | R/W, R | Текущий и максимальный лимит тока CPU VRM | Power Limits |
| `0x075B..0x075C` | `ADDR_EC_MAIN_FAN_{L,R}_DUTY_BYTE` | R/W | Текущий duty левого (CPU) и правого (GPU) вентиляторов | Fans |
| `0x075D` | `ADDR_TRIGGER_BYTE2` | R/W | Триггер команд EC 2 | Toggles |
| `0x0765` | `ADDR_SUPPORT_BYTE1` | R | Бит 7 (`0x80`): поддержка FanBoost | Status |
| `0x0766` | `ADDR_SUPPORT_BYTE2` / `Light_ChinaMode` | R/W | **[SHARED]** Бит 2 (`0x04`): EC RGB KB; Биты `0x10/0x20`: ChinaMode | RGB / Status |
| `0x0767` | `ADDR_TRIGGER_BYTE` | R/W | **[SHARED, RMW!]** Бит 2: FanBoost; Бит 5: RGBKB; Бит 6: RGBLogo; Бит 7: Welcome / EC Logo Mix | Toggles / RGB |
| `0x0768` | `ADDR_STAUTS_BYTE` | R | Бит 0: WinLock; Бит 2: FanBoost status | Status |
| `0x0769..0x076B` | `ADDR_AP_EC_LOGO_{R,G,B}` / `ADDR_RGBKB_LEVEL_{R,G,B}` | R/W | **[SHARED]** EC Logo RGB (`0..50` = `RGB/5.1`) или EC SingleZone KB | RGB |
| `0x076C..0x076E` | `ADDR_RGBKB_LEVEL_DEFAULT_{R,G,B}` | R | Дефолтные цвета EC SingleZone KB | RGB |
| `0x076F` | `ADDR_RGBKB_MUSIC_NO` | R/W | EC KB Music mode (`0xFE`/`0x00`) | RGB |
| `0x0771..0x0772` | `ADDR_ROMID` / `ADDR_ROMID2` | R | `0x0771 & 0x01`, `0x0772 & 0xFF` | Identification |
| `0x0782` | `ADDR_BIOS_OEM_BYTE2` / `Light_SetToChinaMode` | R/W | **[SHARED]** BIOS OEM 2; Бит 6 (`0x40`): ChinaMode fallback | Status / RGB |
| `0x0783..0x0785` | `ADDR_PL{1,2,4}_SETTING_VALUE` | R/W | Активные настройки CPU PL1 / PL2 / PL4 (Вт) | Power Limits |
| `0x0786` | `ADDR_TimAP_TccOffset_Setting` / `L1_PWM_DEFAULT_MYFAN3` | R/W | **[SHARED]** На RamFan1.5: CPU TCC Offset (°C) | Fans / Thermals |
| `0x0787` | `ADDR_TimAP_FanSwitchSpeedT100mSec` / `L2_PWM_DEFAULT_MYFAN3` | R/W | **[SHARED]** На RamFan1.5: скорость разгона (шаг 100 мс, дефолт `3` = 300 мс) | Fans |
| `0x0788..0x078B` | `ADDR_L3..5_PWM_DEFAULT_MYFAN3` / `MYFAN2` / `MYFAN3_GPU_SETTING` | R / R/W | **[SHARED]** Legacy MyFan2/3 PWM и настройка GPU (`0x078B`) | Fans |
| `0x078C` | `ADDR_AP_OEM_BYTE2` / `ADDR_AP_EC_LOGO_CONFIRM` / `SINGLEKBL_ENABLE` / `MYFAN2_L4` | R/W | **[4-WAY SHARED, RMW!]** Бит 4 (`0x10`): строб подтверждения EC Logo | Toggles / RGB |
| `0x078D` | `ADDR_L5_PWM_DEFAULT_MYFAN2` | R | Legacy MyFan2 L5 default PWM | Fans |
| `0x078E` | `ADDR_SUPPORT_BYTE6` | R | **[SHARED]** Бит 4 (`0x10`): EC Lightbar; **Бит 6 (`0x40`): RamFan1.5**; Бит 7: WKD | Status / Fans |
| `0x079E..0x07A0` | `ADDR_MYFANI_{MIN_SPEED,MIN_TEMP,EXTRA_SPEED}` | R/W | Параметры legacy MyFanI Office Adv | Fans |
| `0x07A3` | `ADDR_BIOS_OEM_BYTE3` | R | Флаги BIOS OEM 3 | Status |
| `0x07A4` | `ADDR_AP_BIOS_BYTE` | R/W | Бит 7 (`0x80`): поддержка Liquid Cooling | Liquid Cooling |
| `0x07A5..0x07A6` | `ADDR_AP_OEM_BYTE3..4` | R/W | `0x07A6` бит 3 (`0x08`): Touchpad LED | Toggles |
| `0x07A7..0x07AA` | `ADDR_BATTERYSAVER_{PL1,PL2,PL4,D}_DEFAULT_VALUE` | R | Дефолтные PL1/PL2/PL4/D режима Battery Saver | Power Limits |
| `0x07AB` | `ADDR_AP_EC_LOGO` / `ADDR_MyFanCCI_Mode_Index` | R/W | **[SHARED]** Биты `[7:5]`: яркость EC Logo (`0x00..0x80`) ИЛИ MyFanCCI index | RGB / Fans |
| `0x07AC` | `SmartBalance` | R/W | Бит 0 (`0x01`): поддержка; Бит 1 (`0x02`): вкл/выкл | Power |
| `0x07B0..0x07B2` | `ADDR_MyFanCCI_Mode_Profile1..3` | R/W | Профили legacy MyFanCCI | Fans |
| `0x07B9` | `ADDR_BATTERY_CHARGE_LIMIT_UP` | R/W | Верхний предел заряда АКБ (%) | Battery |
| `0x07C5` | `ADDR_AP_OEM_BYTE5` / `BatteryLogoEnable` | R/W | **[SHARED, RMW!]** Биты `[2:0]`: цвет Breathing EC Logo (`0..7`); Бит 6 (`0x40`): Battery Logo | RGB / Toggles |
| `0x07C6` | `ADDR_AP_OEM_BYTE6` | R/W | Флаги AP OEM 6 | Toggles |
| `0x07C7` | `ADDR_AP_OEM_BYTE7` / `LiquidCooling.CoolingModeECAddress` | R/W | **[SHARED]** Флаги AP OEM 7 / режим СЖО (Air vs Liquid) | Liquid Cooling |
| `0x07C8` | `ADDR_AP_OEM_BYTE8` | R/W | Бит 4 (`0x10`): Thermal Protect; Бит 5 (`0x20`): LC Fan Table | Fans / LC |
| `0x07CA` | `ADDR_BIOS_OEM_BYTE8` | R | Бит 0 (`0x01`): 6-bit BIOS Project ID; Бит 3 (`0x08`): Anti-OC | Identification |
| `0x07CC` | `ADDR_COMPLEX_POWER_STATUS` | R | Бит 0 (`0x01`): AC barrel; Биты `0x36`: USB-C PD status | Power |
| `0x07CD..0x07CE` | `GetPowerFromTypeC` | R | Мощность USB-C PD Порт 1 и Порт 2 (Вт, берётся `max`) | Power |
| `0x07D0` | `ADDR_BATTERY_CHARGE_LIMIT_DOWN` | R/W | Нижний порог заряда АКБ (%) | Battery |
| `0x07D1` | `AP_SSDTempr` | W | Температура SSD от ОС к EC (°C) | Thermals |
| `0x07D2` | `ADDR_ModuleID_GPU` | R | Биты `[4:0]`: GPU Module ID; `[6:0]`: DB2 (`0x16..0x18`) | Identification |
| `0x07D3` | `ADDR_ModuleID` | R | Бит 0: Module ID; Биты `[7:4]`: SKU (`0x30..0xB0` → 1..9) | Identification |
| `0x07D8..0x07DA` | `ADDR_{GAMING,OFFICE,TURBO}_TCC_OFFSET_DEFAULT_VALUE` | R | Дефолтные TCC Offset профилей (°C) | Thermals |
| `0x07E6..0x07E7` | `ADDR_LC_{FAN,PUMP}_VALUE` | R/W | Скорость вентилятора и помпы СЖО (Aquaris) | Liquid Cooling |
| `0x07E8` | `ADDR_EC_DEFAULT_MODE` | R/W | Дефолтный режим производительности EC | Toggles |
| `0x07F8` | `PowerLight_LEDPWM` | R/W | ШИМ-яркость индикатора кнопки питания | RGB |
| `0x07FB` | `ADDR_CHANGE_PORT_ID_WKD` | R/W | Регистр смены Port ID WKD | RGB |
| `0x0D00` | `ADDR_AP_OEM_SingleZone` | R/W | База SingleZone RGB | RGB |
| `0x0D45` | `GetOTASupport` | R | Бит 6 (`0x40`): поддержка OTA | Identification |
| `0x0D48` | `IsSupportLiquidCoolingHWOC` | R | `> 0 && != 0xFF`: поддержка LC HWOC | Liquid Cooling |
| `0x0D4B` | `GetGPUCoreFreqFromEC` | R | Текущая частота ядра GPU | Power Limits |
| `0x0D4C..0x0D4D` | `GetGPUMemFreqFromEC` | R | Частота памяти GPU: `((0xD4D & 0x7F) << 8) \| 0xD4C` | Power Limits |
| `0x0D4E` | `EC_Color_Calibration_Support` / `GetMicStructType` | R | `[3:0]`: калибровка цвета; `[7:6]`: тип микрофонного массива | Identification |
| `0x0D4F` | `ADDR_AP_MISCSWITCH2` | R/W | Прочие аппаратные переключатели 2 | Toggles |
| `0x0F00..0x0F5F` | `RamFan1/1p5` CPU/GPU Tables | R/W | CPU Up/Down/Duty (`0xF00..0xF2F`), GPU Up/Down (`0xF30..0xF4F`), GPU Duty (`0xF50..0xF5F`, 16B; `0x0F5D..0x0F5F` двойного назначения) | Fans |
| `0x0F5D..0x0F5F` | `RAMFAN1P5_TABLE_{STATUS1,STATUS2,CTRL}` | R/W | **[DUAL-USE, EC IT5571]** Слоты 13–15 GPU Duty (`0..100%` безопасно) И 3-байтный триггер `[0xFD, 0xC9, 0x01..0x07]` перезагрузки 96B ROM-таблицы из `0x6BB0` | Fans |
| `0x0F50..0x0FEF` | `RamFan2` F2/F3 Tables | R/W | Только для 3-вентиляторных платформ `RamFan2` (НЕ писать на `RamFan1.5`!) | Fans |

---

## 3.2 Обязательные правила предотвращения коллизий для `ucc-rusted`

1. **Всегда проверяйте `EC[0x078E] & 0x40` (`IsSupportRamFan1p5`)** перед любой записью в `0x0743..0x0746`, `0x0786..0x0787` и `0x0F00..0x0FEF`.
2. **Строгий Read-Modify-Write (RMW)** обязателен для `0x0727`, `0x0741`, `0x0767`, `0x078C`, `0x07C5`, `0x07C8`, `0x07AB`. Запись целого байта без маскирования сломает соседние аппаратные функции (e-shutter, heartbeat, FanBoost, Battery Logo).
3. **Не трогайте `0x0748..0x074B`**, если обнаружен USB HID `048D:7001`.

## 3.3 Уточнения битовых масок и RMW-регистров (`QA-верификация`)

- **Объём карты:** 153 именованных/базовых символа `Define.ECSpec` и `RamFan1p5_ECSpec`, покрывающих 375 уникальных байтов в диапазоне `0x0402..0x0FEF` (OEM-написания `[sic]` вроде `Maxinum`, `MAFAN`, `STAUTS` сохранены дословно для сопоставления с бинарниками).
- **Уточнённые биты и режимы доступа:**
  - `0x0741` — бит 3 (`0x08`) = `Enable_EC_OnkeyPressed`.
  - `0x0766` — доступ **`R/W`** (а не `R`): используется RMW `| 0x10` в `ScanCodeUpdatedBrightness`.
  - `0x0767` (`ADDR_TRIGGER_BYTE`, SHARED RMW) — бит 2 (`0x04` = `FanBoost`), бит 5 (`0x20` = `RGBKB`), бит 6 (`0x40` = `RGBLogo`), бит 7 (`0x80` = `SingleZone Rainbow / EC Logo Mix`).
  - `0x078C` (4-WAY SHARED RMW) — бит 0 (`0x01`), бит 1 (`0x02`), бит 4 (`0x10` = `ADDR_AP_EC_LOGO_CONFIRM`), биты `[7:5]` (`0xE0`).
  - `0x078E` — бит 5 (`0x20` = поддержка питания SingleZone KB), бит 6 (`0x40` = `IsSupportRamFan1p5`).
  - `0x07AB` (`[RMW!]`) — бит 0 (`0x01` = `isSupportECALogo`), биты `[7:5]` = яркость EC Logo (`0x00..0x80`).
  - `0x0D00` — бит 0 (`0x01`).
- **Дополнительные обязательные RMW-регистры (к правилу 2):** `0x0726` (`& 0xF7`), `0x0751` (`& 0x6F` при штатном выходе из UserMode), `0x0766` (`| 0x10`), `0x0782` (`| 0x40`), `0x07AC` (`& 0xFD`).
- **Коллизия `RamFan2` (`F2`):** таблица `RamFan2` начинается с **`0x0F50`** (а не `0x0F60`), что перекрывает `GPU Duty[0..15]` (`0x0F50..0x0F5F`) таблицы `RamFan1/1.5` — запрещено смешивать протоколы без проверки `EC[0x078E] & 0x40`.
