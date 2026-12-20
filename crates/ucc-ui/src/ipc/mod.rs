// SPDX-License-Identifier: GPL-3.0-or-later
//! Only this module creates real transports. No retries of uncertain mutations.

mod protocol;
mod telemetry;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

pub use protocol::{collect, decode, sleeping, Call, Client, Data, Reply, Route, Update, Work};
pub use telemetry::{compute_cpu_load_json, CpuStatSnapshot};

#[cfg(any(target_os = "linux", test))]
pub(crate) use telemetry::enrich_topology_l2_json;

#[cfg(target_os = "linux")]
pub use linux::{watch_power, Live};

#[cfg(windows)]
pub use windows::Live;

/// Centralized wall-clock helper so timestamps come from one replaceable source.
pub(crate) fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
