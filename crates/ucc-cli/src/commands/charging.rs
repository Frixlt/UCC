// SPDX-License-Identifier: GPL-3.0-or-later
//! Charging command implementation.

use crate::cli::ChargingAction;
use crate::client::pick_primary_rpc_error;
use crate::client::{
    emit_rpc_error, format_access_denied_error, is_access_denied, is_transport_error,
    with_write_rpc_timeout, CliClient,
};
use crate::format::*;
use crate::outln;
use serde_json::{json, Value};
use std::future::Future;

/// Ordering strategy when updating both charge start and end thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThresholdWriteOrder {
    /// Write `end` threshold first, then `start` threshold.
    EndThenStart,
    /// Write `start` threshold first, then `end` threshold.
    StartThenEnd,
}

/// Choose the initial write order for `(start, end)` given optional previous thresholds.
///
/// Writes `start` first whenever the new `end` is lower than the previous `end` or
/// less than or equal to the previous `start` (which would otherwise violate `start < end`
/// during the intermediate write).
pub fn choose_threshold_write_order(
    prev_start: Option<i32>,
    prev_end: Option<i32>,
    end: i32,
) -> ThresholdWriteOrder {
    if prev_end.is_some_and(|pe| end < pe) || prev_start.is_some_and(|ps| end <= ps) {
        ThresholdWriteOrder::StartThenEnd
    } else {
        ThresholdWriteOrder::EndThenStart
    }
}

/// Outcome of attempting to roll back the first threshold write after the second write fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackStatus {
    /// No rollback was performed (no valid previous threshold was available to restore).
    NotNeeded,
    /// The previous threshold was restored successfully.
    Succeeded,
    /// Restoring the previous threshold failed or was rejected by the daemon.
    Failed,
}

/// Build the JSON payload emitted when `charging set-thresholds` runs on end-only hardware
/// and skips applying the requested start threshold.
pub fn end_only_partial_apply_json(warning: &str) -> Value {
    json!({
        "ok": true,
        "partial": true,
        "appliedStart": false,
        "appliedEnd": true,
        "warning": warning,
    })
}

/// Format an accurate error message reflecting the second-write failure and rollback outcome.
pub fn format_threshold_rollback_error(
    failed_label: &str,
    rollback_label: &str,
    write_err: Option<&str>,
    rollback: RollbackStatus,
) -> String {
    let rb_note = match rollback {
        RollbackStatus::NotNeeded => {
            format!("rollback not performed: no previous {rollback_label} threshold available")
        }
        RollbackStatus::Succeeded => format!("rolled back {rollback_label} threshold"),
        RollbackStatus::Failed => format!("failed to roll back {rollback_label} threshold"),
    };
    match write_err {
        Some(err) => format!("failed to set charge {failed_label} threshold ({rb_note}): {err}"),
        None => format!("failed to set charge {failed_label} threshold ({rb_note})"),
    }
}

async fn attempt_rollback<F, Fut>(prev: Option<i32>, label: &str, write_fn: F) -> RollbackStatus
where
    F: FnOnce(i32) -> Fut,
    Fut: Future<Output = zbus::Result<bool>>,
{
    let Some(prev_val) = prev else {
        return RollbackStatus::NotNeeded;
    };
    match with_write_rpc_timeout(write_fn(prev_val)).await {
        Ok(true) => RollbackStatus::Succeeded,
        Ok(false) => {
            write_stderr_line(&format!(
                "Error: failed to roll back {label} threshold to {prev_val} (daemon rejected)"
            ));
            RollbackStatus::Failed
        }
        Err(err) => {
            write_stderr_line(&format!(
                "Error: failed to roll back {label} threshold to {prev_val}: {err}"
            ));
            RollbackStatus::Failed
        }
    }
}

fn describe_second_write_err(res: &zbus::Result<bool>) -> Option<String> {
    match res {
        Err(err) if is_access_denied(err) => Some(format_access_denied_error(err)),
        Err(err) => Some(err.to_string()),
        Ok(_) => None,
    }
}

fn second_write_exit_code(res: &zbus::Result<bool>) -> i32 {
    match res {
        Err(err) if is_transport_error(err) => 2,
        _ => 1,
    }
}

async fn write_start_then_end(
    client: &CliClient,
    start: i32,
    end: i32,
    prev_start: Option<i32>,
    json_mode: bool,
) -> Result<(), i32> {
    match with_write_rpc_timeout(client.proxy().set_charge_start_threshold(start)).await {
        Ok(true) => {}
        Ok(false) => {
            return Err(err_json(
                "failed to set charge start threshold",
                json_mode,
                1,
            ));
        }
        Err(err) => {
            return Err(emit_rpc_error(
                &err,
                "failed to set charge start threshold",
                json_mode,
            ));
        }
    }
    match with_write_rpc_timeout(client.proxy().set_charge_end_threshold(end)).await {
        Ok(true) => ok_json(true, json_mode),
        res => {
            let rb_status = attempt_rollback(prev_start, "start", |prev| {
                client.proxy().set_charge_start_threshold(prev)
            })
            .await;
            let detail = describe_second_write_err(&res);
            let msg = format_threshold_rollback_error("end", "start", detail.as_deref(), rb_status);
            Err(err_json(&msg, json_mode, second_write_exit_code(&res)))
        }
    }
}

async fn write_end_then_start(
    client: &CliClient,
    start: i32,
    end: i32,
    prev_start: Option<i32>,
    prev_end: Option<i32>,
    json_mode: bool,
) -> Result<(), i32> {
    match with_write_rpc_timeout(client.proxy().set_charge_end_threshold(end)).await {
        Ok(true) => {}
        Ok(false) => {
            if prev_start.is_none() && prev_end.is_none() {
                return write_start_then_end(client, start, end, None, json_mode).await;
            }
            return Err(err_json("failed to set charge end threshold", json_mode, 1));
        }
        Err(err) => {
            return Err(emit_rpc_error(
                &err,
                "failed to set charge end threshold",
                json_mode,
            ));
        }
    }
    match with_write_rpc_timeout(client.proxy().set_charge_start_threshold(start)).await {
        Ok(true) => ok_json(true, json_mode),
        res => {
            let rb_status = attempt_rollback(prev_end, "end", |prev| {
                client.proxy().set_charge_end_threshold(prev)
            })
            .await;
            let detail = describe_second_write_err(&res);
            let msg = format_threshold_rollback_error("start", "end", detail.as_deref(), rb_status);
            Err(err_json(&msg, json_mode, second_write_exit_code(&res)))
        }
    }
}

pub async fn run_charging(
    client: &CliClient,
    action: &ChargingAction,
    json_mode: bool,
) -> Result<(), i32> {
    match action {
        ChargingAction::Status => {
            let (profiles_res, priorities_res, end_avail_res) = tokio::join!(
                client.read_rpc(client.proxy().get_charging_profiles_available()),
                client.read_rpc(client.proxy().get_charging_priorities_available()),
                client.read_rpc(client.proxy().get_charge_end_available_thresholds()),
            );

            let profiles_avail_raw = match profiles_res {
                Ok(raw) => raw,
                Err(err) => {
                    let mut errs: Vec<&zbus::Error> = vec![&err];
                    if let Err(ref e) = priorities_res {
                        errs.push(e);
                    }
                    if let Err(ref e) = end_avail_res {
                        errs.push(e);
                    }
                    let primary = pick_primary_rpc_error(&errs).unwrap_or(&err);
                    return Err(emit_rpc_error(
                        primary,
                        "Could not retrieve charging profiles",
                        json_mode,
                    ));
                }
            };
            let profiles_val =
                parse_daemon_json_mode(&profiles_avail_raw, "charging profiles", json_mode)?;
            if !profiles_val.is_array() {
                return Err(err_json(
                    "Invalid charging profiles JSON from daemon: expected JSON array",
                    json_mode,
                    1,
                ));
            }

            let mut partial_errs: Vec<&zbus::Error> = Vec::new();
            for res in [&priorities_res, &end_avail_res] {
                if let Err(e) = res {
                    if is_access_denied(e) || is_transport_error(e) {
                        partial_errs.push(e);
                    }
                }
            }
            if let Some(primary) = pick_primary_rpc_error(&partial_errs) {
                return Err(emit_rpc_error(
                    primary,
                    "Could not retrieve charging capabilities",
                    json_mode,
                ));
            }

            let priorities_val = match priorities_res {
                Ok(raw) => {
                    let val = parse_daemon_json_mode(&raw, "charging priorities", json_mode)?;
                    if !val.is_array() {
                        return Err(err_json(
                            "Invalid charging priorities JSON from daemon: expected JSON array",
                            json_mode,
                            1,
                        ));
                    }
                    val
                }
                Err(_) => Value::Array(Vec::new()),
            };

            let end_avail_val = match end_avail_res {
                Ok(raw) => {
                    let val = parse_daemon_json_mode(&raw, "charging thresholds", json_mode)?;
                    if !val.is_array() {
                        return Err(err_json(
                            "Invalid charging thresholds JSON from daemon: expected JSON array",
                            json_mode,
                            1,
                        ));
                    }
                    val
                }
                Err(_) => Value::Array(Vec::new()),
            };

            let has_end_thresholds = end_avail_val.as_array().is_some_and(|a| !a.is_empty());
            let has_hw = profiles_val.as_array().is_some_and(|a| !a.is_empty())
                || priorities_val.as_array().is_some_and(|a| !a.is_empty())
                || has_end_thresholds;
            let (ch, ch_errs) = client
                .try_get_charging_metrics_with_thresholds(has_hw, has_end_thresholds)
                .await;
            let fatal_ch_errs: Vec<&zbus::Error> = ch_errs
                .iter()
                .filter(|e| is_access_denied(e) || is_transport_error(e))
                .collect();
            if let Some(primary) = pick_primary_rpc_error(&fatal_ch_errs) {
                return Err(emit_rpc_error(
                    primary,
                    "Could not retrieve charging status",
                    json_mode,
                ));
            }

            if json_mode {
                let out = json!({
                    "available": ch.available,
                    "profile": ch.profile,
                    "priority": ch.priority,
                    "type": ch.charge_type,
                    "startThreshold": ch.start_threshold,
                    "endThreshold": ch.end_threshold,
                    "availableProfiles": profiles_val,
                    "availablePriorities": priorities_val,
                });
                return print_json(&out);
            }

            if !has_hw {
                return outln!("Charging control: not available on this hardware");
            }

            let profiles_list = join_json_str_array(&profiles_val);
            let priorities_list = join_json_str_array(&priorities_val);

            outln!("=== Charging ===")?;
            if let Some(ref p) = ch.profile {
                outln!("  {:<24} {}", "Charging profile:", p)?;
            }
            if !profiles_list.is_empty() {
                outln!("  {:<24} {}", "Available profiles:", profiles_list)?;
            }

            if let Some(ref pr) = ch.priority {
                outln!("  {:<24} {}", "Charging priority:", pr)?;
            }
            if !priorities_list.is_empty() {
                outln!("  {:<24} {}", "Available priorities:", priorities_list)?;
            }

            if let Some(ref t) = ch.charge_type {
                outln!("  {:<24} {}", "Charge type:", t)?;
            }

            if let Some(s) = ch.start_threshold {
                outln!("  {:<24} {} %", "Charge start thr.:", s)?;
            }
            if let Some(e) = ch.end_threshold {
                outln!("  {:<24} {} %", "Charge end thr.:", e)?;
            }

            Ok(())
        }
        ChargingAction::SetProfile { profile } => {
            client
                .run_write_rpc(client.proxy().set_charging_profile(profile), json_mode)
                .await
        }
        ChargingAction::SetPriority { priority } => {
            client
                .run_write_rpc(client.proxy().set_charging_priority(priority), json_mode)
                .await
        }
        ChargingAction::SetThresholds { start, end } => {
            client.ensure_writable(json_mode)?;
            if !ucc_dbus::CHARGE_START_THRESHOLD_RANGE.contains(start)
                || !ucc_dbus::CHARGE_END_THRESHOLD_RANGE.contains(end)
                || *start >= *end
            {
                return Err(err_json(
                    &format!(
                        "invalid charging thresholds ({start}, {end}): expected start ({}..={}) and end ({}..={}) with start < end",
                        ucc_dbus::CHARGE_START_THRESHOLD_RANGE.start(),
                        ucc_dbus::CHARGE_START_THRESHOLD_RANGE.end(),
                        ucc_dbus::CHARGE_END_THRESHOLD_RANGE.start(),
                        ucc_dbus::CHARGE_END_THRESHOLD_RANGE.end(),
                    ),
                    json_mode,
                    1,
                ));
            }
            let (prev_start_res, prev_end_res, start_avail_res, end_avail_res) = tokio::join!(
                client.read_rpc(client.proxy().get_charge_start_threshold()),
                client.read_rpc(client.proxy().get_charge_end_threshold()),
                client.read_rpc(client.proxy().get_charge_start_available_thresholds()),
                client.read_rpc(client.proxy().get_charge_end_available_thresholds()),
            );
            for err in [
                prev_start_res.as_ref().err(),
                prev_end_res.as_ref().err(),
                start_avail_res.as_ref().err(),
                end_avail_res.as_ref().err(),
            ]
            .into_iter()
            .flatten()
            {
                if is_access_denied(err) || is_transport_error(err) {
                    return Err(emit_rpc_error(
                        err,
                        "failed to read current charge thresholds",
                        json_mode,
                    ));
                }
            }
            let start_avail_empty = start_avail_res
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .is_some_and(|v| v.as_array().is_some_and(|a| a.is_empty()));
            let end_avail_nonempty = end_avail_res
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty()));
            if start_avail_empty && end_avail_nonempty {
                let warning = format!(
                    "hardware does not support charge start threshold; start threshold ({start}) was not applied"
                );
                write_stderr_line(&format!("Warning: {warning}"));
                client
                    .run_write_rpc_quiet(client.proxy().set_charge_end_threshold(*end), json_mode)
                    .await?;
                if json_mode {
                    return print_json(&end_only_partial_apply_json(&warning));
                }
                return outln!("OK");
            }

            let prev_start = prev_start_res.ok().filter(|&v| v >= 0);
            let prev_end = prev_end_res.ok().filter(|&v| v >= 0);

            match choose_threshold_write_order(prev_start, prev_end, *end) {
                ThresholdWriteOrder::EndThenStart => {
                    write_end_then_start(client, *start, *end, prev_start, prev_end, json_mode)
                        .await
                }
                ThresholdWriteOrder::StartThenEnd => {
                    write_start_then_end(client, *start, *end, prev_start, json_mode).await
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::names::OwnedErrorName;

    fn make_method_error(name: &str, detail: &str) -> zbus::Error {
        let msg = zbus::Message::method_call("/com/uniwill/uccd", "SetChargeStartThreshold")
            .unwrap()
            .build(&())
            .unwrap();
        zbus::Error::MethodError(
            OwnedErrorName::try_from(name).unwrap(),
            Some(detail.to_string()),
            msg,
        )
    }

    #[test]
    fn test_choose_threshold_write_order() {
        // Lowering end threshold -> start first
        assert_eq!(
            choose_threshold_write_order(Some(40), Some(80), 70),
            ThresholdWriteOrder::StartThenEnd
        );
        // Raising end threshold -> end first
        assert_eq!(
            choose_threshold_write_order(Some(40), Some(80), 90),
            ThresholdWriteOrder::EndThenStart
        );
        // prev_end is None, but new end <= prev_start -> must write start first
        assert_eq!(
            choose_threshold_write_order(Some(60), None, 50),
            ThresholdWriteOrder::StartThenEnd
        );
        assert_eq!(
            choose_threshold_write_order(Some(60), None, 60),
            ThresholdWriteOrder::StartThenEnd
        );
        // prev_end is None and new end > prev_start -> end first
        assert_eq!(
            choose_threshold_write_order(Some(40), None, 80),
            ThresholdWriteOrder::EndThenStart
        );
        // Both None -> tries end first (with runtime fallback to start-then-end on Ok(false))
        assert_eq!(
            choose_threshold_write_order(None, None, 80),
            ThresholdWriteOrder::EndThenStart
        );
    }

    #[test]
    fn test_format_threshold_rollback_error_statuses() {
        let not_needed =
            format_threshold_rollback_error("start", "end", None, RollbackStatus::NotNeeded);
        assert!(not_needed.contains("rollback not performed"));
        assert!(!not_needed.contains("rolled back"));

        let succeeded = format_threshold_rollback_error(
            "start",
            "end",
            Some("timeout"),
            RollbackStatus::Succeeded,
        );
        assert!(succeeded.contains("rolled back end threshold"));
        assert!(succeeded.contains("timeout"));

        let failed = format_threshold_rollback_error("end", "start", None, RollbackStatus::Failed);
        assert!(failed.contains("failed to roll back start threshold"));
        assert!(!failed.contains("rolled back"));
    }

    #[test]
    fn test_second_write_exit_code_and_description() {
        let transport: zbus::Result<bool> = Err(make_method_error(
            "org.freedesktop.DBus.Error.Disconnected",
            "daemon disconnected",
        ));
        assert_eq!(second_write_exit_code(&transport), 2);

        let denied: zbus::Result<bool> = Err(make_method_error(
            "org.freedesktop.DBus.Error.AccessDenied",
            "Polkit denied write",
        ));
        assert_eq!(second_write_exit_code(&denied), 1);
        let denied_desc = describe_second_write_err(&denied).unwrap();
        assert!(denied_desc.contains("Permission denied"));
        assert!(denied_desc.contains("Polkit"));

        let rejected: zbus::Result<bool> = Ok(false);
        assert_eq!(second_write_exit_code(&rejected), 1);
        assert_eq!(describe_second_write_err(&rejected), None);

        let generic: zbus::Result<bool> = Err(zbus::Error::Failure("deadline exceeded".into()));
        assert_eq!(second_write_exit_code(&generic), 1);
    }

    #[test]
    fn test_end_only_partial_apply_json_payload() {
        let warning =
            "hardware does not support charge start threshold; start threshold (40) was not applied";
        let payload = end_only_partial_apply_json(warning);
        assert_eq!(payload["ok"], json!(true));
        assert_eq!(payload["partial"], json!(true));
        assert_eq!(payload["appliedStart"], json!(false));
        assert_eq!(payload["appliedEnd"], json!(true));
        assert_eq!(payload["warning"], json!(warning));
    }
}
