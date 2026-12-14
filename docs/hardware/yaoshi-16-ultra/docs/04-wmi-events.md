# 4. Полная таблица WMI-событий и сканкодов (`AcpiTest_EventULong`)

Извлечено из `Define.ECSpec` (`entry_111_DefaultTool.exe` и `entry_018_GCUService.exe`) и нешифрованного IL обработчиков подсветки. Всего **80 записей** (79 уникальных байтов из-за алиаса `0xC7`).

---

## 4.1 Механизм доставки событий

- **WMI-запрос:** `root\wmi` → `SELECT * FROM AcpiTest_EventULong`.
- **Поле данных:** `SystemProperties["ULong"]` — приводится напрямую к 32-битному `int` **без битовых масок (`& 0xFF`) и без кодирования в старших байтах**.
- В `DefaultTool.exe` события складываются в `BlockingCollection<int>(128)` и рассылаются подписчикам через `ScanCodeBus.OnScanCode`.
- **Важно исключить:** в `Define.ECSpec` рядом лежат `OS_VK_CAPITAL (0x14)`, `OS_VK_NUMLOCK (0x90)`, `OS_VK_SCROLL (0x91)` — это Windows Virtual-Key коды, а НЕ WMI-сканкоды (они численно пересекаются с `OSD_BRIGHTNESSUP`, `OSD_CAMERAON`, `OSD_CAMERAOFF`).

---

## 4.2 Полная таблица сканкодов (`0x01..0xF0`)

| Hex | Dec | Имя константы | Поведение / Примечание |
| :---: | ---: | :--- | :--- |
| `0x01` | 1 | `OSD_CAPSLOCK` | Индикатор Caps Lock |
| `0x02` | 2 | `OSD_NUMLOCK` | Индикатор Num Lock |
| `0x03` | 3 | `OSD_SROLLOCK` | Индикатор Scroll Lock |
| `0x04` | 4 | `OSD_TPON` | Тачпад включён |
| `0x05` | 5 | `OSD_TPOFF` | Тачпад выключен |
| `0x06` | 6 | `OSD_SILENTON` | Тихий режим вкл |
| `0x07` | 7 | `OSD_SILENTOFF` | Тихий режим выкл |
| `0x08` | 8 | `OSD_WLANON` | Wi-Fi вкл *(восстановлено из `DefaultTool.exe`)* |
| `0x09` | 9 | `OSD_WLANOFF` | Wi-Fi выкл |
| `0x0A` | 10 | `OSD_WINMAXON` | WinMax вкл |
| `0x0B` | 11 | `OSD_WINMAXOFF` | WinMax выкл |
| `0x0C` | 12 | `OSD_BTON` | Bluetooth вкл |
| `0x0D` | 13 | `OSD_BTOFF` | Bluetooth выкл |
| `0x0E` | 14 | `OSD_RFON` | RF вкл |
| `0x0F` | 15 | `OSD_RFOFF` | RF выкл |
| `0x10` | 16 | `OSD_3GON` | WWAN/3G вкл |
| `0x11` | 17 | `OSD_3GOFF` | WWAN/3G выкл |
| `0x12` | 18 | `OSD_WEBCAMON` | Веб-камера вкл |
| `0x13` | 19 | `OSD_WEBCAMOFF` | Веб-камера выкл |
| `0x14` | 20 | `OSD_BRIGHTNESSUP` | Яркость экрана + |
| `0x15` | 21 | `OSD_BRIGHTNESSDOWN` | Яркость экрана − |
| `0x1A` | 26 | `OSD_RADIOON` | Радиомодули вкл |
| `0x1B` | 27 | `OSD_RADIOOFF` | Радиомодули выкл |
| `0x31` | 49 | `OSD_POWERSAVEON` | Энергосбережение вкл |
| `0x32` | 50 | `OSD_POWERSAVEOFF` | Энергосбережение выкл |
| `0x34` | 52 | `OSD_MENU` | Меню OSD |
| `0x35` | 53 | `OSD_MUTE` | Звук выкл (Mute) |
| `0x36` | 54 | `OSD_VOLUMEDOWN` | Громкость − |
| `0x37` | 55 | `OSD_VOLUMEUP` | Громкость + |
| `0x38` | 56 | `OSD_OSD_MENU_2` | Меню OSD 2 |
| `0x39` | 57 | `OSD_BREATH_LED_ON` | Дышащий индикатор вкл |
| `0x3A` | 58 | `OSD_BREATH_LED_OFF` | Дышащий индикатор выкл |
| `0x3B..0x3F` | 59..63 | `OSD_KB_LED_LEVEL0..4` | Уровни яркости SingleZone KB `0..4` |
| `0x40` | 64 | `OSD_WINKEY_LOCK` | Блокировка клавиши Win вкл |
| `0x41` | 65 | `OSD_WINKEY_UNLOCK` | Блокировка клавиши Win выкл |
| `0x42` | 66 | `OSD_MENU_JP` | Меню OSD (JP) |
| `0x90` | 144 | `OSD_CAMERAON` | Камера вкл |
| `0x91` | 145 | `OSD_CAMERAOFF` | Камера выкл |
| `0xA4` | 164 | `OSD_AIRPLANEMODE` | Режим «В самолёте» |
| `0xA5` | 165 | `WinKey_Update` | Обновление статуса WinKey |
| `0xA7` | 167 | `OSD_FANBOOST_UPDATE` | Обновление статуса FanBoost |
| `0xA9` | 169 | `OSD_LCD_SW` | Переключение дисплея |
| `0xAA` | 170 | `TimAP_MyFanOT` | Перегрев вентилятора (OT) |
| `0xAB` | 171 | `OSD_MyBat_ACUpdate` | Изменение статуса AC/АКБ |
| `0xAC` | 172 | `TimAP_MyBat_HPOff` | Отключение High Performance на АКБ |
| `0xAD` | 173 | `TimAP_ReleaseUSM` | Освобождение USM |
| `0xAE` | 174 | `OSD_Battery_Alert` | Предупреждение АКБ |
| `0xAF` | 175 | `TimAP_HaierLB_Sw` | **Переключатель питания лайтбара (On/Off)** |
| `0xB0` | 176 | `OSD_FanModeSwitch` | **Аппаратная кнопка смены режима производительности** |
| `0xB1` | 177 | *(IL unnamed)* | **Яркость клавиатуры −** (`clamp 0`) |
| `0xB2` | 178 | *(IL unnamed)* | **Яркость клавиатуры +** (`clamp 4`) |
| `0xB3` | 179 | `BacklightLevelChange` | Смена уровня подсветки |
| `0xB4` | 180 | `BacklightPowerChange` | Смена питания подсветки |
| `0xB6` | 182 | *(IL unnamed)* | Переключатель / welcome подсветки ChinaMode |
| `0xB7` | 183 | `TimAP_MicMute_Sw` | Отключение микрофона |
| `0xB8` | 184 | `OSD_FnChange` | Переключение Fn-Lock |
| `0xB9` | 185 | *(IL unnamed)* | **Циклическая яркость клавиатуры `(level + 1) % 5`** |
| `0xBA` | 186 | `CallAP` | Кнопка вызова ControlCenterX |
| `0xBB` | 187 | `TimAP_HighTemp` | Уведомление о высокой температуре |
| `0xBC` | 188 | `TimAP_WhisperUpdate` | Обновление WhisperMode |
| `0xC0` | 192 | `SC_SwitchOC` | Переключатель разгона (OC) |
| `0xC1` | 193 | `SC_PumpFanAuto` | Авто-режим помпы/вентилятора СЖО |
| `0xC2` | 194 | `TimAP_HWOCScanCode` | Сканкод аппаратного разгона |
| `0xC3` | 195 | `TimAP_LidClose` | Закрытие крышки |
| `0xC4` | 196 | `TimAP_LidOpen` | Открытие крышки |
| `0xC7` | 199 | `PDWarning_Event` / `TimAP_AC_Chg` | **Дублирующее значение!** Предупреждение USB-C PD / смена AC |
| `0xC8` | 200 | `SC_ThermalProtect` | Событие Thermal Protect |
| `0xC9` | 201 | `SC_CustomMode` | Переход в Custom Mode |
| `0xCB` | 203 | `PHxGPURule1` | Правило GPU PHx |
| `0xCD` | 205 | `TimAP_ELU_Fn2` | Доп. клавиша Fn2 |
| `0xCE` | 206 | `TimAP_ELU_Fn3` | Доп. клавиша Fn3 *(восстановлено из `DefaultTool.exe`)* |
| `0xCF` | 207 | `TimAP_NotifyEShutter` | Шторка камеры (E-Shutter) |
| `0xD0` | 208 | `TimAP_NotifyFlipScreen` | Поворот экрана |
| `0xD1` | 209 | `TimAP_DISPLAY_In` | Подключение дисплея |
| `0xF0` | 240 | *(IL unnamed)* | **Синхронизация яркости с прошивкой ITE** (опрос `0x88` + `50 мс`) |

---

## 4.3 Чистая заготовка enum для `wmi_events.rs` (`ucc-rusted`)

```rust
#[repr(u8)]
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub enum WmiScanCode {
    CapsLock = 0x01,
    NumLock = 0x02,
    ScrollLock = 0x03,
    TouchpadOn = 0x04,
    TouchpadOff = 0x05,
    SilentOn = 0x06,
    SilentOff = 0x07,
    WlanOn = 0x08,
    WlanOff = 0x09,
    WinMaxOn = 0x0A,
    WinMaxOff = 0x0B,
    BluetoothOn = 0x0C,
    BluetoothOff = 0x0D,
    RfOn = 0x0E,
    RfOff = 0x0F,
    WwanOn = 0x10,
    WwanOff = 0x11,
    WebcamOn = 0x12,
    WebcamOff = 0x13,
    BrightnessUp = 0x14,
    BrightnessDown = 0x15,
    RadioOn = 0x1A,
    RadioOff = 0x1B,
    PowerSaveOn = 0x31,
    PowerSaveOff = 0x32,
    OsdMenu = 0x34,
    VolumeMute = 0x35,
    VolumeDown = 0x36,
    VolumeUp = 0x37,
    OsdMenu2 = 0x38,
    BreathLedOn = 0x39,
    BreathLedOff = 0x3A,
    KbLedLevel0 = 0x3B,
    KbLedLevel1 = 0x3C,
    KbLedLevel2 = 0x3D,
    KbLedLevel3 = 0x3E,
    KbLedLevel4 = 0x3F,
    WinKeyLock = 0x40,
    WinKeyUnlock = 0x41,
    OsdMenuJp = 0x42,
    CameraOn = 0x90,
    CameraOff = 0x91,
    AirplaneMode = 0xA4,
    WinKeyUpdate = 0xA5,
    FanBoostUpdate = 0xA7,
    LcdSwitch = 0xA9,
    FanOverTemp = 0xAA,
    BatteryAcUpdate = 0xAB,
    BatteryHpOff = 0xAC,
    ReleaseUsm = 0xAD,
    BatteryAlert = 0xAE,
    LightbarToggle = 0xAF,
    FanModeSwitch = 0xB0,
    KbBrightnessDown = 0xB1,
    KbBrightnessUp = 0xB2,
    BacklightLevelChange = 0xB3,
    BacklightPowerChange = 0xB4,
    ChinaModeLightToggle = 0xB6,
    MicMuteToggle = 0xB7,
    FnLockChange = 0xB8,
    KbBrightnessCycle = 0xB9,
    CallControlCenter = 0xBA,
    HighTempAlert = 0xBB,
    WhisperUpdate = 0xBC,
    SwitchOc = 0xC0,
    PumpFanAuto = 0xC1,
    HardwareOc = 0xC2,
    LidClose = 0xC3,
    LidOpen = 0xC4,
    PdWarningOrAcChange = 0xC7,
    ThermalProtect = 0xC8,
    CustomMode = 0xC9,
    PhxGpuRule1 = 0xCB,
    EluFn2 = 0xCD,
    EluFn3 = 0xCE,
    EShutterNotify = 0xCF,
    FlipScreenNotify = 0xD0,
    DisplayIn = 0xD1,
    IteFirmwareBrightnessSync = 0xF0,
}
```

## 4.4 Безопасное декодирование `TryFrom<u32>`, дисамбигуация `0xC7` и роутинг Linux (`QA-верификация`)

1. **Запрет `raw as u8`:** ядро Linux и WMI возвращают 32-битный `u32`. Всегда проверяйте `raw <= 0xFF` в `TryFrom<u32>`, чтобы старшие байты не маскировались в валидные сканкоды.
2. **Дисамбигуация `0xC7` (`PdWarningOrAcChange`):** при получении `0xC7` сравните текущее состояние сетевого адаптера (`EC[0x07CC]`, `EC[0x0490]`, `EC[0x07CD..0x07CE]`) с кешированным (и учитывайте парное событие `0xAB` `OSD_MyBat_ACUpdate`): если статус AC изменился — трактуйте как смену питания, иначе — как предупреждение USB-C PD (`PDWarning`).
3. **Таблица роутинга Linux (`evdev` / D-Bus) для `ucc-rusted` (без дублирования событий ядра):**

| Коды | Источник в Linux | Рекомендуемое действие `ucc-rusted` |
| :--- | :--- | :--- |
| `0x01..0x03`, `0x14..0x15`, `0x35..0x37`, `0xC3..0xC4` | Уже транслируются ядром (`i8042` / `acpi-video` / `hid`) | **Не инжектировать** повторно в `uinput`/`evdev` (только обновлять OSD/телеметрию) |
| `0xB0` (Mode / Fan key) | Только WMI | Обрабатывать по фронту (**Edge**), переключать профиль питания / отправлять D-Bus сигнал |
| `0xAA`, `0xBB`, `0xC8` (Thermal / Overheat / Safety) | Только WMI | Канал **Safety** (приоритетный): логирование, уведомление пользователя, сброс ручного разгона |
| `0xAB`, `0xC7` (AC / USB-C PD) | WMI + `power_supply` | Перечитать `0x049F` / `0x07CC..0x07CE` и синхронизировать лимиты мощности |

```rust
impl TryFrom<u32> for WmiScanCode {
    type Error = u32;
    fn try_from(raw: u32) -> Result<Self, Self::Error> {
        if raw > 0xFF {
            return Err(raw);
        }
        Self::from_u8(raw as u8).ok_or(raw)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn os_vk_codes_never_collide_with_wmi_enum() {
        // 0x14 (Capslock), 0x90 (Numlock), 0x91 (ScrollLock) — Win32 OS_VK_*, не WMI-коды
        assert!(WmiScanCode::try_from(0x100).is_err());
        assert_ne!(WmiScanCode::try_from(0x14).ok().map(|c| format!("{c:?}")), Some("OsVkCapsLock".into()));
    }
}
```
