# UCC-Rusted — Единый план миграции (Single Source of Truth)

> **Статус:** Цикл миграции (`M0`–`M15`, релиз-кандидат `v1.0.0-rc1`) и стабилизация **`hardening/v1.0-ga`** (коммит `d15fe00`) **завершены** в коде и CI.
> Дальнейшее развитие (`v1.1` → `v2.0`) планируется в мастер-плане [`docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN_V4_1.md`](../architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN_V4_1.md).
> Технические спецификации смежных треков: [`docs/UWCC_DRIVER.md`](../UWCC_DRIVER.md) (`M14`), [`docs/rust/WINDOWS_PORT.md`](WINDOWS_PORT.md) (`M15`), runbook перехода и отката: [`docs/MIGRATION_AND_RECOVERY.md`](../MIGRATION_AND_RECOVERY.md), журнал аудита hardening: [`docs/hardening/`](../hardening/), архитектурные решения: [`docs/rust/execution/decisions/ADR-01..06.md`](execution/decisions/).

---

## 1. Целевая архитектура

- **100% Rust в фоне (0 МБ Qt/KF6/QML/Bluetooth в фоновых процессах):**
  - `uccd` — системный демон (Tokio actors, D-Bus `com.uniwill.uccd` + `de.uniwill.uccd`, Named Pipe JSON-RPC на Windows с SDDL `0x0012019b`, Polkit/SDDL, телеметрия, профили, охлаждение, BLE LCT22002, подсветка).
  - `ucc-cli` — кросс-платформенная CLI-утилита и диагностика.
  - `ucc-desktop-tray` — лёгкий SNI-трей на Rust (без Qt/KDE).
  - `ucc-session-agent` — пользовательский агент сессии (уведомления, Wayland/Hyprland/KDE refresh, `LidDisplayHandler` DPMS).
  - `ucc-sleep`, `ucc-hardware`, `ucc-import-check` — системные помощники.
  - `kernel/uwcc-rs/` — собственный чистый Rust-модуль ядра Linux (`GPL-2.0-only`, ADR-05) для `INOU0000` (`ECRR`/`ECRW`/`SMRW`/`PWUP`/`PWBT`/`PWDB`), Parade `PS8461E` MUX (`MXDS`/`MXDM`), WMI-событий и D3cold-безопасного `hwmon`.
- **Автономный клиент GUI:** `ucc-gui` на чистом `Qt6::Widgets` (`ADR-01`, без `KF6`, `QML`, `Qt6Bluetooth`, `libucc-dbus.so`, контролируется `scripts/check_gui_ldd.sh`), запускается по требованию; плюс pure-GJS расширение `ucc-gnome`.

---

## 2. Сводная матрица этапов (`M0`–`M15` + `hardening/v1.0-ga`)

| Этап | Область | Статус (`d15fe00`) | Краткий итог |
| :--- | :--- | :--- | :--- |
| **M0** | Воспроизводимая база и инвентаризация | **Done** | Baseline, аудит контрактов, фикстуры и схемы готовы. |
| **M1** | Архитектурные решения (ADR-01..06) | **Done** | Все 6 ADR приняты; `M1.2–M1.4` отменены `ADR-01`. |
| **M2** | Доменная модель (`ucc-core`, `ucc-config`) | **Done** | Типы, валидация, атомарная `O_NOFOLLOW`-персистентность (`openat`/`renameat`), `platform_paths`, оффлайн-импорт в `0700`/`0600`. |
| **M3** | D-Bus API (129 методов, 7 сигналов) и `ucc-cli` | **Done** | Двойной алиас `com/de.uniwill.uccd`, Polkit `system-bus-name` с rate-limiting, offload-линии, `ucc-cli`. |
| **M4** | Аппаратный слой (`ucc-hardware`, `ucc-lighting`) | **Done** | `PlatformBackend`, CPU/RAPL, устройства, охлаждение, BLE LCT22002 (`PumpStabilizer`), 126-зонная RGB-клавиатура, Lightbar. |
| **M5–M6** | Интегрированный `uccd` + `ucc-sleep` + `ucc-hardware` + `LidController` | **Done** | Полный цикл жизни, транзакции профилей с откатом, sleep/resume со сбросом энергосчётчиков, wakeup policy. |
| **M7** | Телеметрия CPU/GPU и 10-серийная история | **Done (Code/CI)** | Код, D3cold-безопасный NVML (`unsafe with_library_path`) и кодек готовы; живая верификация `D3cold` на чистом простое остаётся в аппаратной приёмке. |
| **M8** | Расширенная валидация, fuzz/proptest/stress | **Done** | Property/fuzz/stress-сьют интегрирован и проходит в CI. |
| **M9** | Desktop & Session (`ucc-desktop-tray`, `ucc-session-agent`) | **Done (Code/CI)** | SNI-трей (`HasTemporaryFanCurves`), Wayland/KDE/Hyprland refresh, DPMS, `pidfd`, `ActivateWithToken` готовы; `M9.5` (X11) — **Deferred**. |
| **M10** | Автономный `Qt6::Widgets` `ucc-gui` | **Done (Code/CI)** | Отвязан от `KF6`/`QML`/`Bluetooth`/`libucc-dbus.so` (`scripts/check_gui_ldd.sh` в CI), `crates/ucc-gui` удалён, вкладка `Experimental` и `test_gui_audit` готовы. |
| **M11** | Утилиты и `ucc-gnome` | **Done** | Rust `import-offline`, `xtask maintenance` (`0700`/`0600` бэкапы), `parser-check`, чистая GJS-граница `ucc-gnome` готовы. |
| **M12** | Упаковка и CI/CD | **Done** | `xtask dist`, `xtask check-versions` (8 манифестов синхронизированы на `1.0.0-rc1`), Arch `PKGBUILD`, `debian/`, `ucc.spec`, `package.nix`/`flake.nix`, Linux/Windows/Nix/Release CI и SBOM готовы. |
| **M13** | Финальный cutover, документация и удаление legacy C++ | **Done (`hardening/v1.0-ga`)** | Legacy C++ runtime (`uccd/src/hardware-helper.cpp`, legacy C++ сервисы, `contrib/` Python-скрипты) удалён; ребрендинг `ucc-rusted`, заметки `v1.0.0-rc1` и аудит `hardening/v1.0-ga` (`d15fe00`) завершены. |
| **M14** | Собственный Rust-драйвер ядра `uwcc-rs` (ADR-05) | **Done (Code/CI)** | `kernel/uwcc-rs/` (`ECRR`/`ECRW`/`SMRW`/`PWUP`/`PWBT`/`PWDB`, MUX `PS8461E`, `UwccBackend`, `RamFan 1.5`, `hwmon`, USB webcam, `HidrawDeviceTransport`, DKMS/Arch/udev/modprobe и CI UAPI/`no_std`) готовы и закалены в `hardening/v1.0-ga`. |
| **M15** | Порт на Windows 11 (ADR-06) | **L1/L2 Done; Post-v1.0** | `platform_paths`, Named Pipe JSON-RPC с SDDL `0x0012019b`, SCM service (`ServiceLifecycle`), `WindowsWmiEcBackend`, `nvml.dll`/Power/Display/Lid, WinRT BLE seam, `WindowsHidTransport` и `windows-check.yml` (`ucc-core`, `ucc-config`, `ucc-dbus`) в коде; полная сборка Windows и инсталлятор перенесены в [`UCC_V1_1_TO_V2_0_MASTER_PLAN_V4_1.md`](../architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN_V4_1.md). |

---

## 3. Осознанные отличия от legacy C++ baseline

| ID | Отличие | Поведение в `ucc-rusted` |
| :--- | :--- | :--- |
| `DIFF-01` | Дубликаты ключей `keyboardBacklightStates` | Сериализация только уникальных валидированных ключей. |
| `DIFF-02` | Отсутствовавший D-Bus метод `SetWebcam` | Добавлен типизированный `SetWebcam(b) -> b` (интерфейс расширен до **129 методов + 7 сигналов**). |
| `DIFF-03` | Несуществующий метод в `ucc-gnome` | Вызывается `GetKeyboardBacklightControlSupported`. |
| `DIFF-04` | Ложные `true` при ошибках записи железа | Строгое возвращение `false` / `Err` при отказе записи. |
| `DIFF-05` | Крах парсера YCbCr/YUV420 на пустом списке | Безопасная обработка пустого списка режимов дисплея. |
| `DIFF-06` | Схлопывание ошибок транспорта/Polkit в `false` | Типизированный `Result<bool, zbus::Error>` в Rust-клиентах и CLI. |
| `DIFF-07` | Жёсткий 1500 мс таймаут `AsyncRead` | Фоновый Tokio-опрос с lockless-снимками (`ADR-02`). |
| `DIFF-08` | Возврат `false` вместо D-Bus ошибки | Типизированные `zbus::fdo::Error` на невалидный JSON и отказ Polkit. |
| `DIFF-09` | Раздельные namespace `com/de.uniwill.uccd` | Одновременная регистрация обоих путей и имён на шине. |
| `DIFF-10` | Путаница ступеней помпы `0..4` и кода `1` (`12V`) | Нормализованные ступени `0..=4` в профилях; `12V` жёстко запрещён в энкодере. |

---

## 4. Итоги `hardening/v1.0-ga` (`d15fe00`) и переход к `v1.1`–`v2.0`

### Завершено в ветке `hardening/v1.0-ga` (`d15fe00`)
- [x] `M0`–`M6`, `M8`: базовые контракты, `ADR-01..06`, `ucc-core`, `ucc-config` (атомарная `O_NOFOLLOW`-запись, `0700`/`0600` бэкапы), `ucc-dbus` (**129 методов + 7 сигналов**), `ucc-cli`, `ucc-hardware`, `ucc-lighting`, `uccd`, `ucc-sleep`, `ucc-import-check`, `LidController`, `WakeupPolicy`, fuzz/proptest/stress-сьют.
- [x] `M7`, `M9`, `M10`, `M11`, `M12`: телеметрия CPU/RAPL/NVML со сбросом энергосчётчиков после сна, Rust `ucc-desktop-tray` (с `HasTemporaryFanCurves`) и `ucc-session-agent`, автономный `Qt6::Widgets` `ucc-gui` (`scripts/check_gui_ldd.sh` в CI), pure-GJS `ucc-gnome`, `xtask dist` / `check-versions` / `maintenance`, Arch/Debian/RPM/Nix манифесты и SBOM.
- [x] `M13` + `hardening/v1.0-ga`: удаление legacy C++ runtime и Python-скриптов `contrib/`, сквозной аудит безопасности и стабильности по 4 зонам владения (подробности в `docs/hardening/v1.0-agent1..4.md`), исправление сериализации D-Bus тестов и регрессионных проверок GUI (`d15fe00`).
- [x] `M14`: `kernel/uwcc-rs/` (`uwcc_rs.rs`, `validation.rs`, `ring_buffer.rs`, `acpi_shim.c` с `ECRR`/`ECRW`/`SMRW`/`PWUP`/`PWBT`/`PWDB` и MUX `PS8461E`), `UwccBackend`, `RamFan 1.5`, USB webcam, `HidrawDeviceTransport`, DKMS/Arch/modprobe/udev и CI UAPI/`no_std`.
- [x] `M15` (уровень L1/L2): `platform_paths`, Named Pipe JSON-RPC (SDDL `0x0012019b` для `IU`, без `GRGW`), SCM service (`ServiceLifecycle`), `WindowsWmiEcBackend`, `nvml.dll`/Power/Display/Lid, WinRT BLE seam, `WindowsHidTransport` и CI `windows-check.yml`.

### Пост-релизные задачи и дорожная карта `v1.1` → `v2.0`

Все задачи развития после `v1.0 GA` (включая расширение Windows-порта до полной нативной сборки и инсталлятора, живую аппаратную приёмку на новых шасси и дальнейшие архитектурные этапы) перенесены в единый мастер-план [`docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN_V4_1.md`](../architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN_V4_1.md):
- [ ] Живая системная и аппаратная приёмка Linux-релиза (clean install / `post_upgrade` / downgrade drill, 24–72 ч soak-тест, `uwcc-dkms` install/rollback на целевом железе).
- [ ] Завершение Windows-порта (`M15` post-v1.0): Unix-гейтинг `nix` и Linux-модулей в `crates/ucc-hardware/src/lib.rs`, `uccd` и `ucc-desktop`, живой WinRT BLE dispatcher, нативный Windows-трей (`Shell_NotifyIconW`), Named Pipe клиент в `ucc-gui` и инсталлятор MSI/WiX/winget.
- [ ] Отложено на сообщество (`Deferred`): X11 session refresh adapter (`M9.5`).

---

## 5. Критерии готовности и откат

Контроль качества обеспечивается зелёным CI (`.github/workflows/build.yml`, `windows-check.yml`, `nix.yml`, `release.yml`) и контрактными тестами упаковки (`crates/xtask/tests/packaging_contracts.rs`).
Процедура аварийного отката на `tuxedo-drivers` и резервные копии конфигов описана в [`docs/MIGRATION_AND_RECOVERY.md`](../MIGRATION_AND_RECOVERY.md).
