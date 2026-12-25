// SPDX-License-Identifier: GPL-3.0-or-later
//! NVIDIA GPU tuning & undervolting CLI command (`ucc-cli dgpu-tuning`).

use crate::client::CliClient;
#[cfg(not(windows))]
use crate::client::{emit_rpc_error, run_raw_json_query};
use crate::format::err_json;
#[cfg(not(windows))]
use crate::outln;
use clap::Subcommand;
#[cfg(not(windows))]
use serde_json::json;

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum DgpuTuningAction {
    /// Show current NVIDIA GPU tuning state and V/F curve (`GetDGpuTuningJSON`)
    Status,

    /// Apply core/VRAM clock offsets and optional locked clock bounds (`SetDGpuTuningJSON`)
    Set {
        /// Core clock offset in MHz (negative for underclock, positive for overclock)
        #[arg(long = "core-offset", allow_hyphen_values = true)]
        core_offset: i32,
        /// Memory clock offset in MHz (VRAM OC)
        #[arg(long = "mem-offset", allow_hyphen_values = true)]
        mem_offset: i32,
        /// Optional minimum locked core clock in MHz
        #[arg(long = "lock-min")]
        lock_min: Option<u32>,
        /// Optional maximum locked core clock in MHz
        #[arg(long = "lock-max")]
        lock_max: Option<u32>,
    },

    /// Apply 1-click V/F curve flatten undervolt (`SetDGpuTuningJSON` with `undervoltFlatten`)
    Undervolt {
        /// Boost frequency offset applied to V/F curve in MHz
        #[arg(long = "boost", allow_hyphen_values = true)]
        boost: i32,
        /// Target maximum voltage cap in mV
        #[arg(long = "max-mv")]
        max_mv: u32,
        /// Optional memory clock offset in MHz
        #[arg(long = "mem-offset", allow_hyphen_values = true)]
        mem_offset: Option<i32>,
    },

    /// Reset all NVIDIA GPU clock offsets, locked clocks, and V/F curve to stock (`ResetDGpuTuning`)
    Reset,
}

pub fn is_write_action(action: &DgpuTuningAction) -> bool {
    !matches!(action, DgpuTuningAction::Status)
}

#[cfg(windows)]
pub async fn run_dgpu_tuning(
    _client: &CliClient,
    _action: &DgpuTuningAction,
    json_mode: bool,
) -> Result<(), i32> {
    Err(err_json(
        "dGPU tuning D-Bus commands are not supported on Windows",
        json_mode,
        1,
    ))
}

#[cfg(not(windows))]
fn build_dgpu_tuning_payload(action: &DgpuTuningAction) -> Result<Option<String>, String> {
    match action {
        DgpuTuningAction::Status | DgpuTuningAction::Reset => Ok(None),
        DgpuTuningAction::Set {
            core_offset,
            mem_offset,
            lock_min,
            lock_max,
        } => {
            if lock_min.is_some() != lock_max.is_some() {
                return Err(
                    "both --lock-min and --lock-max must be specified together".to_string(),
                );
            }
            if let (Some(min), Some(max)) = (lock_min, lock_max) {
                if min > max {
                    return Err(format!(
                        "--lock-min ({min} MHz) cannot exceed --lock-max ({max} MHz)"
                    ));
                }
            }
            let mut payload = json!({
                "coreOffsetMhz": core_offset,
                "memOffsetMhz": mem_offset,
            });
            if let (Some(min), Some(max)) = (lock_min, lock_max) {
                payload["lockedMinMhz"] = json!(min);
                payload["lockedMaxMhz"] = json!(max);
            }
            Ok(Some(payload.to_string()))
        }
        DgpuTuningAction::Undervolt {
            boost,
            max_mv,
            mem_offset,
        } => {
            let mut payload = json!({
                "undervoltFlatten": {
                    "boostOffsetMhz": boost,
                    "maxVoltageMv": max_mv,
                }
            });
            if let Some(mem) = mem_offset {
                payload["memOffsetMhz"] = json!(mem);
            }
            Ok(Some(payload.to_string()))
        }
    }
}

#[cfg(not(windows))]
async fn build_uccd_proxy(client: &CliClient, json_mode: bool) -> Result<ucc_dbus::UccdProxy<'static>, i32> {
    let proxy = client.proxy().inner();
    let conn = proxy.connection().clone();
    let dest = proxy.destination().to_owned();
    let path = proxy.path().to_owned();
    ucc_dbus::UccdProxy::builder(&conn)
        .destination(dest)
        .and_then(|b| b.path(path))
        .map_err(|err| emit_rpc_error(&err, "Could not build dGPU tuning proxy", json_mode))?
        .build()
        .await
        .map_err(|err| emit_rpc_error(&err, "Could not build dGPU tuning proxy", json_mode))
}

#[cfg(not(windows))]
pub async fn run_dgpu_tuning(
    client: &CliClient,
    action: &DgpuTuningAction,
    json_mode: bool,
) -> Result<(), i32> {
    let proxy = build_uccd_proxy(client, json_mode).await?;

    match action {
        DgpuTuningAction::Status => {
            run_raw_json_query(proxy.get_dgpu_tuning_json(), "dGPU tuning status", json_mode).await
        }
        DgpuTuningAction::Set { .. } | DgpuTuningAction::Undervolt { .. } => {
            let payload = build_dgpu_tuning_payload(action)
                .map_err(|msg| err_json(&msg, json_mode, 2))?
                .unwrap_or_else(|| "{}".to_string());
            let ok = proxy
                .set_dgpu_tuning_json(&payload)
                .await
                .map_err(|err| emit_rpc_error(&err, "Could not apply dGPU tuning", json_mode))?;
            if json_mode {
                outln!("{}", json!({ "ok": ok }))
            } else if ok {
                outln!("dGPU tuning applied.")
            } else {
                Err(err_json("Failed to apply dGPU tuning", json_mode, 1))
            }
        }
        DgpuTuningAction::Reset => {
            let ok = proxy
                .reset_dgpu_tuning()
                .await
                .map_err(|err| emit_rpc_error(&err, "Could not reset dGPU tuning", json_mode))?;
            if json_mode {
                outln!("{}", json!({ "ok": ok }))
            } else if ok {
                outln!("dGPU tuning reset to stock.")
            } else {
                Err(err_json("Failed to reset dGPU tuning", json_mode, 1))
            }
        }
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn builds_set_and_undervolt_payloads_and_rejects_half_locked_clocks() {
        let p = build_dgpu_tuning_payload(&DgpuTuningAction::Set {
            core_offset: 120,
            mem_offset: 500,
            lock_min: Some(300),
            lock_max: Some(2500),
        })
        .unwrap()
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&p).unwrap();
        assert_eq!(v["coreOffsetMhz"], 120);
        assert_eq!(v["memOffsetMhz"], 500);
        assert_eq!(v["lockedMinMhz"], 300);
        assert_eq!(v["lockedMaxMhz"], 2500);

        assert!(build_dgpu_tuning_payload(&DgpuTuningAction::Set {
            core_offset: 0,
            mem_offset: 0,
            lock_min: Some(300),
            lock_max: None,
        })
        .is_err());
        assert!(build_dgpu_tuning_payload(&DgpuTuningAction::Set {
            core_offset: 0,
            mem_offset: 0,
            lock_min: Some(2600),
            lock_max: Some(2500),
        })
        .is_err());

        let uv = build_dgpu_tuning_payload(&DgpuTuningAction::Undervolt {
            boost: 210,
            max_mv: 925,
            mem_offset: Some(400),
        })
        .unwrap()
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&uv).unwrap();
        assert_eq!(v["undervoltFlatten"]["boostOffsetMhz"], 210);
        assert_eq!(v["undervoltFlatten"]["maxVoltageMv"], 925);
        assert_eq!(v["memOffsetMhz"], 400);
    }
}
