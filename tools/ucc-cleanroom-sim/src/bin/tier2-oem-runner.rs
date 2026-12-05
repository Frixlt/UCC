// SPDX-License-Identifier: GPL-3.0-or-later
//! Isolated local Tier 2 OEM IT5571 attestation runner (`STAND.TIER2`, `F04`, `ADR-18`).
//!
//! Reads the local out-of-repo firmware bundle declared by `UCC_LOCAL_FW_MANIFEST`
//! (fail-closed SHA-256 verification), executes the OEM IT5571 firmware in
//! [`Tier2It5571Vm`], records deterministic boot milestones, optionally compares
//! against an independent read-only HIL snapshot under bounded I/O uncertainty,
//! and writes a sanitized JSON report (containing zero proprietary ROM bytes or
//! host-specific filesystem paths).

#![forbid(unsafe_code)]
#![deny(clippy::disallowed_types)]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use ucc_cleanroom_sim::fw_manifest::{sha256_hex, LocalFwManifest};
use ucc_cleanroom_sim::{It5571BoardConfig, Tier2It5571Vm};

const QUANTUM_SIZE: u64 = 10_000;
const DEFAULT_MAX_STEPS: u64 = 5_000_000;

struct CliArgs {
    repo_root: PathBuf,
    hil_snapshot: Option<PathBuf>,
    out_report: Option<PathBuf>,
    max_steps: u64,
    diagnose: bool,
}

fn parse_args() -> Result<CliArgs, String> {
    let mut repo_root = PathBuf::from(".");
    let mut hil_snapshot: Option<PathBuf> = None;
    let mut out_report: Option<PathBuf> = None;
    let mut max_steps = DEFAULT_MAX_STEPS;
    let mut diagnose = false;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--repo-root" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--repo-root requires a path".to_string())?;
                repo_root = PathBuf::from(v);
            }
            "--hil-snapshot" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--hil-snapshot requires a path".to_string())?;
                hil_snapshot = Some(PathBuf::from(v));
            }
            "--out-report" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--out-report requires a path".to_string())?;
                out_report = Some(PathBuf::from(v));
            }
            "--max-steps" => {
                let v = args
                    .next()
                    .ok_or_else(|| "--max-steps requires a u64".to_string())?;
                max_steps = v
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --max-steps '{v}': {e}"))?;
            }
            "--diagnose" => {
                diagnose = true;
            }
            "--help" | "-h" => {
                println!(
                    "Usage: tier2-oem-runner [--repo-root PATH] [--hil-snapshot PATH] [--out-report PATH] [--max-steps N] [--diagnose]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument '{other}'")),
        }
    }

    Ok(CliArgs {
        repo_root,
        hil_snapshot,
        out_report,
        max_steps,
        diagnose,
    })
}

#[derive(Debug, Clone)]
struct MilestoneRecord {
    name: &'static str,
    reached: bool,
    step: Option<u64>,
    boot_ns: Option<u64>,
    detail: String,
}

struct HilSnapshot {
    dmi_board: String,
    dmi_bios: String,
    ec_regs: BTreeMap<u16, u8>,
}

fn parse_hil_snapshot(path: &Path, repo_root: &Path) -> Result<HilSnapshot, String> {
    if !path.is_absolute() {
        return Err("--hil-snapshot must be an absolute path outside the git repository".into());
    }
    let canonical_repo =
        fs::canonicalize(repo_root).map_err(|e| format!("canonicalize repo_root: {e}"))?;
    let canonical_snap =
        fs::canonicalize(path).map_err(|e| format!("canonicalize hil-snapshot: {e}"))?;
    if canonical_snap.starts_with(&canonical_repo) {
        return Err("--hil-snapshot must live outside the git repository".into());
    }
    let text =
        fs::read_to_string(&canonical_snap).map_err(|e| format!("read hil-snapshot: {e}"))?;
    if text.len() > 256 * 1024 {
        return Err("hil-snapshot exceeds 256 KiB bound".into());
    }

    let extract_str = |key: &str| -> String {
        let needle = format!("\"{key}\"");
        if let Some(idx) = text.find(&needle) {
            let rest = &text[idx + needle.len()..];
            if let Some(colon) = rest.find(':') {
                let after = rest[colon + 1..].trim_start();
                if let Some(stripped) = after.strip_prefix('"') {
                    if let Some(end) = stripped.find('"') {
                        return stripped[..end].to_string();
                    }
                }
            }
        }
        String::new()
    };

    let mut ec_regs = BTreeMap::new();
    if let Some(idx) = text.find("\"ec_registers\"") {
        let rest = &text[idx..];
        if let Some(open) = rest.find('{') {
            if let Some(close) = rest[open..].find('}') {
                let block = &rest[open + 1..open + close];
                for raw_line in block.lines() {
                    let line = raw_line.trim().trim_end_matches(',');
                    if line.is_empty() {
                        continue;
                    }
                    if let Some((k_raw, v_raw)) = line.split_once(':') {
                        let k = k_raw.trim().trim_matches('"');
                        let addr_str = k.strip_prefix("0x").or_else(|| k.strip_prefix("0X"));
                        if let Some(hex) = addr_str {
                            if let (Ok(addr), Ok(val)) =
                                (u16::from_str_radix(hex, 16), v_raw.trim().parse::<u8>())
                            {
                                ec_regs.insert(addr, val);
                            }
                        }
                    }
                }
            }
        }
    }

    if ec_regs.is_empty() {
        return Err("hil-snapshot contained zero ec_registers".into());
    }

    Ok(HilSnapshot {
        dmi_board: extract_str("board_name"),
        dmi_bios: extract_str("bios_version"),
        ec_regs,
    })
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                out.push_str(&format!("\\u{:04x}", u32::from(c)));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn main() -> ExitCode {
    match run() {
        Ok(ok) => {
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            eprintln!("tier2-oem-runner error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<bool, String> {
    let cli = parse_args()?;
    let manifest = LocalFwManifest::load_from_env(&cli.repo_root)
        .map_err(|e| format!("UCC_LOCAL_FW_MANIFEST validation failed: {e}"))?;

    let rom = fs::read(&manifest.ec_rom.path)
        .map_err(|e| format!("failed reading validated ec_rom: {e}"))?;
    let rom_sha = sha256_hex(&rom);
    if rom_sha != manifest.ec_rom.sha256.to_ascii_lowercase() {
        return Err("runtime ec_rom sha256 mismatch".into());
    }

    let hil = match cli.hil_snapshot.as_deref() {
        Some(path) => Some(parse_hil_snapshot(path, &cli.repo_root)?),
        None => None,
    };

    let mut vm = Tier2It5571Vm::from_rom(rom, It5571BoardConfig::it5571_virtual())
        .map_err(|e| format!("VM init failed: {e}"))?;

    let mut milestones = [
        MilestoneRecord {
            name: "reset_vector_entered",
            reached: true,
            step: Some(0),
            boot_ns: Some(0),
            detail: "PC=0x0000 reset state".to_string(),
        },
        MilestoneRecord {
            name: "banked_execution_reached",
            reached: false,
            step: None,
            boot_ns: None,
            detail: "Keil P1[2:0] code banks executed".to_string(),
        },
        MilestoneRecord {
            name: "ec_chip_identity_initialized",
            reached: false,
            step: None,
            boot_ns: None,
            detail: "0x0450..=0x0452 populated from IT5571 CHIPID".to_string(),
        },
        MilestoneRecord {
            name: "ec_version_initialized",
            reached: false,
            step: None,
            boot_ns: None,
            detail: "0x0454/0x0455/0x047D firmware revision populated".to_string(),
        },
        MilestoneRecord {
            name: "project_id_initialized",
            reached: false,
            step: None,
            boot_ns: None,
            detail: "0x0740 == 0x1A (X6AR55xY)".to_string(),
        },
        MilestoneRecord {
            name: "capability_flags_initialized",
            reached: false,
            step: None,
            boot_ns: None,
            detail: "0x0742/0x078E capability masks populated".to_string(),
        },
        MilestoneRecord {
            name: "ec_power_state_initialized",
            reached: false,
            step: None,
            boot_ns: None,
            detail: "0x06E6 steady S-state reached (0x05=S5 cold-boot idle or 0x01=S0)".to_string(),
        },
        MilestoneRecord {
            name: "timer_interrupts_serviced",
            reached: false,
            step: None,
            boot_ns: None,
            detail: "timer IRQ + RETI loop active".to_string(),
        },
    ];

    let mut steps_done = 0u64;
    let mut host_ap_injected = false;
    let mut host_ap_ack_observed = false;
    let half_steps = cli.max_steps / 2;

    while steps_done < cli.max_steps {
        let batch = QUANTUM_SIZE.min(cli.max_steps - steps_done);
        vm.step_quantum(batch)
            .map_err(|e| format!("VM fault at step {steps_done}: {e}"))?;
        steps_done = steps_done.saturating_add(batch);

        let cur_ns = vm.boot_ns();
        let chip_ok = vm.xdata_read(0x0450) == 0x71
            && vm.xdata_read(0x0451) == 0x55
            && vm.xdata_read(0x0452) == 0x07;
        let ver_ok = vm.xdata_read(0x0454) == 0x86 && vm.xdata_read(0x047D) == 0x00;
        let proj_ok = vm.xdata_read(0x0740) == 0x1A;
        let cap_ok = (vm.xdata_read(0x0742) & 0x20) != 0 && (vm.xdata_read(0x078E) & 0x80) != 0;
        let pwr_state = vm.xdata_read(0x06E6);
        let norm_ok = pwr_state == 0x01 || pwr_state == 0x05;
        let bank_ok = vm.visited_banks().len() >= 2;
        let irq_ok = vm.irq_count() > 0;

        let checks = [
            (1usize, bank_ok),
            (2usize, chip_ok),
            (3usize, ver_ok),
            (4usize, proj_ok),
            (5usize, cap_ok),
            (6usize, norm_ok),
            (7usize, irq_ok),
        ];
        for (idx, cond) in checks {
            if cond && !milestones[idx].reached {
                milestones[idx].reached = true;
                milestones[idx].step = Some(steps_done);
                milestones[idx].boot_ns = Some(cur_ns);
            }
        }

        if !host_ap_injected && proj_ok && chip_ok && steps_done >= half_steps {
            let cur = vm.xdata_read(0x0741);
            vm.xdata_write(0x0741, cur | 0x05);
            host_ap_injected = true;
        } else if host_ap_injected && !host_ap_ack_observed {
            let cur = vm.xdata_read(0x0741);
            if (cur & 0x05) == 0x01 {
                host_ap_ack_observed = true;
            }
        }
    }

    if cli.diagnose {
        eprintln!("=== Tier 2 Diagnostic Summary ===");
        eprintln!(
            "steps={} cycles={} boot_ns={} banks={:?} irqs={} pc=0x{:04X}(b{})",
            vm.total_instructions(),
            vm.total_cycles(),
            vm.boot_ns(),
            vm.visited_banks(),
            vm.irq_count(),
            vm.pc(),
            vm.current_bank()
        );
        eprintln!(
            "XRAM id=[0x{:02X},0x{:02X},0x{:02X}] ver=[0x{:02X},0x{:02X},0x{:02X}] proj=0x{:02X} ap_oem=0x{:02X} caps=[0x{:02X},0x{:02X},0x{:02X}] norm=0x{:02X}",
            vm.xdata_read(0x0450),
            vm.xdata_read(0x0451),
            vm.xdata_read(0x0452),
            vm.xdata_read(0x0454),
            vm.xdata_read(0x0455),
            vm.xdata_read(0x047D),
            vm.xdata_read(0x0740),
            vm.xdata_read(0x0741),
            vm.xdata_read(0x0742),
            vm.xdata_read(0x0782),
            vm.xdata_read(0x078E),
            vm.xdata_read(0x06E6),
        );
        eprintln!("Top hot (bank, PC): {:?}", vm.top_hot_pcs(10));
        eprintln!(
            "Top MMIO reads: {:?}",
            vm.top_mmio_reads(12)
                .into_iter()
                .map(|(a, c)| (format!("0x{a:04X}"), c))
                .collect::<Vec<_>>()
        );
    }

    // Compare against independent HIL snapshot (if provided).
    struct DiffRow {
        addr: u16,
        label: &'static str,
        tier2_val: u8,
        hil_val: u8,
        mode: &'static str,
        passed: bool,
    }
    let mut diffs: Vec<DiffRow> = Vec::new();
    let mut hil_all_ok = true;
    let mut board_str = String::new();
    let mut bios_str = String::new();

    if let Some(ref snap) = hil {
        board_str = snap.dmi_board.clone();
        bios_str = snap.dmi_bios.clone();
        let checks: &[(u16, &str, &str)] = &[
            (0x0450, "CHIPID_LO", "exact"),
            (0x0451, "CHIPID_HI", "exact"),
            (0x0452, "CHIP_VER", "exact"),
            (0x0454, "EC_VER_MAJOR", "exact"),
            (0x0455, "EC_VER_MINOR", "exact"),
            (0x047D, "EC_SUBVER", "exact"),
            (0x0740, "PROJECT_ID", "exact"),
            (0x0742, "EC_CAPS_0742_PD_BIT", "bitmask_0x20"),
            (0x078E, "EC_CAPS_078E_RAMFAN_OR_LED", "bitmask_0x80"),
        ];
        for &(addr, label, mode) in checks {
            if let Some(&hil_val) = snap.ec_regs.get(&addr) {
                let tier2_val = vm.xdata_read(addr);
                let passed = match mode {
                    "exact" => tier2_val == hil_val,
                    "bitmask_0x20" => (tier2_val & 0x20) == (hil_val & 0x20),
                    "bitmask_0x80" => (tier2_val & 0x80) == (hil_val & 0x80),
                    _ => false,
                };
                if !passed {
                    hil_all_ok = false;
                }
                diffs.push(DiffRow {
                    addr,
                    label,
                    tier2_val,
                    hil_val,
                    mode,
                    passed,
                });
            }
        }
    }

    let core_milestones_ok = milestones.iter().all(|m| m.reached);

    let mut xram_slice = Vec::with_capacity(0x0C00);
    for addr in 0x0400u16..=0x0FFFu16 {
        xram_slice.push(vm.xdata_read(addr));
    }
    let xram_sha256 = sha256_hex(&xram_slice);

    let overall_ok = core_milestones_ok && hil_all_ok;

    // Build sanitized deterministic JSON report (NO local paths, NO OEM ROM bytes).
    let mut json = String::new();
    json.push_str("{\n");
    json.push_str("  \"schema_version\": 1,\n");
    json.push_str("  \"requirement_id\": \"STAND.TIER2\",\n");
    json.push_str("  \"gate_id\": \"G-IT5571\",\n");
    json.push_str(&format!(
        "  \"status\": {},\n",
        json_escape(if overall_ok { "passed" } else { "failed" })
    ));
    json.push_str("  \"firmware_tuple\": {\n");
    json.push_str(&format!(
        "    \"board_name\": {},\n",
        json_escape(&board_str)
    ));
    json.push_str(&format!(
        "    \"bios_version\": {},\n",
        json_escape(&bios_str)
    ));
    json.push_str(&format!(
        "    \"ec_rom_sha256\": {},\n",
        json_escape(&rom_sha)
    ));
    json.push_str(&format!(
        "    \"dsdt_aml_sha256\": {},\n",
        json_escape(&manifest.dsdt_aml.sha256)
    ));
    json.push_str(&format!(
        "    \"dsdt_dsl_sha256\": {},\n",
        json_escape(&manifest.dsdt_dsl.sha256)
    ));
    json.push_str(&format!("    \"ssdt_count\": {}\n", manifest.ssdts.len()));
    json.push_str("  },\n");
    json.push_str("  \"execution\": {\n");
    json.push_str(&format!("    \"steps\": {},\n", vm.total_instructions()));
    json.push_str(&format!("    \"cycles\": {},\n", vm.total_cycles()));
    json.push_str(&format!("    \"boot_ns\": {},\n", vm.boot_ns()));
    json.push_str(&format!("    \"irq_count\": {},\n", vm.irq_count()));
    json.push_str("    \"illegal_opcodes\": 0,\n");
    let banks: Vec<String> = vm.visited_banks().iter().map(|b| b.to_string()).collect();
    json.push_str(&format!("    \"visited_banks\": [{}],\n", banks.join(", ")));
    json.push_str(&format!(
        "    \"host_ap_oem_injected\": {},\n",
        host_ap_injected
    ));
    json.push_str(&format!(
        "    \"host_ap_oem_ack_observed\": {},\n",
        host_ap_ack_observed
    ));
    json.push_str(&format!(
        "    \"final_xram_sha256\": {}\n",
        json_escape(&xram_sha256)
    ));
    json.push_str("  },\n");
    json.push_str("  \"milestones\": [\n");
    for (idx, m) in milestones.iter().enumerate() {
        let comma = if idx + 1 < milestones.len() { "," } else { "" };
        let step_s = m.step.map_or_else(|| "null".to_string(), |v| v.to_string());
        let ns_s = m
            .boot_ns
            .map_or_else(|| "null".to_string(), |v| v.to_string());
        json.push_str(&format!(
            "    {{\"name\": {}, \"reached\": {}, \"step\": {}, \"boot_ns\": {}, \"detail\": {}}}{}\n",
            json_escape(m.name),
            m.reached,
            step_s,
            ns_s,
            json_escape(&m.detail),
            comma
        ));
    }
    json.push_str("  ],\n");
    json.push_str("  \"hil_comparison\": {\n");
    json.push_str(&format!("    \"compared\": {},\n", hil.is_some()));
    json.push_str(&format!("    \"all_passed\": {},\n", hil_all_ok));
    json.push_str("    \"checks\": [\n");
    for (idx, d) in diffs.iter().enumerate() {
        let comma = if idx + 1 < diffs.len() { "," } else { "" };
        json.push_str(&format!(
            "      {{\"addr\": \"0x{:04X}\", \"label\": {}, \"tier2_value\": \"0x{:02X}\", \"hil_value\": \"0x{:02X}\", \"tolerance\": {}, \"passed\": {}}}{}\n",
            d.addr,
            json_escape(d.label),
            d.tier2_val,
            d.hil_val,
            json_escape(d.mode),
            d.passed,
            comma
        ));
    }
    json.push_str("    ]\n");
    json.push_str("  }\n");
    json.push_str("}\n");

    if let Some(out_path) = cli.out_report {
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| format!("create report dir: {e}"))?;
            }
        }
        fs::write(&out_path, &json).map_err(|e| format!("write report: {e}"))?;
    } else {
        print!("{json}");
    }

    Ok(overall_ok)
}
