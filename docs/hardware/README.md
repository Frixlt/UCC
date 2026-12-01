# Справочная документация EC, ACPI, WMI и HID для платформ Uniwill (`UCC-Revorked`)

Clean-room спецификация аппаратных регистров, битовых полей, протоколов и аудита расхождений с кодовой базой `UCC-Revorked`, собранная по результатам кросс-сверки:
- 100%-ного дизассемблирования прошивки EC **`N133MRO62_ec_it5571_128k.bin`** (`EC 2.06.00.00`, `ECVER = 0x86`, `ITE EC-V14.6`), `ITE8850-PD`, VBIOS `98.03.5E.00.5C` и boardview **`X6AR5XXX V1.1.cad`** (`U27` IT5571VG-128) — см. [`ec_register_reference_n133mro62.md`](./ec_register_reference_n133mro62.md);
- живых замеров через `/dev/uwcc` на **MECHREVO YAOSHI Series-X6AR55xY** (`0x1A` / `IDY_7Y`, Intel Core Ultra 9 275HX + NVIDIA GeForce RTX 5080 Laptop GPU);
- официального драйвера ядра Linux [`drivers/platform/x86/uniwill/uniwill-acpi.c`](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-acpi.c) и [`uniwill-wmi.h`](https://raw.githubusercontent.com/torvalds/linux/master/drivers/platform/x86/uniwill/uniwill-wmi.h);
- документации и профилей [`open-uniwill-cc`](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Registers.ru.md) ([`Platforms.ru.md`](https://github.com/aspidovss/open-uniwill-cc/blob/main/docs/EC/Platforms.ru.md));
- профилей и протоколов [`MechControl-RE`](https://github.com/Liddo-kun/MechControl-RE/blob/main/Profiles/MECHREVO/IDY_7Y.json) ([`docs/architecture.md`](https://github.com/Liddo-kun/MechControl-RE/blob/main/docs/architecture.md)).

## Оглавление

| Документ | Область покрытия |
| --- | --- |
| [`ec_register_reference_n133mro62.md`](./ec_register_reference_n133mro62.md) | **Первоисточник (100% покрытие):** полный разбор 979 активных адресов `0x0400..0x18FF` в прошивке `N133MRO62` (`ECVER = 0x86`), дифф с `N118MRO24` (`0x59`), распиновка `U27` (`X6AR5XXX V1.1.cad`) и запретные зоны (`0x077E..0x077F`, `0x07FD..0x07FF`, `0x0800..0x0AFF`, `0x0F60..0x0FA0`). |
| [`UNIWILL_0X1A_REGISTERS.md`](./UNIWILL_0X1A_REGISTERS.md) | Оперативная сводка по `X6AR55xY` (`0x1A`), живые замеры (`123+ Вт`, `5133/5246 RPM`, `TCC 80 °C`), заводская таблица Turbo и переназначение кнопки `0x00B0`. |
| [`EC_01_POWER_AND_MODES.md`](./EC_01_POWER_AND_MODES.md) | Активация EC (`0x0706`/`0x0708`/`0x0709`/`0x0741` ACK), режимы `PMSC` (`0x0726`, `0x0727 CUME/PL4D`, `0x0751`), лимиты CPU (`PL1/PL2/PL4`, `PL4` x2, `TCC 0x0786/0x0463`, `Tau`, `0x0753/0x0754` VRM), лимиты GPU (`0x0743..0x0746`, `0x0788`/`0x07D5`, `SMRW`, `PWBT/PWDB/PWUP`). |
| [`EC_02_FANS_THERMAL_AND_COOLER.md`](./EC_02_FANS_THERMAL_AND_COOLER.md) | `RamFan 1.5` (`0x0F00..0x0F5F`, рукопожатие `0x0F5D..0x0F5F`), `RamFan 2` (`0x0F00..0x0FEF`), `CCI`, `0x07C5`/`0x07C6` (включая quirk `X6AR` bit 6 и Whisper Mode), `Fan Boost` (`0x0751 BIT(6)`), датчики/тахометры, СЖО (`0x07C7`/`0x07E6`/`0x07E7`). |
| [`EC_03_BATTERY_SWITCHES_MUX_WMI.md`](./EC_03_BATTERY_SWITCHES_MUX_WMI.md) | Пороги заряда (`0x07B9`/`0x07D0`), режимы защиты (`0x07A6`), Charge Hold, Type-C (`0x07CC`), телеметрия батареи/БП, переключатели (`Fn Lock 0x074E` vs `0x07A4`, `Win Lock`, USB Sleep, AC Auto Boot, Touchpad, Local Dimming), Display MUX (`MXDS`/`MXDM`) и полная таблица WMI-кодов. |
| [`EC_04_LIGHTING_AND_HID.md`](./EC_04_LIGHTING_AND_HID.md) | Полоса (`0x0748..0x074B`, `0x0767`/`0x0768`), логотип крышки (`0x0769..0x076B`, `0x07AB`, `0x078C`, `0x07C5 BIT(5)`), клавиатура ITE HID (`048D:600B`/`CE00`/`7000`/`7001`), `0x073C`/`0x0766`, `0x0741 BIT(3)` Reactive, и аудит `crates/ucc-lighting/`. |
| [`EC_05_CHASSIS_MATRIX_AND_AUDIT.md`](./EC_05_CHASSIS_MATRIX_AND_AUDIT.md) | Идентификация платформ (`0x0740` direct vs `<< 1`, `0x074C`, `0x07CA`, `0x0456`, `0x07D2`/`0x07D3`, `0x0782`, `0x078E`, `0x049F`), разграничение Intel `X6AR55xY` vs AMD `X6FR5xxY`, полный аудит `kernel/uwcc-rs/src/validation.rs` и приоритизированный список фиксов `UCC-Revorked`. |

## Ключевые пункты дорожной карты по итогам аудита

1. **Пользовательский лимит температуры CPU (`TCC` `0x0786` / `0x0463`):** `[Бэкенд Intel реализован]` `read_tcc_offset` / `set_tcc_offset` (`0..=40`) работают в `uwcc/mod.rs`; остаётся ветка AMD `direct` (`80..=120 °C`) и UI-слайдер в редакторе профиля.
2. **Живые лимиты EC на Dashboard (`M16.05`):** отображать актуальные `PL1/PL2/PL4`, действующий `TCC` (`0x0463`), `cTGP`/`DB` (`0x0788`/`0x07D5`) и активный режим `PMSC` (`Office / Gaming / Turbo / Custom`).
3. **Экспериментальные настройки — переназначение физической кнопки режима (`0x00B0`):** конфигурируемое действие в разделе *Experimental* при `0x0741 BIT(0)` (цикл профилей UCC включая `Custom`, быстрый переключатель или клавиша `uinput`).
4. **P0/P1 исправления по итогам аудитов прошивки `N133MRO62` и boardview (`hardening/v1.0-agent1`):** `[Выполнено]` единицы `1/8 Вт` в `PWBT`/`PWDB` (`UWCC_PWBT_MAX_WATTS = 2400`, `UWCC_PWDB_MAX_WATTS = 800`), атомарные RMW-маски `0x0751 => 0xF0`, `0x0767 => 0x11`, `0x078C => 0x10`, `0x07E8 => 0x20` (AC-тень `CUME`), потолок `val <= 200` для `0x1804`/`0x1809`, `0x0727` в `uwcc_ec_reg_affects_fan_cache()`, `MXDM == 0 -> -EOPNOTSUPP`, защита EEPROM `0x07B9` от лишних перезаписей, калибровка `ChassisProfile::intel_x6ar55xy()` (non-DDS, RTX 5080 `150/175 W`) и инвалидация кэша `StaticDeviceMetadata` в `nvml.rs`. Полный план реализации новых фич **v1.1** зафиксирован в [`../hardening/v1.0-agent1.md`](../hardening/v1.0-agent1.md) (раздел 7).
