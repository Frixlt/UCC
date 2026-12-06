# Драйвер ядра `uwcc-rs` (`/dev/uwcc`, `ADR-05` / `M14`, `v1.1.3`)

Техническая спецификация модуля ядра `uwcc-rs` (Rust-for-Linux 7.3+, `GPL-2.0-only`), поставляемого в `kernel/uwcc-rs/` в рамках этапа `M14` (`ADR-05`). Актуализировано по состоянию релиза `v1.1.3`.

## 1. Архитектура и лицензионные границы

Модуль `uwcc_rs.ko` разделён на две изолированные части:

1. **Ядро драйвера на Rust (`kernel/uwcc-rs/src/uwcc_rs.rs`, `validation.rs`, `validation_gen.rs`, `ring_buffer.rs`)**:
   - жизненный цикл модуля (`kernel::Module`, `module!`) и состояние драйвера `DRIVER_STATE`, защищённое `!Send StateGuard` поверх IRQ-безопасного `spinlock_t` (с write-once публикацией `DRIVER_INFO` до `UWCC_READY`);
   - экспортируемые `extern "C"` обработчики валидации и диспетчеризации `ioctl`, а также операций кольцевого буфера WMI (`push`/`pop`/`has_data`);
   - строгая fail-closed проверка адресов EC, диапазонов, длины буферов (`SMRW`), параметров `PWUP`/`GPU_POWER`/`MUX_SET`, нулевого `_pad`, режима дескриптора (`FMODE_WRITE`) и привилегий `CAP_SYS_ADMIN`;
   - неблокирующий кольцевой буфер WMI-событий фиксированной ёмкости (`64` записи) с монотонными метками времени (`CLOCK_MONOTONIC`).
   - Модули `ring_buffer.rs` и `validation.rs` не зависят от `std` (`no_std`) и тестируются на хосте отдельно от дерева ядра (`rustc --edition 2021 --test`).
2. **Минимальный C FFI-шим (`kernel/uwcc-rs/src/acpi_shim.c`, `acpi_shim.h`)**:
   - регистрирует символьное устройство `/dev/uwcc` (`struct miscdevice`) с полным набором `struct file_operations` (`.open`, `.unlocked_ioctl`, `.compat_ioctl`, `.read`, `.poll`), делегируя валидацию, диспетчеризацию и работу с очередью событий в Rust;
   - оборачивает вызовы Linux 7.3+, не имеющие стабильных безопасных Rust-обёрток в ядре: `acpi_evaluate_integer` / `acpi_evaluate_object` для устройства ACPI `INOU0000` (`ECRR`, `ECRW`, `SMRW`, `PWUP`, `PWBT`, `PWDB`) и Display MUX (`MXDS`, `MXDM`), современный `struct wmi_driver` (`wmi_driver_register` / `wmi_driver_unregister`) и `hwmon_device_register_with_info`;
   - сериализует обращения к EC через `mutex` (`uwcc_ec_lock`), защищает состояние драйвера через `spinlock_t` (`uwcc_state_lock`) и ускоряет чтение `hwmon` за счёт кэша (`uwcc_cache_lock`, иерархия `uwcc_ec_lock -> uwcc_cache_lock`) с оппортунистическим tear-free обновлением `FAN0`/`FAN1` (`uwcc_fan_rpm_seq`, окно `50 мс`) и сбросом на записях вентиляторов, восстановлении авто-режима и PM resume.

**Лицензия и clean-room:** все файлы в `kernel/uwcc-rs/` распространяются под лицензией `GPL-2.0-only` (UAPI-заголовок с `WITH Linux-syscall-note`). Реализация выполнена по открытой спецификации ACPI `INOU0000` и HID-протоколов ITE без проприетарных или OEM-компонентов.

## 2. UAPI ABI (`/dev/uwcc`)

Контракт между модулем ядра и userspace (`UwccBackend`) зафиксирован в `kernel/uwcc-rs/include/uapi/uwcc.h`.

- **Устройство:** `/dev/uwcc` (`misc` device, имя `"uwcc"`).
- **Magic:** `'U'` (`0x55`).
- **Версия API:** `UWCC_API_VERSION = 1`.
- **Ключевые константы:** `UWCC_SMRW_MAX_LEN = 64`, `UWCC_SMRW_TABLE_LIMIT = 0x0100`, `UWCC_WMI_RING_CAPACITY = 64`, `UWCC_PWUP_MAX_LEVEL = 7`, `UWCC_PWBT_MAX_WATTS = 2400` (`300` Вт в единицах `1/8` Вт), `UWCC_PWDB_MAX_WATTS = 800` (`100` Вт в единицах `1/8` Вт), `UWCC_DEADMAN_MIN_MS = 5000`, `UWCC_DEADMAN_MAX_MS = 30000`, `UWCC_DEADMAN_DEFAULT_MS = 15000`, `UWCC_HB_CLAIM = 1 << 0`.

### 2.1. Структуры ABI

| Структура | Размер (байт) | Поля и назначение |
|---|---|---|
| `struct uwcc_ec_reg` | `4` | `__u16 addr; __u8 val; __u8 _pad;` — чтение/запись одного регистра EC (`_pad` обязан быть `0`) |
| `struct uwcc_smrw` | `68` | `__u16 offset; __u16 len; __u8 data[64];` — чтение заводской таблицы пределов ACPI `SMRW` (`1 <= len <= 64`, `offset + len <= 0x0100`) |
| `struct uwcc_pwup` | `8` | `__u32 enable; __u32 level;` — управление режимом повышенной мощности для СЖО (`enable == 0` требует `level == 0`; `enable == 1` требует `level in 1..=7`) |
| `struct uwcc_info` | `16` | `__u32 api_version; __u32 project_id; __u32 ec_version; __u32 flags;` — версия ABI, идентификатор шасси (например, `0x1A`), версия EC (`0`, если недоступна), битовая маска возможностей (`UWCC_FLAG_*`) |
| `struct uwcc_wmi_event` | `16` | `__u64 timestamp_ns; __u32 code; __u32 payload;` — запись события WMI для `read()` (монотонное время `ktime_get_ns()`) |
| `struct uwcc_gpu_power` | `8` | `__u32 op; __u32 value;` — лимиты мощности NVIDIA NPCF в единицах `1/8` Вт (`op = 1` `UWCC_GPU_POWER_OP_BASE_TGP` / `PWBT` `0..=2400` [0..=300 Вт]; `op = 2` `UWCC_GPU_POWER_OP_DYNAMIC_BOOST` / `PWDB` `0..=800` [0..=100 Вт], `0` сбрасывает `DBAC=1`) |
| `struct uwcc_mux_state` | `8` | `__u32 active_gpu; __u32 boot_mode;` — состояние и BIOS-режим Display MUX (`MXDS`/`MXDM`: `active_gpu` `0=unknown/1=iGPU/2=dGPU`, `boot_mode` `0=unknown/1=iGPU-only/2=dGPU-only/3=MSHybrid/4=Dynamic`; для `UWCC_IOC_MUX_SET` требуется `active_gpu == 0`, `boot_mode in 1..=4`) |
| `struct uwcc_heartbeat` | `24` | `__u64 seq; __u64 owner_generation; __u32 timeout_ms; __u32 flags;` — dead-man switch (`seq` строго возрастает; при `UWCC_HB_CLAIM` передаётся `owner_generation = 0`, ядро выдаёт монотонный токен `>= 1` через `_IOWR`; `timeout_ms`: `0` = `15000` мс или `5000..=30000` мс) |

Биты `uwcc_info.flags`:
- `UWCC_FLAG_HAS_EC` (`1 << 0`) — доступен ACPI `INOU0000` (`ECRR`);
- `UWCC_FLAG_HAS_SMRW` (`1 << 1`) — доступен метод `SMRW`;
- `UWCC_FLAG_HAS_PWUP` (`1 << 2`) — доступен метод `PWUP`;
- `UWCC_FLAG_HAS_WMI_EVENTS` (`1 << 3`) — зарегистрирован обработчик WMI-уведомлений;
- `UWCC_FLAG_HAS_HWMON` (`1 << 4`) — зарегистрировано устройство `/sys/class/hwmon/hwmonX`;
- `UWCC_FLAG_HAS_PWBT` (`1 << 5`) — доступен метод `PWBT` (NVIDIA Base TGP);
- `UWCC_FLAG_HAS_PWDB` (`1 << 6`) — доступен метод `PWDB` (NVIDIA Dynamic Boost);
- `UWCC_FLAG_HAS_MUX` (`1 << 7`) — обнаружено устройство Display MUX (`MXDS` и `MXDM`);
- `UWCC_FLAG_GPU_POWER_EIGHTH_WATTS` (`1 << 8`) — `UWCC_IOC_GPU_POWER` принимает значения `PWBT`/`PWDB` в единицах `1/8` Вт;
- `UWCC_FLAG_HAS_DEADMAN` (`1 << 9`) — унаследованный write-only (`_IOW`) флаг dead-man switch (заменён C03);
- `UWCC_FLAG_HAS_DEADMAN_TOKEN` (`1 << 10`) — C03 read/write (`_IOWR`) dead-man switch с монотонным токеном аренды, выдаваемым ядром.

### 2.2. Команды `ioctl`

| Макрос | Кодировка | Права доступа | Назначение |
|---|---|---|---|
| `UWCC_IOC_GET_INFO` | `_IOR('U', 0x01, struct uwcc_info)` | Чтение `/dev/uwcc` | Получение версии API, `project_id`, `ec_version` и флагов возможностей |
| `UWCC_IOC_EC_READ` | `_IOWR('U', 0x02, struct uwcc_ec_reg)` | Чтение `/dev/uwcc` | Чтение 1 байта EC (`0x0400..=0x18FF`) через `ECRR` |
| `UWCC_IOC_EC_WRITE` | `_IOW('U', 0x03, struct uwcc_ec_reg)` | `FMODE_WRITE` + `CAP_SYS_ADMIN` | Запись 1 байта EC через `ECRW` строго по белому списку разрешённых адресов |
| `UWCC_IOC_SMRW` | `_IOWR('U', 0x04, struct uwcc_smrw)` | Чтение `/dev/uwcc` | Чтение до 64 байт таблицы заводских пределов `SMRW` |
| `UWCC_IOC_PWUP` | `_IOW('U', 0x05, struct uwcc_pwup)` | `FMODE_WRITE` + `CAP_SYS_ADMIN` | Вызов метода `PWUP(enable, level)` (`0/0` или `1/1..=7`) |
| `UWCC_IOC_GPU_POWER` | `_IOW('U', 0x06, struct uwcc_gpu_power)` | `FMODE_WRITE` + `CAP_SYS_ADMIN` | Вызов `PWBT` (`0..=2400`) или `PWDB` (`0..=800`) в единицах `1/8` Вт (флаг `UWCC_FLAG_GPU_POWER_EIGHTH_WATTS = 1 << 8`) |
| `UWCC_IOC_MUX_GET` | `_IOR('U', 0x07, struct uwcc_mux_state)` | Чтение `/dev/uwcc` | Чтение активного GPU (`MXDS(0)`) и BIOS-режима MUX (`MXDM(0)`) |
| `UWCC_IOC_MUX_SET` | `_IOW('U', 0x08, struct uwcc_mux_state)` | `FMODE_WRITE` + `CAP_SYS_ADMIN` | Запись BIOS-режима MUX на следующую загрузку (`MXDM(1..=4)`, `active_gpu == 0`) |
| `UWCC_IOC_HEARTBEAT` | `_IOWR('U', 0x09, struct uwcc_heartbeat)` | `FMODE_WRITE` + `CAP_SYS_ADMIN` | Захват (`UWCC_HB_CLAIM`, выдача `owner_generation`) и продление таймера ядерного dead-man switch (`5000..=30000` мс) |

### 2.3. Белый список записи EC и обработка ошибок

Перед передачей вызова в `acpi_shim.c` модуль `validation.rs` применяет fail-closed фильтрацию:

- Разрешённые адреса записи: `0x0706`, `0x0708`, `0x0709` (активация Custom mode), `0x0726`/`0x0727` (`PMSC`/`CUME`), `0x0741` (`AP_OEM`), `0x0743..=0x0746` (`cTGP`/`DB`, включая `DB_MAX_TGP`), `0x0748..=0x074B` (Lightbar AC и RGB), `0x074E` (`Fn Lock`), `0x0751`/`0x0752` (ручной режим вентиляторов/`Fan Boost`/`PERF_MODE`), `0x0767` (USB sleep charging / триггер), `0x0769..=0x076B` (RGB логотипа крышки), `0x0783..=0x0787` (`PL1`/`PL2`/`PL4`, `TCC`, `FAN_SWITCH_SPEED`), `0x078C` (commit логотипа крышки), `0x07A6` (профиль тока зарядки батареи), `0x07AB` (яркость логотипа), `0x07B9`/`0x07CC`/`0x07D0` (пороги и приоритет зарядки), `0x07C5..=0x07C7` (`OEM_BYTE5`/`AP_OEM_6`/статус СЖО), `0x07E2..=0x07E5` (Lightbar от батареи), `0x07E8` (`CUSTOM_MODE_AC_SHADOW`), `0x0F00..=0x0F5F` (таблицы `RamFan 1.5` и рукопожатие `0x0F5D..=0x0F5F`), `0x1804` и `0x1809` (legacy-скважность вентиляторов).
- Для 16 битовых регистров ядро применяет атомарный RMW по `ec_write_mask()` под `uwcc_ec_lock`: `0x0726` (`0x88`), `0x0727` (`0x40`), `0x0741` (`0x0D`), `0x0743` (`0x07`), `0x074E` (`0x10`), `0x0751` (`0xF0`), `0x0767` (`0x11`), `0x078C` (`0x10`), `0x07A6` (`0x30`), `0x07AB` (`0xE1`), `0x07B9` (`0x7F`), `0x07C5` (`0xE0`), `0x07C6` (`0x07`), `0x07C7` (`0x02`), `0x07CC` (`0x80`), `0x07E8` (`0x20`). Для `0x07B9 BIT(7)` (`CHARGE_CTRL_REACHED`, маска `0x80`) и `0x07C5 BIT(4)` (отключение тепловой защиты вентиляторов, маска `0x10`) выполняется принудительный сброс через `ec_write_clear_mask()`.
- Запись в датчики (`0x043E`, `0x044F`, `0x0464`/`0x0465`, `0x046C`/`0x046D`), регистр идентификации шасси (`0x0740` `EC_ADDR_PROJECT_ID`), read-only PWM/возможности/ROMID (`0x075B`/`0x075C`, `0x0765`/`0x0766`, `0x0768`, `0x0770..=0x077D`), запрещённые регистры (`0x0782` и др.) и опасные регистры VRM/BIOS/OEM (`0x0753`, `0x0762`, `0x07A4`, `0x07A5`) отклоняется с `-EACCES`.
- Адреса вне `0x0400..=0x18FF` и выход `SMRW` за пределы таблицы (`offset + len > 0x0100`) отклоняются с `-ERANGE`.
- Отсутствие `FMODE_WRITE` или `CAP_SYS_ADMIN` для `EC_WRITE`, `PWUP`, `GPU_POWER`, `MUX_SET` и `UWCC_IOC_HEARTBEAT` отклоняется с `-EPERM`.
- Невалидная длина `SMRW` (`0` или `> 64`), ненулевой `_pad` в `EC_READ`/`EC_WRITE`, запрещённые значения EC (`0x07A6` с `(val & 0x30) == 0x30`, `0x07B9` вне `0 | 20..=100`, `0x1804`/`0x1809` `> 200`) или невалидные параметры `PWUP`/`GPU_POWER`/`MUX_SET` отклоняются с `-EINVAL`.

### 2.4. Поток WMI-событий (`read()` / `poll()`)

- Уведомления WMI (GUID `ABBC0F72-8EA1-11D1-00A0-C90629100000`) помещаются в кольцевой буфер на `64` записи; при переполнении вытесняется самая старая запись с инкрементом счётчика `dropped`.
- `read()` возвращает кратные `sizeof(struct uwcc_wmi_event)` (`16` байт) записи; при пустом буфере блокируется (`wait_event_interruptible`, `-ERESTARTSYS` при сигнале) либо возвращает `-EAGAIN` при `O_NONBLOCK`.
- `poll()` регистрирует очередь ожидания и возвращает `EPOLLIN | EPOLLRDNORM` при наличии непрочитанных событий.

## 3. Карта нативного `hwmon` и изоляция `D3cold`

Модуль регистрирует устройство `uwcc` в `/sys/class/hwmon/hwmonX` (режим `0444`, только чтение):

| Атрибут `hwmon` | Метка (`*_label`) | Регистры EC | Преобразование и единицы |
|---|---|---|---|
| `fan1_input` | `CPU Fan` | `0x0464` (MSB), `0x0465` (LSB) | `((u16)hi << 8) \| lo`, реальные RPM (`0xFFFF` -> `-ENODATA`) |
| `fan2_input` | `GPU Fan` | `0x046C` (MSB), `0x046D` (LSB) | `((u16)hi << 8) \| lo`, реальные RPM (`0xFFFF` -> `-ENODATA`) |
| `pwm1` | — | `0x075B` | Шкала Uniwill `0..=200` -> стандартная `hwmon` `0..=255` (`(raw * 255 + 100) / 200`) |
| `pwm2` | — | `0x075C` | Шкала Uniwill `0..=200` -> стандартная `hwmon` `0..=255` (`(raw * 255 + 100) / 200`) |
| `temp1_input` | `CPU (EC)` | `0x043E` | `raw * 1000` м°C (`0` или `> 150` -> `-ENODATA`) |
| `temp2_input` | `GPU (EC)` | `0x044F` | `raw * 1000` м°C (`0` или `> 150` -> `-ENODATA`) |

**Инвариант `D3cold` (`ADR-04` / `ADR-05`):** чтение `temp2_input` выполняется исключительно из регистра EC `0x044F` через ACPI `ECRR`. Драйвер не обращается к PCI-конфигурации NVIDIA RTX, NVML или `drm`, поэтому опрос `sensors`, `btop`, `MangoHud` или `Waybar` не выводит дискретную GPU из состояния `D3cold` (`suspended`). При параллельном опросе `/dev/uwcc` и `hwmon` оппортунистический tear-free кэш (`uwcc_fan_rpm_seq`, окно `50 мс`) переиспользует свежие байты EC без лишних транзакций `ECRR`.

## 4. Сборка и установка DKMS (Linux 7.3+, `CONFIG_RUST=y`)

### 4.1. Требования к целевому ядру и конфигурация DKMS

- Ядро Linux `7.3+` с заголовками (`linux-cachyos-headers` или аналогичный пакет `headers`).
- Включённая опция `CONFIG_RUST=y` (проверка: `zgrep '^CONFIG_RUST=y' /proc/config.gz` или `grep '^CONFIG_RUST=y' /lib/modules/$(uname -r)/build/.config`); в `kernel/uwcc-rs/dkms.conf` задано `BUILD_EXCLUSIVE_CONFIG="CONFIG_RUST"`.
- Присутствие ACPI-устройства `/sys/bus/acpi/devices/INOU0000:00`.
- Инструментарий сборки ядра: `dkms`, `make`, компилятор C (поддерживается `LLVM=1`) и `rustc`/`bindgen`, соответствующие сборке ядра.
- Параметры `kernel/uwcc-rs/dkms.conf`: `PACKAGE_NAME="uwcc-rs"`, `PACKAGE_VERSION="1.1.3"`, `AUTOINSTALL="yes"`, `BUILT_MODULE_NAME[0]="uwcc_rs"`, `DEST_MODULE_LOCATION[0]="/updates/dkms"`.

### 4.2. Локальная сборка модуля

```bash
cd kernel/uwcc-rs
make KDIR=/lib/modules/$(uname -r)/build
sudo make KDIR=/lib/modules/$(uname -r)/build install
```

### 4.3. Установка через Arch Linux `PKGBUILD` (`uwcc-dkms`)

Пакет `uwcc-dkms` (`pkgver=1.1.3`, `_dkms_ver=1.1.3`, `pkgrel=1`, `provides=('uwcc-driver')`, `depends=('dkms' 'rust' 'rust-bindgen')`) конфликтует с `tuxedo-drivers`, `tuxedo-drivers-dkms`, `tuxedo-drivers-mechrevo-dkms` и `tuxedo-drivers-mechrevo-cachyos`, устанавливает исходники DKMS в `/usr/src/uwcc-rs-1.1.3/`, UAPI-заголовок в `/usr/include/uwcc/uwcc.h`, правила udev в `/usr/lib/udev/rules.d/99-uwcc.rules`, blacklist модулей `tuxedo-drivers` в `/usr/lib/modprobe.d/uwcc-blacklist-tuxedo.conf` и автозагрузку в `/usr/lib/modules-load.d/uwcc_rs.conf`. Скрипт `uwcc-dkms.install` автоматически выполняет `udevadm control --reload-rules` и `udevadm trigger` для `misc/uwcc` и `hidraw` на этапах `post_install`, `post_upgrade` и `post_remove` (при активном systemd):

```bash
cd kernel/uwcc-rs/packaging/arch
makepkg -si
```

После установки и перезагрузки (или ручной загрузки модуля):

```bash
sudo modprobe uwcc_rs
ls -l /dev/uwcc
sensors | grep -A 8 uwcc
```

### 4.4. Правила `udev` и `modprobe`

- `kernel/uwcc-rs/udev/99-uwcc.rules`:
  - `/dev/uwcc` (`ACTION=="add|change", KERNEL=="uwcc", SUBSYSTEM=="misc", OWNER="root", GROUP="root", MODE="0600", TAG+="systemd"`);
  - `hidraw`-устройства подсветки ITE (`ACTION=="add|change", SUBSYSTEM=="hidraw", SUBSYSTEMS=="usb", OWNER="root", GROUP="root", MODE="0600"`):
    - `048d:600b` — per-key RGB-клавиатура ITE 8291r3 (`048D:600B`);
    - `048d:ce00` — RGB-клавиатура ITE 8291r3 / 4-зонная (`048D:CE00`);
    - `048d:7001` — передняя полоса Lightbar 4-zone + Zone 3 логотип (`048D:7001`);
    - `048d:7000` — Lightbar + логотип крышки (`048D:7000`).
- `kernel/uwcc-rs/modprobe/uwcc-blacklist-tuxedo.conf`: блокирует загрузку `tuxedo_io`, `uniwill_wmi`, `tuxedo_keyboard`, `tuxedo_nb02_nvidia_power_ctrl`, `ite_8291` и `ite_8291_lb`.

## 5. Процедура чистого отката на `tuxedo-drivers-dkms` + `TuxedoIoBackend`

Модули `uwcc_rs` и `tuxedo-drivers` взаимоисключающие и не должны загружаться одновременно. Для полного возврата на стек `M0–M13`:

```bash
# 1. Остановить демон управления
sudo systemctl stop uccd.service

# 2. Выгрузить uwcc_rs и удалить пакет uwcc-dkms (удаляет modprobe blacklist и 99-uwcc.rules)
sudo modprobe -r uwcc_rs || true
sudo pacman -Rns uwcc-dkms

# 3. Установить tuxedo-drivers-dkms обратно (если был удалён)
sudo pacman -S tuxedo-drivers-dkms

# 4. Обновить initramfs и правила udev, загрузить модули tuxedo-drivers
sudo mkinitcpio -P
sudo udevadm control --reload-rules && sudo udevadm trigger
sudo modprobe tuxedo_io uniwill_wmi tuxedo_keyboard ite_8291 ite_8291_lb

# 5. Запустить демон (автодетект выберет TuxedoIoBackend по /dev/tuxedo_io)
sudo systemctl start uccd.service
```

Проверка отката:
- `/dev/uwcc` отсутствует, `lsmod | grep uwcc_rs` пуст;
- `/dev/tuxedo_io` присутствует, `ucc-cli status` работает через `TuxedoIoBackend`.

## 6. Чек-лист аппаратной приёмки `M14.9` — MECHREVO YAOSHI X6AR55xY (`0x1A`)

| # | Проверка | Критерий приёмки |
|---|---|---|
| 1 | Сборка DKMS и загрузка модуля | `dkms status` показывает `uwcc-rs/1.1.3, installed`; `dmesg` содержит строку инициализации `project_id=0x1a` без `BUG`/`WARNING` |
| 2 | Устройство `/dev/uwcc` и `UWCC_IOC_GET_INFO` | Права `0600 root:root`; `api_version == 1`, `project_id == 0x1A`, выставлены флаги `HAS_EC` и `HAS_HWMON` |
| 3 | Валидация границ и прав | Непривилегированный `EC_WRITE`/`PWUP`/`GPU_POWER`/`MUX_SET` возвращает `EPERM`; запись в `0x043E`/`0x044F`/`0x0464` возвращает `EACCES`; `SMRW` с `len=0`/`len=65` и `PWUP(1, 0)` возвращают `EINVAL` |
| 4 | Нативный `hwmon` (`sensors` / `btop`) | Присутствуют `fan1_input`, `fan2_input` (реальные RPM), `pwm1`, `pwm2`, `temp1_input`, `temp2_input` |
| 5 | Сохранение `D3cold` NVIDIA RTX | При простое `/sys/bus/pci/devices/<rtx_bdf>/power/runtime_status` остаётся `suspended` во время многократного опроса `sensors` и `hwmon` |
| 6 | Таблица `SMRW`, `PL1`/`PL2`/`PL4`, CPU `TCC` | `UWCC_IOC_SMRW` возвращает ненулевые заводские лимиты; запись `PL1`/`PL2`/`PL4` и `TCC` подтверждается чтением EC |
| 7 | `RamFan 1.5` и аварийный возврат авто-режима | 16-точечные кривые (`0xF00–0xF5C`, `CUME`/`UFME`) и `Fan Boost` применяются; останов `uccd` и `ucc-hardware --fan-auto` возвращают firmware auto |
| 8 | Внешняя СЖО `LCT22002` и `PWUP` | `UWCC_IOC_PWUP` переключает уровень мощности СЖО (`1..=7`); `PumpVoltage::V12` (`1`) остаётся заблокированным |
| 9 | Прямой `hidraw` подсветки (`048D:600B`, `048D:CE00`, `048D:7001`, `048D:7000`) | Права `0600 root:root` из `99-uwcc.rules`; клавиатура сохраняет калибровку (`LCtrl=0`, `LShift=21`, `Enter=56`); работают Lightbar, логотип крышки с координацией EC-шины `0x0748` и 5 анимаций без `ite_8291*` |
| 10 | Зарядка, EC-переключатели и USB-камера | Применяются пороги/режимы заряда, Fn Lock, Win Lock, USB sleep charging и отключение комбинированной USB RGB+IR веб-камеры |
| 11 | WMI-события (`read()`/`poll()`), крышка и sleep/resume | Нажатия Fn-клавиш доставляются в `/dev/uwcc` с монотонными метками; переходы suspend/resume не ломают EC/hwmon/BLE |
| 12 | Чистый откат (`M14.8`) | Процедура из раздела 5 восстанавливает `tuxedo-drivers-dkms` + `TuxedoIoBackend` без остаточных конфликтов модулей |
