# Changelog

## 1.0.0-rc1 — 2026-11-30

Полный переход runtime-стека на Rust (`uccd`, `ucc-cli`, `ucc-desktop-tray`,
`ucc-session-agent`, `ucc-sleep`, `ucc-hardware`, `ucc-lighting`, `uwcc-rs`) и
предрелизная волна hardening (`MSRV 1.89`, `edition = "2021"`, **0 новых
Cargo-зависимостей**). Подробные заметки о релизе:
[English](docs/releases/1.0.0-rc1.md) | [Русский](docs/releases/1.0.0-rc1.ru.md).
Linux-first релиз (поддержка Windows находится на уровне L1/L2 сборки и
контрактных тестов базовых крейтов `ucc-core`, `ucc-config`, `ucc-dbus`).

- **Ядро, железо, охлаждение, подсветка и NVML (`kernel/uwcc-rs`,
  `ucc-hardware`, `ucc-lighting`):**
  - Новый драйвер ядра `uwcc-rs` (Rust-for-Linux, `GPL-2.0-only`) с проверкой
    UAPI/ABI, кольцевым буфером WMI-событий и поддержкой `KEY_F14`; усилена
    сериализация `DRIVER_STATE` через `!Send StateGuard` и IRQ-safe spinlock,
    fail-closed валидация EC allowlist/RMW-масок, корректный `err_unwind` с
    возвратом auto-fan и tear-free spinlock fast-path кэш `hwmon` (`FAN0`/`FAN1`,
    минус 6 из 10 ACPI `ECRR`-чтений на горячем пути); добавлено udev-правило
    для клавиатуры ITE RGB `048d:ce00`.
  - Fail-closed `FanController` (`set_fans_auto()` при потере активного датчика
    на холодном старте и немедленный abort записи второго вентилятора при сбое
    первого); строгий D3cold zero-wakeup guard для NVIDIA (`NvidiaPowerGuard`,
    `nvmlInitWithFlags`, сброс `NvApiState` при TDR, `unsafe` `with_library_path`)
    и AMD dGPU (`CLOCK_BOOTTIME`-инвалидация кэша через suspend, проверка BDF),
    а также `TelemetryCollector::reset_energy_baselines()` на resume.
  - Жёсткий запрет `PumpVoltage::V12` на всех уровнях (Linux BlueZ и Windows
    WinRT), cancellation-safe `ConnectCleanupGuard`, refcount discovery и
    исправление MSVC-линковки `winrt_cooler.rs` (`runtimeobject`); для подсветки —
    ограниченные чтения sysfs (`O_NOFOLLOW | O_CLOEXEC`, проверка `/sys/`),
    fallback восстановления клавиатуры по `snapshot.states` и надёжный retry
    `pending_lid_logo_off` в `lightbar.rs`.
- **Демон, D-Bus и конфигурация (`ucc-core`, `ucc-config`, `ucc-dbus`, `uccd`,
  `ucc-sleep`):**
  - Добавлен аддитивный read-only D-Bus/IPC-метод `HasTemporaryFanCurves() -> bool`
    (итого **130 методов D-Bus + 7 сигналов**, без ломающих изменений контракта
    и схемы `settings.json` v1); унифицирована классификация Polkit
    `Read`/`Control`/`ManageHardware`, разделены per-UID/per-sender квоты,
    подключён `live_check` в `offload_result`, усилен Win32 Named Pipe
    overlapped I/O и SDDL allowlist.
  - Dirfd-pinned атомарная персистентность конфигов (`O_DIRECTORY | O_NOFOLLOW |
    O_CLOEXEC`, `openat`/`renameat`), ENOSPC-безопасный порядок `.bak`, лимит
    `MAX_CONFIG_FILE_BYTES`, отказ на dangling/parent симлинках и null-to-default
    десериализация legacy DTO (`#![forbid(unsafe_code)]` в `ucc-core` и
    `ucc-config`).
  - Усилены `PidLock`/`sleep_state` (`O_NOFOLLOW`, проверка `(dev, ino)`),
    ациклический порядок блокировок, 80 ms BLE write-gap, защита от гонки
    `tick_fans_once` при suspend, инвариант persist-before-mutate, защита откатов
    `profile_tx` (`ctgp_commit_seq`/`kb_direct_commit_seq`, восстановление
    неуправляемых ODM/TDP/cTGP/kb с readback) и логирование ошибок `ucc-sleep`
    в `stderr`.
- **Трей, CLI, сессионный агент и Qt6 GUI (`ucc-desktop`, `ucc-cli`,
  `ucc-session-agent`, `ucc-gui`):**
  - Qt6-интерфейс (асинхронные D-Bus вызовы, live-лимиты CPU/dGPU, слайдер TCC,
    режим кнопки `0x00B0`, ограниченное ожидание фонового потока в деструкторе
    `KeyboardVisualizerWidget`), Rust CLI, SNI-трей, сессионный агент и
    расширение GNOME Shell.
  - `ucc-desktop-tray` и `ucc-session-agent` переведены на `current_thread`
    Tokio runtime; трей перешёл на signal-driven синхронизацию + live
    `HasTemporaryFanCurves()` (с fallback на `UnknownMethod`), изолирован режим
    preview (`com.uniwill.UccGuiPreview`), ограничена конкурентность read RPC,
    усилены `WriteTaskTracker`, `pidfd`-терминатор и zero-alloc сканирование
    `/proc/<pid>/fd` без UB и без пробуждения NVIDIA dGPU.
  - В `ucc-session-agent` сохранены дробные частоты/раскладка Hyprland, усилены
    валидация имён выходов, таймауты/реконнекты D-Bus, single-instance lock
    (`0700`/`0600`, `O_NOFOLLOW | O_NONBLOCK`) и парсер уведомлений; в `ucc-cli`
    унифицирована классификация ошибок Polkit/D-Bus, ограничена конкурентность
    RPC и усилена валидация зон (`1..=256`) и запрет `V12`.
- **Сборка, CI, упаковка, Nix, `xtask` и `deny.toml`:**
  - `cargo-audit`, `cargo-deny` (добавлены Windows-таргеты и явные ignore для
    информационных `RUSTSEC-2026-0370/0371/0372` на `zbus 5.x`), реальная
    проверка `MSRV 1.89.0` в CI, 40-символьный SHA-pinning всех 9 GitHub
    Actions, `needs: [verify]` для `dist`, `strip = "symbols"` и
    `profile = "minimal"`, fail-closed `scripts/check_gui_ldd.sh`.
  - Усилен `xtask` (покомпонентная проверка симлинков, `O_NOFOLLOW | O_NONBLOCK`
    против FIFO DoS, приватный `0700`/`0600` staging, атомарный `EXDEV`-откат,
    валидация 64-hex `packageSha256`/`inputs[].sha256`, однопроходный `TeeReader`
    и streaming SHA-256).
  - Воспроизводимый `make dist` с vendored-зависимостями, SBOM/манифест релиза
    и пакеты Arch (`PKGBUILD` с `--remap-path-prefix`, единый `daemon-reload`),
    Debian (`polkitd`, `1:1.0.0~rc1`), RPM (`ucc.spec`) и NixOS (`pkgs.linkFarm`
    для user units, `makeBinaryWrapper`, man-страница и автодополнения `ucc-cli`,
    синхронизированный systemd-hardening и short-circuit для non-NVIDIA хостов).

## 0.3.0 — 2026-10-22

Первый релиз объединённого Frixit Control Center. Полные
[release notes](docs/releases/0.3.0.md), [сравнение с upstream](docs/COMPARISON.md)
и [сводка проверок](docs/TESTING.md).

Перенесены личные CPU/device power policies, Type-C и ручные режимы, физическая
клавиатура, Lightbar, уведомления и Qt-трей; добавлены предложения KScreen,
управление пользовательскими NVIDIA-процессами, диагностика драйверов и
активация GUI через Wayland token. Исправлены Flash idle, Linux 7.3 custom DKMS
и порядок загрузки модулей. Обновлены документация, снимки и публикация пакета.

## Upstream 0.2.0

Унаследованная основа UCC Revorked до объединения: `eb98bfa`.
Qt 6 GUI/Charts, профили, мониторинг, CPU/GPU и Bluetooth cooling,
Fluent Light/Dark/Auto, CLI, GNOME и Plasma-интеграции.
История исходных изменений сохранена в Git.
