# Changelog

## 1.0.0-rc1 — 2026-11-29

Полный переход runtime-стека на Rust (`uccd`, `ucc-cli`, `ucc-desktop-tray`,
`ucc-session-agent`, `ucc-sleep`, `ucc-hardware`, `ucc-lighting`, `uwcc-rs`).
Linux-first релиз (поддержка Windows находится на уровне L1/L2 сборки и
контрактных тестов базовых крейтов `ucc-core`, `ucc-config`, `ucc-dbus`).

- **Ядро и железо:** новый драйвер ядра `uwcc-rs` (Rust-for-Linux) с проверкой
  UAPI/ABI, кольцевым буфером WMI-событий и поддержкой `KEY_F14`; усиленная
  обработка sysfs (`O_NOFOLLOW`), NVML D3cold-безопасность и откат на сбоях.
- **Демон и конфигурация:** атомарная `openat`/`renameat`-персистентность с
  защитой от TOCTOU и симлинков, `uccd` + `uccd-sleep` для сохранения настроек
  через suspend/hibernate.
- **UI и клиенты:** Qt6-интерфейс (асинхронные D-Bus вызовы, live-лимиты CPU/dGPU,
  слайдер TCC, режим кнопки `0x00B0`), Rust CLI, SNI-трей, сессионный агент и
  расширение GNOME Shell.
- **Сборка и безопасность:** `cargo-audit`, `cargo-deny`, reproducible `make dist`
  с vendored-зависимостями, SBOM/манифест релиза и пакеты Arch/Debian/RPM/NixOS.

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
