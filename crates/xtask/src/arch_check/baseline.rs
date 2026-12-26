// SPDX-License-Identifier: GPL-3.0-or-later
//! Performance baseline (`specs/perf-baseline-v1.0.json`) validation.
use super::{MIN_WORKSPACE_CRATES, PERF_BASELINE_SPEC_REL_PATH, VERSIONED_MANIFEST_REL_PATHS};
use serde_json::{json, Value};
use std::path::Path;
#[rustfmt::skip]
const METRICS: [&str; 8] = [
    "idle_cpu_pct", "rss_kib", "pss_kib", "wakeups_per_sec",
    "dbus_read_p50_us", "dbus_read_p99_us", "dbus_write_p50_us", "dbus_write_p99_us",
];
#[rustfmt::skip]
// Repository presence checks for baseline manifest verification.
#[allow(clippy::disallowed_methods)]
pub fn run_baseline_check(repo_root: &Path) -> Value {
    let mut errors = Vec::new();
    #[rustfmt::skip]
    let workspace_crates = match crate::resolve_workspace_member_dirs(repo_root) { Ok(m) => m.len(), Err(e) => { errors.push(e); 0 } };
    if workspace_crates < MIN_WORKSPACE_CRATES {
        errors.push(format!(
            "crates {workspace_crates} < {MIN_WORKSPACE_CRATES}"
        ));
    }
    let versioned_manifests = VERSIONED_MANIFEST_REL_PATHS
        .iter()
        .filter(|r| repo_root.join(r).is_file())
        .count();
    let kernel_uwcc_rs_present = repo_root.join("kernel/uwcc-rs").is_dir();
    if !kernel_uwcc_rs_present {
        errors.push("Missing kernel/uwcc-rs".into());
    }
    let raw = crate::read_regular_to_string_nofollow(&repo_root.join(PERF_BASELINE_SPEC_REL_PATH))
        .map_err(|e| e.to_string())
        .and_then(|s| serde_json::from_str::<Value>(&s).map_err(|e| e.to_string()));
    let spec_valid = match raw {
        Ok(j) => {
            let mut errs = validate_perf_baseline_schema(&j);
            let wc = &j["workspace_counts"];
            let c_len = wc["crates"].as_object().map(|o| o.len() as u64);
            #[rustfmt::skip]
            let checks = [
                ("workspace_crates", wc["workspace_crates"].as_u64(), workspace_crates as u64),
                ("crates", c_len, workspace_crates as u64),
                ("versioned_manifests", wc["versioned_manifests"].as_u64(), versioned_manifests as u64),
            ];
            for (k, g, e) in checks {
                if g != Some(e) {
                    errs.push(format!("Baseline mismatch: {k} != {e}"));
                }
            }
            let ok = errs.is_empty();
            errors.extend(errs);
            ok
        }
        Err(e) => {
            errors.push(format!("{PERF_BASELINE_SPEC_REL_PATH}: {e}"));
            false
        }
    };
    json!({
        "passed": errors.is_empty(), "spec_path": PERF_BASELINE_SPEC_REL_PATH,
        "workspace_crates": workspace_crates, "versioned_manifests": versioned_manifests,
        "kernel_uwcc_rs_present": kernel_uwcc_rs_present, "spec_valid": spec_valid, "errors": errors,
    })
}
pub fn validate_perf_baseline_schema(j: &Value) -> Vec<String> {
    let mut errs = Vec::new();
    let ne = |k| j[k].as_str().is_some_and(|s| !s.trim().is_empty());
    let ok_s = matches!(
        j["status"].as_str(),
        Some("provisional_budget_pending_hil" | "measured_reference_v1_0" | "hil_verified_v1_0")
    );
    if !ne("schema_version") || !ne("baseline_commit") || !ok_s {
        errs.push("Invalid header or `status`".into());
    }
    let num = |m: &Value, k: &str| m[k].as_f64().filter(|v| v.is_finite() && *v >= 0.0);
    for mk in METRICS {
        let bk = format!("max_{mk}");
        match (num(&j["metrics"], mk), num(&j["budgets"], &bk)) {
            (Some(a), Some(b)) if a > b => errs.push(format!("`{mk}` > `{bk}`")),
            (Some(_), Some(_)) => {}
            _ => errs.push(format!("Invalid `{mk}` or `{bk}`")),
        }
    }
    #[rustfmt::skip]
    let pairs = [("dbus_read_p50_us", "dbus_read_p99_us"), ("dbus_write_p50_us", "dbus_write_p99_us"), ("pss_kib", "rss_kib")];
    for (pfx, m) in [("", &j["metrics"]), ("max_", &j["budgets"])] {
        for (lo, hi) in pairs {
            let (a, b) = (num(m, &format!("{pfx}{lo}")), num(m, &format!("{pfx}{hi}")));
            if a.zip(b).is_some_and(|(x, y)| x > y) {
                errs.push(format!("Invalid order: `{pfx}{lo}` > `{pfx}{hi}`"));
            }
        }
    }
    let wc = &j["workspace_counts"];
    let sums = wc["crates"].as_object().and_then(|o| {
        o.values().try_fold([0u64; 3], |a, x| {
            let add = |i: usize, k: &str| a[i].checked_add(x[k].as_u64()?);
            Some([add(0, "rs_files")?, add(1, "loc")?, add(2, "tests")?])
        })
    });
    let wc_n = wc["workspace_crates"].as_u64().unwrap_or(0);
    #[rustfmt::skip]
    let exp = [wc["rust_source_files"].as_u64(), wc["rust_loc"].as_u64(), wc["rust_tests"].as_u64()];
    let bad = wc_n < MIN_WORKSPACE_CRATES as u64
        || wc["versioned_manifests"].as_u64().unwrap_or(0) == 0
        || wc["crates"].as_object().map(|o| o.len() as u64) != Some(wc_n)
        || sums.map(|s| s.map(Some)) != Some(exp);
    if bad {
        errs.push("Invalid or mismatched `workspace_counts`".into());
    }
    errs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_baseline_passes_and_invalid_budgets_fail() {
        let mut j: Value =
            serde_json::from_str(include_str!("../../../../specs/perf-baseline-v1.0.json"))
                .unwrap();
        assert!(validate_perf_baseline_schema(&j).is_empty());
        j["metrics"]["idle_cpu_pct"] = json!(99.0);
        assert!(!validate_perf_baseline_schema(&j).is_empty());
    }
}
