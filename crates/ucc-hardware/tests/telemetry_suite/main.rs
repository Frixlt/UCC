// SPDX-License-Identifier: GPL-3.0-or-later

#[cfg(target_os = "linux")]
mod common;
mod cpu_and_igpu;
mod history_and_collector;
#[cfg(target_os = "linux")]
mod nvidia_nvml_nvapi;
