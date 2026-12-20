# ucc-rusted

[English](README.md) | [Русский](README.ru.md)

[![Release](https://img.shields.io/github/v/release/Frixlt/UCC?include_prereleases&label=release)](https://github.com/Frixlt/UCC/releases)
[![Downloads](https://img.shields.io/github/downloads/Frixlt/UCC/total?label=downloads)](https://github.com/Frixlt/UCC/releases)
[![Stars](https://img.shields.io/github/stars/Frixlt/UCC?style=flat&label=stars)](https://github.com/Frixlt/UCC/stargazers)
[![Версия: 1.2.0-rc.3](https://img.shields.io/badge/version-1.2.0--rc.3-brightgreen.svg)](CHANGELOG.md)
[![CI Build](https://img.shields.io/github/actions/workflow/status/Frixlt/UCC/build.yml?branch=main&label=CI%20Build)](https://github.com/Frixlt/UCC/actions/workflows/build.yml)
[![Release Staging](https://img.shields.io/github/actions/workflow/status/Frixlt/UCC/release.yml?label=Release%20Staging)](https://github.com/Frixlt/UCC/actions/workflows/release.yml)
[![Windows L1/L2](https://img.shields.io/github/actions/workflow/status/Frixlt/UCC/windows-check.yml?branch=main&label=Windows%20L1%2FL2)](https://github.com/Frixlt/UCC/actions/workflows/windows-check.yml)
[![Nix Check](https://img.shields.io/github/actions/workflow/status/Frixlt/UCC/nix.yml?branch=main&label=Nix%20Check)](https://github.com/Frixlt/UCC/actions/workflows/nix.yml)
[![Tests](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2FFrixlt%2FUCC%2Fbadges%2Ftests.json)](https://github.com/Frixlt/UCC/actions/workflows/build.yml)
[![D-Bus API](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2FFrixlt%2FUCC%2Fbadges%2Fdbus.json)](docs/DBUS_API.md)
[![SPDX](https://img.shields.io/endpoint?url=https%3A%2F%2Fraw.githubusercontent.com%2FFrixlt%2FUCC%2Fbadges%2Fspdx.json)](COPYING)
[![OpenSSF Best Practices](https://www.bestpractices.dev/projects/17366/badge)](https://www.bestpractices.dev/projects/17366)
[![Лицензия: GPL-3.0-or-later | Kernel GPL-2.0-only](https://img.shields.io/badge/license-GPL--3.0--or--later%20%7C%20Kernel%20GPL--2.0--only-blue.svg)](COPYING)

**ucc-rusted `1.2.0-rc.3`** — набор системного управления для ноутбуков Uniwill, Clevo, Mechrevo и TUXEDO (Linux-first `x86_64`, плюс CI-проверки Windows GNU/MSVC для 11 крейтов), перенесённый с C++ на Rust из Uniwill Control Center (`UCC`). За **`946` non-merge коммитов с `v1.1.3`** корневой workspace из **12 крейтов Rust** дополнен **9** изолированными крейтами `tools/` (`ucc-stand-ui`, `ucc-e6-registry` и др.; `MSRV 1.89`, закреплённый CI toolchain `1.99.1` в [`rust-toolchain.toml`](rust-toolchain.toml), edition `2021`) и включает событийный демон M16 (`UccdFacade`, `ProfileTxEngine`, `HardwareArbiter` P0–P4, воркеры M15.9), аппаратные бэкенды (`/dev/uwcc`, `tuxedo-drivers`, sysfs, BlueZ, NVML), прямой USB HID-движок подсветки, CLI, SNI-трей, сессионный агент и утилиты сна/восстановления, а также встроенный драйвер ядра на Rust `no_std` (`kernel/uwcc-rs`, `GPL-2.0-only`). Окно настроек (`ucc-gui`) является автономным D-Bus-клиентом на `C++20 / Qt6` без зависимостей `KF6` и `QML` согласно `ADR-01`. Журналы предрелизного аудита безопасности и оптимизаций находятся в [`docs/hardening/`](docs/hardening/), а план развития после GA — в [`docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md`](docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md).

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="screenshots/current/dark/overview.png">
    <source media="(prefers-color-scheme: light)" srcset="screenshots/current/light/overview.png">
    <img alt="ucc-rusted — Overview" src="screenshots/current/dark/overview.png" width="100%">
  </picture>
</p>

---

## Область проекта и архитектура процессов

Все привилегированные операции с оборудованием выполняются внутри единственного root-демона (`uccd`) с последовательной обработкой команд (`UccdFacade`, `ProfileTxEngine`, `HardwareArbiter` P0–P4, событийные воркеры M15.9). Пользовательские клиенты работают без прав root и взаимодействуют с демоном исключительно через системную шину D-Bus (`com.uniwill.uccd` по пути `/com/uniwill/uccd` и прозрачный совместимый псевдоним `de.uniwill.uccd` по пути `/de/uniwill/uccd`: **137 методов** — 130 базовых методов `v1.0` плюс 7 аддитивных методов M16/уведомлений/lightbar, включая `TriggerLightbarNotification` — и **7 сигналов**, лимит IPC **`256 KiB`**, `PumpVoltage::V12` отклонён).

### Исполняемые файлы времени выполнения (7 Rust + 1 автономный Qt6 GUI)

| Бинарный файл | Путь установки | Язык / стек | Права | Назначение |
| --- | --- | --- | --- | --- |
| `uccd` | `/usr/bin/uccd` | Rust (`crates/uccd`) | `root` (systemd) | Системный демон: аппаратный ввод-вывод, кривые вентиляторов, политики питания/устройств, подсветка, Bluetooth-водянка LCT, телеметрия, D-Bus-сервер |
| `ucc-cli` | `/usr/bin/ucc-cli` | Rust (`crates/ucc-cli`) | Пользователь | Интерфейс командной строки (`clap` 4.5): статус, мониторинг, профили, карта состояний, вентиляторы, клавиатура, водяное охлаждение, зарядка |
| `ucc-desktop-tray` | `/usr/bin/ucc-desktop-tray` | Rust (`crates/ucc-desktop`) | Пользователь | Самостоятельный трей StatusNotifierItem (SNI, событийная синхронизация по сигналам D-Bus и `HasTemporaryFanCurves`): режимы питания, мощность батареи, список пользовательских процессов NVIDIA (завершение через `pidfd`), передача Wayland activation token |
| `ucc-session-agent` | `/usr/bin/ucc-session-agent` | Rust (`crates/ucc-session-agent`) | Пользователь | Сессионный D-Bus-агент: запуск анимаций Lightbar по уведомлениям, переключение частоты экрана KDE (`kscreen`) / Hyprland (`hyprctl`), оповещение об ошибках драйвера при входе |
| `ucc-hardware` | `/usr/lib/ucc/ucc-hardware` | Rust (`crates/uccd`) | `root` (helper) | Аппаратная утилита, вызываемая через `ExecStopPost` в `uccd.service` (`--fan-auto`) для возврата управления вентиляторами прошивке при остановке или сбое демона |
| `ucc-sleep` | `/usr/lib/ucc/ucc-sleep` | Rust (`crates/uccd`) | `root` (helper) | Обработчик suspend/resume, вызываемый из `uccd-sleep.service` (с legacy-алиасом `uccd-pre-sleep.service`) |
| `ucc-import-check` | `/usr/lib/ucc/ucc-import-check` | Rust (`crates/uccd`) | Пользователь / `root` | Автономный импортёр и валидатор схемы конфигурации |
| `ucc-gui` | `/usr/bin/ucc-gui` | C++20 / `Qt6::Widgets` + `Qt6::Charts` | Пользователь (по запросу) | Автономное окно настроек (`ADR-01`): без `KF6`, `QML`, `Qt6::Bluetooth` и `libucc-dbus.so`; 0 МБ в фоне после закрытия |

Устаревший апплет Plasma на C++/QML (`ucc-tray`) исключён из целевых сборок (`-DBUILD_TRAY=OFF`, `ADR-03`); его функции полностью покрываются `ucc-desktop-tray` в KDE Plasma, Hyprland, Sway/Waybar и GNOME (при наличии SNI/AppIndicator host). Расширение `ucc-gnome` сохранено как необязательный внешний GJS D-Bus-адаптер.

### Структура Cargo Workspace (12 крейтов)

| Крейт | Тип | Назначение |
| --- | --- | --- |
| `ucc-core` | Библиотека (`#![forbid(unsafe_code)]`) | Доменные типы, профили, кривые вентиляторов, структуры телеметрии, типы ошибок |
| `ucc-contracts` | Библиотека (`#![forbid(unsafe_code)]`) | Версионируемые контракты M16 (`ActionRequest`, `CapabilityDescriptor`, `LeaseHandle`, `PrivilegeLevel`, `WriteState`) |
| `ucc-daemon-core` | Библиотека (`#![forbid(unsafe_code)]`) | Арбитр оборудования, `ProfileTxEngine`, durable-журнал (`C05`), `LeaseManager`, `StateStore`, `ActionExecutor` |
| `ucc-config` | Библиотека (`#![forbid(unsafe_code)]`) | Хранение `/etc/ucc/settings` (с резервным чтением `/etc/ucc/settings.json`) и `~/.config/ucc/settings.json`, dirfd-pinned `O_NOFOLLOW` атомарная запись с восстановлением из `.bak`, автономный импортёр |
| `ucc-hardware` | Библиотека | Определение DMI/платформы, ioctl `/dev/uwcc` (`uwcc-rs`, `is_deadman_lease_claimed`) и `tuxedo-drivers`, `OemMagicVariable` EFI MUX (`offset 0x62`), `O_NOFOLLOW` sysfs/procfs (CPU/PCI/USB/ASPM/зарядка), NVML (`libloading`, fail-closed защита `D3cold` для NVIDIA/AMD), BlueZ GATT (`PumpVoltage::V12` отклонён), абстракции Windows WMI/WinRT |
| `ucc-lighting` | Библиотека | Поклавишная RGB-подсветка клавиатуры, физическая калибровка LED Mechrevo, контроллер Lightbar и 6 анимаций уведомлений, ограничитель мощности `048D:7001` (10–100%, по умолчанию 39%), `TriggerLightbarNotification`, прямые `O_NOFOLLOW` транспорты USB `hidraw` и Windows HID (`048D:600B`, `CE00`, `7001`, `7000`) |
| `ucc-dbus` | Библиотека | Интерфейс `zbus` 5.5 (`com.uniwill.uccd` + `de.uniwill.uccd`, **137 методов / 7 сигналов**, лимит IPC `256 KiB`), клиентские прокси, Named Pipe IPC (Windows), авторизация Polkit |
| `uccd` | Бинарники | `uccd`, `ucc-hardware`, `ucc-sleep`, `ucc-import-check` |
| `ucc-cli` | Биб. + Бин. | `ucc-cli`, генерация автодополнений shell и man-страницы |
| `ucc-desktop` | Биб. + Бин. | Настольные утилиты и `ucc-desktop-tray` |
| `ucc-session-agent` | Биб. + Бин. | Интеграция с сессией и `ucc-session-agent` |
| `xtask` | Автоматизация | Сборка, установка runtime, проверка версий, `O_NOFOLLOW | O_NONBLOCK` staging развёртывания и релизные задачи (`install-runtime`, `check-versions`, `parser-check`, `arch-check`, `baseline-check`, `phase2-check`, `phase3-check`, `wiring-check`, `semantic-check`, `release`, `dist`, `dist-cli`, `build-fixtures`, `capture-gallery`) |

Изолированный workspace `tools/` содержит **9 дополнительных крейтов** для симуляции, цифрового двойника, интерактивной инспекции и постквантовой аттестации: `ucc-sim-runtime`, `ucc-spec-gen`, `ucc-safety-contract`, `ucc-cleanroom-sim`, `ucc-sim-verify`, `ucc-sim-cal`, `ucc-sim-periph`, `ucc-e6-registry` (E6 PQC `ML-DSA-87 + Ed25519`, **`40/47` верифицировано**, **`7/47` `open`**) и `ucc-stand-ui`.

---

## Разделы GUI

Интерфейс `ucc-gui` содержит 10 основных разделов и баннер предупреждения о состоянии драйвера на вкладке `Overview`:

| Раздел / состояние GUI | Содержимое |
| --- | --- |
| Overview | Телеметрия CPU/GPU, активный профиль, быстрые контролы водянки, статус драйвера |
| Profiles | Ядра и частоты CPU, лимиты мощности, TCC/Dynamic Boost, зарядка, частота экрана, клавиатура, привязка профилей |
| Cooler Settings | Температурные кривые CPU/GPU, копирование/сохранение пресетов, совместная скорость `sameSpeed` |
| Watercool Settings | Подключение Bluetooth LCT, ручное управление вентилятором и помпой, LED, кривые |
| Lighting | Объединённый раздел подсветки: подвкладки Keyboard (поклавишный RGB, яркость), Lightbar (цвет/яркость по режимам, 6 анимаций, Silent/Welcome/Test) и Logo |
| Power & Devices | Раздельные политики CPU и устройств для AC / Type-C / Battery (governor, EPP, turbo, ASPM, PCI/USB PM, Wi-Fi) |
| Battery & Processes | Расход батареи (Вт), пользовательские процессы NVIDIA, параметры запуска и частоты KDE |
| Monitor | Графики истории (температура, мощность, частоты, обороты, напряжение), масштаб и маркеры |
| Experimental | Ремаппер аппаратных WMI-клавиш и экспериментальные параметры EC/платформы |
| About | Версия и коммит сборки, версия Qt, ссылки на исходники, авторы, лицензии, журналы |
| Driver Warning | Красный баннер на `Overview` при сбое проверки `uwcc_rs` / `tuxedo-drivers` |

### Скриншоты интерфейса (`screenshots/current/`)

Сгенерированы из изолированной read-only preview-фикстуры (`1440×1000`):

| Экран | Тёмная тема | Светлая тема |
| --- | --- | --- |
| Overview | ![Overview — Dark](screenshots/current/dark/overview.png) | ![Overview — Light](screenshots/current/light/overview.png) |
| Profiles | ![Profiles — Dark](screenshots/current/dark/profiles.png) | ![Profiles — Light](screenshots/current/light/profiles.png) |
| Cooler Settings | ![Cooler Settings — Dark](screenshots/current/dark/cooler-settings.png) | ![Cooler Settings — Light](screenshots/current/light/cooler-settings.png) |
| Watercool Settings | ![Watercool Settings — Dark](screenshots/current/dark/watercool-settings.png) | ![Watercool Settings — Light](screenshots/current/light/watercool-settings.png) |
| Monitor | ![Monitor — Dark](screenshots/current/dark/monitor.png) | ![Monitor — Light](screenshots/current/light/monitor.png) |
| Lighting (Клавиатура / Lightbar / Логотип) | ![Lighting — Dark](screenshots/current/dark/lighting.png) | ![Lighting — Light](screenshots/current/light/lighting.png) |
| Power & Devices | ![Power & Devices — Dark](screenshots/current/dark/power-devices.png) | ![Power & Devices — Light](screenshots/current/light/power-devices.png) |
| Battery & Processes | ![Battery & Processes — Dark](screenshots/current/dark/battery-processes.png) | ![Battery & Processes — Light](screenshots/current/light/battery-processes.png) |
| Experimental (Display MUX и горячие клавиши) | ![Experimental — Dark](screenshots/current/dark/experimental.png) | ![Experimental — Light](screenshots/current/light/experimental.png) |
| About | ![About — Dark](screenshots/current/dark/about.png) | ![About — Light](screenshots/current/light/about.png) |
| Driver Warning | ![Driver Warning — Dark](screenshots/current/dark/driver-warning.png) | ![Driver Warning — Light](screenshots/current/light/driver-warning.png) |

---

## Сводка поддерживаемого оборудования

- **Семейства платформ**: ноутбуки Uniwill, Clevo, Mechrevo и TUXEDO, работающие через совместимые интерфейсы ядра `tuxedo-drivers` или встроенный `uwcc-rs`. Доступность функций (лимиты TDP/cTGP, поклавишный RGB, Lightbar, профили зарядки, переключатели веб-камеры/Fn Lock, Bluetooth-водянка) определяется динамически по возможностям драйвера и прошивки.
- **Основная проверенная система**: **MECHREVO YAOSHI Series-X6AR55xY** (Intel Core Ultra 9 275HX, NVIDIA RTX 5080 Laptop, CachyOS, Qt 6.12, KDE Wayland). Таблицы устройств upstream для Uniwill/Clevo/TUXEDO сохранены; полное повторное тестирование на остальных моделях не проводилось.
- **Физическая калибровка клавиатуры Mechrevo**: сохранены разреженные физические индексы LED: Enter = `56`, левый Shift = `21`, левый Ctrl = `0`.
- **Водяное охлаждение по Bluetooth (LCT)**: поддерживается на совместимых шасси Uniwill (`STELLARIS1XI04`, `STEPOL1XA04`, `STELLARIS1XI05`, `STELLARIS16I06`, `STELLARIS17I06`, `STELLARIS16A07`, `STELLARIS16I07`, `PCS_X6FR559Y`, `XNE16A25`, `XNE16E25`) через BlueZ GATT (и WinRT BLE в Windows-порту) со строгим запретом `PumpVoltage::V12`.
- **Требования к драйверу ядра**: установите либо встроенный DKMS-драйвер `uwcc-rs` (см. [`docs/UWCC_DRIVER.md`](docs/UWCC_DRIVER.md)), либо совместимые `tuxedo-drivers` и заголовки текущего ядра. Полная матрица устройств — в [`docs/HARDWARE_MATRIX.md`](docs/HARDWARE_MATRIX.md).
- **Исключённые функции**: утилита `gpu-run` не перенесена намеренно.

---

## Установка

Основной репозиторий и релизы исходного кода: `https://github.com/Frixlt/UCC` (ветка `main`).

### Arch Linux / CachyOS

#### Бинарный репозиторий (pacman / yay)

Подписанные бинарные пакеты `ucc-rusted` и `uwcc-dkms` собираются и публикуются на каждом теговом релизе в GitHub Pages (`https://frixlt.github.io/UCC/arch/$arch`). Перед подключением репозитория скачайте `ucc-rusted.gpg` и `KEY_FINGERPRINT.txt` независимо со страницы [релизов GitHub](https://github.com/Frixlt/UCC/releases/latest) и сверьте отпечаток ключа перед локальной подписью в `pacman`:

```bash
curl -fsSLO https://github.com/Frixlt/UCC/releases/latest/download/ucc-rusted.gpg
curl -fsSLO https://github.com/Frixlt/UCC/releases/latest/download/KEY_FINGERPRINT.txt
gpg --show-keys --with-fingerprint ucc-rusted.gpg
cat KEY_FINGERPRINT.txt
sudo pacman-key --add ucc-rusted.gpg
sudo pacman-key --lsign-key "$(tr -d '[:space:]' < KEY_FINGERPRINT.txt)" # после сверки с выводом gpg выше
```

Добавьте подписанный репозиторий в `/etc/pacman.conf`:

```ini
# /etc/pacman.conf
[ucc-rusted]
SigLevel = Required
Server = https://frixlt.github.io/UCC/arch/$arch
```

```bash
sudo pacman -Syu ucc-rusted uwcc-dkms
# дальнейшие обновления:
yay -Syu
```

#### Локальная сборка (`PKGBUILD`)

Корневой [`PKGBUILD`](PKGBUILD) собирает пакет `ucc-rusted` (обеспечивает `uniwill-control-center` и `frixit-control-center`, заменяет `frixit-control-center`, конфликтует с `uniwill-control-center`, `uniwill-control-center-mechrevo` и `frixit-control-center`; применяет `--remap-path-prefix` для воспроизводимой сборки):

```bash
git clone https://github.com/Frixlt/UCC.git
cd UCC
UCC_SOURCE_DIR="$PWD" makepkg -si
```

### Debian / Ubuntu (DEB)

Метаданные пакета находятся в `debian/` (требуются `debhelper >= 13`, `rustc >= 1.89`, `cargo`, `cmake >= 3.20`, `ninja-build`, `g++ >= 10`, `pkgconf`, `qt6-base-dev`, `qt6-charts-dev`, `libxcb1-dev`; runtime-зависимость обновлена до `polkitd`):

```bash
make deb
```

### Fedora / RHEL (RPM)

Спецификация пакета находится в [`ucc.spec`](ucc.spec):

```bash
make rpm
```

### Nix Flake

[`flake.nix`](flake.nix) экспортирует `packages.ucc` (по умолчанию), `overlays.default` и `nixosModules.uccd` (по умолчанию; директивы изоляции `uccd.service` и `uccd-sleep.service` синхронизированы с upstream-юнитами, пользовательские юниты подключаются через `systemd.packages` и `pkgs.linkFarm`):

```bash
nix build .#ucc
nix flake check
```

> **Примечание**: рецепты DEB, RPM и Nix поддерживаются в репозитории, но не публикуются в виде проверенных бинарных релизов.

### Сборка из исходного кода

Зависимости: Rust toolchain `>= 1.89` (в CI и [`rust-toolchain.toml`](rust-toolchain.toml) закреплена версия `1.99.1`, `profile = "minimal"`), CMake `>= 3.20`, Ninja, компилятор C++20, `qt6-base`, `qt6-charts`, `libxcb`, системные пакеты `systemd` / `dbus` / `polkit`.

```bash
git clone https://github.com/Frixlt/UCC.git
cd UCC

# 1. Сборка 7 Rust-бинарников времени выполнения и xtask
CARGO_TARGET_DIR=/tmp/ucc-cargo-target \
  cargo build --workspace --bins --release --locked

# 2. Сборка автономного Qt6 GUI (без KF6, апплет Plasma отключён, обычный режим)
cmake -S . -B /tmp/ucc-build-normal -G Ninja \
  -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_INSTALL_PREFIX=/usr \
  -DCMAKE_INSTALL_LIBDIR=lib \
  -DBUILD_GUI=ON \
  -DBUILD_TRAY=OFF \
  -DBUILD_CLI=OFF \
  -DUCC_PACKAGE_RUST_RUNTIME=ON \
  -DUCC_READ_ONLY_PREVIEW=OFF
cmake --build /tmp/ucc-build-normal --parallel 2

# 3. Проверка ldd-инвариантов автономного ucc-gui (M12.7 / ADR-01)
bash scripts/check_gui_ldd.sh /tmp/ucc-build-normal/bin/ucc-gui

# 4. Установка GUI, Rust-бинарников, автодополнений и man-страниц
sudo cmake --install /tmp/ucc-build-normal
sudo /tmp/ucc-cargo-target/release/xtask install-runtime /usr /tmp/ucc-cargo-target/release
```

---

## Быстрый старт

### Службы systemd

Включение и запуск системного демона и обработчиков сна:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now uccd.service
sudo systemctl enable uccd-sleep.service
systemctl status uccd.service
```

### Командная строка (`ucc-cli`)

```bash
ucc-cli status                  # Сводка состояния системы (CPU, GPU, вентиляторы, водянка, зарядка)
ucc-cli monitor                 # Потоковый вывод телеметрии (псевдоним: mon)
ucc-cli profile list            # Список профилей (псевдоним: prof)
ucc-cli statemap                # Привязка профилей к AC / Battery / Type-C / Water Cooler
ucc-cli fan                     # Профили и кривые вентиляторов
ucc-cli keyboard                # Состояние подсветки клавиатуры (псевдоним: kb)
ucc-cli cooler                  # Управление Bluetooth-водянкой (псевдонимы: watercooler, wc)
ucc-cli charging                # Профили и пороги зарядки батареи (псевдоним: charge)
```

### GUI, трей и сессионный агент

```bash
ucc-gui                         # Запуск окна настроек Qt6 по требованию
ucc-desktop-tray                # Запуск автономного SNI-трея (автозапуск через XDG)
ucc-session-agent               # Запуск сессионного агента (автозапуск через XDG)
```

### Режим предпросмотра (только чтение, без записи в оборудование)

Запуск `ucc-gui` на изолированной фикстуре без обращения к `/etc/ucc` и реальным устройствам:

```bash
./run-preview.sh
```

---

## Качество и безопасность

[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/Frixlt/UCC/badge)](https://scorecard.dev/viewer/?uri=github.com/Frixlt/UCC)
[![Codecov](https://codecov.io/gh/Frixlt/UCC/graph/badge.svg)](https://codecov.io/gh/Frixlt/UCC)
[![Драйвер ядра: uwcc-rs](https://img.shields.io/badge/kernel-uwcc--rs%20(no__std%20Rust)-E95420.svg)](docs/UWCC_DRIVER.md)
[![Rust MSRV 1.89 | CI 1.99.1](https://img.shields.io/badge/Rust-MSRV%201.89%20%7C%20CI%201.99.1-orange.svg)](rust-toolchain.toml)
[![GUI: C++20 / Qt6](https://img.shields.io/badge/GUI-C%2B%2B20%20%2F%20Qt6-41CD52.svg)](CMakeLists.txt)
[![Платформа: Linux x86_64 | Windows L1/L2](https://img.shields.io/badge/platform-Linux%20x86__64%20%7C%20Windows%20L1%2FL2-lightgrey.svg)](docs/rust/WINDOWS_PORT.md)

- **Автоматические метрики CI**: бейджи `Tests`, `D-Bus API` и `SPDX` в шапке обновляются автоматически из `.github/workflows/build.yml` (`scripts/badge_stats.py`) по каноническому прогону `rust-primary`, основному отчёту CTest JUnit XML (`RelWithDebInfo`), интерфейсу `crates/ucc-dbus/src/interface.rs` и проверке SPDX — с публикацией JSON в отдельную ветку `badges` только после успешных проверок `main`.
- **Цепочка поставок и покрытие кода**: все GitHub Actions закреплены по 40-символьному SHA; OpenSSF Scorecard (`.github/workflows/scorecard.yml`) загружает SARIF-отчёты в GitHub Security, Codecov (`.github/workflows/coverage.yml`) отслеживает покрытие Rust workspace через `cargo-llvm-cov`, `cargo-audit` и `cargo-deny` ([`deny.toml`](deny.toml)) проверяют уязвимости и лицензии для Linux и Windows, а `make dist` генерирует CycloneDX SBOM.

---

## Проверка и тестирование

Подтверждённые метрики CI для **`v1.2.0-rc.2`** (**`946` non-merge коммитов с `v1.1.3`**): **2 281 release-тест workspace** (`0` failed, `2` skipped) по 12 корневым крейтам, **414 тестов `sim-mode-a`**, **24 host-теста `no_std`** в `kernel/uwcc-rs/src/`, **12 offline tarball smoke-проверок**, Qt6 `ucc-gui` **RelWithDebInfo + Preview `ldd`/CTest** (28 целей CTest: 3 C++ unit-теста, 6 Python-тестов, 4 теста GNOME Shell, 12 Qt6 GUI-тестов, `libucc_dbus_async`, `test_rust_uccd_interop` и `test_gui_ldd_invariants` — отсутствие `KF6`, `QML`/`Qt6Qml`/`Qt6Quick`, `Qt6Bluetooth` и `libucc-dbus.so` по `M12.7` / `ADR-01`), а также нативный **`windows-2022` MSVC clippy + tests** (плюс кросс-проверка GNU) для **11 крейтов**. Постквантовая аттестация E6 (`ML-DSA-87 + Ed25519`): **`40/47` верифицировано**, **`7/47` `open`**; проверки `STAND.DRIVER` и `STAND.TIER2` пройдены.

В CI (на закреплённом toolchain `1.99.1` с отдельной проверкой реального MSRV `1.89.0`) также выполняются `cargo-audit`, `cargo deny --locked check` по [`deny.toml`](deny.toml), строгий 100% контроль SPDX (отслеживается бейджем CI) и воспроизводимый `make dist` + CycloneDX SBOM.

```bash
export CARGO_TARGET_DIR=/tmp/ucc-cargo-target
cargo run -p xtask -- check-versions
cargo clippy --workspace --all-targets -- -D warnings
cargo deny --locked check
dbus-run-session -- cargo test --workspace --locked --offline --no-fail-fast
```

Полные команды CTest (`normal` `-DUCC_READ_ONLY_PREVIEW=OFF` и `preview` `-DUCC_READ_ONLY_PREVIEW=ON`), Python/GNOME-наборы и чек-лист аппаратной приёмки описаны в [`docs/TESTING.md`](docs/TESTING.md).

---

## Конфигурация и инварианты безопасности

### Пути конфигурации и хранение

- **Системная конфигурация**: `/etc/ucc/settings` (основной путь, с резервным чтением `/etc/ucc/settings.json`; принадлежит `root`, создаётся или импортируется локально; персональные настройки и Bluetooth-адреса не включаются в публичные пакеты).
- **Пользовательские настройки**: `~/.config/ucc/settings.json`.
- **Атомарная запись и `O_NOFOLLOW`**: обновление конфигурации в `ucc-config` выполняется через dirfd-pinned Unix I/O (`O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC`, `openat`/`fsync`/`renameat`/`unlinkat`), отклоняет обычные и битые симлинки (`PermissionDenied`), ограничивает размер чтения и сохраняет резервную копию `.bak` только после `fsync` нового файла (устойчиво к `ENOSPC`).

### Разделение привилегий, udev и изоляция systemd

- **Граница прав**: привилегированные операции с оборудованием выполняются только в `uccd` (и служебных root-утилитах `ucc-hardware`, `ucc-sleep`). `ucc-gui`, `ucc-cli`, `ucc-desktop-tray` и `ucc-session-agent` работают от имени обычного пользователя.
- **Правила udev (`kernel/uwcc-rs/udev/99-uwcc.rules`)**: `/dev/uwcc` и USB HID-устройства подсветки (`048d:600b`, `048d:ce00`, `048d:7001`, `048d:7000`) ограничены правами `OWNER="root", GROUP="root", MODE="0600"`.
- **Авторизация Polkit и лимит IPC**: вызовы D-Bus контролируются действиями `com.uniwill.uccd.read`, `com.uniwill.uccd.control` и `com.uniwill.uccd.manage-hardware` (с резервной проверкой `de.uniwill.uccd.*`), с единой классификацией между D-Bus и Named Pipe IPC, раздельными квотами чтения per-UID / per-sender и лимитом IPC **`256 KiB`**. Активным локальным сессиям разрешено штатное управление.
- **Завершение процессов**: `ucc-desktop-tray` и `ucc-gui` завершают только NVIDIA-процессы текущего пользователя через `pidfd` после подтверждения (с повторной проверкой `start_time` и дескрипторов NVIDIA после `pidfd_open`). Привилегированный D-Bus API для завершения процессов в `uccd` отсутствует.
- **Ограничения `uccd.service` и `uccd-sleep.service`**: включены `ProtectSystem=strict`, `ProtectHome=yes`, `NoNewPrivileges=true`, `ProtectControlGroups=yes`, `RestrictNamespaces=yes`, `LockPersonality=yes`, `MemoryDenyWriteExecute=yes`, `ReadOnlyPaths=-/proc/sys -/proc/sysrq-trigger -/sys/firmware -/usr/lib/modules` (`ProtectKernelModules=yes` в `uccd-sleep.service`, `SystemCallFilter=~...@module...` в `uccd.service`), `RestrictAddressFamilies=AF_UNIX AF_NETLINK` (`AF_UNIX` в `uccd-sleep.service`) и `CapabilityBoundingSet=CAP_NET_ADMIN CAP_SYS_ADMIN CAP_LINUX_IMMUTABLE` (`CAP_SYS_ADMIN` в `uccd-sleep.service`, синхронизировано с `nix/nixos-module.nix`).

### Аппаратные и поведенческие инварианты

- **Единственный контроллер оборудования**: `uccd.service` задаёт `Conflicts=tccd.service tuxedo-power.service`. Одновременно должен работать только один аппаратный демон.
- **Аварийный возврат вентиляторов**: `uccd.service` выполняет `ExecStopPost=-/usr/lib/ucc/ucc-hardware --fan-auto`, возвращая управление вентиляторами прошивке даже при аварийном завершении демона. При сбое любого активного датчика температуры `FanController` переходит в fail-closed режим `set_fans_auto()`.
- **Защита dGPU от пробуждения (`D3cold`)**: опрос NVIDIA (NVML/NvAPI) и AMD dGPU гейтирован fail-closed проверкой `power/runtime_status == "active"` с инвалидацией кэшей по `CLOCK_BOOTTIME` при выходе из сна.
- **Поведение кривых охлаждения и водянки**: при включённом `sameSpeed` оба внутренних вентилятора используют `max(cpu_fan_duty, gpu_fan_duty)`. Состояние временных кривых доступно клиентам через read-only D-Bus метод `HasTemporaryFanCurves`, состояние dead-man lease — через `is_deadman_lease_claimed`. Ручные значения Fan/Pump для водянки применяются немедленно и сохраняются в системном профиле; режим `Auto` возвращает управление температурным кривым; `PumpVoltage::V12` строго запрещён на всех уровнях.
- **Раздельное управление вентиляторами.** Если снять галку `Same fan speed for all fans` и применить профиль, UCC рассчитывает скорость по отдельной кривой для каждого вентилятора. На платах `0x1A` с RamFan 1.5 (`0–100%`) при целях CPU 100 % и GPU 30 % вентилятор GPU сохраняет цель 30 % без активации общего Boost (изоляция Boost). Включённый вручную Fan Boost выводит оба вентилятора на максимум. [Условия автоматического Boost и защиты](docs/HARDWARE_MATRIX.md#ramfan-control).
- **Display MUX и график в Qt.** Управление EFI MUX через `OemMagicVariable` использует смещение `offset 0x62`. В Qt `Target` показывает значение выбранной кривой при текущей температуре; фактическая скорость может отличаться из-за сглаживания и температурной защиты. Вкладки `Profiles` и `Cooler Settings` распознают старые ссылки на кривые по уникальному имени. При сообщении `Fan profile unavailable` на вкладке `Profiles` можно менять другие настройки; исходная ссылка и таблицы в профиле останутся без изменений.
- **Приоритет политик питания**: ручной режим питания (`AC` / `Type-C` / `Battery`) имеет приоритет над автоматическим определением физического источника. Запросы D-Bus-приложений привязаны к соединению, могут повышать эффективный режим и автоматически снимаются при отключении клиента. При включённом управлении политиками устройств его параметры CPU имеют приоритет над активным профилем.
- **Приватность, уведомления и ограничитель мощности Lightbar**: устройство `048D:7001` поддерживает ограничитель мощности (`10–100%`, по умолчанию `39%`) и запуск анимаций через `TriggerLightbarNotification`. Режим `Flash (stays off)` удерживает Lightbar выключенным между уведомлениями после Save, смены питания и запуска демона. Режим `Silent` подавляет обычные анимации; `Test` обходит `Silent` и использует сохранённые параметры эффективного режима питания. Текст уведомлений в `uccd` не передаётся.

---

## Индекс документации

| Документ | Содержание |
| --- | --- |
| [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) | Архитектура системы, границы крейтов, модель сериализации команд, `ADR-01` / `ADR-03` |
| [`docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md`](docs/architecture/UCC_V1_1_TO_V2_0_MASTER_PLAN.md) | Архитектурный мастер-план развития `v1.1` → `v2.0` |
| [`docs/hardening/`](docs/hardening/) | Журналы аудита hardening `v1.0.0 GA` ([Agent 1](docs/hardening/v1.0-agent1.md), [Agent 2](docs/hardening/v1.0-agent2.md), [Agent 3](docs/hardening/v1.0-agent3.md), [Agent 4](docs/hardening/v1.0-agent4.md)) |
| [`docs/HARDWARE_MATRIX.md`](docs/HARDWARE_MATRIX.md) | Поддерживаемые шасси Uniwill/Clevo/Mechrevo/TUXEDO, проверки возможностей, калибровка LED |
| [`docs/UWCC_DRIVER.md`](docs/UWCC_DRIVER.md) | Встроенный драйвер ядра `uwcc-rs` на Rust `no_std` (`/dev/uwcc`, `GPL-2.0-only`, `SMRW`, `PWUP`, `RamFan 1.5`, `hwmon`, DKMS) |
| [`docs/rust/WINDOWS_PORT.md`](docs/rust/WINDOWS_PORT.md) | Архитектура порта Windows L1/L2 (`ADR-06`): Named Pipe IPC, `WindowsWmiEcBackend`, WinRT BLE, Windows HID, CI |
| [`docs/DBUS_API.md`](docs/DBUS_API.md) | Полный справочник `com.uniwill.uccd` / `de.uniwill.uccd` (137 методов включая `HasTemporaryFanCurves`, 7 сигналов, действия Polkit) |
| [`docs/CLI_REFERENCE.md`](docs/CLI_REFERENCE.md) | Подкоманды `ucc-cli`, флаги, схемы JSON-вывода, коды возврата |
| [`docs/BUILDING.md`](docs/BUILDING.md) | Зависимости сборки, параметры CMake/Cargo, упаковка (Arch/DEB/RPM/Nix), режим предпросмотра |
| [`docs/TESTING.md`](docs/TESTING.md) | Тесты workspace (2 281 workspace / 414 sim-mode-a / 24 kernel Rust / 12 tarball smoke / 28 CTest), `ldd`-инварианты `ucc-gui`, D-Bus interop, фикстуры аудита GUI |
| [`docs/MIGRATION_AND_RECOVERY.md`](docs/MIGRATION_AND_RECOVERY.md) | Автономная миграция настроек, резервное копирование, откат, восстановление драйвера ядра |
| [`docs/COMPARISON.md`](docs/COMPARISON.md) | Функциональное и архитектурное сравнение с `0.3.0`, upstream UCC Revorked (`eb98bfa`) и 6 утилитами |
| [`docs/releases/1.2.0-rc.3.ru.md`](docs/releases/1.2.0-rc.3.ru.md) | Заметки о canary пре-релизе `v1.2.0-rc.3` ([EN](docs/releases/1.2.0-rc.3.md)) |
| [`docs/releases/1.2.0-rc.2.ru.md`](docs/releases/1.2.0-rc.2.ru.md) | Заметки о canary пре-релизе `v1.2.0-rc.2` ([EN](docs/releases/1.2.0-rc.2.md)) |
| [`docs/releases/1.2.0.ru.md`](docs/releases/1.2.0.ru.md) | Заметки о релизе `v1.2.0` ([EN](docs/releases/1.2.0.md)) |
| [`docs/releases/1.1.3.ru.md`](docs/releases/1.1.3.ru.md) | Заметки о релизе `v1.1.3` ([EN](docs/releases/1.1.3.md)) |
| [`docs/releases/1.0.1.ru.md`](docs/releases/1.0.1.ru.md) | Заметки о хотфикс-релизе `v1.0.1` ([EN](docs/releases/1.0.1.md)) |
| [`docs/releases/1.0.0.ru.md`](docs/releases/1.0.0.ru.md) | Заметки о релизе `v1.0.0` GA ([EN](docs/releases/1.0.0.md)) |
| [`docs/releases/1.0.0-rc2.ru.md`](docs/releases/1.0.0-rc2.ru.md) | Заметки о пре-релизе `v1.0.0-rc2` и сравнение `rc1` vs `rc2` ([EN](docs/releases/1.0.0-rc2.md)) |
| [`docs/releases/1.0.0-rc1.ru.md`](docs/releases/1.0.0-rc1.ru.md) | Заметки о пре-релизе `v1.0.0-rc1` и сравнение `main (0.3.0)` vs `1.0.0-rc1` ([EN](docs/releases/1.0.0-rc1.md)) |
| [`CHANGELOG.md`](CHANGELOG.md) | История релизов (`1.2.0-rc.3`, `1.2.0-rc.2`, `1.2.0-rc.1`, `1.2.0`, `1.1.3`, `1.0.1`, `1.0.0`, `1.0.0-rc2`, `1.0.0-rc1`, `0.3.0`, upstream `0.2.0`) |
| [`docs/AI_AGENT_GUIDE.md`](docs/AI_AGENT_GUIDE.md) | Навигация по кодовой базе, тестовые стенды и ограничения для автоматизированных агентов |
| [`AGENTS.md`](AGENTS.md) | Правила коммитов, обязательные проверки Cargo, требования к фикстурам и привилегиям |

---

## Происхождение и лицензия

`ucc-rusted` сохраняет авторские заголовки, историю Git и уведомления об открытом ПО из проектов:

- [`noteMASTER11/UCC-Revorked`](https://github.com/noteMASTER11/UCC-Revorked) (базовый коммит upstream `eb98bfa`)
- [`nanomatters/ucc`](https://github.com/nanomatters/ucc) (исходная основа Uniwill Control Center)
- [`tuxedocomputers/tuxedo-control-center`](https://github.com/tuxedocomputers/tuxedo-control-center) (слой TUXEDO IO; внешние модули ядра распространяются под собственными лицензиями)

Подробная история происхождения и список сторонних компонентов приведены в [`PROJECT_ORIGINS.md`](PROJECT_ORIGINS.md) и [`THIRD_PARTY.md`](THIRD_PARTY.md).

Автор / мейнтейнер: **frixit** `<05mba0622@gmail.com>`. Пользовательский стек и GUI распространяются под **GPL-3.0-or-later** ([`COPYING`](COPYING)); встроенный модуль ядра (`kernel/uwcc-rs/`) — под **GPL-2.0-only** (`WITH Linux-syscall-note` для UAPI-заголовков).
