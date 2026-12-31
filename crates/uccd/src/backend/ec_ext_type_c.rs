// SPDX-License-Identifier: GPL-3.0-or-later

//! Type-C power priority persistence and rollback helper (`ec_ext_backend` split for LOC limit).

use super::{parse_type_c_power_priority, LiveUccdBackend, TYPE_C_POWER_PRIORITY_KEY};
use serde_json::json;
use std::sync::Arc;
use ucc_daemon_core::ArbiterPriority;
use ucc_hardware::TypeCPowerPriority;

impl LiveUccdBackend {
    pub(in crate::backend) fn ec_set_type_c_priority_impl(&self, priority: &str) -> bool {
        let Some(prio) = parse_type_c_power_priority(priority) else {
            return false;
        };
        let prio_str = match prio {
            TypeCPowerPriority::Charging => "charging",
            TypeCPowerPriority::Performance => "performance",
        };
        let prev_prio = *self
            .desired_type_c_priority
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let desired_prio = Arc::clone(&self.desired_type_c_priority);
        let ok = self.run_ec_ext_op(ArbiterPriority::P2Interactive, move |ec| {
            let ok = ec.set_type_c_power_priority(prio).is_ok();
            if ok {
                *desired_prio.lock().unwrap_or_else(|e| e.into_inner()) = Some(prio);
            }
            ok
        });
        if !ok {
            return false;
        }
        let persisted = self.update_settings_with_commit(
            |s| {
                s.extra
                    .insert(TYPE_C_POWER_PRIORITY_KEY.to_string(), json!(prio_str));
                Some(())
            },
            || {},
        );
        if persisted.is_none() {
            tracing::warn!(
                priority = prio_str,
                "Applied type_c_power_priority to EC but failed to persist; rolling back"
            );
            let desired_rb = Arc::clone(&self.desired_type_c_priority);
            if let Some(prev) = prev_prio {
                let _ = self.run_ec_ext_op(ArbiterPriority::P2Interactive, move |ec| {
                    let ok = ec.set_type_c_power_priority(prev).is_ok();
                    if ok {
                        *desired_rb.lock().unwrap_or_else(|e| e.into_inner()) = Some(prev);
                    }
                    ok
                });
            } else {
                *desired_rb.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            return false;
        }
        true
    }
}
