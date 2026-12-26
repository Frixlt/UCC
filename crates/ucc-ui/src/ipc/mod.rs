// SPDX-License-Identifier: GPL-3.0-or-later
//! Only this module creates real transports. No retries of uncertain mutations.

mod ec_ext;
mod protocol;
mod telemetry;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

pub use protocol::{collect, decode, sleeping, Call, Client, Data, Reply, Route, Update, Work};
#[cfg(test)]
pub use telemetry::compute_cpu_load_json;
pub use telemetry::{apply_l2_cache_map_to_topology, parse_cpu_load_l2_json};

#[cfg(target_os = "linux")]
pub use linux::{watch_power, Live};

#[cfg(windows)]
pub use windows::Live;

/// Returns `true` when `UCC_READ_ONLY_PREVIEW` enables read-only preview mode.
pub(crate) fn parse_read_only_preview_env(val: Option<&str>) -> bool {
    val.is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

/// Checks the process environment for `UCC_READ_ONLY_PREVIEW=1`.
pub fn is_read_only_preview() -> bool {
    parse_read_only_preview_env(std::env::var("UCC_READ_ONLY_PREVIEW").ok().as_deref())
}

/// Centralized wall-clock helper so timestamps come from one replaceable source.
#[allow(clippy::disallowed_methods)]
pub(crate) fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
