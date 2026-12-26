// SPDX-License-Identifier: GPL-3.0-or-later
//! NVIDIA GPU tuning & undervolting CLI command (`ucc-cli dgpu-tuning`).

use crate::client::CliClient;
#[cfg(not(windows))]
use crate::client::{emit_rpc_error, run_raw_json_query, with_write_rpc_timeout};
use crate::format::err_json;
#[cfg(not(windows))]
use crate::outln;
use clap::Subcommand;
#[cfg(not(windows))]
use serde_json::json;

/// Conservative pre-D-Bus CLI bounds aligned with `ucc_hardware::nvml_tuning`.
pub const MIN_CORE_OFFSET_MHZ: i32 = -1000;
pub const MAX_CORE_OFFSET_MHZ: i32 = 1000;
pub const MIN_MEM_OFFSET_MHZ: i32 = -2000;
pub const MAX_MEM_OFFSET_MHZ: i32 = 3000;
pub const MIN_VF_OFFSET_MHZ: i32 = -1000;
pub const MAX_VF_OFFSET_MHZ: i32 = 500;
pub const MIN_LOCKED_CLOCK_MHZ: u32 = 1;
pub const MAX_LOCKED_CLOCK_MHZ: u32 = 5000;
pub const MIN_MAX_VOLTAGE_MV: u32 = 1;
pub const MAX_MAX_VOLTAGE_MV: u32 = 1500;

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

/// Validates `dgpu-tuning` CLI arguments locally before opening a D-Bus connection.
pub fn validate_dgpu_tuning_action(action: &DgpuTuningAction) -> Result<(), String> {
    match action {
        DgpuTuningAction::Status | DgpuTuningAction::Reset => Ok(()),
        DgpuTuningAction::Set {
            core_offset,
            mem_offset,
            lock_min,
            lock_max,
        } => {
            if !(MIN_CORE_OFFSET_MHZ..=MAX_CORE_OFFSET_MHZ).contains(core_offset) {
                return Err(format!(
                    "--core-offset ({core_offset} MHz) out of allowed range {MIN_CORE_OFFSET_MHZ}..={MAX_CORE_OFFSET_MHZ}"
                ));
            }
            if !(MIN_MEM_OFFSET_MHZ..=MAX_MEM_OFFSET_MHZ).contains(mem_offset) {
                return Err(format!(
                    "--mem-offset ({mem_offset} MHz) out of allowed range {MIN_MEM_OFFSET_MHZ}..={MAX_MEM_OFFSET_MHZ}"
                ));
            }
            if lock_min.is_some() != lock_max.is_some() {
                return Err("both --lock-min and --lock-max must be specified together".to_string());
            }
            if let (Some(min), Some(max)) = (lock_min, lock_max) {
                if !(MIN_LOCKED_CLOCK_MHZ..=MAX_LOCKED_CLOCK_MHZ).contains(min) {
                    return Err(format!(
                        "--lock-min ({min} MHz) must be in {MIN_LOCKED_CLOCK_MHZ}..={MAX_LOCKED_CLOCK_MHZ}"
                    ));
                }
                if !(MIN_LOCKED_CLOCK_MHZ..=MAX_LOCKED_CLOCK_MHZ).contains(max) {
                    return Err(format!(
                        "--lock-max ({max} MHz) must be in {MIN_LOCKED_CLOCK_MHZ}..={MAX_LOCKED_CLOCK_MHZ}"
                    ));
                }
                if min > max {
                    return Err(format!(
                        "--lock-min ({min} MHz) cannot exceed --lock-max ({max} MHz)"
                    ));
                }
            }
            Ok(())
        }
        DgpuTuningAction::Undervolt {
            boost,
            max_mv,
            mem_offset,
        } => {
            if !(MIN_VF_OFFSET_MHZ..=MAX_VF_OFFSET_MHZ).contains(boost) {
                return Err(format!(
                    "--boost ({boost} MHz) out of allowed range {MIN_VF_OFFSET_MHZ}..={MAX_VF_OFFSET_MHZ}"
                ));
            }
            if !(MIN_MAX_VOLTAGE_MV..=MAX_MAX_VOLTAGE_MV).contains(max_mv) {
                return Err(format!(
                    "--max-mv ({max_mv} mV) must be in {MIN_MAX_VOLTAGE_MV}..={MAX_MAX_VOLTAGE_MV}"
                ));
            }
            if let Some(mem) = mem_offset {
                if !(MIN_MEM_OFFSET_MHZ..=MAX_MEM_OFFSET_MHZ).contains(mem) {
                    return Err(format!(
                        "--mem-offset ({mem} MHz) out of allowed range {MIN_MEM_OFFSET_MHZ}..={MAX_MEM_OFFSET_MHZ}"
                    ));
                }
            }
            Ok(())
        }
    }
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
    validate_dgpu_tuning_action(action)?;
    match action {
        DgpuTuningAction::Status | DgpuTuningAction::Reset => Ok(None),
        DgpuTuningAction::Set {
            core_offset,
            mem_offset,
            lock_min,
            lock_max,
        } => {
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
fn format_dgpu_write_result(
    ok: bool,
    success_msg: &str,
    failure_msg: &str,
    json_mode: bool,
) -> Result<(), i32> {
    if !ok {
        return Err(err_json(failure_msg, json_mode, 1));
    }
    if json_mode {
        outln!("{}", json!({ "ok": true }))
    } else {
        outln!("{success_msg}")
    }
}

#[cfg(not(windows))]
async fn build_uccd_proxy(
    client: &CliClient,
    json_mode: bool,
) -> Result<ucc_dbus::UccdProxy<'static>, i32> {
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
    match action {
        DgpuTuningAction::Status => {
            let proxy = build_uccd_proxy(client, json_mode).await?;
            run_raw_json_query(
                proxy.get_dgpu_tuning_json(),
                "dGPU tuning status",
                json_mode,
            )
            .await
        }
        DgpuTuningAction::Set { .. } | DgpuTuningAction::Undervolt { .. } => {
            let payload = build_dgpu_tuning_payload(action)
                .map_err(|msg| err_json(&msg, json_mode, 1))?
                .unwrap_or_else(|| "{}".to_string());
            client.ensure_writable(json_mode)?;
            let proxy = build_uccd_proxy(client, json_mode).await?;
            let ok = with_write_rpc_timeout(proxy.set_dgpu_tuning_json(&payload))
                .await
                .map_err(|err| emit_rpc_error(&err, "Could not apply dGPU tuning", json_mode))?;
            format_dgpu_write_result(
                ok,
                "dGPU tuning applied.",
                "Failed to apply dGPU tuning",
                json_mode,
            )
        }
        DgpuTuningAction::Reset => {
            client.ensure_writable(json_mode)?;
            let proxy = build_uccd_proxy(client, json_mode).await?;
            let ok = with_write_rpc_timeout(proxy.reset_dgpu_tuning())
                .await
                .map_err(|err| emit_rpc_error(&err, "Could not reset dGPU tuning", json_mode))?;
            format_dgpu_write_result(
                ok,
                "dGPU tuning reset to stock.",
                "Failed to reset dGPU tuning",
                json_mode,
            )
        }
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use crate::cli::{Cli, Commands};
    use clap::Parser;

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

    #[test]
    fn rejects_zero_clocks_zero_voltage_and_extreme_offsets() {
        assert!(validate_dgpu_tuning_action(&DgpuTuningAction::Set {
            core_offset: 0,
            mem_offset: 0,
            lock_min: Some(0),
            lock_max: Some(0),
        })
        .is_err());
        assert!(validate_dgpu_tuning_action(&DgpuTuningAction::Set {
            core_offset: 50_000,
            mem_offset: 0,
            lock_min: None,
            lock_max: None,
        })
        .is_err());
        assert!(validate_dgpu_tuning_action(&DgpuTuningAction::Set {
            core_offset: 0,
            mem_offset: -50_000,
            lock_min: None,
            lock_max: None,
        })
        .is_err());
        assert!(validate_dgpu_tuning_action(&DgpuTuningAction::Undervolt {
            boost: 100,
            max_mv: 0,
            mem_offset: None,
        })
        .is_err());
        assert!(validate_dgpu_tuning_action(&DgpuTuningAction::Undervolt {
            boost: 100,
            max_mv: 99_999,
            mem_offset: None,
        })
        .is_err());
        assert!(validate_dgpu_tuning_action(&DgpuTuningAction::Undervolt {
            boost: 50_000,
            max_mv: 900,
            mem_offset: None,
        })
        .is_err());
    }

    #[test]
    fn clap_parses_negative_offsets_and_write_rejection_returns_exit_1() {
        let cli = Cli::try_parse_from([
            "ucc-cli",
            "--json",
            "dgpu-tuning",
            "set",
            "--core-offset",
            "-50",
            "--mem-offset",
            "-500",
        ])
        .expect("negative offsets must parse");
        assert!(cli.json);
        match cli.command {
            Some(Commands::DgpuTuning {
                action:
                    DgpuTuningAction::Set {
                        core_offset,
                        mem_offset,
                        ..
                    },
            }) => {
                assert_eq!(core_offset, -50);
                assert_eq!(mem_offset, -500);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let uv = Cli::try_parse_from([
            "ucc-cli",
            "dgpu-tuning",
            "undervolt",
            "--boost",
            "-100",
            "--max-mv",
            "900",
        ])
        .expect("negative boost must parse");
        match uv.command {
            Some(Commands::DgpuTuning {
                action: DgpuTuningAction::Undervolt { boost, max_mv, .. },
            }) => {
                assert_eq!(boost, -100);
                assert_eq!(max_mv, 900);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        assert_eq!(
            format_dgpu_write_result(false, "ok", "Failed to apply dGPU tuning", true),
            Err(1)
        );
        assert_eq!(
            format_dgpu_write_result(false, "ok", "Failed to reset dGPU tuning", false),
            Err(1)
        );
    }
}
