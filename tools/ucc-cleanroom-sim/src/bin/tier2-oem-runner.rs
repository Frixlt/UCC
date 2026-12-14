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
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use ucc_cleanroom_sim::fw_manifest::{sha256_hex, LocalFwManifest};
use ucc_cleanroom_sim::{It5571BoardConfig, Tier2It5571Vm};

const QUANTUM_SIZE: u64 = 10_000;
const DEFAULT_MAX_STEPS: u64 = 5_000_000;
const EC_PWR_STATE_S0: u8 = 0x01;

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

    let validate_path_arg = |flag: &str, v: String| -> Result<PathBuf, String> {
        if v.is_empty() || v.contains('\0') {
            return Err(format!("{flag} requires a non-empty valid path"));
        }
        if v.starts_with('-') {
            return Err(format!("{flag} requires a path value, got flag '{v}'"));
        }
        Ok(PathBuf::from(v))
    };

    let mut args = env::args_os().skip(1);
    let next_utf8 =
        |it: &mut std::iter::Skip<env::ArgsOs>, flag: &str, kind: &str| -> Result<String, String> {
            let raw = it
                .next()
                .ok_or_else(|| format!("{flag} requires a {kind}"))?;
            raw.into_string()
                .map_err(|_| format!("{flag} value is not valid UTF-8"))
        };
    let mut seen_repo_root = false;
    let mut seen_hil_snapshot = false;
    let mut seen_out_report = false;
    let mut seen_max_steps = false;
    while let Some(raw_arg) = args.next() {
        let arg = raw_arg
            .into_string()
            .map_err(|_| "CLI argument is not valid UTF-8".to_string())?;
        match arg.as_str() {
            "--repo-root" => {
                if seen_repo_root {
                    return Err("duplicate flag --repo-root".to_string());
                }
                seen_repo_root = true;
                let v = next_utf8(&mut args, "--repo-root", "path")?;
                repo_root = validate_path_arg("--repo-root", v)?;
            }
            "--hil-snapshot" => {
                if seen_hil_snapshot {
                    return Err("duplicate flag --hil-snapshot".to_string());
                }
                seen_hil_snapshot = true;
                let v = next_utf8(&mut args, "--hil-snapshot", "path")?;
                hil_snapshot = Some(validate_path_arg("--hil-snapshot", v)?);
            }
            "--out-report" => {
                if seen_out_report {
                    return Err("duplicate flag --out-report".to_string());
                }
                seen_out_report = true;
                let v = next_utf8(&mut args, "--out-report", "path")?;
                out_report = Some(validate_path_arg("--out-report", v)?);
            }
            "--max-steps" => {
                if seen_max_steps {
                    return Err("duplicate flag --max-steps".to_string());
                }
                seen_max_steps = true;
                let v = next_utf8(&mut args, "--max-steps", "u64")?;
                max_steps = v
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --max-steps '{v}': {e}"))?;
                if max_steps == 0 || max_steps > MAX_ALLOWED_STEPS {
                    return Err(format!("--max-steps must be in 1..={MAX_ALLOWED_STEPS}"));
                }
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

const MAX_HIL_SNAPSHOT_BYTES: usize = 256 * 1024;
const MAX_ROM_READ_BYTES: usize = 256 * 1024;
const MAX_ALLOWED_STEPS: u64 = 100_000_000;

#[derive(Debug)]
enum JsonVal {
    Null,
    Bool,
    Num(u64),
    OtherNum,
    Str(String),
    Arr,
    Obj(BTreeMap<String, JsonVal>),
}

struct StrictJsonParser<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> StrictJsonParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\t' | b'\r' | b'\n')
        {
            self.pos += 1;
        }
    }

    fn parse_root(&mut self) -> Result<JsonVal, String> {
        let val = self.parse_value()?;
        self.skip_ws();
        if self.pos != self.bytes.len() {
            return Err("trailing characters after JSON root".into());
        }
        Ok(val)
    }

    fn parse_value(&mut self) -> Result<JsonVal, String> {
        self.skip_ws();
        if self.depth >= 16 {
            return Err("JSON nesting depth exceeded".into());
        }
        let &b = self
            .bytes
            .get(self.pos)
            .ok_or_else(|| "unexpected EOF in JSON".to_string())?;
        match b {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => self.parse_string().map(JsonVal::Str),
            b't' => {
                if self.bytes[self.pos..].starts_with(b"true") {
                    self.pos += 4;
                    Ok(JsonVal::Bool)
                } else {
                    Err("invalid JSON literal".into())
                }
            }
            b'f' => {
                if self.bytes[self.pos..].starts_with(b"false") {
                    self.pos += 5;
                    Ok(JsonVal::Bool)
                } else {
                    Err("invalid JSON literal".into())
                }
            }
            b'n' => {
                if self.bytes[self.pos..].starts_with(b"null") {
                    self.pos += 4;
                    Ok(JsonVal::Null)
                } else {
                    Err("invalid JSON literal".into())
                }
            }
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(format!("unexpected JSON token byte 0x{b:02x}")),
        }
    }

    fn parse_number(&mut self) -> Result<JsonVal, String> {
        let mut is_neg = false;
        if self.bytes.get(self.pos) == Some(&b'-') {
            is_neg = true;
            self.pos += 1;
        }
        let int_start = self.pos;
        match self.bytes.get(self.pos) {
            Some(b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                    self.pos += 1;
                }
            }
            _ => return Err("invalid JSON number".into()),
        }
        let mut is_float = false;
        if self.bytes.get(self.pos) == Some(&b'.') {
            is_float = true;
            self.pos += 1;
            let frac_start = self.pos;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == frac_start {
                return Err("invalid JSON fractional number".into());
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            let exp_start = self.pos;
            while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_digit() {
                self.pos += 1;
            }
            if self.pos == exp_start {
                return Err("invalid JSON exponent".into());
            }
        }
        if !is_neg && !is_float {
            let s = std::str::from_utf8(&self.bytes[int_start..self.pos])
                .map_err(|_| "invalid UTF-8 in JSON number".to_string())?;
            if let Ok(n) = s.parse::<u64>() {
                return Ok(JsonVal::Num(n));
            }
        }
        Ok(JsonVal::OtherNum)
    }

    fn parse_string(&mut self) -> Result<String, String> {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return Err("expected '\"' to start JSON string".into());
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self
                    .bytes
                    .get(self.pos)
                    .ok_or_else(|| "unterminated JSON escape".to_string())?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        if self.pos + 4 > self.bytes.len() {
                            return Err("truncated \\uXXXX escape".into());
                        }
                        let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
                            .map_err(|_| "invalid UTF-8 in \\uXXXX escape".to_string())?;
                        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                            return Err("invalid hex in \\uXXXX escape".into());
                        }
                        let code = u32::from_str_radix(hex, 16)
                            .map_err(|_| "invalid hex in \\uXXXX escape".to_string())?;
                        let ch = char::from_u32(code).ok_or_else(|| {
                            "invalid unicode scalar in \\uXXXX escape".to_string()
                        })?;
                        out.push(ch);
                        self.pos += 4;
                    }
                    _ => return Err(format!("unsupported JSON escape '\\{}'", esc as char)),
                }
            } else if b < 0x20 {
                return Err("unescaped control character in JSON string".into());
            } else {
                let rest = self
                    .input
                    .get(self.pos..)
                    .ok_or_else(|| "invalid UTF-8 boundary in JSON string".to_string())?;
                let ch = rest
                    .chars()
                    .next()
                    .ok_or_else(|| "unexpected EOF in JSON string".to_string())?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        Err("unterminated JSON string".into())
    }

    fn parse_array(&mut self) -> Result<JsonVal, String> {
        self.pos += 1;
        self.depth += 1;
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(JsonVal::Arr);
        }
        loop {
            let _ = self.parse_value()?;
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&b']') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(JsonVal::Arr);
                }
                _ => return Err("expected ',' or ']' in JSON array".into()),
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsonVal, String> {
        self.pos += 1;
        self.depth += 1;
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(JsonVal::Obj(map));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return Err("expected ':' after JSON object key".into());
            }
            self.pos += 1;
            let val = self.parse_value()?;
            if map.insert(key.clone(), val).is_some() {
                return Err(format!("duplicate JSON key '{key}' in hil-snapshot"));
            }
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => self.pos += 1,
                Some(&b'}') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(JsonVal::Obj(map));
                }
                _ => return Err("expected ',' or '}' in JSON object".into()),
            }
        }
    }
}

fn read_regular_file_bounded(
    path: &Path,
    max_bytes: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    let pre_meta = fs::symlink_metadata(path).map_err(|e| format!("metadata {label}: {e}"))?;
    if !pre_meta.is_file() {
        return Err(format!("{label} must be a regular file"));
    }
    let mut open_opts = fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.custom_flags(unix_nofollow_nonblock_flags());
    }
    let file = open_opts
        .open(path)
        .map_err(|e| format!("open {label}: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("metadata {label}: {e}"))?;
    if !meta.is_file() {
        return Err(format!("{label} must be a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if pre_meta.dev() != meta.dev() || pre_meta.ino() != meta.ino() {
            return Err(format!("{label} changed during open"));
        }
    }
    let mut buf = Vec::new();
    let limit = u64::try_from(max_bytes)
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    file.take(limit)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {label}: {e}"))?;
    if buf.len() > max_bytes {
        return Err(format!("{label} exceeds {max_bytes}-byte bound"));
    }
    Ok(buf)
}

fn sanitize_report_metadata_field(field: &str, value: &str) -> Result<String, String> {
    if value.len() > 128 {
        return Err(format!(
            "hil-snapshot '{field}' exceeds 128-character bound"
        ));
    }
    if value.contains('/') || value.contains('\\') {
        return Err(format!(
            "hil-snapshot '{field}' must not contain filesystem path separators"
        ));
    }
    if !value.chars().all(|c| c.is_ascii() && !c.is_ascii_control()) {
        return Err(format!(
            "hil-snapshot '{field}' must contain only printable ASCII characters"
        ));
    }
    Ok(value.to_string())
}

fn parse_hil_snapshot(path: &Path, repo_root: &Path) -> Result<HilSnapshot, String> {
    if !path.is_absolute() {
        return Err("--hil-snapshot must be an absolute path outside the git repository".into());
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("--hil-snapshot must not contain '..' components".into());
    }
    let canonical_repo =
        fs::canonicalize(repo_root).map_err(|e| format!("canonicalize repo_root: {e}"))?;
    // Reject paths and symlink ancestors located inside the repository even if they point outside.
    if path.starts_with(repo_root) || path.starts_with(&canonical_repo) {
        return Err("--hil-snapshot lexical path must live outside the git repository".into());
    }
    for ancestor in path.ancestors().skip(1) {
        if let Ok(canon_anc) = fs::canonicalize(ancestor) {
            if canon_anc.starts_with(&canonical_repo) {
                return Err(
                    "--hil-snapshot lexical path must live outside the git repository".into(),
                );
            }
        }
    }
    let canonical_snap =
        fs::canonicalize(path).map_err(|e| format!("canonicalize hil-snapshot: {e}"))?;
    if canonical_snap.starts_with(&canonical_repo) {
        return Err("--hil-snapshot must live outside the git repository".into());
    }
    let raw_bytes =
        read_regular_file_bounded(&canonical_snap, MAX_HIL_SNAPSHOT_BYTES, "hil-snapshot")?;
    let text =
        String::from_utf8(raw_bytes).map_err(|_| "hil-snapshot is not valid UTF-8".to_string())?;
    parse_hil_snapshot_text(&text)
}

fn parse_hil_snapshot_text(text: &str) -> Result<HilSnapshot, String> {
    let root = StrictJsonParser::new(text).parse_root()?;
    let JsonVal::Obj(root_obj) = root else {
        return Err("hil-snapshot root must be a JSON object".into());
    };

    let dmi_obj = match root_obj.get("dmi") {
        Some(JsonVal::Obj(obj)) => Some(obj),
        None => None,
        Some(_) => return Err("hil-snapshot 'dmi' must be a JSON object".into()),
    };
    let read_metadata = |field: &str| -> Result<String, String> {
        let val = root_obj
            .get(field)
            .or_else(|| dmi_obj.and_then(|dmi| dmi.get(field)));
        match val {
            Some(JsonVal::Str(s)) => sanitize_report_metadata_field(field, s),
            None => Ok(String::new()),
            Some(_) => Err(format!("hil-snapshot '{field}' must be a JSON string")),
        }
    };
    let dmi_board = read_metadata("board_name")?;
    let dmi_bios = read_metadata("bios_version")?;

    let Some(JsonVal::Obj(regs_obj)) = root_obj.get("ec_registers") else {
        return Err("hil-snapshot missing 'ec_registers' JSON object".into());
    };

    let mut ec_regs = BTreeMap::new();
    for (k, v) in regs_obj {
        let hex = k
            .strip_prefix("0x")
            .or_else(|| k.strip_prefix("0X"))
            .ok_or_else(|| format!("invalid ec_registers key '{k}': expected 0xXXXX"))?;
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!("invalid hex address '{k}' in ec_registers"));
        }
        let addr = u16::from_str_radix(hex, 16)
            .map_err(|_| format!("invalid hex address '{k}' in ec_registers"))?;
        let JsonVal::Num(n) = v else {
            return Err(format!("ec_registers['{k}'] must be an integer 0..=255"));
        };
        let val = u8::try_from(*n)
            .map_err(|_| format!("ec_registers['{k}'] value {n} out of u8 range"))?;
        if ec_regs.insert(addr, val).is_some() {
            return Err(format!("duplicate EC register address 0x{addr:04X}"));
        }
    }

    if ec_regs.is_empty() {
        return Err("hil-snapshot contained zero ec_registers".into());
    }

    Ok(HilSnapshot {
        dmi_board,
        dmi_bios,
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

    let canonical_repo =
        fs::canonicalize(&cli.repo_root).map_err(|e| format!("canonicalize repo_root: {e}"))?;
    let canonical_rom =
        fs::canonicalize(&manifest.ec_rom.path).map_err(|e| format!("canonicalize ec_rom: {e}"))?;
    if canonical_rom.starts_with(&canonical_repo) {
        return Err("ec_rom must live outside the git repository".into());
    }
    let rom = read_regular_file_bounded(&canonical_rom, MAX_ROM_READ_BYTES, "ec_rom")?;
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
        if let Err(e) = vm.step_quantum(batch) {
            return Err(format!("VM fault at step {}: {e}", vm.total_instructions()));
        }
        steps_done = steps_done.saturating_add(batch);

        let cur_ns = vm.boot_ns();
        let chip_ok = vm.xdata_read(0x0450) == 0x71
            && vm.xdata_read(0x0451) == 0x55
            && vm.xdata_read(0x0452) == 0x07;
        let ver_ok = vm.xdata_read(0x0454) == 0x86
            && vm.xdata_read(0x0455) != 0xFF
            && vm.xdata_read(0x047D) == 0x00;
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

        if should_inject_host_ap_oem(
            host_ap_injected,
            pwr_state,
            proj_ok,
            chip_ok,
            steps_done,
            half_steps,
            cli.max_steps,
        ) {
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
    let mut hil_all_ok: Option<bool> = None;
    let mut board_str = String::new();
    let mut bios_str = String::new();

    if let Some(ref snap) = hil {
        hil_all_ok = Some(true);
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
            let Some(&hil_val) = snap.ec_regs.get(&addr) else {
                return Err(format!(
                    "hil-snapshot missing required EC register 0x{addr:04X} ({label})"
                ));
            };
            let tier2_val = vm.xdata_read(addr);
            let passed = match mode {
                "exact" => tier2_val == hil_val,
                "bitmask_0x20" => (tier2_val & 0x20) == (hil_val & 0x20),
                "bitmask_0x80" => (tier2_val & 0x80) == (hil_val & 0x80),
                _ => false,
            };
            if !passed {
                hil_all_ok = Some(false);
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

    let core_milestones_ok = milestones.iter().all(|m| m.reached);

    let mut xram_slice = Vec::with_capacity(0x0C00);
    for addr in 0x0400u16..=0x0FFFu16 {
        xram_slice.push(vm.xdata_read(addr));
    }
    let xram_sha256 = sha256_hex(&xram_slice);

    let overall_ok = compute_overall_ok(
        core_milestones_ok,
        hil_all_ok,
        host_ap_injected,
        host_ap_ack_observed,
    );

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
        json_escape(&manifest.dsdt_aml.sha256.to_ascii_lowercase())
    ));
    json.push_str(&format!(
        "    \"dsdt_dsl_sha256\": {},\n",
        json_escape(&manifest.dsdt_dsl.sha256.to_ascii_lowercase())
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
    let hil_all_ok_str = match hil_all_ok {
        Some(true) => "true",
        Some(false) => "false",
        None => "null",
    };
    json.push_str(&format!("    \"all_passed\": {hil_all_ok_str},\n"));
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
        write_report_atomic(&out_path, json.as_bytes())?;
    } else {
        print!("{json}");
    }

    Ok(overall_ok)
}

#[cfg(unix)]
const fn unix_nofollow_nonblock_flags() -> i32 {
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    {
        0x0100 | 0x0004
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86",
            target_arch = "x86_64",
            target_arch = "riscv32",
            target_arch = "riscv64",
            target_arch = "s390x",
            target_arch = "loongarch64"
        )
    ))]
    {
        0x20000 | 0x0800
    }
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "arm",
            target_arch = "aarch64",
            target_arch = "powerpc",
            target_arch = "powerpc64",
            target_arch = "m68k"
        )
    ))]
    {
        0x8000 | 0x0800
    }
    #[cfg(all(target_os = "linux", any(target_arch = "mips", target_arch = "mips64")))]
    {
        0x20000 | 0x0080
    }
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "sparc", target_arch = "sparc64")
    ))]
    {
        0x20000 | 0x4000
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly",
        all(
            target_os = "linux",
            any(
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "riscv32",
                target_arch = "riscv64",
                target_arch = "s390x",
                target_arch = "loongarch64",
                target_arch = "arm",
                target_arch = "aarch64",
                target_arch = "powerpc",
                target_arch = "powerpc64",
                target_arch = "m68k",
                target_arch = "mips",
                target_arch = "mips64",
                target_arch = "sparc",
                target_arch = "sparc64"
            )
        )
    )))]
    {
        0
    }
}

fn ensure_no_symlink_ancestors(path: &Path) -> Result<(), String> {
    let mut cur = std::path::PathBuf::new();
    for comp in path.components() {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return Err(format!(
                    "refusing to write through symlink path component '{}'",
                    cur.display()
                ));
            }
        }
    }
    Ok(())
}

fn write_report_atomic(out_path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static REPORT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    ensure_no_symlink_ancestors(out_path)?;
    let parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("create report dir: {e}"))?;
    ensure_no_symlink_ancestors(out_path)?;
    if let Ok(meta) = fs::symlink_metadata(out_path) {
        if meta.file_type().is_symlink() {
            return Err(format!(
                "refusing to overwrite symlink report path '{}'",
                out_path.display()
            ));
        }
    }
    let file_name = out_path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("invalid report filename '{}'", out_path.display()))?;
    let mut created: Option<(std::path::PathBuf, fs::File)> = None;
    for _ in 0..32 {
        let seq = REPORT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&candidate) {
            Ok(file) => {
                created = Some((candidate, file));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create temp report: {e}")),
        }
    }
    let (tmp_path, mut file) =
        created.ok_or_else(|| "exhausted temp report filename attempts".to_string())?;
    let write_res = (|| -> Result<(), String> {
        file.write_all(bytes)
            .map_err(|e| format!("write temp report: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("sync temp report: {e}"))?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(file);
    fs::rename(&tmp_path, out_path).map_err(|e| {
        let _ = fs::remove_file(&tmp_path);
        format!("rename report: {e}")
    })
}

#[must_use]
fn should_inject_host_ap_oem(
    host_ap_injected: bool,
    pwr_state: u8,
    proj_ok: bool,
    chip_ok: bool,
    steps_done: u64,
    half_steps: u64,
    max_steps: u64,
) -> bool {
    // Only inject the S0 OS daemon handshake (0x0741 |= 0x05) once the EC reaches S0 (0x01)
    // and at least one execution quantum remains to observe the firmware ACK;
    // in S5 cold-boot idle (0x05), EC firmware clears host AP_OEM state.
    !host_ap_injected
        && pwr_state == EC_PWR_STATE_S0
        && proj_ok
        && chip_ok
        && steps_done >= half_steps
        && steps_done < max_steps
}

#[must_use]
fn compute_overall_ok(
    core_milestones_ok: bool,
    hil_all_ok: Option<bool>,
    host_ap_injected: bool,
    host_ap_ack_observed: bool,
) -> bool {
    core_milestones_ok && hil_all_ok.unwrap_or(true) && (!host_ap_injected || host_ap_ack_observed)
}

#[cfg(test)]
mod tests {
    use super::{compute_overall_ok, parse_hil_snapshot_text, should_inject_host_ap_oem};

    #[test]
    fn parse_hil_snapshot_reads_nested_dmi_metadata() -> Result<(), String> {
        let raw = r#"{
            "schema_version": 1,
            "dmi": {
                "board_name": "YAOSHI Series-X6AR55xY",
                "bios_version": "N.1.33MRO62"
            },
            "ec_registers": {
                "0x0450": 113
            }
        }"#;
        let snap = parse_hil_snapshot_text(raw)?;
        assert_eq!(snap.dmi_board, "YAOSHI Series-X6AR55xY");
        assert_eq!(snap.dmi_bios, "N.1.33MRO62");
        assert_eq!(snap.ec_regs.get(&0x0450), Some(&113));
        Ok(())
    }

    #[test]
    fn parse_hil_snapshot_reads_top_level_metadata() -> Result<(), String> {
        let raw = r#"{
            "board_name": "TopBoard",
            "bios_version": "V1.0",
            "ec_registers": {
                "0x0450": 113
            }
        }"#;
        let snap = parse_hil_snapshot_text(raw)?;
        assert_eq!(snap.dmi_board, "TopBoard");
        assert_eq!(snap.dmi_bios, "V1.0");
        Ok(())
    }

    #[test]
    fn parse_hil_snapshot_rejects_non_object_dmi() {
        let raw = r#"{
            "dmi": "bad",
            "ec_registers": {
                "0x0450": 113
            }
        }"#;
        assert!(parse_hil_snapshot_text(raw).is_err());
    }

    #[test]
    fn overall_ok_requires_host_ap_ack_when_injected() {
        // F-56: host_ap_injected=true with host_ap_ack_observed=false MUST fail closed.
        assert!(!compute_overall_ok(true, Some(true), true, false));
        assert!(!compute_overall_ok(true, None, true, false));

        // Ack observed or no host injection passes when milestones & HIL pass.
        assert!(compute_overall_ok(true, Some(true), true, true));
        assert!(compute_overall_ok(true, None, false, false));

        // Milestone or HIL failure still fails closed.
        assert!(!compute_overall_ok(false, Some(true), true, true));
        assert!(!compute_overall_ok(true, Some(false), true, true));
    }

    #[test]
    fn host_ap_oem_injection_requires_s0_power_state() {
        // S5 cold-boot idle (0x05) must not inject the S0 host AP_OEM handshake.
        assert!(!should_inject_host_ap_oem(
            false, 0x05, true, true, 2_500_000, 2_500_000, 5_000_000
        ));
        // Before half_steps in S0, injection stays deferred.
        assert!(!should_inject_host_ap_oem(
            false, 0x01, true, true, 2_490_000, 2_500_000, 5_000_000
        ));
        // S0 (0x01) with initialized identity + half_steps and remaining budget triggers once.
        assert!(should_inject_host_ap_oem(
            false, 0x01, true, true, 2_500_000, 2_500_000, 5_000_000
        ));
        // On the final quantum (steps_done == max_steps), do not inject with zero steps left for ACK.
        assert!(!should_inject_host_ap_oem(
            false, 0x01, true, true, 5_000_000, 2_500_000, 5_000_000
        ));
        // Already injected does not repeat.
        assert!(!should_inject_host_ap_oem(
            true, 0x01, true, true, 2_600_000, 2_500_000, 5_000_000
        ));
    }
}
