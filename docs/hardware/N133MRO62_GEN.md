# Generated Hardware Register & Limits Reference: UNIWILL N133MRO62 (IT5571)

> **Auto-generated** by `tools/ucc-spec-gen` from `specs/hardware/uniwill/n133mro62.toml` (schema `1.0.0` | evidence floor `E4`). Do not edit manually.

## 1. Protocol & Hardware Limits

| Constant | Value |
| :--- | :--- |
| `EC_READ_ADDR_MIN..=EC_READ_ADDR_MAX` | `0x0400..=0x18FF` |
| `UWCC_SMRW_MAX_LEN` / `UWCC_SMRW_TABLE_LIMIT` | `64` / `0x0100` |
| `UWCC_PWUP_MAX_LEVEL` | `7` |
| `UWCC_GPU_POWER_OP_BASE_TGP` / `UWCC_GPU_POWER_OP_DYNAMIC_BOOST` | `1` / `2` |
| `UWCC_PWBT_MAX_WATTS` / `UWCC_PWDB_MAX_WATTS` (1/8 W) | `2400` / `800` |
| `UWCC_FAN_DUTY_MAX_RAW` | `200` |
| `UWCC_MUX_MODE_MIN..=UWCC_MUX_MODE_MAX` | `1..=4` |
| `UWCC_DEADMAN_MIN_MS` / `DEFAULT` / `MAX` | `5000` / `15000` / `30000` ms |
| `UWCC_HB_CLAIM` | `1` |
| `UWCC_DEADMAN_MAX_GEN_JUMP` | `1000000` |

## 2. Writable EC Register Allowlist

| Address Range | Manual Fan | Evidence | Description |
| :--- | :---: | :---: | :--- |
| `0x0706` | `false` | `E5` | Uniwill 0x1A CUSTOM_MODE latch |
| `0x0708..=0x0709` | `false` | `E5` | Uniwill 0x1A EC activation init registers |
| `0x0726..=0x0727` | `false` | `E6` | Custom power mode control (0x0726) and CUME enable (0x0727) |
| `0x0741` | `false` | `E6` | AP_OEM manual control latch |
| `0x0743..=0x0746` | `false` | `E6` | cTGP and Dynamic Boost control registers (incl. DB_MAX_TGP) |
| `0x074E` | `false` | `E5` | Fn Lock register (RMW BIT(4)) |
| `0x0751` | `true` | `E6` | Manual fan boost (BIT(6), dead-man gated per F-14) and performance control (BIT(7,5,4) UFME/HIGH/TBME) |
| `0x0752` | `false` | `E5` | Performance profile control (excludes dangerous 0x0753 VRM limit) |
| `0x0767` | `false` | `E5` | USB sleep charging, Touchpad toggle, and WinLock trigger |
| `0x0769..=0x076B` | `false` | `E5` | Lid logo RGB registers |
| `0x0783..=0x0785` | `false` | `E6` | Upstream Uniwill TDP limits (PL1/PL2/PL4) |
| `0x0786` | `false` | `E5` | TCC/fan default (0x0786) |
| `0x0787` | `true` | `E5` | FAN_SWITCH_SPEED (0x0787) |
| `0x078C` | `false` | `E5` | Lid logo EC commit trigger |
| `0x07A6` | `false` | `E6` | Battery charging mode (preserves BIT(6) EC inhibit, BIT(3) touchpad LED, BIT(1), and BIT(0) SCI 0xB0) |
| `0x07AB` | `false` | `E5` | Lid logo brightness and existence latch |
| `0x07B9` | `false` | `E6` | Battery charge threshold CHARGE_CTRL (force-clears BIT(7)) |
| `0x07C5` | `false` | `E6` | OEM byte 5 (force-clears BIT(4) thermal safety disable) |
| `0x07C6` | `true` | `E6` | AP_OEM_6 RamFan 1.5 curve latch and whisper level |
| `0x07C7` | `false` | `E5` | Liquid-cooler status LC_CONNECTED (preserves RO BIT(4..2) OC level) |
| `0x07CC` | `false` | `E5` | USB-C power priority CHARGE_PRIO |
| `0x07E8` | `false` | `E5` | AC-replug shadow of CUME (RMW BIT(5)) |
| `0x07F4..=0x07F6` | `false` | `E5` | Battery storage drain countdown timer (0x07F4..=0x07F5) and target percent (0x07F6) |
| `0x0F00..=0x0F5F` | `true` | `E6` | RamFan 1.5 96-byte 16-point CPU/GPU curve tables and factory handshake |
| `0x1804` | `true` | `E6` | Legacy Uniwill CPU fan PWM duty register (IT5571 DCR2) |
| `0x1809` | `true` | `E6` | Legacy Uniwill GPU fan PWM duty register (IT5571 DCR7) |

## 3. Atomic RMW Masks & Force-Clear Bits

| Address | `write_mask` | `force_clear_mask` | `forbidden_bits` | Evidence | Notes |
| :--- | :---: | :---: | :---: | :---: | :--- |
| `0x0726` | `0x88` | `0x00` | `0x70` | `E6` | ONLY BIT(7) Custom mode + BIT(3) AC auto-boot; preserve bits 4..6 thermal protection |
| `0x0727` | `0x40` | `0x00` | `0x80` | `E6` | ONLY BIT(6) CUME; strictly preserve BIT(7) PL4D and all other bits |
| `0x0741` | `0x0D` | `0x00` | `0x20` | `E6` | BIT(0) AP_EXIST, BIT(2) ACK, BIT(3) reactive kbd; preserve BIT(5) FAN_ABNORMAL |
| `0x0743` | `0x07` | `0x00` | `0xF8` | `E6` | ONLY BIT(2..0) cTGP/DB enable flags |
| `0x074E` | `0x10` | `0x00` | `0xEF` | `E5` | ONLY BIT(4) Fn Lock |
| `0x0751` | `0xF0` | `0x00` | `0x0F` | `E6` | ONLY BIT(7..4) UFME/BOOST/HIGH/TBME; preserve BIT(3..0) |
| `0x0767` | `0x13` | `0x00` | `0xEC` | `E5` | ONLY BIT(4) USB Sleep Charging + BIT(1) Touchpad toggle + BIT(0) WinLock trigger |
| `0x078C` | `0x10` | `0x00` | `0xEF` | `E5` | ONLY BIT(4) lid logo commit trigger |
| `0x07A6` | `0x30` | `0x00` | `0x4B` | `E6` | ONLY BIT(5..4) battery charging profile; preserve BIT(6) EC inhibit, BIT(3) touchpad LED, BIT(1), and BIT(0) SCI 0xB0 |
| `0x07AB` | `0xE1` | `0x00` | `0x1E` | `E5` | BIT(7..5) lid logo brightness + BIT(0) logo exists |
| `0x07B9` | `0x7F` | `0x80` | `0x80` | `E6` | Allow bits 6..0 charge threshold; force-clear BIT(7) CHARGE_CTRL_REACHED |
| `0x07C5` | `0xE0` | `0x10` | `0x10` | `E6` | ONLY BIT(7..5); force-clear BIT(4) fan thermal safety disable |
| `0x07C6` | `0x07` | `0x00` | `0x58` | `E6` | ONLY BIT(2) fan-curve latch + BIT(1..0) whisper level; preserve BIT(6) X6AR power button and BIT(4..3) |
| `0x07C7` | `0x02` | `0x00` | `0x1C` | `E5` | ONLY BIT(1) LC_CONNECTED; preserve RO BIT(4..2) OC power level |
| `0x07CC` | `0x80` | `0x00` | `0x7F` | `E5` | ONLY BIT(7) USB-C power priority |
| `0x07E8` | `0x20` | `0x00` | `0xDF` | `E5` | ONLY BIT(5) AC-replug shadow of CUME |

## 4. Safe Auto-Fan Reset Rules

| Address | `clear_mask` | Evidence | Notes |
| :--- | :---: | :---: | :--- |
| `0x0751` | `0xF0` | `E6` | Clearing all writable control bits 0xF0 is a full safe auto-fan reset; F-14 dead-man restore clears only BIT(6) (0x40) to preserve non-boost performance-profile bits |
| `0x0786` | `0xFF` | `E5` | Resetting TCC offset 0x0786 to 0x00 is always safe without an active dead-man lease |
| `0x0787` | `0xFF` | `E5` | Resetting FAN_SWITCH_SPEED 0x0787 to 0x00 restores EC auto fan switching safely |
| `0x07C6` | `0x07` | `E6` | Clearing custom RamFan curve latch and whisper bits 0x07 restores EC auto fan control safely |

## 5. Explicitly Forbidden / Read-Only Registers

| Address Range | Evidence | Reason |
| :--- | :---: | :--- |
| `0x043E` | `E6` | Read-only CPU temperature sensor |
| `0x044F` | `E6` | Read-only GPU temperature sensor |
| `0x0454` | `E6` | Read-only EC firmware version high byte (UWCC_EC_REG_EC_VER_HI) |
| `0x0464..=0x0465` | `E6` | Read-only CPU fan tachometer RPM registers |
| `0x046C..=0x046D` | `E6` | Read-only GPU fan tachometer RPM registers |
| `0x047D` | `E6` | Read-only EC firmware version low byte (UWCC_EC_REG_EC_VER_LO) |
| `0x0740` | `E6` | Read-only EC_ADDR_PROJECT_ID chassis identity |
| `0x0748..=0x074B` | `E5` | Inactive on N133MRO62 (X6AR55xY): 0 firmware references (legacy lightbar AC/RGB) |
| `0x0753` | `E6` | Dangerous VRM limit register |
| `0x0759..=0x075A` | `E6` | Dangerous direct fan PWM override bypassing thermal curve |
| `0x075B..=0x075C` | `E6` | Read-only PWM readback registers |
| `0x0762` | `E5` | Dangerous OEM/BIOS control register |
| `0x0765..=0x0766` | `E6` | Read-only capability masks SUPPORT_1/2 |
| `0x0768` | `E5` | Read-only SWITCH_STATUS register |
| `0x0770..=0x077D` | `E6` | Read-only EC ROMID string |
| `0x077E..=0x077F` | `E6` | Dangerous N133MRO62 EC flash/reset hazard zone |
| `0x0780` | `E6` | Dangerous N133MRO62 EC reset/control register |
| `0x0781` | `E6` | Dangerous N133MRO62 ecBypassLimits power and fan override register |
| `0x07A4..=0x07A5` | `E6` | Dangerous RO BIOS (0x07A4) and OEM_3 (0x07A5) registers |
| `0x07C3` | `E6` | Read-only OEM and platform brand identifier |
| `0x07D0` | `E5` | Inactive on N133MRO62 (X6AR55xY): 0 firmware references (legacy CHARGE_LIMIT_DOWN) |
| `0x07E2..=0x07E5` | `E5` | Inactive on N133MRO62 (X6AR55xY): 0 firmware references (legacy battery lightbar) |
| `0x07F8` | `E6` | Dangerous N133MRO62 direct PWM5 override register |
| `0x07FD..=0x07FF` | `E6` | Dangerous N133MRO62 EC flash/reset magic registers |
| `0x0800..=0x0AFF` | `E6` | Dangerous N133MRO62 internal EC XRAM (PL1/PL2 rails, SMBus/WMI FIFO, Keil C51 overlay) |
| `0x0DFF` | `E6` | Dangerous N133MRO62 OEM configuration flash-commit trigger |
| `0x0F60..=0x0FA0` | `E6` | Dangerous N133MRO62 EC I2C Master TX/RX buffer and slave address region |
