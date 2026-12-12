// SPDX-License-Identifier: GPL-3.0-or-later

//! Performance baseline (`specs/perf-baseline-v1.0.json`) and workspace crate
//! count invariant validation (`baseline-check`).

use super::{
    check_path_no_symlinks, BaselineCheckReport, MIN_WORKSPACE_CRATES, PERF_BASELINE_SPEC_REL_PATH,
    VERSIONED_MANIFEST_REL_PATHS,
};
use serde_json::Value;
use std::path::Path;

/// Validates `specs/perf-baseline-v1.0.json` schema and core repository invariants.
pub fn run_baseline_check(repo_root: &Path) -> BaselineCheckReport {
    let mut errors = Vec::new();
    let spec_path = repo_root.join(PERF_BASELINE_SPEC_REL_PATH);

    let workspace_crates = match count_workspace_crates(repo_root) {
        Ok(n) => {
            if n < MIN_WORKSPACE_CRATES {
                errors.push(format!(
                    "Workspace crate count {n} < {MIN_WORKSPACE_CRATES}"
                ));
            }
            n
        }
        Err(e) => {
            errors.push(e);
            0
        }
    };

    let mut versioned_manifests = 0usize;
    for rel in VERSIONED_MANIFEST_REL_PATHS {
        match check_path_no_symlinks(repo_root, rel) {
            Ok(Some(m)) if m.is_file() => versioned_manifests += 1,
            Ok(_) => {}
            Err(e) => errors.push(e),
        }
    }

    let kernel_uwcc_rs_present = match check_path_no_symlinks(repo_root, "kernel/uwcc-rs") {
        Ok(Some(m)) if m.is_dir() => true,
        Ok(_) => {
            errors.push("Missing required kernel directory: kernel/uwcc-rs".into());
            false
        }
        Err(e) => {
            errors.push(e);
            false
        }
    };

    let spec_valid = match check_path_no_symlinks(repo_root, PERF_BASELINE_SPEC_REL_PATH) {
        Ok(Some(m)) if m.is_file() => match crate::read_regular_to_string_nofollow(&spec_path)
            .map_err(|e| e.to_string())
            .and_then(|raw| serde_json::from_str::<Value>(&raw).map_err(|e| e.to_string()))
        {
            Ok(json) => {
                let mut errs = validate_perf_baseline_schema(&json);
                if let Some(c) = json.get("workspace_counts").and_then(Value::as_object) {
                    for (label, got, exp) in [
                        (
                            "workspace_crates",
                            c.get("workspace_crates")
                                .and_then(Value::as_u64)
                                .filter(|_| workspace_crates > 0),
                            workspace_crates,
                        ),
                        (
                            "crates table len",
                            c.get("crates")
                                .and_then(Value::as_object)
                                .map(|m| m.len() as u64)
                                .filter(|_| workspace_crates > 0),
                            workspace_crates,
                        ),
                        (
                            "versioned_manifests",
                            c.get("versioned_manifests").and_then(Value::as_u64),
                            versioned_manifests,
                        ),
                    ] {
                        if let Some(v) = got.filter(|&v| v != exp as u64) {
                            errs.push(format!(
                                "Baseline mismatch: {label} ({v}) != actual ({exp})"
                            ));
                        }
                    }
                }
                let ok = errs.is_empty();
                errors.extend(errs);
                ok
            }
            Err(e) => {
                errors.push(format!(
                    "Invalid/unreadable {PERF_BASELINE_SPEC_REL_PATH}: {e}"
                ));
                false
            }
        },
        Ok(_) => {
            errors.push(format!("Missing {PERF_BASELINE_SPEC_REL_PATH}"));
            false
        }
        Err(e) => {
            errors.push(format!("{PERF_BASELINE_SPEC_REL_PATH}: {e}"));
            false
        }
    };

    BaselineCheckReport {
        passed: errors.is_empty(),
        spec_path: PERF_BASELINE_SPEC_REL_PATH.to_string(),
        workspace_crates,
        versioned_manifests,
        kernel_uwcc_rs_present,
        spec_valid,
        errors,
    }
}

fn count_workspace_crates(workspace_root: &Path) -> Result<usize, String> {
    crate::resolve_workspace_member_dirs(workspace_root).map(|members| members.len())
}

/// Validates all required fields of `specs/perf-baseline-v1.0.json`.
pub fn validate_perf_baseline_schema(json: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(root) = json.as_object() else {
        return vec!["Root of perf baseline JSON must be an object".to_string()];
    };
    for f in ["schema_version", "baseline_commit"] {
        if !root
            .get(f)
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
        {
            errors.push(format!("Missing or invalid string field `{f}`"));
        }
    }
    match root.get("status").and_then(Value::as_str) {
        Some(
            "provisional_budget_pending_hil" | "measured_reference_v1_0" | "hil_verified_v1_0",
        ) => {}
        Some(other) => errors.push(format!("Invalid perf baseline status: {other}")),
        None => errors.push("Missing required string field: status".to_string()),
    }

    const PAIRS: &[(&str, &str)] = &[
        ("idle_cpu_pct", "max_idle_cpu_pct"),
        ("rss_kib", "max_rss_kib"),
        ("pss_kib", "max_pss_kib"),
        ("wakeups_per_sec", "max_wakeups_per_sec"),
        ("dbus_read_p50_us", "max_dbus_read_p50_us"),
        ("dbus_read_p99_us", "max_dbus_read_p99_us"),
        ("dbus_write_p50_us", "max_dbus_write_p50_us"),
        ("dbus_write_p99_us", "max_dbus_write_p99_us"),
    ];
    let metrics_obj = root.get("metrics").and_then(Value::as_object);
    if let Some(m) = metrics_obj {
        let f64_at = |k: &str| m.get(k).and_then(Value::as_f64);
        for &(k, _) in PAIRS {
            if !f64_at(k).is_some_and(|v| v.is_finite() && v >= 0.0) {
                errors.push(format!("Missing or invalid numeric `metrics.{k}`"));
            }
        }
        for (p50, p99) in [
            ("dbus_read_p50_us", "dbus_read_p99_us"),
            ("dbus_write_p50_us", "dbus_write_p99_us"),
        ] {
            if let (Some(a), Some(b)) = (f64_at(p50), f64_at(p99)) {
                if b < a {
                    errors.push(format!(
                        "Invalid latency: `metrics.{p99}` < `metrics.{p50}`"
                    ));
                }
            }
        }
        if let (Some(pss), Some(rss)) = (f64_at("pss_kib"), f64_at("rss_kib")) {
            if pss > rss {
                errors.push(
                    "Invalid memory metrics: `metrics.pss_kib` > `metrics.rss_kib`".to_string(),
                );
            }
        }
    } else {
        errors.push("Missing or invalid object field `metrics`".to_string());
    }

    if let Some(budgets) = root
        .get("budgets")
        .and_then(Value::as_object)
        .filter(|b| !b.is_empty())
    {
        for &(mk, bk) in PAIRS {
            match budgets.get(bk).and_then(Value::as_f64) {
                Some(max_v) if max_v.is_finite() && max_v >= 0.0 => {
                    if let Some(mv) = metrics_obj.and_then(|m| m.get(mk)).and_then(Value::as_f64) {
                        if mv > max_v {
                            errors.push(format!(
                                "Metric `metrics.{mk}` ({mv}) exceeds `budgets.{bk}` ({max_v})"
                            ));
                        }
                    }
                }
                _ => errors.push(format!("Missing or invalid numeric `budgets.{bk}`")),
            }
        }
        let budget_f64 = |k: &str| {
            budgets
                .get(k)
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite() && *v >= 0.0)
        };
        for (p50, p99) in [
            ("max_dbus_read_p50_us", "max_dbus_read_p99_us"),
            ("max_dbus_write_p50_us", "max_dbus_write_p99_us"),
        ] {
            if let (Some(a), Some(b)) = (budget_f64(p50), budget_f64(p99)) {
                if b < a {
                    errors.push(format!(
                        "Invalid latency budget: `budgets.{p99}` < `budgets.{p50}`"
                    ));
                }
            }
        }
        if let (Some(pss), Some(rss)) = (budget_f64("max_pss_kib"), budget_f64("max_rss_kib")) {
            if pss > rss {
                errors.push(
                    "Invalid memory budget: `budgets.max_pss_kib` > `budgets.max_rss_kib`"
                        .to_string(),
                );
            }
        }
    } else {
        errors.push("Missing or empty required object field: budgets".to_string());
    }

    validate_workspace_counts(root, &mut errors);
    errors
}

fn validate_workspace_counts(root: &serde_json::Map<String, Value>, errors: &mut Vec<String>) {
    let Some(counts) = root
        .get("workspace_counts")
        .and_then(Value::as_object)
        .filter(|c| !c.is_empty())
    else {
        errors.push("Missing or empty required object field `workspace_counts`".to_string());
        return;
    };
    let declared = counts.get("workspace_crates").and_then(Value::as_u64);
    match declared {
        Some(n) if n >= MIN_WORKSPACE_CRATES as u64 => {}
        Some(n) => errors.push(format!(
            "Invalid `workspace_counts.workspace_crates`: {n} < {MIN_WORKSPACE_CRATES}"
        )),
        None => errors.push("Missing `workspace_counts.workspace_crates`".to_string()),
    }
    if !counts
        .get("versioned_manifests")
        .and_then(Value::as_u64)
        .is_some_and(|n| n >= 1)
    {
        errors.push("Missing or invalid `workspace_counts.versioned_manifests`".to_string());
    }
    let Some(crates_val) = counts.get("crates") else {
        errors.push("Missing required object field `workspace_counts.crates`".to_string());
        return;
    };
    let Some(map) = crates_val.as_object().filter(|m| !m.is_empty()) else {
        errors.push("Invalid or empty `workspace_counts.crates`".to_string());
        return;
    };
    if declared.is_some_and(|d| map.len() as u64 != d) {
        errors.push("Arithmetic mismatch in `workspace_counts.workspace_crates`".to_string());
    }
    let (mut sums, mut ok) = ([0u64; 3], true);
    let keys = ["rs_files", "loc", "tests"];
    for (cname, entry) in map {
        let Some(obj) = entry.as_object() else {
            errors.push(format!("Invalid `workspace_counts.crates.{cname}`"));
            ok = false;
            continue;
        };
        for (idx, f) in keys.iter().enumerate() {
            match obj
                .get(*f)
                .and_then(Value::as_u64)
                .and_then(|v| sums[idx].checked_add(v))
            {
                Some(s) => sums[idx] = s,
                None => {
                    errors.push(format!(
                        "Missing/overflow `workspace_counts.crates.{cname}.{f}`"
                    ));
                    ok = false;
                }
            }
        }
    }
    if ok {
        for (tk, exp) in [
            ("rust_source_files", sums[0]),
            ("rust_loc", sums[1]),
            ("rust_tests", sums[2]),
        ] {
            if counts.get(tk).and_then(Value::as_u64) != Some(exp) {
                errors.push(format!(
                    "Arithmetic mismatch in `workspace_counts.{tk}` (expected {exp})"
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn r10_02_count_workspace_crates_excludes_explicit_members_and_fails_on_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("crates/a")).unwrap();
        fs::create_dir_all(root.join("crates/b")).unwrap();
        fs::write(
            root.join("crates/a/Cargo.toml"),
            "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            root.join("crates/b/Cargo.toml"),
            "[package]\nname = \"b\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();

        // Explicit member excluded by `[workspace] exclude` must be excluded cleanly.
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/a\", \"crates/b\"]\nexclude = [\"crates/b\"]\n",
        )
        .unwrap();
        assert_eq!(count_workspace_crates(root).unwrap(), 1);

        // Missing explicit member must fail closed.
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/a\", \"crates/missing\"]\n",
        )
        .unwrap();
        assert!(count_workspace_crates(root).is_err());

        // Explicit member directory without Cargo.toml must fail closed.
        fs::create_dir_all(root.join("crates/no_manifest")).unwrap();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nmembers = [\"crates/a\", \"crates/no_manifest\"]\n",
        )
        .unwrap();
        assert!(count_workspace_crates(root).is_err());
    }

    #[test]
    fn r3_03_budgets_enforce_p50_le_p99_and_pss_le_rss() {
        let mut valid: Value =
            serde_json::from_str(include_str!("../../../../specs/perf-baseline-v1.0.json"))
                .expect("real baseline JSON");
        assert!(
            validate_perf_baseline_schema(&valid).is_empty(),
            "real baseline should pass: {:?}",
            validate_perf_baseline_schema(&valid)
        );

        let mut bad_read_lat = valid.clone();
        bad_read_lat["budgets"]["max_dbus_read_p50_us"] = serde_json::json!(2000);
        bad_read_lat["budgets"]["max_dbus_read_p99_us"] = serde_json::json!(1500);
        let errs = validate_perf_baseline_schema(&bad_read_lat);
        assert!(
            errs.iter()
                .any(|e| e.contains("budgets.max_dbus_read_p99_us")),
            "expected read latency budget error, got: {errs:?}"
        );

        let mut bad_write_lat = valid.clone();
        bad_write_lat["budgets"]["max_dbus_write_p50_us"] = serde_json::json!(5000);
        bad_write_lat["budgets"]["max_dbus_write_p99_us"] = serde_json::json!(4000);
        let errs = validate_perf_baseline_schema(&bad_write_lat);
        assert!(
            errs.iter()
                .any(|e| e.contains("budgets.max_dbus_write_p99_us")),
            "expected write latency budget error, got: {errs:?}"
        );

        valid["budgets"]["max_pss_kib"] = serde_json::json!(25000);
        valid["budgets"]["max_rss_kib"] = serde_json::json!(20480);
        let errs = validate_perf_baseline_schema(&valid);
        assert!(
            errs.iter().any(|e| e.contains("budgets.max_pss_kib")),
            "expected memory budget error, got: {errs:?}"
        );
    }
}
