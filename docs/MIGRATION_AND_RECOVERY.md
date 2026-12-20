# Миграция, совместимость конфигурации и аварийное восстановление

[Сборка и упаковка](BUILDING.md) · [Проверки и тестирование](TESTING.md)

Документ описывает подготовку резервных копий перед обновлением, переход с `frixit-control-center` / C++ UCC и TUXEDO Control Center (TCC) на `ucc-rusted` (`v1.2.0-rc.2`), обратимую миграцию схемы `settings.json` (`v1.0 ↔ v1.2`), механизмы атомарной записи и восстановления повреждённой конфигурации, аварийный сброс оборудования и полный откат к прежнему пакету.

## 1. Предмиграционный чек-лист резервного копирования

Выполните все шаги до установки или обновления пакета `ucc-rusted`. Каталоги резервных копий должны создаваться с правами `0700`, а файлы конфигурации и дампы — с правами `0600`.

```bash
# 1. Создать защищённый приватный каталог резервной копии (0700)
BACKUP_DIR="/root/ucc-pre-migration-$(date +%Y%m%d-%H%M%S)"
sudo install -d -m 0700 "$BACKUP_DIR"

# 2. Сохранить системную конфигурацию и резервные копии с правами 0600 (если существуют)
for f in /etc/ucc/settings /etc/ucc/settings.bak /etc/ucc/settings.backup /etc/ucc/aquaris.json; do
  if [ -f "$f" ] && [ ! -L "$f" ]; then
    sudo install -m 0600 "$f" "$BACKUP_DIR/$(basename "$f")"
  fi
done

# 3. Зафиксировать контрольные суммы SHA-256
sudo sha256sum "$BACKUP_DIR"/* | sudo tee "$BACKUP_DIR/SHA256SUMS" >/dev/null
sudo chmod 0600 "$BACKUP_DIR/SHA256SUMS"

# 4. Зафиксировать состояние systemd-юнитов
{
  echo "=== is-enabled ==="
  for u in uccd.service uccd-sleep.service uccd-pre-sleep.service tccd.service tuxedo-power.service; do
    printf '%s: %s\n' "$u" "$(systemctl is-enabled "$u" 2>&1 || true)"
  done
  echo "=== is-active ==="
  for u in uccd.service uccd-sleep.service tccd.service tuxedo-power.service; do
    printf '%s: %s\n' "$u" "$(systemctl is-active "$u" 2>&1 || true)"
  done
} | sudo tee "$BACKUP_DIR/systemd-state.txt" >/dev/null
sudo chmod 0600 "$BACKUP_DIR/systemd-state.txt"
```

### Сохранение архива старого пакета для отката

- **Arch Linux:** скопируйте установленный пакет из кеша pacman:
  ```bash
  sudo cp -v /var/cache/pacman/pkg/frixit-control-center-*.pkg.tar.zst "$BACKUP_DIR/" 2>/dev/null || true
  sudo cp -v /var/cache/pacman/pkg/uniwill-control-center-*.pkg.tar.zst "$BACKUP_DIR/" 2>/dev/null || true
  ```
- **Debian / Ubuntu:** сохраните предыдущий `.deb` из `/var/cache/apt/archives/` или каталога сборки `dist/` в `$BACKUP_DIR/`.
- **Fedora / RPM:** сохраните предыдущий `.rpm` из `dist/rpmbuild/RPMS/` или локального кеша `dnf` в `$BACKUP_DIR/`.

---

## 2. Обновление с `frixit-control-center` / C++ UCC и импорт из TCC

### Переход с `frixit-control-center` или legacy C++ UCC

1. Остановите конкурирующие контроллеры (если активны):
   ```bash
   sudo systemctl disable --now tccd.service tuxedo-power.service 2>/dev/null || true
   ```
2. Установите новый пакет:
   - **Arch Linux:** `PKGBUILD` объявляет `provides=("uniwill-control-center=$epoch:$pkgver" "frixit-control-center=$epoch:$pkgver")`, `conflicts=('uniwill-control-center' 'uniwill-control-center-mechrevo' 'frixit-control-center')`, `replaces=('frixit-control-center')`.
     ```bash
     sudo pacman -U ./ucc-rusted-*.pkg.tar.zst
     ```
     Скрипт `ucc.install` автоматически выполняет:
     - в `pre_upgrade`: `ucc_preserve_settings` создаёт приватный каталог `/var/lib/ucc/package-upgrade` (`0700`), копирует `/etc/ucc/settings` (только если это обычный файл, не симлинк) в `/var/lib/ucc/package-upgrade/settings` (`0600`) и создаёт маркер `/var/lib/ucc/package-upgrade/pending`;
     - в `post_upgrade`: `ucc_restore_settings` восстанавливает `/etc/ucc/settings` с правами `0600`, если pacman перенёс старый package-owned файл в `.pacsave`, затем выполняет `systemctl daemon-reload` и перерегистрирует `uccd-sleep.service` (заменяя устаревшие ссылки `uccd-pre-sleep.service` в `suspend`/`hibernate` targets при сохранении явно отключённого состояния).
   - **Debian / Ubuntu:** `sudo apt install ./ucc_*.deb`
   - **Fedora / RPM:** `sudo dnf upgrade ./ucc-*.rpm`
3. Перезапустите системный демон и пользовательские клиенты:
   ```bash
   sudo systemctl daemon-reload
   sudo systemctl reload dbus
   sudo systemctl restart uccd.service
   systemctl status uccd.service --no-pager
   ```
   В пользовательской сессии перезапустите `ucc-gui`, `ucc-desktop-tray` и `ucc-session-agent` (или перелогиньтесь), чтобы загрузились новые бинарники.

### Офлайн-импорт из TUXEDO Control Center (TCC) и проверка через `ucc-import-check`

Офлайн-конвертация (`crates/ucc-config/src/import.rs`) не обращается к оборудованию, D-Bus и установленным системным файлам, и **никогда не исполняет JavaScript**: таблицы вентиляторов `defaultFanProfiles` / `customFanPreset` извлекаются бинарным разбором ASAR-архива (`dist/tuxedo-control-center/service-app/common/models/TccFanTable.js`) и запекаются по каждому градусу `0..=100` °C с учётом `minimumFanspeed`, `maximumFanspeed`, `offsetFanspeed` и `nvidiaPowerCTRLProfile.cTGPOffset`.

Пакет вывода создаётся как **новый приватный каталог с правами `0700`**, а все записываемые в него файлы (`settings`, `report.json`, отложенные поля и предпочтения рабочего стола) создаются с правами **`0600`** и защитой от подмены через симлинки.

#### Шаг 1. Офлайн-конвертация через `cargo xtask import-offline`

```bash
cargo xtask import-offline \
  /path/to/exported/Data \
  /tmp/ucc-import-out \
  --capabilities /path/to/keyboard-capabilities.json \
  --tcc-dir /etc/tcc \
  --tcc-archive /opt/tuxedo-control-center/resources/app.asar
```

Опциональные флаги:
- `--settings <path>` — базовый JSON-файл UCC (явные профили и `customFanProfiles` из него имеют приоритет над TCC);
- `--brightness <N>` — переопределение начальной яркости клавиатуры.

Каталог вывода (`/tmp/ucc-import-out`, режим `0700`) содержит сгенерированный файл `settings`, отчёт `report.json`, отложенные поля и файл предпочтений рабочего стола (все файлы `0600`).

#### Шаг 2. Preflight-валидация через `/usr/lib/ucc/ucc-import-check`

Перед копированием результата в `/etc/ucc/settings` выполните обязательную проверку:

```bash
/usr/lib/ucc/ucc-import-check /tmp/ucc-import-out/settings /path/to/keyboard-capabilities.json
```

Что проверяет `ucc-import-check`:
- ограничение размера каждого входного JSON-файла (`<= 8 MiB`);
- разбор `UccSettings::from_json` и доменную валидацию каждого профиля (`profiles`);
- валидность секций `powerDevices` (`PowerDeviceController::validate`) и `lightbar` (`LightbarSettings::normalize_json`);
- соответствие `keyboardBacklightStates` и `customKeyboardProfiles.*.json.states` аппаратным возможностям (`zones` в `1..=1024`, `maxBrightness > 0`, опциональный массив уникальных неотрицательных `ledIds` длины `zones`, каналы RGB `0..=255`);
- диапазоны и монотонность (`temp > prev_temp`, `speed >= prev_speed`) кривых вентиляторов и помпы `tableCPU`, `tableGPU`, `tableWaterCoolerFan` (`temp` в `-20..=150`, `speed` в `0..=100`) и `tablePump` (`temp` в `-20..=150`, `speed` в `0..=3`);
- ссылки `selectedKeyboardProfile` на существующие ключи `customKeyboardProfiles` (кроме встроенных `__*`);
- наличие и корректность всех трёх записей `stateMap`: `power_ac`, `power_type_c`, `power_bat`.

Коды возврата:
- `0` — проверка пройдена, в stdout выводится JSON `{"ok":true,"profiles":3,"keyboardZones":...,"devices":...}`;
- `1` — конфигурация отклонена, причина выведена в stderr (`Import rejected: ...`);
- `2` — неверное число аргументов (`Usage: ucc-import-check SETTINGS CAPABILITIES`).

#### Шаг 3. Установка проверенной конфигурации

```bash
sudo systemctl stop uccd.service
sudo install -m 0600 /tmp/ucc-import-out/settings /etc/ucc/settings
sudo systemctl start uccd.service
```

---

## 3. Совместимость формата конфигурации и восстановление после повреждения

### Разрешение путей (`ConfigManager`)

- Системный путь по умолчанию: `/etc/ucc/settings` (резервный вариант при чтении — `/etc/ucc/settings.json`).
- Пользовательский путь (только при `geteuid() != 0`): `$XDG_CONFIG_HOME/ucc/settings` или `~/.config/ucc/settings` (резервный вариант — `settings.json`).
- Проверка существования кандидатов выполняется через `symlink_metadata` (без разыменования симлинков, чтобы битые и внешние симлинки гарантированно перехватывались `O_NOFOLLOW`-загрузчиком). Если основной файл отсутствует, но рядом присутствует резервная копия `.bak` или `.backup`, `ConfigManager` автоматически выбирает соответствующий путь для восстановления.
- Процесс с правами `root` (`uccd`) всегда читает и записывает системный путь `/etc/ucc/settings`.
- Максимальный допустимый размер конфигурационного файла при чтении и записи в `persistence.rs` ограничен `MAX_CONFIG_FILE_BYTES = 8 MiB`.

### Совместимость со схемой C++ UCC

Парсер `ucc-config` (`manager.rs`, `legacy.rs`) поддерживает прямой round-trip формата C++ UCC (`TccSettings`):
- сохраняются ключи `stateMap`, `profiles`, `customKeyboardProfiles`, `customFanProfiles`, `powerDevices`, `lightbar`, `keyboardBacklightStates`, `keyboardLayout`, `ycbcr420Workaround`, `cpuSettingsEnabled`, `fanControlEnabled`, `keyboardBacklightControlSupported`, `fahrenheit`, `shutdownTime`;
- глобальные настройки зарядки (`chargingProfile`, `chargingPriority`, `chargeType`, `chargeStartThreshold`, `chargeEndThreshold`) валидируются на верхнем уровне (`0..=100`, `start < end`) и применяются независимо от профилей производительности;
- при сериализации устраняется устаревший дубликат ключа `keyboardBacklightStates`;
- **карантин неиспользуемых профилей**: если отдельный профиль, не указанный в `stateMap`, содержит устаревшие невалидные поля, но в файле остаётся хотя бы один корректный профиль, загрузчик отбрасывает проблемный профиль вместо отказа всей конфигурации; если повреждён активный профиль из `stateMap` или все профили невалидны, запускается восстановление из резервной копии.

### Обратимая миграция схемы `settings.json` (`v1.0 ↔ v1.2`)

Модуль `crates/ucc-config/src/migration.rs` реализует обратимую миграцию между схемами `v1.0` и `v1.2` с сохранением всех полей `v1.0` и неизвестных ключей `extra`:

- **Ключи схемы**:
  - `schemaVersion` — версия схемы (`"1.0"` подразумевается, если ключ отсутствует или равен `null`; `"1.2"` записывается явно при обновлении).
  - `v12MigrationMeta` — опциональный JSON-объект метаданных схемы `v1.2` (`migratedFrom`, `originalSchemaVersion`, опциональный `revocationFloor`).
  - `revocationFloor` — монотонно неубывающее целое число, задающее минимально допустимый уровень отзыва.
- **Прямое обновление (`v1.0 -> v1.2`)**: идемпотентно устанавливает `schemaVersion: "1.2"` и `v12MigrationMeta`, не изменяя существующие поля `v1.0` и пользовательские ключи `extra`.
- **Явный даунгрейд (`v1.2 -> v1.0`)**: удаляет метаданные `v1.2` (`v12MigrationMeta`), восстанавливает `originalSchemaVersion` (если было задано) и сохраняет `revocationFloor`, если его значение в `v12MigrationMeta` выше верхнеуровневого. Перед выполнением обязательна проверка `MigrationGuardState`.
- **Fail-closed защита `MigrationGuardState`**:
  - `MigrationGuardState::default()` устанавливает `has_torn_journal: true` (отказ по умолчанию), пока состояние явно не подтверждено через `MigrationGuardState::clean(durable_revocation_floor)`.
  - Даунгрейд блокируется при невосстановленном/разорванном журнале транзакций (`DowngradeBlockedTornJournal`), нечитаемом журнале (`DowngradeBlockedUnreadableJournal`), откате уровня отзыва (`target_revocation_floor < durable_revocation_floor`, `DowngradeBlockedRevocationFloorRollback`) или ошибке чтения файла доверенного уровня (`DowngradeBlockedUnavailableTrustFloor`).
- **Сторожевой файл `revocation_floor.json`**:
  - Имя файла задаётся константой `REVOCATION_FLOOR_FILENAME` (`revocation_floor.json`), лимит размера — `64 KiB`.
  - Читается через `O_NOFOLLOW` (`read_bounded_nofollow_with_limit`). Отсутствие файла (`ENOENT`) трактуется как `None`; симлинки, ошибки прав доступа, превышение размера, битый JSON или нецелочисленное поле приводят к отказу (fail-closed).
  - При живом in-place даунгрейде (`ucc-cli import --downgrade-to-v1-0`) проверяются каталог целевого `settings.json` и системный путь `/var/lib/ucc/revocation_floor.json` (на Unix).

### Атомарная `O_NOFOLLOW`-запись и ротация `.bak` / `.backup` (`persistence.rs`)

Функция `write_atomic` гарантирует целостность `/etc/ucc/settings` при сбое питания, падении процесса или попытке TOCTOU-атаки через симлинки:
1. Блокирует запись, если активна переменная `UCC_READ_ONLY_PREVIEW` (возвращает `ConfigError::ReadOnlyPreview`), и отклоняет полезную нагрузку больше `8 MiB` (`MAX_CONFIG_FILE_BYTES`).
2. Разрешает симлинк целевого пути **только** если он указывает на существующий файл внутри того же каталога конфигурации; битые симлинки, симлинки, выходящие за пределы каталога, и родительские каталоги-симлинки отклоняются с `ConfigError::PermissionDenied`.
3. Открывает родительский каталог с флагами `O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, проверяет права записи для эффективных UID/GID через `faccessat(..., AT_EACCESS)`, инспектирует целевой файл через `fstatat(..., AT_SYMLINK_NOFOLLOW)` (отклоняя симлинки и не-обычные файлы) и ограничивает права доступа сверху (`clamp_file_mode`: не шире `0644` для `root` в `/etc/ucc`, не шире `0600` для пользовательских конфигов — биты `0666`/`0777`, исполнения и специальные биты никогда не сохраняются).
4. **Сначала** записывает новые данные в приватный (`0600`) временный файл `.<name>.tmp.<pid>.<seq>.<ns>` в том же каталоге через `openat(..., O_WRONLY | O_CREAT | O_EXCL | O_NOFOLLOW | O_CLOEXEC)`, применяет `fchmod` по дескриптору и вызывает `fsync(2)`. Подготовка нового файла до ротации гарантирует, что ошибка `ENOSPC` или сбой записи не повредят исправные `.bak`/`.backup`.
5. Выполняет ротацию резервных копий `<path>.bak` и `<path>.backup` через `openat`/`linkat`/`renameat` внутри того же файлового дескриптора каталога (с запасным копированием при `EXDEV`/`EPERM`/`EOPNOTSUPP`). **Защита от порчи бэкапа:** если текущий основной файл повреждён, содержит невалидный UTF-8, превышает `8 MiB` или не проходит доменную валидацию, существующие валидные `.bak` / `.backup` не перезаписываются.
6. Атомарно заменяет целевой файл через `renameat(2)` и вызывает `fsync(2)` на дескрипторе родительского каталога (при сбое синхронизации пишет предупреждение в лог).

### Автоматическое и ручное восстановление повреждённого файла

- При запуске `ConfigManager::load_with_recovery` читает основной файл с проверкой `O_NOFOLLOW` и лимитом `8 MiB`; при ошибке чтения, синтаксиса или доменной валидации автоматически пытается загрузить `/etc/ucc/settings.bak`, а затем `/etc/ucc/settings.backup`.
- `ConfigManager::restore_from_backup` (через `write_atomic_restore`) восстанавливает валидную копию обратно в целевой путь атомарно (`openat(..., O_NOFOLLOW)` → временный файл `.<name>.tmp_restore.<pid>.<seq>.<ns>` с ограниченными правами → `renameat`), строго сохраняя исходные `.bak`/`.backup` и отклоняя симлинки (а для non-root — также целевые файлы только для чтения).
- `cleanup_temp_files` при старте безопасно очищает осиротевшие `.*.tmp.*` и `.*.tmp_restore.*` в каталоге через `open_dir_nofollow` + `fstatat(AT_SYMLINK_NOFOLLOW)` + `unlinkat`, пропуская симлинки, не-обычные файлы и временные файлы, принадлежащие живым PID (в режиме `UCC_READ_ONLY_PREVIEW` очистка отключена).

Ручное восстановление при повреждении `/etc/ucc/settings`:

```bash
# 1. Остановить демон
sudo systemctl stop uccd.service

# 2. Проверить наличие резервных копий и валидность JSON
sudo ls -la /etc/ucc/
sudo python3 -m json.tool /etc/ucc/settings.bak >/dev/null && echo "settings.bak OK"

# 3. Сохранить повреждённый файл для диагностики и восстановить из .bak (права 0600)
sudo cp -a /etc/ucc/settings /etc/ucc/settings.corrupted.$(date +%Y%m%d-%H%M%S)
sudo install -m 0600 /etc/ucc/settings.bak /etc/ucc/settings

# 4. Удалить осиротевшие временные файлы после аварийного прерывания (если есть)
sudo rm -f /etc/ucc/.*.tmp.* /etc/ucc/.*.tmp_restore.*

# 5. Запустить демон и проверить журнал
sudo systemctl start uccd.service
journalctl -u uccd.service -n 50 --no-pager
```

---

## 4. Аварийное восстановление оборудования

### 4.1. Сброс застрявших ручных вентиляторов

`uccd.service` настроен на автоматический вызов `ExecStopPost=-/usr/lib/ucc/ucc-hardware --fan-auto`. Если демон упал до срабатывания хука или вентиляторы остались на фиксированных оборотах:

```bash
# Остановить демон, чтобы исключить гонку с uccd, и вернуть управление вентиляторами прошивке EC (Auto)
sudo systemctl stop uccd.service
sudo /usr/lib/ucc/ucc-hardware --fan-auto

# Проверить текущие обороты EC и температуры
sudo /usr/lib/ucc/ucc-hardware --audit

# При коде возврата 4 (интерфейс /dev/uwcc или /dev/tuxedo_io недоступен) проверить статус DKMS
sudo dkms status
```

При восстановлении автоматического управления прошивкой EC (`--fan-auto` / `set_fans_auto()` и `UwccBackend::drop`) сбрасываются биты ручного управления и форсирования: `0x07C6 BIT(2)` (защёлка таблиц RamFan 1.5), регистр `0x0751` (`FAN_MANUAL_MODE` / `FAN_BOOST`: сброс `UFME BIT(7)` `0x80 -> 0x00` и `FAN_MODE_BOOST BIT(6)`), а затем `0x0741 BIT(0)` (`set_mode_enable(false)`).

Коды возврата `/usr/lib/ucc/ucc-hardware`:
- `0` — операция выполнена успешно;
- `1` — ошибка ioctl-записи/чтения;
- `2` — неверные аргументы командной строки;
- `4` — аппаратный интерфейс (`/dev/uwcc` или `/dev/tuxedo_io`) недоступен (проверьте `sudo dkms status` и загрузку модуля `uwcc_rs` / `tuxedo_io`).

### 4.2. Восстановление после падения демона или сбоя сна (`/run/ucc/sleep-state.json`)

Во время перехода в сон `ucc-sleep prepare` сохраняет снимок ручного режима и состояния водяного охлаждения в `/run/ucc/sleep-state.json` и останавливает `uccd.service`. Если цикл сна прервался и демон не запустился обратно:

```bash
# 1. Проверить наличие и содержимое снимка сна
sudo ls -la /run/ucc/sleep-state.json
sudo cat /run/ucc/sleep-state.json 2>/dev/null || true

# 2. Попытаться штатно завершить фазу восстановления
sudo /usr/lib/ucc/ucc-sleep resume

# 3. Если снимок повреждён или resume завершился с ошибкой — очистить и перезапустить uccd
sudo rm -f /run/ucc/sleep-state.json
sudo systemctl reset-failed uccd.service uccd-sleep.service
sudo systemctl start uccd.service

# 4. Проверить журнал
journalctl -u uccd-sleep.service -u uccd.service -b --no-pager | tail -n 60
```

### 4.3. Сброс лимитов частот CPU, отключённых ядер и политики пробуждения

Если после некорректного завершения `uccd` часть логических CPU осталась в offline или с заниженным `scaling_max_freq`:

```bash
# 1. Вернуть все логические CPU в online (cpu0 обычно не имеет файла online)
for f in /sys/devices/system/cpu/cpu[0-9]*/online; do
  [ -w "$f" ] && echo 1 | sudo tee "$f" >/dev/null
done

# 2. Сбросить лимиты частот к аппаратным границам cpuinfo_min_freq / cpuinfo_max_freq
for d in /sys/devices/system/cpu/cpu[0-9]*/cpufreq; do
  [ -r "$d/cpuinfo_min_freq" ] && cat "$d/cpuinfo_min_freq" | sudo tee "$d/scaling_min_freq" >/dev/null
  [ -r "$d/cpuinfo_max_freq" ] && cat "$d/cpuinfo_max_freq" | sudo tee "$d/scaling_max_freq" >/dev/null
done

# 3. Снова разрешить Turbo Boost (Intel pstate или общий cpufreq)
[ -w /sys/devices/system/cpu/intel_pstate/no_turbo ] && echo 0 | sudo tee /sys/devices/system/cpu/intel_pstate/no_turbo >/dev/null
[ -w /sys/devices/system/cpu/cpufreq/boost ] && echo 1 | sudo tee /sys/devices/system/cpu/cpufreq/boost >/dev/null
```

### 4.4. Проверка и сброс политики пробуждения (`WakeupPolicy`)

`ucc-sleep prepare` и контроллер крышки управляют файлами `/sys/devices/.../power/wakeup` и таблицей `/proc/acpi/wakeup` (ограничивая пробуждение крышкой и клавиатурой при `lid.wakeOnlyLidAndKeyboard: true`). Для диагностики и ручного сброса:

```bash
# Просмотр текущих источников пробуждения ACPI
cat /proc/acpi/wakeup

# Переключение конкретного ACPI-устройства (например, XHC0) выполняется записью его имени
# echo XHC0 | sudo tee /proc/acpi/wakeup

# Включение wakeup для конкретного PCI/USB-устройства в sysfs
# echo enabled | sudo tee /sys/bus/usb/devices/<DEV>/power/wakeup
```

После перезапуска `uccd.service` с `wakeOnlyLidAndKeyboard: false` политика пробуждения пересчитывается и применяется повторно.

---

## 5. Полный откат (Downgrade / Rollback) к legacy C++ пакету

### Вариант A. Откат пакетной установки (Arch / Debian / Fedora)

```bash
# 1. Остановить службы и пользовательские клиенты
sudo systemctl stop uccd-sleep.service uccd.service
systemctl --user stop ucc-desktop-tray.service ucc-session-agent.service 2>/dev/null || true
pkill -x ucc-gui 2>/dev/null || true
pkill -f '/usr/bin/(ucc-desktop-tray|ucc-session-agent)' 2>/dev/null || true

# 2. Вернуть вентиляторы в авто-режим и очистить снимок сна
sudo /usr/lib/ucc/ucc-hardware --fan-auto || true
sudo rm -f /run/ucc/sleep-state.json

# 3. Установить сохранённый пакет предыдущей версии
# Arch Linux:
sudo pacman -U "$BACKUP_DIR"/frixit-control-center-*.pkg.tar.zst
# Debian / Ubuntu:
# sudo dpkg -i "$BACKUP_DIR"/ucc_*.deb
# Fedora / RPM:
# sudo rpm -Uvh --oldpackage "$BACKUP_DIR"/ucc-*.rpm

# 4. Восстановить предмиграционный /etc/ucc/settings и сверить SHA-256
sudo install -m 0600 "$BACKUP_DIR/settings" /etc/ucc/settings
sudo sha256sum /etc/ucc/settings
cat "$BACKUP_DIR/SHA256SUMS"

# 5. Перечитать конфигурации systemd/D-Bus и запустить службы
sudo systemctl daemon-reload
sudo systemctl reload dbus
sudo systemctl enable --now uccd.service
sudo systemctl enable uccd-sleep.service
```

### Вариант B. Откат развёртывания через `cargo xtask maintenance deploy`

Если установка выполнялась через `cargo xtask maintenance deploy --install <bundle>`, инструмент автоматически создаёт приватный каталог резервной копии (`0700`) и сохраняет файлы конфигурации, состояние и метаданные пакетов с правами `0600` и флагом `O_NOFOLLOW`. Откат выполняется по пути резервной копии, выведенному при установке:

```bash
sudo cargo xtask maintenance deploy --rollback /path/to/deploy-backup
```

### Верификация после отката

```bash
# 1. Статус демона и отсутствие ошибок запуска
systemctl status uccd.service --no-pager
journalctl -u uccd.service -n 40 --no-pager

# 2. Проверка D-Bus-интерфейса и аппаратных датчиков
busctl status com.uniwill.uccd
sudo /usr/lib/ucc/ucc-hardware --audit

# 3. Проверка состояния sleep-хука
systemctl is-enabled uccd-sleep.service
```
