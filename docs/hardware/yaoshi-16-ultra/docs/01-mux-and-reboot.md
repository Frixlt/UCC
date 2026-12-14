# 1. Полный механизм переключения MUX, `SSDT25` (`PS8461E`) и `AMW0`

> Верифицировано по `DSDT.dsl`, `SSDT25` (`OEM ID "NvDDS"`, `"NvDDSN20"`), `ControlCenterX 5.56.60.45` и живому дампу `efivars` на **MECHREVO YAOSHI 16 Ultra (`X6AR55xY`, BIOS `N.1.33MRO62`, EC `2.06` / `ECVER=0x86`)**.

На платформе `X6AR55xY` работают **три уровня управления GPU и Display MUX**:
1. **BIOS / UEFI MUX (`SSDT25` `MXDM` → AMI SW SMI `0xB8` + `OemMagicVariable.OemDisplayMode`)** — переключает режим загрузки (`1=iGPU_only`, `2=dGPU_only`, `4=Intel_Dynamic / DDS`). Требует перезагрузки / холодного сброса.
2. **Dynamic Display Switch / Advanced Optimus (`SSDT25` `MXDS` → чип `PS8461E`)** — аппаратное переключение линий eDP на лету через GPIO `0x0014040A` без перезагрузки (в режиме `DPMF == 4`).
3. **Runtime Hot-Swap iGPU-only (`\_SB.AMW0` `SAC1=0x0300` → `EC0.IGPS`)** — программно-аппаратное отключение/включение dGPU на лету с ACPI Eject / Bus Check (`RP09.PXSX`).

---

## 1.1 Аппаратный Display MUX в `SSDT25` (`\_SB.PC00.RP09.PXSX.LCD0`)

- **Контроллер мультиплексора:** Parade **`PS8461E`** (`MMID = 0x00010003`).
- **Наличие `AcpiODM_Demo`:** на BIOS `N.1.33MRO62` отдельного WMI-класса `AcpiODM_Demo` в DSDT/SSDT **нет** — переключение BIOS MUX идёт через `MXDM` (`SSMP = 0xB8`) и `OemMagicVariable`.

| Метод ACPI (`LCD0`) | Аргумент | Точное действие в `SSDT25` | Назначение |
| :--- | :--- | :--- | :--- |
| **`MXDS(arg)`** | `(arg & 0xF) == 0` | Читает `PGPI.GGOV(0x0014040A)`: `0 → 1` (iGPU), `1 → 2` (dGPU) | Чтение текущего состояния аппаратного MUX `PS8461E` |
| **`MXDS(arg)`** | `(arg & 0xF) == 1` | Пишет `PGPI.SGOV(0x0014040A, (arg & 0x10) ? 1 : 0)` и `EC0.BLSC = (arg & 0x10) ? 1 : 0` | Переключение `PS8461E` + подсветки (`BLSC`) на лету (DDS) |
| **`MXDM(arg)`** | `(arg & 7) == 0` | `Return(DPMF)` | Чтение текущего BIOS Display Mode (`1=iGPU, 2=dGPU, 4=Dynamic`) |
| **`MXDM(arg)`** | `(arg & 7) ∈ 1..4` | **`SDMF = arg & 7; SSMP = 0xB8`** (AMI SW SMI `0xB8`), `Return(1)` | **Запись нового режима BIOS MUX** (вызывает SMI-обработчик BIOS) |
| **`LRST(arg)`** | `0` / `1` / `2` | GPIO `0x00140406`: `0` = read, `1` = low, `2` = high | Управление линией сброса eDP-панели (`LCD Reset`) |

---

## 1.2 Полный диспетчер `\_SB.AMW0` (`PNP0C14`, `WMBC` Arg1=4 → `OEMG(AC00)`)

Буфер `AC00` (`Buffer(0x28)`):
- `SAC0` = `DWORD@0` (`SA00..SA03`, младшие 32 бита `UInt64 Data`)
- `SAC1` = `DWORD@4` (`SA04..SA07`, старшие 32 бита `UInt64 Data`)
- `SAC2` = `DWORD@8`

### Подсистема Runtime iGPU-only (`SAC1 == 0x0300`, активна при `IGPM == 1`)

| `UInt64 Data` (`GetSetULong`) | Метод в DSDT | Точная последовательность ACPI / EC |
| :--- | :--- | :--- |
| **`0x0000_0300_0000_0001`** | `EC0.IGPS(1)` | `Notify(RP09.PXSX, 0x03)` (Eject) → ожидание `_PSC == 0x03` → `IGPU = 1` → сброс `BLSC = 0` (если `DPMF == 4 && BLSC == 1`) → `Notify(RP09, 0)` (Bus Check) |
| **`0x0000_0300_0000_0000`** | `EC0.IGPS(0)` | `IGPU = 0` → `BLSC = 1` (если `DPMF == 4 && BLSC == 0`) → `Notify(RP09, 0)` + `Notify(RP09.PXSX, 0)` |
| **`0x0000_0300_0000_0002`** | `EC0.DGPS()` | Возвращает `0x55`, если `RP09.PXP._STA() == 0` (dGPU отключена), иначе `0xAA` |
| **`0x0000_0300_0000_0003`** | Support check | Возвращает `0x55` (поддерживается) |

### Прочие ветки `AMW0.OEMG` (верифицировано по `DSDT.dsl`)

| `SAC1` | `SA00` | Действие в DSDT | Возврат / Назначение |
| :---: | :---: | :--- | :--- |
| `0x0000` / `0x0001` | — | `WKBC(SA00, SA01, SA02, SA03)` | Запись в EC RAM |
| `0x0100` | — | `RKBC(SA00, SA01)` | Чтение из EC RAM |
| `0x0200` | `SA00` | `SCMD(SA00)` | `Return(SAC0)` |
| `0x0400` | — | `Return(MTJM)` | Чтение `MTJM` |
| `0x0500` | `0x01` / `0x02` | `INOU.CTAF(0/1)` (`CSTM=0/1; EC0.PMSF()`) | `0xAA` / `0xBB` (CPU/GPU Combine Run OFF/ON) |
| `0x0500` | `0x03`, `0x08` | — | `Return(0x55)` |
| `0x0500` | `0x09\|0x0A\|0x0C` | `EC0.PMSF()` | Обновление флагов питания EC |
| `0x0500` | `0x0D` / `0x0E` | `PGPI.SGOV(0x0016108C, 0 / 1)` | Управление GPIO `0x0016108C` |
| `0x0500` | `0x10` / `0x11` | `FMFG = 0 / 1` | `0xBB` / `0xAA` |
| `0x0500` | `0x13` | `EC0.GFID ∈ {0x16,0x17,0x18} && MOID == 0x20` | `0x55` / `0xAA` |
| `0x0500` | `0x14` / `0x15` | `INOU.GAMM(1/0)` (`GATM=1/0; EC0.PMSF()`) | `0xBB` / `0xAA` (Game Mode Combine) |
| **`0x0500`** | **`0x16`** | **`HIOD == 0 ? 0x55 : 0xAA`** | **LCD Overdrive: проверка поддержки (`WMIIsSupport_LCD_OD`)** |
| **`0x0500`** | **`0x17`** | **`PGPI.SGOV(0x00161081, SPPN == 0 ? 1 : 0)`** | **LCD Overdrive: ВКЛ (`WMILCD_OD_ON`)** |
| **`0x0500`** | **`0x18`** | **`PGPI.SGOV(0x00161081, SPPN == 0 ? 0 : 1)`** | **LCD Overdrive: ВЫКЛ (`WMILCD_OD_OFF`)** |
| `0x0500` | `0x19` | `PC02.HDAS.SSID ∈ {0x30C71D05, 0x30C81D05, 0x30CB1D05, 0x30CC1D05}` (**инвертированный bool:** `0xAA` = совпало, `0x55` = нет) | `0xAA` / `0x55` |
| `0x0500` | `0x21..0x26` | Константы | `0xAA`, `0x00`, `0x96` (150), `0xC8` (200), `0xDC` (220), `0x0104` (260) |

*(Прочие `PNP0C14` в DSDT — только `WFDE` `_UID="DSarDev"` и `WFTE` `_UID="TestDev"`, к Control Center отношения не имеют.)*

---

## 1.3 Коды режимов `OemDisplayMode` / `DPMF` (`X6AR55xY` = Intel-платформа)

Живой дамп `OemMagicVariable` (`+0x62 = 0x04`) подтвердил **Intel-кодировку** (`Define.DGgpuDirectConnectionMode`):
- `0x01` — `Intel_iGPU_only`
- `0x02` — `Intel_dGPU_only`
- `0x04` — `Intel_Dynamic` (Advanced Optimus / DDS — текущее состояние на вашем `X6AR55xY`)

---

## 1.4 Последовательность OEM UI и почему обычный `reboot` в Linux не применяет MUX

В `CCUWinUI.dll` (`<RestartDialog_PrimaryButtonClick>d__22`) при переходе в **dGPU-only**:
1. Сброс runtime iGPU-only в UI → `DGPU_DIRECT_CONNECT_TOGGLE_ON (0x34)` → **`IGPU_ONLY_CONNECT_RB_OFF (0x53)`** (`AMW0` `0x30000000000`, `EC0.IGPS(0)`) → повторный `0x34` → `Task.Delay(800)` → `shutdown /r /t 0`.

### Причины сбоя warm reboot на Linux и решение для `ucc-rusted`
1. **AMI SW SMI `0xB8` (`MXDM`) vs запись только в EC:** без вызова `\_SB.PC00.RP09.PXSX.LCD0.MXDM(mode)` (или обновления `OemDisplayMode` `+0x62` в `OemMagicVariable`) прошивка на следующем POST не видит смену конфигурации `DPMF` и не переинициализирует PCIe Root Port `RP09` и `PS8461E`.
2. **Warm Reset (`0xCF9=0x06` / `EfiResetWarm`) vs Cold Reset (`0xCF9=0x0E`):** при warm reset сохраняются защёлки PCH/EC.
3. **Защёлкнутый `IGPU=1` в EC:** перед переходом в `dGPU-only` обязательно вызвать `GetSetULong(0x0000_0300_0000_0000)` (`EC0.IGPS(0)`).

### Рекомендуемый алгоритм для `ucc-rusted` (Linux)
1. При переходе в dGPU-only: выполнить WMI `AMW0` `GetSetULong(0x0000_0300_0000_0000)` (`EC0.IGPS(0)`).
2. Вызвать ACPI `\_SB.PC00.RP09.PXSX.LCD0.MXDM(mode)` (`1`, `2` или `4`) — это выставит `SDMF` и вызовет AMI SW SMI `0xB8` (либо обновить `OemDisplayMode` `+0x62` в `OemMagicVariable`).
3. Выждать `>= 800 мс` и выполнить **холодный сброс**:
   ```bash
   echo efi | sudo tee /sys/kernel/reboot/type
echo cold | sudo tee /sys/kernel/reboot/mode
   sudo systemctl reboot
   ```
   *(или добавить `reboot=efi,cold` в параметры ядра).*

## 1.5 Обязательные ограничения, приоритеты и полярности (`QA-верификация`)

1. **Запрещённое значение `3` в `MXDM`:** на Intel-платформе `X6AR55xY` допустимы строго `1` (`MSHybrid`), `2` (`dGPU-only`) и `4` (`Intel_Dynamic`). Передача `3` (AMD-код) запрещена.
2. **Приоритет `MXDM` vs `efivarfs`:** сначала вызывайте `MXDM(mode)` (SW SMI `0xB8`), затем проверяйте/синхронизируйте `OemMagicVariable +0x62`. Прямой `efivarfs` RMW используется как fallback, когда `SSDT25` отсутствует (например, при выходе из `iGPU-only`) или при активном Kernel Lockdown (когда `acpi_call` заблокирован).
3. **Сопутствующие флаги UEFI NVRAM:** перед переключением проверяйте `OemDgpuPresent == 0x01`; учитывайте роль флагов `OemMagicDoor` и `OemEdpReset` (см. `docs/02-uefi-nvram.md`).
4. **Запрет записи в `MXDS` / `LRST` из userspace:** вызывайте `MXDS(0)` и `LRST(0)` **строго read-only**. Запись `MXDS(0x01/0x11)` или `LRST(1/2)` при активном Linux DRM/KMS разорвёт eDP-линк.
5. **Сброс `EC0.IGPS(0)` перед переключением:** сбрасывайте runtime `iGPU-only` (`SAC1=0x0300, SA00=0x00`) перед переходом как в **`dGPU-only (2)`**, так и в **`Intel_Dynamic (4)`**.
6. **Ловушки полярности в `AMW0.OEMG` (`SAC1=0x0500`):**
   - `0x13` и `0x16` (`WMIIsSupport_LCD_OD`): `0x55` = `true`, `0xAA` = `false`.
   - `0x19` (`HDAS.SSID`): **инвертировано** — `0xAA` = `true`, `0x55` = `false`.
   - `CTAF`: `0x01` = OFF (`0xAA`), `0x02` = ON (`0xBB`).
   - `GAMM`: **обратный порядок** — `0x14` = ON (`0xBB`), `0x15` = OFF (`0xAA`).
   - `FMFG`: `0x10` (`FMFG=0` → `0xBB`), `0x11` (`FMFG=1` → `0xAA`).
   - `0x26` возвращает `0x0104` (`260`) — **нельзя усекать ответ `OEMG` до `u8`** (минимум `u16`/`u32`).
   - `0x0D`/`0x0E` (GPIO `0x0016108C`): физическое назначение не верифицировано — изолировать за диагностическим raw API.
   - `0x17`/`0x18` (LCD Overdrive, GPIO `0x00161081`): полярность `SPPN` вшита в DSDT, аппаратного getter нет — демон обязан кешировать состояние и повторно применять его после S3/S0ix.

## 1.6 Референсный Rust API для `ucc-rusted` (`mux.rs`, `amw0.rs`, `lcd_od.rs`)

```rust
// --- amw0.rs (фрагмент транспорта и типобезопасного клиента) ---
pub const AC00_LEN: usize = 40;
pub const WMBC_METHOD_OEMG: u32 = 4;
pub const SAC1_EC_WRITE: u32 = 0x0000;
pub const SAC1_EC_READ: u32 = 0x0100;
pub const SAC1_IGPU_RUNTIME: u32 = 0x0300;
pub const SAC1_OEM: u32 = 0x0500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ac00Buffer(pub [u8; AC00_LEN]);

impl Ac00Buffer {
    pub const fn new(sac1: u32, sac0: u32) -> Self {
        let mut buf = [0u8; AC00_LEN];
        let b0 = sac0.to_le_bytes();
        let b1 = sac1.to_le_bytes();
        buf[0] = b0[0]; buf[1] = b0[1]; buf[2] = b0[2]; buf[3] = b0[3];
        buf[4] = b1[0]; buf[5] = b1[1]; buf[6] = b1[2]; buf[7] = b1[3];
        Self(buf)
    }
}

pub trait WmiTransport {
    fn eval_oemg(&self, input: Ac00Buffer) -> Result<u32, std::io::Error>;
}

// --- lcd_od.rs (обёртка с кешем состояния для S3/S0ix resume) ---
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LcdOdState { Unknown, Disabled, Enabled }

pub struct LcdOverdrive<'a, T: WmiTransport> {
    transport: &'a T,
    supported: Option<bool>,
    state: LcdOdState,
}

impl<'a, T: WmiTransport> LcdOverdrive<'a, T> {
    pub fn new(transport: &'a T) -> Self {
        Self { transport, supported: None, state: LcdOdState::Unknown }
    }
    pub fn is_supported(&mut self) -> Result<bool, std::io::Error> {
        if let Some(v) = self.supported { return Ok(v); }
        let ok = self.transport.eval_oemg(Ac00Buffer::new(SAC1_OEM, 0x16))? == 0x55;
        self.supported = Some(ok);
        Ok(ok)
    }
    pub fn set_enabled(&mut self, enable: bool) -> Result<bool, std::io::Error> {
        if !self.is_supported()? { return Ok(false); }
        let cmd = if enable { 0x17 } else { 0x18 };
        let _ = self.transport.eval_oemg(Ac00Buffer::new(SAC1_OEM, cmd))?;
        self.state = if enable { LcdOdState::Enabled } else { LcdOdState::Disabled };
        Ok(true)
    }
    pub fn reapply_after_resume(&mut self) -> Result<(), std::io::Error> {
        match self.state {
            LcdOdState::Enabled => { let _ = self.set_enabled(true)?; }
            LcdOdState::Disabled => { let _ = self.set_enabled(false)?; }
            LcdOdState::Unknown => {}
        }
        Ok(())
    }
}

// --- mux.rs (валидация режимов Intel X6AR55xY) ---
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum IntelDisplayMode {
    MsHybrid = 1,
    DgpuOnly = 2,
    IntelDynamic = 4, // 3 (AMD) строго запрещено!
}
```
