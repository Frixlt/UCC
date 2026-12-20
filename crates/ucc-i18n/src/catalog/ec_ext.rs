// SPDX-License-Identifier: GPL-3.0-or-later
use super::Message::{self, *};
use crate::Language::{self, *};

pub(super) const fn text(lang: Language, key: Message) -> Option<&'static str> {
    Some(match (lang, key) {
        (En, EcControlsTitle) => "Extended EC controls",
        (Ru, EcControlsTitle) => "Расширенные функции EC",
        (En, EcWinKeyLock) => "Win-Key lock",
        (Ru, EcWinKeyLock) => "Блокировка клавиши Win",
        (En, EcTouchpadLock) => "Touchpad lock",
        (Ru, EcTouchpadLock) => "Блокировка тачпада",
        (En, EcTypeCPriority) => "Type-C power priority",
        (Ru, EcTypeCPriority) => "Приоритет питания Type-C",
        (En, EcTypeCPriorityCharging) => "Charging",
        (Ru, EcTypeCPriorityCharging) => "Зарядка",
        (En, EcTypeCPriorityPerformance) => "Performance",
        (Ru, EcTypeCPriorityPerformance) => "Производительность",
        (En, EcAcAutoBoot) => "AC auto-boot",
        (Ru, EcAcAutoBoot) => "Автовключение от сети AC",
        (En, EcLightbarPowerLimit) => "Lightbar power limit",
        (Ru, EcLightbarPowerLimit) => "Лимит мощности подсветки",
        (En, EcLightbarBattery) => "Lightbar battery indicator",
        (Ru, EcLightbarBattery) => "Индикатор батареи (RGB)",
        (En, EcStorageDrain) => "Storage drain",
        (Ru, EcStorageDrain) => "Разряд для хранения",
        (En, EcStorageDrainStart) => "Start drain",
        (Ru, EcStorageDrainStart) => "Запустить разряд",
        (En, EcStorageDrainStop) => "Stop drain",
        (Ru, EcStorageDrainStop) => "Остановить разряд",
        (En, EcFanSwitchSpeed) => "Fan-switch speed",
        (Ru, EcFanSwitchSpeed) => "Переключатель скорости кулера",
        (En, EcTccTargetTempAmd) => "AMD TCC target temperature",
        (Ru, EcTccTargetTempAmd) => "Целевая температура AMD TCC",
        (En, EcDiagnosticsTitle) => "EC diagnostics",
        (Ru, EcDiagnosticsTitle) => "Диагностика EC",
        (En, EcUnavailable) => "Unavailable",
        (Ru, EcUnavailable) => "Недоступно",
        _ => return None,
    })
}
