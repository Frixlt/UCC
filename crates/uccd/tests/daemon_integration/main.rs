// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg(unix)]

mod commit;
mod common;
mod fan_and_cpu_guards;
mod followup_and_outcomes;
mod handoff;
mod lid_and_wakeup_policy;
mod lid_cooler_and_sleep;
mod lifecycle;
mod power_reconciliation;
mod production_paths;
mod profile_edge_cases;
mod sysfs_gate_common;
mod transactions;
